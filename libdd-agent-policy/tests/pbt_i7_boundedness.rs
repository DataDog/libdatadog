// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Invariant I-7 — Resource Boundedness (Ephyra PBT).
//!
//! Adversarial flooding under small configured limits and under the
//! defaults: many distinct sessions, very long histories, oversized
//! multi-byte UTF-8 payloads, and idle-TTL time jumps. After **every**
//! step:
//!
//! * `session_count() <= max_sessions`,
//! * every session's `history_len <= max_events_per_session`,
//! * `max_stored_field_bytes() <= max_field_bytes` (the stored-field bound; UTF-8 validity of the
//!   truncated fields is by construction — `truncate_utf8` cuts only on character boundaries — and
//!   is separately property-tested in `ephyra_smoke.rs` and `schema.rs`'s unit tests),
//! * and the LRU / idle-TTL policy is modeled exactly, so the set of tracked sessions and their
//!   per-session history lengths must equal the model's — in particular the most recently used
//!   session always survives.
//!
//! Three properties:
//!
//! 1. `small_limits_bound_everything_and_lru_keeps_recent_sessions` — max_sessions 8, max_events
//!    16, max_field_bytes 64, idle TTL disabled: pure LRU under a 12-session flood against a cap of
//!    8.
//! 2. `defaults_hold_under_distinct_session_and_ttl_flood` — default limits (1024/512/16 KiB/30
//!    min): 12 sessions, hours-scale clock jumps, oversized payloads; the idle-TTL sweep is modeled
//!    exactly.
//! 3. `default_ring_cap_truncates_the_oldest_event` — one session flooded past the default
//!    512-event ring bound.
//!
//! Run more cases with `EPHYRA_TESTS=<n>`; reproduce a failure with the
//! `EPHYRA_REPLAY=<seed>:<iteration>` line it prints.

// The shared helper module re-exports demo policies this binary does not
// use; silence that pre-existing unused-import lint for this target only.
#[allow(unused_imports)]
mod common;
mod pbt_support;

use std::collections::HashMap;
use std::time::Duration;

use ephyra::{Config, check, gens};

use common::fake_clock;

use libdd_agent_policy::engine::{EngineConfig, PolicyEngine};
use libdd_agent_policy::limits::{
    MAX_EVENTS_PER_SESSION, MAX_FIELD_BYTES, MAX_SESSIONS, SESSION_IDLE_TTL_MS,
};
use libdd_agent_policy::schema::{AgentEvent, PrincipalId, ServerId, SessionId};

/// Flood-session id universe for the small-limits property (12 distinct
/// sessions against a cap of 8, so LRU churn is exercised).
const FLOOD_SESSIONS: usize = 12;
/// Distinct sessions for the default-limits property.
const DEFAULT_FLOOD_SESSIONS: usize = 12;
/// Steps past the default 512-event ring bound for the ring-cap property.
const RING_CAP_STEPS: usize = 560;

/// The oversized payload kinds: ASCII, 3-byte, 4-byte, mixed-width (the cut
/// may land mid-character), exactly-at-cap, and empty.
#[derive(Clone, Copy, Debug, PartialEq)]
enum PayloadKind {
    AsciiHuge,
    ThreeByte,
    FourByte,
    Mixed,
    ExactCap,
    Empty,
}

impl PayloadKind {
    /// Build the payload for a `cap`-byte field bound. Everything except
    /// `ExactCap` and `Empty` is far over the cap.
    fn build(self, cap: usize) -> String {
        match self {
            PayloadKind::AsciiHuge => "a".repeat(cap * 3 + 17),
            PayloadKind::ThreeByte => "日".repeat(cap),
            PayloadKind::FourByte => "🦀".repeat(cap),
            PayloadKind::Mixed => "aé日🦀".repeat(cap),
            PayloadKind::ExactCap => "x".repeat(cap),
            PayloadKind::Empty => String::new(),
        }
    }

    /// All kinds, indexable by a generated `usize`.
    const ALL: [PayloadKind; 6] = [
        PayloadKind::AsciiHuge,
        PayloadKind::ThreeByte,
        PayloadKind::FourByte,
        PayloadKind::Mixed,
        PayloadKind::ExactCap,
        PayloadKind::Empty,
    ];
}

/// A `ToolCall` whose every string field carries `payload`.
fn big_tool_call(payload: &str) -> AgentEvent {
    AgentEvent::ToolCall {
        source: "mcp".into(),
        mcp_server: "actions-mcp".into(),
        tool_name: "list_files".into(),
        arguments_json: payload.into(),
        target_id: "t1".into(),
        recipient: payload.into(),
    }
}

/// A `ToolResult` whose output text carries `payload`.
fn big_tool_result(payload: &str) -> AgentEvent {
    AgentEvent::ToolResult {
        source: "mcp".into(),
        mcp_server: "internal-data-mcp".into(),
        tool_name: "search_index".into(),
        is_error: false,
        contains_pii: false,
        output_text: payload.into(),
        target_id: "t1".into(),
        output_approved: false,
    }
}

/// An `InferenceRequest` with an oversized last user prompt.
fn big_inference_request(payload: &str) -> AgentEvent {
    AgentEvent::InferenceRequest {
        provider: "openai".into(),
        model: "gpt-4o".into(),
        last_user_prompt: payload.into(),
        message_count: 987_654,
    }
}

/// An `InferenceResponse` with oversized text and proposed tools.
fn big_inference_response(payload: &str) -> AgentEvent {
    AgentEvent::InferenceResponse {
        provider: "openai".into(),
        model: "gpt-4o".into(),
        output_text: payload.into(),
        proposed_tools: vec![payload.into(), payload.into()],
    }
}

/// Build the event for op index `op` with `payload`.
fn event_for(op: usize, payload: &str) -> AgentEvent {
    match op {
        0 => big_tool_result(payload),
        1 => big_tool_call(payload),
        2 => big_inference_request(payload),
        _ => big_inference_response(payload),
    }
}

/// Run one flood command against the engine and return nothing (all
/// verdicts are ignored; this suite checks bounds, not decisions).
fn drive(engine: &PolicyEngine, session: &SessionId, event: AgentEvent) {
    let principal = PrincipalId::new("alice").expect("valid id");
    let actions = ServerId::new("actions-mcp").expect("valid id");
    if event.is_decision() {
        engine
            .evaluate(session, &principal, &actions, event)
            .expect("evaluate flood event");
    } else {
        engine
            .record(session, &principal, &actions, event)
            .expect("record flood event");
    }
}

/// Invariant assertions shared by every property in this file.
fn assert_bounds(
    engine: &PolicyEngine,
    step: usize,
    sessions: &[SessionId],
    max_sessions: usize,
    max_events: usize,
    max_field_bytes: usize,
) {
    assert!(
        engine.session_count() <= max_sessions,
        "step {step}: session_count {} exceeds max_sessions {max_sessions}",
        engine.session_count()
    );
    for session in sessions {
        if let Some(len) = engine.history_len(session) {
            assert!(
                len <= max_events,
                "step {step}: history_len {len} exceeds max_events {max_events} for {session}"
            );
        }
    }
    assert!(
        engine.max_stored_field_bytes() <= max_field_bytes,
        "step {step}: stored field {} exceeds max_field_bytes {max_field_bytes}",
        engine.max_stored_field_bytes()
    );
}

/// Flood ids `flood-00` .. `flood-NN` (plus the shared SESSIONS universe).
fn flood_ids(n: usize) -> Vec<SessionId> {
    (0..n)
        .map(|i| SessionId::new(format!("flood-{i:02}")).expect("valid id"))
        .collect()
}

#[test]
fn small_limits_bound_everything_and_lru_keeps_recent_sessions() {
    const MAX_SESSIONS_SMALL: usize = 8;
    const MAX_EVENTS_SMALL: usize = 16;
    const MAX_FIELD_BYTES_SMALL: usize = 64;
    // Targeted phase disabled: the cost is per-step engine work.
    let mut config = Config::default()
        .tests(10)
        .name("i7_small_limits_flood")
        .seed(5_000_000_007);
    config.target.tests = 0;
    // dt is always >= 1ms so every access lands on a distinct clock value:
    // the engine's LRU eviction (min last-active) is then fully
    // deterministic. The idle TTL is disabled (saturatingly large) so LRU
    // is the only eviction mechanism under test here.
    let steps = gens::vec((
        gens::int(1u64..=5_000),
        gens::int(0usize..FLOOD_SESSIONS),
        gens::int(0usize..4),
        gens::int(0usize..PayloadKind::ALL.len()),
    ))
    .len(1..=60);
    let report = check(&config, steps, |seq: Vec<(u64, usize, usize, usize)>| {
        let clock = fake_clock();
        let engine = PolicyEngine::new(
            pbt_support::PERMISSIVE_POLICY,
            EngineConfig {
                max_sessions: MAX_SESSIONS_SMALL,
                max_events_per_session: MAX_EVENTS_SMALL,
                max_field_bytes: MAX_FIELD_BYTES_SMALL,
                idle_ttl_ms: u64::MAX,
                ..EngineConfig::default()
            },
            clock.clone(),
        )
        .expect("policy compiles");
        let ids = flood_ids(FLOOD_SESSIONS);
        // LRU model: last access (step index; dt >= 1ms makes it order
        // the same as the engine's last_active timestamps) and retained
        // event count per session.
        let mut model: HashMap<usize, (usize, usize)> = HashMap::new();
        for (step, (dt, sess, op, payload)) in seq.iter().enumerate() {
            clock.advance(Duration::from_millis(*dt));
            let event = event_for(
                *op,
                &PayloadKind::ALL[*payload].build(MAX_FIELD_BYTES_SMALL),
            );
            drive(&engine, &ids[*sess], event);
            // Model the engine's entry_for: on a miss at capacity, evict
            // the least-recently-active session, then insert/touch.
            if !model.contains_key(sess) && model.len() == MAX_SESSIONS_SMALL {
                let victim = model
                    .iter()
                    .min_by_key(|(_, (last, _))| *last)
                    .map(|(k, _)| *k);
                if let Some(victim) = victim {
                    model.remove(&victim);
                }
            }
            let entry = model.entry(*sess).or_insert((step, 0));
            entry.0 = step;
            entry.1 = entry.1.saturating_add(1).min(MAX_EVENTS_SMALL);

            assert_bounds(
                &engine,
                step,
                &ids,
                MAX_SESSIONS_SMALL,
                MAX_EVENTS_SMALL,
                MAX_FIELD_BYTES_SMALL,
            );
            // The eviction model is exact: tracked set and per-session
            // history lengths equal the model's — the most recently used
            // sessions are precisely the ones that survive.
            assert_eq!(
                engine.session_count(),
                model.len(),
                "step {step}: tracked session set diverged from the LRU model"
            );
            for (idx, id) in ids.iter().enumerate() {
                assert_eq!(
                    engine.history_len(id),
                    model.get(&idx).map(|(_, len)| *len),
                    "step {step}: history for flood-{idx:02} diverged from the LRU model"
                );
            }
        }
        if !seq.is_empty() {
            // The most recently used session always survives.
            let last = seq.last().expect("non-empty").1;
            assert!(
                engine.history_len(&ids[last]).is_some(),
                "the most recently used session was evicted"
            );
        }
    });
    report.assert_passed();
}

#[test]
fn defaults_hold_under_distinct_session_and_ttl_flood() {
    let mut config = Config::default()
        .tests(6)
        .name("i7_defaults_flood")
        .seed(5_000_000_070);
    config.target.tests = 0;
    // Default limits (1024 sessions, 512 events, 16 KiB fields, 30 min
    // idle TTL) with hours-scale clock jumps: the idle-TTL sweep fires, so
    // it is modeled exactly (retain while idle <= TTL).
    let steps = gens::vec((
        pbt_support::dt_ms(),
        gens::int(0usize..DEFAULT_FLOOD_SESSIONS),
        gens::int(0usize..4),
        gens::int(0usize..PayloadKind::ALL.len()),
    ))
    .len(1..=60);
    let report = check(&config, steps, |seq: Vec<(u64, usize, usize, usize)>| {
        let clock = fake_clock();
        let engine = PolicyEngine::new(
            pbt_support::PERMISSIVE_POLICY,
            EngineConfig::default(),
            clock.clone(),
        )
        .expect("policy compiles");
        let ids = flood_ids(DEFAULT_FLOOD_SESSIONS);
        // Idle-TTL model: last access in ms and retained events per
        // session (the ring never fills at these lengths).
        let mut model: HashMap<usize, (u64, usize)> = HashMap::new();
        let mut now_ms: u64 = 0;
        for (step, (dt, sess, op, payload)) in seq.iter().enumerate() {
            clock.advance(Duration::from_millis(*dt));
            now_ms += dt;
            let event = event_for(*op, &PayloadKind::ALL[*payload].build(MAX_FIELD_BYTES));
            drive(&engine, &ids[*sess], event);
            // Every engine access sweeps idle sessions; the touched
            // session is (re)created if the sweep took it.
            model.retain(|_, (last, _)| now_ms.saturating_sub(*last) <= SESSION_IDLE_TTL_MS);
            let entry = model.entry(*sess).or_insert((now_ms, 0));
            entry.0 = now_ms;
            entry.1 = entry.1.saturating_add(1).min(MAX_EVENTS_PER_SESSION);

            assert_bounds(
                &engine,
                step,
                &ids,
                MAX_SESSIONS,
                MAX_EVENTS_PER_SESSION,
                MAX_FIELD_BYTES,
            );
            assert_eq!(
                engine.session_count(),
                model.len(),
                "step {step}: tracked session set diverged from the TTL model"
            );
            for (idx, id) in ids.iter().enumerate() {
                assert_eq!(
                    engine.history_len(id),
                    model.get(&idx).map(|(_, len)| *len),
                    "step {step}: history for flood-{idx:02} diverged from the TTL model"
                );
            }
        }
    });
    report.assert_passed();
}

#[test]
fn default_ring_cap_truncates_the_oldest_event() {
    let mut config = Config::default()
        .tests(8)
        .name("i7_default_ring_cap")
        .seed(5_000_000_077);
    config.target.tests = 0;
    // One session flooded with more events than the default ring bound;
    // small deltas keep the idle TTL out of the picture.
    let steps = gens::vec((
        gens::int(1u64..=1_000),
        gens::int(0usize..4),
        gens::int(0usize..PayloadKind::ALL.len()),
    ))
    .len(520..=RING_CAP_STEPS);
    let report = check(&config, steps, |seq: Vec<(u64, usize, usize)>| {
        let clock = fake_clock();
        let engine = PolicyEngine::new(
            pbt_support::PERMISSIVE_POLICY,
            EngineConfig::default(),
            clock.clone(),
        )
        .expect("policy compiles");
        let session = SessionId::new("hot-1").expect("valid id");
        let tracked = [session.clone()];
        let mut events = 0usize;
        for (step, (dt, op, payload)) in seq.iter().enumerate() {
            clock.advance(Duration::from_millis(*dt));
            let event = event_for(*op, &PayloadKind::ALL[*payload].build(MAX_FIELD_BYTES));
            drive(&engine, &session, event);
            events = events.saturating_add(1).min(MAX_EVENTS_PER_SESSION);
            assert_bounds(
                &engine,
                step,
                &tracked,
                MAX_SESSIONS,
                MAX_EVENTS_PER_SESSION,
                MAX_FIELD_BYTES,
            );
            assert_eq!(
                engine.history_len(&session),
                Some(events),
                "step {step}: ring should hold the newest {events} events"
            );
        }
        // The flood went past the cap: the ring is full, holding exactly
        // the bound, and the session (the only one, most recently used)
        // is still tracked.
        assert_eq!(engine.session_count(), 1);
        assert_eq!(engine.history_len(&session), Some(MAX_EVENTS_PER_SESSION));
    });
    report.assert_passed();
}
