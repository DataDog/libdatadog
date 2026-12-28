// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Trace-utils functionalities implementation for tinybytes based spans

use tracing::debug;

use crate::span::span_pool::PooledChunks;

use super::{SpanText, TraceData, v04::Span};
use rustc_hash::FxHashSet;
use std::collections::HashMap;

/// Span metric the mini agent must set for the backend to recognize top level span
const TOP_LEVEL_KEY: &str = "_top_level";
/// Span metric the tracer sets to denote a top level span
#[cfg(test)]
const TRACER_TOP_LEVEL_KEY: &str = "_dd.top_level";
#[cfg(test)]
const MEASURED_KEY: &str = "_dd.measured";

/// Key declaring whether a Datadog SDK exported a trace over OTLP (`"true"`) or natively
/// (`"false"`). An absent key means the producer predates the marker.
///
/// Where it is carried depends on the transport:
/// - Native export (agent or agentless): span meta on the first span of each trace chunk, set to
///   `"false"` by the trace exporter.
/// - OTLP export: a resource attribute set to `"true"` by the OTLP encoder. Span-level occurrences
///   are stripped from OTLP span attributes so they can never contradict the resource value.
pub const SDK_OTLP_EXPORT_KEY: &str = "_dd.sdk.otlp_export";

/// Dedicated span/trace keys written by the V1 → v0.4 downgrade encoder.
pub(crate) const ENV_KEY: &str = "env";
pub(crate) const VERSION_KEY: &str = "version";
pub(crate) const COMPONENT_KEY: &str = "component";
pub(crate) const SPAN_KIND_KEY: &str = "span.kind";
/// High 64 bits of the trace id, as lower-case hex.
pub(crate) const TRACE_ID_HIGH_KEY: &str = "_dd.p.tid";
pub(crate) const ORIGIN_KEY: &str = "_dd.origin";
pub(crate) const DECISION_MAKER_KEY: &str = "_dd.p.dm";
pub(crate) const HOSTNAME_KEY: &str = "_dd.hostname";
pub(crate) const PROCESS_TAGS_KEY: &str = "_dd.tags.process";
pub(crate) const GIT_COMMIT_SHA_KEY: &str = "_dd.git.commit.sha";
pub(crate) const GIT_REPOSITORY_URL_KEY: &str = "_dd.git.repository_url";
/// Legacy JSON-encoded span events, for agents without native v0.4 `span_events`.
pub(crate) const SPAN_EVENTS_KEY: &str = "events";

fn set_top_level_span<T>(span: &mut Span<T>)
where
    T: TraceData,
{
    span.metrics
        .insert(T::Text::from_static_str(TOP_LEVEL_KEY), 1.0);
}

/// Updates all the spans top-level attribute.
/// A span is considered top-level if:
///   - it's a root span
///   - OR its parent is unknown (other part of the code, distributed trace)
///   - OR its parent belongs to another service (in that case it's a "local root" being the highest
///     ancestor of other spans belonging to this service and attached to it).
pub fn compute_top_level_span<T>(trace: &mut [Span<T>])
where
    T: TraceData,
{
    let mut span_id_idx: HashMap<u64, usize> = HashMap::new();
    for (i, span) in trace.iter().enumerate() {
        span_id_idx.insert(span.span_id, i);
    }
    for span_idx in 0..trace.len() {
        let parent_id = trace[span_idx].parent_id;
        if parent_id == 0 {
            set_top_level_span(&mut trace[span_idx]);
            continue;
        }
        match span_id_idx.get(&parent_id).map(|i| &trace[*i].service) {
            Some(parent_span_service) => {
                if !(parent_span_service == &trace[span_idx].service) {
                    // parent is not in the same service
                    set_top_level_span(&mut trace[span_idx])
                }
            }
            None => {
                // span has no parent in chunk
                set_top_level_span(&mut trace[span_idx])
            }
        }
    }
}

/// Returns the index of the root span in `trace`.
///
/// The last span without a parent wins, since some clients put the root span last. Failing that,
/// a span whose parent isn't part of the trace is the root, and the last span is used as a final
/// fallback.
pub fn get_root_span_index<S: libdd_trace_model::Span>(trace: &[S]) -> anyhow::Result<usize> {
    if trace.is_empty() {
        anyhow::bail!("Cannot find root span index in an empty trace.");
    }

    // Do a first pass to find if we have an obvious root span (starting from the end) since some
    // clients put the root span last.
    for (i, span) in trace.iter().enumerate().rev() {
        if span.parent_id() == 0 {
            return Ok(i);
        }
    }

    // Most traces are small: for them, a linear search for the parent is cheaper than allocating
    // a set of the span ids.
    const MAX_LINEAR_SEARCH_LEN: usize = 32;
    let span_ids: Option<FxHashSet<_>> = (trace.len() > MAX_LINEAR_SEARCH_LEN)
        .then(|| trace.iter().map(|span| span.span_id()).collect());
    let has_span = |id| match &span_ids {
        Some(span_ids) => span_ids.contains(&id),
        None => trace.iter().any(|span| span.span_id() == id),
    };

    let mut root_span_id = None;
    for (i, span) in trace.iter().enumerate() {
        // If a span's parent is not in the trace, it is a root
        if !has_span(span.parent_id()) {
            if root_span_id.is_some() {
                debug!("trace has multiple root spans");
            }
            root_span_id = Some(i);
        }
    }
    Ok(match root_span_id {
        Some(i) => i,
        None => {
            debug!("Could not find the root span for trace");
            trace.len() - 1
        }
    })
}

/// Return true if the span has a top level key set.
///
/// Uses the trace semantics registry (`_dd.top_level` before `_top_level`, first readable integer
/// wins).
pub fn has_top_level<T: TraceData>(span: &Span<T>) -> bool {
    crate::span::is_top_level(span)
}

/// Returns true if a span should be measured (i.e., it should get trace metrics calculated).
pub fn is_measured<T: TraceData>(span: &Span<T>) -> bool {
    crate::span::is_measured(span)
}

/// Returns true if the span is a partial snapshot.
/// This kind of spans are partial images of long-running spans.
/// When incomplete, a partial snapshot has a metric _dd.partial_version which is a positive
/// integer. The metric usually increases each time a new version of the same span is sent by
/// the tracer
pub fn is_partial_snapshot<T: TraceData>(span: &Span<T>) -> bool {
    crate::span::is_partial_snapshot(span)
}

pub struct DroppedP0Stats {
    pub dropped_p0_traces: usize,
    pub dropped_p0_spans: usize,
}

// Keys used for sampling
pub(crate) const SAMPLING_PRIORITY_KEY: &str = "_sampling_priority_v1";
const SAMPLING_SINGLE_SPAN_MECHANISM: &str = "_dd.span_sampling.mechanism";
const SAMPLING_ANALYTICS_RATE_KEY: &str = "_dd1.sr.eausr";

/// Remove spans and chunks from a TraceCollection only keeping the ones that may be sampled by
/// the agent.
///
/// # Returns
///
/// A tuple containing the dropped p0 stats, the first value correspond the amount of traces
/// dropped and the latter to the spans dropped.
///
/// # Trace-level attributes
/// Some attributes related to the whole trace are stored in the root span of the chunk.
pub fn drop_chunks<T>(traces: &mut PooledChunks<T>) -> DroppedP0Stats
where
    T: TraceData,
{
    let mut dropped_p0_traces = 0;
    let mut dropped_p0_spans = 0;

    traces.retain_mut(|chunk| {
        // ErrorSampler
        if chunk.iter().any(|s| s.error == 1) {
            // We send chunks containing an error
            return true;
        }

        // PrioritySampler and NoPrioritySampler
        let chunk_priority = chunk
            .iter()
            .find_map(|s| s.metrics.get(SAMPLING_PRIORITY_KEY));
        if chunk_priority.is_none_or(|p| *p > 0.0) {
            // We send chunks with positive priority or no priority
            return true;
        }

        // SingleSpanSampler and AnalyzedSpansSampler
        // List of spans to keep even if the chunk is dropped
        let mut sampled_indexes = Vec::new();
        for (index, span) in chunk.iter().enumerate() {
            if span
                .metrics
                .get(SAMPLING_SINGLE_SPAN_MECHANISM)
                .is_some_and(|m| *m == 8.0)
                || span.metrics.contains_key(SAMPLING_ANALYTICS_RATE_KEY)
            {
                // We send spans sampled by single-span sampling or analyzed spans
                sampled_indexes.push(index);
            }
        }
        dropped_p0_spans += chunk.len() - sampled_indexes.len();
        if sampled_indexes.is_empty() {
            // If no spans were sampled we can drop the whole chunk
            dropped_p0_traces += 1;
            return false;
        }

        let mut sampled_indices = sampled_indexes.iter().copied().peekable();
        let mut i: usize = 0;
        chunk.retain_mut(|_span| {
            let drop = if sampled_indices.peek().copied() == Some(i) {
                sampled_indices.next();
                true
            } else {
                false
            };
            i += 1;
            drop
        });
        true
    });

    DroppedP0Stats {
        dropped_p0_traces,
        dropped_p0_spans,
    }
}

/// Like [`drop_chunks`], but strict: every chunk whose sampling priority is `<= 0` is dropped,
/// even if it contains an error span or single-span / analyzed-span sampled spans. Chunks with
/// no priority or a positive priority are kept.
pub fn drop_chunks_strict<T>(traces: &mut PooledChunks<T>) -> DroppedP0Stats
where
    T: TraceData,
{
    let mut dropped_p0_traces = 0;
    let mut dropped_p0_spans = 0;

    traces.retain_mut(|chunk| {
        let chunk_priority = chunk
            .iter()
            .find_map(|s| s.metrics.get(SAMPLING_PRIORITY_KEY));
        if chunk_priority.is_none_or(|p| *p > 0.0) {
            return true;
        }
        dropped_p0_traces += 1;
        dropped_p0_spans += chunk.len();
        false
    });

    DroppedP0Stats {
        dropped_p0_traces,
        dropped_p0_spans,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::v04::{SpanBytes, VecMap};

    fn create_test_span(
        trace_id: u64,
        span_id: u64,
        parent_id: u64,
        start: i64,
        is_top_level: bool,
    ) -> SpanBytes {
        let mut span = SpanBytes {
            trace_id: trace_id as u128,
            span_id,
            service: "test-service".into(),
            name: "test_name".into(),
            resource: "test-resource".into(),
            parent_id,
            start,
            duration: 5,
            error: 0,
            meta: vec![
                ("service".into(), "test-service".into()),
                ("env".into(), "test-env".into()),
                ("runtime-id".into(), "test-runtime-id-value".into()),
            ]
            .into(),
            metrics: VecMap::new(),
            r#type: "".into(),
            meta_struct: VecMap::new(),
            span_links: vec![],
            span_events: vec![],
        };
        if is_top_level {
            span.metrics.insert("_top_level".into(), 1.0);
            span.meta
                .insert("_dd.origin".into(), "cloudfunction".into());
            span.meta.insert("origin".into(), "cloudfunction".into());
            span.meta
                .insert("functionname".into(), "dummy_function_name".into());
        }
        span
    }

    #[test]
    fn root_span_is_the_one_whose_parent_is_missing() {
        // Both sides of the linear-search threshold.
        for len in [3, 100] {
            // A chain 1 <- 2 <- ... whose first span's parent isn't in the trace.
            let mut trace: Vec<_> = (1..=len)
                .map(|id| create_test_span(1, id, id - 1, 0, false))
                .collect();
            trace[0].parent_id = 1000;
            // Neither first nor last, so no fallback can pick it by chance.
            trace.swap(0, 1);
            assert_eq!(get_root_span_index(&trace).unwrap(), 1, "len {len}");
        }
    }

    #[test]
    fn test_has_top_level() {
        let top_level_span = create_test_span(123, 1234, 12, 1, true);
        let not_top_level_span = create_test_span(123, 1234, 12, 1, false);
        assert!(has_top_level(&top_level_span));
        assert!(!has_top_level(&not_top_level_span));

        let mut conflicting = create_test_span(123, 1234, 12, 1, true);
        conflicting.metrics.insert(TRACER_TOP_LEVEL_KEY.into(), 0.0);
        assert!(!has_top_level(&conflicting));

        let mut fractional = create_test_span(123, 1234, 12, 1, true);
        fractional.metrics.insert(TRACER_TOP_LEVEL_KEY.into(), 1.5);
        assert!(has_top_level(&fractional));
    }

    #[test]
    fn test_is_measured() {
        let mut measured_span = create_test_span(123, 1234, 12, 1, true);
        measured_span.metrics.insert(MEASURED_KEY.into(), 1.0);
        let not_measured_span = create_test_span(123, 1234, 12, 1, true);
        assert!(is_measured(&measured_span));
        assert!(!is_measured(&not_measured_span));
    }

    #[test]
    fn test_compute_top_level() {
        let mut span_with_different_service = create_test_span(123, 5, 2, 1, false);
        span_with_different_service.service = "another_service".into();
        let mut trace = vec![
            // Root span, should be marked as top-level
            create_test_span(123, 1, 0, 1, false),
            // Should not be marked as top-level
            create_test_span(123, 2, 1, 1, false),
            // No parent in local trace, should be marked as
            // top-level
            create_test_span(123, 4, 3, 1, false),
            // Parent belongs to another service, should be marked
            // as top-level
            span_with_different_service,
        ];

        compute_top_level_span(trace.as_mut_slice());

        let spans_marked_as_top_level: Vec<u64> = trace
            .iter()
            .filter_map(|span| {
                if has_top_level(span) {
                    Some(span.span_id)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(spans_marked_as_top_level, [1, 4, 5])
    }

    #[test]
    fn test_drop_chunks() {
        let chunk_with_priority = vec![
            SpanBytes {
                span_id: 1,
                metrics: vec![
                    (SAMPLING_PRIORITY_KEY.into(), 1.0),
                    (TRACER_TOP_LEVEL_KEY.into(), 1.0),
                ]
                .into(),
                ..Default::default()
            },
            SpanBytes {
                span_id: 2,
                parent_id: 1,
                ..Default::default()
            },
        ];
        let chunk_with_null_priority = vec![
            SpanBytes {
                span_id: 1,
                metrics: vec![
                    (SAMPLING_PRIORITY_KEY.into(), 0.0),
                    (TRACER_TOP_LEVEL_KEY.into(), 1.0),
                ]
                .into(),
                ..Default::default()
            },
            SpanBytes {
                span_id: 2,
                parent_id: 1,
                ..Default::default()
            },
        ];
        let chunk_without_priority = vec![
            SpanBytes {
                span_id: 1,
                metrics: vec![(TRACER_TOP_LEVEL_KEY.into(), 1.0)].into(),
                ..Default::default()
            },
            SpanBytes {
                span_id: 2,
                parent_id: 1,
                ..Default::default()
            },
        ];
        let chunk_with_multiple_top_level = vec![
            SpanBytes {
                span_id: 1,
                metrics: vec![
                    (SAMPLING_PRIORITY_KEY.into(), -1.0),
                    (TRACER_TOP_LEVEL_KEY.into(), 1.0),
                ]
                .into(),
                ..Default::default()
            },
            SpanBytes {
                span_id: 2,
                parent_id: 1,
                ..Default::default()
            },
            SpanBytes {
                span_id: 4,
                parent_id: 3,
                metrics: vec![(TRACER_TOP_LEVEL_KEY.into(), 1.0)].into(),
                ..Default::default()
            },
        ];
        let chunk_with_error = vec![
            SpanBytes {
                span_id: 1,
                error: 1,
                metrics: vec![
                    (SAMPLING_PRIORITY_KEY.into(), 0.0),
                    (TRACER_TOP_LEVEL_KEY.into(), 1.0),
                ]
                .into(),
                ..Default::default()
            },
            SpanBytes {
                span_id: 2,
                parent_id: 1,
                ..Default::default()
            },
        ];
        let chunk_with_a_single_span = vec![
            SpanBytes {
                span_id: 1,
                metrics: vec![
                    (SAMPLING_PRIORITY_KEY.into(), 0.0),
                    (TRACER_TOP_LEVEL_KEY.into(), 1.0),
                ]
                .into(),
                ..Default::default()
            },
            SpanBytes {
                span_id: 2,
                parent_id: 1,
                metrics: vec![(SAMPLING_SINGLE_SPAN_MECHANISM.into(), 8.0)].into(),
                ..Default::default()
            },
        ];
        let chunk_with_analyzed_span = vec![
            SpanBytes {
                span_id: 1,
                metrics: vec![
                    (SAMPLING_PRIORITY_KEY.into(), 0.0),
                    (TRACER_TOP_LEVEL_KEY.into(), 1.0),
                ]
                .into(),
                ..Default::default()
            },
            SpanBytes {
                span_id: 2,
                parent_id: 1,
                metrics: vec![(SAMPLING_ANALYTICS_RATE_KEY.into(), 1.0)].into(),
                ..Default::default()
            },
        ];

        let chunks_and_expected_sampled_spans = vec![
            (chunk_with_priority, 2),
            (chunk_with_null_priority, 0),
            (chunk_without_priority, 2),
            (chunk_with_multiple_top_level, 0),
            (chunk_with_error, 2),
            (chunk_with_a_single_span, 1),
            (chunk_with_analyzed_span, 1),
        ];

        for (i, (chunk, expected_count)) in
            chunks_and_expected_sampled_spans.into_iter().enumerate()
        {
            let mut traces = PooledChunks::unpooled(vec![chunk]);
            drop_chunks(&mut traces);

            if expected_count == 0 {
                assert!(traces.is_empty(), "failed at item {i}");
            } else {
                assert_eq!(traces[0].len(), expected_count, "failed at item {i}");
            }
        }
    }

    #[test]
    fn test_drop_chunks_strict() {
        let span = |priority: Option<f64>, error: i32| SpanBytes {
            span_id: 1,
            error,
            metrics: priority
                .map(|p| vec![(SAMPLING_PRIORITY_KEY.into(), p)])
                .unwrap_or_default()
                .into(),
            ..Default::default()
        };
        let single_span = SpanBytes {
            span_id: 2,
            metrics: vec![(SAMPLING_SINGLE_SPAN_MECHANISM.into(), 8.0)].into(),
            ..Default::default()
        };
        let cases = vec![
            // (chunk, kept by non-strict, kept by strict)
            (vec![span(Some(1.0), 0)], 1, 1),
            (vec![span(None, 0)], 1, 1),
            (vec![span(Some(0.0), 0)], 0, 0),
            (vec![span(Some(-1.0), 1)], 1, 0),
            (vec![span(Some(0.0), 0), single_span], 1, 0),
        ];
        for (i, (chunk, lenient, strict)) in cases.into_iter().enumerate() {
            let n = chunk.len();
            let mut traces = PooledChunks::unpooled(vec![chunk.clone()]);
            drop_chunks(&mut traces);
            assert_eq!(
                traces.iter().map(|c| c.len()).sum::<usize>() > 0,
                lenient == 1,
                "{i}"
            );
            let mut traces = PooledChunks::unpooled(vec![chunk]);
            let stats = drop_chunks_strict(&mut traces);
            assert_eq!(traces.len(), strict, "case {i}");
            if strict == 0 {
                assert_eq!(stats.dropped_p0_traces, 1);
                assert_eq!(stats.dropped_p0_spans, n);
            }
        }
    }
}
