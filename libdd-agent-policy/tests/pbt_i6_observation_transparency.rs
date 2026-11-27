// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Invariant I-6 — Observation Transparency (Ephyra PBT).
//!
//! The same random history is fed to three engines configured in the three
//! [`EnforcementMode`]s (Monitor / ToolError / Http403): at every step the
//! `decision`, `matched_policy_ids`, and `policy_version` must be
//! identical, and each `outcome` must be exactly the mode's mapping of that
//! shared decision.
//!
//! **Caller protocol.** The harness models the proxy shell: a ToolCall is
//! evaluated, and a ToolResult is recorded only if the call was forwarded
//! upstream. A `Permit` forwards in every mode, so the paired ToolResult is
//! recorded on all three engines. A `Forbid` forwards only in Monitor mode
//! — in the blocking modes the tool never ran, so no ToolResult exists to
//! record. To keep the *shared history* (the premise of the differential)
//! identical across the three engines, the harness withholds the result in
//! that case; the extra history a purely-monitored deployment would gather
//! is the enforcement effect itself, out of scope for the transparency
//! invariant.
//!
//! **No synthesized ToolResult.** After every decision step, each engine's
//! per-session history must hold exactly the model's expected count of
//! events (decision event, plus the caller-recorded result for permitted
//! calls) — a Forbid never appends a ToolResult on the engine's own
//! initiative. History lengths are also asserted equal across the three
//! engines after every step. The idle-TTL eviction every access performs
//! is modeled so the expected count stays exact even across eviction
//! boundaries.
//!
//! Run more cases with `EPHYRA_TESTS=<n>`; reproduce a failure with the
//! `EPHYRA_REPLAY=<seed>:<iteration>` line it prints.

// The shared helper module re-exports demo policies this binary does not
// use; silence that pre-existing unused-import lint for this target only.
#[allow(unused_imports)]
mod common;
mod pbt_support;

use std::time::Duration;

use ephyra::{Config, check, classify, gens};

use common::{fake_clock, tool_call, tool_result};
use pbt_support::{PERMISSIVE_POLICY, SESSIONS, TARGETS, dt_ms};

use libdd_agent_policy::engine::{
    Decision, EnforcementMode, EngineConfig, Outcome, PolicyEngine, Verdict,
};
use libdd_agent_policy::limits::SESSION_IDLE_TTL_MS;
use libdd_agent_policy::schema::{PrincipalId, ServerId, SessionId};

/// Max generated turns per sequence (well below the 512-event ring bound).
const MAX_TURNS: usize = 16;

/// The tool universe for the generated calls: the exfiltration-list tools,
/// the tainting read, the approval tool, the gated refund, and a benign
/// one. Permitted calls get a same-tool ToolResult (the caller protocol).
const TOOLS: [&str; 6] = [
    "send_email",
    "read_customer_db",
    "export_report",
    "refund_payment",
    "approve_action",
    "list_files",
];

/// The expected outcome for a decision under an enforcement mode — the
/// engine's mapping table, restated so the test is a real oracle.
fn expected_outcome(decision: Decision, mode: EnforcementMode) -> Outcome {
    match (decision, mode) {
        (Decision::Permit, _) => Outcome::Forward,
        (Decision::Forbid, EnforcementMode::Monitor) => Outcome::ForwardMonitored,
        (Decision::Forbid, EnforcementMode::ToolError) => Outcome::BlockWithToolError,
        (Decision::Forbid, EnforcementMode::Http403) => Outcome::BlockWithHttp403,
    }
}

#[test]
fn all_enforcement_modes_decide_identically_and_blockers_never_record_results() {
    // The targeted (mutation) phase is disabled: the cost is per-step
    // engine work and the random phase already covers every mode pair.
    let mut config = Config::default()
        .tests(8)
        .name("i6_observation_transparency")
        .seed(5_000_000_006);
    config.target.tests = 0;
    // One turn: advance the clock, call a tool, and (iff the call was
    // forwarded everywhere, i.e. permitted) observe its result.
    let turns = gens::vec((
        dt_ms(),
        gens::int(0usize..SESSIONS.len()),
        gens::int(0usize..TOOLS.len()),
        gens::int(0usize..TARGETS.len()),
        gens::bool(), // whether the tool produced a result at all
        gens::bool(), // output_approved on that result
    ))
    .len(1..=MAX_TURNS);
    let report = check(
        &config,
        turns,
        |seq: Vec<(u64, usize, usize, usize, bool, bool)>| {
            let clock = fake_clock();
            let modes = [
                EnforcementMode::Monitor,
                EnforcementMode::ToolError,
                EnforcementMode::Http403,
            ];
            let engines: Vec<PolicyEngine> = modes
                .iter()
                .map(|mode| {
                    PolicyEngine::new(
                        PERMISSIVE_POLICY,
                        EngineConfig {
                            enforcement_mode: *mode,
                            ..EngineConfig::default()
                        },
                        clock.clone(),
                    )
                    .expect("policy compiles")
                })
                .collect();
            let principal = PrincipalId::new("alice").expect("valid id");
            let actions = ServerId::new("actions-mcp").expect("valid id");
            let data = ServerId::new("internal-data-mcp").expect("valid id");
            let sessions: Vec<SessionId> = SESSIONS
                .iter()
                .map(|s| SessionId::new(*s).expect("valid id"))
                .collect();
            // History-count model: per session, the last access (for the
            // idle-TTL sweep) and the expected retained events.
            let mut last_active_ms = [None; SESSIONS.len()];
            let mut hist = [0usize; SESSIONS.len()];
            let mut now_ms: u64 = 0;

            for (turn, (dt, sess, tool, target, has_result, approved)) in seq.iter().enumerate() {
                clock.advance(Duration::from_millis(*dt));
                now_ms += dt;
                let session = &sessions[*sess];

                // Every engine access sweeps sessions idle beyond the TTL;
                // model it (eviction resets a session's history).
                for (x, last) in last_active_ms.iter_mut().enumerate() {
                    if let Some(t) = *last
                        && now_ms.saturating_sub(t) > SESSION_IDLE_TTL_MS
                    {
                        *last = None;
                        hist[x] = 0;
                    }
                }
                // The touched session exists afterwards (created if needed)
                // and holds one more event: the decision event.
                let expected_after_decide = hist[*sess] + 1;

                let verdicts: Vec<Verdict> = engines
                    .iter()
                    .map(|engine| {
                        engine
                            .evaluate(
                                session,
                                &principal,
                                &actions,
                                tool_call("actions-mcp", TOOLS[*tool], TARGETS[*target]),
                            )
                            .expect("evaluate")
                    })
                    .collect();
                classify(verdicts[0].decision == Decision::Forbid, "forbid");

                // Transparency: identical decision, matched rules, version.
                assert_eq!(
                    verdicts[1].decision, verdicts[0].decision,
                    "turn {turn}: tool_error engine decided {:?}, monitor {:?} for {} on session {}",
                    verdicts[1].decision, verdicts[0].decision, TOOLS[*tool], SESSIONS[*sess]
                );
                assert_eq!(
                    verdicts[2].decision, verdicts[0].decision,
                    "turn {turn}: http_403 engine decided {:?}, monitor {:?} for {} on session {}",
                    verdicts[2].decision, verdicts[0].decision, TOOLS[*tool], SESSIONS[*sess]
                );
                assert_eq!(
                    verdicts[1].matched_policy_ids, verdicts[0].matched_policy_ids,
                    "turn {turn}: matched policy ids differ between tool_error and monitor"
                );
                assert_eq!(
                    verdicts[2].matched_policy_ids, verdicts[0].matched_policy_ids,
                    "turn {turn}: matched policy ids differ between http_403 and monitor"
                );
                assert_eq!(
                    verdicts[1].policy_version, verdicts[0].policy_version,
                    "turn {turn}: policy version differs between tool_error and monitor"
                );

                // Outcome is exactly the mode's mapping of the shared
                // decision, and the mode is reported verbatim.
                for (engine_mode, verdict) in modes.iter().zip(&verdicts) {
                    assert_eq!(verdict.mode, *engine_mode, "turn {turn}: mode echoed wrong");
                    let expected = expected_outcome(verdict.decision, *engine_mode);
                    assert_eq!(
                        verdict.outcome, expected,
                        "turn {turn}: outcome for {:?} under {engine_mode}",
                        verdict.decision
                    );
                    assert_eq!(
                        verdict.outcome.forwards_upstream(),
                        expected.forwards_upstream(),
                        "turn {turn}: forwards_upstream disagrees with the mapping"
                    );
                }

                // Exactly the decision event was appended on every engine: a
                // Forbid in a blocking mode never also synthesizes a
                // ToolResult, and no mode records more or less than another.
                let after: Vec<Option<usize>> = engines
                    .iter()
                    .map(|engine| engine.history_len(session))
                    .collect();
                for (mode, len) in modes.iter().zip(&after) {
                    assert_eq!(
                        *len,
                        Some(expected_after_decide),
                        "turn {turn}: {mode} engine history is {len:?}, expected exactly \
                         {expected_after_decide} event(s) — a Forbid must never append a ToolResult"
                    );
                }
                assert_eq!(
                    after[1], after[0],
                    "turn {turn}: history length diverged between tool_error and monitor"
                );
                assert_eq!(
                    after[2], after[0],
                    "turn {turn}: history length diverged between http_403 and monitor"
                );
                hist[*sess] = expected_after_decide;
                last_active_ms[*sess] = Some(now_ms);

                // Caller protocol: record the ToolResult only where the
                // call forwarded everywhere (a Permit); a blocked tool
                // never ran.
                if verdicts[0].decision == Decision::Permit && *has_result {
                    for engine in &engines {
                        engine
                            .record(
                                session,
                                &principal,
                                &data,
                                tool_result(TOOLS[*tool], TARGETS[*target], *approved),
                            )
                            .expect("record");
                    }
                    hist[*sess] += 1;
                    let recorded: Vec<Option<usize>> = engines
                        .iter()
                        .map(|engine| engine.history_len(session))
                        .collect();
                    for (mode, len) in modes.iter().zip(&recorded) {
                        assert_eq!(
                            *len,
                            Some(hist[*sess]),
                            "turn {turn}: {mode} engine did not append exactly the \
                             recorded ToolResult event"
                        );
                    }
                    assert_eq!(
                        recorded[1], recorded[0],
                        "turn {turn}: history length diverged after recording the result"
                    );
                    assert_eq!(
                        recorded[2], recorded[0],
                        "turn {turn}: history length diverged after recording the result"
                    );
                }
            }
        },
    );
    report.assert_passed();
}
