// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Span eligibility marker lookups backed by [`libdd_trace_semantics`].
//!
//! Eligibility markers (`_dd.top_level` / `_top_level`, `_dd.measured`, `_dd.partial_version`)
//! belong to the span itself, never to its enclosing trace chunk. Callers with a
//! [`libdd_trace_model::ChunkSpanView`] must pass the inner span (`view.span`) rather than the
//! view, because the view's [`Attributes`] implementation falls back to chunk attributes.

use libdd_trace_model::Attributes;
use libdd_trace_semantics::{Concept, lookup_f64, lookup_i64};

/// Returns true if the span's attributes mark it as top-level (`_dd.top_level` / `_top_level`).
///
/// Pass the span itself, never a [`libdd_trace_model::ChunkSpanView`].
#[must_use]
pub fn is_top_level(attrs: &(impl Attributes + ?Sized)) -> bool {
    lookup_i64(attrs, Concept::DD_TOP_LEVEL) == Some(1)
}

/// Returns true if the span's attributes mark it as measured (`_dd.measured`).
///
/// Pass the span itself, never a [`libdd_trace_model::ChunkSpanView`].
#[must_use]
pub fn is_measured(attrs: &(impl Attributes + ?Sized)) -> bool {
    lookup_i64(attrs, Concept::DD_MEASURED) == Some(1)
}

/// Returns true if the span's attributes mark it as a partial snapshot (`_dd.partial_version`).
///
/// Pass the span itself, never a [`libdd_trace_model::ChunkSpanView`].
#[must_use]
pub fn is_partial_snapshot(attrs: &(impl Attributes + ?Sized)) -> bool {
    lookup_f64(attrs, Concept::DD_PARTIAL_VERSION).is_some_and(|v| v >= 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::v04::SpanBytes;

    fn span_with_metrics(metrics: &[(&'static str, f64)]) -> SpanBytes {
        SpanBytes {
            metrics: metrics.iter().map(|&(k, v)| (k.into(), v)).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn top_level_first_readable_integer_wins() {
        assert!(is_top_level(&span_with_metrics(&[("_dd.top_level", 1.0)])));
        assert!(is_top_level(&span_with_metrics(&[("_top_level", 1.0)])));
        // Conflicting pair: `_dd.top_level` precedes `_top_level`, so 0 wins over 1.
        assert!(!is_top_level(&span_with_metrics(&[
            ("_dd.top_level", 0.0),
            ("_top_level", 1.0),
        ])));
        // Fractional first value is skipped by `lookup_i64`, falling through to `_top_level`.
        assert!(is_top_level(&span_with_metrics(&[
            ("_dd.top_level", 1.5),
            ("_top_level", 1.0),
        ])));
        assert!(!is_top_level(&span_with_metrics(&[])));
    }

    #[test]
    fn measured_and_partial_snapshot() {
        assert!(is_measured(&span_with_metrics(&[("_dd.measured", 1.0)])));
        assert!(!is_measured(&span_with_metrics(&[("_dd.measured", 0.0)])));
        assert!(!is_measured(&span_with_metrics(&[("_dd.measured", 1.5)])));
        assert!(!is_measured(&span_with_metrics(&[])));

        assert!(is_partial_snapshot(&span_with_metrics(&[(
            "_dd.partial_version",
            0.0
        )])));
        assert!(is_partial_snapshot(&span_with_metrics(&[(
            "_dd.partial_version",
            2.0
        )])));
        assert!(!is_partial_snapshot(&span_with_metrics(&[(
            "_dd.partial_version",
            -1.0
        )])));
        assert!(!is_partial_snapshot(&span_with_metrics(&[])));
    }
}
