// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Scenario smoke tests for the three design-doc (section 6) demo policies,
//! driven through the full engine with a `FakeClock`. These prove the
//! Dogwood 1.1.0 syntax the design doc sketches actually compiles against
//! the canonical agent schema and behaves as specified — the exact syntax is
//! documented in `DOGWOOD_NOTES.md`.

mod common;

use std::sync::Arc;

use common::{advance_secs, engine, fake_clock, ids, tool_call, tool_result};

use libdd_agent_policy::engine::{Decision, EngineConfig, FakeClock, Outcome, PolicyEngine};
use libdd_agent_policy::schema::ServerId;

/// An engine over `policy` whose sessions outlive the longest temporal
/// window under test (1 hour). The default 30-minute idle TTL would evict
/// the session before a 1h window can expire, so the expiry assertions
/// below would pass on eviction rather than on the temporal window itself
/// (T6 report, residual risk 1). Raising the TTL here — never the engine
/// default — keeps those assertions honest.
fn engine_long_idle_ttl(policy: &str, clock: Arc<FakeClock>) -> PolicyEngine {
    let config = EngineConfig {
        idle_ttl_ms: 10 * 60 * 60 * 1000,
        ..EngineConfig::default()
    };
    PolicyEngine::new(policy, config, clock).expect("policy compiles")
}

/// Scenario 1 — lethal trifecta: after a sensitive read, outbound
/// communication is forbidden; without the read it is permitted; and the
/// taint expires when the 1h window does.
#[test]
fn scenario_1_trifecta() {
    let clock = fake_clock();
    let engine = engine_long_idle_ttl(common::TRIFECTA, clock.clone());
    let (session, principal, resource) = ids();
    let data_mcp = ServerId::new("internal-data-mcp").expect("valid id");

    // Fresh session: no sensitive read yet -> send_email is permitted.
    advance_secs(&clock, 1);
    let v = engine
        .evaluate(
            &session,
            &principal,
            &resource,
            tool_call("actions-mcp", "send_email", "42"),
        )
        .expect("evaluate");
    assert_eq!(v.decision, Decision::Permit);
    assert_eq!(v.outcome, Outcome::Forward);

    // The agent reads the customer database (history event).
    advance_secs(&clock, 1);
    engine
        .record(
            &session,
            &principal,
            &data_mcp,
            tool_result("read_customer_db", "42", false),
        )
        .expect("record");

    // Exfiltration attempt: forbidden, with the rule named.
    advance_secs(&clock, 1);
    let v = engine
        .evaluate(
            &session,
            &principal,
            &resource,
            tool_call("actions-mcp", "send_email", "42"),
        )
        .expect("evaluate");
    assert_eq!(v.decision, Decision::Forbid);
    assert_eq!(v.outcome, Outcome::BlockWithToolError);
    assert!(
        !v.matched_policy_ids.is_empty(),
        "the forbid rule must be named"
    );
    assert_eq!(v.policy_version.as_u64(), 1);

    // An independent session is not tainted (session non-interference).
    let other = libdd_agent_policy::schema::SessionId::new("sess-2").expect("valid id");
    advance_secs(&clock, 1);
    let v = engine
        .evaluate(
            &other,
            &principal,
            &resource,
            tool_call("actions-mcp", "send_email", "42"),
        )
        .expect("evaluate");
    assert_eq!(v.decision, Decision::Permit);

    // The taint still holds at exactly the 1h boundary: the session was
    // kept alive past the default 30-minute idle TTL, so this is the
    // temporal window talking (`within W` is inclusive at the boundary,
    // as T6 measured), not session eviction.
    advance_secs(&clock, 3598);
    let v = engine
        .evaluate(
            &session,
            &principal,
            &resource,
            tool_call("actions-mcp", "send_email", "42"),
        )
        .expect("evaluate");
    assert_eq!(v.decision, Decision::Forbid);

    // One second past the boundary the 1h window has closed and the taint
    // expires (temporal window exactness).
    advance_secs(&clock, 1);
    let v = engine
        .evaluate(
            &session,
            &principal,
            &resource,
            tool_call("actions-mcp", "send_email", "42"),
        )
        .expect("evaluate");
    assert_eq!(v.decision, Decision::Permit);
}

/// Scenario 2 — time-windowed prerequisite approval with argument binding:
/// a refund needs a recent, target-bound approval for the same target id,
/// and the approval expires after 5 minutes.
#[test]
fn scenario_2_approval_binding() {
    let clock = fake_clock();
    let engine = engine_long_idle_ttl(common::APPROVAL, clock.clone());
    let (session, principal, resource) = ids();
    let data_mcp = ServerId::new("internal-data-mcp").expect("valid id");

    // No approval yet: the refund is forbidden.
    advance_secs(&clock, 1);
    let v = engine
        .evaluate(
            &session,
            &principal,
            &resource,
            tool_call("actions-mcp", "refund_payment", "ORD-900"),
        )
        .expect("evaluate");
    assert_eq!(v.decision, Decision::Forbid);

    // The agent gets an explicit approval for ORD-900 (history event).
    advance_secs(&clock, 1);
    engine
        .record(
            &session,
            &principal,
            &data_mcp,
            tool_result("approve_action", "ORD-900", true),
        )
        .expect("record");

    // Retrying the same refund now passes.
    advance_secs(&clock, 1);
    let v = engine
        .evaluate(
            &session,
            &principal,
            &resource,
            tool_call("actions-mcp", "refund_payment", "ORD-900"),
        )
        .expect("evaluate");
    assert_eq!(v.decision, Decision::Permit);

    // A different target has no approval: still forbidden (binding works).
    advance_secs(&clock, 1);
    let v = engine
        .evaluate(
            &session,
            &principal,
            &resource,
            tool_call("actions-mcp", "refund_payment", "ORD-999"),
        )
        .expect("evaluate");
    assert_eq!(v.decision, Decision::Forbid);

    // The approval expires strictly after the 5-minute window.
    advance_secs(&clock, 301);
    let v = engine
        .evaluate(
            &session,
            &principal,
            &resource,
            tool_call("actions-mcp", "refund_payment", "ORD-900"),
        )
        .expect("evaluate");
    assert_eq!(v.decision, Decision::Forbid);

    // A rejected (not approved) ToolResult does not unlock the refund.
    advance_secs(&clock, 1);
    engine
        .record(
            &session,
            &principal,
            &data_mcp,
            tool_result("approve_action", "ORD-900", false),
        )
        .expect("record");
    advance_secs(&clock, 1);
    let v = engine
        .evaluate(
            &session,
            &principal,
            &resource,
            tool_call("actions-mcp", "refund_payment", "ORD-900"),
        )
        .expect("evaluate");
    assert_eq!(v.decision, Decision::Forbid);
}

/// Scenario 3 — live policy hot-reload: a session that already read the
/// database keeps its temporal history when the exfiltration list grows to
/// include `export_report`, and the very next call is blocked.
#[test]
fn scenario_3_hot_reload_preserves_history() {
    let clock = fake_clock();
    let engine = engine(common::EXPORT_REPORT_PERMISSIVE, clock.clone());
    let (session, principal, resource) = ids();
    let data_mcp = ServerId::new("internal-data-mcp").expect("valid id");

    // The agent reads the customer database.
    advance_secs(&clock, 1);
    engine
        .record(
            &session,
            &principal,
            &data_mcp,
            tool_result("read_customer_db", "42", false),
        )
        .expect("record");

    // Under the initial policy, export_report is not on the list.
    advance_secs(&clock, 1);
    let v = engine
        .evaluate(
            &session,
            &principal,
            &resource,
            tool_call("actions-mcp", "export_report", "42"),
        )
        .expect("evaluate");
    assert_eq!(v.decision, Decision::Permit);
    let history_before = engine.history_len(&session).expect("session tracked");
    assert_eq!(history_before, 2, "read + permitted export");

    // Hot-reload to the restrictive policy: version bumps, history kept.
    advance_secs(&clock, 1);
    let version = engine
        .reload_policy(common::EXPORT_REPORT_RESTRICTIVE)
        .expect("reload");
    assert_eq!(version.as_u64(), 2);
    assert_eq!(engine.active_version().as_u64(), 2);
    assert_eq!(
        engine.history_len(&session),
        Some(history_before),
        "reload must not drop session history"
    );

    // The very next export_report is forbidden — replayed history and all.
    advance_secs(&clock, 1);
    let v = engine
        .evaluate(
            &session,
            &principal,
            &resource,
            tool_call("actions-mcp", "export_report", "42"),
        )
        .expect("evaluate");
    assert_eq!(v.decision, Decision::Forbid);
    assert_eq!(v.policy_version.as_u64(), 2);
    assert!(!v.matched_policy_ids.is_empty());

    // A reload with garbage keeps the restrictive policy active (fail-safe).
    advance_secs(&clock, 1);
    assert!(engine.reload_policy("not a policy").is_err());
    assert_eq!(engine.active_version().as_u64(), 2);
    let v = engine
        .evaluate(
            &session,
            &principal,
            &resource,
            tool_call("actions-mcp", "export_report", "42"),
        )
        .expect("evaluate");
    assert_eq!(v.decision, Decision::Forbid);
}
