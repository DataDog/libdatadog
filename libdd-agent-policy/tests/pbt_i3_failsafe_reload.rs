// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Invariant I-3 — Atomic Fail-Safe Reload (design doc 8.2-A), as Ephyra
//! properties over arbitrary corrupt policy content.
//!
//! For arbitrary bytes — random bytes, truncations of valid demo policies
//! at every prefix length, bit flips, schema-invalid but syntactically
//! valid policies, and oversized sources — both reload paths must be
//! fail-safe:
//!
//! * [`PolicyEngine::reload_policy`] (lossily decoded when the bytes are not valid UTF-8, since the
//!   direct API takes `&str`; the byte-level UTF-8 failure mode is covered by the file-based
//!   property below),
//! * and [`PolicyWatcher::poll_once`] through a real file (covers the watcher's own
//!   decode/size/hash logic on top of the engine's).
//!
//! On any failed reload: no panic, `active_version()` unchanged, and the
//! verdicts for an existing session (with history) and a brand-new session
//! bit-identical to before. A rare mutation that happens to produce a
//! valid policy must bump the version by exactly one (the property is not
//! vacuous: the `reload accepted` classification shows both branches run).
//!
//! Case counts are kept modest so the whole suite stays well under the
//! ~60 s debug-mode budget: every case pays for one `TRIFECTA` engine
//! compile plus one reload attempt against the canonical schemas
//! (~250 ms each in debug). Run more cases without recompiling via
//! `EPHYRA_TESTS=<n> cargo test -p libdd-agent-policy --test pbt_i3_failsafe_reload`.

mod common;

use std::fs;
use std::path::PathBuf;

use ephyra::{Config, check, classify, gens};

use common::{TRIFECTA, engine, fake_clock, ids, tool_call, tool_result};
use libdd_agent_policy::engine::{Decision, EngineConfig, PolicyEngine, Verdict};
use libdd_agent_policy::limits::MAX_POLICY_FILE_BYTES;
use libdd_agent_policy::schema::{PolicyVersion, PrincipalId, ServerId, SessionId};
use libdd_agent_policy::watcher::{PolicyWatcher, PollOutcome, WatcherConfig};

/// The valid demo policies every corruption is derived from.
const POLICIES: [&str; 4] = [
    TRIFECTA,
    common::APPROVAL,
    common::EXPORT_REPORT_PERMISSIVE,
    common::EXPORT_REPORT_RESTRICTIVE,
];

/// Schema-invalid but syntactically plausible policies (the failure mode
/// an operator's edit produces). `invalid_templates_do_not_compile` pins
/// that every one of them actually fails to compile.
const TEMPLATES: [&str; 5] = [
    // Unknown context attribute.
    "permit (principal, action, resource) when { context.input.nope == \"x\" };",
    // Unknown action.
    "forbid (principal, action == Agent::Action::\"Nope\", resource);",
    // Type mismatch (String vs Long).
    "forbid (principal, action, resource) when { context.input.tool_name == 5 };",
    // Type mismatch on a typed field of another action.
    "permit (principal, action, resource) when { context.input.message_count == \"one\" };",
    // Unknown action in a temporal predicate.
    "forbid (principal, action, resource) when temporal { formerly within 1h Agent::Action::\"Nope\"::response{ input.a: 1 } };",
];

/// One corrupt-policy case. Field ranges are over-generous; `materialize`
/// folds indices into range so every prefix length / position stays
/// reachable while shrinking works.
#[derive(Clone, Debug, ephyra::Arbitrary)]
enum Corruption {
    /// A prefix of a valid demo policy, at every prefix length.
    Truncate {
        #[ephyra(gen = gens::int(0usize..=3))]
        policy: usize,
        #[ephyra(gen = gens::int(0usize..=2048))]
        at: usize,
    },
    /// One masked bit-flip at a position of a valid demo policy.
    Flip {
        #[ephyra(gen = gens::int(0usize..=3))]
        policy: usize,
        #[ephyra(gen = gens::int(0usize..=2048))]
        pos: usize,
        #[ephyra(gen = gens::int(1u8..=255))]
        mask: u8,
    },
    /// Fully random bytes (overwhelmingly invalid UTF-8).
    Random {
        #[ephyra(gen = gens::vec(gens::int(0u8..=255)).len(0..=128))]
        bytes: Vec<u8>,
    },
    /// A schema-invalid but syntactically valid policy.
    Template {
        #[ephyra(gen = gens::int(0usize..=4))]
        idx: usize,
    },
    /// A valid policy padded far past `MAX_POLICY_FILE_BYTES`.
    Oversized,
}

/// Materialize a case into the bytes the engine / watcher will see.
fn materialize(case: &Corruption) -> Vec<u8> {
    match case {
        Corruption::Truncate { policy, at } => {
            let src = POLICIES[policy % POLICIES.len()];
            // Every prefix length, 0..=len, is reachable.
            let at = at % (src.len() + 1);
            src.as_bytes()[..at].to_vec()
        }
        Corruption::Flip { policy, pos, mask } => {
            let src = POLICIES[policy % POLICIES.len()];
            let mut bytes = src.as_bytes().to_vec();
            let pos = pos % bytes.len();
            bytes[pos] ^= *mask;
            bytes
        }
        Corruption::Random { bytes } => bytes.clone(),
        Corruption::Template { idx } => TEMPLATES[idx % TEMPLATES.len()].as_bytes().to_vec(),
        Corruption::Oversized => {
            let mut out = String::from(POLICIES[0]);
            out.push_str(&"x".repeat(MAX_POLICY_FILE_BYTES));
            out.into_bytes()
        }
    }
}

/// The generator shared by both properties (the derived `Arbitrary` for
/// [`Corruption`], with shrink and mutate for free).
fn corruptions() -> ephyra::BoxGen<Corruption> {
    ephyra::any::<Corruption>()
}

/// The engine state snapshot the fail-safe invariant is checked against:
/// one session with sensitive-read history (blocked `send_email`) and one
/// brand-new session (permitted `send_email`), plus the active version.
struct Snapshot {
    session: SessionId,
    principal: PrincipalId,
    resource: ServerId,
    fresh_session: SessionId,
    existing_verdict: Verdict,
    fresh_verdict: Verdict,
    version: PolicyVersion,
}

/// Build a fresh TRIFECTA engine and snapshot its observable behavior.
fn snapshot_engine() -> (PolicyEngine, Snapshot) {
    let engine = engine(TRIFECTA, fake_clock());
    let (session, principal, resource) = ids();
    let data = ServerId::new("internal-data-mcp").expect("valid id");
    engine
        .record(
            &session,
            &principal,
            &data,
            tool_result("read_customer_db", "42", false),
        )
        .expect("record");
    let existing_verdict = engine
        .evaluate(
            &session,
            &principal,
            &resource,
            tool_call("actions-mcp", "send_email", "42"),
        )
        .expect("evaluate");
    assert_eq!(existing_verdict.decision, Decision::Forbid);
    assert!(!existing_verdict.matched_policy_ids.is_empty());
    let fresh_session = SessionId::new("fresh").expect("valid id");
    let fresh_verdict = engine
        .evaluate(
            &fresh_session,
            &principal,
            &resource,
            tool_call("actions-mcp", "send_email", "7"),
        )
        .expect("evaluate");
    assert_eq!(fresh_verdict.decision, Decision::Permit);
    let snapshot = Snapshot {
        session,
        principal,
        resource,
        fresh_session,
        existing_verdict,
        fresh_verdict,
        version: engine.active_version(),
    };
    (engine, snapshot)
}

/// Assert the snapshot is bit-identical after a (failed or unchanged) poll:
/// verdicts for the historical session and a new session, and the version.
fn assert_nothing_changed(engine: &PolicyEngine, snap: &Snapshot) {
    let existing_after = engine
        .evaluate(
            &snap.session,
            &snap.principal,
            &snap.resource,
            tool_call("actions-mcp", "send_email", "42"),
        )
        .expect("evaluate");
    assert_eq!(existing_after.decision, snap.existing_verdict.decision);
    assert_eq!(
        existing_after.matched_policy_ids,
        snap.existing_verdict.matched_policy_ids
    );
    assert_eq!(existing_after.outcome, snap.existing_verdict.outcome);
    assert_eq!(
        existing_after.policy_version,
        snap.existing_verdict.policy_version
    );
    let fresh_after = engine
        .evaluate(
            &snap.fresh_session,
            &snap.principal,
            &snap.resource,
            tool_call("actions-mcp", "send_email", "7"),
        )
        .expect("evaluate");
    assert_eq!(fresh_after.decision, snap.fresh_verdict.decision);
    assert_eq!(
        fresh_after.matched_policy_ids,
        snap.fresh_verdict.matched_policy_ids
    );
    assert_eq!(fresh_after.outcome, snap.fresh_verdict.outcome);
}

#[test]
fn invalid_templates_do_not_compile() {
    // Pin that the `Template` corruption really exercises the fail-safe
    // branch (schema-invalid but syntactically valid), not a lucky parse.
    for template in TEMPLATES {
        let result = PolicyEngine::new(template, EngineConfig::default(), fake_clock());
        assert!(result.is_err(), "template must not compile: {template}");
    }
}

#[test]
fn i3_reload_policy_is_atomic_fail_safe_for_arbitrary_corrupt_sources() {
    let config = Config::default().tests(120).name("i3_failsafe_reload");
    let report = check(&config, corruptions(), |case: Corruption| {
        let kind = match case {
            Corruption::Truncate { .. } => "corruption: truncate",
            Corruption::Flip { .. } => "corruption: flip",
            Corruption::Random { .. } => "corruption: random bytes",
            Corruption::Template { .. } => "corruption: invalid template",
            Corruption::Oversized => "corruption: oversized",
        };
        classify(true, kind);
        let bytes = materialize(&case);
        let (engine, snap) = snapshot_engine();
        // The reload attempt itself must never panic; bytes that are not
        // valid UTF-8 are decoded lossily here (the direct API takes `&str`
        // — the byte-level failure mode goes through the watcher property).
        let src = String::from_utf8_lossy(&bytes).into_owned();
        match engine.reload_policy(&src) {
            Ok(version) => {
                classify(true, "reload accepted");
                // A rare mutation produced a valid policy: exactly +1.
                assert_eq!(
                    version,
                    snap.version.next().expect("version fits"),
                    "successful reload must bump the version by exactly one"
                );
                assert_eq!(engine.active_version(), version);
            }
            Err(_) => {
                classify(false, "reload accepted");
                assert_eq!(
                    engine.active_version(),
                    snap.version,
                    "failed reload must not change the active version"
                );
                assert_nothing_changed(&engine, &snap);
            }
        }
    });
    report.assert_passed();
    // Visible with `-- --nocapture`: the classification shares prove both
    // the fail-safe branch and every corruption kind actually ran.
    for (label, count) in &report.labels {
        eprintln!("  {label}: {count}");
    }
}

#[test]
fn i3_poll_once_through_a_file_is_atomic_fail_safe() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path: PathBuf = dir.path().join("policies.dw");
    let config = Config::default().tests(80).name("i3_failsafe_watcher_poll");
    let report = check(&config, corruptions(), |case: Corruption| {
        let bytes = materialize(&case);
        fs::write(&path, TRIFECTA).expect("write base policy");
        let (engine, snap) = snapshot_engine();
        let mut watcher = PolicyWatcher::new(WatcherConfig::new(&path));
        // The first poll establishes the baseline without reloading.
        assert!(matches!(
            watcher.poll_once(&engine).expect("baseline poll"),
            PollOutcome::Unchanged
        ));

        fs::write(&path, &bytes).expect("write corrupt policy");
        match watcher.poll_once(&engine).expect("poll") {
            PollOutcome::Unchanged => {
                // The mutation reproduced the base policy byte-for-byte.
                assert_eq!(
                    engine.active_version(),
                    snap.version,
                    "unchanged poll must not touch the version"
                );
                assert_nothing_changed(&engine, &snap);
            }
            PollOutcome::Rejected { kept, .. } => {
                assert_eq!(kept, snap.version, "rejection must report the kept version");
                assert_eq!(
                    engine.active_version(),
                    snap.version,
                    "rejected reload must not change the active version"
                );
                assert_nothing_changed(&engine, &snap);
            }
            PollOutcome::Reloaded(version) => {
                assert_eq!(
                    version,
                    snap.version.next().expect("version fits"),
                    "successful reload must bump the version by exactly one"
                );
            }
            PollOutcome::Missing => panic!("the policy file exists on disk"),
        }
    });
    report.assert_passed();
}
