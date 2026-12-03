// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Shared stack-backed scratch helpers for the V1 → v0.4 attribute downgrade encoders
//! (`msgpack_encoder::v04::span_v1`, `json_log_encoder::span_v1`, `agentless_encoder`).
//!
//! V1 spans carry a unified typed `attributes` map (including nested `Array` and `KeyValueList`
//! values), whereas v0.4 wire formats split attributes into flat `meta` (string), `metrics`
//! (f64), and `meta_struct` (bytes) maps. These helpers avoid heap allocations in the common
//! scalar-only case and keep nested flattening / deduplication on the caller's [`StackBump`].

use crate::span::TraceData;
use crate::span::v1::AttributeValue;
use crate::stack_alloc::StackBump;
use allocator_api2::vec::Vec as AllocVec;
use core::mem::MaybeUninit;
use std::borrow::{Borrow, Cow};

/// Inline capacity (in bytes) of [`StackKeyBuf`] before spilling to a heap `String`.
const STACK_KEY_INLINE_BYTES: usize = 256;

/// Stack-backed dotted-key scratch buffer used while recursively flattening nested V1 attributes
/// (`key.0`, `key.a.b`, ...).
///
/// Stays completely on the stack for keys up to [`STACK_KEY_INLINE_BYTES`] bytes and
/// transparently spills to a heap `String` for unusually deep/long keys. `len` and `truncate`
/// remain consistent across a spill so recursive push/truncate frames always unwind cleanly.
pub(crate) struct StackKeyBuf {
    inline: [MaybeUninit<u8>; STACK_KEY_INLINE_BYTES],
    len: usize,
    overflow: Option<String>,
}

impl StackKeyBuf {
    #[inline]
    pub(crate) fn new() -> Self {
        Self {
            inline: [MaybeUninit::uninit(); STACK_KEY_INLINE_BYTES],
            len: 0,
            overflow: None,
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        match &self.overflow {
            Some(s) => s.len(),
            None => self.len,
        }
    }

    #[inline]
    pub(crate) fn as_str(&self) -> &str {
        match &self.overflow {
            Some(s) => s.as_str(),
            None => {
                // SAFETY: `self.inline[..self.len]` is initialized exclusively from valid `&str`
                // slices via `push_str` / `push_dot_str` / `push_dot_usize`, and `truncate` only
                // restores lengths previously returned by `len()` (always UTF-8 char boundaries).
                unsafe {
                    let bytes =
                        core::slice::from_raw_parts(self.inline.as_ptr().cast::<u8>(), self.len);
                    core::str::from_utf8_unchecked(bytes)
                }
            }
        }
    }

    #[inline]
    pub(crate) fn reset_to(&mut self, root: &str) {
        if let Some(s) = &mut self.overflow {
            s.clear();
            s.push_str(root);
        } else {
            self.len = 0;
            self.push_str(root);
        }
    }

    #[inline]
    pub(crate) fn push_str(&mut self, s: &str) {
        if let Some(overflow) = &mut self.overflow {
            overflow.push_str(s);
            return;
        }
        let new_len = self.len.saturating_add(s.len());
        if new_len <= STACK_KEY_INLINE_BYTES {
            // SAFETY: `self.len + s.len() <= STACK_KEY_INLINE_BYTES`, so the destination range
            // is within `self.inline` and does not overlap `s`.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    s.as_ptr(),
                    self.inline.as_mut_ptr().cast::<u8>().add(self.len),
                    s.len(),
                );
            }
            self.len = new_len;
        } else {
            let mut overflow = String::with_capacity(new_len);
            overflow.push_str(self.as_str());
            overflow.push_str(s);
            self.overflow = Some(overflow);
        }
    }

    #[inline]
    pub(crate) fn push_dot_str(&mut self, seg: &str) {
        self.push_str(".");
        self.push_str(seg);
    }

    #[inline]
    pub(crate) fn push_dot_usize(&mut self, idx: usize) {
        let mut buf = itoa::Buffer::new();
        self.push_str(".");
        self.push_str(buf.format(idx));
    }

    /// Truncates the buffer back to `new_len`, which must be a value previously returned by
    /// [`Self::len`] (hence a UTF-8 char boundary).
    #[inline]
    pub(crate) fn truncate(&mut self, new_len: usize) {
        if let Some(overflow) = &mut self.overflow {
            if overflow.is_char_boundary(new_len) {
                overflow.truncate(new_len);
            }
        } else if new_len <= self.len {
            self.len = new_len;
        }
    }
}

/// Drops entries whose key was already seen, keeping the first occurrence, using `stack` for
/// temporary bookkeeping instead of the global heap.
///
/// Two distinct attributes can flatten to the same dotted key (e.g. a literal `"a.0"` alongside
/// an `Array` named `"a"` whose first element also flattens to `"a.0"`). Callers only need to
/// invoke this when at least one nested attribute was flattened.
pub(crate) fn dedup_first_wins_in<'s, K: AsRef<str>, V, const N: usize>(
    leaves: &mut AllocVec<(K, V), &'s StackBump<N>>,
    stack: &'s StackBump<N>,
) {
    if leaves.len() <= 1 {
        return;
    }

    let keep: AllocVec<bool, &'s StackBump<N>> = {
        let mut seen =
            hashbrown::HashSet::<&str, hashbrown::DefaultHashBuilder, _>::with_capacity_in(
                leaves.len(),
                stack,
            );
        let mut keep = AllocVec::with_capacity_in(leaves.len(), stack);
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
/// Dotted keys are allocated inline in `stack` via [`StackBump::alloc_cow_str`] (spilling to an
/// owned `String` only if the inline stack buffer is exhausted). String and bool values borrow
/// directly from the source span (`Cow::Borrowed`) with zero cloning.
pub(crate) fn flatten_attr_into<'a, 's, T: TraceData, const N: usize>(
    key: &mut StackKeyBuf,
    v: &'a AttributeValue<T>,
    stack: &'s StackBump<N>,
    meta_out: &mut AllocVec<(Cow<'s, str>, Cow<'a, str>), &'s StackBump<N>>,
    metrics_out: &mut AllocVec<(Cow<'s, str>, f64), &'s StackBump<N>>,
    on_bytes: &mut impl FnMut(
        Cow<'s, str>,
        &'a [u8],
        &mut AllocVec<(Cow<'s, str>, Cow<'a, str>), &'s StackBump<N>>,
    ),
) where
    'a: 's,
{
    match v {
        AttributeValue::String(s) => {
            meta_out.push((stack.alloc_cow_str(key.as_str()), Cow::Borrowed(s.borrow())));
        }
        AttributeValue::Bool(b) => {
            meta_out.push((
                stack.alloc_cow_str(key.as_str()),
                Cow::Borrowed(if *b { "true" } else { "false" }),
            ));
        }
        AttributeValue::Int(i) => {
            metrics_out.push((stack.alloc_cow_str(key.as_str()), *i as f64));
        }
        AttributeValue::Float(f) => {
            metrics_out.push((stack.alloc_cow_str(key.as_str()), *f));
        }
        AttributeValue::Bytes(b) => {
            on_bytes(stack.alloc_cow_str(key.as_str()), b.borrow(), meta_out);
        }
        AttributeValue::Array(items) => {
            let base_len = key.len();
            for (i, item) in items.iter().enumerate() {
                key.push_dot_usize(i);
                flatten_attr_into(key, item, stack, meta_out, metrics_out, on_bytes);
                key.truncate(base_len);
            }
        }
        AttributeValue::KeyValueList(map) => {
            let base_len = key.len();
            for (k, v) in map.defensive_dedup().iter() {
                key.push_dot_str(k.borrow());
                flatten_attr_into(key, v, stack, meta_out, metrics_out, on_bytes);
                key.truncate(base_len);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stack_key_buf_inline_push_and_truncate() {
        let mut buf = StackKeyBuf::new();
        buf.reset_to("user");
        assert_eq!(buf.as_str(), "user");
        let base = buf.len();

        buf.push_dot_str("flags");
        assert_eq!(buf.as_str(), "user.flags");
        let mid = buf.len();

        buf.push_dot_usize(0);
        assert_eq!(buf.as_str(), "user.flags.0");
        buf.truncate(mid);
        assert_eq!(buf.as_str(), "user.flags");

        buf.push_dot_usize(42);
        assert_eq!(buf.as_str(), "user.flags.42");
        buf.truncate(base);
        assert_eq!(buf.as_str(), "user");
        assert!(buf.overflow.is_none());
    }

    #[test]
    fn stack_key_buf_spills_and_truncates_across_boundary() {
        let mut buf = StackKeyBuf::new();
        let prefix = "a".repeat(250);
        buf.reset_to(&prefix);
        let base = buf.len();
        assert!(buf.overflow.is_none());

        // Pushing 10 bytes pushes total past 256 -> spills to heap `String`.
        buf.push_dot_str("012345678");
        assert!(buf.overflow.is_some());
        assert_eq!(buf.as_str(), format!("{prefix}.012345678"));

        // Truncating back to the pre-spill `base` restores the exact prefix.
        buf.truncate(base);
        assert_eq!(buf.as_str(), prefix);

        buf.push_dot_usize(7);
        assert_eq!(buf.as_str(), format!("{prefix}.7"));
    }

    #[test]
    fn dedup_first_wins_in_preserves_first_occurrence_and_order() {
        let stack = StackBump::<1024>::new();
        let mut v: AllocVec<(Cow<'_, str>, i32), _> = AllocVec::new_in(&stack);
        v.push((Cow::Borrowed("a"), 1));
        v.push((Cow::Borrowed("b"), 2));
        v.push((Cow::Borrowed("a"), 3));
        v.push((Cow::Borrowed("c"), 4));
        v.push((Cow::Borrowed("b"), 5));

        dedup_first_wins_in(&mut v, &stack);
        let result: Vec<(&str, i32)> = v.iter().map(|(k, val)| (k.as_ref(), *val)).collect();
        assert_eq!(result, vec![("a", 1), ("b", 2), ("c", 4)]);
    }
}
