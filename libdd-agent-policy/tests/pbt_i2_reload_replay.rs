// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Invariant **I-2 — Hot-Reload Replay Equivalence** (design doc 8.2-A):
//! for any history H, any valid policy transition P1 → P2, and the next
//! event e, hot-reloading mid-session and evaluating e produces the exact
//! same verdict (decision AND matched policy ids) as constructing a fresh
//! engine under P2, feeding the history, and then evaluating e — with the
//! same event timestamps in both runs.
//!
//! Ring-buffer semantics (documented, then asserted): the engine retains
//! at most `max_events_per_session` events per session, dropping the
//! OLDEST on overflow. The reload replay can therefore only see the
//! retained ring *suffix* of H, so the equivalence is stated w.r.t. that
//! suffix: the model engine is fed the last `min(|H|, ring_cap)` events
//! of H (with their original timestamps), then e. For `|H| <= ring_cap`
//! this is the full-history equivalence of the design doc; the overflow
//! cases are generated separately (ring caps of 2 and 3 against histories
//! of up to 10 events) and pinned deterministically by
//! [`ring_overflow_replays_only_the_retained_suffix`].
//!
//! Case counts are modest so the suite stays fast in debug mode; raise
//! them with the environment knob `EPHYRA_TESTS=<n>` (the env override
//! wins over the in-code `Config`).

mod pbt_support;

use std::time::{Duration, UNIX_EPOCH};

use ephyra::{Arbitrary, Config, check, classify, gens};

use libdd_agent_policy::engine::{Decision, EngineConfig, Verdict};
use libdd_agent_policy::schema::{AgentEvent, ServerId};

use pbt_support::{
    EventSpec, POLICIES, Target, Tool, dt_wide, engine, fake_clock, feed, principal_id, session_id,
    stamp_trace,
};

/// Ring caps drawn for the reload cases: 2 and 3 force overflow against
/// histories of up to 10 events; 512 (the shipped
/// `MAX_EVENTS_PER_SESSION`) keeps the full history.
const RING_CAPS: [usize; 3] = [2, 3, 512];

/// The post-reload decision event e: always a `ToolCall` (so `evaluate`
/// produces a verdict), over the same tool/target alphabet.
#[derive(Debug, Clone, Arbitrary)]
struct QuerySpec {
    /// The tool being called.
    tool: Tool,
    /// The target id the call acts on.
    target: Target,
    /// The event's own millisecond delta after the last history event.
    #[ephyra(gen = dt_wide())]
    dt_ms: u64,
}

/// One hot-reload replay case.
#[derive(Debug, Clone, Arbitrary)]
struct ReloadCase {
    /// The policy the session starts under (P1): index into [`POLICIES`].
    #[ephyra(gen = gens::int(0usize..=POLICIES.len() - 1))]
    p1: usize,
    /// The policy hot-reloaded mid-session (P2): index into [`POLICIES`].
    #[ephyra(gen = gens::int(0usize..=POLICIES.len() - 1))]
    p2: usize,
    /// The session's history ring bound.
    #[ephyra(gen = gens::pick_from(RING_CAPS.to_vec()))]
    ring_cap: usize,
    /// The pre-reload history H (decision and history events, each with
    /// its own millisecond delta).
    #[ephyra(gen = gens::vec(ephyra::any::<EventSpec>()).len(0..=10))]
    history: Vec<EventSpec>,
    /// The post-reload decision event e.
    query: QuerySpec,
}

/// The `ToolCall` for the post-reload query.
fn query_event(q: &QuerySpec) -> AgentEvent {
    EventSpec::decision_call(q.tool, q.target).to_agent_event()
}

/// Run one reload-replay scenario and return (reloaded verdict, model
/// verdict): an engine under `p1` fed the stamped history `h` (verdicts
/// discarded), a hot reload to `p2`, then the query `e` at `at_e_ms` —
/// versus a fresh engine under `p2` fed the ring-retained suffix of `h`,
/// then the same `e`.
fn reload_vs_model(
    p1: &str,
    p2: &str,
    ring_cap: usize,
    h: &[pbt_support::Stamped],
    e: &QuerySpec,
    at_e_ms: u64,
) -> (Verdict, Verdict) {
    let (session, principal) = (session_id("sess-H"), principal_id("alice"));
    let server = ServerId::new("actions-mcp").expect("valid id");
    let engine_cfg = EngineConfig {
        max_events_per_session: ring_cap,
        ..EngineConfig::default()
    };

    // The reloaded engine: P1, feed H, hot-reload to P2, evaluate e.
    let clock = fake_clock();
    let reloaded = engine(p1, engine_cfg.clone(), clock.clone());
    for stamped in h {
        feed(&reloaded, &clock, &session, &principal, stamped);
    }
    reloaded
        .reload_policy(p2)
        .expect("P2 compiles (drawn from a validated list)");
    clock.set(UNIX_EPOCH + Duration::from_millis(at_e_ms));
    let v = reloaded
        .evaluate(&session, &principal, &server, query_event(e))
        .expect("evaluate e after the reload");

    // The model: a FRESH engine under P2 fed the retained ring suffix of
    // H (the oldest events above `ring_cap` were already dropped at
    // ingest, so the reload replay cannot have seen them either), then e.
    let retain = ring_cap.min(h.len());
    let suffix = &h[h.len() - retain..];
    let clock2 = fake_clock();
    let model = engine(p2, engine_cfg, clock2.clone());
    for stamped in suffix {
        feed(&model, &clock2, &session, &principal, stamped);
    }
    clock2.set(UNIX_EPOCH + Duration::from_millis(at_e_ms));
    let m = model
        .evaluate(&session, &principal, &server, query_event(e))
        .expect("evaluate e on the model");
    (v, m)
}

/// I-2: a mid-session hot reload with history replay decides exactly like
/// a fresh engine under the new policy fed the same (retained) history.
#[test]
fn hot_reload_replay_matches_a_fresh_engine_fed_the_retained_history() {
    let config = Config::default()
        .tests(32)
        .name("i2_reload_replay_equivalence");
    let report = check(&config, ephyra::any::<ReloadCase>(), |case: ReloadCase| {
        let (p1, p2) = (
            POLICIES[case.p1 % POLICIES.len()],
            POLICIES[case.p2 % POLICIES.len()],
        );
        let stamped_h = stamp_trace(&case.history);
        // e keeps its own timestamp: its delta after the last history event.
        let last_ms = stamped_h.last().map_or(0, |s| s.at_ms);
        let at_e_ms = last_ms.saturating_add(case.query.dt_ms);

        classify(stamped_h.len() > case.ring_cap, "ring overflow");
        classify(p1 != p2, "policy actually changes");

        let (v, m) = reload_vs_model(p1, p2, case.ring_cap, &stamped_h, &case.query, at_e_ms);
        assert_eq!(v.decision, m.decision, "decision diverged after hot reload");
        assert_eq!(
            v.matched_policy_ids, m.matched_policy_ids,
            "matched policy ids diverged after hot reload"
        );
    });
    report.assert_passed();
}

/// Ring-overflow semantics, pinned deterministically: with a ring cap
/// smaller than the history, the reload replay sees only the retained
/// suffix — a taint that fell out of the ring no longer forbids the call,
/// exactly matching a fresh engine fed that same suffix. With the cap
/// above the history length, the full-history equivalence holds and the
/// taint survives the reload.
#[test]
fn ring_overflow_replays_only_the_retained_suffix() {
    // H: a sensitive read, then three filler events (one decision, two
    // history), each 1 s apart. The query (export_report) follows 1 s
    // later, well inside the 1 h trifecta window.
    let history = vec![
        EventSpec {
            tool: Tool::ReadCustomerDb,
            decision: false,
            target: Target::Ord1,
            approved: false,
            dt_ms: 1_000,
        },
        EventSpec {
            tool: Tool::SendEmail,
            decision: true,
            target: Target::Ord1,
            approved: false,
            dt_ms: 1_000,
        },
        EventSpec {
            tool: Tool::ApproveAction,
            decision: false,
            target: Target::Ord2,
            approved: true,
            dt_ms: 1_000,
        },
        EventSpec {
            tool: Tool::HttpPost,
            decision: true,
            target: Target::Ord3,
            approved: false,
            dt_ms: 1_000,
        },
    ];
    let stamped_h = stamp_trace(&history);
    let at_e_ms = stamped_h.last().map_or(0, |s| s.at_ms) + 1_000;
    let query = QuerySpec {
        tool: Tool::ExportReport,
        target: Target::Ord1,
        dt_ms: 1_000,
    };

    for (ring_cap, expected) in [(3usize, Decision::Permit), (512, Decision::Forbid)] {
        let (v, m) = reload_vs_model(
            pbt_support::EXPORT_REPORT_PERMISSIVE,
            pbt_support::EXPORT_REPORT_RESTRICTIVE,
            ring_cap,
            &stamped_h,
            &query,
            at_e_ms,
        );
        // Cap 3 drops the taint (the oldest event): the replayed suffix has
        // no `read_customer_db` result, so the reloaded exfiltration rule
        // does not fire. Cap 512 keeps it: the taint survives the reload.
        assert_eq!(v.decision, expected, "ring cap {ring_cap}");
        assert_eq!(
            v.decision, m.decision,
            "model agrees at ring cap {ring_cap}"
        );
        assert_eq!(
            v.matched_policy_ids, m.matched_policy_ids,
            "model's matched ids agree at ring cap {ring_cap}"
        );
    }
}
