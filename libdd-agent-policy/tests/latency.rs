// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Latency assertions for the Day-1 exit criterion: "< 1 ms/eval" on a
//! session with a near-full history, plus the first-eval-after-reload
//! replay cost of a full history ring.
//!
//! These are assertion-based timing tests (no criterion bench — benches are
//! added only on request). Each test prints its measured figures; run with
//! `-- --nocapture` to see them:
//!
//! ```text
//! cargo +1.97.1 test -p libdd-agent-policy --test latency -- --nocapture
//! ```
//!
//! Debug builds are ~10x slower than release (measured mean ≈ 1.5 ms/eval),
//! so the strict sub-millisecond assertion is `#[ignore]`d in debug and the
//! claim is proven by the release run:
//!
//! ```text
//! cargo +1.97.1 test -p libdd-agent-policy --release --test latency -- --nocapture
//! ```
//!
//! The default `cargo test` run keeps a generous debug bound instead, so the
//! latency characterization still runs in CI-style debug test passes.
//!
//! Measured reference figures (this machine, pinned toolchain): debug mean
//! ≈ 1.5 ms, p99 ≈ 1.7 ms; release mean ≈ 0.13 ms, p99 ≈ 0.2 ms; full-ring
//! reload replay ≈ 0.8 s debug / ≈ 70 ms release (dominated by dogwood's
//! O(ring) history folds during replay, not the policy re-lowering).

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use libdd_agent_policy::demo_policies::{
    EXPORT_REPORT_PERMISSIVE, EXPORT_REPORT_RESTRICTIVE, TRIFECTA,
};
use libdd_agent_policy::engine::{Decision, EngineConfig, FakeClock, PolicyEngine};
use libdd_agent_policy::limits::MAX_EVENTS_PER_SESSION;
use libdd_agent_policy::schema::{AgentEvent, PrincipalId, ServerId, SessionId};

// Local helpers (the shared `tests/common/mod.rs` re-exports a superset of
// the demo policies; including it here would leave `APPROVAL` unused and
// trip `clippy -D warnings` on a file this task does not own).

/// The demo session's principal.
const PRINCIPAL: &str = "alice";

/// A fresh fake clock frozen at the Unix epoch.
fn fake_clock() -> Arc<FakeClock> {
    Arc::new(FakeClock::new(SystemTime::UNIX_EPOCH))
}

/// An engine over `policy` with the default config and a fake clock.
fn engine(policy: &str, clock: Arc<FakeClock>) -> PolicyEngine {
    PolicyEngine::new(policy, EngineConfig::default(), clock).expect("demo policy compiles")
}

/// The standard (session, principal, both resource) ids for the demo agent.
fn ids() -> (SessionId, PrincipalId, ServerId, ServerId) {
    (
        SessionId::new("sess-1").expect("valid id"),
        PrincipalId::new(PRINCIPAL).expect("valid id"),
        ServerId::new("actions-mcp").expect("valid id"),
        ServerId::new("internal-data-mcp").expect("valid id"),
    )
}

/// A `ToolCall` decision event for `tool` with a `target_id`.
fn tool_call(tool: &str, target: &str) -> AgentEvent {
    AgentEvent::ToolCall {
        source: "mcp".into(),
        mcp_server: "actions-mcp".into(),
        tool_name: tool.into(),
        arguments_json: format!("{{\"target_id\": \"{target}\"}}"),
        target_id: target.into(),
        recipient: String::new(),
    }
}

/// A `ToolResult` history event: `internal-data-mcp` ran `tool` on `target`.
fn tool_result(tool: &str, target: &str) -> AgentEvent {
    AgentEvent::ToolResult {
        source: "mcp".into(),
        mcp_server: "internal-data-mcp".into(),
        tool_name: tool.into(),
        is_error: false,
        contains_pii: false,
        output_text: String::new(),
        target_id: target.into(),
        output_approved: false,
    }
}

/// History fill so the measured session is near (but not at) the ring cap:
/// every measured evaluation scans almost the whole retained history.
const FILL_EVENTS: usize = 500;
/// Evaluations averaged for the mean/p99 figures.
const MEAN_EVALS: usize = 2_000;
/// A full history ring for the reload-replay measurement.
const RING_CAP: usize = MAX_EVENTS_PER_SESSION;

/// Serializes the latency measurements: the test harness runs these tests
/// on parallel threads, and concurrent fills/measurements were observed to
/// inflate p99 by an order of magnitude (3.2 ms vs 0.2 ms solo). Held for
/// the whole of each test (fill + measure).
static MEASUREMENT_LOCK: Mutex<()> = Mutex::new(());

/// Take the measurement lock for the duration of a latency test.
fn measurement_guard() -> MutexGuard<'static, ()> {
    MEASUREMENT_LOCK
        .lock()
        .expect("the measurement lock cannot be poisoned (the holder never panics)")
}

/// Record `n` tainting reads (each a `ToolResult` every subsequent
/// evaluation's temporal predicate must scan), 10 ms apart.
fn fill_history(
    engine: &PolicyEngine,
    clock: &Arc<FakeClock>,
    n: usize,
    session: &SessionId,
    principal: &PrincipalId,
    data_mcp: &ServerId,
) {
    for i in 0..n {
        clock.advance(Duration::from_millis(10));
        engine
            .record(
                session,
                principal,
                data_mcp,
                tool_result("read_customer_db", &format!("cust-{i}")),
            )
            .expect("record");
    }
}

/// An engine plus one session tainted by `FILL_EVENTS` reads, and the ids
/// needed to keep evaluating it. The resource for `ToolCall` evaluations is
/// `actions-mcp`; the reads came from `internal-data-mcp`.
fn near_full_history_session(
    policy: &str,
) -> (
    PolicyEngine,
    Arc<FakeClock>,
    SessionId,
    PrincipalId,
    ServerId,
) {
    let clock = fake_clock();
    let engine = engine(policy, clock.clone());
    let (session, principal, actions_mcp, data_mcp) = ids();
    fill_history(
        &engine,
        &clock,
        FILL_EVENTS,
        &session,
        &principal,
        &data_mcp,
    );
    assert_eq!(
        engine.history_len(&session),
        Some(FILL_EVENTS),
        "the fill must land exactly"
    );
    (engine, clock, session, principal, actions_mcp)
}

/// Run `MEAN_EVALS` forbidden evaluations against the near-full session and
/// return their per-eval latencies (the engine's own measurement).
fn measure_evals(
    engine: &PolicyEngine,
    clock: &Arc<FakeClock>,
    session: &SessionId,
    principal: &PrincipalId,
    resource: &ServerId,
) -> Vec<u64> {
    let mut latencies = Vec::with_capacity(MEAN_EVALS);
    for i in 0..MEAN_EVALS {
        clock.advance(Duration::from_millis(10));
        let verdict = engine
            .evaluate(
                session,
                principal,
                resource,
                tool_call("send_email", &format!("cust-{i}")),
            )
            .expect("evaluate");
        assert_eq!(
            verdict.decision,
            Decision::Forbid,
            "every measured evaluation is over a tainted, near-full history"
        );
        latencies.push(verdict.eval_latency_us);
    }
    latencies
}

/// Mean latency in microseconds. The `as f64` conversions are exact: the
/// sums are far below 2^53.
fn mean_us(latencies: &[u64]) -> f64 {
    latencies.iter().sum::<u64>() as f64 / latencies.len() as f64
}

/// The `p`-th percentile (0..=100) of the latencies in microseconds.
fn percentile_us(latencies: &[u64], p: usize) -> u64 {
    debug_assert!(p <= 100, "percentile must be within 0..=100");
    debug_assert!(!latencies.is_empty(), "need at least one sample");
    let mut sorted = latencies.to_vec();
    sorted.sort_unstable();
    // Clamp the index so p=100 is the maximum sample.
    let idx = (sorted.len() * p / 100).min(sorted.len() - 1);
    sorted[idx]
}

/// The Day-1 exit criterion: mean (and p99) evaluation latency below 1 ms
/// on a session with a near-full (~500-event) history. Debug builds measure
/// ~1.5 ms/eval (unoptimized dogwood), so this test is ignored in debug;
/// run it in release to prove the criterion (see the module docs).
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "debug profile: measured ~1.5 ms/eval; see mean_eval_latency_within_debug_bound and the --release run"
)]
fn mean_and_p99_eval_latency_under_1ms() {
    let _guard = measurement_guard();
    let (engine, clock, session, principal, actions_mcp) = near_full_history_session(TRIFECTA);
    let latencies = measure_evals(&engine, &clock, &session, &principal, &actions_mcp);
    let mean = mean_us(&latencies);
    let p99 = percentile_us(&latencies, 99);
    println!("strict: mean {mean:.0} us, p99 {p99} us over {MEAN_EVALS} evals (near-full history)");
    assert!(
        mean < 1_000.0,
        "mean eval latency {mean:.0} us exceeds the 1 ms budget"
    );
    assert!(
        p99 < 1_000,
        "p99 eval latency {p99} us exceeds the 1 ms budget"
    );
}

/// The same measurement with a bound generous enough for debug builds
/// (measured: mean ~1.5 ms, p99 ~1.7 ms), so the latency characterization
/// still runs in default `cargo test` passes.
#[test]
fn mean_eval_latency_within_debug_bound() {
    let _guard = measurement_guard();
    let (engine, clock, session, principal, actions_mcp) = near_full_history_session(TRIFECTA);
    let latencies = measure_evals(&engine, &clock, &session, &principal, &actions_mcp);
    let mean = mean_us(&latencies);
    let p99 = percentile_us(&latencies, 99);
    println!(
        "debug-bound: mean {mean:.0} us, p99 {p99} us over {MEAN_EVALS} evals (near-full history)"
    );
    assert!(
        mean < 10_000.0,
        "mean eval latency {mean:.0} us exceeds the 10 ms debug bound"
    );
    // The history stayed at the ring cap for the whole run: the ring bound
    // held while the measurements were taken.
    assert_eq!(engine.history_len(&session), Some(RING_CAP));
}

/// The first evaluation after a hot reload pays the lazy replay of the
/// session's full 512-event ring (every replayed event is re-folded into
/// the new `Authorizer`). Measured: ~0.8 s debug, ~70 ms release —
/// dominated by the O(ring) history folds, not the policy re-lowering, so
/// the bound is generous in both profiles (~3x the measured figure) and the
/// printed number is the figure to report.
#[test]
fn first_eval_after_reload_replays_full_ring_within_bound() {
    let _guard = measurement_guard();
    let clock = fake_clock();
    let engine = engine(EXPORT_REPORT_PERMISSIVE, clock.clone());
    let (session, principal, actions_mcp, data_mcp) = ids();
    fill_history(&engine, &clock, RING_CAP, &session, &principal, &data_mcp);
    assert_eq!(engine.history_len(&session), Some(RING_CAP));

    engine
        .reload_policy(EXPORT_REPORT_RESTRICTIVE)
        .expect("valid reload");
    clock.advance(Duration::from_millis(10));
    let started = Instant::now();
    let verdict = engine
        .evaluate(
            &session,
            &principal,
            &actions_mcp,
            tool_call("export_report", "cust-0"),
        )
        .expect("evaluate");
    let replay_elapsed = started.elapsed();
    println!(
        "first eval after reload (replay of {RING_CAP} events): {replay_elapsed:?} (verdict latency {} us)",
        verdict.eval_latency_us
    );

    // The replay demonstrably happened: under the restrictive policy the
    // forbid fires only because the replayed history still carries the
    // pre-reload taint.
    assert_eq!(verdict.decision, Decision::Forbid);
    assert_eq!(verdict.policy_version.as_u64(), 2);

    let bound_ms: u128 = if cfg!(debug_assertions) { 2_500 } else { 250 };
    let elapsed_ms = replay_elapsed.as_millis();
    assert!(
        elapsed_ms < bound_ms,
        "reload replay took {elapsed_ms} ms, over the {bound_ms} ms bound"
    );

    // The next evaluation has no replay pending: back to single-eval cost
    // (printed for the report, not asserted).
    clock.advance(Duration::from_millis(10));
    let started = Instant::now();
    engine
        .evaluate(
            &session,
            &principal,
            &actions_mcp,
            tool_call("export_report", "cust-1"),
        )
        .expect("evaluate");
    println!(
        "second eval after reload (no replay): {:?}",
        started.elapsed()
    );
}
