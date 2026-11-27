// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Integration tests for the policy-file watcher (`src/watcher.rs`): the
//! imperative shell around the engine's atomic fail-safe reload (design doc
//! 5.4, invariants I-2/I-3). Every test drives a real file on disk through
//! `poll_once` (and the Tokio loop, behind `watcher-tokio`).

mod common;

use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use common::{
    EXPORT_REPORT_PERMISSIVE, EXPORT_REPORT_RESTRICTIVE, TRIFECTA, advance_secs, engine,
    fake_clock, ids, tool_call, tool_result,
};

use libdd_agent_policy::PolicyError;
use libdd_agent_policy::engine::{Decision, PolicyEngine, Verdict};
use libdd_agent_policy::limits::MAX_POLICY_FILE_BYTES;
use libdd_agent_policy::schema::{PolicyVersion, ServerId};
use libdd_agent_policy::watcher::{POLICY_FILE_ENV_VAR, PollOutcome, WatcherConfig};

/// Write `content` to `path` (tests may unwrap).
fn write(path: &Path, content: impl AsRef<[u8]>) {
    fs::write(path, content).expect("test write succeeds");
}

/// Pin a file's mtime to `t` (needs write access to the file).
fn set_mtime(path: &Path, t: SystemTime) {
    let file = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open for set_modified");
    file.set_modified(t).expect("set mtime");
}

/// A watcher for `path` polling every 250 ms (the default interval).
fn watcher(path: &Path) -> libdd_agent_policy::watcher::PolicyWatcher {
    libdd_agent_policy::watcher::PolicyWatcher::new(WatcherConfig::new(path))
}

/// A session with a sensitive read in its history (`read_customer_db` on
/// target 42), plus the verdict a `send_email` call gets under TRIFECTA.
fn session_with_sensitive_read(
    engine: &PolicyEngine,
) -> (
    Verdict,
    libdd_agent_policy::schema::SessionId,
    libdd_agent_policy::schema::PrincipalId,
    libdd_agent_policy::schema::ServerId,
) {
    let (s, p, r) = ids();
    let data = ServerId::new("internal-data-mcp").expect("valid id");
    engine
        .record(&s, &p, &data, tool_result("read_customer_db", "42", false))
        .expect("record");
    let verdict = engine
        .evaluate(&s, &p, &r, tool_call("actions-mcp", "send_email", "42"))
        .expect("evaluate");
    (verdict, s, p, r)
}

#[test]
fn watcher_config_from_env_reads_only_the_policy_file_var() {
    // An explicit helper, not a hidden global read: a missing variable is a
    // structured error.
    let unset = std::env::var(POLICY_FILE_ENV_VAR).is_err();
    if unset {
        let err = WatcherConfig::from_env().unwrap_err();
        assert!(matches!(err, PolicyError::MissingConfig { .. }));
    }
    // SAFETY of test env: env vars are process-global; guard the mutation
    // behind a lock-free serial check by using a unique variable scope.
    // (cargo test runs threads in-process, but DD_AGENT_POLICY_FILE is not
    // used by any other test, so a single round-trip is safe here.)
    let key = POLICY_FILE_ENV_VAR;
    let previous = std::env::var(key).ok();
    unsafe { std::env::set_var(key, "/tmp/definitely-a-policy.dw") };
    let config = WatcherConfig::from_env().expect("set var parses");
    assert_eq!(config.path, Path::new("/tmp/definitely-a-policy.dw"));
    assert_eq!(
        config.poll_interval_ms,
        libdd_agent_policy::limits::WATCHER_POLL_INTERVAL_MS
    );
    match previous {
        Some(v) => unsafe { std::env::set_var(key, v) },
        None => unsafe { std::env::remove_var(key) },
    }
}

#[test]
fn first_poll_establishes_baseline_without_reloading() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("policies.dw");
    write(&path, TRIFECTA);
    let engine = engine(TRIFECTA, fake_clock());
    let mut watcher = watcher(&path);
    assert!(matches!(
        watcher.poll_once(&engine).unwrap(),
        PollOutcome::Unchanged
    ));
    // No version bump, no reload: the engine was built from this file.
    assert_eq!(engine.active_version(), PolicyVersion::INITIAL);
    // A second poll of the same content is still Unchanged.
    assert!(matches!(
        watcher.poll_once(&engine).unwrap(),
        PollOutcome::Unchanged
    ));
}

#[test]
fn valid_edit_reloads_bumps_version_and_flips_the_verdict() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("policies.dw");
    write(&path, EXPORT_REPORT_PERMISSIVE);
    let clock = fake_clock();
    let engine = engine(EXPORT_REPORT_PERMISSIVE, clock.clone());
    let mut watcher = watcher(&path);
    assert!(matches!(
        watcher.poll_once(&engine).unwrap(),
        PollOutcome::Unchanged
    ));

    // A session that already read customer data: `export_report` is allowed
    // under the permissive policy.
    let (s, p, r) = ids();
    let data = ServerId::new("internal-data-mcp").unwrap();
    advance_secs(&clock, 1);
    engine
        .record(&s, &p, &data, tool_result("read_customer_db", "42", false))
        .unwrap();
    let before = engine
        .evaluate(&s, &p, &r, tool_call("actions-mcp", "export_report", "42"))
        .unwrap();
    assert_eq!(before.decision, Decision::Permit);

    // Hot-reload the restrictive variant (design doc scenario 3, step 2).
    advance_secs(&clock, 1);
    write(&path, EXPORT_REPORT_RESTRICTIVE);
    match watcher.poll_once(&engine).unwrap() {
        PollOutcome::Reloaded(version) => {
            assert_eq!(version.as_u64(), 2);
        }
        other => panic!("expected Reloaded, got {other:?}"),
    }
    assert_eq!(engine.active_version().as_u64(), 2);

    // The very same session (history replayed through the ring) now flips.
    advance_secs(&clock, 1);
    let after = engine
        .evaluate(&s, &p, &r, tool_call("actions-mcp", "export_report", "42"))
        .unwrap();
    assert_eq!(after.decision, Decision::Forbid);
    assert_eq!(after.policy_version.as_u64(), 2);
}

#[test]
fn content_hash_not_mtime_governs_change_detection() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("policies.dw");
    write(&path, EXPORT_REPORT_PERMISSIVE);
    let pinned = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    set_mtime(&path, pinned);
    let engine = engine(EXPORT_REPORT_PERMISSIVE, fake_clock());
    let mut watcher = watcher(&path);
    assert!(matches!(
        watcher.poll_once(&engine).unwrap(),
        PollOutcome::Unchanged
    ));

    // Identical content with a LATER mtime (touch / rewrite): Unchanged.
    write(&path, EXPORT_REPORT_PERMISSIVE);
    set_mtime(&path, pinned + Duration::from_secs(3600));
    assert!(matches!(
        watcher.poll_once(&engine).unwrap(),
        PollOutcome::Unchanged
    ));
    assert_eq!(engine.active_version(), PolicyVersion::INITIAL);

    // Different content with the SAME mtime as the baseline: still detected
    // (mtime granularity cannot hide a change from the content hash).
    write(&path, EXPORT_REPORT_RESTRICTIVE);
    set_mtime(&path, pinned);
    assert!(matches!(
        watcher.poll_once(&engine).unwrap(),
        PollOutcome::Reloaded(_)
    ));
    assert_eq!(engine.active_version().as_u64(), 2);
}

#[test]
fn invalid_edit_is_rejected_version_and_verdicts_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("policies.dw");
    write(&path, TRIFECTA);
    let engine = engine(TRIFECTA, fake_clock());
    let mut watcher = watcher(&path);
    assert!(matches!(
        watcher.poll_once(&engine).unwrap(),
        PollOutcome::Unchanged
    ));

    let (before, s, p, r) = session_with_sensitive_read(&engine);
    assert_eq!(before.decision, Decision::Forbid);
    assert!(!before.matched_policy_ids.is_empty());

    // A parse-invalid edit: rejected, previous bundle kept.
    write(&path, "this is not a policy at all");
    match watcher.poll_once(&engine).unwrap() {
        PollOutcome::Rejected { error, kept } => {
            assert!(matches!(error, PolicyError::Parse { .. }));
            assert_eq!(kept, PolicyVersion::INITIAL);
        }
        other => panic!("expected Rejected, got {other:?}"),
    }
    assert_eq!(engine.active_version(), PolicyVersion::INITIAL);

    // A schema-invalid (but syntactically valid) edit: also rejected.
    write(
        &path,
        "permit (principal, action, resource) when { context.nope == 1 };",
    );
    match watcher.poll_once(&engine).unwrap() {
        PollOutcome::Rejected { error, kept } => {
            assert!(matches!(error, PolicyError::Validation { .. }));
            assert_eq!(kept, PolicyVersion::INITIAL);
        }
        other => panic!("expected Rejected, got {other:?}"),
    }
    assert_eq!(engine.active_version(), PolicyVersion::INITIAL);

    // The existing session's verdict is bit-identical to before the failed
    // reloads (I-3), and a brand-new session decides the same way.
    let after = engine
        .evaluate(&s, &p, &r, tool_call("actions-mcp", "send_email", "42"))
        .unwrap();
    assert_eq!(after.decision, before.decision);
    assert_eq!(after.matched_policy_ids, before.matched_policy_ids);
    assert_eq!(after.outcome, before.outcome);
    assert_eq!(after.policy_version, before.policy_version);
    let fresh = engine
        .evaluate(
            &libdd_agent_policy::schema::SessionId::new("fresh").unwrap(),
            &p,
            &r,
            tool_call("actions-mcp", "send_email", "1"),
        )
        .unwrap();
    assert_eq!(fresh.decision, Decision::Permit); // no history yet
}

#[test]
fn rejected_content_is_debounced_but_a_fix_reloads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("policies.dw");
    write(&path, TRIFECTA);
    let engine = engine(TRIFECTA, fake_clock());
    let mut watcher = watcher(&path);
    assert!(matches!(
        watcher.poll_once(&engine).unwrap(),
        PollOutcome::Unchanged
    ));

    // Invalid content: rejected once ...
    write(&path, "garbage");
    assert!(matches!(
        watcher.poll_once(&engine).unwrap(),
        PollOutcome::Rejected { .. }
    ));
    // ... and polling the same invalid bytes again is Unchanged, not a
    // repeated rejection (the failed content is remembered).
    assert!(matches!(
        watcher.poll_once(&engine).unwrap(),
        PollOutcome::Unchanged
    ));
    assert_eq!(engine.active_version(), PolicyVersion::INITIAL);

    // Restoring a valid (different) policy reloads normally.
    write(&path, common::APPROVAL);
    assert!(matches!(
        watcher.poll_once(&engine).unwrap(),
        PollOutcome::Reloaded(_)
    ));
    assert_eq!(engine.active_version().as_u64(), 2);
}

#[test]
fn oversized_file_is_rejected_without_reading_it_into_the_engine() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("policies.dw");
    write(&path, TRIFECTA);
    let engine = engine(TRIFECTA, fake_clock());
    let mut watcher = watcher(&path);
    assert!(matches!(
        watcher.poll_once(&engine).unwrap(),
        PollOutcome::Unchanged
    ));

    let oversized = format!(
        "permit (principal, action, resource);\n{}",
        "x".repeat(MAX_POLICY_FILE_BYTES)
    );
    assert!(oversized.len() > MAX_POLICY_FILE_BYTES);
    write(&path, oversized);
    match watcher.poll_once(&engine).unwrap() {
        PollOutcome::Rejected { error, kept } => {
            assert!(matches!(error, PolicyError::PolicyTooLarge { .. }));
            assert_eq!(kept, PolicyVersion::INITIAL);
        }
        other => panic!("expected Rejected, got {other:?}"),
    }
    assert_eq!(engine.active_version(), PolicyVersion::INITIAL);
    // Oversized content is never baselined, so it reports Rejected on
    // every poll (it is still oversized).
    assert!(matches!(
        watcher.poll_once(&engine).unwrap(),
        PollOutcome::Rejected { .. }
    ));
}

#[test]
fn invalid_utf8_is_a_parse_rejection_and_keeps_the_previous_bundle() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("policies.dw");
    write(&path, TRIFECTA);
    let engine = engine(TRIFECTA, fake_clock());
    let mut watcher = watcher(&path);
    assert!(matches!(
        watcher.poll_once(&engine).unwrap(),
        PollOutcome::Unchanged
    ));

    // Invalid UTF-8 (a truncated multi-byte sequence).
    write(
        &path,
        b"permit (principal, action, resource);\n\xe6\x97\xa5\xe6".as_slice(),
    );
    match watcher.poll_once(&engine).unwrap() {
        PollOutcome::Rejected { error, kept } => {
            let detail = match &error {
                PolicyError::Parse { detail } => detail.clone(),
                other => panic!("expected Parse, got {other:?}"),
            };
            assert!(detail.contains("UTF-8"), "detail: {detail}");
            assert_eq!(kept, PolicyVersion::INITIAL);
        }
        other => panic!("expected Rejected, got {other:?}"),
    }
    assert_eq!(engine.active_version(), PolicyVersion::INITIAL);
    // The invalid bytes are remembered: same content again is Unchanged.
    assert!(matches!(
        watcher.poll_once(&engine).unwrap(),
        PollOutcome::Unchanged
    ));
}

#[test]
fn missing_file_reports_missing_and_keeps_the_previous_bundle() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("policies.dw");
    write(&path, TRIFECTA);
    let engine = engine(TRIFECTA, fake_clock());
    let mut watcher = watcher(&path);
    assert!(matches!(
        watcher.poll_once(&engine).unwrap(),
        PollOutcome::Unchanged
    ));

    let (before, s, p, r) = session_with_sensitive_read(&engine);
    fs::remove_file(&path).unwrap();
    assert!(matches!(
        watcher.poll_once(&engine).unwrap(),
        PollOutcome::Missing
    ));
    assert_eq!(engine.active_version(), PolicyVersion::INITIAL);
    assert!(matches!(
        watcher.poll_once(&engine).unwrap(),
        PollOutcome::Missing
    ));

    // Verdicts survive the missing file untouched.
    let after = engine
        .evaluate(&s, &p, &r, tool_call("actions-mcp", "send_email", "42"))
        .unwrap();
    assert_eq!(after.decision, before.decision);
    assert_eq!(after.matched_policy_ids, before.matched_policy_ids);

    // The file coming back with new content reloads normally.
    write(&path, EXPORT_REPORT_RESTRICTIVE);
    assert!(matches!(
        watcher.poll_once(&engine).unwrap(),
        PollOutcome::Reloaded(_)
    ));
}

#[test]
fn unreadable_file_surfaces_an_io_error_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    // Pointing the watcher at a directory: `metadata` succeeds (len 0) but
    // the read fails (EISDIR on Unix, EACCES-style on Windows), which is
    // the poll-level I/O failure path.
    let path = dir.path().to_path_buf();
    let engine = engine(TRIFECTA, fake_clock());
    let mut watcher = watcher(&path);
    let err = watcher.poll_once(&engine).unwrap_err();
    assert!(matches!(err, PolicyError::Io { .. }));
    assert_eq!(engine.active_version(), PolicyVersion::INITIAL);
}

#[cfg(feature = "watcher-tokio")]
#[tokio::test]
async fn async_loop_reloads_rejects_and_shuts_down_cleanly() {
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("policies.dw");
    fs::write(&path, EXPORT_REPORT_PERMISSIVE).unwrap();
    let engine = Arc::new(engine(EXPORT_REPORT_PERMISSIVE, fake_clock()));
    let mut config = WatcherConfig::new(&path);
    config.poll_interval_ms = 5;
    let watcher = libdd_agent_policy::watcher::PolicyWatcher::new(config);

    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(watcher.run(engine.clone(), async move {
        let _ = shutdown_rx.await;
    }));

    // The first poll (immediate) establishes the baseline at version 1.
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(engine.active_version().as_u64(), 1);

    // A valid edit is picked up within a few intervals.
    fs::write(&path, EXPORT_REPORT_RESTRICTIVE).unwrap();
    wait_for_version(&engine, 2, Duration::from_secs(5)).await;

    // An invalid edit must not bump the version nor kill the loop.
    fs::write(&path, "not a policy").unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(engine.active_version().as_u64(), 2);

    // The watcher is still alive: another valid edit reloads.
    fs::write(&path, EXPORT_REPORT_PERMISSIVE).unwrap();
    wait_for_version(&engine, 3, Duration::from_secs(5)).await;

    // Shutdown completes promptly and the loop returns.
    shutdown_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("loop exits within 1s")
        .expect("task join ok");
    assert_eq!(engine.active_version().as_u64(), 3);
}

/// Poll (cooperatively) until the engine's active version reaches `want`.
#[cfg(feature = "watcher-tokio")]
async fn wait_for_version(engine: &std::sync::Arc<PolicyEngine>, want: u64, timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    while engine.active_version().as_u64() < want {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for version {want}"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}
