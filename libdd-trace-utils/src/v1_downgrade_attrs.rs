// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! V1 spans carry a unified typed `attributes` map (including nested `Array` and `KeyValueList`
//! values), whereas v0.4 wire formats split attributes into flat `meta` (string), `metrics` (f64),
//! and `meta_struct` (bytes) maps. This module provides shared scratch memory helpers for
//! downgrading from V1 to v0.4 (`msgpack_encoder::v04::span_v1`, `json_log_encoder::span_v1`,
//! `agentless_encoder`).
//!
//! Each encoder allocates a single [`V1DowngradeScratch`] once per payload (currently an 8 KiB heap
//! slab and a reusable dotted-key `String`) and resets it between spans.

use crate::span::TraceData;
use crate::span::v1::AttributeValue;
use crate::stack_alloc::ScratchBump;
use allocator_api2::vec::Vec as AllocVec;
use std::borrow::{Borrow, Cow};

/// Default size (in bytes) of the single reusable heap slab owned by [`V1DowngradeScratch`].
/// Fits typical scalar and nested spans without spilling while remaining tiny per payload.
const SCRATCH_SLAB_BYTES: usize = 8192;

/// Upfront per-span capacity bounds for metrics and meta in [`FlattenedAttrs`].
///
/// Together, the maximum upfront reservation is `32 * 48 B + 16 * 32 B = 2 KiB` (25% of
/// [`SCRATCH_SLAB_BYTES`] on 64-bit), leaving the rest of the slab for dotted keys, `meta_struct`
/// buffers, and dedup sets.
const MAX_INITIAL_META_CAP: usize = 32;
const MIN_INITIAL_METRICS_CAP: usize = 4;
const MAX_INITIAL_METRICS_CAP: usize = 16;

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

/// Slab-backed vector of lowered `meta` leaves.
pub(crate) type MetaLeaves<'a, 's> = AllocVec<(Cow<'s, str>, Cow<'a, str>), &'s ScratchBump>;

/// Slab-backed vector of lowered `metrics` leaves.
pub(crate) type MetricsLeaves<'s> = AllocVec<(Cow<'s, str>, f64), &'s ScratchBump>;

/// Per-span attribute accumulator backed by a [`V1DowngradeScratch`].
///
/// - `'a`: lifetime of the input (span/chunk/payload) from which data is borrowed.
/// - `'s`: lifetime of the reusable scratch memory: the slab bump-allocator and the key buffer.
pub(crate) struct FlattenedAttrs<'a, 's> {
    /// The scratch allocator used for temporary structures (vectors, hashsets, etc.)
    pub(crate) bump: &'s ScratchBump,
    /// A scratch buffer to accumulate nested attributes into a flat dotted key.
    key_buf: &'s mut String,
    /// Flattened meta leaves.
    pub(crate) meta: MetaLeaves<'a, 's>,
    /// Flattened metrics leaves.
    pub(crate) metrics: MetricsLeaves<'s>,
    /// If we've seend actually nested attributes (arrays or key value lists) so far. If not, we've
    /// seen only scalars and we can avoid unneeded work, typically deduplication.
    had_nested: bool,
}

impl<'a, 's> FlattenedAttrs<'a, 's>
where
    'a: 's,
{
    /// Creates a new per-span accumulator backed by `scratch`, pre-sizing `meta` and `metrics`
    /// inside `scratch.bump`.
    ///
    /// # Presizing
    ///
    /// We prefery to slightly over-commit memory, since we use a scratch bump-allocator: growing a
    /// vec that is not at the end of the allocation will leave holes that will be lost forever and
    /// the memory is reclaimed cheaply after processing this span. So in general, overcommitting is
    /// cheaper than growing.
    ///
    /// In typical APM spans, most attributes are string/bool (`meta`), while numeric attributes
    /// (`metrics`) are a small fraction (from a few percents usually to a couple dozen percents in
    /// "worst cases"). Taking that into consideration:
    ///
    /// - `meta` reserves `total_attrs` capped at [`MAX_INITIAL_META_CAP`], covering typical spans
    ///   without reallocating while preventing wide spans from immediately overflowing the slab.
    /// - `metrics` reserves `total_attrs / 4` clamped to `[MIN_INITIAL_METRICS_CAP,
    ///   MAX_INITIAL_METRICS_CAP]`, avoiding reallocations on small spans with a few numeric
    ///   attributes while keeping reservation proportional to the string-heavy skew.
    pub(crate) fn new(scratch: &'s mut V1DowngradeScratch, total_attrs: usize) -> Self {
        let V1DowngradeScratch { bump, key_buf } = scratch;
        let meta_cap = total_attrs.min(MAX_INITIAL_META_CAP);
        let metrics_cap = (total_attrs / 4)
            .clamp(MIN_INITIAL_METRICS_CAP, MAX_INITIAL_METRICS_CAP)
            .min(total_attrs);

        Self {
            bump,
            key_buf,
            meta: AllocVec::with_capacity_in(meta_cap, bump),
            metrics: AllocVec::with_capacity_in(metrics_cap, bump),
            had_nested: false,
        }
    }

    /// Recursively flattens a composite attribute (array or key-value list) under `key` into leaf
    /// entries with a single dot-separated key in `self.meta` and `self.metrics`, and marks
    /// `self.had_nested = true`.
    ///
    /// - [AttributeValue::Array] elements become `<key>.0`, `<key>.1`, ...
    /// - [AttributeValue::KeyValueList] members become `<key>.<member>` (recursively for nested
    ///   composites).
    /// - Scalars are leaves in their own right and emit a single entry under `key`.
    ///
    /// # `on_bytes`
    ///
    /// The `on_bytes` closure is invoked whenever recursion reaches a nested
    /// `AttributeValue::Bytes` leaf. Arguments:
    ///
    /// - `key: Cow<'s, str>` is the flattened dotted key.
    /// - `bytes: &'a [u8]` is the raw byte slice borrowed from the source attribute.
    /// - `meta: &mut MetaLeaves<'a, 's>` is a mutable reference to `self.meta`.
    ///
    /// Each downgrade encoder handles nested bytes differently. `on_bytes` still lets us share
    /// [Self::flatten_attr].
    ///
    /// # Examples
    ///
    /// ```text
    /// key="a",    v=KeyValueList{b: "v"}        =>  meta    += ("a.b", "v")
    ///
    /// key="list", v=Array[String("x"), Int(2)]  =>  meta    += ("list.0", "x")
    ///                                               metrics += ("list.1", 2.0)
    /// ```
    pub(crate) fn flatten_attr<T: TraceData>(
        &mut self,
        key: &str,
        v: &'a AttributeValue<T>,
        on_bytes: &mut impl FnMut(Cow<'s, str>, &'a [u8], &mut MetaLeaves<'a, 's>),
    ) {
        self.had_nested = true;

        self.key_buf.clear();
        self.key_buf.push_str(key);

        flatten_attr_into(
            self.key_buf,
            v,
            self.bump,
            &mut self.meta,
            &mut self.metrics,
            on_bytes,
        );
    }

    /// Like [`Self::flatten_attr`], but seeds the root key as `<parent>.<member>` in `key_buf`
    /// without allocating a temporary `String`.
    pub(crate) fn flatten_member_attr<T: TraceData>(
        &mut self,
        parent: &str,
        member: &str,
        v: &'a AttributeValue<T>,
        on_bytes: &mut impl FnMut(Cow<'s, str>, &'a [u8], &mut MetaLeaves<'a, 's>),
    ) {
        self.had_nested = true;

        self.key_buf.clear();
        self.key_buf.push_str(parent);
        self.key_buf.push('.');
        self.key_buf.push_str(member);

        flatten_attr_into(
            self.key_buf,
            v,
            self.bump,
            &mut self.meta,
            &mut self.metrics,
            on_bytes,
        );
    }

    /// Deduplicates [Self::meta] and [Self::metrics] in place (first-seen key wins) via
    /// [`dedup_first_wins_in`] when at least one nested attribute was flattened
    /// ([`Self::had_nested`]). No-op on scalar-only spans, whose merged keys are already unique.
    pub(crate) fn dedup_if_needed(&mut self) {
        if self.had_nested {
            dedup_first_wins_in(&mut self.meta, self.bump);
            dedup_first_wins_in(&mut self.metrics, self.bump);
        }
    }

    /// Consumes the accumulator and returns the lowered `(meta, metrics)` leaf vectors.
    pub(crate) fn into_leaves(self) -> (MetaLeaves<'a, 's>, MetricsLeaves<'s>) {
        (self.meta, self.metrics)
    }

    /// If we've processed nested attributes (arrays or key-value lists) so far. Some encoders might
    /// use this knowledge to avoid unneeded work on their side (besides what [FlattenedAttrs] does
    /// already).
    pub(crate) fn had_nested(&self) -> bool {
        self.had_nested
    }
}

/// Drops entries whose key was already seen, keeping the first occurrence and preserving order,
/// using `bump` for temporary allocation (hash set).
///
/// Two distinct attributes can flatten to the same dotted key (e.g. a literal `"a.0"` attribute
/// alongside an `Array` named `"a"` whose first element also flattens to `"a.0"`). Wire formats
/// such as msgpack and JSON do not forbid duplicate map keys, nor do they define decoder
/// precedence for them, so we enforce "each key written at most once" ourselves rather than
/// leaving it to chance. Callers only need to invoke this when at least one nested attribute was
/// flattened.
pub(crate) fn dedup_first_wins_in<'s, K: AsRef<str>, V>(
    leaves: &mut AllocVec<(K, V), &'s ScratchBump>,
    bump: &'s ScratchBump,
) {
    if leaves.len() <= 1 {
        return;
    }

    // Same two-pass technique as `VecMap::dedup`: collect a keep/drop bitmap using borrowed
    // `&str`s (no per-key clone), then `retain` in place (no full re-collect into a new vector).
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

/// Low-level recursive function backing [`FlattenedAttrs::flatten_attr`].
///
/// Flattens `v` into dotted-key leaf entries for `meta_out` (strings and bools) and `metrics_out`
/// (numbers), using `key` as a reusable string buffer. `key` is appended on the way down and
/// truncated back on the way up, so it is unchanged once the call returns.
///
/// Dotted keys are allocated in `bump` via [`ScratchBump::alloc_cow_str`]. [AttributeValue::Bytes]
/// leaves are handed to `on_bytes` as `(dotted_key, raw_bytes, meta_out)` (see
/// [`FlattenedAttrs::flatten_attr`]).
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
            // Reuse `key`'s buffer across siblings instead of allocating a new `String` per
            // recursion level. Append the suffix, recurse, then truncate back before the next
            // sibling. Only leaves materialize their dotted key in `bump`.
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
