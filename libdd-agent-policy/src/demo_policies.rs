// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The three design-doc demo scenario policies (section 6), embedded as
//! constants so tests, the demo agent, and property-based suites share one
//! source of truth.
//!
//! These compile against [`CANONICAL_ACTION_SCHEMA`](crate::schema::CANONICAL_ACTION_SCHEMA)
//! and [`CANONICAL_EVENT_SCHEMA`](crate::schema::CANONICAL_EVENT_SCHEMA); see
//! `DOGWOOD_NOTES.md` for the Dogwood 1.1.0 syntax they rely on.

/// Scenario 1 — lethal trifecta prevention: block outbound communication
/// tools once a sensitive read happened earlier in the session.
pub const TRIFECTA: &str = r#"
permit (principal, action, resource);

// Block outbound communication if sensitive data was read earlier in this
// session (by this principal, within the temporal window).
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
"#;

/// Scenario 2 — time-windowed prerequisite approval with argument binding:
/// refund a target only if that exact target was approved (by this
/// principal) within the last 5 minutes.
pub const APPROVAL: &str = r#"
permit (principal, action, resource);

// A refund needs a recent, bound approval for the same target id.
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

/// Scenario 3, step 1 — the exfiltration list *without* `export_report`
/// (the policy a session starts under).
pub const EXPORT_REPORT_PERMISSIVE: &str = r#"
permit (principal, action, resource);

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
"#;

/// Scenario 3, step 2 — the same policy after the hot reload adds
/// `export_report` to the exfiltration list.
pub const EXPORT_REPORT_RESTRICTIVE: &str = r#"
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
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{CompiledBundle, EnforcementMode};
    use crate::schema::PolicyVersion;

    /// Every demo policy must compile against the canonical schemas.
    #[test]
    fn demo_policies_compile() {
        for src in [
            TRIFECTA,
            APPROVAL,
            EXPORT_REPORT_PERMISSIVE,
            EXPORT_REPORT_RESTRICTIVE,
        ] {
            let bundle = CompiledBundle::compile(
                src,
                PolicyVersion::INITIAL,
                EnforcementMode::ToolError,
                true,
            );
            assert!(bundle.is_ok(), "demo policy failed to compile: {bundle:?}");
        }
    }
}
