// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Shared support for the T5 property-based test files (invariants I-5,
//! I-6, I-7): the differential-Oracle policy variants (a single policy
//! combining the trifecta exfiltration rule and the approval-bound refund
//! rule, in a permissive and a restrictive hot-reload variant), the small
//! identifier universes the generators draw from, and a clock-delta
//! generator biased toward the temporal-window and idle-TTL boundaries.

#![allow(dead_code)]

use ephyra::{BoxGen, GenExt, gens};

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
