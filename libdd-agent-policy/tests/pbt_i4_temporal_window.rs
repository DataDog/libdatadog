// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Invariant **I-4 — Temporal Window Exactness** (design doc 8.2-A), for
//! `formerly within W` with W in {1 s, 30 s, 5 m, 1 h}:
//!
//! * **Boundary exactness and inclusivity.** Dogwood 1.1.0 event timestamps are integer Unix
//!   *seconds* and windows compare `delta >= 0 && delta <= within.seconds()` (verified in the
//!   dogwood source, `src/interpreter/eval.rs`, `fn in_window`): the window is **inclusive at delta
//!   == W** and expires strictly from delta == W + 1 (second) on. The engine truncates the injected
//!   millisecond clock to seconds (`PolicyEngine::clock_now_secs`), so sub-second deltas are not
//!   representable at Dogwood's granularity: W−1 ms collapses onto W−1 s and W+1 ms onto W — both
//!   still inside the window. The property asserts the precise model `holds ⟺ floor(delta_ms /
//!   1000) <= W` for the explicit points W−1 s, W−1 ms, W, W+1 ms, W+1 s and a random delta, over
//!   random t0.
//! * **Monotonicity.** If the window holds at query delta Δ it holds at every Δ′ ≤ Δ.
//! * **Zero-delta bursts.** Many events sharing one timestamp keep non-decreasing timestamps and do
//!   not break evaluation; a burst taint at t0 still decides exactly at delta 0, W (inclusive), and
//!   W+1 s (expired).
//!
//! Two window styles are covered: forbid-style (`send_email` forbidden
//! after a `read_customer_db` read within W) and approval-style
//! (`refund_payment` permitted only while a target-bound approval is
//!   within W — the `unless temporal` form).
//!
//! Engine configuration note: the engines here set a 24-hour idle TTL.
//! The default 30-minute TTL would (correctly) evict an idle session
//! before the 1 h window point — that eviction is a separate bound
//! (design-doc I-7 territory), not part of the window semantics I-4
//! isolates, so the property pins the TTL out of the way.
//!
//! Case counts are modest so the whole suite stays fast in debug mode
//! (~70 ms per Dogwood lowering dominates); raise them with the
//! environment knob `EPHYRA_TESTS=<n>` (the env override wins over the
//! in-code `Config`).

mod pbt_support;

use ephyra::{Arbitrary, Config, GenExt, check, classify, gens};

use libdd_agent_policy::engine::{Decision, EngineConfig, Verdict};

use pbt_support::{
    APPROVAL, EventSpec, REQUIRE_APPROVAL_30S, Stamped, TRIFECTA, Target, Tool, WINDOW_1S,
    WINDOW_5M, WINDOW_30S, engine, fake_clock, feed, principal_id, session_id,
};

/// The forbid-style windows: (W in seconds, policy). `TRIFECTA` is the
/// demo 1 h case; the others share its shape with tighter windows.
const FORBID_WINDOWS: [(u64, &str); 4] = [
    (1, WINDOW_1S),
    (30, WINDOW_30S),
    (300, WINDOW_5M),
    (3600, TRIFECTA),
];

/// The approval-style windows (`unless temporal`, target-bound).
const APPROVAL_WINDOWS: [(u64, &str); 2] = [(30, REQUIRE_APPROVAL_30S), (300, APPROVAL)];

/// A whole-second t0 (the history event's timestamp), small enough to
/// stay a sane `SystemTime` while varying the absolute epoch.
fn t0_gen() -> ephyra::BoxGen<u64> {
    gens::int(0u64..=2_000_000_000).boxed()
}

/// The engine config for the window properties: the default bounds, with
/// the idle TTL pinned to 24 h (see the module docs) so idle-session
/// eviction never races the 1 h window under test.
fn window_config() -> EngineConfig {
    EngineConfig {
        idle_ttl_ms: 24 * 60 * 60 * 1000,
        ..EngineConfig::default()
    }
}

/// One boundary case: the window style, the window index, the t0 the
/// history event happens at, and one extra arbitrary query delta.
#[derive(Debug, Clone, Arbitrary)]
struct BoundaryCase {
    /// `true`: forbid-style (taint then `send_email`); `false`:
    /// approval-style (`refund_payment` needs a recent bound approval).
    forbid_style: bool,
    /// Index into the style's window table (taken modulo its length).
    #[ephyra(gen = gens::int(0usize..=3))]
    window: usize,
    /// The whole-second t0 the history event happens at.
    #[ephyra(gen = t0_gen())]
    t0_secs: u64,
    /// An extra arbitrary query delta, in milliseconds.
    #[ephyra(gen = gens::int(0u64..=3_600_001))]
    extra_delta_ms: u64,
}

/// I-4a: the window boundary is exact and inclusive at delta == W, for
/// both window styles, all four windows, and random t0s. The precise
/// dogwood semantics (integer-second timestamps, truncation of the
/// millisecond clock) are asserted as
/// `holds ⟺ floor(delta_ms / 1000) <= W`.
#[test]
fn temporal_window_boundary_is_exact_and_inclusive() {
    let config = Config::default()
        .tests(32)
        .name("i4_window_boundary_exactness");
    let report = check(
        &config,
        ephyra::any::<BoundaryCase>(),
        |case: BoundaryCase| {
            // Style: the window, its policy, the history event that arms it,
            // the query tool, and the decision while the window holds.
            let (w_secs, policy, history, query_tool, holds) = if case.forbid_style {
                let (w, p) = FORBID_WINDOWS[case.window % FORBID_WINDOWS.len()];
                (
                    w,
                    p,
                    EventSpec::history_result(Tool::ReadCustomerDb, Target::Ord1, false),
                    Tool::SendEmail,
                    Decision::Forbid,
                )
            } else {
                let (w, p) = APPROVAL_WINDOWS[case.window % APPROVAL_WINDOWS.len()];
                (
                    w,
                    p,
                    EventSpec::history_result(Tool::ApproveAction, Target::Ord2, true),
                    Tool::RefundPayment,
                    Decision::Permit,
                )
            };
            classify(case.forbid_style, "forbid style");
            // t0 is a whole second: the millisecond deltas below translate to
            // exact second-granularity dogwood deltas after truncation.
            let t0_ms = case.t0_secs * 1000;
            // The query acts on the same target as the history event (the
            // approval pattern binds `input.target_id` to the request's).
            let target = history.target;

            // The explicit points: W-1s, W-1ms, W (the inclusive boundary),
            // W+1ms, W+1s (the first expired point), plus one random delta —
            // queried on ONE engine in ascending order. Earlier queries are
            // ToolCalls; the temporal patterns only match ToolResults, so a
            // query never arms the window for a later one.
            let w_ms = w_secs * 1000;
            let mut deltas_ms = [
                w_ms - 1_000, // W - 1 s
                w_ms - 1,     // W - 1 ms
                w_ms,         // W (inclusive boundary)
                w_ms + 1,     // W + 1 ms
                w_ms + 1_000, // W + 1 s (expired)
                case.extra_delta_ms,
            ];
            deltas_ms.sort_unstable();

            let clock = fake_clock();
            let engine = engine(policy, window_config(), clock.clone());
            let (session, principal) = (session_id("sess-W"), principal_id("alice"));
            let history = Stamped {
                spec: history,
                at_ms: t0_ms,
            };
            feed(&engine, &clock, &session, &principal, &history);

            for delta_ms in deltas_ms {
                let query = Stamped {
                    spec: EventSpec::decision_call(query_tool, target),
                    at_ms: t0_ms.saturating_add(delta_ms),
                };
                let verdict = feed(&engine, &clock, &session, &principal, &query)
                    .expect("the query is a decision event");
                // Dogwood 1.1.0: `in_window` is `delta >= 0 && delta <= W` in
                // integer seconds; the engine truncates the ms clock, so the
                // deciding delta is floor(delta_ms / 1000).
                let delta_secs = delta_ms / 1000;
                let expected = if delta_secs <= w_secs {
                    holds
                } else {
                    flip(holds)
                };
                assert_eq!(
                    verdict.decision, expected,
                    "W={w_secs}s, delta={delta_ms}ms (floor-delta {delta_secs}s)"
                );
            }
        },
    );
    report.assert_passed();
}

/// The decision opposite to `d`.
fn flip(d: Decision) -> Decision {
    match d {
        Decision::Permit => Decision::Forbid,
        Decision::Forbid => Decision::Permit,
    }
}

/// I-4b: if the window holds at query delta Δ it holds at every Δ′ ≤ Δ.
/// The two queries run on separate fresh engines so the smaller delta is
/// queried at its own earlier time (the clock only moves forward).
#[derive(Debug, Clone, Arbitrary)]
struct MonotonicityCase {
    /// Index into [`FORBID_WINDOWS`].
    #[ephyra(gen = gens::int(0usize..=3))]
    window: usize,
    /// The whole-second t0 the taint happens at.
    #[ephyra(gen = t0_gen())]
    t0_secs: u64,
    /// The larger query delta, in milliseconds.
    #[ephyra(gen = gens::int(0u64..=3_600_001))]
    delta_ms: u64,
    /// How much smaller the second query delta is (Δ′ = Δ − this).
    #[ephyra(gen = gens::int(0u64..=3_600_001))]
    subtract_ms: u64,
}

#[test]
fn temporal_window_is_monotone_in_the_query_delta() {
    let config = Config::default().tests(24).name("i4_window_monotonicity");
    let report = check(
        &config,
        ephyra::any::<MonotonicityCase>(),
        |case: MonotonicityCase| {
            let (w_secs, policy) = FORBID_WINDOWS[case.window % FORBID_WINDOWS.len()];
            let taint = EventSpec::history_result(Tool::ReadCustomerDb, Target::Ord1, false);
            let t0_ms = case.t0_secs * 1000;
            let smaller_delta = case.delta_ms.saturating_sub(case.subtract_ms);

            let bigger = fresh_query(
                policy,
                taint.clone(),
                Tool::SendEmail,
                Target::Ord1,
                t0_ms,
                case.delta_ms,
            );
            let smaller = fresh_query(
                policy,
                taint,
                Tool::SendEmail,
                Target::Ord1,
                t0_ms,
                smaller_delta,
            );
            classify(
                bigger.decision == Decision::Forbid,
                "holds at the bigger delta",
            );
            assert!(
                bigger.decision != Decision::Forbid || smaller.decision == Decision::Forbid,
                "held at delta {}ms but not at the smaller {smaller_delta}ms (W={w_secs}s)",
                case.delta_ms
            );
        },
    );
    report.assert_passed();
}

/// Feed a history event at `t0_ms` then a query `ToolCall` at
/// `t0_ms + delta_ms` on a FRESH engine, and return the query verdict.
/// Every event keeps its own timestamp; the clock only moves forward.
fn fresh_query(
    policy: &str,
    history: EventSpec,
    query_tool: Tool,
    target: Target,
    t0_ms: u64,
    delta_ms: u64,
) -> Verdict {
    let clock = fake_clock();
    let engine = engine(policy, window_config(), clock.clone());
    let (session, principal) = (session_id("sess-W"), principal_id("alice"));
    let history = Stamped {
        spec: history,
        at_ms: t0_ms,
    };
    feed(&engine, &clock, &session, &principal, &history);
    let query = Stamped {
        spec: EventSpec::decision_call(query_tool, target),
        at_ms: t0_ms.saturating_add(delta_ms),
    };
    feed(&engine, &clock, &session, &principal, &query).expect("the query is a decision event")
}

/// I-4c: zero-delta bursts — a whole burst of events sharing one
/// timestamp t0 (equal timestamps are non-decreasing) evaluates without
/// breaking, and a taint in the burst decides exactly: Forbid at delta 0,
/// Forbid at the inclusive boundary W, Permit at W+1 s.
#[derive(Debug, Clone, Arbitrary)]
struct BurstCase {
    /// Index into [`FORBID_WINDOWS`].
    #[ephyra(gen = gens::int(0usize..=3))]
    window: usize,
    /// The whole-second t0 every burst event lands on.
    #[ephyra(gen = t0_gen())]
    t0_secs: u64,
    /// The burst: every event is stamped at the SAME t0 (zero deltas).
    #[ephyra(gen = gens::vec(ephyra::any::<EventSpec>()).len(0..=12))]
    burst: Vec<EventSpec>,
}

#[test]
fn zero_delta_bursts_keep_evaluation_exact() {
    let config = Config::default().tests(32).name("i4_zero_delta_bursts");
    let report = check(&config, ephyra::any::<BurstCase>(), |case: BurstCase| {
        let (w_secs, policy) = FORBID_WINDOWS[case.window % FORBID_WINDOWS.len()];
        let t0_ms = case.t0_secs * 1000;
        let clock = fake_clock();
        let engine = engine(policy, window_config(), clock.clone());
        let (session, principal) = (session_id("sess-B"), principal_id("alice"));

        // Feed the whole burst at the same timestamp: all events keep
        // non-decreasing (here: equal) timestamps; nothing may break.
        for spec in &case.burst {
            let stamped = Stamped {
                spec: spec.clone(),
                at_ms: t0_ms,
            };
            feed(&engine, &clock, &session, &principal, &stamped);
        }

        // A taint is a HISTORY ToolResult reading the customer database;
        // decision-kind ToolCalls never match the temporal predicate.
        let tainted = case
            .burst
            .iter()
            .any(|s| !s.decision && s.tool == Tool::ReadCustomerDb);
        classify(tainted, "burst taints");
        let expected_while_holding = if tainted {
            Decision::Forbid
        } else {
            Decision::Permit
        };

        // Query at the SAME timestamp: delta 0 is inside every window.
        let q0 = Stamped {
            spec: EventSpec::decision_call(Tool::SendEmail, Target::Ord1),
            at_ms: t0_ms,
        };
        let v0 =
            feed(&engine, &clock, &session, &principal, &q0).expect("the burst query evaluates");
        assert_eq!(v0.decision, expected_while_holding, "query at delta 0");

        // Query at exactly W: the inclusive boundary still holds.
        let qw = Stamped {
            spec: EventSpec::decision_call(Tool::SendEmail, Target::Ord1),
            at_ms: t0_ms.saturating_add(w_secs * 1000),
        };
        let vw =
            feed(&engine, &clock, &session, &principal, &qw).expect("the boundary query evaluates");
        assert_eq!(vw.decision, expected_while_holding, "query at delta == W");

        // Query at W+1 s: the taint has expired (a clean session was
        // already permitted).
        let qe = Stamped {
            spec: EventSpec::decision_call(Tool::SendEmail, Target::Ord1),
            at_ms: t0_ms.saturating_add(w_secs * 1000 + 1_000),
        };
        let ve =
            feed(&engine, &clock, &session, &principal, &qe).expect("the expiry query evaluates");
        assert_eq!(ve.decision, Decision::Permit, "query at delta == W+1s");
    });
    report.assert_passed();
}
