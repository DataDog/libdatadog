// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Shared helpers for the `libdd-agent-policy` integration tests: a
//! FakeClock-driven engine factory, identifier tuples, and event builders
//! for the three demo scenarios. Follow-up tasks (PBT I-1..I-7, demo
//! scenarios) should reuse these instead of rebuilding them.

#![allow(dead_code)]

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use libdd_agent_policy::demo_policies;
use libdd_agent_policy::engine::{EngineConfig, FakeClock, PolicyEngine};
use libdd_agent_policy::schema::{AgentEvent, PrincipalId, ServerId, SessionId};

/// The demo principal.
pub const ALICE: &str = "alice";

/// A fresh fake clock frozen at the Unix epoch.
pub fn fake_clock() -> Arc<FakeClock> {
    Arc::new(FakeClock::new(SystemTime::UNIX_EPOCH))
}

/// An engine over `policy` with a deterministic fake clock and default
/// config.
pub fn engine(policy: &str, clock: Arc<FakeClock>) -> PolicyEngine {
    PolicyEngine::new(policy, EngineConfig::default(), clock).expect("policy compiles")
}

/// The standard (session, principal, resource) tuple for one test agent.
pub fn ids() -> (SessionId, PrincipalId, ServerId) {
    (
        SessionId::new("sess-1").expect("valid id"),
        PrincipalId::new(ALICE).expect("valid id"),
        ServerId::new("actions-mcp").expect("valid id"),
    )
}

/// A `ToolCall` event on `server` for `tool`, binding `target` (may be
/// empty).
pub fn tool_call(server: &str, tool: &str, target: &str) -> AgentEvent {
    AgentEvent::ToolCall {
        source: "mcp".into(),
        mcp_server: server.into(),
        tool_name: tool.into(),
        arguments_json: format!("{{\"target_id\": \"{target}\"}}"),
        target_id: target.into(),
        recipient: String::new(),
    }
}

/// A `ToolResult` history event: `internal-data-mcp` ran `tool` on `target`.
pub fn tool_result(tool: &str, target: &str, output_approved: bool) -> AgentEvent {
    AgentEvent::ToolResult {
        source: "mcp".into(),
        mcp_server: "internal-data-mcp".into(),
        tool_name: tool.into(),
        is_error: false,
        contains_pii: false,
        output_text: String::new(),
        target_id: target.into(),
        output_approved,
    }
}

/// The demo scenario policies, re-exported for tests that build variants.
pub use demo_policies::{APPROVAL, EXPORT_REPORT_PERMISSIVE, EXPORT_REPORT_RESTRICTIVE, TRIFECTA};

/// Advance the clock by whole seconds (Dogwood windows are in seconds).
pub fn advance_secs(clock: &FakeClock, secs: u64) {
    clock.advance(Duration::from_secs(secs));
}
