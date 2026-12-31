// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Reusable EVP flagevaluation payload, coalescing, serialization, and sender
//! primitives for the `flageval-worker` ingestion schema.
//!
//! Two-tier aggregation (full → degraded → drop-counted), context pruning,
//! payload-limit degradation, JSON POST encoding, and Agent EVP proxy sending
//! live here so native FFE consumers can share the same behavior independent of
//! sidecar dispatch.
//!
//! Serialization note (bincode wire vs EVP POST): these types cross the
//! worker→sidecar IPC boundary, which is encoded with **bincode** — a
//! non-self-describing format whose derived `Deserialize` reads every field in
//! declaration order. `#[serde(skip_serializing_if = ...)]` is therefore
//! **incompatible** with the bincode wire: a skipped field is omitted on
//! serialize but still expected on deserialize, causing field misalignment and
//! a dropped batch. For that reason **all fields here are always serialized**
//! (no `skip_serializing_if`). The flageval-worker EVP schema rejects null /
//! empty placeholders (especially for degraded-tier events), so
//! [`encode_flag_evaluation_payloads`] strips null / empty placeholder entries
//! from the JSON before the HTTP POST, reproducing the old skip semantics only
//! on the outbound wire. `#[serde(default)]` is kept on fields that have it for
//! named-format deserialize robustness; it does not make changed bincode
//! layouts backward compatible. Build and release the native sender and
//! sidecar receiver together using matching headers and artifacts.

use super::FfeTelemetryContext;
use super::features::features_map;
pub use super::features::{
    MAX_FEATURE_TEXT_LENGTH, MAX_FEATURES, MAX_FEATURES_BYTES, canonical_features_json,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

mod privacy;
pub use privacy::{ContextTruncationReason, FieldOmissions};
mod sender;
pub use sender::{
    EVP_FLAGEVALUATION_PATH, EVP_PAYLOAD_SIZE_LIMIT, EVP_SUBDOMAIN_HEADER, EVP_SUBDOMAIN_VALUE,
    FlagEvaluationEvpSendConfig, flagevaluation_agent_proxy_endpoint, send_flag_evaluation_batch,
    send_flag_evaluation_batch_v2,
};

// ── Aggregation caps ────────────────────────────────────────────────────────
pub const EVAL_SCALE_TARGET_FLAGS: usize = 2_500;
pub const EVAL_SCALE_FULL_BUCKETS_PER_FLAG: usize = 50;
pub const EVAL_SCALE_USERS_PER_FLAG: usize = 1_000;
pub const EVAL_SCALE_PER_FLAG_HEADROOM_MULTIPLIER: usize = 10;
pub const EVAL_SCALE_DEGRADED_BUCKETS_PER_FLAG: usize = 10;
pub const EVAL_SCALE_FULL_BUCKET_TARGET: usize =
    EVAL_SCALE_TARGET_FLAGS * EVAL_SCALE_FULL_BUCKETS_PER_FLAG;
pub const EVAL_SCALE_PER_FLAG_BUCKET_TARGET: usize =
    EVAL_SCALE_PER_FLAG_HEADROOM_MULTIPLIER * EVAL_SCALE_USERS_PER_FLAG;
pub const EVAL_SCALE_DEGRADED_BUCKET_TARGET: usize =
    EVAL_SCALE_TARGET_FLAGS * EVAL_SCALE_DEGRADED_BUCKETS_PER_FLAG;
/// Maximum number of distinct full-tier buckets across all flags.
pub const GLOBAL_CAP: usize = 131_072;
/// Maximum number of full-tier buckets for a single flag.
pub const PER_FLAG_CAP: usize = EVAL_SCALE_PER_FLAG_BUCKET_TARGET;
/// Maximum number of distinct degraded-tier buckets across all flags.
pub const DEGRADED_CAP: usize = 32_768;
/// Maximum number of aggregated rows to include in one EVP POST body.
pub const MAX_EVENTS_PER_POST: usize = 512;

// ── Context pruning bounds ───────────────────────────────────────────────────
/// Maximum number of context fields to include in a full-tier event.
pub const MAX_CONTEXT_FIELDS: usize = 256;
/// Maximum Unicode character count of a context key or string. Values exceeding this
/// are skipped entirely (not truncated) to avoid partial-data misattribution.
pub const MAX_FIELD_LENGTH: usize = 256;
/// Maximum nested context path depth accepted from FFI callers. A scalar at
/// `a.b.c.d` is retained; fields nested below that depth are skipped.
pub const MAX_CONTEXT_DEPTH: usize = 4;

// ── Top-level batch ──────────────────────────────────────────────────────────

/// Batch wrapper for EVP flagevaluation events.
///
/// Serializes to:
/// ```json
/// { "context": { "service": "…", "env": "…", "version": "…" },
///   "flagEvaluations": [ … ] }
/// ```
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FfeFlagEvaluationBatch {
    pub context: FfeTelemetryContext,
    #[serde(rename = "flagEvaluations")]
    pub flag_evaluations: Vec<FfeFlagEvaluationEvent>,
}

/// Versioned batch carrying feature flag environment identity per evaluation.
///
/// The wrapper keeps [`FfeFlagEvaluationBatch`] source-compatible for existing Rust callers and
/// gives the bincode IPC wire an explicit, coordinated layout for environment-aware senders.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FfeFlagEvaluationBatchV2 {
    pub context: FfeTelemetryContext,
    pub flag_evaluations: Vec<FfeFlagEvaluationEventV2>,
}

impl From<FfeFlagEvaluationBatch> for FfeFlagEvaluationBatchV2 {
    fn from(batch: FfeFlagEvaluationBatch) -> Self {
        Self {
            context: batch.context,
            flag_evaluations: batch
                .flag_evaluations
                .into_iter()
                .map(FfeFlagEvaluationEventV2::from)
                .collect(),
        }
    }
}

// ── Per-event payload ────────────────────────────────────────────────────────

/// A single aggregated flag evaluation event.
///
/// **All fields are always serialized** (no `skip_serializing_if`) so the type
/// is safe over the non-self-describing bincode IPC wire (see the module-level
/// serialization note). The degraded tier therefore serializes optional fields
/// as `null`/`false` on the wire; the EVP payload encoder
/// ([`encode_flag_evaluation_payloads`]) strips those null/empty placeholders
/// before the EVP POST so the flageval-worker schema sees no null placeholders.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub struct FfeFlagEvaluationEvent {
    /// Unix timestamp of the aggregation window (milliseconds).
    pub timestamp: i64,
    /// Required: the flag key.
    pub flag: FlagKey,
    /// Earliest evaluation in this bucket (milliseconds since epoch).
    pub first_evaluation: i64,
    /// Latest evaluation in this bucket (milliseconds since epoch).
    pub last_evaluation: i64,
    /// Number of evaluations folded into this bucket.
    pub evaluation_count: u64,

    // Optional fields — present in the full tier, `None` in the degraded tier.
    // Serialized as `null` on the bincode wire; the flusher strips them.
    /// Variant key; absent when the evaluation returned the runtime default
    /// (no variant assigned).
    #[serde(default)]
    pub variant: Option<VariantKey>,
    /// Allocation key from the UFC rule that produced this evaluation.
    #[serde(default)]
    pub allocation: Option<AllocationKey>,
    /// Targeting rule key from UFC metadata. Omit when no real rule metadata exists.
    #[serde(default)]
    pub targeting_rule: Option<TargetingRuleKey>,
    /// Targeting key identifying the evaluation subject.
    #[serde(default)]
    pub targeting_key: Option<String>,
    /// Pruned evaluation context (≤256 fields, values ≤256 chars, skip-not-truncate).
    #[serde(default)]
    pub context: Option<FlagEvalEventContext>,
    /// Evaluation error, if any.
    #[serde(default)]
    pub error: Option<EvalError>,

    // Optional field — may appear in either tier.
    /// `true` when the evaluation returned the SDK runtime default (absent
    /// variant, not a UFC-assigned variant). Serialized as `false` on the wire
    /// when unset; the flusher strips the `false` placeholder before the POST.
    /// `#[serde(default)]` keeps deserialization robust when the field is absent.
    #[serde(default)]
    pub runtime_default_used: bool,

    /// Split features routed to evaluation counts, as a canonical JSON object
    /// string (see [`canonical_features_json`]). Part of the bucket key in both
    /// tiers and kept regardless of consent, so a reduced row never merges
    /// buckets whose retained features differ. Inputs that differ only in
    /// features dropped by the limits share a bucket.
    #[serde(default)]
    pub features: Option<String>,

    /// Consent from the configuration used for this evaluation. Internal IPC
    /// metadata only; never included in the EVP payload.
    #[serde(default)]
    pub observe_full_evaluation_data: bool,
    /// Explicit tier prevents a keyless full row being mistaken for a degraded
    /// row. Degraded output always omits targeting identity and context.
    #[serde(default)]
    pub is_degraded: bool,
    /// Internal omission reasons accumulated before aggregation, never EVP data.
    #[serde(default)]
    pub field_omissions: FieldOmissions,
}

/// Versioned event carrying the identity of the feature flag environment used for evaluation.
///
/// `event` intentionally remains a nested field on the bincode IPC wire. EVP JSON encoding
/// flattens its fields and inserts `environment` at the top level.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub struct FfeFlagEvaluationEventV2 {
    pub event: FfeFlagEvaluationEvent,
    /// Absent when no configuration was evaluated or both identity fields are unavailable.
    #[serde(default)]
    pub environment: Option<FlagEvaluationEnvironment>,
}

impl std::fmt::Debug for FfeFlagEvaluationEventV2 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // This wrapper also crosses IPC, whose request Debug output is used by
        // oversized-message warnings and receiver trace logging. Delegate only
        // to the redacted event summary and never print environment identity.
        f.debug_struct("FfeFlagEvaluationEventV2")
            .field("event", &self.event)
            .finish_non_exhaustive()
    }
}

impl From<FfeFlagEvaluationEvent> for FfeFlagEvaluationEventV2 {
    fn from(event: FfeFlagEvaluationEvent) -> Self {
        Self {
            event,
            environment: None,
        }
    }
}

impl FfeFlagEvaluationEvent {
    /// Normalize optional telemetry fields without changing the evaluation.
    /// Called at ingress and repeated independently before aggregation.
    pub fn normalize(&mut self) {
        normalize_for_aggregation(self);
    }
}

impl std::fmt::Debug for FfeFlagEvaluationEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // IPC request Debug is used by both oversized-message warnings and
        // receiver trace logging. Never include customer-controlled fields.
        f.debug_struct("FfeFlagEvaluationEvent")
            .field("evaluation_count", &self.evaluation_count)
            .field(
                "observe_full_evaluation_data",
                &self.observe_full_evaluation_data,
            )
            .field("is_degraded", &self.is_degraded)
            .finish_non_exhaustive()
    }
}

// ── Field sub-types ──────────────────────────────────────────────────────────

/// Holds the flag key for the `flag` field.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FlagKey {
    pub key: String,
}

/// Stable identity and display name of the feature flag environment.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct FlagEvaluationEnvironment {
    /// Stable environment identifier. Empty for legacy configurations.
    #[serde(default)]
    pub id: String,
    /// Environment name captured from the same configuration as `id`.
    #[serde(default)]
    pub name: String,
}

/// Holds the variant key for the `variant` field.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct VariantKey {
    pub key: String,
}

/// Holds the allocation key for the `allocation` field.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AllocationKey {
    pub key: String,
}

/// Holds the targeting rule key for the `targeting_rule` field.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TargetingRuleKey {
    pub key: String,
}

/// Holds the error message for the `error` field.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EvalError {
    pub message: String,
}

impl EvalError {
    /// Omit empty errors and copy only the allowed code, never the original text.
    pub fn from_message(message: &str) -> Option<Self> {
        (!message.is_empty()).then(|| Self {
            message: privacy::error_code(message).to_owned(),
        })
    }
}

/// Per-event context object.
///
/// `evaluation` carries the pruned context attributes; `dd.service` carries the
/// originating service name for cross-service attribution.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FlagEvalEventContext {
    /// Pruned evaluation context attributes (≤256 fields, values ≤256 chars),
    /// carried over the wire as a **JSON-object string** (e.g. `{"plan":"premium"}`).
    ///
    /// The sidecar IPC codec is bincode, which cannot (de)serialize
    /// `serde_json::Value` (it relies on `deserialize_any`, which bincode
    /// rejects). To keep the bincode wire encodable, the pruned context is
    /// stringified at event-build time and re-expanded into a JSON object by the
    /// shared EVP encoder ([`encode_flag_evaluation_payloads`]) before the EVP
    /// POST, so the on-the-wire EVP schema (`context.evaluation` as an object)
    /// is unchanged. `Eq` is preserved because `String` is `Eq`.
    ///
    /// Always serialized (no `skip_serializing_if`) for bincode-wire safety;
    /// the EVP payload encoder strips it when `None` → `null`.
    #[serde(default)]
    pub evaluation: Option<String>,
    /// Datadog-specific context sub-object. Always serialized for bincode-wire
    /// safety; the flusher strips it when `None` → `null` (and recursively
    /// removes the enclosing `context` object if it becomes empty).
    #[serde(default)]
    pub dd: Option<ContextDD>,
}

/// Datadog-specific context fields inside the per-event `context.dd` object.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ContextDD {
    /// Originating service name. Always serialized for bincode-wire safety; the
    /// flusher strips it when empty (`""`), reproducing the old
    /// `skip_serializing_if = "String::is_empty"` semantics on the POST.
    #[serde(default)]
    pub service: String,
}

// ── Context pruning ──────────────────────────────────────────────────────────

/// Parse borrowed JSON and return an owned, pruned context using the same limits
/// as aggregation and output. The input is neither modified nor retained.
/// Callers must check consent before inspecting context. Parsing still visits the
/// full JSON input; only the subsequent snapshot traversal/retention is bounded.
/// Invalid or non-object JSON is omitted and records `SnapshotError`.
pub fn prune_context_json(raw: &str, omissions: &mut FieldOmissions) -> Option<String> {
    privacy::context_json(raw, omissions)
}

/// Prune evaluation context attributes to satisfy the flagevaluation bounds:
/// - Only the first `MAX_CONTEXT_FIELDS` (256) entries are inspected. Rejected fields consume
///   inspection slots, so fewer entries may be retained.
/// - String values longer than `MAX_FIELD_LENGTH` (256 chars) are **skipped** (not truncated) to
///   avoid partial-data misattribution.
/// - Scalar non-string values (bool, number, null) are kept regardless of their display length.
///   Nested containers are subject to the snapshot's width, depth, and node limits.
/// - Keys are iterated in sorted order for deterministic canonical-key stability; the returned
///   `BTreeMap` preserves that order.
pub fn prune_context(
    attrs: &BTreeMap<String, serde_json::Value>,
) -> BTreeMap<String, serde_json::Value> {
    privacy::context_map(attrs)
}

#[derive(Default)]
pub struct FlagEvaluationEvpPayloadBuildResult {
    pub payloads: Vec<String>,
    pub dropped_oversized_rows: u64,
    pub degraded_oversized_rows: u64,
    pub payload_splits: u64,
}

#[derive(Default)]
pub struct FlagEvaluationEvpWriterStats {
    /// Represented evaluations affected by each finite context-loss reason.
    pub context_truncated: [u64; ContextTruncationReason::COUNT],
    /// Represented evaluations with invalid targeting text, not dropped rows.
    pub targeting_key_omitted: u64,
    pub rows_dropped_degraded_cap: u64,
    pub rows_dropped_payload_limit: u64,
    pub rows_degraded_cardinality_cap: u64,
    pub rows_degraded_payload_limit: u64,
    pub payload_splits: u64,
}

#[derive(Default)]
struct FlagEvaluationEvpWriterCounters {
    context_truncated: [AtomicU64; ContextTruncationReason::COUNT],
    targeting_key_omitted: AtomicU64,
    rows_dropped_degraded_cap: AtomicU64,
    rows_dropped_payload_limit: AtomicU64,
    rows_degraded_cardinality_cap: AtomicU64,
    rows_degraded_payload_limit: AtomicU64,
    payload_splits: AtomicU64,
}

impl FlagEvaluationEvpWriterCounters {
    fn record_field_omissions(&self, event: &mut FfeFlagEvaluationEvent) {
        let omissions = std::mem::take(&mut event.field_omissions);
        for reason in ContextTruncationReason::iter() {
            if omissions.contains_context(reason) {
                add_counter(
                    &self.context_truncated[reason as usize],
                    event.evaluation_count,
                );
            }
        }
        if omissions.targeting_key_invalid {
            add_counter(&self.targeting_key_omitted, event.evaluation_count);
        }
    }
    fn add_rows_dropped_degraded_cap(&self, count: u64) {
        add_counter(&self.rows_dropped_degraded_cap, count);
    }

    fn add_rows_dropped_payload_limit(&self, count: u64) {
        add_counter(&self.rows_dropped_payload_limit, count);
    }

    fn add_rows_degraded_cardinality_cap(&self, count: u64) {
        add_counter(&self.rows_degraded_cardinality_cap, count);
    }

    fn add_rows_degraded_payload_limit(&self, count: u64) {
        add_counter(&self.rows_degraded_payload_limit, count);
    }

    fn add_payload_splits(&self, count: u64) {
        add_counter(&self.payload_splits, count);
    }

    fn collect_writer_stats(&self) -> FlagEvaluationEvpWriterStats {
        FlagEvaluationEvpWriterStats {
            context_truncated: self
                .context_truncated
                .each_ref()
                .map(|c| c.swap(0, Ordering::Relaxed)),
            targeting_key_omitted: self.targeting_key_omitted.swap(0, Ordering::Relaxed),
            rows_dropped_degraded_cap: self.rows_dropped_degraded_cap.swap(0, Ordering::Relaxed),
            rows_dropped_payload_limit: self.rows_dropped_payload_limit.swap(0, Ordering::Relaxed),
            rows_degraded_cardinality_cap: self
                .rows_degraded_cardinality_cap
                .swap(0, Ordering::Relaxed),
            rows_degraded_payload_limit: self
                .rows_degraded_payload_limit
                .swap(0, Ordering::Relaxed),
            payload_splits: self.payload_splits.swap(0, Ordering::Relaxed),
        }
    }
}

fn add_counter(counter: &AtomicU64, count: u64) {
    if count > 0 {
        counter.fetch_add(count, Ordering::Relaxed);
    }
}

#[derive(Clone, Eq, Hash, PartialEq)]
struct EventKey {
    // Degraded rows intentionally ignore consent, unlike full-detail rows.
    consent: Option<bool>,
    environment: Option<FlagEvaluationEnvironment>,
    flag_key: String,
    variant_key: Option<String>,
    allocation_key: Option<String>,
    targeting_rule_key: Option<String>,
    targeting_key: Option<String>,
    context_evaluation: Option<String>,
    context_dd_service: Option<String>,
    error_message: Option<String>,
    runtime_default_used: bool,
    features: Option<String>,
}

impl EventKey {
    fn new(event: &FfeFlagEvaluationEventV2) -> Self {
        let environment = event.environment.clone();
        let event = &event.event;
        if event.is_degraded {
            return Self::degraded_with_environment(event, environment);
        }
        Self {
            consent: Some(event.observe_full_evaluation_data),
            environment,
            flag_key: event.flag.key.clone(),
            variant_key: event.variant.as_ref().map(|v| v.key.clone()),
            allocation_key: event.allocation.as_ref().map(|a| a.key.clone()),
            targeting_rule_key: event.targeting_rule.as_ref().map(|r| r.key.clone()),
            targeting_key: event.targeting_key.clone(),
            context_evaluation: event
                .context
                .as_ref()
                .and_then(|context| context.evaluation.clone()),
            context_dd_service: event
                .context
                .as_ref()
                .and_then(|context| context.dd.as_ref().map(|dd| dd.service.clone())),
            error_message: event.error.as_ref().map(|e| e.message.clone()),
            runtime_default_used: event.runtime_default_used,
            features: event.features.clone(),
        }
    }

    fn degraded(event: &FfeFlagEvaluationEventV2) -> Self {
        Self::degraded_with_environment(&event.event, event.environment.clone())
    }

    fn degraded_with_environment(
        event: &FfeFlagEvaluationEvent,
        environment: Option<FlagEvaluationEnvironment>,
    ) -> Self {
        Self {
            consent: None,
            environment,
            flag_key: event.flag.key.clone(),
            variant_key: event.variant.as_ref().map(|v| v.key.clone()),
            allocation_key: event.allocation.as_ref().map(|a| a.key.clone()),
            targeting_rule_key: event.targeting_rule.as_ref().map(|r| r.key.clone()),
            targeting_key: None,
            context_evaluation: None,
            context_dd_service: None,
            error_message: event.error.as_ref().map(|e| e.message.clone()),
            runtime_default_used: event.runtime_default_used,
            features: event.features.clone(),
        }
    }
}

struct PendingDestination<D> {
    destination: D,
    context: FfeTelemetryContext,
    events: HashMap<EventKey, FfeFlagEvaluationEventV2>,
}

struct CoalescerState<D> {
    destinations: HashMap<D, PendingDestination<D>>,
    flush_running: bool,
    pending_bucket_count: usize,
    full_bucket_count: usize,
    full_bucket_count_by_flag: HashMap<String, usize>,
    degraded_bucket_count: usize,
    dropped_overflow: u64,
}

// Keep this manual: deriving `Default` adds an unnecessary `D: Default` bound,
// but the empty state only needs default maps and counters.
impl<D> Default for CoalescerState<D> {
    fn default() -> Self {
        Self {
            destinations: HashMap::new(),
            flush_running: false,
            pending_bucket_count: 0,
            full_bucket_count: 0,
            full_bucket_count_by_flag: HashMap::new(),
            degraded_bucket_count: 0,
            dropped_overflow: 0,
        }
    }
}

/// Shared flagevaluation coalescer.
///
/// The generic destination is owned by the transport adapter. For the sidecar it
/// is the EVP proxy endpoint plus batch context; an agentless sender can use
/// its own endpoint identity without changing aggregation semantics.
pub struct FlagEvaluationEvpCoalescer<D> {
    state: Arc<Mutex<CoalescerState<D>>>,
    writer_stats: Arc<FlagEvaluationEvpWriterCounters>,
}

impl<D> Clone for FlagEvaluationEvpCoalescer<D> {
    fn clone(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
            writer_stats: Arc::clone(&self.writer_stats),
        }
    }
}

// Keep this manual so callers can use destination key types without `Default`.
impl<D> Default for FlagEvaluationEvpCoalescer<D> {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(CoalescerState::default())),
            writer_stats: Arc::new(FlagEvaluationEvpWriterCounters::default()),
        }
    }
}

impl<D> FlagEvaluationEvpCoalescer<D>
where
    D: Clone + Eq + Hash,
{
    /// Enqueue a batch and return whether the caller should start a flush loop.
    pub fn enqueue(&self, destination: D, batch: FfeFlagEvaluationBatch) -> bool {
        self.enqueue_v2(destination, batch.into())
    }

    /// Enqueue an environment-aware batch and return whether the caller should start a flush loop.
    pub fn enqueue_v2(&self, destination: D, mut batch: FfeFlagEvaluationBatchV2) -> bool {
        if batch.flag_evaluations.is_empty() {
            return false;
        }

        // Parsing and pruning only need the owned event, not shared aggregation
        // state. Keep that work out of the lock used by other enqueues and flushes.
        for event in &mut batch.flag_evaluations {
            normalize_for_aggregation(&mut event.event);
        }

        let mut state = lock_or_recover(&self.state);
        state
            .destinations
            .entry(destination.clone())
            .or_insert_with(|| PendingDestination {
                destination: destination.clone(),
                context: batch.context,
                events: HashMap::new(),
            });

        for mut event in batch.flag_evaluations {
            self.writer_stats.record_field_omissions(&mut event.event);
            let key = EventKey::new(&event);
            if merge_pending_event(&mut state, &destination, &key, &event) {
                continue;
            }

            let flag_key = event.event.flag.key.clone();
            let full_bucket_count_for_flag = state
                .full_bucket_count_by_flag
                .get(&flag_key)
                .copied()
                .unwrap_or(0);

            if !event.event.is_degraded
                && state.full_bucket_count < GLOBAL_CAP
                && full_bucket_count_for_flag < PER_FLAG_CAP
            {
                if insert_pending_event(&mut state, &destination, key, event) {
                    state.full_bucket_count += 1;
                    *state.full_bucket_count_by_flag.entry(flag_key).or_default() += 1;
                }
                continue;
            }

            let was_degraded_on_arrival = event.event.is_degraded;
            event.event.targeting_key = None;
            event.event.context = None;
            event.event.is_degraded = true;
            let evaluation_count = event.event.evaluation_count;
            let degraded_key = EventKey::degraded(&event);
            if merge_pending_event(&mut state, &destination, &degraded_key, &event) {
                if !was_degraded_on_arrival {
                    self.writer_stats
                        .add_rows_degraded_cardinality_cap(evaluation_count);
                }
                continue;
            }

            if state.degraded_bucket_count >= DEGRADED_CAP
                || state.pending_bucket_count >= GLOBAL_CAP + DEGRADED_CAP
            {
                state.dropped_overflow = state.dropped_overflow.saturating_add(evaluation_count);
                self.writer_stats
                    .add_rows_dropped_degraded_cap(evaluation_count);
                continue;
            }

            if insert_pending_event(&mut state, &destination, degraded_key, event) {
                state.degraded_bucket_count += 1;
                if !was_degraded_on_arrival {
                    self.writer_stats
                        .add_rows_degraded_cardinality_cap(evaluation_count);
                }
            }
        }

        if state.flush_running {
            false
        } else {
            state.flush_running = true;
            true
        }
    }

    pub fn take_batches(&self) -> Vec<(D, FfeFlagEvaluationBatch)> {
        self.take_batches_v2()
            .into_iter()
            .map(|(destination, batch)| {
                (
                    destination,
                    FfeFlagEvaluationBatch {
                        context: batch.context,
                        flag_evaluations: batch
                            .flag_evaluations
                            .into_iter()
                            .map(|event| event.event)
                            .collect(),
                    },
                )
            })
            .collect()
    }

    /// Drain pending environment-aware batches.
    pub fn take_batches_v2(&self) -> Vec<(D, FfeFlagEvaluationBatchV2)> {
        let mut state = lock_or_recover(&self.state);
        if state.dropped_overflow > 0 {
            tracing::warn!(
                "ffe flagevaluation coalescer dropped {} pending bucket(s) after cardinality cap",
                state.dropped_overflow
            );
            state.dropped_overflow = 0;
        }

        let destinations = std::mem::take(&mut state.destinations);
        state.pending_bucket_count = 0;
        state.full_bucket_count = 0;
        state.full_bucket_count_by_flag.clear();
        state.degraded_bucket_count = 0;
        destinations
            .into_values()
            .filter_map(|pending| {
                if pending.events.is_empty() {
                    return None;
                }
                Some((
                    pending.destination,
                    FfeFlagEvaluationBatchV2 {
                        context: pending.context,
                        flag_evaluations: pending.events.into_values().collect(),
                    },
                ))
            })
            .collect()
    }

    /// Return true when the caller's flush loop can stop.
    pub fn finish_flush_cycle(&self) -> bool {
        let mut state = lock_or_recover(&self.state);
        if state.destinations.is_empty() {
            state.flush_running = false;
            true
        } else {
            false
        }
    }

    pub fn collect_writer_stats(&self) -> FlagEvaluationEvpWriterStats {
        self.writer_stats.collect_writer_stats()
    }

    pub fn record_payload_build_result(&self, result: &FlagEvaluationEvpPayloadBuildResult) {
        self.writer_stats
            .add_rows_dropped_payload_limit(result.dropped_oversized_rows);
        self.writer_stats
            .add_rows_degraded_payload_limit(result.degraded_oversized_rows);
        self.writer_stats.add_payload_splits(result.payload_splits);
    }

    #[cfg(test)]
    fn force_bucket_counts_for_test(&self, full_bucket_count: usize, degraded_bucket_count: usize) {
        let mut state = lock_or_recover(&self.state);
        state.flush_running = true;
        state.full_bucket_count = full_bucket_count;
        state.degraded_bucket_count = degraded_bucket_count;
        state.pending_bucket_count = full_bucket_count.saturating_add(degraded_bucket_count);
    }
}

fn lock_or_recover<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn merge_pending_event<D>(
    state: &mut CoalescerState<D>,
    destination: &D,
    key: &EventKey,
    event: &FfeFlagEvaluationEventV2,
) -> bool
where
    D: Eq + Hash,
{
    let Some(pending) = state.destinations.get_mut(destination) else {
        return false;
    };

    if let Some(existing) = pending.events.get_mut(key) {
        merge_event(&mut existing.event, &event.event);
        true
    } else {
        false
    }
}

fn insert_pending_event<D>(
    state: &mut CoalescerState<D>,
    destination: &D,
    key: EventKey,
    event: FfeFlagEvaluationEventV2,
) -> bool
where
    D: Eq + Hash,
{
    let Some(pending) = state.destinations.get_mut(destination) else {
        tracing::warn!("ffe flagevaluation coalescer missing pending destination; dropping event");
        return false;
    };

    pending.events.insert(key, event);
    state.pending_bucket_count += 1;
    true
}

fn normalize_for_aggregation(event: &mut FfeFlagEvaluationEvent) {
    if event.is_degraded {
        event.targeting_key = None;
        event.context = None;
    } else if !event.observe_full_evaluation_data {
        if let Some(context) = event.context.as_mut() {
            context.evaluation = None;
        }
    } else if let Some(context) = event.context.as_mut() {
        context.evaluation = context
            .evaluation
            .as_deref()
            .and_then(|raw| privacy::context_json(raw, &mut event.field_omissions));
    }
    if let Some(features) = event.features.as_deref() {
        event.features = canonical_features_json(features);
    }
    if let Some(error) = event.error.as_mut() {
        if error.message.is_empty() {
            event.error = None;
        } else {
            let code = privacy::error_code(&error.message);
            if error.message != code {
                error.message = code.to_owned();
            }
        }
    }
}

fn merge_event(existing: &mut FfeFlagEvaluationEvent, incoming: &FfeFlagEvaluationEvent) {
    existing.observe_full_evaluation_data &= incoming.observe_full_evaluation_data;
    existing.timestamp = existing.timestamp.max(incoming.timestamp);
    existing.first_evaluation = existing.first_evaluation.min(incoming.first_evaluation);
    existing.last_evaluation = existing.last_evaluation.max(incoming.last_evaluation);
    existing.evaluation_count = existing
        .evaluation_count
        .saturating_add(incoming.evaluation_count);
}

pub fn encode_flag_evaluation_payloads(
    batch: FfeFlagEvaluationBatch,
    payload_size_limit: usize,
) -> Result<FlagEvaluationEvpPayloadBuildResult, serde_json::Error> {
    encode_flag_evaluation_payloads_v2(batch.into(), payload_size_limit)
}

/// Encode an environment-aware batch into bounded EVP payloads.
pub fn encode_flag_evaluation_payloads_v2(
    batch: FfeFlagEvaluationBatchV2,
    payload_size_limit: usize,
) -> Result<FlagEvaluationEvpPayloadBuildResult, serde_json::Error> {
    let FfeFlagEvaluationBatchV2 {
        context,
        flag_evaluations,
    } = batch;

    let context_json = build_context_payload(&context)?;
    let payload_prefix = format!(r#"{{"context":{context_json},"flagEvaluations":["#);
    let payload_suffix = "]}";
    let base_payload_size = payload_prefix.len() + payload_suffix.len();

    let mut result = FlagEvaluationEvpPayloadBuildResult::default();
    let mut current_events = Vec::new();
    let mut current_size = base_payload_size;

    for event in flag_evaluations {
        if current_events.len() >= MAX_EVENTS_PER_POST {
            push_payload(
                &mut result.payloads,
                &payload_prefix,
                payload_suffix,
                &mut current_events,
            );
            current_size = base_payload_size;
        }

        let mut encoded_event = build_event_payload_v2(&event)?;
        let mut event_size = encoded_event.len();
        if !single_event_fits(base_payload_size, event_size, payload_size_limit) {
            let Some(degraded_event) = degrade_event_for_payload_limit(&event) else {
                result.dropped_oversized_rows = result
                    .dropped_oversized_rows
                    .saturating_add(event.event.evaluation_count);
                continue;
            };

            let degraded_encoded_event = build_event_payload_v2(&degraded_event)?;
            let degraded_event_size = degraded_encoded_event.len();
            if !single_event_fits(base_payload_size, degraded_event_size, payload_size_limit) {
                result.dropped_oversized_rows = result
                    .dropped_oversized_rows
                    .saturating_add(event.event.evaluation_count);
                continue;
            }

            encoded_event = degraded_encoded_event;
            event_size = degraded_event_size;
            result.degraded_oversized_rows = result
                .degraded_oversized_rows
                .saturating_add(degraded_event.event.evaluation_count);
        }

        let separator_size = usize::from(!current_events.is_empty());
        if current_size + separator_size + event_size > payload_size_limit
            && !current_events.is_empty()
        {
            push_payload(
                &mut result.payloads,
                &payload_prefix,
                payload_suffix,
                &mut current_events,
            );
            current_size = base_payload_size;
        }

        let separator_size = usize::from(!current_events.is_empty());
        current_size += separator_size + event_size;
        current_events.push(encoded_event);
    }

    if !current_events.is_empty() {
        push_payload(
            &mut result.payloads,
            &payload_prefix,
            payload_suffix,
            &mut current_events,
        );
    }
    result.payload_splits = result.payloads.len().saturating_sub(1) as u64;

    Ok(result)
}

fn single_event_fits(
    base_payload_size: usize,
    event_size: usize,
    payload_size_limit: usize,
) -> bool {
    base_payload_size.saturating_add(event_size) <= payload_size_limit
}

fn push_payload(
    payloads: &mut Vec<String>,
    payload_prefix: &str,
    payload_suffix: &str,
    encoded_events: &mut Vec<String>,
) {
    debug_assert!(
        !encoded_events.is_empty(),
        "callers should only push non-empty payload event groups"
    );
    if encoded_events.is_empty() {
        return;
    }

    let events_size: usize = encoded_events.iter().map(String::len).sum();
    let separators_size = encoded_events.len().saturating_sub(1);
    let mut payload = String::with_capacity(
        payload_prefix.len() + events_size + separators_size + payload_suffix.len(),
    );
    payload.push_str(payload_prefix);
    for (idx, event) in encoded_events.iter().enumerate() {
        if idx > 0 {
            payload.push(',');
        }
        payload.push_str(event);
    }
    payload.push_str(payload_suffix);
    payloads.push(payload);
    encoded_events.clear();
}

fn degrade_event_for_payload_limit(
    event: &FfeFlagEvaluationEventV2,
) -> Option<FfeFlagEvaluationEventV2> {
    if event.event.is_degraded
        || (event.event.targeting_key.is_none() && event.event.context.is_none())
    {
        return None;
    }

    Some(FfeFlagEvaluationEventV2 {
        environment: event.environment.clone(),
        event: FfeFlagEvaluationEvent {
            timestamp: event.event.timestamp,
            flag: event.event.flag.clone(),
            first_evaluation: event.event.first_evaluation,
            last_evaluation: event.event.last_evaluation,
            evaluation_count: event.event.evaluation_count,
            variant: event.event.variant.clone(),
            allocation: event.event.allocation.clone(),
            targeting_rule: event.event.targeting_rule.clone(),
            targeting_key: None,
            context: None,
            error: event.event.error.clone(),
            runtime_default_used: event.event.runtime_default_used,
            features: event.event.features.clone(),
            observe_full_evaluation_data: event.event.observe_full_evaluation_data,
            is_degraded: true,
            field_omissions: event.event.field_omissions,
        },
    })
}

#[cfg(test)]
fn build_payload(batch: &FfeFlagEvaluationBatch) -> Result<String, serde_json::Error> {
    let context_json = build_context_payload(&batch.context)?;
    let mut encoded_events = Vec::with_capacity(batch.flag_evaluations.len());
    for event in &batch.flag_evaluations {
        encoded_events.push(build_event_payload(event)?);
    }

    Ok(build_payload_from_encoded_events(
        &context_json,
        &encoded_events,
    ))
}

#[cfg(test)]
fn build_payload_v2(batch: &FfeFlagEvaluationBatchV2) -> Result<String, serde_json::Error> {
    let context_json = build_context_payload(&batch.context)?;
    let mut encoded_events = Vec::with_capacity(batch.flag_evaluations.len());
    for event in &batch.flag_evaluations {
        encoded_events.push(build_event_payload_v2(event)?);
    }

    Ok(build_payload_from_encoded_events(
        &context_json,
        &encoded_events,
    ))
}

fn build_context_payload(context: &FfeTelemetryContext) -> Result<String, serde_json::Error> {
    let mut value = serde_json::to_value(context)?;
    strip_placeholders(&mut value);
    serde_json::to_string(&value)
}

#[cfg(test)]
fn build_event_payload(event: &FfeFlagEvaluationEvent) -> Result<String, serde_json::Error> {
    build_event_payload_v2(&event.clone().into())
}

fn build_event_payload_v2(event: &FfeFlagEvaluationEventV2) -> Result<String, serde_json::Error> {
    let mut value = serde_json::to_value(&event.event)?;
    if let Some(object) = value.as_object_mut() {
        object.remove("observe_full_evaluation_data");
        object.remove("is_degraded");
        object.remove("field_omissions");
        if let Some(environment) = &event.environment {
            let mut environment = serde_json::to_value(environment)?;
            if let Some(environment) = environment.as_object_mut() {
                environment.retain(|_, value| value.as_str().is_none_or(|value| !value.is_empty()));
                if !environment.is_empty() {
                    object.insert(
                        "environment".into(),
                        serde_json::Value::Object(environment.clone()),
                    );
                }
            }
        }
        if event.event.is_degraded {
            object.remove("targeting_key");
            object.remove("context");
        } else if !event.event.observe_full_evaluation_data {
            if let Some(key) = &event.event.targeting_key {
                object.insert(
                    "targeting_key".into(),
                    privacy::protected_targeting_key(key).into(),
                );
            }
            if let Some(context) = object
                .get_mut("context")
                .and_then(serde_json::Value::as_object_mut)
            {
                context.remove("evaluation");
            }
        }
        if let Some(error) = &event.event.error {
            if error.message.is_empty() {
                object.remove("error");
            } else {
                object.insert(
                    "error".into(),
                    serde_json::json!({"message": privacy::error_code(&error.message)}),
                );
            }
        }
    }
    expand_event_context(&mut value);
    expand_event_features(&mut value);
    strip_placeholders(&mut value);
    serde_json::to_string(&value)
}

fn expand_event_features(event: &mut serde_json::Value) {
    let Some(object) = event.as_object_mut() else {
        return;
    };
    let features = match object.get("features").and_then(serde_json::Value::as_str) {
        Some(raw) => features_map(raw),
        None => return,
    };
    if features.is_empty() {
        object.remove("features");
    } else {
        object.insert(
            "features".into(),
            features
                .into_iter()
                .collect::<serde_json::Map<_, _>>()
                .into(),
        );
    }
}

#[cfg(test)]
fn build_payload_from_encoded_events(context_json: &str, encoded_events: &[String]) -> String {
    let events_size: usize = encoded_events.iter().map(String::len).sum();
    let separators_size = encoded_events.len().saturating_sub(1);
    let mut payload = String::with_capacity(
        r#"{"context":"#.len()
            + context_json.len()
            + r#","flagEvaluations":["#.len()
            + events_size
            + separators_size
            + "]}".len(),
    );

    payload.push_str(r#"{"context":"#);
    payload.push_str(context_json);
    payload.push_str(r#","flagEvaluations":["#);
    for (idx, event) in encoded_events.iter().enumerate() {
        if idx > 0 {
            payload.push(',');
        }
        payload.push_str(event);
    }
    payload.push_str("]}");
    payload
}

fn expand_event_context(event: &mut serde_json::Value) {
    let Some(context) = event.get_mut("context") else {
        return;
    };
    let Some(evaluation) = context.get_mut("evaluation") else {
        return;
    };
    let Some(s) = evaluation.as_str() else {
        return;
    };

    match privacy::context_value(s, &mut FieldOmissions::default()) {
        Some(parsed) => *evaluation = parsed,
        None => {
            if let Some(obj) = context.as_object_mut() {
                obj.remove("evaluation");
            }
        }
    }
}

fn strip_placeholders(value: &mut serde_json::Value) {
    strip_placeholders_at(value, PlaceholderLocation::Root);
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum PlaceholderLocation {
    Root,
    RootContext,
    Other,
}

fn strip_placeholders_at(value: &mut serde_json::Value, location: PlaceholderLocation) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                // Customer values in these subtrees are data, not placeholders.
                let preserved = (location == PlaceholderLocation::RootContext
                    && key == "evaluation")
                    || (location == PlaceholderLocation::Root && key == "features");
                if !preserved {
                    let child_location =
                        if location == PlaceholderLocation::Root && key == "context" {
                            PlaceholderLocation::RootContext
                        } else {
                            PlaceholderLocation::Other
                        };
                    strip_placeholders_at(child, child_location);
                }
            }
            map.retain(|key, v| !is_placeholder(key, v));
        }
        serde_json::Value::Array(items) => {
            for item in items.iter_mut() {
                strip_placeholders_at(item, PlaceholderLocation::Other);
            }
            items.retain(|v| !is_array_placeholder(v));
        }
        _ => {}
    }
}

fn is_placeholder(key: &str, value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => true,
        serde_json::Value::Bool(b) => key == "runtime_default_used" && !b,
        serde_json::Value::String(s) => {
            matches!(key, "service" | "env" | "version") && s.is_empty()
        }
        serde_json::Value::Object(map) => map.is_empty(),
        serde_json::Value::Array(items) => items.is_empty(),
        serde_json::Value::Number(_) => false,
    }
}

fn is_array_placeholder(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => true,
        serde_json::Value::Object(map) => map.is_empty(),
        serde_json::Value::Array(items) => items.is_empty(),
        _ => false,
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn context() -> FfeTelemetryContext {
        FfeTelemetryContext {
            service: "svc".to_owned(),
            env: "prod".to_owned(),
            version: "1".to_owned(),
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn normalization_reuses_canonical_error_storage() {
        for code in ["FLAG_NOT_FOUND", "GENERAL"] {
            let mut event = full_event();
            event.error = Some(EvalError {
                message: code.into(),
            });
            let original = event.error.as_ref().unwrap().message.as_ptr();
            for _ in 0..2 {
                event.normalize();
                let error = event.error.as_ref().unwrap();
                assert_eq!(error.message, code);
                assert_eq!(error.message.as_ptr(), original);
            }
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn protected_wire_omits_canary_without_upstream_normalization() {
        let mut event = full_event();
        event.observe_full_evaluation_data = false;
        event.targeting_key = Some("jane.doe@datadoghq.com".into());
        event.error = Some(EvalError {
            message: "private-error-canary".into(),
        });
        let raw = build_event_payload(&event).unwrap();
        assert!(!raw.contains("jane.doe@datadoghq.com"));
        assert!(!raw.contains("private-error-canary"));
        assert!(!raw.contains("premium"));
        assert!(
            raw.contains("sha256_b4698f9b6d186781fa8dc59e533578fa2d8379a46b1cf6db85cda6aa9c99e51b")
        );
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn event_debug_redacts_sensitive_fields() {
        let mut event = full_event();
        event.targeting_key = Some("private-identity-canary".into());
        event.error = Some(EvalError {
            message: "private-error-canary".into(),
        });
        let batch = FfeFlagEvaluationBatchV2 {
            context: context(),
            flag_evaluations: vec![FfeFlagEvaluationEventV2 {
                event,
                environment: Some(FlagEvaluationEnvironment {
                    id: "private-environment-id-canary".into(),
                    name: "private-environment-name-canary".into(),
                }),
            }],
        };
        let debug = format!("{batch:?}");
        assert!(!debug.contains("private-identity-canary"));
        assert!(!debug.contains("private-error-canary"));
        assert!(!debug.contains("private-environment-id-canary"));
        assert!(!debug.contains("private-environment-name-canary"));
        assert!(!debug.contains("premium"));
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn privacy_wire_modes_and_optional_identity() {
        for consent in [false, true] {
            for key in [None, Some(""), Some("jane.doe@datadoghq.com")] {
                let mut input = serde_json::to_value(full_event()).unwrap();
                input["observe_full_evaluation_data"] = json!(consent);
                input["targeting_key"] = json!(key);
                input["error"] = json!({"message": "private-error-canary"});
                let event: FfeFlagEvaluationEvent = serde_json::from_value(input).unwrap();
                let raw = build_event_payload(&event).unwrap();
                let wire: Value = serde_json::from_str(&raw).unwrap();
                assert!(!raw.contains("private-error-canary"));
                assert_eq!(wire["error"]["message"], "GENERAL");
                assert!(wire.get("observe_full_evaluation_data").is_none());
                assert!(wire.get("is_degraded").is_none());
                assert!(wire.get("runtime_default_used").is_none());
                assert_eq!(wire["context"]["evaluation"].is_object(), consent);
                let expected = match key {
                    None => Value::Null,
                    Some("") => json!(""),
                    Some(key) if consent => json!(key),
                    _ => json!(
                        "sha256_b4698f9b6d186781fa8dc59e533578fa2d8379a46b1cf6db85cda6aa9c99e51b"
                    ),
                };
                assert_eq!(wire["targeting_key"], expected);
                assert_eq!(raw, build_event_payload(&event).unwrap());
                assert_eq!(event.targeting_key.as_deref(), key);
            }
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn protected_wire_hashes_exact_text_even_when_hash_looking() {
        for (key, expected) in [
            (
                " ユーザー ",
                "sha256_d775f0ec7cd3d73f48f9e160952e6c8776715a8ba7ca0757539c3104f6482e00",
            ),
            (
                "sha256_customer-supplied",
                "sha256_73b799a7a2b0a51aece81180632904cb575cd74b96664fca80b226712f5e6703",
            ),
        ] {
            let mut event = full_event();
            event.observe_full_evaluation_data = false;
            event.targeting_key = Some(key.into());
            event.context.as_mut().unwrap().evaluation = Some("malformed-context-canary".into());
            let raw = build_event_payload(&event).unwrap();
            let wire: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(wire["targeting_key"], expected);
            assert_eq!(wire["context"]["dd"]["service"], "frontend");
            assert!(wire["context"].get("evaluation").is_none());
            assert!(!raw.contains("malformed-context-canary"));
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn consent_separates_full_but_not_degraded_identity() {
        let mut protected = FfeFlagEvaluationEventV2::from(full_event());
        protected.event.observe_full_evaluation_data = false;
        let mut consented = protected.clone();
        consented.event.observe_full_evaluation_data = true;
        assert!(EventKey::new(&protected) != EventKey::new(&consented));
        assert!(EventKey::degraded(&protected) == EventKey::degraded(&consented));
        protected.event.targeting_key = None;
        protected.event.context = None;
        assert!(EventKey::new(&protected) != EventKey::degraded(&protected));
        protected.event.is_degraded = true;
        consented.event.is_degraded = true;
        assert!(EventKey::new(&protected) == EventKey::degraded(&protected));
        assert!(EventKey::new(&consented) == EventKey::degraded(&consented));
        assert!(EventKey::new(&protected) == EventKey::new(&consented));
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn mixed_consent_stays_separate_through_aggregation_and_encoding() {
        for protected_first in [false, true] {
            let coalescer = FlagEvaluationEvpCoalescer::default();
            let mut protected = full_event();
            protected.context = None;
            protected.targeting_key = Some("jane.doe@datadoghq.com".into());
            protected.observe_full_evaluation_data = false;
            protected.evaluation_count = 5;
            let mut consented = protected.clone();
            consented.observe_full_evaluation_data = true;
            consented.evaluation_count = 7;
            let events = if protected_first {
                [protected, consented]
            } else {
                [consented, protected]
            };
            for event in events {
                coalescer.enqueue(
                    "destination",
                    FfeFlagEvaluationBatch {
                        context: context(),
                        flag_evaluations: vec![event],
                    },
                );
            }
            let mut batches = coalescer.take_batches();
            assert_eq!(batches.len(), 1);
            let encoded =
                encode_flag_evaluation_payloads(batches.pop().unwrap().1, usize::MAX).unwrap();
            assert_eq!(encoded.payloads.len(), 1);
            let payload: Value = serde_json::from_str(&encoded.payloads[0]).unwrap();
            let rows = payload["flagEvaluations"].as_array().unwrap();
            assert_eq!(rows.len(), 2);
            for (identity, count) in [
                ("jane.doe@datadoghq.com", 7),
                (
                    "sha256_b4698f9b6d186781fa8dc59e533578fa2d8379a46b1cf6db85cda6aa9c99e51b",
                    5,
                ),
            ] {
                let row = rows
                    .iter()
                    .find(|row| row["targeting_key"] == identity)
                    .unwrap();
                assert_eq!(row["evaluation_count"], count);
                assert!(row.get("context").is_none());
                assert!(row.get("observe_full_evaluation_data").is_none());
            }
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn pre_degraded_rows_coalesce_without_counting_a_cardinality_transition() {
        for first_consent in [false, true] {
            let coalescer = FlagEvaluationEvpCoalescer::default();
            let mut first = full_event();
            first.is_degraded = true;
            first.observe_full_evaluation_data = first_consent;
            first.evaluation_count = 5;
            let mut second = first.clone();
            second.observe_full_evaluation_data = !first_consent;
            second.targeting_key = Some("another-identity".into());
            second.context.as_mut().unwrap().evaluation = Some(r#"{"other":true}"#.into());
            second.evaluation_count = 7;
            for event in [first, second] {
                coalescer.enqueue(
                    "destination",
                    FfeFlagEvaluationBatch {
                        context: context(),
                        flag_evaluations: vec![event],
                    },
                );
                let stats = coalescer.collect_writer_stats();
                assert_eq!(stats.rows_degraded_cardinality_cap, 0);
                assert_eq!(stats.rows_dropped_degraded_cap, 0);
            }
            let state = coalescer.state.lock().unwrap();
            assert_eq!(state.full_bucket_count, 0);
            assert_eq!(state.degraded_bucket_count, 1);
            drop(state);
            let batches = coalescer.take_batches();
            let events = &batches[0].1.flag_evaluations;
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].evaluation_count, 12);
            assert!(events[0].is_degraded);
            assert!(!events[0].observe_full_evaluation_data);
            assert!(events[0].targeting_key.is_none());
            assert!(events[0].context.is_none());
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn privacy_merge_folds_consent_and_preserves_weighted_times() {
        for (first, second) in [(true, false), (false, true)] {
            let mut event = full_event();
            event.observe_full_evaluation_data = first;
            let mut incoming = event.clone();
            incoming.observe_full_evaluation_data = second;
            incoming.first_evaluation -= 100;
            incoming.last_evaluation += 100;
            incoming.timestamp += 100;
            merge_event(&mut event, &incoming);
            assert!(!event.observe_full_evaluation_data);
            assert_eq!(event.evaluation_count, 84);
            assert_eq!(event.first_evaluation, incoming.first_evaluation);
            assert_eq!(event.last_evaluation, incoming.last_evaluation);
            assert_eq!(event.timestamp, incoming.timestamp);
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn privacy_aggregation_discards_protected_context_and_raw_errors() {
        let coalescer = FlagEvaluationEvpCoalescer::default();
        let mut first = full_event();
        first.observe_full_evaluation_data = false;
        first.error = Some(EvalError {
            message: "private-error-one".into(),
        });
        let mut second = first.clone();
        second.context.as_mut().unwrap().evaluation =
            Some(r#"{"other":"private-context-two"}"#.into());
        second.error.as_mut().unwrap().message = "private-error-two".into();
        coalescer.enqueue(
            "destination",
            FfeFlagEvaluationBatch {
                context: context(),
                flag_evaluations: vec![first, second],
            },
        );
        let batches = coalescer.take_batches();
        let events = &batches[0].1.flag_evaluations;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].evaluation_count, 84);
        assert_eq!(events[0].targeting_key.as_deref(), Some("user-123"));
        assert!(events[0].context.as_ref().unwrap().evaluation.is_none());
        assert_eq!(events[0].error.as_ref().unwrap().message, "GENERAL");
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn privacy_degraded_wire_rejects_injected_sensitive_fields() {
        for consent in [false, true] {
            let mut event = full_event();
            event.is_degraded = true;
            event.observe_full_evaluation_data = consent;
            let raw = build_event_payload(&event).unwrap();
            let wire: Value = serde_json::from_str(&raw).unwrap();
            assert!(wire.get("targeting_key").is_none());
            assert!(wire.get("context").is_none());
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn direct_encoder_bounds_consented_context_and_omits_empty_errors() {
        let mut event = full_event();
        event.error = Some(EvalError {
            message: String::new(),
        });
        let short_key = "é".repeat(256);
        let long_key = "é".repeat(257);
        event.context.as_mut().unwrap().evaluation = Some(
            json!({
                short_key.clone(): "é".repeat(256),
                long_key.clone(): "key-canary",
                "long": "value-canary".repeat(256),
                "deep": {"a": {"b": {"c": {"d": "depth-canary"}}}},
            })
            .to_string(),
        );
        let raw = build_event_payload(&event).unwrap();
        let wire: Value = serde_json::from_str(&raw).unwrap();
        assert!(wire.get("error").is_none());
        assert_eq!(wire["context"]["evaluation"][&short_key], "é".repeat(256));
        for canary in ["key-canary", "value-canary", "depth-canary"] {
            assert!(!raw.contains(canary), "{canary}");
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn prune_context_inspects_prefix_before_filtering_and_preserves_unicode() {
        let mut attrs = BTreeMap::new();
        attrs.insert("000".into(), json!("x".repeat(257)));
        for i in 1..=256 {
            attrs.insert(format!("{i:03}"), json!("é".repeat(256)));
        }
        let pruned = prune_context(&attrs);
        assert_eq!(pruned.len(), 255);
        assert_eq!(pruned["001"], "é".repeat(256));
        assert!(!pruned.contains_key("256"));
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn field_omissions_are_counted_once_per_evaluation_not_as_drops() {
        let mut event = full_event();
        event.evaluation_count = 7;
        event.field_omissions.targeting_key_invalid = true;
        event.context.as_mut().unwrap().evaluation = Some(
            json!({
                "a": "x".repeat(257), "b": "y".repeat(257), "valid": true,
            })
            .to_string(),
        );
        event.normalize();
        event.normalize();
        let coalescer = FlagEvaluationEvpCoalescer::<String>::default();
        coalescer.enqueue(
            "agent".into(),
            FfeFlagEvaluationBatch {
                context: context(),
                flag_evaluations: vec![event.clone(), event],
            },
        );
        let stats = coalescer.collect_writer_stats();
        assert_eq!(stats.targeting_key_omitted, 14);
        assert_eq!(
            stats.context_truncated[ContextTruncationReason::MaxValueLength as usize],
            14
        );
        assert_eq!(stats.context_truncated.iter().sum::<u64>(), 14);
        assert_eq!(
            stats.rows_dropped_degraded_cap + stats.rows_dropped_payload_limit,
            0
        );
        let next = coalescer.collect_writer_stats();
        assert_eq!(next.targeting_key_omitted, 0);
        assert_eq!(next.context_truncated, [0; ContextTruncationReason::COUNT]);
        let batches = coalescer.take_batches();
        assert_eq!(batches[0].1.flag_evaluations[0].evaluation_count, 14);
        assert_eq!(
            batches[0].1.flag_evaluations[0].field_omissions,
            FieldOmissions::default()
        );
        assert!(
            !build_payload(&batches[0].1)
                .unwrap()
                .contains("field_omissions")
        );
    }

    fn full_event() -> FfeFlagEvaluationEvent {
        FfeFlagEvaluationEvent {
            timestamp: 1_700_000_000_000,
            flag: FlagKey {
                key: "my-flag".to_owned(),
            },
            first_evaluation: 1_699_999_990_000,
            last_evaluation: 1_700_000_000_000,
            evaluation_count: 42,
            variant: Some(VariantKey {
                key: "on".to_owned(),
            }),
            allocation: Some(AllocationKey {
                key: "alloc-a".to_owned(),
            }),
            targeting_key: Some("user-123".to_owned()),
            targeting_rule: None,
            context: Some(FlagEvalEventContext {
                evaluation: Some(
                    serde_json::to_string(&{
                        let mut m = BTreeMap::new();
                        m.insert("plan".to_owned(), json!("premium"));
                        m
                    })
                    .unwrap(),
                ),
                dd: Some(ContextDD {
                    service: "frontend".to_owned(),
                }),
            }),
            error: None,
            runtime_default_used: false,
            features: None,
            observe_full_evaluation_data: true,
            is_degraded: false,
            field_omissions: Default::default(),
        }
    }

    // ── Test: required fields present in serialized JSON ──────────────────────

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn fully_populated_event_serializes_required_fields() {
        let batch = FfeFlagEvaluationBatch {
            context: context(),
            flag_evaluations: vec![full_event()],
        };
        let json = serde_json::to_string(&batch).unwrap();
        let v: Value = serde_json::from_str(&json).unwrap();

        assert_eq!(v["context"]["service"], "svc");
        assert_eq!(v["context"]["env"], "prod");
        assert_eq!(v["context"]["version"], "1");

        let ev = &v["flagEvaluations"][0];
        assert_eq!(ev["flag"]["key"], "my-flag");
        assert!(ev["first_evaluation"].is_number());
        assert!(ev["last_evaluation"].is_number());
        assert_eq!(ev["evaluation_count"], 42);
        assert_eq!(ev["variant"]["key"], "on");
        assert_eq!(ev["allocation"]["key"], "alloc-a");
        assert_eq!(ev["targeting_key"], "user-123");
    }

    #[test]
    fn payload_emits_environment_identity_and_supports_legacy_configs() {
        let mut current = FfeFlagEvaluationEventV2::from(full_event());
        current.environment = Some(FlagEvaluationEnvironment {
            id: "11111111-1111-4111-8111-111111111111".to_owned(),
            name: "Production".to_owned(),
        });
        let mut legacy = FfeFlagEvaluationEventV2::from(full_event());
        legacy.environment = Some(FlagEvaluationEnvironment {
            id: String::new(),
            name: "Legacy".to_owned(),
        });
        legacy.event.flag.key = "legacy-flag".to_owned();
        let mut absent = FfeFlagEvaluationEventV2::from(full_event());
        absent.event.flag.key = "no-config-flag".to_owned();

        let payload = build_payload_v2(&FfeFlagEvaluationBatchV2 {
            context: context(),
            flag_evaluations: vec![current, legacy, absent],
        })
        .unwrap();
        let value: Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(
            value["flagEvaluations"][0]["environment"],
            json!({
                "id": "11111111-1111-4111-8111-111111111111",
                "name": "Production"
            })
        );
        assert_eq!(
            value["flagEvaluations"][1]["environment"],
            json!({"name": "Legacy"})
        );
        assert!(value["flagEvaluations"][2].get("environment").is_none());
    }

    fn degraded_event() -> FfeFlagEvaluationEvent {
        FfeFlagEvaluationEvent {
            timestamp: 1_700_000_000_000,
            flag: FlagKey {
                key: "flag-b".to_owned(),
            },
            first_evaluation: 1_699_999_990_000,
            last_evaluation: 1_700_000_000_000,
            evaluation_count: 7,
            variant: None,
            allocation: None,
            targeting_rule: None,
            targeting_key: None,
            context: None,
            error: None,
            runtime_default_used: false,
            features: None,
            observe_full_evaluation_data: false,
            is_degraded: true,
            field_omissions: Default::default(),
        }
    }

    // ── Test: degraded-tier event serializes optional fields as null ──────────
    //
    // The type does not use `skip_serializing_if` (bincode-wire safety), so on
    // the wire `None`/`false` optional fields ARE present (as null/false). The
    // null-placeholder stripping that the flageval-worker schema requires
    // happens in the EVP payload encoder, not at the type level.

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn degraded_tier_event_serializes_optional_fields_as_null() {
        let degraded = degraded_event();
        let json = serde_json::to_string(&degraded).unwrap();
        let v: Value = serde_json::from_str(&json).unwrap();

        // Required fields present.
        assert_eq!(v["flag"]["key"], "flag-b");
        assert!(v["first_evaluation"].is_number());
        assert!(v["last_evaluation"].is_number());
        assert_eq!(v["evaluation_count"], 7);

        // Optional fields are present as null/false placeholders on the wire
        // (stripped later by the flusher, not at the type level).
        assert!(v["variant"].is_null(), "variant should serialize as null");
        assert!(
            v["allocation"].is_null(),
            "allocation should serialize as null"
        );
        assert!(
            v["targeting_rule"].is_null(),
            "targeting_rule should serialize as null"
        );
        assert!(
            v["targeting_key"].is_null(),
            "targeting_key should serialize as null"
        );
        assert!(v["context"].is_null(), "context should serialize as null");
        assert!(v["error"].is_null(), "error should serialize as null");
        assert_eq!(
            v["runtime_default_used"], false,
            "runtime_default_used should serialize as false"
        );
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn cap_sizing_constants_preserve_default_caps() {
        assert_eq!(EVAL_SCALE_FULL_BUCKET_TARGET, 125_000);
        assert_eq!(EVAL_SCALE_PER_FLAG_BUCKET_TARGET, 10_000);
        assert_eq!(EVAL_SCALE_DEGRADED_BUCKET_TARGET, 25_000);
        assert_eq!(GLOBAL_CAP, 131_072);
        assert_eq!(PER_FLAG_CAP, 10_000);
        assert_eq!(DEGRADED_CAP, 32_768);
    }

    // ── Test: bincode round-trip with mixed Some/None fields ──────────────────
    //
    // Mechanical guard for the worker→sidecar IPC bug: bincode is a
    // non-self-describing codec, so any `skip_serializing_if` on these types
    // would omit a field on serialize while derived Deserialize still expects it
    // in order → field misalignment → the sidecar drops the batch. A batch
    // mixing a full-tier event (Some fields) and degraded-tier event (None
    // fields) must survive serialize→deserialize byte-for-byte.

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn batch_round_trips_via_bincode_with_mixed_optional_fields() {
        let batch = FfeFlagEvaluationBatch {
            context: context(),
            flag_evaluations: vec![full_event(), degraded_event()],
        };
        let bytes = bincode::serialize(&batch).expect("bincode serialize must succeed");
        let decoded: FfeFlagEvaluationBatch =
            bincode::deserialize(&bytes).expect("bincode deserialize must succeed");
        assert_eq!(
            batch, decoded,
            "bincode round-trip must be lossless for a batch mixing Some and None fields"
        );
    }

    // ── Test: context pruning — 256-field limit ───────────────────────────────

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn context_pruning_keeps_at_most_256_fields() {
        let mut attrs = BTreeMap::new();
        for i in 0..300usize {
            attrs.insert(format!("key{i:04}"), json!(i.to_string()));
        }
        let pruned = prune_context(&attrs);
        assert_eq!(
            pruned.len(),
            MAX_CONTEXT_FIELDS,
            "pruned context must have at most {MAX_CONTEXT_FIELDS} fields"
        );
    }

    // ── Test: context pruning — skip string values > 256 chars ───────────────

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn context_pruning_skips_oversized_string_values() {
        let mut attrs = BTreeMap::new();
        let long_value = "x".repeat(MAX_FIELD_LENGTH + 1);
        attrs.insert("oversized".to_owned(), json!(long_value));
        attrs.insert("ok".to_owned(), json!("short"));
        // Non-string values are kept regardless of length.
        attrs.insert("num".to_owned(), json!(12345));

        let pruned = prune_context(&attrs);
        assert!(
            !pruned.contains_key("oversized"),
            "oversized string value must be skipped"
        );
        assert!(pruned.contains_key("ok"), "short string value must be kept");
        assert!(
            pruned.contains_key("num"),
            "numeric value must be kept regardless of length"
        );
    }

    // ── Test: batch round-trips via serde ────────────────────────────────────

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn batch_round_trips_via_serde() {
        let batch = FfeFlagEvaluationBatch {
            context: context(),
            flag_evaluations: vec![full_event()],
        };
        let json = serde_json::to_string(&batch).unwrap();
        let decoded: FfeFlagEvaluationBatch = serde_json::from_str(&json).unwrap();
        assert_eq!(batch, decoded);
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn payload_encoding_strips_degraded_tier_placeholders() {
        let batch = FfeFlagEvaluationBatch {
            context: context(),
            flag_evaluations: vec![degraded_event()],
        };
        let payload = build_payload(&batch).expect("build_payload must succeed");
        let v: Value = serde_json::from_str(&payload).unwrap();
        let ev = &v["flagEvaluations"][0];

        assert_eq!(ev["flag"]["key"], "flag-b");
        assert_eq!(ev["evaluation_count"], 7);
        assert!(ev["first_evaluation"].is_number());
        assert!(ev["last_evaluation"].is_number());
        assert!(ev["timestamp"].is_number());
        assert!(ev.get("variant").is_none(), "variant must be stripped");
        assert!(
            ev.get("allocation").is_none(),
            "allocation must be stripped"
        );
        assert!(
            ev.get("targeting_rule").is_none(),
            "targeting_rule must be stripped"
        );
        assert!(
            ev.get("targeting_key").is_none(),
            "targeting_key must be stripped"
        );
        assert!(ev.get("context").is_none(), "context must be stripped");
        assert!(ev.get("error").is_none(), "error must be stripped");
        assert!(
            ev.get("runtime_default_used").is_none(),
            "runtime_default_used=false must be stripped"
        );
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn payload_encoding_strips_empty_top_level_env_and_version_only_as_placeholders() {
        let batch = FfeFlagEvaluationBatch {
            context: FfeTelemetryContext {
                service: "svc".to_owned(),
                env: String::new(),
                version: String::new(),
            },
            flag_evaluations: vec![full_event()],
        };

        let payload = build_payload(&batch).expect("build_payload must succeed");
        let v: Value = serde_json::from_str(&payload).unwrap();

        assert_eq!(v["context"]["service"], "svc");
        assert!(
            v["context"].get("env").is_none(),
            "empty env must be omitted from the request context"
        );
        assert!(
            v["context"].get("version").is_none(),
            "empty version must be omitted from the request context"
        );
        assert!(
            v["context"].is_object(),
            "request context must remain a JSON object"
        );
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn payload_encoding_keeps_full_tier_fields() {
        let mut event = full_event();
        event.targeting_rule = Some(TargetingRuleKey {
            key: "rule-1".to_owned(),
        });
        event.error = Some(EvalError {
            message: "boom".to_owned(),
        });
        event.runtime_default_used = true;
        let batch = FfeFlagEvaluationBatch {
            context: context(),
            flag_evaluations: vec![event],
        };
        let payload = build_payload(&batch).expect("build_payload must succeed");
        let v: Value = serde_json::from_str(&payload).unwrap();
        let ev = &v["flagEvaluations"][0];

        assert_eq!(ev["variant"]["key"], "on", "variant must be kept");
        assert_eq!(
            ev["allocation"]["key"], "alloc-a",
            "allocation must be kept"
        );
        assert_eq!(
            ev["targeting_rule"]["key"], "rule-1",
            "targeting_rule must be kept"
        );
        assert_eq!(
            ev["targeting_key"], "user-123",
            "targeting_key must be kept"
        );
        assert_eq!(
            ev["error"]["message"], "GENERAL",
            "raw error must be sanitized"
        );
        assert_eq!(
            ev["runtime_default_used"], true,
            "runtime_default_used=true must be kept"
        );
        assert!(
            ev.get("reason").is_none(),
            "EVP payload must not emit top-level OpenFeature reason"
        );

        let ctx = &ev["context"];
        assert!(
            ctx["evaluation"].is_object(),
            "context.evaluation must be an object: {}",
            ctx["evaluation"]
        );
        assert_eq!(ctx["evaluation"]["plan"], "premium");
        assert_eq!(
            ctx["dd"]["service"], "frontend",
            "context.dd.service must be kept"
        );
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn payload_encoding_collapses_empty_nested_context() {
        let mut ev = degraded_event();
        ev.context = Some(FlagEvalEventContext {
            evaluation: None,
            dd: Some(ContextDD {
                service: String::new(),
            }),
        });
        let batch = FfeFlagEvaluationBatch {
            context: context(),
            flag_evaluations: vec![ev],
        };
        let payload = build_payload(&batch).expect("build_payload must succeed");
        let v: Value = serde_json::from_str(&payload).unwrap();

        assert!(
            v["flagEvaluations"][0].get("context").is_none(),
            "a context that becomes empty after cleaning must be removed entirely"
        );
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn payload_encoding_expands_evaluation_string_into_object() {
        let batch = FfeFlagEvaluationBatch {
            context: context(),
            flag_evaluations: vec![full_event()],
        };
        let payload = build_payload(&batch).expect("build_payload must succeed");
        let v: Value = serde_json::from_str(&payload).unwrap();

        let evaluation = &v["flagEvaluations"][0]["context"]["evaluation"];
        assert!(
            evaluation.is_object(),
            "context.evaluation must be a JSON object in the POST body, not a string: {evaluation}"
        );
        assert_eq!(
            evaluation["plan"], "premium",
            "the expanded object must preserve the original key/value"
        );
        assert!(
            !evaluation.is_string(),
            "context.evaluation must not remain a quoted string"
        );
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn payload_encoding_drops_unparseable_evaluation_gracefully() {
        let mut event = full_event();
        event.context = Some(FlagEvalEventContext {
            evaluation: Some("this is not json".to_owned()),
            dd: None,
        });
        let batch = FfeFlagEvaluationBatch {
            context: context(),
            flag_evaluations: vec![event],
        };

        let payload = build_payload(&batch).expect("build_payload must not fail on bad input");
        let v: Value = serde_json::from_str(&payload).unwrap();

        assert!(
            v["flagEvaluations"][0]["context"]
                .get("evaluation")
                .is_none(),
            "unparseable evaluation must be dropped from the body"
        );
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn placeholder_stripping_recurses_into_non_context_evaluation_objects() {
        let mut value = json!({
            "evaluation": {
                "empty_array": [],
                "empty_object": {},
                "items": [null, {}, [], "kept"],
                "null_value": null,
                "present": "kept"
            }
        });

        strip_placeholders(&mut value);

        assert_eq!(
            value,
            json!({
                "evaluation": {
                    "items": ["kept"],
                    "present": "kept"
                }
            })
        );
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn placeholder_stripping_preserves_context_evaluation_subtree() {
        let mut value = json!({
            "context": {
                "evaluation": {
                    "enabled": false,
                    "empty": "",
                    "empty_array": [],
                    "empty_object": {},
                    "null_value": null
                },
                "dd": {
                    "service": ""
                }
            }
        });

        strip_placeholders(&mut value);

        let evaluation = &value["context"]["evaluation"];
        assert_eq!(evaluation["enabled"], false);
        assert_eq!(evaluation["empty"], "");
        assert!(evaluation["empty_array"].is_array());
        assert!(evaluation["empty_object"].is_object());
        assert!(evaluation["null_value"].is_null());
        assert!(value["context"].get("dd").is_none());
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn payload_encoding_preserves_false_and_empty_context_values() {
        let mut event = full_event();
        event.context = Some(FlagEvalEventContext {
            evaluation: Some(
                json!({
                    "enabled": false,
                    "empty": "",
                    "empty_object": {},
                    "empty_array": []
                })
                .to_string(),
            ),
            dd: None,
        });
        let batch = FfeFlagEvaluationBatch {
            context: context(),
            flag_evaluations: vec![event],
        };

        let payload = build_payload(&batch).expect("build_payload must succeed");
        let v: Value = serde_json::from_str(&payload).unwrap();
        let evaluation = &v["flagEvaluations"][0]["context"]["evaluation"];

        assert_eq!(evaluation["enabled"], false);
        assert_eq!(evaluation["empty"], "");
        assert!(evaluation["empty_object"].is_object());
        assert!(evaluation["empty_array"].is_array());
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn payload_encoding_empty_batch_has_no_payloads_or_splits() {
        let result = encode_flag_evaluation_payloads(
            FfeFlagEvaluationBatch {
                context: context(),
                flag_evaluations: vec![],
            },
            EVP_PAYLOAD_SIZE_LIMIT,
        )
        .expect("payload build must succeed");

        assert!(result.payloads.is_empty());
        assert_eq!(result.payload_splits, 0);
        assert_eq!(result.dropped_oversized_rows, 0);
        assert_eq!(result.degraded_oversized_rows, 0);
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn payload_encoding_splits_by_encoded_byte_limit() {
        let event = full_event();
        let batch = FfeFlagEvaluationBatch {
            context: context(),
            flag_evaluations: vec![event.clone(), event.clone(), event.clone()],
        };
        let one_event_limit = build_payload(&FfeFlagEvaluationBatch {
            context: context(),
            flag_evaluations: vec![event],
        })
        .unwrap()
        .len();

        let result = encode_flag_evaluation_payloads(batch, one_event_limit)
            .expect("payload build must succeed");

        assert_eq!(result.dropped_oversized_rows, 0);
        assert_eq!(result.degraded_oversized_rows, 0);
        assert_eq!(result.payload_splits, result.payloads.len() as u64 - 1);
        assert_eq!(
            result.payloads.len(),
            3,
            "the byte limit should split before a second event is appended"
        );
        for payload in &result.payloads {
            assert!(
                payload.len() <= one_event_limit,
                "payload length {} exceeded limit {}: {}",
                payload.len(),
                one_event_limit,
                payload
            );
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn payload_encoding_degrades_oversized_full_event_before_drop() {
        let mut oversized = FfeFlagEvaluationEventV2::from(full_event());
        oversized.environment = Some(FlagEvaluationEnvironment {
            id: "11111111-1111-4111-8111-111111111111".to_owned(),
            name: "Production".to_owned(),
        });
        oversized.event.targeting_rule = Some(TargetingRuleKey {
            key: "rule-1".to_owned(),
        });
        oversized.event.error = Some(EvalError {
            message: "boom".to_owned(),
        });
        oversized.event.runtime_default_used = true;
        oversized.event.field_omissions.targeting_key_invalid = true;
        oversized.event.context = Some(FlagEvalEventContext {
            evaluation: Some(json!({ "blob": "x".repeat(1024) }).to_string()),
            dd: Some(ContextDD {
                service: "frontend".to_owned(),
            }),
        });

        let degraded = degrade_event_for_payload_limit(&oversized)
            .expect("full event should have a degraded form");
        assert_eq!(degraded.event.timestamp, oversized.event.timestamp);
        assert_eq!(
            degraded.event.first_evaluation,
            oversized.event.first_evaluation
        );
        assert_eq!(
            degraded.event.last_evaluation,
            oversized.event.last_evaluation
        );
        assert_eq!(
            degraded.event.evaluation_count,
            oversized.event.evaluation_count
        );
        assert_eq!(degraded.event.flag.key, oversized.event.flag.key);
        assert_eq!(degraded.environment, oversized.environment);
        assert_eq!(
            degraded.event.observe_full_evaluation_data,
            oversized.event.observe_full_evaluation_data
        );
        assert_eq!(
            degraded.event.field_omissions,
            oversized.event.field_omissions
        );
        assert!(degraded.event.runtime_default_used);
        assert!(degraded.event.is_degraded);
        assert!(degraded.event.targeting_key.is_none());
        assert!(degraded.event.context.is_none());
        let degraded_limit = build_payload_v2(&FfeFlagEvaluationBatchV2 {
            context: context(),
            flag_evaluations: vec![degraded],
        })
        .unwrap()
        .len();
        let full_size = build_payload_v2(&FfeFlagEvaluationBatchV2 {
            context: context(),
            flag_evaluations: vec![oversized.clone()],
        })
        .unwrap()
        .len();
        assert!(
            full_size > degraded_limit,
            "test setup must make the full event exceed the degraded limit"
        );

        let result = encode_flag_evaluation_payloads_v2(
            FfeFlagEvaluationBatchV2 {
                context: context(),
                flag_evaluations: vec![oversized],
            },
            degraded_limit,
        )
        .expect("payload build must succeed");

        assert_eq!(result.dropped_oversized_rows, 0);
        assert_eq!(result.degraded_oversized_rows, 42);
        assert_eq!(result.payload_splits, 0);
        assert_eq!(result.payloads.len(), 1);
        assert!(result.payloads[0].len() <= degraded_limit);

        let v: Value = serde_json::from_str(&result.payloads[0]).unwrap();
        let ev = &v["flagEvaluations"][0];
        assert!(
            ev.get("targeting_key").is_none(),
            "oversized full row must omit targeting_key after degradation"
        );
        assert!(
            ev.get("context").is_none(),
            "oversized full row must omit context after degradation"
        );
        assert_eq!(ev["variant"]["key"], "on");
        assert_eq!(ev["allocation"]["key"], "alloc-a");
        assert_eq!(ev["targeting_rule"]["key"], "rule-1");
        assert_eq!(ev["error"]["message"], "GENERAL");
        assert_eq!(
            ev["environment"],
            json!({
                "id": "11111111-1111-4111-8111-111111111111",
                "name": "Production"
            })
        );
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn payload_encoding_drops_oversized_degraded_event() {
        let mut oversized = degraded_event();
        oversized.flag.key = "x".repeat(1024);

        let result = encode_flag_evaluation_payloads(
            FfeFlagEvaluationBatch {
                context: context(),
                flag_evaluations: vec![oversized],
            },
            128,
        )
        .expect("payload build must succeed");

        assert!(result.payloads.is_empty());
        assert_eq!(result.dropped_oversized_rows, 7);
        assert_eq!(result.degraded_oversized_rows, 0);
        assert_eq!(result.payload_splits, 0);
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn coalescer_coalesces_identical_batches() {
        let coalescer = FlagEvaluationEvpCoalescer::<String>::default();
        let destination = "agent".to_owned();

        assert!(coalescer.enqueue(
            destination.clone(),
            FfeFlagEvaluationBatch {
                context: context(),
                flag_evaluations: vec![full_event()],
            },
        ));
        assert!(!coalescer.enqueue(
            destination,
            FfeFlagEvaluationBatch {
                context: context(),
                flag_evaluations: vec![full_event()],
            },
        ));

        let batches = coalescer.take_batches();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].1.flag_evaluations.len(), 1);
        assert_eq!(batches[0].1.flag_evaluations[0].evaluation_count, 84);
        assert!(coalescer.finish_flush_cycle());
    }

    #[test]
    fn coalescer_does_not_merge_different_environment_identities() {
        let coalescer = FlagEvaluationEvpCoalescer::<String>::default();
        for (id, name) in [
            ("11111111-1111-4111-8111-111111111111", "Production"),
            ("11111111-1111-4111-8111-111111111111", "Renamed"),
            ("22222222-2222-4222-8222-222222222222", "Production"),
        ] {
            let mut event = FfeFlagEvaluationEventV2::from(full_event());
            event.environment = Some(FlagEvaluationEnvironment {
                id: id.to_owned(),
                name: name.to_owned(),
            });
            coalescer.enqueue_v2(
                "agent".to_owned(),
                FfeFlagEvaluationBatchV2 {
                    context: context(),
                    flag_evaluations: vec![event],
                },
            );
        }

        let batches = coalescer.take_batches_v2();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].1.flag_evaluations.len(), 3);
        assert!(
            batches[0]
                .1
                .flag_evaluations
                .iter()
                .all(|event| event.event.evaluation_count == 42)
        );
    }

    #[cfg_attr(miri, ignore)] // large cap-boundary fixture is prohibitively slow under Miri
    #[test]
    fn coalescer_degrades_after_per_flag_cap() {
        let coalescer = FlagEvaluationEvpCoalescer::<String>::default();
        let mut events = Vec::with_capacity(PER_FLAG_CAP + 50);
        for index in 0..(PER_FLAG_CAP + 50) {
            let mut event = full_event();
            event.evaluation_count = 1;
            event.targeting_key = Some(format!("user-{index}"));
            event.targeting_rule = Some(TargetingRuleKey {
                key: "rule-1".to_owned(),
            });
            events.push(event);
        }

        assert!(coalescer.enqueue(
            "agent".to_owned(),
            FfeFlagEvaluationBatch {
                context: context(),
                flag_evaluations: events,
            },
        ));

        let batches = coalescer.take_batches();
        assert_eq!(batches.len(), 1);
        let events = &batches[0].1.flag_evaluations;
        let full_events = events
            .iter()
            .filter(|event| event.targeting_key.is_some() || event.context.is_some())
            .count();
        let degraded = events
            .iter()
            .find(|event| event.targeting_key.is_none() && event.context.is_none())
            .expect("overflow must be folded into a degraded bucket");

        assert_eq!(full_events, PER_FLAG_CAP);
        assert_eq!(degraded.evaluation_count, 50);
        assert_eq!(
            degraded.variant.as_ref().map(|v| v.key.as_str()),
            Some("on")
        );
        assert_eq!(
            degraded.allocation.as_ref().map(|a| a.key.as_str()),
            Some("alloc-a")
        );
        assert_eq!(
            degraded
                .targeting_rule
                .as_ref()
                .map(|rule| rule.key.as_str()),
            Some("rule-1")
        );

        let stats = coalescer.collect_writer_stats();
        assert_eq!(stats.rows_degraded_cardinality_cap, 50);
        assert_eq!(stats.rows_dropped_degraded_cap, 0);
    }

    #[cfg_attr(miri, ignore)] // large cap-boundary fixture is prohibitively slow under Miri
    #[test]
    fn coalescer_keeps_environment_identities_apart_in_degraded_tier() {
        let coalescer = FlagEvaluationEvpCoalescer::<String>::default();
        let mut events = Vec::with_capacity(PER_FLAG_CAP + 2);
        for index in 0..(PER_FLAG_CAP + 2) {
            let mut event = FfeFlagEvaluationEventV2::from(full_event());
            event.event.evaluation_count = 1;
            event.event.targeting_key = Some(format!("user-{index}"));
            let id = if index % 2 == 0 { "env-a" } else { "env-b" };
            event.environment = Some(FlagEvaluationEnvironment {
                id: id.to_owned(),
                name: id.to_owned(),
            });
            events.push(event);
        }

        coalescer.enqueue_v2(
            "agent".to_owned(),
            FfeFlagEvaluationBatchV2 {
                context: context(),
                flag_evaluations: events,
            },
        );

        let batches = coalescer.take_batches_v2();
        assert_eq!(batches.len(), 1);
        let mut degraded: Vec<_> = batches[0]
            .1
            .flag_evaluations
            .iter()
            .filter(|event| event.event.targeting_key.is_none() && event.event.context.is_none())
            .map(|event| {
                (
                    event.environment.as_ref().map(|env| env.id.as_str()),
                    event.event.evaluation_count,
                )
            })
            .collect();
        degraded.sort();
        // The two overflow rows keep their own environment instead of merging into one.
        assert_eq!(degraded, [(Some("env-a"), 1), (Some("env-b"), 1)]);
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn coalescer_counts_degraded_cap_drops_by_evaluation_count() {
        let coalescer = FlagEvaluationEvpCoalescer::<String>::default();
        coalescer.force_bucket_counts_for_test(GLOBAL_CAP, DEGRADED_CAP);
        let mut event = full_event();
        event.evaluation_count = 9;

        assert!(!coalescer.enqueue(
            "agent".to_owned(),
            FfeFlagEvaluationBatch {
                context: context(),
                flag_evaluations: vec![event],
            },
        ));

        let stats = coalescer.collect_writer_stats();
        assert_eq!(stats.rows_dropped_degraded_cap, 9);
        assert_eq!(stats.rows_degraded_cardinality_cap, 0);
    }

    fn event_with_features(features: &str) -> FfeFlagEvaluationEvent {
        FfeFlagEvaluationEvent {
            features: Some(features.to_owned()),
            ..full_event()
        }
    }

    fn coalesce(
        coalescer: &FlagEvaluationEvpCoalescer<String>,
        events: Vec<FfeFlagEvaluationEvent>,
    ) {
        coalescer.enqueue(
            "agent".to_owned(),
            FfeFlagEvaluationBatch {
                context: context(),
                flag_evaluations: events,
            },
        );
    }

    fn counts_by_features(
        coalescer: &FlagEvaluationEvpCoalescer<String>,
    ) -> BTreeMap<Option<String>, u64> {
        let batches = coalescer.take_batches();
        batches
            .into_iter()
            .flat_map(|(_, batch)| batch.flag_evaluations)
            .map(|event| (event.features, event.evaluation_count))
            .collect()
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn features_split_full_buckets_and_equal_sets_merge() {
        let coalescer = FlagEvaluationEvpCoalescer::<String>::default();
        coalesce(
            &coalescer,
            vec![
                event_with_features(r#"{"b":1,"a":"x"}"#),
                event_with_features(r#"{"a":"x","b":1.0}"#),
                event_with_features(r#"{"a":"x","b":"1"}"#),
                full_event(),
                event_with_features("{}"),
            ],
        );

        let counts = counts_by_features(&coalescer);
        assert_eq!(counts.len(), 3);
        assert_eq!(counts[&Some(r#"{"a":"x","b":1.0}"#.to_owned())], 84);
        assert_eq!(counts[&Some(r#"{"a":"x","b":"1"}"#.to_owned())], 42);
        assert_eq!(counts[&None], 84);
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn features_split_degraded_buckets() {
        let coalescer = FlagEvaluationEvpCoalescer::<String>::default();
        coalescer.force_bucket_counts_for_test(GLOBAL_CAP, 0);
        coalesce(
            &coalescer,
            vec![
                event_with_features(r#"{"a":1}"#),
                event_with_features(r#"{"a":1}"#),
                event_with_features(r#"{"a":2}"#),
            ],
        );

        let batches = coalescer.take_batches();
        let events = &batches[0].1.flag_evaluations;
        assert!(events.iter().all(|event| event.is_degraded));
        let mut counts: Vec<_> = events
            .iter()
            .map(|event| (event.features.clone().unwrap(), event.evaluation_count))
            .collect();
        counts.sort();
        assert_eq!(
            counts,
            vec![
                (r#"{"a":1.0}"#.to_owned(), 84),
                (r#"{"a":2.0}"#.to_owned(), 42)
            ]
        );
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn payload_writes_features_in_every_tier_and_consent_mode() {
        let features = r#"{"holdout.key":"h1","service":"","included":false,"weight":0}"#;
        let expected = json!({"holdout.key":"h1","service":"","included":false,"weight":0.0});
        for (degraded, consent) in [(false, true), (false, false), (true, false)] {
            let mut event = event_with_features(features);
            event.observe_full_evaluation_data = consent;
            if degraded {
                event.is_degraded = true;
                event.targeting_key = None;
                event.context = None;
            }
            let payload = build_payload(&FfeFlagEvaluationBatch {
                context: context(),
                flag_evaluations: vec![event],
            })
            .unwrap();
            let v: Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(v["flagEvaluations"][0]["features"], expected);
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn payload_omits_absent_or_empty_features() {
        for features in [None, Some(String::new()), Some("not json".to_owned())] {
            let event = FfeFlagEvaluationEvent {
                features,
                ..full_event()
            };
            let payload = build_payload(&FfeFlagEvaluationBatch {
                context: context(),
                flag_evaluations: vec![event],
            })
            .unwrap();
            let v: Value = serde_json::from_str(&payload).unwrap();
            assert!(v["flagEvaluations"][0].get("features").is_none());
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn payload_limit_degradation_keeps_features() {
        let mut oversized =
            FfeFlagEvaluationEventV2::from(event_with_features(r#"{"holdout.key":"h1"}"#));
        oversized.event.context = Some(FlagEvalEventContext {
            evaluation: Some(json!({ "blob": "x".repeat(1024) }).to_string()),
            dd: None,
        });
        let degraded = degrade_event_for_payload_limit(&oversized).unwrap();
        assert_eq!(degraded.event.features, oversized.event.features);

        let limit = build_payload_v2(&FfeFlagEvaluationBatchV2 {
            context: context(),
            flag_evaluations: vec![degraded],
        })
        .unwrap()
        .len();
        let result = encode_flag_evaluation_payloads_v2(
            FfeFlagEvaluationBatchV2 {
                context: context(),
                flag_evaluations: vec![oversized],
            },
            limit,
        )
        .unwrap();
        assert_eq!(result.degraded_oversized_rows, 42);
        let v: Value = serde_json::from_str(&result.payloads[0]).unwrap();
        assert_eq!(v["flagEvaluations"][0]["features"]["holdout.key"], "h1");
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn full_and_degraded_buckets_keep_features_up_to_the_byte_cap() {
        use crate::telemetry::features::features_of_encoded_len;
        let at_cap = features_of_encoded_len(MAX_FEATURES_BYTES);
        let over_cap = features_of_encoded_len(MAX_FEATURES_BYTES + 1);
        let truncated = canonical_features_json(&over_cap).unwrap();
        assert!(truncated.len() < MAX_FEATURES_BYTES);
        for degraded in [false, true] {
            let coalescer = FlagEvaluationEvpCoalescer::<String>::default();
            if degraded {
                coalescer.force_bucket_counts_for_test(GLOBAL_CAP, 0);
            }
            coalesce(
                &coalescer,
                vec![event_with_features(&at_cap), event_with_features(&over_cap)],
            );
            let batches = coalescer.take_batches();
            let events = &batches[0].1.flag_evaluations;
            assert!(events.iter().all(|event| event.is_degraded == degraded));
            let mut stored: Vec<_> = events
                .iter()
                .map(|event| event.features.clone().unwrap())
                .collect();
            stored.sort();
            let mut expected = vec![at_cap.clone(), truncated.clone()];
            expected.sort();
            assert_eq!(stored, expected, "degraded={degraded}");
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure payload encoding logic")]
    #[test]
    fn features_round_trip_via_bincode() {
        let batch = FfeFlagEvaluationBatch {
            context: context(),
            flag_evaluations: vec![event_with_features(r#"{"a":1.0}"#), full_event()],
        };
        let bytes = bincode::serialize(&batch).unwrap();
        let decoded: FfeFlagEvaluationBatch = bincode::deserialize(&bytes).unwrap();
        assert_eq!(decoded, batch);
    }
}
