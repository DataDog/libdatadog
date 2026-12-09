// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! OTLP profiles (`v1development`): an `ExportProfilesServiceRequest` with
//! one resource, one scope, one `Profile` per requested [`ProfileSpec`], and
//! a shared `ProfilesDictionary`.
//!
//! - The caller maps its sample types onto the sanctioned [`OtlpSampleType`]s; nothing else is
//!   emitted. Samples whose value for a type is 0 are left out of it.
//! - Samples are grouped here, since the profile never merges them: samples with the same stack,
//!   attributes and link become one OTLP `Sample`. Untimed samples are summed into one value; timed
//!   samples keep one value and one timestamp each.
//! - Trace context goes in the link table (trace id and span id). The local root span id and the
//!   trace endpoint have no semantic convention and are dropped.
//! - Only labels with a semantic-convention name become attributes; all other labels are dropped. A
//!   label qualifies if its key already is such a name, or is a Datadog key with a known one
//!   (`thread id` becomes `thread.id`, ...).
//! - What the Datadog intake reads from `event.json` goes into the resource (see [`Resource`]) and
//!   the scope instead.
//! - Datadog tag names with an OpenTelemetry equivalent are sent only under that name: the
//!   resource's known fields take their semantic-convention names, and so do tags with those
//!   Datadog names (see [`DATADOG_TAGS`]). Other tags pass through unchanged.
//! - Mappings are written with their addresses, offset and file name, and a build id as the
//!   attribute [`BUILD_ID_ATTRIBUTE`]: OTLP names a build id attribute by the kind of id, and a
//!   mapping's is taken to be the GNU build-id note of an ELF file.

use super::proto::Writer;
use super::{EncodeOptions, Numbering, Period, Resource, StringTable, oom};
use crate::collections::alloc::Global;
use crate::collections::index_map::IndexMap;
use crate::collections::vec::TryVec;
use crate::error::Error;
use crate::link::Link;
use crate::profile::{LabelValue, Profile, SampleTypeIndex, View};
use crate::tables::{
    Function, FunctionIndex, Location, LocationIndex, Mapping, MappingIndex, Resolve, StackIndex,
};
use crate::usize_from;

/// The sample types OTLP output may carry. Each has a fixed name and unit.
#[repr(C)]
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum OtlpSampleType {
    /// `cpu-time`, in nanoseconds.
    CpuTime,
    /// `alloc-size`, in bytes: memory allocated.
    AllocSize,
    /// `alloc-samples`, a count of sampled allocations.
    AllocSamples,
    /// `heap-live-size`, in bytes: memory still in use.
    HeapLiveSize,
    /// `heap-live-samples`, a count of sampled allocations still in use.
    HeapLiveSamples,
}

impl OtlpSampleType {
    /// The `ValueType` type written for it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::CpuTime => "cpu-time",
            Self::AllocSize => "alloc-size",
            Self::AllocSamples => "alloc-samples",
            Self::HeapLiveSize => "heap-live-size",
            Self::HeapLiveSamples => "heap-live-samples",
        }
    }

    /// The unit its source sample type must have.
    #[must_use]
    pub const fn unit(self) -> &'static str {
        match self {
            Self::CpuTime => "nanoseconds",
            Self::AllocSize | Self::HeapLiveSize => "bytes",
            Self::AllocSamples | Self::HeapLiveSamples => "count",
        }
    }
}

/// One OTLP `Profile` to write: the profile's `source` sample type, as the
/// sanctioned `sample_type`, with an optional period.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProfileSpec<'a> {
    /// The profile's sample type to send.
    pub source: SampleTypeIndex,
    /// What it is sent as; the source's unit must be its unit.
    pub sample_type: OtlpSampleType,
    /// The sampling period, if any.
    pub period: Option<Period<'a>>,
}

/// The instrumentation scope: the profiler.
#[derive(Clone, Copy, Debug, Default)]
pub struct Scope<'a> {
    /// The instrumentation scope's name: the profiler's.
    pub name: &'a str,
    /// Its version.
    pub version: &'a str,
    /// Further scope attributes, as `(key, value)` strings.
    pub attributes: &'a [(&'a str, &'a str)],
}

/// The mapping attribute a build id is written as: the semantic-convention
/// name for the GNU build-id note of an ELF file.
pub const BUILD_ID_ATTRIBUTE: &str = "process.executable.build_id.gnu";

/// Datadog label keys that have semantic-convention names.
const SEMCONV_KEYS: &[(&str, &str)] = &[
    ("thread id", "thread.id"),
    ("thread name", "thread.name"),
    ("exception type", "exception.type"),
    ("exception message", "exception.message"),
];

/// The attribute name of a label key, if it has one.
fn attribute_key(key: &str) -> Option<&'static str> {
    SEMCONV_KEYS
        .iter()
        .find(|(datadog, semconv)| *datadog == key || *semconv == key)
        .map(|&(_, semconv)| semconv)
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum AttrValue<'p> {
    Str(&'p str),
    Int(i64),
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct Attr<'p> {
    key: u64,
    value: AttrValue<'p>,
    unit: u64,
}

/// Encodes `profile`, which ends at `end_ns` (Unix nanoseconds).
///
/// # Errors
///
/// [`Error::InvalidInput`] if `specs` is empty, a spec's source is not one of
/// the profile's sample types or its unit is not the sanctioned type's, or a
/// sanctioned type is requested twice; [`Error::Full`] if the output would
/// exceed `options.max_bytes`; and [`Error::OutOfMemory`].
pub fn encode<S, F, M, L, K>(
    profile: &Profile<S, F, M, L, K>,
    end_ns: i64,
    resource: &Resource<'_>,
    scope: &Scope<'_>,
    specs: &[ProfileSpec<'_>],
    options: EncodeOptions,
) -> Result<TryVec<u8, Global>, Error>
where
    S: Resolve<str>,
    F: Resolve<Function>,
    M: Resolve<Mapping>,
    L: Resolve<Location>,
    K: Resolve<[LocationIndex]>,
{
    encode_view(profile.view(), end_ns, resource, scope, specs, options)
}

#[allow(
    clippy::too_many_lines,
    reason = "one pass that mirrors the message layout"
)]
fn encode_view(
    view: View<'_>,
    end_ns: i64,
    resource: &Resource<'_>,
    scope: &Scope<'_>,
    specs: &[ProfileSpec<'_>],
    options: EncodeOptions,
) -> Result<TryVec<u8, Global>, Error> {
    if specs.is_empty() {
        return Err(Error::InvalidInput);
    }
    let log = view.log;
    for (i, spec) in specs.iter().enumerate() {
        let source = log.sample_type(spec.source).ok_or(Error::InvalidInput)?;
        let repeated = specs
            .iter()
            .take(i)
            .any(|earlier| earlier.sample_type == spec.sample_type);
        if repeated || view.string(source.unit) != spec.sample_type.unit() {
            return Err(Error::InvalidInput);
        }
    }
    let mut tables = Tables {
        strings: StringTable::new()?,
        stacks: Numbering::new(),
        links: Numbering::new(),
        attributes: Numbering::new(),
        label_attributes: TryVec::new_in(Global),
        attribute_sets: Numbering::new(),
        row_attributes: IndexMap::new_in(Global),
    };
    // Index 0 of the link table is the empty link.
    tables.links.index(Link::default())?;
    // Every label starts unmapped.
    tables
        .label_attributes
        .try_resize(log.label_count(), &UNMAPPED)
        .map_err(oom)?;
    let start = log.start_ns();
    let mut w = Writer::new(options.max_bytes);
    let mut attribute_ids = TryVec::new_in(Global);
    let mut groups = Numbering::new();
    let mut scratch = Scratch {
        group_of: TryVec::new_in(Global),
        ends: TryVec::new_in(Global),
        values: TryVec::new_in(Global),
        timestamps: TryVec::new_in(Global),
    };

    w.message(1, |w| {
        w.message(1, |w| write_resource(w, resource))?;
        w.message(2, |w| {
            w.message(1, |w| write_scope(w, scope))?;
            for spec in specs {
                let type_index = usize_from(spec.source.index());
                let name = tables.strings.index(spec.sample_type.name())?;
                let unit = tables.strings.index(spec.sample_type.unit())?;
                let period = match spec.period {
                    Some(p) => Some((
                        tables.strings.index(p.name)?,
                        tables.strings.index(p.unit)?,
                        p.value,
                    )),
                    None => None,
                };
                w.message(2, |w| {
                    w.message(1, |w| {
                        w.uint64(1, name)?;
                        w.uint64(2, unit)
                    })?;
                    group_samples(
                        view,
                        type_index,
                        &mut tables,
                        &mut groups,
                        &mut scratch,
                        &mut attribute_ids,
                    )?;
                    let mut group_start = 0;
                    for (identity, &group_end) in groups.iter().zip(scratch.ends.iter()) {
                        let range = group_start..group_end;
                        group_start = group_end;
                        let attributes = usize::try_from(identity.attributes)
                            .ok()
                            .and_then(|set| tables.attribute_sets.get(set))
                            .map_or(&[][..], |set| set.as_slice());
                        let values = scratch.values.get(range.clone()).unwrap_or(&[]);
                        let timestamps = scratch.timestamps.get(range).unwrap_or(&[]);
                        w.message(2, |w| {
                            w.uint64(1, identity.stack)?;
                            w.packed_varints(2, attributes.iter().copied())?;
                            w.uint64(3, identity.link)?;
                            if identity.timed {
                                w.packed_varints(4, values.iter().map(|v| v.cast_unsigned()))?;
                                w.packed_fixed64(5, timestamps)?;
                            } else {
                                let total = values.iter().fold(0_i64, |a, &v| a.saturating_add(v));
                                w.packed_varints(4, core::iter::once(total.cast_unsigned()))?;
                            }
                            Ok(())
                        })?;
                    }
                    w.fixed64(3, start.cast_unsigned())?;
                    w.uint64(4, end_ns.saturating_sub(start).cast_unsigned())?;
                    if let Some((period_name, period_unit, value)) = period {
                        w.message(5, |w| {
                            w.uint64(1, period_name)?;
                            w.uint64(2, period_unit)
                        })?;
                        w.int64(6, value)?;
                    }
                    Ok(())
                })?;
            }
            Ok(())
        })
    })?;

    w.message(2, |w| write_dictionary(w, view, &mut tables))?;
    Ok(w.finish())
}

/// A label whose attribute has not been worked out yet, in
/// [`Tables::label_attributes`].
const UNMAPPED: u64 = u64::MAX;

struct Tables<'p> {
    strings: StringTable<'p>,
    stacks: Numbering<StackIndex>,
    links: Numbering<Link>,
    attributes: Numbering<Attr<'p>>,
    /// Each profile label's attribute index (from 1), 0 if it has no
    /// attribute name, or [`UNMAPPED`].
    label_attributes: TryVec<u64, Global>,
    /// Distinct attribute-index lists, as samples reference them.
    attribute_sets: Numbering<TryVec<u64, Global>>,
    /// A sample's label list to its entry in `attribute_sets`. Lists that
    /// differ only in dropped labels share an entry.
    row_attributes: IndexMap<&'p [u32], u64, Global>,
}

impl<'p> Tables<'p> {
    /// The attribute index (from 1) of a mapping's build id, or 0 if it has
    /// none.
    fn build_id_attribute(&mut self, build_id: &'p str) -> Result<u64, Error> {
        if build_id.is_empty() {
            return Ok(0);
        }
        let attr = Attr {
            key: self.strings.index(BUILD_ID_ATTRIBUTE)?,
            value: AttrValue::Str(build_id),
            unit: 0,
        };
        self.attributes.index1(attr)
    }

    /// The attribute index (from 1) of profile label `label`, or 0 if it is
    /// dropped.
    fn attribute(&mut self, view: View<'p>, label: u32) -> Result<u64, Error> {
        let slot = usize_from(label);
        match self.label_attributes.get(slot) {
            Some(&UNMAPPED) => {}
            Some(&index) => return Ok(index),
            None => return Err(Error::InvalidData),
        }
        let resolved = view.log.label(label).ok_or(Error::InvalidData)?;
        let index = if let Some(name) = attribute_key(view.string(resolved.key)) {
            let (value, unit) = match resolved.value {
                LabelValue::Str(s) => (AttrValue::Str(s), 0),
                LabelValue::Num { value, unit } => (
                    AttrValue::Int(value),
                    self.strings.index(view.string(unit))?,
                ),
            };
            let attr = Attr {
                key: self.strings.index(name)?,
                value,
                unit,
            };
            self.attributes.index1(attr)?
        } else {
            0
        };
        if let Some(cached) = self.label_attributes.get_mut(slot) {
            *cached = index;
        }
        Ok(index)
    }
}

/// What OTLP combines samples by: `{stack_index, set_of(attribute_indices),
/// link_index}`. Timed and untimed samples are kept apart, since a `Sample`
/// has timestamps for all of its values or for none.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct Identity {
    stack: u64,
    attributes: u64,
    link: u64,
    timed: bool,
}

/// Per-sample-type buffers for grouping, reused across types.
struct Scratch {
    /// Each profile sample's group, or `SKIPPED`.
    group_of: TryVec<u32, Global>,
    /// Group `g` is `values[ends[g - 1]..ends[g]]` (from 0 for the first).
    ends: TryVec<usize, Global>,
    values: TryVec<i64, Global>,
    timestamps: TryVec<u64, Global>,
}

/// A sample left out of a type: its value for the type is 0.
const SKIPPED: u32 = u32::MAX;

/// Groups the samples with a nonzero value for `type_index` by their OTLP
/// identity, keeping profile order within each group: a stable counting
/// sort, so timed values stay in the order they were added.
fn group_samples<'p>(
    view: View<'p>,
    type_index: usize,
    tables: &mut Tables<'p>,
    groups: &mut Numbering<Identity>,
    scratch: &mut Scratch,
    attribute_ids: &mut TryVec<u64, Global>,
) -> Result<(), Error> {
    let log = view.log;
    *groups = Numbering::new();
    scratch.group_of.clear();
    // Counts per group first; turned into end offsets below.
    scratch.ends.clear();
    for row in log.rows() {
        if row.values.get(type_index).copied().unwrap_or(0) == 0 {
            scratch.group_of.try_push(SKIPPED).map_err(oom)?;
            continue;
        }
        let attributes = if let Some(&set) = tables.row_attributes.get(row.labels) {
            set
        } else {
            attribute_ids.clear();
            for &label in row.labels {
                let attribute = tables.attribute(view, label)?;
                if attribute != 0 {
                    attribute_ids.try_push(attribute).map_err(oom)?;
                }
            }
            let set = tables
                .attribute_sets
                .index(attribute_ids.try_clone().map_err(oom)?)?;
            tables
                .row_attributes
                .try_insert(row.labels, set)
                .map_err(oom)?;
            set
        };
        let stack = if row.key.stack == StackIndex::ZERO {
            0
        } else {
            tables.stacks.index1(row.key.stack)?
        };
        let identity = Identity {
            stack,
            attributes,
            link: tables.links.index(log.link_at(row.key.link))?,
            timed: row.timestamp_ns != 0,
        };
        let group = groups.index(identity)?;
        let group = u32::try_from(group)
            .ok()
            .filter(|&g| g != SKIPPED)
            .ok_or(Error::Full)?;
        scratch.group_of.try_push(group).map_err(oom)?;
        match scratch.ends.get_mut(usize_from(group)) {
            Some(count) => *count += 1,
            None => scratch.ends.try_push(1).map_err(oom)?,
        }
    }

    // Counts to start offsets; the scatter below advances each to its end.
    let mut total = 0_usize;
    for slot in scratch.ends.iter_mut() {
        let count = *slot;
        *slot = total;
        total += count;
    }
    scratch.values.clear();
    scratch.values.try_resize(total, &0).map_err(oom)?;
    scratch.timestamps.clear();
    scratch.timestamps.try_resize(total, &0).map_err(oom)?;
    for (row, &group) in log.rows().zip(scratch.group_of.iter()) {
        let Some(next) = scratch.ends.get_mut(usize_from(group)) else {
            continue;
        };
        let at = *next;
        *next += 1;
        if let (Some(value), Some(slot), Some(ts)) = (
            row.values.get(type_index),
            scratch.values.get_mut(at),
            scratch.timestamps.get_mut(at),
        ) {
            *slot = *value;
            *ts = row.timestamp_ns.cast_unsigned();
        }
    }
    Ok(())
}

/// Datadog tag names and their OpenTelemetry names.
///
/// A tag named like one of the [`Resource`]'s known fields takes that field's
/// name too, so a tag can never send a field's Datadog name. Tags not listed
/// are resource attributes as-is.
pub const DATADOG_TAGS: &[(&str, &str)] = &[
    ("process_id", "process.pid"),
    ("git.repository_url", "vcs.repository.url.full"),
    ("git.commit.sha", "vcs.ref.head.revision"),
    ("functionname", "faas.name"),
    ("container_name", "container.name"),
    ("ecs_container_name", "container.name"),
    ("image_name", "container.image.name"),
    ("image_tag", "container.image.tags"),
    ("kube_namespace", "k8s.namespace.name"),
    ("pod_name", "k8s.pod.name"),
    ("kube_container_name", "k8s.container.name"),
    ("kube_cluster_name", "k8s.cluster.name"),
    ("kube_deployment", "k8s.deployment.name"),
    ("kube_replica_set", "k8s.replicaset.name"),
    ("kube_stateful_set", "k8s.statefulset.name"),
    ("kube_daemon_set", "k8s.daemonset.name"),
    ("kube_job", "k8s.job.name"),
    ("kube_cronjob", "k8s.cronjob.name"),
    ("kube_node", "k8s.node.name"),
    ("cloud_provider", "cloud.provider"),
    ("region", "cloud.region"),
    ("zone", "cloud.availability_zone"),
    ("task_arn", "aws.ecs.task.arn"),
    ("task_family", "aws.ecs.task.family"),
    ("task_version", "aws.ecs.task.revision"),
];

/// The OTLP resource attribute name of the tag named `key`.
fn tag_key(key: &str) -> &str {
    if let Some(&(_, semconv, _)) = Resource::default()
        .fields()
        .iter()
        .find(|(datadog, _, _)| *datadog == key)
    {
        return semconv;
    }
    DATADOG_TAGS
        .iter()
        .find(|(datadog, _)| *datadog == key)
        .map_or(key, |&(_, semconv)| semconv)
}

/// The resource attributes written so far, so a key is sent at most once:
/// the first value wins, and the known fields are written first.
struct Written<'a>(TryVec<&'a str, Global>);

impl<'a> Written<'a> {
    fn with_capacity(capacity: usize) -> Result<Self, Error> {
        TryVec::try_with_capacity_in(capacity, Global)
            .map(Self)
            .map_err(oom)
    }

    /// Records `key`; false if it was already written.
    fn first(&mut self, key: &'a str) -> Result<bool, Error> {
        if self.0.contains(&key) {
            return Ok(false);
        }
        self.0.try_push(key).map_err(oom)?;
        Ok(true)
    }
}

fn write_resource(w: &mut Writer, resource: &Resource<'_>) -> Result<(), Error> {
    let fields = resource.fields();
    let capacity = fields
        .len()
        .saturating_add(4)
        .saturating_add(resource.tags.len());
    let mut written = Written::with_capacity(capacity)?;
    for (_, key, value) in fields {
        if !value.is_empty() && written.first(key)? {
            key_value(w, 1, key, value)?;
        }
    }
    if resource.process_id != 0 && written.first("process.pid")? {
        w.message(1, |w| {
            w.string(1, "process.pid")?;
            w.message(2, |w| w.int64(3, i64::from(resource.process_id)))
        })?;
    }
    if !resource.runtime_description.is_empty() && written.first("process.runtime.description")? {
        key_value(
            w,
            1,
            "process.runtime.description",
            resource.runtime_description,
        )?;
    }
    if let Ok(inode) = i64::try_from(resource.cgroup_inode)
        && inode != 0
        && written.first("datadog.container.cgroup_inode")?
    {
        w.message(1, |w| {
            w.string(1, "datadog.container.cgroup_inode")?;
            w.message(2, |w| w.int64(3, inode))
        })?;
    }
    if written.first("telemetry.sdk.name")? {
        key_value(w, 1, "telemetry.sdk.name", "datadog")?;
    }
    for &(key, value) in resource.tags {
        let key = tag_key(key);
        if written.first(key)? {
            key_value(w, 1, key, value)?;
        }
    }
    Ok(())
}

/// The instrumentation scope: the profiler, with the caller's attributes.
fn write_scope(w: &mut Writer, scope: &Scope<'_>) -> Result<(), Error> {
    w.string(1, scope.name)?;
    w.string(2, scope.version)?;
    let mut written = Written::with_capacity(scope.attributes.len())?;
    for &(key, value) in scope.attributes {
        if written.first(key)? {
            key_value(w, 3, key, value)?;
        }
    }
    Ok(())
}

/// A `KeyValue` with a string value, as field `field`.
fn key_value(w: &mut Writer, field: u32, key: &str, value: &str) -> Result<(), Error> {
    w.message(field, |w| {
        w.string(1, key)?;
        w.message(2, |w| w.string(1, value))
    })
}

fn write_dictionary<'p>(
    w: &mut Writer,
    view: View<'p>,
    tables: &mut Tables<'p>,
) -> Result<(), Error> {
    let mut locations = Numbering::<LocationIndex>::new();
    let mut mappings = Numbering::<MappingIndex>::new();
    let mut functions = Numbering::<FunctionIndex>::new();

    // stack_table, which numbers the locations it uses. Index 0 is the
    // empty stack.
    w.message(7, |_| Ok(()))?;
    let mut ids = TryVec::new_in(Global);
    for &stack in tables.stacks.iter() {
        ids.clear();
        for &location in view.stacks.resolve(stack).unwrap_or(&[]) {
            let id = if location == LocationIndex::ZERO {
                0
            } else {
                locations.index1(location)?
            };
            ids.try_push(id).map_err(oom)?;
        }
        w.message(7, |w| w.packed_varints(1, ids.iter().copied()))?;
    }

    // location_table, which numbers the mappings and functions it uses.
    w.message(2, |_| Ok(()))?;
    for &location in locations.iter() {
        let location = view.locations.resolve(location).unwrap_or_default();
        let mapping = if location.mapping == MappingIndex::ZERO {
            0
        } else {
            mappings.index1(location.mapping)?
        };
        let function = if location.function == FunctionIndex::ZERO {
            0
        } else {
            functions.index1(location.function)?
        };
        w.message(2, |w| {
            w.uint64(1, mapping)?;
            w.uint64(2, location.address)?;
            if function != 0 || location.line != 0 {
                w.message(3, |w| {
                    w.uint64(1, function)?;
                    w.int64(2, i64::from(location.line))?;
                    w.int64(3, i64::from(location.column))
                })?;
            }
            Ok(())
        })?;
    }

    // mapping_table, which adds its strings and its build ids' attributes.
    w.message(1, |_| Ok(()))?;
    for &mapping in mappings.iter() {
        let mapping = view.mappings.resolve(mapping).unwrap_or_default();
        let filename = tables.strings.index(view.string(mapping.filename))?;
        let build_id = tables.build_id_attribute(view.string(mapping.build_id))?;
        w.message(1, |w| {
            w.uint64(1, mapping.memory_start)?;
            w.uint64(2, mapping.memory_limit)?;
            w.uint64(3, mapping.file_offset)?;
            w.uint64(4, filename)?;
            w.packed_varints(5, core::iter::once(build_id).filter(|&id| id != 0))
        })?;
    }

    // function_table, which adds its strings.
    w.message(3, |_| Ok(()))?;
    for &function in functions.iter() {
        let function = view.functions.resolve(function).unwrap_or_default();
        let name = tables.strings.index(view.string(function.name))?;
        let system_name = tables.strings.index(view.string(function.system_name))?;
        let filename = tables.strings.index(view.string(function.filename))?;
        w.message(3, |w| {
            w.uint64(1, name)?;
            w.uint64(2, system_name)?;
            w.uint64(3, filename)
        })?;
    }

    // link_table; index 0 is the empty link.
    for link in tables.links.iter() {
        w.message(4, |w| {
            if !link.is_empty() {
                w.bytes(1, &link.trace_id)?;
                w.bytes(2, &link.span_id)?;
            }
            Ok(())
        })?;
    }

    // attribute_table; index 0 is the empty attribute.
    w.message(6, |_| Ok(()))?;
    for attr in tables.attributes.iter() {
        w.message(6, |w| {
            w.uint64(1, attr.key)?;
            w.message(2, |w| match attr.value {
                AttrValue::Str(s) => w.string(1, s),
                AttrValue::Int(i) => w.int64(3, i),
            })?;
            w.uint64(3, attr.unit)
        })?;
    }

    // string_table, last: everything above may have added strings.
    for text in tables.strings.iter() {
        w.bytes(5, text.as_bytes())?;
    }
    Ok(())
}
