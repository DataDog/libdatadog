// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Invariant I-5 — Reference-Model Differential Oracle (Ephyra PBT).
//!
//! A ~60-line pure-Rust model of the combined demo policy (scenario-1
//! exfiltration taint + scenario-2 approval binding, plus the scenario-3
//! hot-reload variants) is run in lockstep with the real `PolicyEngine` over
//! randomly generated command sequences, and the engine's verdict must
//! equal the model's verdict after every step.
//!
//! Model semantics (all verified against dogwood 1.1.0, see
//! `DOGWOOD_NOTES.md` and `src/interpreter/eval.rs` — `within` is
//! `delta >= 0 && delta <= window`, inclusive on both ends):
//!
//! * **Taint**: a session is tainted for `send_email` / `http_post` (and `export_report` under the
//!   restrictive variant) from the latest `read_customer_db` `ToolResult` until `now_secs -
//!   read_secs > 3600`.
//! * **Approval**: `refund_payment(target)` is permitted iff the latest approving
//!   (`output_approved: true`) `approve_action` `ToolResult` for exactly that `target_id` satisfies
//!   `now_secs - approve_secs <= 300`.
//! * **Hot reload**: swaps the exfiltration list; per-session temporal state survives (the engine
//!   replays each session's ring).
//! * **Session lifetime**: the engine's default 30-minute idle TTL would evict (and de-taint) every
//!   session before the 1h taint window's far edge is reachable, so this suite runs with the idle
//!   TTL disabled (`idle_ttl_ms: u64::MAX`); idle-TTL eviction is covered exactly by the I-7 suite
//!   instead. Sessions therefore live for the whole sequence, and 3 sessions are far below
//!   `MAX_SESSIONS`, so neither LRU nor TTL eviction ever fires here.
//!
//! Ephyra has no dedicated stateful/model-based API (checked `API.md`: only
//! `Trace`/`loops::causality` for failure *explanation*), so this is a
//! classic command-sequence property: generated
//! `(dt_ms, session, command)` steps replayed against engine + model, with
//! boundary probes mixed in so the exact window-edge semantics (delta ==
//! 300s / 3600s) are routine cases, not lucky cumulative sums.
//!
//! Sequences are capped at 32 steps, far below the default
//! `MAX_EVENTS_PER_SESSION` ring bound of 512, and at 3 sessions far below
//! `MAX_SESSIONS`; with the idle TTL disabled, no eviction mechanism can
//! fire, so the model never has to track one.
//!
//! Run more cases with `EPHYRA_TESTS=<n>` (e.g. 1000); reproduce a failure
//! with the `EPHYRA_REPLAY=<seed>:<iteration>` line it prints.

// The shared helper module re-exports demo policies this binary does not
// use; silence that pre-existing unused-import lint for this target only.
#[allow(unused_imports)]
mod common;
mod pbt_support;

use std::collections::HashMap;
use std::ops::ControlFlow;
use std::time::Duration;

use ephyra::{Config, GenExt, Source, check};

use common::{fake_clock, tool_call, tool_result};
use pbt_support::{PERMISSIVE_POLICY, RESTRICTIVE_POLICY, SESSIONS, TARGETS};

use libdd_agent_policy::engine::{Decision, EngineConfig, PolicyEngine};
use libdd_agent_policy::schema::{PrincipalId, ServerId, SessionId};

/// Max generated steps per sequence (see module docs for why 32).
const MAX_STEPS: usize = 32;
/// The 1h taint window, in seconds (dogwood `within 1h`).
const TAINT_WINDOW_SECS: u64 = 3600;
/// The 5m approval window, in seconds (dogwood `within 5m`).
const APPROVAL_WINDOW_SECS: u64 = 300;

/// One generated command.
#[derive(Clone, Debug, PartialEq)]
enum Cmd {
    /// A `read_customer_db` ToolResult lands in the session (history).
    ReadDb,
    /// An `approve_action` ToolResult for `TARGETS[target]` lands.
    Approve { target: usize, approved: bool },
    /// A `send_email` ToolCall is decided.
    SendEmail,
    /// An `export_report` ToolCall is decided.
    ExportReport,
    /// A `refund_payment` ToolCall on `TARGETS[target]` is decided.
    Refund { target: usize },
    /// Hot-reload to the permissive (`false`) or restrictive (`true`)
    /// policy variant.
    HotReload { restrictive: bool },
}

/// The pure-Rust reference model of the demo policy (invariant I-5).
#[derive(Default)]
struct Model {
    /// `true` once the engine hot-reloaded to the restrictive variant.
    restrictive: bool,
    /// Per-session state; absent = evicted (mirrors the engine's store).
    sessions: HashMap<usize, ModelSession>,
}

#[derive(Default)]
struct ModelSession {
    /// Latest `read_customer_db` result, in engine milliseconds.
    last_read_ms: Option<u64>,
    /// Latest *approving* (`output_approved: true`) result per target, in
    /// engine milliseconds.
    approvals: [Option<u64>; TARGETS.len()],
}

impl Model {
    /// The engine creates a session entry on its first access (the idle TTL
    /// is disabled for this suite, so entries are never swept).
    fn access(&mut self, sess: usize) {
        self.sessions.entry(sess).or_default();
    }

    /// The model's taint oracle: the latest read is within the 1h window
    /// (inclusive), compared in whole seconds like the engine.
    fn tainted(&self, sess: usize, now_ms: u64) -> bool {
        self.sessions
            .get(&sess)
            .and_then(|s| s.last_read_ms)
            .is_some_and(|read_ms| now_ms / 1000 - read_ms / 1000 <= TAINT_WINDOW_SECS)
    }

    /// The model's approval oracle: a recent approving result bound to
    /// exactly this target (inclusive 5m window, whole seconds).
    fn approved(&self, sess: usize, target: usize, now_ms: u64) -> bool {
        self.sessions
            .get(&sess)
            .and_then(|s| s.approvals[target])
            .is_some_and(|ap_ms| now_ms / 1000 - ap_ms / 1000 <= APPROVAL_WINDOW_SECS)
    }

    /// The model's verdict for a `ToolCall` of `tool` on `TARGETS[target]`.
    fn decide(&self, sess: usize, tool: &str, target: usize, now_ms: u64) -> Decision {
        match tool {
            "send_email" => {
                if self.tainted(sess, now_ms) {
                    Decision::Forbid
                } else {
                    Decision::Permit
                }
            }
            "export_report" => {
                if self.restrictive && self.tainted(sess, now_ms) {
                    Decision::Forbid
                } else {
                    Decision::Permit
                }
            }
            "refund_payment" => {
                if self.approved(sess, target, now_ms) {
                    Decision::Permit
                } else {
                    Decision::Forbid
                }
            }
            // Not on any rule list: the blanket permit applies.
            _ => Decision::Permit,
        }
    }
}

/// The command generator: weighted so taint/approval setup and the gated
/// decisions each get real coverage; hot reloads are rare (each one pays a
/// full policy re-compile plus per-session re-lower).
fn cmd(g: &mut Source) -> Cmd {
    match g.int(0usize..=99) {
        0..=21 => Cmd::ReadDb,
        22..=43 => Cmd::Approve {
            target: g.index(TARGETS.len()),
            approved: g.bool(),
        },
        44..=65 => Cmd::SendEmail,
        66..=76 => Cmd::ExportReport,
        77..=93 => Cmd::Refund {
            target: g.index(TARGETS.len()),
        },
        // Hot reloads are the most expensive command (a full policy
        // re-compile plus per-session re-lower), so they are rare; the
        // boundary-biased deltas still take the reload replay through
        // every interesting state.
        _ => Cmd::HotReload {
            restrictive: g.bool(),
        },
    }
}

/// One generated step: the clock advance, the session, and the command.
type Step = (u64, usize, Cmd);

/// Deltas that probe the temporal-window edges exactly (dogwood `within`
/// is inclusive on both ends: `delta >= 0 && delta <= window`, in whole
/// seconds — see `DOGWOOD_NOTES.md`). The `..._001`-ms edges usually
/// still floor to the exact window edge in seconds; the whole-second
/// `301_000` / `3_601_000` edges land strictly past it.
const BOUNDARY_DTS: [u64; 10] = [
    299_999, 300_000, 300_001, 301_000, // 5m approval window, around the edge
    3_599_999, 3_600_000, 3_600_001, 3_601_000, // 1h taint window
    1_800_000, 1_800_001, // long-jump variety (the idle TTL is disabled here)
];

/// A random step: boundary-biased clock advance, random session, weighted
/// command (hot reloads are rare — each pays a full policy re-compile plus
/// per-session re-lower).
fn random_step(g: &mut Source) -> Step {
    let dt = if g.bool_with(0.6) {
        *g.pick(&BOUNDARY_DTS)
    } else {
        g.int(0..=7_200_000)
    };
    (dt, g.index(SESSIONS.len()), cmd(g))
}

/// The sequence generator. Mostly random steps, but a third of the runs
/// insert a **boundary probe**: a setup command, an exact window-edge
/// clock advance (carrying a noise command on a *different* session, so
/// the probed session's delta is exactly the edge), and the gated
/// decision. Cumulative random sums almost never land on a 1-second-wide
/// window edge; probes make the exact-boundary semantics a routine case
/// instead of a lucky one.
fn sequence(g: &mut Source) -> Vec<Step> {
    let len = g.int(1..=MAX_STEPS);
    let mut steps: Vec<Step> = Vec::new();
    while steps.len() < len {
        if steps.len() + 3 <= len && g.bool_with(0.35) {
            let sess = g.index(SESSIONS.len());
            let other = (sess + 1) % SESSIONS.len();
            let target = g.index(TARGETS.len());
            let dt = *g.pick(&BOUNDARY_DTS);
            // Taint gate (ReadDb then SendEmail) or approval gate
            // (Approve then Refund) on the probed session.
            if g.bool() {
                steps.push((0, sess, Cmd::ReadDb));
                steps.push((dt, other, Cmd::ReadDb));
                steps.push((0, sess, Cmd::SendEmail));
            } else {
                steps.push((
                    0,
                    sess,
                    Cmd::Approve {
                        target,
                        approved: true,
                    },
                ));
                steps.push((
                    dt,
                    other,
                    Cmd::Approve {
                        target,
                        approved: true,
                    },
                ));
                steps.push((0, sess, Cmd::Refund { target }));
            }
        } else {
            steps.push(random_step(g));
        }
    }
    steps
}

/// Shrink a sequence by dropping steps (right-to-left first, so failures
/// minimize toward their earliest cause).
// The `&Vec` parameter is what `with_shrink`'s trait bound demands
// (`Fn(&G::Value, ...)` with `G::Value = Vec<Step>`); a slice would not
// satisfy it.
#[allow(clippy::ptr_arg)]
fn shrink_sequence(
    steps: &Vec<Step>,
    visit: &mut dyn FnMut(Vec<Step>) -> ControlFlow<()>,
) -> ControlFlow<()> {
    for i in (0..steps.len()).rev() {
        if steps.len() <= 1 {
            break;
        }
        let mut smaller = steps.clone();
        smaller.remove(i);
        visit(smaller)?;
    }
    ControlFlow::Continue(())
}

#[test]
fn engine_verdicts_match_the_reference_model_at_every_step() {
    // The targeted (mutation) phase is disabled: this property's cost is
    // per-step engine work, not coverage discovery, and the boundary probes
    // already reach every window edge deterministically.
    let mut config = Config::default()
        .tests(12)
        .name("i5_reference_oracle")
        .seed(5_000_000_005);
    config.target.tests = 0;
    let sequences = sequence.with_shrink(shrink_sequence);
    let report = check(&config, sequences, |seq: Vec<(u64, usize, Cmd)>| {
        let clock = fake_clock();
        // Idle TTL disabled: the 1h taint window's far edge must be
        // reachable (the default 30-minute TTL would evict the session
        // first). TTL eviction is I-7's coverage.
        let engine = PolicyEngine::new(
            PERMISSIVE_POLICY,
            EngineConfig {
                idle_ttl_ms: u64::MAX,
                ..EngineConfig::default()
            },
            clock.clone(),
        )
        .expect("permissive variant compiles");
        let principal = PrincipalId::new("alice").expect("valid id");
        let actions = ServerId::new("actions-mcp").expect("valid id");
        let data = ServerId::new("internal-data-mcp").expect("valid id");
        let sessions: Vec<SessionId> = SESSIONS
            .iter()
            .map(|s| SessionId::new(*s).expect("valid id"))
            .collect();
        let mut model = Model::default();
        let mut now_ms: u64 = 0;

        for (step, (dt, sess, command)) in seq.iter().enumerate() {
            clock.advance(Duration::from_millis(*dt));
            now_ms += dt;
            let session = &sessions[*sess];
            match command {
                Cmd::ReadDb => {
                    engine
                        .record(
                            session,
                            &principal,
                            &data,
                            tool_result("read_customer_db", "", false),
                        )
                        .expect("record read_customer_db");
                    model.access(*sess);
                    model
                        .sessions
                        .get_mut(sess)
                        .expect("just touched")
                        .last_read_ms = Some(now_ms);
                }
                Cmd::Approve { target, approved } => {
                    engine
                        .record(
                            session,
                            &principal,
                            &data,
                            tool_result("approve_action", TARGETS[*target], *approved),
                        )
                        .expect("record approve_action");
                    model.access(*sess);
                    if *approved {
                        let entry = model.sessions.get_mut(sess).expect("just touched");
                        entry.approvals[*target] = Some(now_ms);
                    }
                }
                Cmd::SendEmail => {
                    let v = engine
                        .evaluate(
                            session,
                            &principal,
                            &actions,
                            tool_call("actions-mcp", "send_email", ""),
                        )
                        .expect("evaluate send_email");
                    // The engine creates the session entry (if new) before
                    // deciding; mirror that, then ask the oracle.
                    model.access(*sess);
                    let expected = model.decide(*sess, "send_email", 0, now_ms);
                    assert_eq!(
                        v.decision, expected,
                        "step {step} ({command:?} on session {} at t={now_ms}ms): engine {:?} vs model {:?}",
                        SESSIONS[*sess], v.decision, expected
                    );
                }
                Cmd::ExportReport => {
                    let v = engine
                        .evaluate(
                            session,
                            &principal,
                            &actions,
                            tool_call("actions-mcp", "export_report", ""),
                        )
                        .expect("evaluate export_report");
                    model.access(*sess);
                    let expected = model.decide(*sess, "export_report", 0, now_ms);
                    assert_eq!(
                        v.decision, expected,
                        "step {step} ({command:?} on session {} at t={now_ms}ms): engine {:?} vs model {:?}",
                        SESSIONS[*sess], v.decision, expected
                    );
                }
                Cmd::Refund { target } => {
                    let v = engine
                        .evaluate(
                            session,
                            &principal,
                            &actions,
                            tool_call("actions-mcp", "refund_payment", TARGETS[*target]),
                        )
                        .expect("evaluate refund_payment");
                    model.access(*sess);
                    let expected = model.decide(*sess, "refund_payment", *target, now_ms);
                    assert_eq!(
                        v.decision, expected,
                        "step {step} ({command:?} on session {} at t={now_ms}ms): engine {:?} vs model {:?}",
                        SESSIONS[*sess], v.decision, expected
                    );
                }
                Cmd::HotReload { restrictive } => {
                    let src = if *restrictive {
                        RESTRICTIVE_POLICY
                    } else {
                        PERMISSIVE_POLICY
                    };
                    engine.reload_policy(src).expect("variant compiles");
                    // A reload touches no session: no sweep, no touch.
                    model.restrictive = *restrictive;
                }
            }
            // The eviction model is exact: the engine's session store and
            // the model must agree after every step.
            assert_eq!(
                engine.session_count(),
                model.sessions.len(),
                "step {step} ({command:?}): session store diverged from the model"
            );
        }
    });
    report.assert_passed();
}
