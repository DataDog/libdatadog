// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Shared support for the property-based test files of both PBT phases:
//!
//! * the T4 suites (design-doc invariants I-1, I-2, I-4, section 8.2): an
//!   event-spec model over a small tool/target alphabet, a deterministic
//!   timestamp layout derived strictly from per-event millisecond deltas
//!   (zero-delta bursts included), the extra temporal policies beyond the
//!   demo set, and engine-driving helpers;
//! * the T5 suites (invariants I-5, I-6, I-7): the differential-Oracle
//!   policy variants (a single policy combining the trifecta exfiltration
//!   rule and the approval-bound refund rule, in a permissive and a
//!   restrictive hot-reload variant), the small identifier universes the
//!   generators draw from, and a clock-delta generator biased toward the
//!   temporal-window and idle-TTL boundaries.
//!
//! Timestamp model: every generated event carries its own `dt_ms`; a
//! layout walk accumulates those deltas in feeding order, so each event
//! keeps the *same intrinsic timestamp* in every run (interleaved or
//! isolated, before or after a reload) and global time never runs
//! backwards. Dogwood 1.1.0 event timestamps are integer Unix *seconds*
//! and the engine truncates the injected millisecond clock
//! (`PolicyEngine::clock_now_secs`), so sub-second deltas become
//! zero-delta bursts at Dogwood's granularity (see `DOGWOOD_NOTES.md`,
//! "Timestamps and time").

#![allow(dead_code)]

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ephyra::{Arbitrary, BoxGen, GenExt, gens};

use libdd_agent_policy::demo_policies;
use libdd_agent_policy::engine::{Decision, EngineConfig, FakeClock, PolicyEngine, Verdict};
use libdd_agent_policy::schema::{AgentEvent, PrincipalId, ServerId, SessionId};

/// The demo scenario policies, re-exported for the window tables.
pub use demo_policies::{APPROVAL, EXPORT_REPORT_PERMISSIVE, EXPORT_REPORT_RESTRICTIVE, TRIFECTA};

/// Millisecond delta from the previous event (I-1 traces, I-4 bursts):
/// weighted toward zero (zero-delta bursts) and sub-second gaps, capped at
/// 60 s so a whole trace stays well inside the 30-minute idle TTL.
pub fn dt_bursty() -> BoxGen<u64> {
    gens::frequency(vec![
        (3, gens::constant(0u64).boxed()),
        (3, gens::int(1u64..=2_000).boxed()),
        (2, gens::int(2_001u64..=30_000).boxed()),
        (1, gens::int(30_001u64..=60_000).boxed()),
    ])
    .boxed()
}

/// Millisecond delta for the I-2 history/query: wide enough to expire the
/// 30 s and 5 m windows across a reload (up to 10 minutes per event; a
/// single gap never reaches the 30-minute idle TTL).
pub fn dt_wide() -> BoxGen<u64> {
    gens::frequency(vec![
        (1, gens::constant(0u64).boxed()),
        (1, gens::int(1u64..=2_000).boxed()),
        (1, gens::int(2_001u64..=60_000).boxed()),
        (1, gens::int(60_001u64..=600_000).boxed()),
    ])
    .boxed()
}

/// The small tool alphabet the traces draw from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Arbitrary)]
pub enum Tool {
    /// `read_customer_db` (the trifecta taint).
    ReadCustomerDb,
    /// `approve_action` (the refund prerequisite).
    ApproveAction,
    /// `send_email` (outbound communication).
    SendEmail,
    /// `refund_payment` (the approval-bound call).
    RefundPayment,
    /// `export_report` (the hot-reload exfiltration addition).
    ExportReport,
    /// `http_post` (outbound communication).
    HttpPost,
}

impl Tool {
    /// The canonical tool name.
    pub fn as_str(self) -> &'static str {
        match self {
            Tool::ReadCustomerDb => "read_customer_db",
            Tool::ApproveAction => "approve_action",
            Tool::SendEmail => "send_email",
            Tool::RefundPayment => "refund_payment",
            Tool::ExportReport => "export_report",
            Tool::HttpPost => "http_post",
        }
    }
}

/// The target ids the traces act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Arbitrary)]
pub enum Target {
    /// `ORD-1`.
    Ord1,
    /// `ORD-2`.
    Ord2,
    /// `ORD-3`.
    Ord3,
}

impl Target {
    /// The canonical target id.
    pub fn as_str(self) -> &'static str {
        match self {
            Target::Ord1 => "ORD-1",
            Target::Ord2 => "ORD-2",
            Target::Ord3 => "ORD-3",
        }
    }
}

/// One generated agent event over the alphabet: which tool, decision
/// (`ToolCall`) vs history (`ToolResult`) kind, target id, approval flag,
/// and the event's own millisecond delta from the previous event.
#[derive(Debug, Clone, Arbitrary)]
pub struct EventSpec {
    /// The tool being called / that produced the result.
    pub tool: Tool,
    /// `true` = decision event (`ToolCall`), `false` = history event
    /// (`ToolResult`).
    #[ephyra(gen = gens::bool_with(0.6))]
    pub decision: bool,
    /// The target object id the event acts on.
    pub target: Target,
    /// `ToolResult::output_approved` (history events only).
    pub approved: bool,
    /// This event's own millisecond delta from the previous event.
    #[ephyra(gen = dt_bursty())]
    pub dt_ms: u64,
}

impl EventSpec {
    /// The typed [`AgentEvent`] this spec maps to (decision specs become
    /// `ToolCall`s, history specs become `ToolResult`s).
    pub fn to_agent_event(&self) -> AgentEvent {
        if self.decision {
            AgentEvent::ToolCall {
                source: "mcp".into(),
                mcp_server: "actions-mcp".into(),
                tool_name: self.tool.as_str().into(),
                arguments_json: format!("{{\"target_id\": \"{}\"}}", self.target.as_str()),
                target_id: self.target.as_str().into(),
                recipient: String::new(),
            }
        } else {
            AgentEvent::ToolResult {
                source: "mcp".into(),
                mcp_server: "internal-data-mcp".into(),
                tool_name: self.tool.as_str().into(),
                is_error: false,
                contains_pii: false,
                output_text: String::new(),
                target_id: self.target.as_str().into(),
                output_approved: self.approved,
            }
        }
    }

    /// A decision (`ToolCall`) event for `tool`/`target`.
    pub fn decision_call(tool: Tool, target: Target) -> Self {
        Self {
            tool,
            decision: true,
            target,
            approved: false,
            dt_ms: 0,
        }
    }

    /// A history (`ToolResult`) event for `tool`/`target`.
    pub fn history_result(tool: Tool, target: Target, approved: bool) -> Self {
        Self {
            tool,
            decision: false,
            target,
            approved,
            dt_ms: 0,
        }
    }
}

/// An event plus its intrinsic timestamp: absolute milliseconds since the
/// Unix epoch, assigned once by a layout walk and kept in every run.
#[derive(Debug, Clone)]
pub struct Stamped {
    /// The event.
    pub spec: EventSpec,
    /// Absolute milliseconds since the Unix epoch.
    pub at_ms: u64,
}

impl Stamped {
    /// The event's timestamp on the injected clock.
    pub fn at(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(self.at_ms)
    }
}

/// Interleave traces `a` and `b` per the bool schedule `pi` (`true` = take
/// the next event of A; an exhausted side defers to the other), stamping
/// each event by accumulating its own `dt_ms` in merged order.
///
/// The result is globally non-decreasing in time (so every event keeps its
/// own timestamp under the monotonic [`FakeClock`]), preserves each
/// trace's internal order, and keeps zero-delta bursts.
pub fn interleave(pi: &[bool], a: &[EventSpec], b: &[EventSpec]) -> Vec<(bool, Stamped)> {
    let total = a.len() + b.len();
    let mut merged = Vec::with_capacity(total);
    let (mut ia, mut ib, mut at_ms) = (0usize, 0usize, 0u64);
    for step in 0..total {
        let prefer_a = pi.get(step).copied().unwrap_or(false);
        let take_a = match (ia < a.len(), ib < b.len()) {
            (true, true) => prefer_a,
            (true, false) => true,
            (false, _) => false,
        };
        let (is_a, spec) = if take_a {
            let spec = a[ia].clone();
            ia += 1;
            (true, spec)
        } else {
            let spec = b[ib].clone();
            ib += 1;
            (false, spec)
        };
        at_ms = at_ms.saturating_add(spec.dt_ms);
        merged.push((is_a, Stamped { spec, at_ms }));
    }
    merged
}

/// Stamp a single trace sequentially, accumulating each event's own dt.
pub fn stamp_trace(trace: &[EventSpec]) -> Vec<Stamped> {
    let mut at_ms = 0u64;
    trace
        .iter()
        .map(|spec| {
            at_ms = at_ms.saturating_add(spec.dt_ms);
            Stamped {
                spec: spec.clone(),
                at_ms,
            }
        })
        .collect()
}

/// A fresh fake clock frozen at the Unix epoch.
pub fn fake_clock() -> Arc<FakeClock> {
    Arc::new(FakeClock::new(UNIX_EPOCH))
}

/// An engine over `policy` with `config` and a deterministic clock.
///
/// Panics (failing the property) if the policy does not compile: every
/// policy in [`POLICIES`] is pre-validated by `all_drawn_policies_compile`
/// in `pbt_i1_non_interference.rs`.
pub fn engine(policy: &str, config: EngineConfig, clock: Arc<FakeClock>) -> PolicyEngine {
    PolicyEngine::new(policy, config, clock).expect("policy compiles against the canonical schemas")
}

/// Feed one stamped event on its own timestamp: set the clock (forward
/// only), then `evaluate` (decision kinds) or `record` (history kinds).
/// Returns the verdict for decision events.
pub fn feed(
    engine: &PolicyEngine,
    clock: &FakeClock,
    session: &SessionId,
    principal: &PrincipalId,
    stamped: &Stamped,
) -> Option<Verdict> {
    clock.set(stamped.at());
    let event = stamped.spec.to_agent_event();
    if event.is_decision() {
        let server = ServerId::new("actions-mcp").expect("valid id");
        Some(
            engine
                .evaluate(session, principal, &server, event)
                .expect("decision event evaluates"),
        )
    } else {
        let server = ServerId::new("internal-data-mcp").expect("valid id");
        engine
            .record(session, principal, &server, event)
            .expect("history event records");
        None
    }
}

/// The observable half of a verdict compared across runs: the decision and
/// the matched Dogwood policy ids. Latency is run-specific and the bundle
/// version differs between a reloaded engine and a fresh one by design.
pub fn verdict_key(v: &Verdict) -> (Decision, Vec<String>) {
    (v.decision, v.matched_policy_ids.clone())
}

/// A validated session id.
pub fn session_id(name: &str) -> SessionId {
    SessionId::new(name).expect("valid id")
}

/// A validated principal id.
pub fn principal_id(name: &str) -> PrincipalId {
    PrincipalId::new(name).expect("valid id")
}

/// Trivial policy: everything permitted.
pub const PERMIT_ALL: &str = "permit (principal, action, resource);";

/// Trivial policy: everything forbidden.
pub const DENY_ALL: &str = "forbid (principal, action, resource);";

/// Extra temporal policy: forbid `send_email` for **1 s** after a
/// `read_customer_db` tool result (the demo trifecta shape with a tight
/// window).
pub const WINDOW_1S: &str = r#"
permit (principal, action, resource);

forbid (
    principal,
    action == Agent::Action::"ToolCall",
    resource
)
when {
    context.input.tool_name == "send_email"
}
when temporal {
    formerly within 1s Agent::Action::"ToolResult"::response{
        input.tool_name: "read_customer_db"
    }
};
"#;

/// Extra temporal policy: forbid `send_email` for **30 s** after a
/// `read_customer_db` tool result.
pub const WINDOW_30S: &str = r#"
permit (principal, action, resource);

forbid (
    principal,
    action == Agent::Action::"ToolCall",
    resource
)
when {
    context.input.tool_name == "send_email"
}
when temporal {
    formerly within 30s Agent::Action::"ToolResult"::response{
        input.tool_name: "read_customer_db"
    }
};
"#;

/// Extra temporal policy: forbid `send_email` for **5 m** after a
/// `read_customer_db` tool result.
pub const WINDOW_5M: &str = r#"
permit (principal, action, resource);

forbid (
    principal,
    action == Agent::Action::"ToolCall",
    resource
)
when {
    context.input.tool_name == "send_email"
}
when temporal {
    formerly within 5m Agent::Action::"ToolResult"::response{
        input.tool_name: "read_customer_db"
    }
};
"#;

/// Extra temporal policy: `refund_payment` needs a target-bound approval
/// within **30 s** (the demo approval scenario with a tighter window).
pub const REQUIRE_APPROVAL_30S: &str = r#"
permit (principal, action, resource);

forbid (
    principal,
    action == Agent::Action::"ToolCall",
    resource
)
when {
    context.input.tool_name == "refund_payment"
}
unless temporal {
    formerly within 30s Agent::Action::"ToolResult"::response{
        input.tool_name: "approve_action",
        input.target_id: context.input.target_id,
        output.output_approved: true
    }
};
"#;

/// Every policy the I-1 / I-2 suites draw from (all validated against the
/// canonical schemas by `all_drawn_policies_compile`).
pub const POLICIES: &[&str] = &[
    PERMIT_ALL,
    DENY_ALL,
    TRIFECTA,
    APPROVAL,
    EXPORT_REPORT_PERMISSIVE,
    EXPORT_REPORT_RESTRICTIVE,
    WINDOW_1S,
    WINDOW_30S,
    WINDOW_5M,
    REQUIRE_APPROVAL_30S,
];

// ---------------------------------------------------------------------------
// Items shared by the T5 suites (I-5, I-6, I-7), merged in from that phase
// branch. All names are disjoint from the T4 items above; both phases keep
// them in one module so each test binary links the subset it uses (the
// `#![allow(dead_code)]` above covers partial use per binary).
// ---------------------------------------------------------------------------

/// Session ids the stateful generators draw from (kept far below
/// `MAX_SESSIONS` so LRU eviction is not a factor for I-5/I-6; I-7 models
/// it explicitly).
pub const SESSIONS: [&str; 3] = ["s1", "s2", "s3"];

/// Target object ids the approval/refund generators draw from.
pub const TARGETS: [&str; 3] = ["t1", "t2", "t3"];

/// The combined demo policy, permissive variant: the design-doc scenario-1
/// exfiltration list (`send_email`, `http_post` — without `export_report`)
/// plus the scenario-2 approval-bound refund rule. Used as the initial
/// policy for the differential Oracle (I-5) and the transparency suite
/// (I-6).
pub const PERMISSIVE_POLICY: &str = r#"
permit (principal, action, resource);

// Scenario 1: block outbound communication once the session read customer
// data (per-principal, within the 1h taint window).
forbid (
    principal,
    action == Agent::Action::"ToolCall",
    resource
)
when {
    context.input.tool_name == "send_email"
    || context.input.tool_name == "http_post"
}
when temporal {
    formerly within 1h Agent::Action::"ToolResult"::response{
        input.tool_name: "read_customer_db"
    }
};

// Scenario 2: a refund needs a recent, target-bound approval.
forbid (
    principal,
    action == Agent::Action::"ToolCall",
    resource
)
when {
    context.input.tool_name == "refund_payment"
}
unless temporal {
    formerly within 5m Agent::Action::"ToolResult"::response{
        input.tool_name: "approve_action",
        input.target_id: context.input.target_id,
        output.output_approved: true
    }
};
"#;

/// The combined demo policy, restrictive variant: identical to
/// [`PERMISSIVE_POLICY`] except `export_report` joins the exfiltration list
/// (the design-doc scenario-3 hot reload).
pub const RESTRICTIVE_POLICY: &str = r#"
permit (principal, action, resource);

forbid (
    principal,
    action == Agent::Action::"ToolCall",
    resource
)
when {
    context.input.tool_name == "send_email"
    || context.input.tool_name == "http_post"
    || context.input.tool_name == "export_report"
}
when temporal {
    formerly within 1h Agent::Action::"ToolResult"::response{
        input.tool_name: "read_customer_db"
    }
};

forbid (
    principal,
    action == Agent::Action::"ToolCall",
    resource
)
when {
    context.input.tool_name == "refund_payment"
}
unless temporal {
    formerly within 5m Agent::Action::"ToolResult"::response{
        input.tool_name: "approve_action",
        input.target_id: context.input.target_id,
        output.output_approved: true
    }
};
"#;

/// A clock-advance delta in milliseconds: a mix of uniform values up to two
/// hours and the exact boundaries of the temporal windows under test —
/// 5m ± 1ms (approval), 1h ± 1ms (taint), 30min ± 1ms (the default
/// `SESSION_IDLE_TTL_MS`) — so window-expiry and idle-eviction edges are
/// exercised, not just averaged over.
pub fn dt_ms() -> BoxGen<u64> {
    gens::frequency(vec![
        (4, gens::int(0u64..=7_200_000).boxed()),
        (
            6,
            gens::pick_from(vec![
                0, 1, 2, 299_999, 300_000, 300_001, 1_799_999, 1_800_000, 1_800_001, 3_599_999,
                3_600_000, 3_600_001, 7_200_000,
            ])
            .boxed(),
        ),
    ])
    .boxed()
}
