// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! pprof (`perftools.profiles.Profile`), as the Datadog intake takes it.
//!
//! Samples are grouped here, since the profile never merges them: samples
//! with the same stack, labels and trace context and no timestamp become one
//! pprof sample whose values are the sums. A timestamped sample stays its own
//! pprof sample, with an `end_timestamp_ns` label.
//!
//! Trace context becomes labels: `span id` and `local root span id` (as
//! numbers), and `trace endpoint` when the local root span has one. The trace
//! id has no place in pprof and is dropped.

use super::proto::Writer;
use super::{EncodeOptions, Numbering, Period, StringTable, oom, wide};
use crate::collections::alloc::Global;
use crate::collections::index_map::IndexMap;
use crate::collections::vec::TryVec;
use crate::error::Error;
use crate::profile::{LabelValue, Profile, RawRow, SampleKey, View};
use crate::tables::{
    Function, FunctionIndex, Location, LocationIndex, Mapping, MappingIndex, Resolve,
};

/// Encodes `profile`, which ends at `end_ns` (Unix nanoseconds).
///
/// # Errors
///
/// [`Error::Full`] if the output would exceed `options.max_bytes`, and
/// [`Error::OutOfMemory`].
pub fn encode<S, F, M, L, K>(
    profile: &Profile<S, F, M, L, K>,
    end_ns: i64,
    period: Option<Period<'_>>,
    options: EncodeOptions,
) -> Result<TryVec<u8, Global>, Error>
where
    S: Resolve<str>,
    F: Resolve<Function>,
    M: Resolve<Mapping>,
    L: Resolve<Location>,
    K: Resolve<[LocationIndex]>,
{
    encode_view(profile.view(), end_ns, period, options)
}

/// The profile's samples, grouped as pprof writes them.
struct Groups<'p> {
    /// The first profile sample of each group: its stack, labels and trace
    /// context are the group's.
    groups: TryVec<RawRow<'p>, Global>,
    /// `width` values per group.
    sums: TryVec<i64, Global>,
}

/// Groups untimed samples by stack, labels and trace context, summing their
/// values; each timed sample is a group of its own.
fn group<'p>(view: View<'p>, width: usize) -> Result<Groups<'p>, Error> {
    // Each untimed key's group, by its position in `groups`.
    let mut untimed = IndexMap::<(SampleKey, &'p [u32]), usize, Global>::new_in(Global);
    let mut groups = Groups {
        groups: TryVec::new_in(Global),
        sums: TryVec::new_in(Global),
    };
    for row in view.log.rows() {
        let existing = if row.timestamp_ns == 0 {
            untimed.get(&(row.key, row.labels)).copied()
        } else {
            None
        };
        let group = if let Some(group) = existing {
            group
        } else {
            // A new group: the first of its key, or a timed sample.
            let group = groups.groups.len();
            let end = groups.sums.len().checked_add(width).ok_or(Error::Full)?;
            groups.groups.try_reserve(1).map_err(oom)?;
            groups.sums.try_resize(end, &0).map_err(oom)?;
            if row.timestamp_ns == 0 {
                untimed
                    .try_insert((row.key, row.labels), group)
                    .map_err(oom)?;
            }
            // Capacity was reserved above.
            let _ = groups.groups.push_within_capacity(row);
            group
        };
        let start = group.checked_mul(width).ok_or(Error::Full)?;
        if let Some(sums) = groups.sums.get_mut(start..) {
            for (sum, value) in sums.iter_mut().zip(row.values) {
                *sum = sum.saturating_add(*value);
            }
        }
    }
    Ok(groups)
}

#[allow(
    clippy::too_many_lines,
    reason = "one pass that mirrors the message layout"
)]
fn encode_view(
    view: View<'_>,
    end_ns: i64,
    period: Option<Period<'_>>,
    options: EncodeOptions,
) -> Result<TryVec<u8, Global>, Error> {
    let log = view.log;
    let mut strings = StringTable::new()?;
    let mut locations = Numbering::<LocationIndex>::new();
    let mut mappings = Numbering::<MappingIndex>::new();
    let mut functions = Numbering::<FunctionIndex>::new();
    let mut w = Writer::new(options.max_bytes);

    for sample_type in log.sample_types() {
        let name = strings.index(view.string(sample_type.name))?;
        let unit = strings.index(view.string(sample_type.unit))?;
        w.message(1, |w| {
            w.uint64(1, name)?;
            w.uint64(2, unit)
        })?;
    }

    let period = match period {
        Some(p) => Some((strings.index(p.name)?, strings.index(p.unit)?, p.value)),
        None => None,
    };

    let span_id = strings.index("span id")?;
    let local_root = strings.index("local root span id")?;
    let endpoint_key = strings.index("trace endpoint")?;
    let timestamp_key = strings.index("end_timestamp_ns")?;
    let width = log.sample_types().len();
    let groups = group(view, width)?;
    let mut ids = TryVec::new_in(Global);
    let mut labels = TryVec::new_in(Global);
    for (index, &row) in groups.groups.iter().enumerate() {
        let values = index
            .checked_mul(width)
            .and_then(|start| groups.sums.get(start..start.checked_add(width)?))
            .unwrap_or(&[]);
        ids.clear();
        labels.clear();
        for &location in view.stacks.resolve(row.key.stack).unwrap_or(&[]) {
            ids.try_push(locations.index1(location)?).map_err(oom)?;
        }
        let local_root_span_id = row.key.local_root_span_id();
        let endpoint = log
            .endpoint(local_root_span_id)
            .map(|endpoint| strings.index(endpoint))
            .transpose()?;
        for &label in row.labels {
            let Some(label) = log.label(label) else {
                continue;
            };
            let key = strings.index(view.string(label.key))?;
            let value = match label.value {
                LabelValue::Str(s) => (strings.index(s)?, 0, 0),
                LabelValue::Num { value, unit } => (0, value, strings.index(view.string(unit))?),
            };
            labels.try_push((key, value)).map_err(oom)?;
        }
        let link = log.link_at(row.key.link);
        w.message(2, |w| {
            w.packed_varints(1, ids.iter().copied())?;
            w.packed_varints(2, values.iter().map(|v| v.cast_unsigned()))?;
            for &(key, (s, num, unit)) in &labels {
                label(w, key, s, num, unit)?;
            }
            if !link.is_empty() {
                label(w, span_id, 0, link.span_id_u64().cast_signed(), 0)?;
            }
            if local_root_span_id != 0 {
                label(w, local_root, 0, local_root_span_id.cast_signed(), 0)?;
            }
            if let Some(endpoint) = endpoint {
                label(w, endpoint_key, endpoint, 0, 0)?;
            }
            if row.timestamp_ns != 0 {
                label(w, timestamp_key, 0, row.timestamp_ns, 0)?;
            }
            Ok(())
        })?;
    }

    for (index, &location) in locations.iter().enumerate() {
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
        let id = wide(index)?.saturating_add(1);
        w.message(4, |w| {
            w.uint64(1, id)?;
            w.uint64(2, mapping)?;
            w.uint64(3, location.address)?;
            if function != 0 || location.line != 0 {
                w.message(4, |w| {
                    w.uint64(1, function)?;
                    w.int64(2, i64::from(location.line))?;
                    w.int64(3, i64::from(location.column))
                })?;
            }
            Ok(())
        })?;
    }

    for (index, &mapping) in mappings.iter().enumerate() {
        let mapping = view.mappings.resolve(mapping).unwrap_or_default();
        let filename = strings.index(view.string(mapping.filename))?;
        let build_id = strings.index(view.string(mapping.build_id))?;
        let id = wide(index)?.saturating_add(1);
        w.message(3, |w| {
            w.uint64(1, id)?;
            w.uint64(2, mapping.memory_start)?;
            w.uint64(3, mapping.memory_limit)?;
            w.uint64(4, mapping.file_offset)?;
            w.uint64(5, filename)?;
            w.uint64(6, build_id)
        })?;
    }

    for (index, &function) in functions.iter().enumerate() {
        let function = view.functions.resolve(function).unwrap_or_default();
        let name = strings.index(view.string(function.name))?;
        let system_name = strings.index(view.string(function.system_name))?;
        let filename = strings.index(view.string(function.filename))?;
        let id = wide(index)?.saturating_add(1);
        w.message(5, |w| {
            w.uint64(1, id)?;
            w.uint64(2, name)?;
            w.uint64(3, system_name)?;
            w.uint64(4, filename)
        })?;
    }

    for text in strings.iter() {
        w.bytes(6, text.as_bytes())?;
    }
    w.int64(9, log.start_ns())?;
    w.int64(10, end_ns.saturating_sub(log.start_ns()))?;
    if let Some((name, unit, value)) = period {
        w.message(11, |w| {
            w.uint64(1, name)?;
            w.uint64(2, unit)
        })?;
        w.int64(12, value)?;
    }
    Ok(w.finish())
}

fn label(w: &mut Writer, key: u64, s: u64, num: i64, unit: u64) -> Result<(), Error> {
    w.message(3, |w| {
        w.uint64(1, key)?;
        w.uint64(2, s)?;
        w.int64(3, num)?;
        w.uint64(4, unit)
    })
}
