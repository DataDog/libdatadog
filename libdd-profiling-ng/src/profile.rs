// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The profile: a log of samples, each a stack, labels, trace context and
//! values, kept in one format-neutral model that the encoders lower to pprof or
//! OTLP.
//!
//! Samples are appended without searching for or merging with earlier rows.
//! [`Profile::add_sample`] checks that the supplied stack index resolves, and
//! interns the sample's link and labels in the profile. It does not intern or
//! walk the stack's frames. Encoders group equal samples during serialization.
//!
//! # Building a profile
//!
//! Choose tables, intern the sample type's name and unit, and pass the tables
//! and sample types to [`Profile::try_new`]. Reuse IDs you already have and
//! intern missing frame records as needed through the profile's table accessors.
//! Intern the leaf-first list of locations to get a [`StackIndex`] you can reuse
//! across samples.
//!
//! ```
//! use libdd_profiling_ng::error::Error;
//! use libdd_profiling_ng::profile::{Function, Profile, Sample, SampleType, SampleValue};
//! use libdd_profiling_ng::tables::{
//!     LocalFunctionTable, LocalLocationTable, LocalMappingTable, LocalStackTable,
//!     LocalStringTable, Location,
//! };
//!
//! # fn main() -> Result<(), Error> {
//! let strings = LocalStringTable::new()?;
//! let cpu = SampleType {
//!     name: strings.intern("cpu-time")?,
//!     unit: strings.intern("nanoseconds")?,
//! };
//! let mut profile = Profile::try_new(
//!     strings,
//!     LocalFunctionTable::new()?,
//!     LocalMappingTable::new()?,
//!     LocalLocationTable::new()?,
//!     LocalStackTable::new()?,
//!     &[cpu],
//!     1_000,
//! )?;
//!
//! let function = profile.functions().intern(Function {
//!     name: profile.strings().intern("work")?,
//!     filename: profile.strings().intern("worker.php")?,
//!     ..Function::default()
//! })?;
//! // No mapping is needed for this frame; the default uses index 0.
//! let leaf = profile.locations().intern(Location {
//!     function,
//!     line: 42,
//!     ..Location::default()
//! })?;
//! let stack = profile.stacks().intern(&[leaf])?;
//! let cpu_type = profile.sample_type_index(0).ok_or(Error::InvalidInput)?;
//! profile.add_sample(Sample {
//!     stack,
//!     values: &[SampleValue {
//!         sample_type: cpu_type,
//!         value: 100,
//!     }],
//!     labels: &[],
//!     link: Default::default(),
//!     local_root_span_id: 0,
//!     timestamp_ns: 1_100,
//! })?;
//! assert_eq!(profile.samples().len(), 1);
//! # Ok(())
//! # }
//! ```
//!
//! # Locking
//!
//! A [`Profile`] is not locked: every mutation takes `&mut self`. A caller
//! sharing one between threads wraps it in its own mutex.
//!
//! What the profile refers to is pluggable, through traits, so each runtime
//! picks its own granularity of sharing and locking. The profile reads five
//! tables through [`Resolve`]: strings, functions, mappings, locations and
//! stacks. A runtime can intern values through the same tables before or
//! during collection; the profile itself only requires read access to them.
//!
//! Each table can be of any kind: on Unix, a `MapSharedTable` is shared between
//! threads and processes and locks internally; a [`ThreadTable`] is shared between
//! threads, and a local table has no locks and belongs to its profile. The tables are
//! passed in, so a runtime can keep one for longer than any one profile, and
//! reset it only when everything that refers to it has been reset: a stack
//! table must not be replaced while samples still name its indices.
//!
//! Every one of these traits is dyn-compatible, so a caller that can't use
//! generics, such as an FFI, can pick one concrete profile type and choose the
//! tables at runtime:
//!
//! ```ignore
//! Profile<
//!     &dyn Resolve<str>,
//!     &dyn Resolve<Function>,
//!     &dyn Resolve<Mapping>,
//!     &dyn Resolve<Location>,
//!     &dyn Resolve<[LocationIndex]>,
//! >
//! ```
//!
//! [`ThreadTable`]: crate::tables::ThreadTable
//!
//! # Trace context
//!
//! Every sample may carry an OpenTelemetry [`Link`] (trace id and span id)
//! and a local root span id. The profile keeps all three; each encoder emits
//! only what its format uses. pprof has no trace id, and OTLP has no local
//! root span id.

use crate::collections::alloc::Global;
use crate::collections::index_map::IndexMap;
use crate::collections::index_set::IndexSet;
use crate::collections::vec::TryVec;
use crate::error::Error;
use crate::link::Link;
use crate::tables::{Location, LocationIndex, Mapping, StackIndex, StringIndex};
use crate::usize_from;
use core::fmt;

pub use crate::tables::{Function, Intern, Resolve};

/// One of a profile's value columns, such as `cpu-time` in `nanoseconds`.
/// Which columns a format carries, and under what names, is decided when
/// the profile is encoded.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SampleType {
    /// The column's name, such as `cpu-time`.
    pub name: StringIndex,
    /// The column's unit, such as `nanoseconds`.
    pub unit: StringIndex,
}

/// A profile's sample type: its position in the types the profile was
/// created with. Any value can be made; one the profile does not have is
/// rejected where it is used.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct SampleTypeIndex(u32);

impl SampleTypeIndex {
    /// A sample type index from its raw value, such as one passed through FFI.
    #[must_use]
    pub const fn from_index(index: u32) -> Self {
        Self(index)
    }

    /// The raw value: the type's position among the profile's sample types.
    #[must_use]
    pub const fn index(self) -> u32 {
        self.0
    }
}

/// A sample's value for one sample type. Types a sample leaves out count
/// as 0.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SampleValue {
    /// Which sample type the value is for.
    pub sample_type: SampleTypeIndex,
    /// The value measured.
    pub value: i64,
}

/// A label's value.
///
/// A string value is kept by the profile until the next reset, not in the
/// string table: label values are often high-cardinality (thread and task
/// names, endpoints), and the string table may outlive every profile.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum LabelValue<'a> {
    /// A string.
    Str(&'a str),
    /// A number, with an optional unit (`StringIndex::ZERO` for none).
    Num {
        /// The number.
        value: i64,
        /// Its unit, such as `bytes`; `StringIndex::ZERO` for none.
        unit: StringIndex,
    },
}

/// A key-value label on a sample, such as `thread name`.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Label<'a> {
    /// The label's key, such as `thread name`.
    pub key: StringIndex,
    /// The label's value.
    pub value: LabelValue<'a>,
}

/// A label as the profile's label table stores it: a string value is an index
/// into the profile's own strings.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum StoredValue {
    Str(u32),
    Num {
        /// The number.
        value: i64,
        /// Its unit, such as `bytes`; `StringIndex::ZERO` for none.
        unit: StringIndex,
    },
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct StoredLabel {
    key: StringIndex,
    value: StoredValue,
}

/// A sample to add.
#[derive(Clone, Copy, Debug)]
pub struct Sample<'a> {
    /// The stack, leaf first: an index into the profile's stack table. Index 0
    /// is the empty stack.
    pub stack: StackIndex,
    /// The values this sample measured, each sample type at most once.
    pub values: &'a [SampleValue],
    /// The labels, in order: order is part of a sample's identity.
    pub labels: &'a [Label<'a>],
    /// The span the sample was taken in; the empty link for none.
    pub link: Link,
    /// 0 means none.
    pub local_root_span_id: u64,
    /// Unix nanoseconds; 0 for none.
    pub timestamp_ns: i64,
}

/// A sample's stack and trace context. With its labels, it is what an encoder
/// groups equal samples by. 16 bytes with 4-byte alignment, so it packs with
/// `u32`s.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct SampleKey {
    /// The local root span id in native byte order (`u64::to_ne_bytes`),
    /// so the key needs only 4-byte alignment. 0 means none.
    local_root_span_id: [u8; 8],
    /// Index into the profile's stack table.
    pub stack: StackIndex,
    /// Index into the profile's links; 0 is the empty link.
    pub link: u32,
}

impl SampleKey {
    /// The local root span id; 0 means none.
    #[must_use]
    pub const fn local_root_span_id(&self) -> u64 {
        u64::from_ne_bytes(self.local_root_span_id)
    }
}

/// One sample in the log. Its values are `values[values..values + N]` for N
/// sample types, and its labels `labels[labels..labels + labels_len]`. 40
/// bytes.
#[derive(Clone, Copy, Debug)]
struct Row {
    timestamp_ns: i64,
    key: SampleKey,
    values: u32,
    labels: u32,
    labels_len: u32,
}

const _: () = assert!(size_of::<SampleKey>() == 16 && align_of::<SampleKey>() == 4);
const _: () = assert!(size_of::<Row>() == 40);

/// A sample, as [`Profile::samples`] yields it.
#[derive(Clone, Debug)]
pub struct SampleRow<'p> {
    /// The sample's stack and trace context.
    pub key: SampleKey,
    /// The sample's labels, in the order it gave them.
    pub labels: Labels<'p>,
    /// One value per sample type.
    pub values: &'p [i64],
    /// Unix nanoseconds; 0 for none.
    pub timestamp_ns: i64,
}

/// The labels of one sample, resolved.
#[derive(Clone, Debug)]
pub struct Labels<'p> {
    indices: core::slice::Iter<'p, u32>,
    table: &'p IndexSet<StoredLabel, Global>,
    strings: &'p IndexSet<TryVec<u8, Global>, Global>,
}

impl<'p> Iterator for Labels<'p> {
    type Item = Label<'p>;

    fn next(&mut self) -> Option<Label<'p>> {
        loop {
            let index = usize::try_from(*self.indices.next()?).ok();
            // Every stored index came from the table, so this always finds one.
            if let Some(label) = index.and_then(|i| self.table.get_index(i)) {
                return Some(resolve_label(label, self.strings));
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (0, Some(self.indices.len()))
    }
}

/// A stored label with its string value resolved.
fn resolve_label<'p>(
    label: &StoredLabel,
    strings: &'p IndexSet<TryVec<u8, Global>, Global>,
) -> Label<'p> {
    Label {
        key: label.key,
        value: match label.value {
            StoredValue::Str(s) => LabelValue::Str(own_string(strings, s)),
            StoredValue::Num { value, unit } => LabelValue::Num { value, unit },
        },
    }
}

/// One of a profile's own strings; empty for an unknown index.
fn own_string(strings: &IndexSet<TryVec<u8, Global>, Global>, index: u32) -> &str {
    usize::try_from(index)
        .ok()
        .and_then(|index| strings.get_index(index))
        .and_then(|bytes| core::str::from_utf8(bytes).ok())
        .unwrap_or("")
}

/// Appends a row of `width` values to `values`, with `sample`'s values in their
/// columns and 0 elsewhere. Capacity for the row must be reserved; `sample`'s
/// types must be under `width`.
fn push_row(values: &mut TryVec<i64, Global>, width: usize, sample: &[SampleValue]) {
    let start = values.len();
    for _ in 0..width {
        let _ = values.push_within_capacity(0);
    }
    for v in sample {
        if let Some(slot) = usize::try_from(v.sample_type.index())
            .ok()
            .and_then(|t| start.checked_add(t))
            .and_then(|at| values.get_mut(at))
        {
            *slot = v.value;
        }
    }
}

/// A profile under construction. See the [module documentation](self).
pub struct Profile<S, F, M, L, K> {
    strings: S,
    functions: F,
    mappings: M,
    locations: L,
    stacks: K,
    log: Log,
}

/// Everything a profile holds but its tables: what it was created with, and
/// the samples. Not generic, so the encoders that read it are compiled once.
pub(crate) struct Log {
    sample_types: TryVec<SampleType, Global>,
    start_ns: i64,
    /// Every distinct label (key and value), once.
    labels: IndexSet<StoredLabel, Global>,
    links: IndexSet<Link, Global>,
    /// The samples, in the order they were added.
    // TODO: an option to compress the log in memory, as v1 did for timed
    // samples, if memory ever matters more than the cost of compressing.
    rows: TryVec<Row, Global>,
    /// Every row's values, `sample_types.len()` per row.
    values: TryVec<i64, Global>,
    /// Every row's label indices, into `labels`.
    row_labels: TryVec<u32, Global>,
    /// Label string values and endpoints, freed on reset.
    own_strings: IndexSet<TryVec<u8, Global>, Global>,
    /// Local root span id to trace endpoint (resource name).
    /// Values are profile-local string indices.
    endpoints: IndexMap<u64, u32, Global>,
    endpoint_counts: IndexMap<u32, i64, Global>,
}

impl<S, F, M, L, K> Profile<S, F, M, L, K>
where
    S: Resolve<str>,
    F: Resolve<Function>,
    M: Resolve<Mapping>,
    L: Resolve<Location>,
    K: Resolve<[LocationIndex]>,
{
    /// A new profile with the given sample types, starting at `start_ns`
    /// (Unix nanoseconds).
    ///
    /// # Errors
    ///
    /// [`Error::InvalidInput`] if there are no sample types or
    /// more than `u32::MAX`, and [`Error::OutOfMemory`].
    pub fn try_new(
        strings: S,
        functions: F,
        mappings: M,
        locations: L,
        stacks: K,
        sample_types: &[SampleType],
        start_ns: i64,
    ) -> Result<Self, Error> {
        if sample_types.is_empty() || u32::try_from(sample_types.len()).is_err() {
            return Err(Error::InvalidInput);
        }
        let mut types = TryVec::try_with_capacity_in(sample_types.len(), Global)
            .map_err(|_| Error::OutOfMemory)?;
        types
            .try_extend_from_slice(sample_types)
            .map_err(|_| Error::OutOfMemory)?;
        let mut profile = Self {
            strings,
            functions,
            mappings,
            locations,
            stacks,
            log: Log {
                sample_types: types,
                start_ns,
                labels: IndexSet::new_in(Global),
                links: IndexSet::new_in(Global),
                rows: TryVec::new_in(Global),
                values: TryVec::new_in(Global),
                row_labels: TryVec::new_in(Global),
                own_strings: IndexSet::new_in(Global),
                endpoints: IndexMap::new_in(Global),
                endpoint_counts: IndexMap::new_in(Global),
            },
        };
        profile.reserve_zero_entries()?;
        Ok(profile)
    }

    /// Index 0 of links is the empty one.
    fn reserve_zero_entries(&mut self) -> Result<(), Error> {
        self.log
            .links
            .try_insert(Link::default())
            .map_err(|_| Error::OutOfMemory)?;
        Ok(())
    }

    /// Appends a sample to the log.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidInput`] if a value names a sample type the
    /// profile does not have, or (with debug assertions) names one twice;
    /// [`Error::NotFound`] if the stack is not one the stack table handed out;
    /// otherwise see [`Error`]. Naming a type twice is a caller bug:
    /// release builds skip that check, and the sample's value for the type is
    /// then one of the duplicates. On error, no sample is appended, but its
    /// link and some of its labels and label string values may remain interned.
    pub fn add_sample(&mut self, sample: Sample<'_>) -> Result<(), Error> {
        self.add(&sample, sample.labels.iter().copied().map(Ok))
    }

    /// [`Self::add_sample`], with the labels converted as they are added, for
    /// a caller that holds them in another form, such as a C API: no buffer
    /// of converted labels is needed. `labels` yields each label, or the
    /// error to fail with if one cannot be converted.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidInput`] if `sample.labels` is not empty (the labels
    /// come from `labels` only); otherwise as for [`Self::add_sample`], and
    /// any error `labels` yields.
    pub fn add_sample_with_labels<'l, I>(
        &mut self,
        sample: Sample<'_>,
        labels: I,
    ) -> Result<(), Error>
    where
        I: IntoIterator<Item = Result<Label<'l>, Error>>,
        I::IntoIter: ExactSizeIterator,
    {
        if !sample.labels.is_empty() {
            return Err(Error::InvalidInput);
        }
        self.add(&sample, labels.into_iter())
    }

    fn add<'l>(
        &mut self,
        sample: &Sample<'_>,
        sample_labels: impl ExactSizeIterator<Item = Result<Label<'l>, Error>>,
    ) -> Result<(), Error> {
        let width = self.log.sample_types.len();
        let in_range = sample
            .values
            .iter()
            .all(|v| usize::try_from(v.sample_type.index()).is_ok_and(|t| t < width));
        if !in_range {
            return Err(Error::InvalidInput);
        }
        // An index the stack table never handed out is a caller bug, found here
        // instead of when the profile is encoded.
        if self.stacks.resolve(sample.stack).is_none() {
            return Err(Error::NotFound);
        }
        // Quadratic, but samples carry a handful of values.
        #[cfg(debug_assertions)]
        if sample.values.iter().enumerate().any(|(i, v)| {
            sample
                .values
                .iter()
                .take(i)
                .any(|earlier| earlier.sample_type == v.sample_type)
        }) {
            return Err(Error::InvalidInput);
        }
        let key = SampleKey {
            local_root_span_id: sample.local_root_span_id.to_ne_bytes(),
            stack: sample.stack,
            link: self.link(sample.link)?,
        };
        let count = sample_labels.len();
        let values = u32::try_from(self.log.values.len()).map_err(|_| Error::Full)?;
        let labels = u32::try_from(self.log.row_labels.len()).map_err(|_| Error::Full)?;
        let labels_len = u32::try_from(count).map_err(|_| Error::Full)?;
        // Every index into the value and label logs must fit a `u32`.
        let values_end = self
            .log
            .values
            .len()
            .checked_add(width)
            .ok_or(Error::Full)?;
        u32::try_from(values_end).map_err(|_| Error::Full)?;
        labels.checked_add(labels_len).ok_or(Error::Full)?;
        self.log
            .rows
            .try_reserve(1)
            .and_then(|()| self.log.values.try_reserve(width))
            .and_then(|()| self.log.row_labels.try_reserve(count))
            .map_err(|_| Error::OutOfMemory)?;
        // An iterator may yield fewer or more items than it said; only the
        // reserved count is taken, and a short one is an error.
        let mut taken = 0_usize;
        for label in sample_labels.take(count) {
            match label.and_then(|label| self.intern_label(&label)) {
                // Capacity for every label was reserved above.
                Ok(index) => {
                    let _ = self.log.row_labels.push_within_capacity(index);
                    taken += 1;
                }
                Err(e) => {
                    self.log.row_labels.truncate(usize_from(labels));
                    return Err(e);
                }
            }
        }
        if taken != count {
            self.log.row_labels.truncate(usize_from(labels));
            return Err(Error::InvalidInput);
        }
        // Capacity for both was reserved above.
        push_row(&mut self.log.values, width, sample.values);
        let _ = self.log.rows.push_within_capacity(Row {
            timestamp_ns: sample.timestamp_ns,
            key,
            values,
            labels,
            labels_len,
        });
        Ok(())
    }

    /// The index of `label` in the profile's label table, adding it if new.
    fn intern_label(&mut self, label: &Label<'_>) -> Result<u32, Error> {
        let value = match label.value {
            LabelValue::Str(s) => StoredValue::Str(self.intern_own(s)?),
            LabelValue::Num { value, unit } => StoredValue::Num { value, unit },
        };
        let (index, _) = self
            .log
            .labels
            .try_insert(StoredLabel {
                key: label.key,
                value,
            })
            .map_err(|_| Error::OutOfMemory)?;
        u32::try_from(index).map_err(|_| Error::Full)
    }

    fn link(&mut self, link: Link) -> Result<u32, Error> {
        let (index, _) = self
            .log
            .links
            .try_insert(link)
            .map_err(|_| Error::OutOfMemory)?;
        u32::try_from(index).map_err(|_| Error::Full)
    }

    /// Keeps `s` in this profile until the next reset.
    fn intern_own(&mut self, s: &str) -> Result<u32, Error> {
        let index = if let Some(index) = self.log.own_strings.get_index_of(s.as_bytes()) {
            index
        } else {
            let mut owned =
                TryVec::try_with_capacity_in(s.len(), Global).map_err(|_| Error::OutOfMemory)?;
            owned
                .try_extend_from_slice(s.as_bytes())
                .map_err(|_| Error::OutOfMemory)?;
            self.log
                .own_strings
                .try_insert(owned)
                .map_err(|_| Error::OutOfMemory)?
                .0
        };
        u32::try_from(index).map_err(|_| Error::Full)
    }

    /// Records the trace endpoint (the root span's resource) of a local root
    /// span, for samples that carry its id. Endpoints are kept by this profile
    /// until the next reset, like label string values.
    ///
    /// # Errors
    ///
    /// [`Error::OutOfMemory`] or [`Error::Full`].
    pub fn set_endpoint(&mut self, local_root_span_id: u64, endpoint: &str) -> Result<(), Error> {
        let endpoint = self.intern_own(endpoint)?;
        self.log
            .endpoints
            .try_insert(local_root_span_id, endpoint)
            .map(|_| ())
            .map_err(|_| Error::OutOfMemory)
    }

    /// Adds `count` hits of a trace endpoint.
    ///
    /// # Errors
    ///
    /// [`Error::OutOfMemory`] or [`Error::Full`].
    pub fn add_endpoint_count(&mut self, endpoint: &str, count: i64) -> Result<(), Error> {
        let endpoint = self.intern_own(endpoint)?;
        let previous = self
            .log
            .endpoint_counts
            .get(&endpoint)
            .copied()
            .unwrap_or(0);
        self.log
            .endpoint_counts
            .try_insert(endpoint, previous.saturating_add(count))
            .map(|_| ())
            .map_err(|_| Error::OutOfMemory)
    }

    /// Drops every sample and endpoint, keeping the configuration, and
    /// starts a new period at `start_ns`. Link indices from the old period
    /// are invalidated.
    ///
    /// # Errors
    ///
    /// # Errors
    ///
    /// Reset reuses the existing link table capacity, so it does not allocate
    /// and cannot fail for a successfully constructed profile.
    pub fn reset(&mut self, start_ns: i64) -> Result<(), Error> {
        self.log.labels = IndexSet::new_in(Global);
        self.log.rows.clear();
        self.log.links.clear();
        self.log.values.clear();
        self.log.row_labels.clear();
        self.log.own_strings = IndexSet::new_in(Global);
        self.log.endpoints = IndexMap::new_in(Global);
        self.log.endpoint_counts = IndexMap::new_in(Global);
        self.log.start_ns = start_ns;
        // The old period held at least the empty link, and clear kept its
        // capacity, so reinserting it does not allocate.
        self.reserve_zero_entries()
    }

    // Read access for the encoders.

    /// The profile's string table.
    pub const fn strings(&self) -> &S {
        &self.strings
    }

    /// The profile's function table.
    pub const fn functions(&self) -> &F {
        &self.functions
    }

    /// The profile's mapping table.
    pub const fn mappings(&self) -> &M {
        &self.mappings
    }

    /// The profile's location table.
    pub const fn locations(&self) -> &L {
        &self.locations
    }

    /// The profile's stack table.
    pub const fn stacks(&self) -> &K {
        &self.stacks
    }

    /// The profile's sample types, in the order it was created with.
    pub fn sample_types(&self) -> &[SampleType] {
        self.log.sample_types()
    }

    /// The index of the sample type at `index`, if the profile has one.
    #[must_use]
    pub fn sample_type_index(&self, index: usize) -> Option<SampleTypeIndex> {
        self.log.sample_type_index(index)
    }

    /// The sample type with `index`, if the profile has one.
    #[must_use]
    pub fn sample_type(&self, index: SampleTypeIndex) -> Option<&SampleType> {
        self.log.sample_type(index)
    }

    /// When the profile's period started, in Unix nanoseconds.
    pub const fn start_ns(&self) -> i64 {
        self.log.start_ns()
    }

    /// Every sample, in the order it was added. Equal samples are not merged.
    pub fn samples(&self) -> impl ExactSizeIterator<Item = SampleRow<'_>> + '_ {
        self.log.samples()
    }

    /// The link with an index; index 0 is the empty link.
    pub fn link_at(&self, index: u32) -> Link {
        self.log.link_at(index)
    }

    /// The trace endpoint of a local root span, if one was set.
    pub fn endpoint(&self, local_root_span_id: u64) -> Option<&str> {
        self.log.endpoint(local_root_span_id)
    }

    /// Trace endpoint hit counts.
    pub fn endpoint_counts(&self) -> impl Iterator<Item = (&str, i64)> + '_ {
        self.log.endpoint_counts()
    }

    /// The profile as the encoders read it: its tables behind trait objects,
    /// and its log.
    #[cfg(any(feature = "pprof", feature = "otel"))]
    pub(crate) fn view(&self) -> View<'_> {
        View {
            strings: &self.strings,
            functions: &self.functions,
            mappings: &self.mappings,
            locations: &self.locations,
            stacks: &self.stacks,
            log: &self.log,
        }
    }
}

impl Log {
    fn own_string(&self, index: u32) -> &str {
        own_string(&self.own_strings, index)
    }
    pub fn sample_types(&self) -> &[SampleType] {
        &self.sample_types
    }
    /// The index of the sample type at `index`, if the profile has one.
    #[must_use]
    pub fn sample_type_index(&self, index: usize) -> Option<SampleTypeIndex> {
        (index < self.sample_types.len())
            .then(|| u32::try_from(index).ok().map(SampleTypeIndex))
            .flatten()
    }
    /// The sample type with `index`, if the profile has one.
    #[must_use]
    pub fn sample_type(&self, index: SampleTypeIndex) -> Option<&SampleType> {
        self.sample_types.get(usize::try_from(index.index()).ok()?)
    }
    pub const fn start_ns(&self) -> i64 {
        self.start_ns
    }
    /// Every sample, in the order it was added. Equal samples are not merged.
    pub fn samples(&self) -> impl ExactSizeIterator<Item = SampleRow<'_>> + '_ {
        let width = self.sample_types.len();
        self.rows.iter().map(move |row| {
            let values = usize_from(row.values);
            let labels = usize_from(row.labels);
            SampleRow {
                key: row.key,
                labels: self.labels_of(
                    self.row_labels
                        .get(labels..labels.saturating_add(usize_from(row.labels_len)))
                        .unwrap_or(&[]),
                ),
                values: self
                    .values
                    .get(values..values.saturating_add(width))
                    .unwrap_or(&[]),
                timestamp_ns: row.timestamp_ns,
            }
        })
    }
    fn labels_of<'p>(&'p self, indices: &'p [u32]) -> Labels<'p> {
        Labels {
            indices: indices.iter(),
            table: &self.labels,
            strings: &self.own_strings,
        }
    }
    /// The link with an index; index 0 is the empty link.
    pub fn link_at(&self, index: u32) -> Link {
        usize::try_from(index)
            .ok()
            .and_then(|index| self.links.get_index(index))
            .map_or_else(Link::default, |link| *link)
    }
    /// The trace endpoint of a local root span, if one was set.
    pub fn endpoint(&self, local_root_span_id: u64) -> Option<&str> {
        if local_root_span_id == 0 {
            return None;
        }
        let index = self.endpoints.get(&local_root_span_id).copied()?;
        Some(self.own_string(index))
    }
    /// Trace endpoint hit counts.
    pub fn endpoint_counts(&self) -> impl Iterator<Item = (&str, i64)> + '_ {
        self.endpoint_counts
            .iter()
            .map(|(&e, &c)| (self.own_string(e), c))
    }

    /// The label at `index` in the profile's label table, resolved.
    #[cfg(any(feature = "pprof", feature = "otel"))]
    pub(crate) fn label(&self, index: u32) -> Option<Label<'_>> {
        let label = self.labels.get_index(usize::try_from(index).ok()?)?;
        Some(resolve_label(label, &self.own_strings))
    }

    /// How many distinct labels the profile holds.
    #[cfg(feature = "otel")]
    pub(crate) const fn label_count(&self) -> usize {
        self.labels.len()
    }

    /// Every sample, in the order it was added, with its labels as indices
    /// into the profile's label table (see [`Self::label`]).
    #[cfg(any(feature = "pprof", feature = "otel"))]
    pub(crate) fn rows(&self) -> impl ExactSizeIterator<Item = RawRow<'_>> + Clone + '_ {
        let width = self.sample_types.len();
        self.rows.iter().map(move |row| {
            let values = usize_from(row.values);
            let labels = usize_from(row.labels);
            RawRow {
                key: row.key,
                labels: self
                    .row_labels
                    .get(labels..labels.saturating_add(usize_from(row.labels_len)))
                    .unwrap_or(&[]),
                values: self
                    .values
                    .get(values..values.saturating_add(width))
                    .unwrap_or(&[]),
                timestamp_ns: row.timestamp_ns,
            }
        })
    }
}

/// A sample as the encoders read it: [`SampleRow`] with its labels left as
/// indices, so equal label lists compare as slices.
#[cfg(any(feature = "pprof", feature = "otel"))]
#[derive(Clone, Copy, Debug)]
pub(crate) struct RawRow<'p> {
    pub key: SampleKey,
    pub labels: &'p [u32],
    pub values: &'p [i64],
    pub timestamp_ns: i64,
}

/// A profile as the encoders read it. See [`Profile::view`].
#[cfg(any(feature = "pprof", feature = "otel"))]
#[derive(Clone, Copy)]
pub(crate) struct View<'p> {
    pub strings: &'p dyn Resolve<str>,
    pub functions: &'p dyn Resolve<Function>,
    pub mappings: &'p dyn Resolve<Mapping>,
    pub locations: &'p dyn Resolve<Location>,
    pub stacks: &'p dyn Resolve<[LocationIndex]>,
    pub log: &'p Log,
}

#[cfg(any(feature = "pprof", feature = "otel"))]
impl<'p> View<'p> {
    /// A string of the profile's string table; empty if unknown.
    pub fn string(&self, index: StringIndex) -> &'p str {
        self.strings.resolve(index).unwrap_or("")
    }
}

impl<S, F, M, L, K> fmt::Debug for Profile<S, F, M, L, K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Profile")
            .field("sample_types", &self.log.sample_types.len())
            .field("samples", &self.log.rows.len())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests;
