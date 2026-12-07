// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Shared helpers for the V1 → v0.4 attribute downgrade encoders
//! (`msgpack_encoder::v04::span_v1`, `json_log_encoder::span_v1`, `agentless_encoder`).
//!
//! V1 spans carry a unified typed `attributes` map (including nested `Array` and `KeyValueList`
//! values), whereas v0.4 wire formats split attributes into flat `meta` (string), `metrics`
//! (f64), and `meta_struct` (bytes) maps.

use crate::span::TraceData;
use crate::span::v1::AttributeValue;
use std::borrow::{Borrow, Cow};
use std::collections::HashSet;

/// Drops entries whose key was already seen, keeping the first occurrence.
///
/// Two distinct attributes can flatten to the same dotted key (e.g. a literal `"a.0"` alongside
/// an `Array` named `"a"` whose first element also flattens to `"a.0"`). Callers only need to
/// invoke this when at least one nested attribute was flattened.
pub(crate) fn dedup_first_wins<K: AsRef<str>, V>(leaves: &mut Vec<(K, V)>) {
    if leaves.len() <= 1 {
        return;
    }

    let keep: Vec<bool> = {
        let mut seen: HashSet<&str> = HashSet::with_capacity(leaves.len());
        leaves
            .iter()
            .map(|(k, _)| seen.insert(k.as_ref()))
            .collect()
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
/// String and bool values borrow directly from the source span (`Cow::Borrowed`) with zero
/// cloning.
pub(crate) fn flatten_attr_into<'a, T: TraceData>(
    key: &mut String,
    v: &'a AttributeValue<T>,
    meta_out: &mut Vec<(Cow<'a, str>, Cow<'a, str>)>,
    metrics_out: &mut Vec<(Cow<'a, str>, f64)>,
    on_bytes: &mut impl FnMut(Cow<'a, str>, &'a [u8], &mut Vec<(Cow<'a, str>, Cow<'a, str>)>),
) {
    match v {
        AttributeValue::String(s) => {
            meta_out.push((Cow::Owned(key.clone()), Cow::Borrowed(s.borrow())));
        }
        AttributeValue::Bool(b) => {
            meta_out.push((
                Cow::Owned(key.clone()),
                Cow::Borrowed(if *b { "true" } else { "false" }),
            ));
        }
        AttributeValue::Int(i) => {
            metrics_out.push((Cow::Owned(key.clone()), *i as f64));
        }
        AttributeValue::Float(f) => {
            metrics_out.push((Cow::Owned(key.clone()), *f));
        }
        AttributeValue::Bytes(b) => {
            on_bytes(Cow::Owned(key.clone()), b.borrow(), meta_out);
        }
        AttributeValue::Array(items) => {
            let base_len = key.len();
            let mut itoa_buf = itoa::Buffer::new();
            for (i, item) in items.iter().enumerate() {
                key.push('.');
                key.push_str(itoa_buf.format(i));
                flatten_attr_into(key, item, meta_out, metrics_out, on_bytes);
                key.truncate(base_len);
            }
        }
        AttributeValue::KeyValueList(map) => {
            let base_len = key.len();
            for (k, v) in map.defensive_dedup().iter() {
                key.push('.');
                key.push_str(k.borrow());
                flatten_attr_into(key, v, meta_out, metrics_out, on_bytes);
                key.truncate(base_len);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedup_first_wins_preserves_first_occurrence_and_order() {
        let mut v: Vec<(Cow<'_, str>, i32)> = vec![
            (Cow::Borrowed("a"), 1),
            (Cow::Borrowed("b"), 2),
            (Cow::Borrowed("a"), 3),
            (Cow::Borrowed("c"), 4),
            (Cow::Borrowed("b"), 5),
        ];

        dedup_first_wins(&mut v);
        let result: Vec<(&str, i32)> = v.iter().map(|(k, val)| (k.as_ref(), *val)).collect();
        assert_eq!(result, vec![("a", 1), ("b", 2), ("c", 4)]);
    }
}
