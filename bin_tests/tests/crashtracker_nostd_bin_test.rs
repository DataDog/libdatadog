// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Integration tests for the no_std crashtracker collector.
//!
//! Mirrors the tests in `crashtracker_bin_test.rs` using the `crashtracker-nostd-test`
//! binary, which links `libdd-crashtracker` with `default-features = false,
//! features = ["collector"]` — triggering `#![no_std]` on the crate.
//!
//! **Excluded** (require std-gated features):
//! - Panic hook tests
//! - Collector-side multi-thread collection
//! - OTel thread context collection in the collector
//! - Sidecar/socket-based tests
//! - Allocation detection (LD_PRELOAD)
//! - Errors intake upload tests
//! - Thread limit / thread name tests

#![cfg(unix)]

use bin_tests::{
    BuildProfile,
    artifacts::{self, crashtracker_nostd_bin_test},
    fetch_built_artifacts,
    test_runner::{ValidatorFn, run_custom_crash_test},
    validation::PayloadValidator,
};
use serde_json::Value;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn nostd_binary_and_receiver(profile: BuildProfile) -> (std::path::PathBuf, std::path::PathBuf) {
    let nostd_bin = crashtracker_nostd_bin_test(profile);
    let receiver = artifacts::crashtracker_receiver(profile);
    let map = fetch_built_artifacts(&[&nostd_bin, &receiver]).unwrap();
    (map[&nostd_bin].clone(), map[&receiver].clone())
}

fn run_nostd_crash_test(
    profile: BuildProfile,
    mode: &str,
    crash_type: &str,
    validator: ValidatorFn,
) {
    let (bin_path, receiver_path) = nostd_binary_and_receiver(profile);
    let mode = mode.to_owned();
    let crash_type = crash_type.to_owned();

    run_custom_crash_test(
        &bin_path,
        move |cmd, fixtures| {
            cmd.arg(format!("file://{}", fixtures.crash_profile_path.display()))
                .arg(&receiver_path)
                .arg(&fixtures.output_dir)
                .arg(&mode)
                .arg(&crash_type);
        },
        validator,
    )
    .unwrap();
}

fn standard_validator(crash_type: &str) -> ValidatorFn {
    let crash_type = crash_type.to_owned();
    Box::new(move |payload, _fixtures| {
        PayloadValidator::new(payload).validate_counters()?;

        let sig_info = &payload["sig_info"];
        assert_siginfo_for_crash_type(sig_info, &crash_type);

        let error = &payload["error"];
        assert_error_message(&error["message"], sig_info);

        Ok(())
    })
}

fn assert_siginfo_for_crash_type(sig_info: &Value, crash_type: &str) {
    let expected_signal = match crash_type {
        "null_deref" | "raise_sigsegv" | "kill_sigsegv" => "SIGSEGV",
        "raise_sigabrt" | "kill_sigabrt" => "SIGABRT",
        "raise_sigbus" | "kill_sigbus" => "SIGBUS",
        "raise_sigill" | "kill_sigill" => "SIGILL",
        _ => return,
    };
    let actual = sig_info["si_signo_human_readable"]
        .as_str()
        .unwrap_or_default();
    assert!(
        actual.contains(expected_signal),
        "Expected signal {expected_signal}, got {actual}"
    );
}

fn assert_error_message(message: &Value, sig_info: &Value) {
    let expected = format!(
        "Process terminated with {} ({})",
        sig_info["si_code_human_readable"].as_str().unwrap(),
        sig_info["si_signo_human_readable"].as_str().unwrap()
    );
    assert_eq!(message.as_str().unwrap_or(""), expected);
}

// ---------------------------------------------------------------------------
// Macro for simple crash tests
// ---------------------------------------------------------------------------

macro_rules! nostd_crash_tests {
    ($(($test_name:ident, $profile:expr, $mode:expr, $crash_type:expr)),* $(,)?) => {
        $(
            #[test]
            #[cfg_attr(miri, ignore)]
            fn $test_name() {
                run_nostd_crash_test(
                    $profile,
                    $mode,
                    $crash_type,
                    standard_validator($crash_type),
                );
            }
        )*
    };
}

// ---------------------------------------------------------------------------
// Tests: Basic crashes (mirrors crash_tracking_tests! macro)
// ---------------------------------------------------------------------------

nostd_crash_tests! {
    // Basic null deref
    (nostd_debug, BuildProfile::Debug, "donothing", "null_deref"),
    (nostd_release, BuildProfile::Release, "donothing", "null_deref"),

    // Signal types via kill()
    (nostd_kill_sigabrt, BuildProfile::Release, "donothing", "kill_sigabrt"),
    (nostd_kill_sigill, BuildProfile::Release, "donothing", "kill_sigill"),
    (nostd_kill_sigbus, BuildProfile::Release, "donothing", "kill_sigbus"),
    (nostd_kill_sigsegv, BuildProfile::Release, "donothing", "kill_sigsegv"),

    // Signal types via raise()
    (nostd_raise_sigabrt, BuildProfile::Release, "donothing", "raise_sigabrt"),
    (nostd_raise_sigill, BuildProfile::Release, "donothing", "raise_sigill"),
    (nostd_raise_sigbus, BuildProfile::Release, "donothing", "raise_sigbus"),
    (nostd_raise_sigsegv, BuildProfile::Release, "donothing", "raise_sigsegv"),

    // Signal handling infrastructure
    (nostd_sigpipe, BuildProfile::Debug, "sigpipe", "null_deref"),
    (nostd_sigchld, BuildProfile::Debug, "sigchld", "null_deref"),
    (nostd_sigchld_exec, BuildProfile::Debug, "sigchld_exec", "null_deref"),
    (nostd_chained, BuildProfile::Release, "chained", "null_deref"),
    (nostd_fork, BuildProfile::Release, "fork", "null_deref"),
    (nostd_prechain_abort, BuildProfile::Release, "prechain_abort", "null_deref"),

    // Alt-stack configurations
    (nostd_sigstack, BuildProfile::Release, "donothing_sigstack", "null_deref"),
    (nostd_sigpipe_sigstack, BuildProfile::Release, "sigpipe_sigstack", "null_deref"),
    (nostd_sigchld_sigstack, BuildProfile::Release, "sigchld_sigstack", "null_deref"),
}

// ---------------------------------------------------------------------------
// Tests: Signal filters
// ---------------------------------------------------------------------------

nostd_crash_tests! {
    (nostd_signal_filter_skip_chain, BuildProfile::Release, "signal_filter_skip_and_chain", "null_deref"),
    (nostd_signal_filter_handled_return, BuildProfile::Release, "signal_filter_handled_return", "null_deref"),
    (nostd_signal_filter_reentrant, BuildProfile::Release, "signal_filter_reentrant", "null_deref"),
}

// ---------------------------------------------------------------------------
// Tests: Custom validation
// ---------------------------------------------------------------------------

/// /proc/self/maps present in crash report
#[test]
#[cfg_attr(miri, ignore)]
#[cfg(target_os = "linux")]
fn nostd_proc_self_maps() {
    run_nostd_crash_test(
        BuildProfile::Release,
        "donothing",
        "null_deref",
        Box::new(|payload, _| {
            let files = payload["files"]
                .as_object()
                .expect("files should be an object");
            assert!(files.contains_key("/proc/self/maps"));
            Ok(())
        }),
    );
}

/// Errno preserved across signal handler
#[test]
#[cfg_attr(miri, ignore)]
fn nostd_errno_preservation() {
    run_nostd_crash_test(
        BuildProfile::Release,
        "errno_preservation",
        "null_deref",
        Box::new(|_payload, fixtures| {
            let status_path = fixtures.output_dir.join("errno_status");
            let content = std::fs::read_to_string(&status_path).unwrap_or_else(|_| {
                panic!("errno_status file not found at {}", status_path.display())
            });
            assert_eq!(
                content, "PRESERVED",
                "errno should be preserved across crash handler"
            );
            Ok(())
        }),
    );
}

/// Counters present in crash report
#[test]
#[cfg_attr(miri, ignore)]
fn nostd_counters() {
    run_nostd_crash_test(
        BuildProfile::Release,
        "donothing",
        "null_deref",
        Box::new(|payload, _| {
            PayloadValidator::new(payload).validate_counters()?;
            Ok(())
        }),
    );
}

/// Metadata present and correct
#[test]
#[cfg_attr(miri, ignore)]
fn nostd_metadata() {
    run_nostd_crash_test(
        BuildProfile::Release,
        "donothing",
        "null_deref",
        Box::new(|payload, _| {
            let metadata = &payload["metadata"];
            assert_eq!(metadata["library_name"], "libdatadog");
            assert_eq!(metadata["library_version"], "1.0.0");
            assert_eq!(metadata["family"], "native");
            Ok(())
        }),
    );
}

/// Stacktrace present with frames
#[test]
#[cfg_attr(miri, ignore)]
fn nostd_stacktrace() {
    run_nostd_crash_test(
        BuildProfile::Release,
        "donothing",
        "null_deref",
        Box::new(|payload, _| {
            let stack = &payload["error"]["stack"];
            assert!(!stack.is_null(), "stack should be present");
            let frames = stack["frames"].as_array().expect("frames should be array");
            assert!(!frames.is_empty(), "should have at least one frame");
            Ok(())
        }),
    );
}

/// Ucontext (register dump) present
#[test]
#[cfg_attr(miri, ignore)]
fn nostd_ucontext() {
    run_nostd_crash_test(
        BuildProfile::Release,
        "donothing",
        "null_deref",
        Box::new(|payload, _| {
            let ucontext = &payload["ucontext"];
            assert!(!ucontext.is_null(), "ucontext should be present");
            let arch = ucontext["arch"].as_str().unwrap_or("");
            assert!(
                arch == "x86_64" || arch == "aarch64",
                "unexpected arch: {arch}"
            );
            Ok(())
        }),
    );
}

/// Procinfo (pid/tid) present
#[test]
#[cfg_attr(miri, ignore)]
fn nostd_procinfo() {
    run_nostd_crash_test(
        BuildProfile::Release,
        "donothing",
        "null_deref",
        Box::new(|payload, _| {
            let proc_info = &payload["proc_info"];
            assert!(!proc_info.is_null(), "proc_info should be present");
            assert!(proc_info["pid"].is_number(), "pid should be a number");
            Ok(())
        }),
    );
}

/// Runtime callback (frame variant) produces data
#[test]
#[cfg_attr(miri, ignore)]
fn nostd_runtime_callback_frame() {
    run_nostd_crash_test(
        BuildProfile::Release,
        "runtime_callback_frame",
        "null_deref",
        Box::new(|payload, _| {
            PayloadValidator::new(payload).validate_counters()?;
            let runtime_stack = &payload["experimental"]["runtime_stack"];
            assert!(!runtime_stack.is_null(), "runtime_stack should be present");
            Ok(())
        }),
    );
}

/// Runtime callback (string variant) produces data
#[test]
#[cfg_attr(miri, ignore)]
fn nostd_runtime_callback_string() {
    run_nostd_crash_test(
        BuildProfile::Release,
        "runtime_callback_string",
        "null_deref",
        Box::new(|payload, _| {
            PayloadValidator::new(payload).validate_counters()?;
            let runtime_stack = &payload["experimental"]["runtime_stack"];
            assert!(!runtime_stack.is_null(), "runtime_stack should be present");
            Ok(())
        }),
    );
}

/// Runtime callback with invalid UTF-8
#[test]
#[cfg_attr(miri, ignore)]
fn nostd_runtime_callback_invalid_utf8() {
    run_nostd_crash_test(
        BuildProfile::Release,
        "runtime_callback_frame_invalid_utf8",
        "null_deref",
        Box::new(|payload, _| {
            PayloadValidator::new(payload).validate_counters()?;
            let runtime_stack = &payload["experimental"]["runtime_stack"];
            assert!(!runtime_stack.is_null(), "runtime_stack should be present");
            Ok(())
        }),
    );
}

/// Unhandled exception reporting.
/// Unlike signal-based crashes, the process exits cleanly (code 0) after
/// reporting, so we can't use run_custom_crash_test which asserts non-success.
#[test]
#[cfg_attr(miri, ignore)]
fn nostd_unhandled_exception() {
    use bin_tests::test_runner::TestFixtures;
    use bin_tests::validation::read_and_parse_crash_payload;

    let (bin_path, receiver_path) = nostd_binary_and_receiver(BuildProfile::Release);
    let fixtures = TestFixtures::new().unwrap();

    let status = std::process::Command::new(&bin_path)
        .arg(format!("file://{}", fixtures.crash_profile_path.display()))
        .arg(&receiver_path)
        .arg(&fixtures.output_dir)
        .arg("unhandled_exception")
        .arg("null_deref")
        .status()
        .expect("Failed to run nostd binary");

    assert!(status.success(), "unhandled_exception mode should exit 0");

    let payload = read_and_parse_crash_payload(&fixtures.crash_profile_path).unwrap();
    let error = &payload["error"];
    assert!(!error.is_null(), "error should be present");
    let message = error["message"].as_str().unwrap_or("");
    assert!(
        message.contains("unhandled exception"),
        "message should mention unhandled exception, got: {message}"
    );
}

/// Tests that all-threads collection works via the RECEIVER when the collector
/// is no_std (collector-side emit_threads is gated behind std).
///
/// The no_std collector emits the basic crash report. The receiver (a separate
/// std process) does ptrace-based thread collection and adds error.threads.
#[test]
#[cfg(target_os = "linux")]
#[cfg_attr(miri, ignore)]
fn nostd_multi_thread_collection() {
    run_nostd_crash_test(
        BuildProfile::Release,
        "multi_thread_collection",
        "null_deref",
        Box::new(|payload, _fixtures| {
            let all_threads = payload["error"]["threads"]
                .as_array()
                .expect("error.threads should be a JSON array");
            assert!(
                all_threads.len() >= 3,
                "should have at least 3 threads (1 crashed + 2 workers); got {}",
                all_threads.len()
            );

            // Each thread should be well-formed
            for thread in all_threads {
                assert!(
                    thread["name"].is_string(),
                    "thread missing 'name': {thread:?}"
                );
                assert!(
                    thread["crashed"].is_boolean(),
                    "thread missing 'crashed': {thread:?}"
                );
                assert!(
                    thread["stack"].is_object(),
                    "thread missing 'stack': {thread:?}"
                );
            }

            // Exactly one crashed thread
            let crashed: Vec<_> = all_threads
                .iter()
                .filter(|t| t["crashed"].as_bool() == Some(true))
                .collect();
            assert_eq!(
                crashed.len(),
                1,
                "exactly one thread should have crashed=true"
            );

            // Both workers present by name
            let names: Vec<&str> = all_threads
                .iter()
                .filter_map(|t| t["name"].as_str())
                .collect();
            for expected in ["ct_worker_0", "ct_worker_1"] {
                assert!(
                    names.contains(&expected),
                    "Expected worker '{expected}' in threads; got: {names:?}"
                );
            }

            Ok(())
        }),
    );
}
