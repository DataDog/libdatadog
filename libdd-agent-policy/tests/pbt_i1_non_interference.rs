// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Invariant **I-1 — Session Non-Interference** (design doc 8.2-A): for
//! any two independent event traces E_A (session A) and E_B (session B ≠
//! A) and any arbitrary interleaving π(E_A, E_B), the verdict sequence
//! observed for A under π is identical to evaluating E_A in isolation —
//! and symmetrically for B.
//!
//! Timestamp model (see `pbt_support`): each event owns its `dt_ms`; the
//! layout walk accumulates the deltas in merged order, so every event
//! keeps the same intrinsic timestamp in the interleaved and isolated runs
//! and the shared `FakeClock` never runs backwards. Session B optionally
//! acts as a different principal (`bob`), so the Dogwood
//! `callerPrincipal` pin is exercised both across sessions with a shared
//! principal and across principals.
//!
//! Case counts are modest so the suite stays fast in debug mode; raise
//! them with the environment knob `EPHYRA_TESTS=<n>` (the env override
//! wins over the in-code `Config`).

mod pbt_support;

use ephyra::{Arbitrary, Config, check, classify, gens};

use libdd_agent_policy::engine::{
    CompiledBundle, Decision, EnforcementMode, EngineConfig, Verdict,
};
use libdd_agent_policy::schema::{PolicyVersion, PrincipalId, SessionId};

use pbt_support::{
    EventSpec, POLICIES, Stamped, engine, fake_clock, feed, interleave, principal_id, session_id,
    verdict_key,
};

/// One non-interference case: the policy, whether session B acts as a
/// different principal, the bool schedule π, and the two traces.
#[derive(Debug, Clone, Arbitrary)]
struct InterleaveCase {
    /// Index into [`POLICIES`].
    #[ephyra(gen = gens::int(0usize..=POLICIES.len() - 1))]
    policy: usize,
    /// Whether session B acts as principal `bob`; else both sessions
    /// share `alice` (same principal, different sessions — history must
    /// not leak across sessions either way).
    distinct_principal: bool,
    /// The interleaving schedule π: `true` takes A's next event.
    #[ephyra(gen = gens::vec(gens::bool()).len(0..=24))]
    schedule: Vec<bool>,
    /// Trace E_A (session A).
    #[ephyra(gen = gens::vec(ephyra::any::<EventSpec>()).len(0..=10))]
    trace_a: Vec<EventSpec>,
    /// Trace E_B (session B).
    #[ephyra(gen = gens::vec(ephyra::any::<EventSpec>()).len(0..=10))]
    trace_b: Vec<EventSpec>,
}

/// Run one side's events alone on a fresh engine — same intrinsic
/// timestamps as the interleaved run — and collect the verdict sequence.
fn run_alone(
    policy: &str,
    merged: &[(bool, Stamped)],
    want_a: bool,
    session: &SessionId,
    principal: &PrincipalId,
) -> Vec<(Decision, Vec<String>)> {
    let clock = fake_clock();
    let engine = engine(policy, EngineConfig::default(), clock.clone());
    merged
        .iter()
        .filter(|(is_a, _)| *is_a == want_a)
        .filter_map(|(_, stamped)| feed(&engine, &clock, session, principal, stamped))
        .map(|v: Verdict| verdict_key(&v))
        .collect()
}

/// I-1: each session's verdict sequence is invariant under arbitrary
/// interleaving with another session's trace on the same engine.
#[test]
fn session_verdicts_are_interference_free_under_arbitrary_interleavings() {
    let config = Config::default()
        .tests(32)
        .name("i1_session_non_interference");
    let report = check(
        &config,
        ephyra::any::<InterleaveCase>(),
        |case: InterleaveCase| {
            let policy = POLICIES[case.policy % POLICIES.len()];
            let merged = interleave(&case.schedule, &case.trace_a, &case.trace_b);
            classify(case.distinct_principal, "distinct principals");
            classify(
                merged.iter().any(|(is_a, _)| !*is_a),
                "B events interleaved",
            );
            classify(
                merged.iter().any(|(_, s)| {
                    !s.spec.decision && s.spec.tool == pbt_support::Tool::ReadCustomerDb
                }),
                "history taint present",
            );

            let (session_a, session_b) = (session_id("sess-A"), session_id("sess-B"));
            let (principal_a, principal_b) = (
                principal_id("alice"),
                principal_id(if case.distinct_principal {
                    "bob"
                } else {
                    "alice"
                }),
            );

            // The interleaved run: ONE engine, both sessions, one shared clock.
            let clock = fake_clock();
            let engine = engine(policy, EngineConfig::default(), clock.clone());
            let (mut under_pi_a, mut under_pi_b) = (Vec::new(), Vec::new());
            for (is_a, stamped) in &merged {
                let (session, principal, sink) = if *is_a {
                    (&session_a, &principal_a, &mut under_pi_a)
                } else {
                    (&session_b, &principal_b, &mut under_pi_b)
                };
                if let Some(v) = feed(&engine, &clock, session, principal, stamped) {
                    sink.push(verdict_key(&v));
                }
            }

            // The isolated runs on fresh engines, same timestamps.
            let alone_a = run_alone(policy, &merged, true, &session_a, &principal_a);
            let alone_b = run_alone(policy, &merged, false, &session_b, &principal_b);
            assert_eq!(
                under_pi_a, alone_a,
                "session A's verdicts changed under the interleaving"
            );
            assert_eq!(
                under_pi_b, alone_b,
                "session B's verdicts changed under the interleaving"
            );
        },
    );
    report.assert_passed();
}

/// Every policy the I-1/I-2 suites draw from compiles against the
/// canonical schemas (a parse or validation failure here would surface as
/// an unrelated property failure, so it is checked up front).
#[test]
fn all_drawn_policies_compile() {
    for src in POLICIES {
        let bundle =
            CompiledBundle::compile(src, PolicyVersion::INITIAL, EnforcementMode::Monitor, true);
        assert!(bundle.is_ok(), "policy failed to compile: {bundle:?}");
    }
}
