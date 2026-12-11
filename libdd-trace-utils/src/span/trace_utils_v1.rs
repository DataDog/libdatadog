// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Trace-utils functionalities implementation for V1 spans.

use crate::span::TraceData;
use crate::span::trace_utils::DroppedP0Stats;
use crate::span::v1::AttributeValue;
use crate::span::v1::span_pool::PooledTraceChunks;
use libdd_trace_model::{
    Attributes as _, AttributesIter, Span as _, SpanMut, TraceChunkMut, TraceText,
};
use std::collections::HashMap;

/// Span attribute the mini agent must set for the backend to recognize top level span
const TOP_LEVEL_KEY: &str = "_top_level";
const SAMPLING_SINGLE_SPAN_MECHANISM: &str = "_dd.span_sampling.mechanism";
const SAMPLING_ANALYTICS_RATE_KEY: &str = "_dd1.sr.eausr";

fn set_top_level_span<S: SpanMut>(span: &mut S) {
    span.set_attribute(
        S::Text::from_static(TOP_LEVEL_KEY),
        AttributeValue::Float(1.0),
    );
}

/// Updates all the spans top-level attribute.
/// A span is considered top-level if:
///   - it's a root span
///   - OR its parent is unknown (other part of the code, distributed trace)
///   - OR its parent belongs to another service (in that case it's a "local root" being the highest
///     ancestor of other spans belonging to this service and attached to it).
pub fn compute_top_level_span<S: SpanMut>(trace: &mut [S]) {
    let span_id_idx: HashMap<u64, usize> = trace
        .iter()
        .enumerate()
        .map(|(i, span)| (span.span_id(), i))
        .collect();
    let top_level: Vec<usize> = trace
        .iter()
        .enumerate()
        .filter(|(_, span)| {
            span.parent_id() == 0
                || span_id_idx
                    .get(&span.parent_id())
                    .is_none_or(|&parent_idx| trace[parent_idx].service() != span.service())
        })
        .map(|(i, _)| i)
        .collect();
    for i in top_level {
        set_top_level_span(&mut trace[i]);
    }
}

/// Remove spans and chunks, only keeping the ones that may be sampled by the agent.
///
/// Unlike v0.4 (where sampling priority is a per-span metric), v1's `priority` is already a
/// direct field on [`TraceChunk`](crate::span::v1::TraceChunk), so it is read once per chunk
/// instead of being searched for across the chunk's spans.
///
/// # Returns
///
/// The number of P0 traces and spans that were dropped.
pub fn drop_chunks<T: TraceData>(traces: &mut PooledTraceChunks<'_, T>) -> DroppedP0Stats {
    let mut stats = DroppedP0Stats {
        dropped_p0_traces: 0,
        dropped_p0_spans: 0,
    };
    traces.retain_mut(|chunk| drop_p0_spans(chunk, &mut stats));
    stats
}

/// Like [`drop_chunks`], but strict: every chunk whose priority is `<= 0` is dropped, even if it
/// contains an error span or single-span / analyzed-span sampled spans. Chunks with no priority
/// or a positive priority are kept.
pub fn drop_chunks_strict<T: TraceData>(traces: &mut PooledTraceChunks<'_, T>) -> DroppedP0Stats {
    let mut stats = DroppedP0Stats {
        dropped_p0_traces: 0,
        dropped_p0_spans: 0,
    };
    traces.retain_mut(|chunk| drop_non_positive_priority(chunk, &mut stats));
    stats
}

/// Returns false (counting the chunk in `stats`) if `chunk` has a priority `<= 0`.
fn drop_non_positive_priority<C: TraceChunkMut>(chunk: &mut C, stats: &mut DroppedP0Stats) -> bool {
    if chunk.priority().is_none_or(|p| p > 0) {
        return true;
    }
    stats.dropped_p0_traces += 1;
    stats.dropped_p0_spans += chunk.spans().count();
    false
}

/// Drops the spans of `chunk` the agent won't sample, returning false if the whole chunk should
/// be dropped. Dropped traces and spans are counted in `stats`.
fn drop_p0_spans<C>(chunk: &mut C, stats: &mut DroppedP0Stats) -> bool
where
    C: TraceChunkMut,
    C::Span: AttributesIter,
{
    // ErrorSampler
    if chunk.spans().any(|s| s.is_error()) {
        // We send chunks containing an error
        return true;
    }

    // PrioritySampler and NoPrioritySampler. Decide on priority; `dropped_trace` is agent-owned,
    // see `TraceChunk::dropped_trace`.
    if chunk.priority().is_none_or(|p| p > 0) {
        // We send chunks with positive priority or no priority
        return true;
    }

    // SingleSpanSampler and AnalyzedSpansSampler
    // Keep only the spans sampled by single-span sampling or analyzed spans, even if the
    // chunk is dropped.
    let mut kept = 0;
    chunk.retain_spans(|span| {
        let keep = span.attribute_f64(SAMPLING_SINGLE_SPAN_MECHANISM) == Some(8.0)
            || span.has_attribute(SAMPLING_ANALYTICS_RATE_KEY);
        if keep {
            kept += 1;
        } else {
            stats.dropped_p0_spans += 1;
        }
        keep
    });
    if kept == 0 {
        // If no spans were sampled we can drop the whole chunk
        stats.dropped_p0_traces += 1;
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::trace_utils::get_root_span_index;
    use crate::span::v1::{SpanBytes, TraceChunkBytes};

    const MEASURED_KEY: &str = "_dd.measured";
    const PARTIAL_VERSION_KEY: &str = "_dd.partial_version";

    fn create_test_span(is_top_level: bool) -> SpanBytes {
        let mut span = SpanBytes {
            service: "test-service".into(),
            name: "test_name".into(),
            resource: "test-resource".into(),
            ..Default::default()
        };
        if is_top_level {
            span.attributes
                .insert("_top_level".into(), AttributeValue::Float(1.0));
        }
        span
    }

    fn create_test_span_with_ids(span_id: u64, parent_id: u64) -> SpanBytes {
        SpanBytes {
            service: "test-service".into(),
            name: "test_name".into(),
            resource: "test-resource".into(),
            span_id,
            parent_id,
            ..Default::default()
        }
    }

    #[test]
    fn test_has_top_level() {
        let top_level_span = create_test_span(true);
        let not_top_level_span = create_test_span(false);
        assert!(top_level_span.has_top_level());
        assert!(!not_top_level_span.has_top_level());
    }

    #[test]
    fn test_is_measured() {
        let mut measured_span = create_test_span(true);
        measured_span
            .attributes
            .insert(MEASURED_KEY.into(), AttributeValue::Float(1.0));
        let not_measured_span = create_test_span(true);
        assert!(measured_span.is_measured());
        assert!(!not_measured_span.is_measured());
    }

    #[test]
    fn test_is_partial_snapshot() {
        let mut partial_span = create_test_span(false);
        partial_span
            .attributes
            .insert(PARTIAL_VERSION_KEY.into(), AttributeValue::Int(2));
        let not_partial_span = create_test_span(false);
        assert!(partial_span.is_partial_snapshot());
        assert!(!not_partial_span.is_partial_snapshot());
    }

    #[test]
    fn test_compute_top_level() {
        let mut span_with_different_service = create_test_span_with_ids(5, 2);
        span_with_different_service.service = "another_service".into();
        let mut trace = vec![
            // Root span, should be marked as top-level
            create_test_span_with_ids(1, 0),
            // Should not be marked as top-level
            create_test_span_with_ids(2, 1),
            // No parent in local trace, should be marked as top-level
            create_test_span_with_ids(4, 3),
            // Parent belongs to another service, should be marked as top-level
            span_with_different_service,
        ];

        compute_top_level_span(trace.as_mut_slice());

        let spans_marked_as_top_level: Vec<u64> = trace
            .iter()
            .filter_map(|span| span.has_top_level().then_some(span.span_id))
            .collect();
        assert_eq!(spans_marked_as_top_level, [1, 4, 5]);
    }

    #[test]
    fn test_get_root_span_index_from_complete_trace() {
        let trace = vec![
            create_test_span_with_ids(1, 0),
            create_test_span_with_ids(2, 1),
            create_test_span_with_ids(3, 1),
        ];
        assert_eq!(get_root_span_index(&trace).unwrap(), 0);
    }

    #[test]
    fn test_get_root_span_index_root_last() {
        let trace = vec![
            create_test_span_with_ids(2, 1),
            create_test_span_with_ids(3, 1),
            create_test_span_with_ids(1, 0),
        ];
        assert_eq!(get_root_span_index(&trace).unwrap(), 2);
    }

    #[test]
    fn test_get_root_span_index_from_partial_trace() {
        // No span has parent_id == 0, but span 1's parent (99) isn't in the trace.
        let trace = vec![
            create_test_span_with_ids(1, 99),
            create_test_span_with_ids(2, 1),
        ];
        assert_eq!(get_root_span_index(&trace).unwrap(), 0);
    }

    #[cfg_attr(
        miri,
        ignore = "empty-trace index error path; no span constructed, no unsafe in path"
    )]
    #[test]
    fn test_get_root_span_index_empty_trace_errors() {
        let trace: Vec<SpanBytes> = vec![];
        assert!(get_root_span_index(&trace).is_err());
    }

    fn chunk_with_spans(priority: Option<i32>, spans: Vec<SpanBytes>) -> TraceChunkBytes {
        TraceChunkBytes {
            priority,
            spans,
            ..Default::default()
        }
    }

    #[test]
    fn test_drop_chunks() {
        let chunk_with_priority = chunk_with_spans(
            Some(1),
            vec![
                SpanBytes {
                    span_id: 1,
                    ..Default::default()
                },
                SpanBytes {
                    span_id: 2,
                    parent_id: 1,
                    ..Default::default()
                },
            ],
        );
        let chunk_with_null_priority = chunk_with_spans(
            Some(0),
            vec![
                SpanBytes {
                    span_id: 1,
                    ..Default::default()
                },
                SpanBytes {
                    span_id: 2,
                    parent_id: 1,
                    ..Default::default()
                },
            ],
        );
        let chunk_without_priority = chunk_with_spans(
            None,
            vec![
                SpanBytes {
                    span_id: 1,
                    ..Default::default()
                },
                SpanBytes {
                    span_id: 2,
                    parent_id: 1,
                    ..Default::default()
                },
            ],
        );
        let chunk_with_negative_priority = chunk_with_spans(
            Some(-1),
            vec![
                SpanBytes {
                    span_id: 1,
                    ..Default::default()
                },
                SpanBytes {
                    span_id: 2,
                    parent_id: 1,
                    ..Default::default()
                },
            ],
        );
        let chunk_with_error = chunk_with_spans(
            Some(0),
            vec![
                SpanBytes {
                    span_id: 1,
                    error: true,
                    ..Default::default()
                },
                SpanBytes {
                    span_id: 2,
                    parent_id: 1,
                    ..Default::default()
                },
            ],
        );
        let chunk_with_a_single_span = chunk_with_spans(
            Some(0),
            vec![
                SpanBytes {
                    span_id: 1,
                    ..Default::default()
                },
                SpanBytes {
                    span_id: 2,
                    parent_id: 1,
                    attributes: vec![(
                        SAMPLING_SINGLE_SPAN_MECHANISM.into(),
                        AttributeValue::Float(8.0),
                    )]
                    .into(),
                    ..Default::default()
                },
            ],
        );
        // v1 tracers may send the mechanism as a native integer.
        let chunk_with_a_single_span_int_mechanism = chunk_with_spans(
            Some(0),
            vec![
                SpanBytes {
                    span_id: 1,
                    ..Default::default()
                },
                SpanBytes {
                    span_id: 2,
                    parent_id: 1,
                    attributes: vec![(
                        SAMPLING_SINGLE_SPAN_MECHANISM.into(),
                        AttributeValue::Int(8),
                    )]
                    .into(),
                    ..Default::default()
                },
            ],
        );
        let chunk_with_analyzed_span = chunk_with_spans(
            Some(0),
            vec![
                SpanBytes {
                    span_id: 1,
                    ..Default::default()
                },
                SpanBytes {
                    span_id: 2,
                    parent_id: 1,
                    attributes: vec![(
                        SAMPLING_ANALYTICS_RATE_KEY.into(),
                        AttributeValue::Float(1.0),
                    )]
                    .into(),
                    ..Default::default()
                },
            ],
        );

        let chunks_and_expected_sampled_spans = vec![
            (chunk_with_priority, 2),
            (chunk_with_null_priority, 0),
            (chunk_without_priority, 2),
            (chunk_with_negative_priority, 0),
            (chunk_with_error, 2),
            (chunk_with_a_single_span, 1),
            (chunk_with_a_single_span_int_mechanism, 1),
            (chunk_with_analyzed_span, 1),
        ];

        for (chunk, expected_count) in chunks_and_expected_sampled_spans.into_iter() {
            let mut traces = PooledTraceChunks::unpooled(vec![chunk]);
            drop_chunks(&mut traces);

            if expected_count == 0 {
                assert!(traces.is_empty());
            } else {
                assert_eq!(traces[0].spans.len(), expected_count);
            }
        }
    }

    #[test]
    fn test_drop_chunks_ignores_dropped_trace() {
        // `dropped_trace` is agent-owned output (the agent sets it from its own sampling
        // decision), so it must not drop a chunk its priority would keep. Zero and negative
        // priorities are dropped either way and covered by `test_drop_chunks`.
        for priority in [Some(1), None] {
            let mut chunk = chunk_with_spans(
                priority,
                vec![SpanBytes {
                    span_id: 1,
                    ..Default::default()
                }],
            );
            chunk.dropped_trace = true;

            let mut traces = PooledTraceChunks::unpooled(vec![chunk]);
            drop_chunks(&mut traces);
            assert_eq!(traces.len(), 1, "priority={priority:?}");
        }
    }

    #[test]
    fn test_drop_chunks_strict() {
        let spans = || {
            vec![
                SpanBytes {
                    span_id: 1,
                    error: true,
                    ..Default::default()
                },
                SpanBytes {
                    span_id: 2,
                    parent_id: 1,
                    ..Default::default()
                },
            ]
        };
        for (priority, lenient_keeps, strict_keeps) in [
            (Some(1), true, true),
            (None, true, true),
            (Some(0), true, false), // error chunk: kept by `drop_chunks` only
            (Some(-1), true, false),
        ] {
            let mut traces = PooledTraceChunks::unpooled(vec![chunk_with_spans(priority, spans())]);
            drop_chunks(&mut traces);
            assert_eq!(!traces.is_empty(), lenient_keeps, "{priority:?}");

            let mut traces = PooledTraceChunks::unpooled(vec![chunk_with_spans(priority, spans())]);
            let stats = drop_chunks_strict(&mut traces);
            assert_eq!(!traces.is_empty(), strict_keeps, "{priority:?}");
            if !strict_keeps {
                assert_eq!(stats.dropped_p0_traces, 1);
                assert_eq!(stats.dropped_p0_spans, 2);
            }
        }
    }
}
