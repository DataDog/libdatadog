// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Integration tests for the local built-in information providers
//! (`providers.rs`): unit-style API checks plus Ephyra properties.
//!
//! Properties (raise the case count with `EPHYRA_TESTS=<n>`, rerun a
//! counterexample with `EPHYRA_REPLAY=<seed>:<iteration>`):
//!
//! * `scanner_never_panics_and_reports_consistently` — arbitrary text never panics the scanner, and
//!   the findings are internally consistent with the byte bound.
//! * `json_extraction_is_bounded_and_never_panics` — arbitrarily nested JSON (including nesting far
//!   past the depth limit) never panics the extraction, stays within every bound, and every
//!   flattened path resolves back through `extract_field`.

mod common;

use ephyra::prelude::*;

use libdd_agent_policy::engine::Decision;
use libdd_agent_policy::limits::MAX_FIELD_BYTES;
use libdd_agent_policy::limits::MAX_JSON_RPC_BODY_BYTES;
use libdd_agent_policy::limits::MAX_PII_SCAN_BYTES;
use libdd_agent_policy::providers::PiiScanner;
use libdd_agent_policy::providers::ToolArgs;
use libdd_agent_policy::providers::extract_common_tool_args;
use libdd_agent_policy::providers::extract_field;
use libdd_agent_policy::providers::flatten_json_body;
use libdd_agent_policy::providers::parse_json_body;
use libdd_agent_policy::providers::{enrich_tool_result, flatten_primitives};
use libdd_agent_policy::schema::AgentEvent;
use serde_json::Value;

use common::{
    APPROVAL, EXPORT_REPORT_PERMISSIVE, EXPORT_REPORT_RESTRICTIVE, TRIFECTA, advance_secs, engine,
    fake_clock, ids, tool_call,
};

/// A scanner shared by the whole file (built-in patterns only).
fn scanner() -> PiiScanner {
    PiiScanner::new().expect("built-in patterns compile")
}

// ---------------------------------------------------------------------------
// Plain API checks
// ---------------------------------------------------------------------------

#[test]
fn parse_and_flatten_bodies_under_the_rpc_bound() {
    let body = r#"{"tool": "send_email", "args": {"to": "a@b.c", "count": 2}}"#;
    let value = parse_json_body(body).expect("parses");
    let entries = flatten_json_body(body, 8).expect("flattens");
    assert_eq!(entries.len(), 3);
    // The flattened paths resolve on the parsed body.
    for (path, rendered) in &entries {
        assert_eq!(extract_field(&value, path), Some(rendered.clone()));
    }
    // Tool args come out of the same body.
    let args = extract_common_tool_args(body);
    assert_eq!(args.recipient, "a@b.c");
    assert_eq!(args.entries.len(), 3);
}

#[test]
fn oversized_bodies_are_rejected_or_miss_cleanly() {
    let oversize = " ".repeat(MAX_JSON_RPC_BODY_BYTES + 1);
    assert!(parse_json_body(&oversize).is_err());
    // The metadata extractor misses (an empty ToolArgs) instead of failing.
    assert_eq!(extract_common_tool_args(&oversize), ToolArgs::default());
    // And the flatten entry point propagates the error.
    assert!(flatten_json_body(&oversize, 8).is_err());
}

#[test]
fn enriched_tool_results_drive_the_engine() {
    // The enrichment feeds the exact history the TRIFECTA policy keys on:
    // a sensitive read (with PII in the output) taints the session, and
    // the following send_email is denied.
    let clock = fake_clock();
    let engine = engine(TRIFECTA, clock.clone());
    let (session, principal, resource) = ids();

    let read = enrich_tool_result(
        "mcp",
        "internal-data-mcp",
        "read_customer_db",
        r#"{"target_id": "42"}"#,
        "customer alice@example.com, balance 1000",
        false,
        &scanner(),
    );
    advance_secs(&clock, 1);
    engine
        .record(&session, &principal, &resource, read)
        .expect("enriched history event records");

    advance_secs(&clock, 1);
    let verdict = engine
        .evaluate(
            &session,
            &principal,
            &resource,
            tool_call("actions-mcp", "send_email", "42"),
        )
        .expect("evaluate");
    assert_eq!(verdict.decision, Decision::Forbid);

    // The enriched fields survive a round trip through the schema mapping:
    // the event is a history ToolResult with the flags filled in.
    let approval = enrich_tool_result(
        "mcp",
        "actions-mcp",
        "approve_action",
        "{}",
        r#"{"approved": true, "target_id": "42"}"#,
        false,
        &scanner(),
    );
    match &approval {
        AgentEvent::ToolResult {
            output_approved,
            contains_pii,
            target_id,
            ..
        } => {
            assert!(output_approved);
            assert!(!contains_pii);
            assert_eq!(target_id, "42");
        }
        other => panic!("expected a ToolResult event, got {other:?}"),
    }
}

/// An approval produced by [`enrich_tool_result`] unlocks exactly the
/// refund it was bound to (the APPROVAL scenario, driven end to end from
/// raw tool output instead of a hand-built history event).
#[test]
fn enriched_approvals_bind_the_approval_scenario() {
    let clock = fake_clock();
    let engine = engine(APPROVAL, clock.clone());
    let (session, principal, resource) = ids();

    // No approval yet: the refund is forbidden.
    advance_secs(&clock, 1);
    let verdict = engine
        .evaluate(
            &session,
            &principal,
            &resource,
            tool_call("actions-mcp", "refund_payment", "ORD-900"),
        )
        .expect("evaluate");
    assert_eq!(verdict.decision, Decision::Forbid);

    // The tool reports an explicit approval for ORD-900; the enrichment
    // lifts both the approval flag and the bound target out of the raw
    // JSON output.
    advance_secs(&clock, 1);
    let approval = enrich_tool_result(
        "mcp",
        "internal-data-mcp",
        "approve_action",
        r#"{"target_id": "ORD-900"}"#,
        r#"{"approved": true, "target_id": "ORD-900"}"#,
        false,
        &scanner(),
    );
    engine
        .record(&session, &principal, &resource, approval)
        .expect("record");

    // The bound refund passes; a different target stays forbidden.
    advance_secs(&clock, 1);
    let verdict = engine
        .evaluate(
            &session,
            &principal,
            &resource,
            tool_call("actions-mcp", "refund_payment", "ORD-900"),
        )
        .expect("evaluate");
    assert_eq!(verdict.decision, Decision::Permit);
    let verdict = engine
        .evaluate(
            &session,
            &principal,
            &resource,
            tool_call("actions-mcp", "refund_payment", "ORD-901"),
        )
        .expect("evaluate");
    assert_eq!(verdict.decision, Decision::Forbid);
}

/// An enriched `ToolResult` recorded before a hot reload still taints the
/// session afterwards: the reload replays the enriched history.
#[test]
fn enriched_history_survives_a_hot_reload() {
    let clock = fake_clock();
    let engine = engine(EXPORT_REPORT_PERMISSIVE, clock.clone());
    let (session, principal, resource) = ids();

    // A sensitive read, enriched from the raw tool output.
    advance_secs(&clock, 1);
    let read = enrich_tool_result(
        "mcp",
        "internal-data-mcp",
        "read_customer_db",
        r#"{"target_id": "42"}"#,
        "customer alice@example.com, balance 1000",
        false,
        &scanner(),
    );
    engine
        .record(&session, &principal, &resource, read)
        .expect("record");

    // Under the permissive policy, export_report is allowed.
    advance_secs(&clock, 1);
    let verdict = engine
        .evaluate(
            &session,
            &principal,
            &resource,
            tool_call("actions-mcp", "export_report", "42"),
        )
        .expect("evaluate");
    assert_eq!(verdict.decision, Decision::Permit);

    // Hot-reload to the restrictive policy: the pre-reload read still
    // taints the session, so the very next export_report is forbidden.
    engine
        .reload_policy(EXPORT_REPORT_RESTRICTIVE)
        .expect("reload");
    let verdict = engine
        .evaluate(
            &session,
            &principal,
            &resource,
            tool_call("actions-mcp", "export_report", "42"),
        )
        .expect("evaluate");
    assert_eq!(verdict.decision, Decision::Forbid);
}

// ---------------------------------------------------------------------------
// Ephyra properties
// ---------------------------------------------------------------------------

/// Arbitrary text, half of it seeded with real PII samples so the scanner's
/// matching paths are exercised, not just its no-match paths.
fn pii_laced_text() -> impl Gen<Value = String> {
    let snippets = gens::one_of(vec![
        gens::constant("alice@example.com".to_string()).boxed(),
        gens::constant("123-45-6789".to_string()).boxed(),
        gens::constant("4111 1111 1111 1111".to_string()).boxed(),
        gens::constant("4111111111111112".to_string()).boxed(), // Luhn-invalid
        gens::constant("+1 (555) 123-4567".to_string()).boxed(),
        gens::constant("AKIAIOSFODNN7EXAMPLE".to_string()).boxed(),
        gens::constant("sk-proj-0123456789abcdefGHIJ".to_string()).boxed(),
        gens::constant("192.168.0.1".to_string()).boxed(),
        gens::constant("999.999.999.999".to_string()).boxed(), // invalid octets
        gens::constant("EMP-0042".to_string()).boxed(),        // no built-in match
        gens::string_len(gens::char(), 0..=24).boxed(),
    ]);
    gens::vec(snippets)
        .len(0..=48)
        .map(|pieces| pieces.concat())
}

/// The scanner never panics on arbitrary text, never scans past the byte
/// bound, and reports findings consistent with that bound.
#[test]
fn scanner_never_panics_and_reports_consistently() {
    let config = Config::default()
        .tests(300)
        .name("scanner_never_panics_and_reports_consistently");
    let scanner = scanner();
    let report = check(&config, pii_laced_text(), |text: String| {
        let findings = scanner.scan(&text);
        // The scan is byte-bounded and never exceeds the input.
        assert!(findings.scanned_bytes() <= MAX_PII_SCAN_BYTES);
        assert!(findings.scanned_bytes() <= text.len());
        // A fitting text is scanned in full.
        if text.len() <= MAX_PII_SCAN_BYTES {
            assert_eq!(findings.scanned_bytes(), text.len());
            assert!(!findings.truncated());
        } else {
            assert!(findings.truncated());
        }
        // contains_pii agrees with the aggregate counter.
        let total: u32 = findings.categories().map(|(_, count)| count).sum();
        assert_eq!(total, findings.total());
        assert_eq!(findings.contains_pii(), findings.total() > 0);
        // Custom counters are always zero on a built-in-only scanner.
        assert_eq!(findings.custom_counts().count(), 0);
    });
    report.assert_passed();
}

/// A recursively generated JSON tree: depth up to 48 (past the 32-level
/// flatten limit), arbitrary strings and numbers, arrays and objects.
#[derive(Clone, Debug)]
enum Tree {
    Null,
    B(bool),
    N(i64),
    S(String),
    A(Vec<Tree>),
    O(Vec<(String, Tree)>),
}

/// Keys that keep the dot-path round trip sound: non-empty, starting with a
/// letter, no `.`, `[`, or `]`.
fn path_safe_key() -> impl Gen<Value = String> {
    (
        gens::pick_from(vec!['a', 'b', 'c', 'k']),
        gens::string_len(gens::alphanumeric(), 0..=7),
    )
        .map(|(head, tail)| format!("{head}{tail}"))
}

fn json_tree(depth: usize) -> impl Gen<Value = Tree> {
    let leaf = gens::one_of(vec![
        gens::constant(Tree::Null).boxed(),
        gens::bool().map(Tree::B).boxed(),
        gens::int(-1000i64..=1000).map(Tree::N).boxed(),
        gens::string_len(gens::char(), 0..=18).map(Tree::S).boxed(),
    ])
    .boxed();
    gens::recursive(depth, leaf, move |inner| {
        gens::frequency(vec![
            (
                3,
                gens::one_of(vec![
                    gens::constant(Tree::Null).boxed(),
                    gens::bool().map(Tree::B).boxed(),
                    gens::int(-1000i64..=1000).map(Tree::N).boxed(),
                    gens::string_len(gens::char(), 0..=18).map(Tree::S).boxed(),
                ])
                .boxed(),
            ),
            (1, gens::vec(inner.clone()).len(0..=4).map(Tree::A).boxed()),
            (
                1,
                gens::vec((path_safe_key(), inner.clone()))
                    .len(0..=4)
                    .map(Tree::O)
                    .boxed(),
            ),
        ])
        .boxed()
    })
}

/// Convert a generated tree to a `serde_json::Value` (test-side code; the
/// provider itself never recurses over JSON).
fn to_value(tree: &Tree) -> Value {
    match tree {
        Tree::Null => Value::Null,
        Tree::B(b) => Value::Bool(*b),
        Tree::N(n) => Value::from(*n),
        Tree::S(s) => Value::String(s.clone()),
        Tree::A(items) => Value::Array(items.iter().map(to_value).collect()),
        Tree::O(entries) => {
            let mut object = serde_json::Map::new();
            for (key, item) in entries {
                object.insert(key.clone(), to_value(item));
            }
            Value::Object(object)
        }
    }
}

/// Extraction over arbitrary (and arbitrarily deep) JSON never panics and
/// never exceeds a bound: every emitted string fits
/// [`MAX_FIELD_BYTES`](libdd_agent_policy::limits::MAX_FIELD_BYTES), the
/// entry count respects `max_entries`, and every flattened path resolves
/// back through [`extract_field`].
#[test]
fn json_extraction_is_bounded_and_never_panics() {
    let config = Config::default()
        .tests(250)
        .name("json_extraction_is_bounded_and_never_panics");
    let report = check(&config, json_tree(48), |tree: Tree| {
        let value = to_value(&tree);

        // Flattening is bounded and never panics.
        let entries = flatten_primitives(&value, 64);
        assert!(entries.len() <= 64);
        for (path, rendered) in &entries {
            assert!(path.len() <= MAX_FIELD_BYTES, "path over the field cap");
            assert!(
                rendered.len() <= MAX_FIELD_BYTES,
                "value over the field cap"
            );
            // Every flattened path resolves back to the same value.
            assert_eq!(extract_field(&value, path), Some(rendered.clone()));
        }

        // Dot-path extraction over the serialized body never panics and
        // stays bounded whether or not the path resolves.
        let serialized = value.to_string();
        if let Ok(parsed) = parse_json_body(&serialized) {
            assert!(extract_field(&parsed, "a.b[2].c").is_none_or(|s| s.len() <= MAX_FIELD_BYTES));
        }

        // Tool-arg extraction never panics on arbitrary bodies either.
        let args = extract_common_tool_args(&serialized);
        assert!(args.target_id.len() <= MAX_FIELD_BYTES);
        assert!(args.recipient.len() <= MAX_FIELD_BYTES);
        assert!(args.entries.len() <= 64);
    });
    report.assert_passed();
}
