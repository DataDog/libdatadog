// Copyright 2024-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0
//! This module implements the SpanConcentrator used to aggregate spans into stats
mod aggregation;
pub mod cardinality_limit_telemetry;

use hashbrown::HashMap;
use std::time::Duration;
use tracing::{debug, warn};
// std::time::SystemTime panics on wasm32.
use web_time::{SystemTime, UNIX_EPOCH};

use libdd_trace_model::{Attributes, Span, TraceChunk};
use libdd_trace_protobuf::pb;
use libdd_trace_semantics::{Concept, lookup_f64, lookup_i64};
use libdd_trace_utils::span::v1::SpanKind;

use aggregation::StatsBucket;

use aggregation::BorrowedAggregationKey;
pub use aggregation::{
    ADDITIONAL_METRIC_TAG_VALUE_MAX_LEN, FixedAggregationKey, OtlpExactCell, OtlpExactGroup,
    OtlpStatsBucket, TRACER_BLOCKED_VALUE, additional_metric_tag_value_too_long,
};
use cardinality_limit_telemetry::CollapsedFieldsMetrics;
#[cfg(feature = "stats-obfuscation")]
use libdd_trace_obfuscation::obfuscation_config::SqlConfig;

pub use libdd_trace_model::ChunkSpanView;

/// Maximum number of additional metric tag keys, excess keys are dropped.
pub const ADDITIONAL_METRIC_TAGS_MAX_KEYS: usize = 4;

const DEFAULT_STATS_ELIGIBLE_SPAN_KINDS: [SpanKind; 4] = [
    SpanKind::Client,
    SpanKind::Server,
    SpanKind::Producer,
    SpanKind::Consumer,
];

/// Span kinds that are eligible for stats computation without Agent configuration.
pub fn default_stats_eligible_span_kinds() -> Vec<String> {
    DEFAULT_STATS_ELIGIBLE_SPAN_KINDS
        .into_iter()
        .map(|span_kind| span_kind.as_meta_str().to_owned())
        .collect()
}

/// Deduplicate, sort alphabetically, and cap `keys` using [`ADDITIONAL_METRIC_TAGS_MAX_KEYS`].
/// Excess keys are dropped and logged as a one time warning.
fn normalize_additional_metric_tag_keys(mut keys: Vec<String>) -> Vec<String> {
    keys.sort_unstable();
    keys.dedup();
    if keys.len() > ADDITIONAL_METRIC_TAGS_MAX_KEYS {
        let dropped = keys.split_off(ADDITIONAL_METRIC_TAGS_MAX_KEYS);
        warn!(
            "additional_metric_tag_keys: {} additional metric tag keys exceed the cap of {}; dropping: {:?}",
            dropped.len() + ADDITIONAL_METRIC_TAGS_MAX_KEYS,
            ADDITIONAL_METRIC_TAGS_MAX_KEYS,
            dropped,
        );
    }
    keys
}

/// Result of flushing a concentrator.
///
/// Obfuscated and un-obfuscated buckets are kept separate because they must be sent in distinct
/// stats payloads: only the obfuscated payload carries the `datadog-obfuscation-version` header.
pub struct FlushResult<T> {
    /// Buckets whose resource names were obfuscated client-side.
    pub obfuscated_buckets: Vec<T>,
    /// Buckets whose resource names were left as-is.
    pub unobfuscated_buckets: Vec<T>,
    /// Total number of spans that were collapsed into the overflow sentinel bucket due to
    /// cardinality limiting across all flushed time buckets.
    pub collapsed_spans: u64,
    pub collapsed_fields_metrics: CollapsedFieldsMetrics,
}

impl<T> FlushResult<T> {
    /// All flushed buckets regardless of obfuscation.
    pub fn all_buckets(self) -> Vec<T> {
        let mut buckets = self.obfuscated_buckets;
        buckets.extend(self.unobfuscated_buckets);
        buckets
    }
}

/// Concentrators that can provide raw time buckets for export implement this trait.
///
/// `StatsExporter` is generic over `C: FlushableConcentrator` so it can work with
/// both the in-process [`SpanConcentrator`] and the SHM-backed `ShmSpanConcentrator`.
pub trait FlushableConcentrator: Send + Sync {
    /// Flush time buckets and return them together with flush metadata. If `force` is true, flush
    /// all buckets. See [`FlushResult`] for the returned data.
    fn flush_buckets(&mut self, force: bool) -> FlushResult<pb::ClientStatsBucket>;
}

impl FlushableConcentrator for SpanConcentrator {
    fn flush_buckets(&mut self, force: bool) -> FlushResult<pb::ClientStatsBucket> {
        self.flush(SystemTime::now(), force)
    }
}

/// Return a Duration between t and the unix epoch
/// If t is before the unix epoch return 0
fn system_time_to_unix_duration(t: SystemTime) -> Duration {
    t.duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::from_nanos(0))
}

/// Align a timestamp on the start of a bucket
#[inline]
fn align_timestamp(t: u64, bucket_size: u64) -> u64 {
    t - (t % bucket_size)
}

/// Span duration as the Datadog Agent normalizer sees it: a negative duration, or one whose end
/// (`start + duration`) overflows `i64`, counts as 0.
#[inline]
fn normalized_duration(start: i64, duration: i64) -> u64 {
    match u64::try_from(duration) {
        Ok(d) if start.checked_add(duration).is_some() => d,
        _ => 0,
    }
}

fn is_top_level(attrs: &impl Attributes) -> bool {
    lookup_i64(attrs, Concept::DD_TOP_LEVEL) == Some(1)
}

fn is_measured(attrs: &impl Attributes) -> bool {
    lookup_i64(attrs, Concept::DD_MEASURED) == Some(1)
}

fn is_partial_snapshot(attrs: &impl Attributes) -> bool {
    lookup_f64(attrs, Concept::DD_PARTIAL_VERSION).is_some_and(|v| v >= 0.0)
}

/// Result of [`check_span_eligibility`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Eligibility {
    Eligible { is_top_level: bool },
    NotEligible,
}

/// Evaluates whether a span is eligible for stats computation.
///
/// Eligibility markers are read from `markers` and the span kind from `span`, which is only
/// queried when the markers alone don't make the span eligible. They are separate so that
/// [`SpanConcentrator::add_span`] can read markers from the inner span only while reading the
/// span kind through the [`ChunkSpanView`], which falls back to the chunk.
fn check_span_eligibility(
    markers: &impl Attributes,
    span: &impl Span,
    span_kinds_stats_computed: &[String],
) -> Eligibility {
    let top_level = is_top_level(markers);
    let eligible = (top_level
        || is_measured(markers)
        || (!span_kinds_stats_computed.is_empty()
            && span.span_kind().is_some_and(|kind| {
                span_kinds_stats_computed
                    .iter()
                    .any(|k| k.eq_ignore_ascii_case(kind))
            })))
        && !is_partial_snapshot(markers);
    if eligible {
        Eligibility::Eligible {
            is_top_level: top_level,
        }
    } else {
        Eligibility::NotEligible
    }
}

/// Return true if the span is eligible for stats computation.
///
/// Eligibility markers (`_dd.top_level`/`_top_level`, `_dd.measured`, `_dd.partial_version`) are
/// read through the given span's attributes. When passing a [`ChunkSpanView`], note that its
/// [`Attributes`] implementation falls back to chunk attributes, whereas
/// [`SpanConcentrator::add_span`] reads these markers from the inner span only.
pub fn is_span_eligible<T: Span>(span: &T, span_kinds_stats_computed: &[String]) -> bool {
    matches!(
        check_span_eligibility(span, span, span_kinds_stats_computed),
        Eligibility::Eligible { .. }
    )
}

#[cfg(feature = "stats-obfuscation")]
#[derive(Clone, Debug, Default)]
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub struct StatsComputationObfuscationConfig {
    pub enabled: bool,
    pub obfuscation_config: libdd_trace_obfuscation::obfuscation_config::SqlConfig,
}

#[cfg(feature = "stats-obfuscation")]
pub type SharedStatsComputationObfuscationConfig =
    std::sync::Arc<arc_swap::ArcSwap<StatsComputationObfuscationConfig>>;

/// Config to override the default stats cardinality limit values
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct CardinalityLimitConfig {
    /// The whole-key cardinality limit (defaults to 7000)
    pub whole_key_limit: usize,
    /// The per-field cardinality limit for the Resource field (defaults to 1024)
    pub resource_limit: usize,
    /// The per-field cardinality limit for the HttpEndpoint field (defaults to 512)
    pub http_endpoint_limit: usize,
    /// The per-field cardinality limit for the PeerTags field (defaults to 512)
    pub peer_tags_limit: usize,
    /// The per-field cardinality limit for the AdditionalTags field (defaults to 100)
    pub additional_tags_limit: usize,
}

impl Default for CardinalityLimitConfig {
    fn default() -> Self {
        Self {
            // Default maximum number of distinct aggregation keys per time bucket.
            //
            // 7 168 is the limit to exactly saturate hashbrown's internal table at its maximum
            // load factor of 7/8. Any higher limit would immediately force a doubling
            // of the table capacity, wasting half the allocated slots for a modest
            // increase in cardinality. To avoid future changes going over this limit
            // (e.g. adding extra overflow buckets) we set a slightly lower limit.
            whole_key_limit: 7_000,
            // Other defaults from the spec
            resource_limit: 1_024,
            http_endpoint_limit: 512,
            peer_tags_limit: 512,
            additional_tags_limit: 100,
        }
    }
}

/// SpanConcentrator compute stats on span aggregated by time and span attributes
///
/// # Aggregation
/// Spans are aggregated into time buckets based on their end_time. Within each time bucket there
/// is another level of aggregation based on the spans fields (e.g. resource_name, service_name)
/// and the peer tags if the `peer_tags_aggregation` is enabled.
///
/// # Span eligibility
/// The ingested spans are only aggregated if they are root, top-level, measured or if their
/// `span.kind` is eligible and the `compute_stats_by_span_kind` is enabled.
///
/// # Flushing
/// When the SpanConcentrator is flushed it keeps the `buffer_len` most recent buckets and remove
/// all older buckets returning their content. When using force flush all buckets are flushed
/// regardless of their age.
///
/// # Cardinality limiting
/// Each time bucket holds at most `max_entries_per_bucket` distinct aggregation keys. Once that
/// limit is reached, spans whose key is not already present are merged into a single overflow
/// bucket keyed by `aggregation::TRACER_BLOCKED_VALUE`.
#[derive(Debug, Clone)]
pub struct SpanConcentrator {
    /// Size of the time buckets used for aggregation in nanos
    bucket_size: u64,
    buckets: HashMap<u64, StatsBucket>,
    /// Timestamp of the oldest time bucket for which we allow data.
    /// Any ingested stats older than it get added to this bucket.
    oldest_timestamp: u64,
    /// bufferLen is the number stats bucket we keep when flushing.
    buffer_len: usize,
    /// Config values for whole-key and per-field cardinality limits
    cardinality_limits: CardinalityLimitConfig,
    /// span.kind fields eligible for stats computation
    span_kinds_stats_computed: Vec<String>,
    /// keys for supplementary tags that describe peer.service entities
    peer_tag_keys: Vec<String>,
    /// keys for additional tags on trace stats
    additional_metric_tag_keys: Vec<String>,
    /// If true, the maximum length for a resource goes from `5_000` to `15_000`
    big_resource: bool,
    #[cfg(feature = "stats-obfuscation")]
    obfuscation_config: SharedStatsComputationObfuscationConfig,
}

impl SpanConcentrator {
    /// Return a new concentrator with the given parameters
    /// - `bucket_size` is the size of the time buckets
    /// - `now` the current system time, used to define the oldest bucket
    /// - `span_kinds_stats_computed` list of span kinds eligible for stats computation
    /// - `peer_tags_keys` list of keys considered as peer tags for aggregation
    /// - `override_cardinality_limits` config values for whole-key and per-field cardinality limit.
    ///   Pass `None` to use defaults (see [`CardinalityLimitConfig`]).
    /// - `additional_metric_tag_keys` list of keys considered as addtional tags for aggregation
    /// - `obfuscation_config` optional and updatable config for resource key obfuscation
    pub fn new(
        bucket_size: Duration,
        now: SystemTime,
        span_kinds_stats_computed: Vec<String>,
        peer_tag_keys: Vec<String>,
        override_cardinality_limits: Option<CardinalityLimitConfig>,
        additional_metric_tag_keys: Vec<String>,
        #[cfg(feature = "stats-obfuscation")] obfuscation_config: Option<
            SharedStatsComputationObfuscationConfig,
        >,
    ) -> SpanConcentrator {
        if let Some(cardinality_limit_config) = override_cardinality_limits.as_ref() {
            if cardinality_limit_config.whole_key_limit == 0
                || cardinality_limit_config.resource_limit == 0
                || cardinality_limit_config.http_endpoint_limit == 0
                || cardinality_limit_config.peer_tags_limit == 0
                || cardinality_limit_config.additional_tags_limit == 0
            {
                warn!(
                    ?cardinality_limit_config,
                    "Stats cardinality limit is misconfigured: cardinality limits must not be 0 otherwise all the stats get collapsed!"
                );
            }
            if cardinality_limit_config.whole_key_limit <= cardinality_limit_config.resource_limit
                || cardinality_limit_config.whole_key_limit
                    <= cardinality_limit_config.http_endpoint_limit
                || cardinality_limit_config.whole_key_limit
                    <= cardinality_limit_config.peer_tags_limit
                || cardinality_limit_config.whole_key_limit
                    <= cardinality_limit_config.additional_tags_limit
            {
                warn!(
                    ?cardinality_limit_config,
                    "Stats cardinality limit is misconfigured: per-field limits must be lower than whole-key limit otherwise they have no effect and you will get over-collapsed stats!"
                );
            }
        }
        SpanConcentrator {
            bucket_size: bucket_size.as_nanos() as u64,
            buckets: HashMap::new(),
            oldest_timestamp: align_timestamp(
                system_time_to_unix_duration(now).as_nanos() as u64,
                bucket_size.as_nanos() as u64,
            ),
            buffer_len: 2,
            cardinality_limits: override_cardinality_limits.unwrap_or_default(),
            span_kinds_stats_computed,
            peer_tag_keys,
            additional_metric_tag_keys: normalize_additional_metric_tag_keys(
                additional_metric_tag_keys,
            ),
            big_resource: false,
            #[cfg(feature = "stats-obfuscation")]
            obfuscation_config: obfuscation_config.unwrap_or_default(),
        }
    }

    /// Return the list of span kinds eligible for stats computation
    pub fn span_kinds(&self) -> &[String] {
        &self.span_kinds_stats_computed
    }

    /// Set the list of span kinds eligible for stats computation
    pub fn set_span_kinds(&mut self, span_kinds: Vec<String>) {
        self.span_kinds_stats_computed = span_kinds;
    }

    /// Return the list of keys considered as peer_tags for aggregation
    pub fn peer_tag_keys(&self) -> &[String] {
        &self.peer_tag_keys
    }

    /// Set the list of keys considered as peer_tags for aggregation
    pub fn set_peer_tags(&mut self, peer_tags: Vec<String>) {
        self.peer_tag_keys = peer_tags;
    }

    /// Set the `big_resource` flag, it changes the resource field limit from `5_000` to `15_000`
    pub fn set_big_resource(&mut self, big_resource: bool) {
        self.big_resource = big_resource;
    }

    /// Return the list of keys considered as additional_metric_tag_keys for aggregation
    pub fn additional_metric_tag_keys(&self) -> &[String] {
        &self.additional_metric_tag_keys
    }

    /// Set the list of keys considered as additional_metric_tag_keys for aggregation
    pub fn set_additional_metric_tag_keys(&mut self, tag_keys: Vec<String>) {
        self.additional_metric_tag_keys = normalize_additional_metric_tag_keys(tag_keys);
    }

    /// Return the bucket size used for aggregation
    pub fn get_bucket_size(&self) -> Duration {
        Duration::from_nanos(self.bucket_size)
    }

    /// Add a span into the concentrator, by computing stats if the span is eligible for stats
    /// computation.
    ///
    /// The span comes with its chunk, which holds trace-level values such as the origin.
    pub fn add_span<C: TraceChunk>(&mut self, span: &ChunkSpanView<'_, C>) {
        // Eligibility markers are span-only and never inherited from chunk attributes;
        // span_kind keeps using the view getter so V1 spans can fall back to the chunk.
        let Eligibility::Eligible { is_top_level } =
            check_span_eligibility(span.span, span, self.span_kinds_stats_computed.as_slice())
        else {
            return;
        };
        let duration = normalized_duration(span.start(), span.duration());
        // Cannot saturate: `normalized_duration` is 0 whenever `start + duration` overflows.
        let end = span.start().saturating_add_unsigned(duration);
        // A span ending before the epoch lands in the oldest bucket below.
        let mut bucket_timestamp =
            align_timestamp(u64::try_from(end).unwrap_or(0), self.bucket_size);
        // If the span is to old we aggregate it in the latest bucket instead of
        // creating a new one
        if bucket_timestamp < self.oldest_timestamp {
            bucket_timestamp = self.oldest_timestamp;
        }

        let target_bucket = self.buckets.entry(bucket_timestamp).or_insert_with(|| {
            StatsBucket::new(
                bucket_timestamp,
                self.cardinality_limits,
                #[cfg(feature = "stats-obfuscation")]
                self.obfuscation_config.load().enabled,
            )
        });
        #[cfg(feature = "stats-obfuscation")]
        let obfuscated_resource = if target_bucket.obfuscated {
            Self::compute_obfuscated_span(&self.obfuscation_config.load().obfuscation_config, span)
        } else {
            None
        };
        #[cfg(not(feature = "stats-obfuscation"))]
        let obfuscated_resource: Option<String> = None;
        let agg_key = match obfuscated_resource.as_deref() {
            Some(res) => BorrowedAggregationKey::from_obfuscated_span(
                res,
                span,
                self.peer_tag_keys.as_slice(),
                self.additional_metric_tag_keys.as_slice(),
            ),
            None => BorrowedAggregationKey::from_span(
                span,
                self.peer_tag_keys.as_slice(),
                self.additional_metric_tag_keys.as_slice(),
            ),
        };
        // Apply field truncation only when obfuscation was applied
        #[cfg(feature = "stats-obfuscation")]
        let mut agg_key = agg_key;
        #[cfg(feature = "stats-obfuscation")]
        if target_bucket.obfuscated {
            agg_key.truncate(self.big_resource);
        }
        target_bucket.insert(agg_key, duration, span.is_error(), is_top_level);
    }

    #[cfg(feature = "stats-obfuscation")]
    fn compute_obfuscated_span(obfuscation_config: &SqlConfig, span: &impl Span) -> Option<String> {
        let dbms_hint: Option<&str> = span.attribute_str("db.type");
        libdd_trace_obfuscation::obfuscate::obfuscate_resource_for_stats(
            span.typ(),
            span.resource(),
            dbms_hint,
            obfuscation_config,
        )
    }

    /// Flush all stats bucket except for the `buffer_len` most recent. If `force` is true, flush
    /// all buckets.
    ///
    /// Obfuscated and un-obfuscated buckets are returned separately, see [`FlushResult`].
    pub fn flush(&mut self, now: SystemTime, force: bool) -> FlushResult<pb::ClientStatsBucket> {
        self.drain_due_buckets(now, force, StatsBucket::flush)
    }

    /// Like [`Self::flush`], but also emits exact per-cell scalars alongside each bucket for the
    /// OTLP trace-metrics path. The protobuf bucket inside each [`OtlpStatsBucket`] is identical
    /// to what [`Self::flush`] would produce, so the /v0.6/stats agent path is unaffected.
    pub fn flush_with_otlp_exact(&mut self, now: SystemTime, force: bool) -> Vec<OtlpStatsBucket> {
        self.drain_due_buckets(now, force, StatsBucket::flush_with_otlp_exact)
            .all_buckets()
    }

    /// Drain the buckets that are due for flushing, encoding each with `encode`.
    ///
    /// Returns a tuple `(buckets, collapsed_spans)` where each encoded bucket is paired with a
    /// boolean indicating whether it was obfuscated client-side (always `false` when the
    /// `stats-obfuscation` feature is disabled), and `collapsed_spans` is the total number of
    /// spans collapsed into the overflow sentinel bucket due to cardinality limiting.
    fn drain_due_buckets<T>(
        &mut self,
        now: SystemTime,
        force: bool,
        encode: impl Fn(StatsBucket, u64) -> T,
    ) -> FlushResult<T> {
        // TODO: Wait for HashMap::extract_if to be stabilized to avoid a full drain
        let now_timestamp = system_time_to_unix_duration(now).as_nanos() as u64;
        let buckets: Vec<(u64, StatsBucket)> = self.buckets.drain().collect();
        self.oldest_timestamp = if force {
            align_timestamp(now_timestamp, self.bucket_size)
        } else {
            align_timestamp(now_timestamp, self.bucket_size)
                - (self.buffer_len as u64 - 1) * self.bucket_size
        };
        let mut collapsed_spans = 0;
        let mut collapsed_fields_metrics = CollapsedFieldsMetrics::zero();
        let buckets_pb: Vec<(bool, T)> = buckets
            .into_iter()
            .filter_map(|(timestamp, bucket)| {
                // Always keep `bufferLen` buckets (default is 2: current + previous one).
                // This is a trade-off: we accept slightly late traces (clock skew and stuff)
                // but we delay flushing by at most `bufferLen` buckets.
                // This delay might result in not flushing stats payload (data loss)
                // if the tracer stops while the latest buckets aren't old enough to be flushed.
                // The "force" boolean skips the delay and flushes all buckets, typically on
                // shutdown.
                let keep = !force
                    && timestamp > (now_timestamp - self.buffer_len as u64 * self.bucket_size);
                if keep {
                    self.buckets.insert(timestamp, bucket);
                    return None;
                }
                collapsed_spans += bucket.collapsed_count();
                collapsed_fields_metrics += bucket.collapsed_fields_metrics();
                #[cfg(feature = "stats-obfuscation")]
                let obfuscated = bucket.obfuscated;
                #[cfg(not(feature = "stats-obfuscation"))]
                let obfuscated = false;
                Some((obfuscated, encode(bucket, self.bucket_size)))
            })
            .collect();
        if collapsed_spans > 0 {
            debug!(
                max_entries_per_bucket = self.cardinality_limits.whole_key_limit,
                collapsed_spans,
                "Client-side stats values have been collapsed to 'tracer_blocked_value'. This is due to the cardinality exceeding DD_TRACE_STATS_CARDINALITY_LIMIT"
            );
        }

        let mut obfuscated_buckets = Vec::new();
        let mut unobfuscated_buckets = Vec::new();
        for (obfuscated, bucket) in buckets_pb {
            if obfuscated {
                obfuscated_buckets.push(bucket);
            } else {
                unobfuscated_buckets.push(bucket);
            }
        }

        FlushResult {
            obfuscated_buckets,
            unobfuscated_buckets,
            collapsed_spans,
            collapsed_fields_metrics,
        }
    }
}

#[cfg(feature = "stats-obfuscation")]
impl StatsComputationObfuscationConfig {
    pub fn disabled() -> SharedStatsComputationObfuscationConfig {
        use arc_swap::ArcSwap;
        use std::sync::Arc;

        Arc::new(ArcSwap::from_pointee(
            StatsComputationObfuscationConfig::default(),
        ))
    }
}

#[cfg(test)]
mod tests;
