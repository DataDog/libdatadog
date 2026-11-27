// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The functional core of the agent-policy engine: pure, synchronous, and
//! I/O-free.
//!
//! Everything here is deterministic given an injected [`Clock`]: temporal
//! windows, session eviction, and replay all read time from that clock, so
//! property-based tests (and the future file watcher / proxies in T2/T3) can
//! drive the engine with a [`FakeClock`] and get bit-identical behavior.
//!
//! The public surface:
//!
//! * [`PolicyEngine::new`] — build from policy source, config, and clock.
//! * [`PolicyEngine::evaluate`] — decide a decision event (`ToolCall`, `InferenceRequest`,
//!   `ResourceRead`), returning a [`Verdict`].
//! * [`PolicyEngine::record`] — feed a history event (`ToolResult`, `InferenceResponse`) into
//!   temporal history.
//! * [`PolicyEngine::reload_policy`] — atomic, fail-safe hot reload that preserves session history
//!   by replaying each session's ring buffer.
//!
//! Concurrency model: the compiled bundle lives behind an [`ArcSwap`] (lock
//! free reads) and the session store behind a `std::sync::Mutex`; a poisoned
//! lock is surfaced as [`PolicyError::LockPoisoned`], never unwrapped.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwap;
use dogwood_language::authorize::Response;
use dogwood_language::{
    Authorizer, Decision as DogwoodDecision, LoweredPolicySet, PolicySchema, ServiceSchema,
    Validator,
};

use crate::PolicyError;
use crate::limits::{
    MAX_EVENTS_PER_SESSION, MAX_FIELD_BYTES, MAX_POLICY_FILE_BYTES, MAX_SESSIONS,
    SESSION_IDLE_TTL_MS,
};
use crate::schema::{
    AgentEvent, CANONICAL_ACTION_SCHEMA, CANONICAL_EVENT_SCHEMA, PolicyVersion, PrincipalId,
    ServerId, SessionId,
};

/// Injectable time source. Dogwood reads event timestamps from these values,
/// so the engine never calls `SystemTime::now()` directly.
pub trait Clock: Send + Sync {
    /// The current wall-clock time. Implementations should be monotonic
    /// non-decreasing for deterministic temporal semantics.
    fn now(&self) -> SystemTime;
}

/// The real-time [`Clock`] (reads `SystemTime::now()`).
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// A deterministic, thread-safe [`Clock`] for tests and property-based
/// testing. Monotonic non-decreasing: time never runs backwards, and
/// zero-duration advances are allowed (zero-delta event bursts keep their
/// ingestion order).
#[derive(Debug)]
pub struct FakeClock {
    now: Mutex<SystemTime>,
}

impl FakeClock {
    /// A clock frozen at `start`.
    pub fn new(start: SystemTime) -> Self {
        Self {
            now: Mutex::new(start),
        }
    }

    /// Advance the clock by `delta`, saturating instead of running backwards
    /// if `delta` is zero (a no-op) — never negative-time.
    pub fn advance(&self, delta: Duration) {
        if let Ok(mut now) = self.now.lock() {
            // `SystemTime::saturating_add` is not stable on our MSRV; an
            // overflowed jump saturates at the maximum `SystemTime`.
            *now = now.checked_add(delta).unwrap_or(*now);
        }
    }

    /// Jump the clock to `t`, but only forward: a request to move backwards
    /// is ignored (monotonic non-decreasing contract).
    pub fn set(&self, t: SystemTime) {
        if let Ok(mut now) = self.now.lock()
            && t > *now
        {
            *now = t;
        }
    }
}

impl Clock for FakeClock {
    fn now(&self) -> SystemTime {
        // A poisoned fake clock cannot happen (we never panic while holding
        // it), but map it rather than unwrapping: saturate to the epoch.
        self.now.lock().map(|t| *t).unwrap_or(UNIX_EPOCH)
    }
}

/// How a `Forbid` decision is enforced at the proxy boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EnforcementMode {
    /// Return a well-formed synthetic tool error (`isError: true`).
    ToolError,
    /// Return HTTP `403`.
    Http403,
    /// Forward untouched, only observe and tag (shadow mode).
    Monitor,
}

impl EnforcementMode {
    /// The canonical lowercase name (used by `DD_AGENT_POLICY_MODE` and
    /// `X-DD-Policy-Mode`).
    pub fn as_str(&self) -> &'static str {
        match self {
            EnforcementMode::ToolError => "tool_error",
            EnforcementMode::Http403 => "http_403",
            EnforcementMode::Monitor => "monitor",
        }
    }
}

impl std::fmt::Display for EnforcementMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for EnforcementMode {
    type Err = PolicyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "tool_error" => Ok(EnforcementMode::ToolError),
            "http_403" => Ok(EnforcementMode::Http403),
            "monitor" => Ok(EnforcementMode::Monitor),
            other => Err(PolicyError::InvalidEvent {
                detail: format!(
                    "unknown enforcement mode {other:?}: expected one of \"tool_error\", \"http_403\", \"monitor\""
                ),
            }),
        }
    }
}

/// The engine's decision after evaluating a decision event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Decision {
    /// The active policy set permits the event.
    Permit,
    /// The active policy set forbids the event (or failed closed).
    Forbid,
}

impl Decision {
    /// The uppercase wire name (`X-DD-Policy-Decision`).
    pub fn as_str(&self) -> &'static str {
        match self {
            Decision::Permit => "PERMIT",
            Decision::Forbid => "FORBID",
        }
    }
}

impl std::fmt::Display for Decision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What the calling proxy should do with the request, combining the policy
/// decision with the configured [`EnforcementMode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Outcome {
    /// Forward upstream (a `Permit` in every mode).
    Forward,
    /// Block, answering with a synthetic tool error.
    BlockWithToolError,
    /// Block, answering with HTTP `403`.
    BlockWithHttp403,
    /// Forward upstream untouched but tag the span (`Forbid` in monitor
    /// mode).
    ForwardMonitored,
}

impl Outcome {
    /// Whether the request should still reach the upstream server.
    pub fn forwards_upstream(&self) -> bool {
        match self {
            Outcome::Forward | Outcome::ForwardMonitored => true,
            Outcome::BlockWithToolError | Outcome::BlockWithHttp403 => false,
        }
    }
}

/// One evaluated decision event: the decision, what determined it, and what
/// to do about it.
///
/// `decision`, `matched_policy_ids`, and `policy_version` are identical across
/// all [`EnforcementMode`]s for the same history (invariant I-6); only
/// `outcome` varies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    /// The policy decision.
    pub decision: Decision,
    /// The Dogwood (Cedar) policy ids of the rules that determined the
    /// decision (empty for an implicit deny).
    pub matched_policy_ids: Vec<String>,
    /// The enforcement mode that produced `outcome`.
    pub mode: EnforcementMode,
    /// The proxy action to take.
    pub outcome: Outcome,
    /// The version of the policy bundle that decided.
    pub policy_version: PolicyVersion,
    /// Evaluation latency (dogwood ingest + decision), in microseconds.
    pub eval_latency_us: u64,
}

/// Engine tunables. All bounds are enforced, never merely advisory.
#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Maximum tracked sessions; the least-recently-active is evicted above
    /// it (defaults to
    /// `MAX_SESSIONS`).
    pub max_sessions: usize,
    /// Maximum retained events per session; the oldest is dropped above it
    /// (defaults to
    /// `MAX_EVENTS_PER_SESSION`).
    pub max_events_per_session: usize,
    /// Maximum stored bytes of a single captured string field (defaults to
    /// `MAX_FIELD_BYTES`).
    pub max_field_bytes: usize,
    /// Idle time after which a session is evicted, in milliseconds
    /// (defaults to
    /// `SESSION_IDLE_TTL_MS`).
    pub idle_ttl_ms: u64,
    /// How a `Forbid` decision is enforced.
    pub enforcement_mode: EnforcementMode,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            max_sessions: MAX_SESSIONS,
            max_events_per_session: MAX_EVENTS_PER_SESSION,
            max_field_bytes: MAX_FIELD_BYTES,
            idle_ttl_ms: SESSION_IDLE_TTL_MS,
            enforcement_mode: EnforcementMode::ToolError,
        }
    }
}

/// The atomically swappable active policy: a validated, lowered policy set
/// plus the metadata the engine needs to correlate sessions to it.
#[derive(Debug)]
pub struct CompiledBundle {
    /// The policy version; bumped on every successful reload.
    version: PolicyVersion,
    /// The raw policy source (each session re-lowers it into its own
    /// `Authorizer`, which consumes the lowered set by value).
    policy_src: String,
    /// The validated lowered set kept for the initial sessions and
    /// introspection.
    lowered: LoweredPolicySet,
    /// How a `Forbid` decision is enforced.
    enforcement_mode: EnforcementMode,
    /// Whether the engine is armed (`false` = fail-open kill switch).
    enabled: bool,
}

impl CompiledBundle {
    /// Compile policy `src` against the canonical agent schemas, enforcing
    /// `MAX_POLICY_FILE_BYTES`
    ///
    /// Fails on: oversized source, syntax/lowering errors, or validation
    /// errors against the canonical schema. On success the bundle is fully
    /// evaluated-ready.
    pub fn compile(
        src: &str,
        version: PolicyVersion,
        enforcement_mode: EnforcementMode,
        enabled: bool,
    ) -> Result<Self, PolicyError> {
        if src.len() > MAX_POLICY_FILE_BYTES {
            return Err(PolicyError::PolicyTooLarge {
                len: src.len(),
                max: MAX_POLICY_FILE_BYTES,
            });
        }
        let lowered = lower_against_canonical_schema(src)?;
        Ok(Self {
            version,
            policy_src: src.to_string(),
            lowered,
            enforcement_mode,
            enabled,
        })
    }

    /// The bundle's version.
    pub fn version(&self) -> PolicyVersion {
        self.version
    }

    /// The enforcement mode this bundle decides with.
    pub fn enforcement_mode(&self) -> EnforcementMode {
        self.enforcement_mode
    }

    /// The Dogwood (Cedar) policy ids of the rules in this bundle — the id
    /// space [`Verdict::matched_policy_ids`](Verdict::matched_policy_ids)
    /// reports. Introspection for tests and tooling.
    pub fn rule_ids(&self) -> Vec<String> {
        self.lowered.rules().map(|r| r.cedar_policy_id).collect()
    }

    /// Whether the engine is armed.
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Lower the stored source into a fresh `Authorizer`.
    fn new_authorizer(&self) -> Result<Authorizer, PolicyError> {
        // Re-lower from source: `Authorizer::new` consumes the lowered set by
        // value and `LoweredPolicySet` is not `Clone`, so each session owns
        // its own compiled copy. Lowering a bounded (< 256 KiB) source takes
        // well under a millisecond; sessions are created rarely.
        let lowered = lower_against_canonical_schema(&self.policy_src)?;
        Ok(Authorizer::new(lowered))
    }
}

/// Parse, lower, and validate `src` against the canonical agent schemas.
fn lower_against_canonical_schema(src: &str) -> Result<LoweredPolicySet, PolicyError> {
    let service = ServiceSchema::builder()
        .event_schema_str(CANONICAL_EVENT_SCHEMA)
        .build()
        .map_err(|e| PolicyError::Schema {
            detail: e.to_string(),
        })?;
    let policy_schema =
        PolicySchema::from_cedarschema_str(CANONICAL_ACTION_SCHEMA).map_err(|e| {
            PolicyError::Schema {
                detail: e.to_string(),
            }
        })?;
    let lowered = LoweredPolicySet::from_str(src, &service, &policy_schema).map_err(|e| {
        PolicyError::Parse {
            detail: e.to_string(),
        }
    })?;
    let validation = Validator::new().validate(&lowered);
    if !validation.validation_passed() {
        let findings = validation
            .validation_errors()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        return Err(PolicyError::Validation { detail: findings });
    }
    Ok(lowered)
}

/// One stored event in a session's bounded history ring.
#[derive(Debug, Clone)]
struct TimestampedEvent {
    /// Dogwood timestamp (Unix epoch seconds) — the engine's injected-clock
    /// value at ingest.
    ts_secs: i64,
    /// The dogwood event, kept for replay after hot reloads.
    event: dogwood_language::Event,
}

/// Per-session state: its own `Authorizer` (temporal history) plus the ring
/// needed to rebuild it on policy reload.
#[derive(Debug)]
struct SessionEntry {
    /// The policy version this entry's `Authorizer` was built from.
    policy_version: PolicyVersion,
    /// The session's stateful monitor (holds the temporal history).
    authorizer: Authorizer,
    /// Bounded replay ring; the oldest event is dropped when full.
    history_ring: VecDeque<TimestampedEvent>,
    /// Last activity, from the injected clock (drives LRU + idle-TTL
    /// eviction).
    last_active: SystemTime,
    /// Running maximum stored string-field length (invariant I-7).
    max_field_bytes_seen: usize,
}

/// The session map with its bound and eviction bookkeeping.
#[derive(Debug, Default)]
struct SessionStore {
    sessions: HashMap<SessionId, SessionEntry>,
}

/// The stateful policy engine: one compiled bundle (atomically swappable)
/// plus one `Authorizer` per session.
pub struct PolicyEngine {
    bundle: ArcSwap<CompiledBundle>,
    sessions: Mutex<SessionStore>,
    clock: Arc<dyn Clock>,
    config: EngineConfig,
}

impl PolicyEngine {
    /// Build an engine from policy source, configuration, and an injected
    /// clock.
    ///
    /// The initial bundle is version
    /// [`PolicyVersion::INITIAL`](crate::schema::PolicyVersion::INITIAL) and
    /// carries the config's enforcement mode.
    pub fn new(
        policy_src: &str,
        config: EngineConfig,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, PolicyError> {
        let bundle = CompiledBundle::compile(
            policy_src,
            PolicyVersion::INITIAL,
            config.enforcement_mode,
            true,
        )?;
        Ok(Self {
            bundle: ArcSwap::from_pointee(bundle),
            sessions: Mutex::new(SessionStore::default()),
            clock,
            config,
        })
    }

    /// The active policy version.
    pub fn active_version(&self) -> PolicyVersion {
        self.bundle.load().version
    }

    /// Number of currently tracked sessions (bounded by
    /// `config.max_sessions`).
    pub fn session_count(&self) -> usize {
        match self.lock_sessions() {
            Ok(store) => store.sessions.len(),
            Err(_) => 0,
        }
    }

    /// The number of retained history events for `session`, or `None` if the
    /// session is not tracked. Introspection for tests (invariant I-7).
    pub fn history_len(&self, session: &SessionId) -> Option<usize> {
        let store = self.lock_sessions().ok()?;
        store.sessions.get(session).map(|e| e.history_ring.len())
    }

    /// The largest stored string-field length across all sessions (0 when
    /// empty). Introspection for tests (invariant I-7); it is a running
    /// maximum maintained at ingest, so this is O(sessions), not O(events).
    pub fn max_stored_field_bytes(&self) -> usize {
        match self.lock_sessions() {
            Ok(store) => store
                .sessions
                .values()
                .map(|e| e.max_field_bytes_seen)
                .max()
                .unwrap_or(0),
            Err(_) => 0,
        }
    }

    /// The engine's configuration.
    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    /// Change the enforcement mode atomically (next evaluations use it).
    /// The policy itself is untouched; the version does not bump.
    pub fn set_enforcement_mode(&self, mode: EnforcementMode) {
        self.modify_bundle(|b| {
            b.enforcement_mode = mode;
        });
    }

    /// Arm or disarm the engine (a disarmed engine permits and forwards
    /// everything, without consulting policies — the fail-open kill switch).
    pub fn set_enabled(&self, enabled: bool) {
        self.modify_bundle(|b| {
            b.enabled = enabled;
        });
    }

    /// Swap in a copy of the current bundle with `f` applied. Ongoing
    /// evaluations keep reading the old bundle until the swap lands.
    fn modify_bundle(&self, f: impl FnOnce(&mut CompiledBundle)) {
        let current = self.bundle.load();
        // Re-compile from the stored source: the lowered set cannot be
        // cloned, and mode/enable changes are rare. A compile failure here
        // cannot happen (the same source just validated), but fail-safe:
        // keep the old bundle rather than unwinding.
        if let Ok(mut next) = CompiledBundle::compile(
            &current.policy_src,
            current.version,
            current.enforcement_mode,
            current.enabled,
        ) {
            f(&mut next);
            self.bundle.store(Arc::new(next));
        }
    }

    /// Evaluate a decision event for `session`, returning the [`Verdict`].
    ///
    /// Only decision events ([`AgentEvent::is_decision`]) are accepted; a
    /// history event returns [`PolicyError::NotADecisionEvent`].
    ///
    /// Dogwood semantics: the event is *also* folded into the session's
    /// temporal history (a `ToolCall` decided now is visible to later
    /// `formerly` predicates as `ToolCall::request`). Blocking a call never
    /// synthesizes a `ToolResult` — that is the proxy shell's job (T2), and
    /// it must not do it either.
    pub fn evaluate(
        &self,
        session: &SessionId,
        principal: &PrincipalId,
        resource: &ServerId,
        event: AgentEvent,
    ) -> Result<Verdict, PolicyError> {
        if !event.is_decision() {
            return Err(PolicyError::NotADecisionEvent {
                action: event.action_name().to_string(),
            });
        }
        let started = Instant::now();
        let bundle = self.bundle.load();
        let mode = bundle.enforcement_mode;
        let version = bundle.version;
        let ts_secs = self.clock_now_secs();

        let (response, field_len) = {
            let mut store = self.lock_sessions()?;
            let entry = self.entry_for(&mut store, &bundle, session, ts_secs)?;
            let dogwood_event =
                event.to_dogwood_event(principal, resource, ts_secs, self.config.max_field_bytes);
            let field_len = event.max_stored_field_len(self.config.max_field_bytes);
            self.append_to_ring(entry, ts_secs, dogwood_event.clone(), field_len);
            // Ingest + decide: `is_authorized` both folds the event into
            // history and (for decision kinds) returns the response.
            let response = entry.authorizer.is_authorized(&dogwood_event);
            entry.last_active = self.clock_now();
            (response, field_len)
        };
        debug_assert!(
            field_len <= self.config.max_field_bytes,
            "stored field exceeds the configured bound"
        );

        let decision = if !bundle.enabled {
            // Kill switch: decide nothing, fail open.
            Decision::Permit
        } else {
            match response.as_ref() {
                Some(r) => dogwood_to_decision(r),
                // Unreachable for decision kinds (the canonical event schema
                // marks `request` as a decision kind); treat as fail-closed
                // evaluation error rather than inventing a verdict.
                None => {
                    return Err(PolicyError::Evaluation {
                        detail: format!(
                            "dogwood returned no decision for decision-kind event {}",
                            event.action_name()
                        ),
                    });
                }
            }
        };
        let matched_policy_ids = if bundle.enabled {
            response
                .as_ref()
                .map(|r| {
                    r.diagnostics()
                        .reason()
                        .map(|reason| reason.cedar_policy_id.clone())
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let outcome = outcome_for(decision, mode);
        let eval_latency_us = elapsed_micros(started);
        Ok(Verdict {
            decision,
            matched_policy_ids,
            mode,
            outcome,
            policy_version: version,
            eval_latency_us,
        })
    }

    /// Record a history-only event for `session`.
    ///
    /// Only history events (`!AgentEvent::is_decision()`) are accepted; a
    /// decision event returns [`PolicyError::NotAHistoryEvent`] (use
    /// [`PolicyEngine::evaluate`]).
    pub fn record(
        &self,
        session: &SessionId,
        principal: &PrincipalId,
        resource: &ServerId,
        event: AgentEvent,
    ) -> Result<(), PolicyError> {
        if event.is_decision() {
            return Err(PolicyError::NotAHistoryEvent {
                action: event.action_name().to_string(),
            });
        }
        let ts_secs = self.clock_now_secs();
        let bundle = self.bundle.load();
        let mut store = self.lock_sessions()?;
        let entry = self.entry_for(&mut store, &bundle, session, ts_secs)?;
        let dogwood_event =
            event.to_dogwood_event(principal, resource, ts_secs, self.config.max_field_bytes);
        let field_len = event.max_stored_field_len(self.config.max_field_bytes);
        self.append_to_ring(entry, ts_secs, dogwood_event.clone(), field_len);
        // History kinds produce no verdict; `is_authorized` returns None
        // after folding the event into temporal history.
        let response = entry.authorizer.is_authorized(&dogwood_event);
        entry.last_active = self.clock_now();
        debug_assert!(
            response.is_none(),
            "history-kind event produced a decision; the canonical schema and AgentEvent disagree"
        );
        Ok(())
    }

    /// Hot-reload the policy from `src`, atomically and fail-safe.
    ///
    /// On any error nothing changes: the active bundle, its version, and
    /// every session keep running under the previous policy. On success the
    /// version bumps and existing sessions lazily rebuild their
    /// `Authorizer` (on their next access) by replaying their history ring
    /// against the new policy, so temporal state survives the reload.
    pub fn reload_policy(&self, src: &str) -> Result<PolicyVersion, PolicyError> {
        let current = self.bundle.load();
        let next_version = current.version.next().ok_or(PolicyError::VersionOverflow)?;
        let next =
            CompiledBundle::compile(src, next_version, current.enforcement_mode, current.enabled)?;
        // Swap only after the new bundle fully validated.
        self.bundle.store(Arc::new(next));
        Ok(next_version)
    }

    // ─── internals ──────────────────────────────────────────────────

    /// Lock the session store, mapping poisoning to
    /// [`PolicyError::LockPoisoned`].
    fn lock_sessions(&self) -> Result<MutexGuard<'_, SessionStore>, PolicyError> {
        self.sessions.lock().map_err(|_| PolicyError::LockPoisoned)
    }

    /// The injected clock's current time as Dogwood timestamp units (Unix
    /// epoch seconds — the unit `within <interval>` windows are measured
    /// in). Times before the epoch saturate to 0.
    fn clock_now_secs(&self) -> i64 {
        match self.clock.now().duration_since(UNIX_EPOCH) {
            Ok(d) => i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
            Err(_) => 0,
        }
    }

    fn clock_now(&self) -> SystemTime {
        self.clock.now()
    }

    /// Look up (creating or rebuilding as needed) the session entry, after
    /// TTL and capacity eviction. Returns the entry with
    /// `entry.policy_version == bundle.version`.
    fn entry_for<'a>(
        &self,
        store: &'a mut SessionStore,
        bundle: &CompiledBundle,
        session: &SessionId,
        now_secs: i64,
    ) -> Result<&'a mut SessionEntry, PolicyError> {
        self.evict_idle(store);

        if !store.sessions.contains_key(session) {
            // Make room before inserting (LRU: drop the least recently
            // active entry).
            debug_assert!(
                store.sessions.len() <= self.config.max_sessions,
                "session bound already exceeded before insert"
            );
            while store.sessions.len() >= self.config.max_sessions {
                let Some(victim) = store
                    .sessions
                    .iter()
                    .min_by_key(|(_, entry)| entry.last_active)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                store.sessions.remove(&victim);
            }
            debug_assert!(
                store.sessions.len() < self.config.max_sessions,
                "no room was made for the new session"
            );
            let authorizer = bundle.new_authorizer()?;
            let last_active = self.clock_now();
            store.sessions.insert(
                session.clone(),
                SessionEntry {
                    policy_version: bundle.version,
                    authorizer,
                    history_ring: VecDeque::new(),
                    last_active,
                    max_field_bytes_seen: 0,
                },
            );
        }

        let entry = store
            .sessions
            .get_mut(session)
            // The contains_key/insert above guarantees presence; if the map
            // disagrees, fail with a structured error instead of unwinding.
            .ok_or(PolicyError::Evaluation {
                detail: "session entry vanished between insert and lookup".to_string(),
            })?;

        if entry.policy_version != bundle.version {
            // Hot reload: rebuild the authorizer against the new policy and
            // replay the bounded history ring, preserving temporal state.
            let mut authorizer = bundle.new_authorizer()?;
            for stored in entry.history_ring.iter() {
                // Replay decides nothing; the responses of decision-kind
                // events are discarded — only the history fold matters.
                let _ = authorizer.is_authorized(&stored.event);
            }
            entry.authorizer = authorizer;
            entry.policy_version = bundle.version;
        }
        // Timestamps must be non-decreasing in ingestion order; the ring's
        // oldest event bounds how far back a replay can reach.
        debug_assert!(
            entry.history_ring.is_empty()
                || entry
                    .history_ring
                    .back()
                    .is_some_and(|e| e.ts_secs <= now_secs),
            "ingest timestamp regressed below the ring's newest event"
        );
        Ok(entry)
    }

    /// Drop sessions idle longer than the configured TTL. A clock that runs
    /// backwards (`duration_since` fails) keeps sessions rather than evicting
    /// them (fail-safe).
    fn evict_idle(&self, store: &mut SessionStore) {
        let now = self.clock_now();
        let ttl = Duration::from_millis(self.config.idle_ttl_ms);
        store
            .sessions
            .retain(|_, entry| match now.duration_since(entry.last_active) {
                Ok(idle) => idle <= ttl,
                Err(_) => true,
            });
        debug_assert!(
            store.sessions.len() <= self.config.max_sessions,
            "eviction left the store over capacity"
        );
    }

    /// Append one event to the entry's ring, enforcing the event bound by
    /// dropping the oldest, and maintaining the running field-size maximum.
    fn append_to_ring(
        &self,
        entry: &mut SessionEntry,
        ts_secs: i64,
        event: dogwood_language::Event,
        field_len: usize,
    ) {
        debug_assert!(
            entry.history_ring.len() <= self.config.max_events_per_session,
            "ring over capacity before append"
        );
        while entry.history_ring.len() >= self.config.max_events_per_session {
            entry.history_ring.pop_front();
        }
        entry
            .history_ring
            .push_back(TimestampedEvent { ts_secs, event });
        debug_assert!(
            entry.history_ring.len() <= self.config.max_events_per_session,
            "ring over capacity after append"
        );
        if field_len > entry.max_field_bytes_seen {
            entry.max_field_bytes_seen = field_len;
        }
    }
}

/// Map a Dogwood decision to ours (Cedar's `Allow`/`Deny` terminology).
fn dogwood_to_decision(response: &Response) -> Decision {
    match response.decision() {
        DogwoodDecision::Allow => Decision::Permit,
        DogwoodDecision::Deny => Decision::Forbid,
    }
}

/// Combine a decision with an enforcement mode into the proxy outcome.
fn outcome_for(decision: Decision, mode: EnforcementMode) -> Outcome {
    match (decision, mode) {
        (Decision::Permit, EnforcementMode::ToolError)
        | (Decision::Permit, EnforcementMode::Http403)
        | (Decision::Permit, EnforcementMode::Monitor) => Outcome::Forward,
        (Decision::Forbid, EnforcementMode::ToolError) => Outcome::BlockWithToolError,
        (Decision::Forbid, EnforcementMode::Http403) => Outcome::BlockWithHttp403,
        (Decision::Forbid, EnforcementMode::Monitor) => Outcome::ForwardMonitored,
    }
}

/// Elapsed microseconds since `started`, saturating on overflow.
fn elapsed_micros(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo_policies;

    fn fake_engine(src: &str) -> PolicyEngine {
        PolicyEngine::new(
            src,
            EngineConfig::default(),
            Arc::new(FakeClock::new(SystemTime::UNIX_EPOCH)),
        )
        .expect("demo policy compiles")
    }

    fn session_principal_resource() -> (SessionId, PrincipalId, ServerId) {
        (
            SessionId::new("s1").expect("valid id"),
            PrincipalId::new("alice").expect("valid id"),
            ServerId::new("actions-mcp").expect("valid id"),
        )
    }

    fn tool_call(name: &str, target: &str) -> AgentEvent {
        AgentEvent::ToolCall {
            source: "mcp".into(),
            mcp_server: "actions-mcp".into(),
            tool_name: name.into(),
            arguments_json: format!("{{\"target_id\": \"{target}\"}}"),
            target_id: target.into(),
            recipient: String::new(),
        }
    }

    fn tool_result(tool: &str, target: &str, approved: bool) -> AgentEvent {
        AgentEvent::ToolResult {
            source: "mcp".into(),
            mcp_server: "internal-data-mcp".into(),
            tool_name: tool.into(),
            is_error: false,
            contains_pii: false,
            output_text: String::new(),
            target_id: target.into(),
            output_approved: approved,
        }
    }

    #[test]
    fn enforcement_mode_parsing() {
        assert_eq!(
            "tool_error".parse::<EnforcementMode>().ok(),
            Some(EnforcementMode::ToolError)
        );
        assert_eq!(
            "http_403".parse::<EnforcementMode>().ok(),
            Some(EnforcementMode::Http403)
        );
        assert_eq!(
            "monitor".parse::<EnforcementMode>().ok(),
            Some(EnforcementMode::Monitor)
        );
        assert!("bogus".parse::<EnforcementMode>().is_err());
        assert_eq!(EnforcementMode::ToolError.to_string(), "tool_error");
    }

    #[test]
    fn fake_clock_is_monotonic() {
        let clock = FakeClock::new(SystemTime::UNIX_EPOCH);
        let t0 = clock.now();
        clock.advance(Duration::from_secs(10));
        assert!(clock.now() > t0);
        // Zero-delta advance is a no-op, backwards jumps are ignored.
        let t1 = clock.now();
        clock.advance(Duration::ZERO);
        assert_eq!(clock.now(), t1);
        clock.set(SystemTime::UNIX_EPOCH);
        assert_eq!(clock.now(), t1);
        clock.set(t1 + Duration::from_secs(5));
        assert!(clock.now() > t1);
    }

    #[test]
    fn oversized_policy_is_rejected() {
        let src = format!(
            "permit (principal, action, resource); {}",
            "x".repeat(MAX_POLICY_FILE_BYTES)
        );
        let err =
            CompiledBundle::compile(&src, PolicyVersion::INITIAL, EnforcementMode::Monitor, true)
                .unwrap_err();
        assert!(matches!(err, PolicyError::PolicyTooLarge { .. }));
    }

    #[test]
    fn reload_is_atomic_fail_safe_and_bumps_version() {
        let engine = fake_engine(demo_policies::TRIFECTA);
        assert_eq!(engine.active_version().as_u64(), 1);

        // A broken policy changes nothing.
        let err = engine.reload_policy("this is not a policy").unwrap_err();
        assert!(matches!(err, PolicyError::Parse { .. }));
        assert_eq!(engine.active_version().as_u64(), 1);

        // A schema-invalid (but parseable) policy also changes nothing.
        let err = engine
            .reload_policy("permit (principal, action, resource) when { context.nope == 1 };")
            .unwrap_err();
        assert!(matches!(err, PolicyError::Validation { .. }));
        assert_eq!(engine.active_version().as_u64(), 1);

        // A valid policy bumps the version.
        let v = engine.reload_policy(demo_policies::APPROVAL).unwrap();
        assert_eq!(v.as_u64(), 2);
        assert_eq!(engine.active_version().as_u64(), 2);
    }

    #[test]
    fn event_kind_mismatches_are_structured_errors() {
        let engine = fake_engine(demo_policies::TRIFECTA);
        let (s, p, r) = session_principal_resource();
        let err = engine
            .evaluate(&s, &p, &r, tool_result("x", "y", false))
            .unwrap_err();
        assert!(matches!(err, PolicyError::NotADecisionEvent { .. }));
        let err = engine
            .record(&s, &p, &r, tool_call("send_email", "1"))
            .unwrap_err();
        assert!(matches!(err, PolicyError::NotAHistoryEvent { .. }));
    }

    #[test]
    fn ring_bound_drops_oldest() {
        let config = EngineConfig {
            max_events_per_session: 3,
            ..EngineConfig::default()
        };
        let clock = Arc::new(FakeClock::new(SystemTime::UNIX_EPOCH));
        let engine = PolicyEngine::new(demo_policies::TRIFECTA, config, clock.clone()).unwrap();
        let (s, p, r) = session_principal_resource();
        for i in 0..5 {
            clock.advance(Duration::from_secs(1));
            engine
                .record(&s, &p, &r, tool_result(&format!("t{i}"), "T", false))
                .unwrap();
        }
        assert_eq!(engine.history_len(&s), Some(3));
        assert!(engine.max_stored_field_bytes() <= MAX_FIELD_BYTES);
    }

    #[test]
    fn lru_eviction_bounds_sessions() {
        let config = EngineConfig {
            max_sessions: 2,
            ..EngineConfig::default()
        };
        let clock = Arc::new(FakeClock::new(SystemTime::UNIX_EPOCH));
        let engine = PolicyEngine::new(demo_policies::TRIFECTA, config, clock.clone()).unwrap();
        let (p, r) = (
            PrincipalId::new("alice").unwrap(),
            ServerId::new("mcp").unwrap(),
        );
        // Three sessions: the first (least recently active) is evicted.
        for (i, name) in ["s1", "s2", "s3"].iter().enumerate() {
            clock.advance(Duration::from_secs(1));
            let s = SessionId::new(*name).unwrap();
            engine
                .record(&s, &p, &r, tool_result("t", "T", false))
                .unwrap();
            if i == 0 {
                clock.advance(Duration::from_secs(1));
            }
        }
        assert_eq!(engine.session_count(), 2);
        assert!(engine.history_len(&SessionId::new("s3").unwrap()).is_some());
        // s1 was idle the longest; it is gone, s2/s3 remain.
        assert!(engine.history_len(&SessionId::new("s1").unwrap()).is_none());
        assert!(engine.history_len(&SessionId::new("s2").unwrap()).is_some());
    }

    #[test]
    fn idle_ttl_evicts_on_access() {
        let config = EngineConfig {
            idle_ttl_ms: 1_000,
            ..EngineConfig::default()
        };
        let clock = Arc::new(FakeClock::new(SystemTime::UNIX_EPOCH));
        let engine = PolicyEngine::new(demo_policies::TRIFECTA, config, clock.clone()).unwrap();
        let (s, p, r) = session_principal_resource();
        engine
            .record(&s, &p, &r, tool_result("t", "T", false))
            .unwrap();
        assert_eq!(engine.session_count(), 1);
        clock.advance(Duration::from_secs(2));
        // The next access sweeps the expired session away.
        engine
            .record(&s, &p, &r, tool_result("t", "T", false))
            .unwrap();
        assert_eq!(engine.session_count(), 1); // re-created by this access
        let other = SessionId::new("s2").unwrap();
        engine
            .record(&other, &p, &r, tool_result("t", "T", false))
            .unwrap();
        assert_eq!(engine.session_count(), 2);
        clock.advance(Duration::from_secs(2));
        engine
            .record(&other, &p, &r, tool_result("t", "T", false))
            .unwrap();
        // s1 expired and was swept; only `other` remains (re-created).
        assert_eq!(engine.session_count(), 1);
    }

    #[test]
    fn monitor_mode_matches_blocking_decision_but_forwards() {
        let clock = Arc::new(FakeClock::new(SystemTime::UNIX_EPOCH));
        let config = EngineConfig {
            enforcement_mode: EnforcementMode::ToolError,
            ..EngineConfig::default()
        };
        let blocking =
            PolicyEngine::new(demo_policies::TRIFECTA, config.clone(), clock.clone()).unwrap();
        let config = EngineConfig {
            enforcement_mode: EnforcementMode::Monitor,
            ..EngineConfig::default()
        };
        let monitoring = PolicyEngine::new(demo_policies::TRIFECTA, config, clock.clone()).unwrap();
        let (s, p, r) = session_principal_resource();

        // Build the same history in both engines.
        for engine in [&blocking, &monitoring] {
            engine
                .record(
                    &s,
                    &p,
                    &ServerId::new("internal-data-mcp").unwrap(),
                    tool_result("read_customer_db", "42", false),
                )
                .unwrap();
        }
        let vb = blocking
            .evaluate(&s, &p, &r, tool_call("send_email", "42"))
            .unwrap();
        let vm = monitoring
            .evaluate(&s, &p, &r, tool_call("send_email", "42"))
            .unwrap();
        assert_eq!(vb.decision, Decision::Forbid);
        assert_eq!(vm.decision, vb.decision);
        assert_eq!(vm.matched_policy_ids, vb.matched_policy_ids);
        assert_eq!(vm.policy_version, vb.policy_version);
        assert_eq!(vb.outcome, Outcome::BlockWithToolError);
        assert_eq!(vm.outcome, Outcome::ForwardMonitored);
        assert!(vm.outcome.forwards_upstream());
        assert!(!vb.outcome.forwards_upstream());
    }

    #[test]
    fn kill_switch_permits_without_consulting_policies() {
        let clock = Arc::new(FakeClock::new(SystemTime::UNIX_EPOCH));
        let engine = PolicyEngine::new(
            "forbid (principal, action, resource);",
            EngineConfig::default(),
            clock,
        )
        .unwrap();
        let (s, p, r) = session_principal_resource();
        let v = engine
            .evaluate(&s, &p, &r, tool_call("anything", "1"))
            .unwrap();
        assert_eq!(v.decision, Decision::Forbid);
        engine.set_enabled(false);
        let v = engine
            .evaluate(&s, &p, &r, tool_call("anything", "1"))
            .unwrap();
        assert_eq!(v.decision, Decision::Permit);
        assert_eq!(v.outcome, Outcome::Forward);
        assert!(v.matched_policy_ids.is_empty());
        engine.set_enabled(true);
        let v = engine
            .evaluate(&s, &p, &r, tool_call("anything", "1"))
            .unwrap();
        assert_eq!(v.decision, Decision::Forbid);
        // Mode flips survive without a version bump.
        assert_eq!(engine.active_version().as_u64(), 1);
    }

    #[test]
    fn set_enforcement_mode_takes_effect_immediately() {
        let engine = fake_engine(demo_policies::TRIFECTA);
        let (s, p, r) = session_principal_resource();
        engine.set_enforcement_mode(EnforcementMode::Http403);
        let v = engine
            .evaluate(&s, &p, &r, tool_call("send_email", "1"))
            .unwrap();
        assert_eq!(v.mode, EnforcementMode::Http403);
        assert_eq!(v.outcome, Outcome::Forward); // no history yet: permitted
    }
}
