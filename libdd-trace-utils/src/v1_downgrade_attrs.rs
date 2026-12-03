// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Shared payload-scoped scratch helpers for the V1 → v0.4 attribute downgrade encoders
//! (`msgpack_encoder::v04::span_v1`, `json_log_encoder::span_v1`, `agentless_encoder`).
//!
//! V1 spans carry a unified typed `attributes` map (including nested `Array` and `KeyValueList`
//! values), whereas v0.4 wire formats split attributes into flat `meta` (string), `metrics`
//! (f64), and `meta_struct` (bytes) maps.
//!
//! Each encoder allocates a single [`V1DowngradeScratch`] once per payload (an 8 KiB heap slab +
//! a reusable dotted-key `String`) and resets it between spans:
//! - Zero call-stack overhead (safe on small FFI/musl thread stacks).
//! - At most one small heap allocation per payload in the common case (zero per-span heap traffic).
//! - Unusually large spans transparently spill to the global allocator without affecting
//!   correctness.

use crate::span::v1::AttributeValue;
use crate::span::TraceData;
use crate::stack_alloc::ScratchBump;
use allocator_api2::vec::Vec as AllocVec;
use std::borrow::{Borrow, Cow};

/// Default size (in bytes) of the single reusable heap slab owned by [`V1DowngradeScratch`].
/// Fits typical scalar and nested spans without spilling while remaining tiny per payload.
const SCRATCH_SLAB_BYTES: usize = 8192;

/// Payload-scoped reusable scratch state for V1 → v0.4 attribute lowering.
///
/// Created once per payload and rewound via [`Self::reset`] between spans. Splitting into
/// disjoint fields (`bump` and `key_buf`) allows holding immutable `&ScratchBump` references in
/// scratch collections while mutating `key_buf` during recursive flattening.
pub(crate) struct V1DowngradeScratch {
    pub(crate) bump: ScratchBump,
    /// Reused across nested attributes and spans; stays empty (0 heap bytes) on scalar-only
    /// payloads.
    pub(crate) key_buf: String,
}

impl V1DowngradeScratch {
    pub(crate) fn new() -> Self {
        Self {
            bump: ScratchBump::with_capacity(SCRATCH_SLAB_BYTES),
            key_buf: String::new(),
        }
    }

    #[inline]
    pub(crate) fn reset(&mut self) {
        self.bump.reset();
    }
}

/// Drops entries whose key was already seen, keeping the first occurrence, using `bump` for
/// temporary bookkeeping instead of the global heap.
///
/// Two distinct attributes can flatten to the same dotted key (e.g. a literal `"a.0"` alongside
/// an `Array` named `"a"` whose first element also flattens to `"a.0"`). Callers only need to
/// invoke this when at least one nested attribute was flattened.
pub(crate) fn dedup_first_wins_in<'s, K: AsRef<str>, V>(
    leaves: &mut AllocVec<(K, V), &'s ScratchBump>,
    bump: &'s ScratchBump,
) {
    if leaves.len() <= 1 {
        return;
    }

    let keep: AllocVec<bool, &'s ScratchBump> = {
        let mut seen =
            hashbrown::HashSet::<&str, hashbrown::DefaultHashBuilder, _>::with_capacity_in(
                leaves.len(),
                bump,
            );
        let mut keep = AllocVec::with_capacity_in(leaves.len(), bump);
        for (k, _) in leaves.iter() {
            keep.push(seen.insert(k.as_ref()));
        }
        keep
    };

    let mut i = 0;
    leaves.retain(|_| {
        let keep_entry = keep.get(i).copied().unwrap_or(false);
        i += 1;
        keep_entry
    });
}

/// Recursively flattens a composite (`Array` / `KeyValueList`) attribute into dotted-key leaf
/// entries for `meta` (string/bool) and `metrics` (int/float), invoking `on_bytes` for any nested
/// `AttributeValue::Bytes` leaf (since each downgrade encoder handles nested bytes differently).
///
/// Dotted keys are allocated in `bump` via [`ScratchBump::alloc_cow_str`] (spilling to an owned
/// `String` only if the slab is exhausted). String and bool values borrow directly from the
/// source span (`Cow::Borrowed`) with zero cloning.
pub(crate) fn flatten_attr_into<'a, 's, T: TraceData>(
    key: &mut String,
    v: &'a AttributeValue<T>,
    bump: &'s ScratchBump,
    meta_out: &mut AllocVec<(Cow<'s, str>, Cow<'a, str>), &'s ScratchBump>,
    metrics_out: &mut AllocVec<(Cow<'s, str>, f64), &'s ScratchBump>,
    on_bytes: &mut impl FnMut(
        Cow<'s, str>,
        &'a [u8],
        &mut AllocVec<(Cow<'s, str>, Cow<'a, str>), &'s ScratchBump>,
    ),
) where
    'a: 's,
{
    match v {
        AttributeValue::String(s) => {
            meta_out.push((bump.alloc_cow_str(key.as_str()), Cow::Borrowed(s.borrow())));
        }
        AttributeValue::Bool(b) => {
            meta_out.push((
                bump.alloc_cow_str(key.as_str()),
                Cow::Borrowed(if *b { "true" } else { "false" }),
            ));
        }
        AttributeValue::Int(i) => {
            metrics_out.push((bump.alloc_cow_str(key.as_str()), *i as f64));
        }
        AttributeValue::Float(f) => {
            metrics_out.push((bump.alloc_cow_str(key.as_str()), *f));
        }
        AttributeValue::Bytes(b) => {
            on_bytes(bump.alloc_cow_str(key.as_str()), b.borrow(), meta_out);
        }
        AttributeValue::Array(items) => {
            let base_len = key.len();
            let mut itoa_buf = itoa::Buffer::new();
            for (i, item) in items.iter().enumerate() {
                key.push('.');
                key.push_str(itoa_buf.format(i));
                flatten_attr_into(key, item, bump, meta_out, metrics_out, on_bytes);
                key.truncate(base_len);
            }
        }
        AttributeValue::KeyValueList(map) => {
            let base_len = key.len();
            for (k, v) in map.defensive_dedup().iter() {
                key.push('.');
                key.push_str(k.borrow());
                flatten_attr_into(key, v, bump, meta_out, metrics_out, on_bytes);
                key.truncate(base_len);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedup_first_wins_in_preserves_first_occurrence_and_order() {
        let scratch = V1DowngradeScratch::new();
        let mut v: AllocVec<(Cow<'_, str>, i32), _> = AllocVec::new_in(&scratch.bump);
        v.push((Cow::Borrowed("a"), 1));
        v.push((Cow::Borrowed("b"), 2));
        v.push((Cow::Borrowed("a"), 3));
        v.push((Cow::Borrowed("c"), 4));
        v.push((Cow::Borrowed("b"), 5));

        dedup_first_wins_in(&mut v, &scratch.bump);
        let result: Vec<(&str, i32)> = v.iter().map(|(k, val)| (k.as_ref(), *val)).collect();
        assert_eq!(result, vec![("a", 1), ("b", 2), ("c", 4)]);
    }
}
