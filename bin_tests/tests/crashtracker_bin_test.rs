// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#![cfg(unix)]

use std::collections::HashMap;
use std::io::{BufWriter, Read, Write};
use std::path::Path;
use std::process;
use std::{fs, path::PathBuf};

use anyhow::Context;
use bin_tests::child_guard::KillOnDrop;
use bin_tests::http::read_http_request_body_from_unix_stream;
#[cfg(all(target_os = "linux", not(target_env = "musl")))]
use bin_tests::test_runner::run_crash_no_op;
use bin_tests::{
    ArtifactsBuild, BuildProfile,
    artifacts::{self, StandardArtifacts},
    fetch_built_artifacts,
    test_runner::{CrashTestConfig, ValidatorFn, run_crash_test_with_artifacts},
    test_types::{CrashType, TestMode},
    validation::PayloadValidator,
};
use libdd_crashtracker::{
    CrashtrackerConfiguration, Metadata, SiCodes, SigInfo, SignalNames, StackFrame,
    StacktraceCollection,
};
use serde_json::Value;

/// Macro to generate simple crash tracking tests using the new infrastructure.
/// This replaces 16+ nearly identical test functions with a single declaration.
macro_rules! crash_tracking_tests {
    ($(($test_name:ident, $profile:expr, $mode:expr, $crash_type:expr)),* $(,)?) => {
        $(
            #[test]
            #[cfg_attr(miri, ignore)]
            fn $test_name() {
                run_standard_crash_test_refactored($profile, $mode, $crash_type);
            }
        )*
    };
}

// Generate all simple crash tracking tests using the macro
crash_tracking_tests! {
    (test_crash_tracking_bin_debug, BuildProfile::Debug, TestMode::DoNothing, CrashType::NullDeref),
    (test_crash_tracking_bin_sigpipe, BuildProfile::Debug, TestMode::SigPipe, CrashType::NullDeref),
    (test_crash_tracking_bin_sigchld, BuildProfile::Debug, TestMode::SigChld, CrashType::NullDeref),
    (test_crash_tracking_bin_sigchld_exec, BuildProfile::Debug, TestMode::SigChldExec, CrashType::NullDeref),
    (test_crash_tracking_bin_sigstack, BuildProfile::Release, TestMode::DoNothingSigStack, CrashType::NullDeref),
    (test_crash_tracking_bin_sigpipe_sigstack, BuildProfile::Release, TestMode::SigPipeSigStack, CrashType::NullDeref),
    (test_crash_tracking_bin_sigchld_sigstack, BuildProfile::Release, TestMode::SigChldSigStack, CrashType::NullDeref),
    (test_crash_tracking_bin_chained, BuildProfile::Release, TestMode::Chained, CrashType::NullDeref),
    (test_crash_tracking_bin_fork, BuildProfile::Release, TestMode::Fork, CrashType::NullDeref),
    (test_crash_tracking_bin_kill_sigabrt, BuildProfile::Release, TestMode::DoNothing, CrashType::KillSigAbrt),
    (test_crash_tracking_bin_kill_sigill, BuildProfile::Release, TestMode::DoNothing, CrashType::KillSigIll),
    (test_crash_tracking_bin_kill_sigbus, BuildProfile::Release, TestMode::DoNothing, CrashType::KillSigBus),
    (test_crash_tracking_bin_kill_sigsegv, BuildProfile::Release, TestMode::DoNothing, CrashType::KillSigSegv),
    (test_crash_tracking_bin_raise_sigabrt, BuildProfile::Release, TestMode::DoNothing, CrashType::RaiseSigAbrt),
    (test_crash_tracking_bin_raise_sigill, BuildProfile::Release, TestMode::DoNothing, CrashType::RaiseSigIll),
    (test_crash_tracking_bin_raise_sigbus, BuildProfile::Release, TestMode::DoNothing, CrashType::RaiseSigBus),
    (test_crash_tracking_bin_raise_sigsegv, BuildProfile::Release, TestMode::DoNothing, CrashType::RaiseSigSegv),
    (test_crash_tracking_bin_prechain_sigabrt, BuildProfile::Release, TestMode::PrechainAbort, CrashType::NullDeref),
}

/// Standard crash test runner using the new refactored infrastructure.
/// This eliminates the need for the old `test_crash_tracking_bin` function.
fn run_standard_crash_test_refactored(
    profile: BuildProfile,
    mode: TestMode,
    crash_type: CrashType,
) {
    let config = CrashTestConfig::new(profile, mode, crash_type);
    let artifacts = StandardArtifacts::new(config.profile);
    let artifacts_map = fetch_built_artifacts(&artifacts.as_slice()).unwrap();

    let crash_type_str = crash_type.as_str();
    let validator: ValidatorFn = Box::new(move |payload, fixtures| {
        // Standard validations using the fluent API
        PayloadValidator::new(payload).validate_counters()?;

        // Validate siginfo and error message
        let sig_info = &payload["sig_info"];
        assert_siginfo_message(sig_info, crash_type_str);

        let error = &payload["error"];
        assert_error_message(&error["message"], sig_info);

        // Validate telemetry
        validate_telemetry(&fixtures.crash_telemetry_path, crash_type_str)?;

        Ok(())
    });

    run_crash_test_with_artifacts(&config, &artifacts_map, &artifacts, validator).unwrap();
}

// These tests below use the new infrastructure but require custom validation logic
// that doesn't fit the simple macro-generated pattern.

/// Validates that the crash report includes `/proc/self/maps` in the `files` section.
/// The collector child reads this from procfs (which reflects the crashing process's
/// memory layout thanks to fork-without-exec) and transmits it over the wire protocol.
#[test]
#[cfg(target_os = "linux")]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_bin_proc_self_maps() {
    let config = CrashTestConfig::new(
        BuildProfile::Release,
        TestMode::DoNothing,
        CrashType::NullDeref,
    );
    let artifacts = StandardArtifacts::new(config.profile);
    let artifacts_map = fetch_built_artifacts(&artifacts.as_slice()).unwrap();

    let validator: ValidatorFn = Box::new(|payload, _fixtures| {
        PayloadValidator::new(payload)
            .validate_counters()?
            .validate_proc_self_maps()?;
        Ok(())
    });

    run_crash_test_with_artifacts(&config, &artifacts_map, &artifacts, validator).unwrap();
}

#[test]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_bin_errno_preservation() {
    use bin_tests::modes::unix::test_016_errno_preservation::ERRNO_STATUS_FILENAME;

    let config = CrashTestConfig::new(
        BuildProfile::Release,
        TestMode::ErrnoPreservation,
        CrashType::NullDeref,
    );
    let artifacts = StandardArtifacts::new(config.profile);
    let artifacts_map = fetch_built_artifacts(&artifacts.as_slice()).unwrap();

    let validator: ValidatorFn = Box::new(|_payload, fixtures| {
        let status_path = fixtures.output_dir.join(ERRNO_STATUS_FILENAME);
        let content = fs::read_to_string(&status_path)
            .context("reading errno_status file; signal handler may not have written it")?;
        assert_eq!(
            content, "PRESERVED",
            "errno was not preserved across crashtracker signal handler (got {content:?})"
        );
        Ok(())
    });

    run_crash_test_with_artifacts(&config, &artifacts_map, &artifacts, validator).unwrap();
}

/// Runs a signal filter test mode: the app crashes with a null deref, then the validator checks
/// the report's signal and the status file written by the mode's chained handler.
fn run_signal_filter_test(mode: TestMode, expect_null_deref: bool, expected_status: &'static str) {
    use bin_tests::modes::unix::test_024_signal_filter_skip_and_chain::STATUS_FILENAME;

    let config = CrashTestConfig::new(BuildProfile::Release, mode, CrashType::NullDeref);
    let artifacts = StandardArtifacts::new(config.profile);
    let artifacts_map = fetch_built_artifacts(&artifacts.as_slice()).unwrap();

    let validator: ValidatorFn = Box::new(move |payload, fixtures| {
        PayloadValidator::new(payload).validate_counters()?;
        let sig_info = &payload["sig_info"];
        if expect_null_deref {
            assert_siginfo_message(sig_info, "null_deref");
        } else {
            assert_siginfo_message(sig_info, "raise_sigsegv");
            // On macOS, a SIGSEGV raised by a thread gets the si_code and si_addr of that thread's
            // last fault (here the null deref), so only check this on other platforms.
            #[cfg(not(target_os = "macos"))]
            assert!(
                sig_info["si_code_human_readable"] != "SEGV_MAPERR"
                    && sig_info["si_code_human_readable"] != "SEGV_ACCERR",
                "expected the report for the raised signal, got {sig_info:?}"
            );
        }
        let status_path = fixtures.output_dir.join(STATUS_FILENAME);
        let content = fs::read_to_string(&status_path)
            .context("reading signal filter status file; chained handler may not have run")?;
        assert_eq!(content, expected_status);
        Ok(())
    });

    run_crash_test_with_artifacts(&config, &artifacts_map, &artifacts, validator).unwrap();
}

#[test]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_bin_signal_filter_skip_and_chain() {
    run_signal_filter_test(
        TestMode::SignalFilterSkipAndChain,
        true,
        "FILTER_CALLS=2 CHAINED_CALLS=2",
    );
}

#[test]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_bin_signal_filter_handled_return() {
    run_signal_filter_test(
        TestMode::SignalFilterHandledReturn,
        true,
        "FILTER_CALLS=2 CHAINED_CALLS=1",
    );
}

#[test]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_bin_signal_filter_reentrant() {
    run_signal_filter_test(
        TestMode::SignalFilterReentrant,
        false,
        "FILTER_CALLS=1 IN_FILTER=1",
    );
}

#[test]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_bin_unhandled_exception() {
    let config = CrashTestConfig::new(
        BuildProfile::Release,
        TestMode::DoNothing,
        CrashType::UnhandledException,
    );
    let artifacts = StandardArtifacts::new(config.profile);
    let artifacts_map = fetch_built_artifacts(&artifacts.as_slice()).unwrap();

    let validator: ValidatorFn = Box::new(|payload, fixtures| {
        PayloadValidator::new(payload)
            .validate_counters()?
            .validate_error_kind("UnhandledException")?
            .validate_error_message_contains("Process was terminated due to an unhandled exception of type 'RuntimeException'. Message: \n an exception \n occured \n")?
            // The two frames emitted in the bin: test_function1 and test_function2
            .validate_callstack_functions(&["test_function1", "test_function2"])?;

        // Unhandled exceptions have no signal info
        let sig_info = &payload["sig_info"];
        assert!(
            sig_info.is_null()
                || sig_info.is_object() && sig_info.as_object().is_none_or(|m| m.is_empty()),
            "Expected no sig_info for unhandled exception, got: {sig_info:?}"
        );

        // Validate rest of telemetry
        validate_telemetry(&fixtures.crash_telemetry_path, "unhandled_exception")?;

        Ok(())
    });

    run_crash_test_with_artifacts(&config, &artifacts_map, &artifacts, validator).unwrap();
}

/// Tests that when a C `assert()` fails, the crash report contains the assertion
/// expression string in the error message.
#[test]
#[cfg(target_os = "linux")]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_bin_assert_fail() {
    let config = CrashTestConfig::new(
        BuildProfile::Release,
        TestMode::DoNothing,
        CrashType::AssertFail,
    );
    let artifacts = StandardArtifacts::new(config.profile);
    let artifacts_map = fetch_built_artifacts(&artifacts.as_slice()).unwrap();

    let validator: ValidatorFn = Box::new(|payload, fixtures| {
        PayloadValidator::new(payload)
            .validate_error_kind("UnixSignal")?
            .validate_error_message_contains("test_value > 0")?
            .validate_error_message_contains("trigger_c_assert")?;

        // Validate SIGABRT signal info
        let sig_info = &payload["sig_info"];
        let signo_hr = sig_info["si_signo_human_readable"].as_str().unwrap_or("");
        anyhow::ensure!(
            signo_hr.contains("SIGABRT"),
            "Expected SIGABRT in signal info, got: {signo_hr}"
        );

        validate_telemetry(&fixtures.crash_telemetry_path, "assert_fail")?;

        Ok(())
    });

    run_crash_test_with_artifacts(&config, &artifacts_map, &artifacts, validator).unwrap();
}

/// Tests that when `collect_all_threads` is enabled and the crash is reported via
/// `report_unhandled_exception`, the crash report contains entries in `error.threads`
/// for background threads with valid stack traces.
///
/// This verifies that `PR_SET_PTRACER` is correctly called in the unhandled exception
/// path so the receiver can ptrace the still-alive parent process.
///
/// Requires a Linux environment that permits ptrace attach.
#[test]
#[cfg(target_os = "linux")]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_bin_unhandled_exception_multi_thread() {
    let config = CrashTestConfig::new(
        BuildProfile::Release,
        TestMode::UnhandledExceptionMultiThread,
        CrashType::UnhandledException,
    )
    .with_env("DD_TEST_UNWIND_FROM_UCONTEXT", "1");
    let artifacts = StandardArtifacts::new(config.profile);
    let artifacts_map = fetch_built_artifacts(&artifacts.as_slice()).unwrap();

    let validator: ValidatorFn = Box::new(|payload, _fixtures| {
        PayloadValidator::new(payload)
            .validate_error_kind("UnhandledException")?
            .validate_error_message_contains(
                "Process was terminated due to an unhandled exception of type 'RuntimeException'",
            )?
            .validate_callstack_functions(&["test_function1", "test_function2"])?;

        assert!(
            payload["ucontext"].is_null(),
            "unhandled exception should not have a saved signal context"
        );

        let all_threads = payload["error"]["threads"]
            .as_array()
            .expect("error.threads should be a JSON array of thread objects");

        assert!(
            all_threads.len() >= 3,
            "error.threads should contain at least 3 threads (1 crashed + 2 workers); got {} in payload: {}",
            all_threads.len(),
            serde_json::to_string_pretty(payload).unwrap_or_default()
        );

        let thread_names: Vec<&str> = all_threads
            .iter()
            .map(|t| t["name"].as_str().unwrap_or("<none>"))
            .collect();

        let crashed_threads: Vec<_> = all_threads
            .iter()
            .filter(|t| t["crashed"].as_bool() == Some(true))
            .collect();
        assert_eq!(
            crashed_threads.len(),
            1,
            "exactly one thread should have crashed=true; got: {crashed_threads:?}"
        );

        for thread in all_threads {
            assert!(
                thread["name"].is_string(),
                "thread entry missing 'name': {thread:?}"
            );
            assert!(
                thread["crashed"].is_boolean(),
                "thread entry missing 'crashed': {thread:?}"
            );
            assert!(
                thread["stack"].is_object(),
                "thread entry missing 'stack': {thread:?}"
            );
        }

        for expected in ["ct_worker_0", "ct_worker_1"] {
            assert!(
                thread_names.contains(&expected),
                "Expected worker thread '{expected}' in error.threads; got: {thread_names:?}"
            );

            let worker = all_threads
                .iter()
                .find(|t| t["name"].as_str() == Some(expected))
                .unwrap_or_else(|| panic!("{expected} should be in threads"));

            let frames = worker["stack"]["frames"]
                .as_array()
                .unwrap_or_else(|| panic!("{expected} stack.frames should be an array"));

            assert!(
                !frames.is_empty(),
                "{expected} should have non-empty stack frames (ptrace should succeed with PR_SET_PTRACER)"
            );

            let worker_fn = if expected == "ct_worker_0" {
                "worker_fn_0"
            } else {
                "worker_fn_1"
            };
            let has_worker_frame = frames.iter().any(|f| {
                f["function"]
                    .as_str()
                    .map(|name| name.contains(worker_fn))
                    .unwrap_or(false)
            });
            assert!(
                has_worker_frame,
                "{expected} stack should contain a frame for '{worker_fn}' but got: {frames:?}"
            );
        }

        Ok(())
    });

    run_crash_test_with_artifacts(&config, &artifacts_map, &artifacts, validator).unwrap();
}

#[test]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_bin_runtime_callback_frame() {
    let config = CrashTestConfig::new(
        BuildProfile::Release,
        TestMode::RuntimeCallbackFrame,
        CrashType::NullDeref,
    );
    let artifacts = StandardArtifacts::new(config.profile);
    let artifacts_map = fetch_built_artifacts(&artifacts.as_slice()).unwrap();

    let validator: ValidatorFn = Box::new(|payload, fixtures| {
        PayloadValidator::new(payload).validate_counters()?;

        let sig_info = &payload["sig_info"];
        assert_siginfo_message(sig_info, "null_deref");

        let error = &payload["error"];
        assert_error_message(&error["message"], sig_info);

        validate_runtime_callback_frame_data(payload);
        validate_telemetry(&fixtures.crash_telemetry_path, "null_deref")?;

        Ok(())
    });

    run_crash_test_with_artifacts(&config, &artifacts_map, &artifacts, validator).unwrap();
}

/// Tests that when `collect_all_threads` is enabled, the crash report contains
/// entries in `error.threads` for all threads including the crashing thread.
///
/// The behavior (test_017_multi_thread_collection.rs) enables `collect_all_threads`,
/// spawns two named sleeping worker threads in `post()`, and then crashes the main thread.
///
/// Thread collection now happens in the receiver process using libunwind remote unwinding
/// via ptrace (_UPT_create / unw_init_remote / unw_step_remote). The parent process stays
/// alive until the receiver completes, guaranteeing threads are valid ptrace targets.
///
/// We verify:
///   - `error.threads` is a non-empty array of thread objects.
///   - Each thread entry is well-formed: `crashed`, `name`, and `stack` present.
///   - Exactly one thread has `crashed=true` (the crashing thread).
///   - Both worker threads are present by name (ct_worker_0, ct_worker_1).
///   - Each worker has their work frame in the stack trace.
///
/// Requires a Linux environment that permits ptrace attach.
#[test]
#[cfg(target_os = "linux")]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_multi_thread_collection() {
    let config = CrashTestConfig::new(
        BuildProfile::Release,
        TestMode::MultiThreadCollection,
        CrashType::NullDeref,
    );
    let artifacts = StandardArtifacts::new(config.profile);
    let artifacts_map = fetch_built_artifacts(&artifacts.as_slice()).unwrap();

    let validator: ValidatorFn = Box::new(|payload, _fixtures| {
        let all_threads = payload["error"]["threads"]
            .as_array()
            .expect("error.threads should be a JSON array of thread objects");
        assert!(
            all_threads.len() >= 3,
            "error.threads should contain at least 3 threads (1 crashed + 2 workers); got payload: {}",
            serde_json::to_string_pretty(payload).unwrap_or_default()
        );

        let thread_names: Vec<&str> = all_threads
            .iter()
            .map(|t| t["name"].as_str().unwrap_or("<none>"))
            .collect();

        let crashed_threads: Vec<_> = all_threads
            .iter()
            .filter(|t| t["crashed"].as_bool() == Some(true))
            .collect();
        assert_eq!(
            crashed_threads.len(),
            1,
            "exactly one thread should have crashed=true; got: {crashed_threads:?}"
        );

        for thread in all_threads {
            assert!(
                thread["name"].is_string(),
                "thread entry missing 'name': {thread:?}"
            );
            assert!(
                thread["crashed"].is_boolean(),
                "thread entry missing 'crashed': {thread:?}"
            );
            assert!(
                thread["stack"].is_object(),
                "thread entry missing 'stack': {thread:?}"
            );
        }

        for expected in ["ct_worker_0", "ct_worker_1"] {
            assert!(
                thread_names.contains(&expected),
                "Expected worker thread '{expected}' in error.threads; got: {thread_names:?}"
            );
        }

        for expected in ["ct_worker_0", "ct_worker_1"] {
            let worker = all_threads
                .iter()
                .find(|t| t["name"].as_str() == Some(expected))
                .unwrap_or_else(|| panic!("{expected} should be in threads"));

            let frames = worker["stack"]["frames"]
                .as_array()
                .unwrap_or_else(|| panic!("{expected} stack.frames should be an array"));

            let worker_fn = if expected == "ct_worker_0" {
                "worker_fn_0"
            } else {
                "worker_fn_1"
            };
            let has_worker_frame = frames.iter().any(|f| {
                f["function"]
                    .as_str()
                    .map(|name| name.contains(worker_fn))
                    .unwrap_or(false)
            });
            assert!(
                has_worker_frame,
                "{expected} stack should contain a frame for '{worker_fn}' but got: {frames:?}"
            );
        }

        // The receiver unwinds the crashing thread while it is parked inside our own
        // signal handler, so its raw stack starts inside libdatadog. Those frames are
        // trimmed back to the frame the kernel-saved registers point at, which is where
        // error.stack starts too.
        //
        // The remote unwind has to cross the signal trampoline to reach that frame, and
        // in some cases the trampoline carries no DWARF unwind info, so it stops short. There
        // is nothing to trim in that case and the receiver leaves the stack alone, so
        // only assert the invariant once the crash site is actually present.
        let crashed_frames = crashed_threads[0]["stack"]["frames"]
            .as_array()
            .expect("crashed thread stack.frames should be an array");
        let crash_site_ip = payload["error"]["stack"]["frames"]
            .as_array()
            .and_then(|frames| frames.first())
            .and_then(|frame| frame["ip"].as_str())
            .expect("error.stack should start at the faulting instruction");

        let reached_crash_site = crashed_frames
            .iter()
            .any(|frame| frame["ip"].as_str() == Some(crash_site_ip));

        if reached_crash_site {
            assert_eq!(
                crashed_frames
                    .first()
                    .and_then(|frame| frame["ip"].as_str()),
                Some(crash_site_ip),
                "crashed thread should start at the faulting instruction, like error.stack; got: {crashed_frames:?}"
            );

            for frame in crashed_frames {
                let Some(function) = frame["function"].as_str() else {
                    continue;
                };
                assert!(
                    !function.contains("libdd_crashtracker::collector"),
                    "crashed thread stack should not contain crashtracker collector frames, found '{function}' in: {crashed_frames:?}"
                );
            }
        }

        Ok(())
    });

    run_crash_test_with_artifacts(&config, &artifacts_map, &artifacts, validator).unwrap();
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn parse_hex_field(value: &Value) -> anyhow::Result<u64> {
    let text = value
        .as_str()
        .context("expected hexadecimal address string")?;
    Ok(u64::from_str_radix(
        text.strip_prefix("0x").unwrap_or(text),
        16,
    )?)
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn crashed_thread_frames(payload: &Value) -> anyhow::Result<&[Value]> {
    let threads = payload["error"]["threads"]
        .as_array()
        .context("error.threads should be an array")?;
    let crashed = threads
        .iter()
        .find(|thread| thread["crashed"].as_bool() == Some(true))
        .context("no crashed thread in error.threads")?;
    Ok(crashed["stack"]["frames"]
        .as_array()
        .context("crashed thread has no stack frames")?)
}

/// The test receiver substitutes a sentinel collector stack while retaining
/// the real crash context. The receiver must promote the saved-context unwind.
#[test]
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_bin_promotes_saved_context_stack() {
    let config = CrashTestConfig::new(
        BuildProfile::Debug,
        TestMode::MultiThreadCollection,
        CrashType::NullDeref,
    )
    .with_env("DD_TEST_UNWIND_FROM_UCONTEXT", "1")
    .with_env("DD_TEST_REPLACE_STACKTRACE", "1");
    let artifacts = StandardArtifacts::new(config.profile);
    let artifacts_map = fetch_built_artifacts(&artifacts.as_slice()).unwrap();

    let validator: ValidatorFn = Box::new(|payload, _fixtures| {
        let (ip_register, sp_register) = match payload["ucontext"]["arch"].as_str() {
            Some("x86_64") => ("rip", "rsp"),
            Some("aarch64") => ("pc", "sp"),
            other => anyhow::bail!("unsupported saved context architecture: {other:?}"),
        };
        let saved_ip = parse_hex_field(&payload["ucontext"]["registers"][ip_register])?;
        let saved_sp = parse_hex_field(&payload["ucontext"]["registers"][sp_register])?;

        let error_frames = payload["error"]["stack"]["frames"]
            .as_array()
            .context("error.stack.frames should be an array")?;
        anyhow::ensure!(
            error_frames.len() > 1,
            "saved-context unwind should contain multiple frames: {error_frames:?}"
        );
        anyhow::ensure!(
            parse_hex_field(&error_frames[0]["ip"])? == saved_ip
                && parse_hex_field(&error_frames[0]["sp"])? == saved_sp,
            "error.stack should start at the saved crash registers: {error_frames:?}"
        );
        anyhow::ensure!(
            error_frames.iter().any(|frame| frame["function"]
                .as_str()
                .is_some_and(|name| name.contains("cause_segfault"))),
            "symbolized crash stack should contain cause_segfault: {error_frames:?}"
        );
        anyhow::ensure!(
            !error_frames
                .iter()
                .any(|frame| frame["function"].as_str() == Some("collector_fallback_sentinel")),
            "receiver left the collector fallback stack in error.stack"
        );

        let crashed_frames = crashed_thread_frames(payload)?;
        let first = crashed_frames
            .first()
            .context("crashed thread stack is empty")?;
        anyhow::ensure!(
            parse_hex_field(&first["ip"])? == saved_ip
                && parse_hex_field(&first["sp"])? == saved_sp,
            "crashed thread stack should start at the saved crash registers: {crashed_frames:?}"
        );
        Ok(())
    });

    run_crash_test_with_artifacts(&config, &artifacts_map, &artifacts, validator).unwrap();
}

/// With in-process symbolization, the receiver must leave the collector's
/// named primary stack intact even while collecting remote thread stacks.
#[test]
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_bin_keeps_inprocess_symbols_with_saved_context() {
    let config = CrashTestConfig::new(
        BuildProfile::Debug,
        TestMode::MultiThreadCollection,
        CrashType::NullDeref,
    )
    .with_env("DD_TEST_UNWIND_FROM_UCONTEXT", "1")
    .with_env("DD_TEST_STACKTRACE_COLLECTION", "inprocess_symbols");
    let artifacts = StandardArtifacts::new(config.profile);
    let artifacts_map = fetch_built_artifacts(&artifacts.as_slice()).unwrap();

    let validator: ValidatorFn = Box::new(|payload, _fixtures| {
        let error_frames = payload["error"]["stack"]["frames"]
            .as_array()
            .context("error.stack.frames should be an array")?;
        anyhow::ensure!(
            error_frames.iter().any(|frame| frame["function"]
                .as_str()
                .is_some_and(|name| name.contains("cause_segfault"))),
            "collector's in-process function name was lost: {error_frames:?}"
        );
        anyhow::ensure!(
            !crashed_thread_frames(payload)?.is_empty(),
            "remote crashed-thread stack should still be collected"
        );
        Ok(())
    });

    run_crash_test_with_artifacts(&config, &artifacts_map, &artifacts, validator).unwrap();
}

/// Spawns default max threads and verifies the crash report contains all of them.
#[test]
#[cfg(target_os = "linux")]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_thread_limit() {
    const THREAD_COUNT: usize = libdd_crashtracker::default_max_threads();

    let config = CrashTestConfig::new(
        BuildProfile::Release,
        TestMode::ThreadLimit,
        CrashType::NullDeref,
    );
    let artifacts = StandardArtifacts::new(config.profile);
    let artifacts_map = fetch_built_artifacts(&artifacts.as_slice()).unwrap();

    let validator: ValidatorFn = Box::new(move |payload, _fixtures| {
        let thread_array = payload["error"]["threads"]
            .as_array()
            .expect("error.threads should be a JSON array of thread objects");

        let log_messages = payload["log_messages"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str())
                    .collect::<Vec<_>>()
                    .join("\n  ")
            })
            .unwrap_or_default();

        assert!(
            thread_array.len() == THREAD_COUNT,
            "expected {} thread entries ({THREAD_COUNT} workers), got {}\n\
             log_messages:\n  {log_messages}\n\
             incomplete: {:?}\n\
             counters: {:?}",
            THREAD_COUNT,
            thread_array.len(),
            payload["incomplete"],
            payload["counters"],
        );

        let crashed_threads: Vec<_> = thread_array
            .iter()
            .filter(|t| t["crashed"].as_bool() == Some(true))
            .collect();
        assert_eq!(
            crashed_threads.len(),
            1,
            "exactly one thread should have crashed=true; got: {crashed_threads:?}"
        );

        for thread in thread_array {
            assert!(
                thread["name"].is_string(),
                "thread entry missing 'name': {thread:?}"
            );
            assert!(
                thread["crashed"].is_boolean(),
                "thread entry missing 'crashed': {thread:?}"
            );
            assert!(
                thread["stack"].is_object(),
                "thread entry missing 'stack': {thread:?}"
            );
        }

        Ok(())
    });

    run_crash_test_with_artifacts(&config, &artifacts_map, &artifacts, validator).unwrap();
}

/// Poll for a Unix socket file to appear on disk, indicating the receiver has bound it.
/// Returns true if the socket appeared within the deadline, false on timeout.
#[cfg(target_os = "linux")]
fn wait_for_socket(path: &str, timeout: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if Path::new(path).exists() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    false
}

/// Wait for a child process to exit within a timeout. If it doesn't exit in time,
/// kill it and return the exit status.
#[cfg(unix)]
fn wait_or_kill(child: &mut process::Child, timeout: std::time::Duration) -> process::ExitStatus {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    return child.wait().unwrap();
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(_) => {
                let _ = child.kill();
                return child.wait().unwrap();
            }
        }
    }
}

/// Tests that a basic crash report is generated correctly when using a sidecar-style
/// Unix socket receiver. The receiver is a separate long-lived process that the
/// crash handler connects to through a Unix socket.
#[test]
#[cfg(target_os = "linux")]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_sidecar_basic() {
    const RECEIVER_TIMEOUT_MS: &str = "15000";
    const RECEIVER_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

    let profile = BuildProfile::Release;
    let socket_receiver = artifacts::crashtracker_unix_socket_receiver(profile);
    let artifacts = StandardArtifacts::new(profile);
    let all_artifacts: Vec<&ArtifactsBuild> = vec![
        &artifacts.crashtracker_bin,
        &artifacts.crashtracker_receiver,
        &socket_receiver,
    ];
    let artifacts_map = fetch_built_artifacts(&all_artifacts).unwrap();

    let fixtures = bin_tests::test_runner::TestFixtures::new().unwrap();
    let socket_path = fixtures.output_dir.join("crashtracker.sock");
    let socket_path_str = socket_path.to_str().unwrap();

    // Spawn the sidecar receiver listening on the Unix socket. The guard kills it if the
    // test fails before `wait_or_kill`, so it can't outlive the test.
    let mut receiver_proc = KillOnDrop::new(
        process::Command::new(&artifacts_map[&socket_receiver])
            .arg(socket_path_str)
            .env("DD_CRASHTRACKER_RECEIVER_TIMEOUT_MS", RECEIVER_TIMEOUT_MS)
            .spawn()
            .unwrap(),
    );

    // Wait for the receiver to bind the socket before launching the crash app
    assert!(
        wait_for_socket(socket_path_str, std::time::Duration::from_secs(5)),
        "Sidecar receiver did not bind socket within timeout"
    );

    let mut cmd = process::Command::new(&artifacts_map[&artifacts.crashtracker_bin]);
    cmd.arg(format!("file://{}", fixtures.crash_profile_path.display()))
        .arg(&artifacts_map[&artifacts.crashtracker_receiver])
        .arg(&fixtures.output_dir)
        .arg(TestMode::SidecarDoNothing.as_str())
        .arg(CrashType::NullDeref.as_str())
        .env("DD_TEST_UNIX_SOCKET_PATH", socket_path_str)
        .env("DD_CRASHTRACKER_RECEIVER_TIMEOUT_MS", RECEIVER_TIMEOUT_MS);

    let mut child = cmd.spawn().unwrap();
    let exit_status = child.wait().unwrap();

    assert!(
        !exit_status.success(),
        "Expected crash test to exit with failure (signal), got: {exit_status:?}"
    );

    // Wait for the receiver with a timeout to avoid hanging if it never got a connection
    let receiver_status = wait_or_kill(&mut receiver_proc, RECEIVER_WAIT_TIMEOUT);
    assert!(
        receiver_status.success(),
        "Sidecar receiver exited with error: {receiver_status:?}"
    );

    // Validate the crash report
    let crash_payload =
        bin_tests::validation::read_and_parse_crash_payload(&fixtures.crash_profile_path).unwrap();

    PayloadValidator::new(&crash_payload)
        .validate_counters()
        .unwrap();

    assert!(
        crash_payload["error"]["message"].is_string(),
        "error.message should be present in sidecar crash report"
    );
}

/// Tests that collect_all_threads works with a sidecar (Unix socket) receiver.
/// This exercises the SO_PEERCRED path in crash_handler.rs that resolves the
/// receiver PID for PR_SET_PTRACER when receiver.handle.pid is None.
#[test]
#[cfg(target_os = "linux")]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_sidecar_multi_thread_collection() {
    const RECEIVER_TIMEOUT_MS: &str = "15000";
    const RECEIVER_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

    let profile = BuildProfile::Release;
    let socket_receiver = artifacts::crashtracker_unix_socket_receiver(profile);
    let artifacts = StandardArtifacts::new(profile);
    let all_artifacts: Vec<&ArtifactsBuild> = vec![
        &artifacts.crashtracker_bin,
        &artifacts.crashtracker_receiver,
        &socket_receiver,
    ];
    let artifacts_map = fetch_built_artifacts(&all_artifacts).unwrap();

    let fixtures = bin_tests::test_runner::TestFixtures::new().unwrap();
    let socket_path = fixtures.output_dir.join("crashtracker.sock");
    let socket_path_str = socket_path.to_str().unwrap();

    // Spawn the sidecar receiver listening on the Unix socket. The guard kills it if the
    // test fails before `wait_or_kill`, so it can't outlive the test.
    let mut receiver_proc = KillOnDrop::new(
        process::Command::new(&artifacts_map[&socket_receiver])
            .arg(socket_path_str)
            .env("DD_CRASHTRACKER_RECEIVER_TIMEOUT_MS", RECEIVER_TIMEOUT_MS)
            .spawn()
            .unwrap(),
    );

    // Wait for the receiver to bind the socket before launching the crash app
    assert!(
        wait_for_socket(socket_path_str, std::time::Duration::from_secs(5)),
        "Sidecar receiver did not bind socket within timeout"
    );

    let mut cmd = process::Command::new(&artifacts_map[&artifacts.crashtracker_bin]);
    cmd.arg(format!("file://{}", fixtures.crash_profile_path.display()))
        .arg(&artifacts_map[&artifacts.crashtracker_receiver])
        .arg(&fixtures.output_dir)
        .arg(TestMode::SidecarMultiThreadCollection.as_str())
        .arg(CrashType::NullDeref.as_str())
        .env("DD_TEST_UNIX_SOCKET_PATH", socket_path_str)
        .env("DD_TEST_RECEIVER_PID", receiver_proc.id().to_string())
        .env("DD_CRASHTRACKER_RECEIVER_TIMEOUT_MS", RECEIVER_TIMEOUT_MS);

    let mut child = cmd.spawn().unwrap();
    let exit_status = child.wait().unwrap();

    assert!(
        !exit_status.success(),
        "Expected crash test to exit with failure (signal), got: {exit_status:?}"
    );

    // Wait for the receiver with a timeout to avoid hanging if it never got a connection
    let receiver_status = wait_or_kill(&mut receiver_proc, RECEIVER_WAIT_TIMEOUT);
    assert!(
        receiver_status.success(),
        "Sidecar receiver exited with error: {receiver_status:?}"
    );

    // Validate the crash report
    let crash_payload =
        bin_tests::validation::read_and_parse_crash_payload(&fixtures.crash_profile_path).unwrap();

    let all_threads = crash_payload["error"]["threads"].as_array();
    assert!(
        all_threads.is_some(),
        "error.threads should be a JSON array; got: {:?}",
        crash_payload["error"]["threads"]
    );
    let all_threads = all_threads.unwrap();

    assert!(
        all_threads.len() >= 3,
        "error.threads should have at least 3 entries (1 crashed + 2 workers, sidecar multi-thread); got {}: {}",
        all_threads.len(),
        serde_json::to_string_pretty(&crash_payload).unwrap_or_default()
    );

    let thread_names: Vec<&str> = all_threads
        .iter()
        .map(|t| t["name"].as_str().unwrap_or("<none>"))
        .collect();

    for expected in ["ct_worker_0", "ct_worker_1"] {
        assert!(
            thread_names.contains(&expected),
            "Expected worker thread '{expected}' in error.threads; got: {thread_names:?}"
        );
    }

    // Verify worker threads have non-empty stacks (proving SO_PEERCRED + PR_SET_PTRACER works)
    for expected in ["ct_worker_0", "ct_worker_1"] {
        let worker = all_threads
            .iter()
            .find(|t| t["name"].as_str() == Some(expected));
        assert!(
            worker.is_some(),
            "{expected} should be in error.threads; got: {thread_names:?}"
        );
        let worker = worker.unwrap();

        let frames = worker["stack"]["frames"].as_array();
        assert!(
            frames.is_some(),
            "{expected} stack.frames should be an array; got: {:?}",
            worker["stack"]
        );
        let frames = frames.unwrap();

        assert!(
            !frames.is_empty(),
            "{expected} should have non-empty stack frames (sidecar ptrace via SO_PEERCRED); \
             got empty stack. This indicates PR_SET_PTRACER was not called correctly."
        );

        let worker_fn = if expected == "ct_worker_0" {
            "worker_fn_0"
        } else {
            "worker_fn_1"
        };
        let has_worker_frame = frames.iter().any(|f| {
            f["function"]
                .as_str()
                .map(|name| name.contains(worker_fn))
                .unwrap_or(false)
        });
        assert!(
            has_worker_frame,
            "{expected} stack should contain '{worker_fn}' frame but got: {frames:?}"
        );
    }
}

#[test]
#[cfg(target_os = "linux")]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_thread_name() {
    let config = CrashTestConfig::new(
        BuildProfile::Release,
        TestMode::DoNothing,
        CrashType::NullDeref,
    );
    let artifacts = StandardArtifacts::new(config.profile);
    let artifacts_map = fetch_built_artifacts(&artifacts.as_slice()).unwrap();

    let validator: ValidatorFn = Box::new(|payload, _fixtures| {
        let error = &payload["error"];
        let thread_name = error["thread_name"]
            .as_str()
            .expect("thread_name should be present");
        assert!(
            !thread_name.trim().is_empty(),
            "thread_name should not be empty: {thread_name:?}"
        );
        assert!(
            // Cutting `crashtracker_bin_test` to `crashtracker_bin` because linux
            // thread name is limited to 15 characters
            thread_name.contains("crashtracker_bi"),
            "thread_name should contain binary name: {thread_name:?}"
        );

        Ok(())
    });

    run_crash_test_with_artifacts(&config, &artifacts_map, &artifacts, validator).unwrap();
}

#[test]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_bin_runtime_callback_string() {
    let config = CrashTestConfig::new(
        BuildProfile::Release,
        TestMode::RuntimeCallbackString,
        CrashType::NullDeref,
    );
    let artifacts = StandardArtifacts::new(config.profile);
    let artifacts_map = fetch_built_artifacts(&artifacts.as_slice()).unwrap();

    let validator: ValidatorFn = Box::new(|payload, fixtures| {
        PayloadValidator::new(payload).validate_counters()?;

        let sig_info = &payload["sig_info"];
        assert_siginfo_message(sig_info, "null_deref");

        let error = &payload["error"];
        assert_error_message(&error["message"], sig_info);

        validate_runtime_callback_string_data(payload);
        validate_telemetry(&fixtures.crash_telemetry_path, "null_deref")?;

        Ok(())
    });

    run_crash_test_with_artifacts(&config, &artifacts_map, &artifacts, validator).unwrap();
}

#[test]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_bin_no_runtime_callback() {
    let config = CrashTestConfig::new(
        BuildProfile::Release,
        TestMode::DoNothing,
        CrashType::NullDeref,
    );
    let artifacts = StandardArtifacts::new(config.profile);
    let artifacts_map = fetch_built_artifacts(&artifacts.as_slice()).unwrap();

    let validator: ValidatorFn = Box::new(|payload, fixtures| {
        PayloadValidator::new(payload).validate_counters()?;

        let sig_info = &payload["sig_info"];
        assert_siginfo_message(sig_info, "null_deref");

        let error = &payload["error"];
        assert_error_message(&error["message"], sig_info);

        validate_no_runtime_callback_data(payload);
        validate_telemetry(&fixtures.crash_telemetry_path, "null_deref")?;

        Ok(())
    });

    run_crash_test_with_artifacts(&config, &artifacts_map, &artifacts, validator).unwrap();
}

#[test]
#[cfg_attr(miri, ignore)]
#[cfg(all(target_os = "linux", not(target_env = "musl")))]
fn test_collector_no_allocations_stacktrace_modes() {
    for env_value in [
        "disabled",
        "without_symbols",
        "receiver_symbols",
        "inprocess_symbols",
    ] {
        // Per-case paths in a fresh temp dir: no shared /tmp file between concurrent runs.
        let dir = tempfile::tempdir().unwrap();
        let detector_log_path = dir.path().join("preload_detector.log");
        let marked_path = dir.path().join("preload_collector_marked");
        let detector_log = detector_log_path.to_str().unwrap();
        let marked = marked_path.to_str().unwrap();

        let config = CrashTestConfig::new(
            BuildProfile::Release,
            TestMode::RuntimePreloadLogger,
            CrashType::NullDeref,
        )
        .with_env("DD_TEST_STACKTRACE_COLLECTION", env_value)
        .with_env("DD_PRELOAD_DETECTOR_LOG", detector_log)
        .with_env("DD_PRELOAD_MARKED_FILE", marked);

        let exit_status = run_crash_no_op(&config).unwrap();

        // The app must die of its own SIGSEGV. A detector abort in the crashing process shows up
        // as SIGABRT, even if the detector could not write its log.
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            exit_status.signal(),
            Some(libc::SIGSEGV),
            "Expected the null deref to kill the app for mode {env_value}, got {exit_status:?}"
        );
        // Without this, a missing LD_PRELOAD or an unmarked collector would pass silently.
        assert!(
            marked_path.exists(),
            "Preload detector was not armed for mode {env_value}: the collector never called \
             dd_preload_logger_mark_collector (is LD_PRELOAD of libpreload_logger.so in effect?)"
        );
        let log = fs::read(&detector_log_path).ok();
        assert!(
            log.is_none(),
            "Did not expect allocation detection log for mode {env_value}: {}",
            String::from_utf8_lossy(&log.unwrap_or_default())
        );
    }
}

#[test]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_bin_runtime_callback_frame_invalid_utf8() {
    let config = CrashTestConfig::new(
        BuildProfile::Release,
        TestMode::RuntimeCallbackFrameInvalidUtf8,
        CrashType::NullDeref,
    );
    let artifacts = StandardArtifacts::new(config.profile);
    let artifacts_map = fetch_built_artifacts(&artifacts.as_slice()).unwrap();

    let validator: ValidatorFn = Box::new(|payload, fixtures| {
        PayloadValidator::new(payload).validate_counters()?;

        let sig_info = &payload["sig_info"];
        assert_siginfo_message(sig_info, "null_deref");

        let error = &payload["error"];
        assert_error_message(&error["message"], sig_info);

        validate_runtime_callback_frame_invalid_utf8_data(payload);
        validate_telemetry(&fixtures.crash_telemetry_path, "null_deref")?;

        Ok(())
    });

    run_crash_test_with_artifacts(&config, &artifacts_map, &artifacts, validator).unwrap();
}

#[test]
#[cfg_attr(miri, ignore)]
fn test_crash_ping_timing_and_content() {
    // This test is identical to the simple donothing test
    run_standard_crash_test_refactored(
        BuildProfile::Release,
        TestMode::DoNothing,
        CrashType::NullDeref,
    );
}

#[test]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_errors_intake_upload() {
    let config = CrashTestConfig::new(
        BuildProfile::Release,
        TestMode::DoNothing,
        CrashType::NullDeref,
    )
    .with_env("DD_CRASHTRACKING_ERRORS_INTAKE_ENABLED", "true");

    let artifacts = StandardArtifacts::new(config.profile);
    let artifacts_map = fetch_built_artifacts(&artifacts.as_slice()).unwrap();

    let validator: ValidatorFn = Box::new(|_payload, fixtures| {
        let errors_intake_path = fixtures.crash_profile_path.with_extension("errors");
        assert!(
            errors_intake_path.exists(),
            "Errors intake file should be created at {}",
            errors_intake_path.display()
        );

        let errors_intake_content =
            fs::read(&errors_intake_path).context("reading errors intake payload")?;

        assert_errors_intake_payload(&errors_intake_content, "null_deref");
        validate_telemetry(&fixtures.crash_telemetry_path, "null_deref")?;

        Ok(())
    });

    run_crash_test_with_artifacts(&config, &artifacts_map, &artifacts, validator).unwrap();
}

#[test]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_errors_intake_crash_ping() {
    let config = CrashTestConfig::new(
        BuildProfile::Release,
        TestMode::DoNothing,
        CrashType::NullDeref,
    )
    .with_env("DD_CRASHTRACKING_ERRORS_INTAKE_ENABLED", "true");

    let artifacts = StandardArtifacts::new(config.profile);
    let artifacts_map = fetch_built_artifacts(&artifacts.as_slice()).unwrap();

    let validator: ValidatorFn = Box::new(|_payload, fixtures| {
        let errors_intake_path = fixtures.crash_profile_path.with_extension("errors");
        assert!(errors_intake_path.exists());

        let errors_intake_content =
            fs::read(&errors_intake_path).context("reading errors intake payload")?;

        assert_errors_intake_payload(&errors_intake_content, "null_deref");
        validate_telemetry(&fixtures.crash_telemetry_path, "null_deref")?;

        Ok(())
    });

    run_crash_test_with_artifacts(&config, &artifacts_map, &artifacts, validator).unwrap();
}

/// Validates that the errors intake payload correctly inherits fields from the crash info payload.
/// Both payloads are written to file during the same crash, so we can compare them directly.
#[test]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_errors_intake_crash_info_parity() {
    let config = CrashTestConfig::new(
        BuildProfile::Release,
        TestMode::DoNothing,
        CrashType::NullDeref,
    )
    .with_env("DD_CRASHTRACKING_ERRORS_INTAKE_ENABLED", "true");

    let artifacts = StandardArtifacts::new(config.profile);
    let artifacts_map = fetch_built_artifacts(&artifacts.as_slice()).unwrap();

    let validator: ValidatorFn = Box::new(|crash_info_payload, fixtures| {
        let errors_intake_path = fixtures.crash_profile_path.with_extension("errors");
        assert!(
            errors_intake_path.exists(),
            "Errors intake file should exist at {}",
            errors_intake_path.display()
        );

        let errors_intake_content =
            fs::read(&errors_intake_path).context("reading errors intake payload")?;
        let errors_payload: Value = serde_json::from_slice(&errors_intake_content)
            .context("deserializing errors intake payload")?;

        // Errors intake should use crash_info.error.message when present,
        // otherwise fall back to signal-derived message
        let crash_info_message = &crash_info_payload["error"]["message"];
        let errors_message = &errors_payload["error"]["message"];
        if crash_info_message.is_string() {
            assert_eq!(
                errors_message, crash_info_message,
                "errors intake message should inherit crash_info.error.message"
            );
        } else {
            assert!(
                errors_message.is_string(),
                "errors intake should have a fallback message"
            );
            assert!(
                errors_message
                    .as_str()
                    .unwrap()
                    .contains("Process terminated"),
                "fallback message should describe the signal"
            );
        }

        let crash_info_thread_name = &crash_info_payload["error"]["thread_name"];
        let errors_thread_name = &errors_payload["error"]["thread_name"];
        assert_eq!(
            errors_thread_name, crash_info_thread_name,
            "errors intake thread_name should match crash_info"
        );

        // error_type: signal name when sig_info present, ErrorKind otherwise
        let errors_type = errors_payload["error"]["type"]
            .as_str()
            .expect("errors intake should have error.type");
        if crash_info_payload["sig_info"].is_object()
            && crash_info_payload["sig_info"]["si_signo_human_readable"].is_string()
        {
            let signal_name = crash_info_payload["sig_info"]["si_signo_human_readable"]
                .as_str()
                .unwrap();
            assert_eq!(
                errors_type, signal_name,
                "errors intake type should be signal name when sig_info is present"
            );
        } else {
            let crash_info_kind = crash_info_payload["error"]["kind"]
                .as_str()
                .expect("crash_info should have error.kind");
            assert_eq!(
                errors_type, crash_info_kind,
                "errors intake type should equal crash_info ErrorKind when no sig_info"
            );
        }

        // os_info parity
        assert_eq!(
            errors_payload["os_info"], crash_info_payload["os_info"],
            "errors intake os_info should match crash_info os_info"
        );

        // proc_info parity
        assert_eq!(
            errors_payload["proc_info"], crash_info_payload["proc_info"],
            "errors intake proc_info should match crash_info proc_info"
        );

        // sig_info parity
        assert_eq!(
            errors_payload["sig_info"], crash_info_payload["sig_info"],
            "errors intake sig_info should match crash_info sig_info"
        );

        // files parity
        let crash_info_files = &crash_info_payload["files"];
        let errors_files = &errors_payload["files"];
        if crash_info_files.is_object()
            && crash_info_files.as_object().is_some_and(|m| !m.is_empty())
        {
            assert_eq!(
                errors_files, crash_info_files,
                "errors intake files should match crash_info files"
            );
        }

        // stack parity
        let crash_info_stack = &crash_info_payload["error"]["stack"];
        let errors_stack = &errors_payload["error"]["stack"];
        if crash_info_stack.is_object() {
            let crash_frames = &crash_info_stack["frames"];
            let errors_frames = &errors_stack["frames"];
            if crash_frames.is_array()
                && crash_frames
                    .as_array()
                    .is_some_and(|frames| !frames.is_empty())
            {
                assert!(
                    errors_frames.is_array(),
                    "errors intake should have stack frames when crash_info does"
                );
                assert_eq!(
                    errors_frames.as_array().map(|f| f.len()),
                    crash_frames.as_array().map(|f| f.len()),
                    "errors intake frame count should match crash_info"
                );
            }
        }

        // fingerprint parity
        assert_eq!(
            errors_payload["error"]["fingerprint"], crash_info_payload["fingerprint"],
            "errors intake fingerprint should match crash_info fingerprint"
        );

        // experimental parity
        if crash_info_payload["experimental"].is_object() {
            assert_eq!(
                errors_payload["error"]["experimental"], crash_info_payload["experimental"],
                "errors intake experimental should match crash_info experimental"
            );
        }

        // ucontext parity
        if crash_info_payload["ucontext"].is_object() {
            assert_eq!(
                errors_payload["ucontext"], crash_info_payload["ucontext"],
                "errors intake ucontext should match crash_info ucontext"
            );
        }

        Ok(())
    });

    run_crash_test_with_artifacts(&config, &artifacts_map, &artifacts, validator).unwrap();
}

/// Telemetry and errors intake uploads over a Unix socket, through an explicit `unix://`
/// endpoint pointing at a mock agent in the test's temp dir. Needs no special permissions, so
/// it runs everywhere (unlike the agent auto-detection variant below).
#[test]
#[cfg_attr(miri, ignore)]
#[cfg(unix)]
fn test_crash_tracking_errors_intake_uds_endpoint() {
    test_crash_tracking_bin_with_errors_intake_uds(
        BuildProfile::Release,
        "donothing",
        "null_deref",
        UdsAgent::ExplicitEndpoint,
    );
}

/// Same as [`test_crash_tracking_errors_intake_uds_endpoint`], but with no endpoint so the
/// crashtracker auto-detects the agent socket at its hard-coded default path.
#[test]
#[ignore = "needs write access to /var/run/datadog (agent UDS auto-detection)"]
#[cfg(unix)]
fn test_crash_tracking_errors_intake_uds_socket() {
    test_crash_tracking_bin_with_errors_intake_uds(
        BuildProfile::Release,
        "donothing",
        "null_deref",
        UdsAgent::AutoDetected,
    );
}

#[test]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_bin_panic() {
    test_crash_tracking_app("panic");
}

#[test]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_bin_segfault() {
    test_crash_tracking_app("segfault");
}

fn test_crash_tracking_app(crash_type: &str) {
    use bin_tests::test_runner::run_custom_crash_test;

    // Set up custom artifacts: receiver + crashing_test_app with panic=abort
    let crashtracker_receiver = artifacts::crashtracker_receiver(BuildProfile::Release);
    let crashing_app = artifacts::crashing_app(BuildProfile::PanicAbort);

    let artifacts_map = fetch_built_artifacts(&[&crashtracker_receiver, &crashing_app]).unwrap();

    // Create validator based on crash type
    let crash_type_owned = crash_type.to_owned();
    let validator: ValidatorFn = Box::new(move |payload, fixtures| {
        let sig_info = &payload["sig_info"];
        let error = &payload["error"];

        match crash_type_owned.as_str() {
            "panic" => {
                let message = error["message"].as_str().unwrap();
                assert!(
                    message.contains("Process panicked with message")
                        && message.contains("program panicked"),
                    "Expected panic message to contain 'Process panicked with message' and 'program panicked', got: {}",
                    message
                );
                // The app's own panic hook (installed before crashtracker::init) writes this
                // marker; it only exists if the crashtracker's hook chained to it.
                let marker = fixtures.output_dir.join("previous_panic_hook_called");
                assert!(
                    marker.exists(),
                    "Previous panic hook was not called: missing {}",
                    marker.display()
                );
            }
            "segfault" => {
                assert_error_message(&error["message"], sig_info);
            }
            _ => unreachable!("Invalid crash type: {}", crash_type_owned),
        }

        Ok(())
    });

    run_custom_crash_test(
        &artifacts_map[&crashing_app],
        |cmd, fixtures| {
            cmd.arg(format!("file://{}", fixtures.crash_profile_path.display()))
                .arg(&artifacts_map[&crashtracker_receiver])
                .arg(&fixtures.output_dir)
                .arg(crash_type);
        },
        validator,
    )
    .unwrap();
}

#[test]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_bin_panic_hook_after_fork() {
    test_panic_hook_mode(
        "panic_hook_after_fork",
        "message",
        Some("child panicked after fork"),
    );
}

#[test]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_bin_panic_hook_string() {
    test_panic_hook_mode("panic_hook_string", "message", Some("Panic with value: 42"));
}

#[test]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_bin_panic_hook_unknown_type() {
    test_panic_hook_mode(
        "panic_hook_unknown_type",
        "unknown type",
        None, // no panic message for unknown type
    );
}

/// Helper function to run panic hook tests with different payload types.
/// Note: Since tests are built with Debug profile, location is always expected.
fn test_panic_hook_mode(mode: &str, expected_category: &str, expected_panic_message: Option<&str>) {
    use bin_tests::test_runner::run_custom_crash_test;

    // Set up custom artifacts: receiver + crashtracker_bin_test
    let crashtracker_receiver = artifacts::crashtracker_receiver(BuildProfile::Release);
    let crashtracker_bin_test = artifacts::crashtracker_bin_test(BuildProfile::PanicAbort);

    let artifacts_map =
        fetch_built_artifacts(&[&crashtracker_receiver, &crashtracker_bin_test]).unwrap();

    let expected_category = expected_category.to_owned();
    let expected_panic_message = expected_panic_message.map(|s| s.to_owned());
    let mode_owned = mode.to_owned();
    let validator: ValidatorFn = Box::new(move |payload, fixtures| {
        // The child's custom panic hook writes this marker. The parent exits with 1 whether or
        // not it found it, so the exit status alone can't tell hook chaining worked.
        if mode_owned == "panic_hook_after_fork" {
            let marker = fixtures.output_dir.join("panic_hook_called.marker");
            assert!(
                marker.exists(),
                "Custom panic hook was not called in the forked child: missing {}",
                marker.display()
            );
        }

        // Verify the panic message is captured
        let error = &payload["error"];
        let message = error["message"].as_str().unwrap();

        // Check the message starts with "Process panicked with <category>"
        let expected_prefix = format!("Process panicked with {}", expected_category);
        assert!(
            message.starts_with(&expected_prefix),
            "Expected panic message to start with '{}', got: {}",
            expected_prefix,
            message
        );

        // Check the panic message if expected (the message passed to panic! macro)
        if let Some(ref panic_msg) = expected_panic_message {
            assert!(
                message.contains(panic_msg),
                "Expected panic message to contain '{}', got: {}",
                panic_msg,
                message
            );
        }

        // Check for location format (file:line:column) - always present in Debug builds
        // Location should end with pattern like " (path/file.rs:123:45)"
        let location_regex = libdd_regex::Regex::new(r" \(.+?:\d+:\d+\)$").unwrap();
        assert!(
            location_regex.is_match(message),
            "Expected panic message to end with location ' (file:line:column)', got: {}",
            message
        );

        Ok(())
    });

    run_custom_crash_test(
        &artifacts_map[&crashtracker_bin_test],
        |cmd, fixtures| {
            cmd.arg(format!("file://{}", fixtures.crash_profile_path.display()))
                .arg(&artifacts_map[&crashtracker_receiver])
                .arg(&fixtures.output_dir)
                .arg(mode)
                .arg("donothing"); // crash method (not used in panic hook tests)
        },
        validator,
    )
    .unwrap();
}

// ====================================================================================
// CALLSTACK VALIDATION TESTS - MIGRATED TO CUSTOM TEST RUNNER
// ====================================================================================
// These tests use `run_custom_crash_test` with the crashing_test_app artifact.

#[test]
#[cfg_attr(miri, ignore)]
fn test_crasht_tracking_validate_callstack() {
    test_crash_tracking_callstack()
}

fn test_crash_tracking_callstack() {
    use bin_tests::test_runner::run_custom_crash_test;

    // Set up custom artifacts: receiver + crashing_test_app (in Debug mode)
    let crashtracker_receiver = artifacts::crashtracker_receiver(BuildProfile::Release);
    // compile in debug so we avoid inlining and can check the callchain
    let crashing_app = artifacts::crashing_app(BuildProfile::Debug);

    let artifacts_map = fetch_built_artifacts(&[&crashtracker_receiver, &crashing_app]).unwrap();

    // Note: in Release, we do not have the crate and module name prepended to the function name
    // Here we compile the crashing app in Debug.
    let expected_functions = [
        "crashing_test_app::unix::fn3",
        "crashing_test_app::unix::fn2",
        "crashing_test_app::unix::fn1",
        "crashing_test_app::unix::main",
        "crashing_test_app::main",
    ];

    run_custom_crash_test(
        &artifacts_map[&crashing_app],
        |cmd, fixtures| {
            cmd.arg(format!("file://{}", fixtures.crash_profile_path.display()))
                .arg(&artifacts_map[&crashtracker_receiver])
                .arg(&fixtures.output_dir)
                .arg("segfault");
        },
        |payload, _fixtures| {
            // Use the new callstack validator
            PayloadValidator::new(payload).validate_callstack_functions(&expected_functions)?;
            Ok(())
        },
    )
    .unwrap();
}

fn validate_runtime_callback_frame_data(crash_payload: &Value) {
    // Look for runtime stack frames in the experimental section
    let experimental = crash_payload.get("experimental");
    assert!(
        experimental.is_some(),
        "Experimental section should be present in crash payload for runtime callback test"
    );

    let runtime_stack = experimental.unwrap().get("runtime_stack");
    assert!(
        runtime_stack.is_some(),
        "Runtime stack should be present in experimental section for frame mode"
    );

    let runtime_stack = runtime_stack.unwrap();

    // Check the format field
    assert_eq!(
        runtime_stack["format"].as_str().unwrap(),
        "Datadog Runtime Callback 1.0",
        "Runtime stack format should be correct"
    );

    // The runtime stack should have a frames array
    let frames = runtime_stack.get("frames");
    assert!(frames.is_some(), "Runtime stack should have frames array");

    let frames = frames.unwrap().as_array();
    assert!(frames.is_some(), "Runtime stack frames should be an array");

    let frames = frames.unwrap();
    assert!(
        frames.len() == 3,
        "Should have 3 runtime frames, got {}",
        frames.len()
    );

    // Validate the expected test frames
    let expected_functions = ["runtime_function_1", "runtime_function_2", "runtime_main"];
    let expected_files = ["script.py", "module.py", "main.py"];
    let expected_lines = [42, 100, 10];
    let expected_columns = [15, 8, 1];

    for (i, frame) in frames.iter().enumerate() {
        if let Some(function) = frame.get("function") {
            assert_eq!(
                function.as_str().unwrap(),
                expected_functions[i],
                "Frame {} function mismatch",
                i
            );
        }

        if let Some(file) = frame.get("file") {
            assert_eq!(
                file.as_str().unwrap(),
                expected_files[i],
                "Frame {} file mismatch",
                i
            );
        }

        if let Some(line) = frame.get("line") {
            assert_eq!(
                line.as_u64().unwrap() as u32,
                expected_lines[i],
                "Frame {} line mismatch",
                i
            );
        }

        if let Some(column) = frame.get("column") {
            assert_eq!(
                column.as_u64().unwrap() as u32,
                expected_columns[i],
                "Frame {} column mismatch",
                i
            );
        }
    }

    // Ensure stacktrace_string is null for frame mode
    assert!(
        runtime_stack.get("stacktrace_string").is_none()
            || runtime_stack["stacktrace_string"].is_null(),
        "Stacktrace string should be null/absent for frame mode"
    );
}

fn validate_runtime_callback_frame_invalid_utf8_data(crash_payload: &Value) {
    // Look for runtime stack frames in the experimental section
    let experimental = crash_payload.get("experimental");
    assert!(
        experimental.is_some(),
        "Experimental section should be present in crash payload for runtime callback test"
    );

    let runtime_stack = experimental.unwrap().get("runtime_stack");
    assert!(
        runtime_stack.is_some(),
        "Runtime stack should be present in experimental section for frame mode"
    );

    let runtime_stack = runtime_stack.unwrap();

    // Check the format field
    assert_eq!(
        runtime_stack["format"].as_str().unwrap(),
        "Datadog Runtime Callback 1.0",
        "Runtime stack format should be correct"
    );

    // The runtime stack should have a frames array
    let frames = runtime_stack.get("frames");
    assert!(frames.is_some(), "Runtime stack should have frames array");

    let frames = frames.unwrap().as_array();
    assert!(frames.is_some(), "Runtime stack frames should be an array");

    let frames = frames.unwrap();
    assert!(
        frames.len() == 7,
        "Should have 7 runtime frames (including invalid UTF-8 and null byte frames), got {}",
        frames.len()
    );

    // Validate frames with invalid UTF-8 are properly converted
    // Frame 1: Invalid UTF-8 in function name - should be converted with lossy conversion
    let frame1 = &frames[0];
    if let Some(function) = frame1.get("function") {
        let function_str = function.as_str().unwrap();
        assert!(
            function_str.contains("runtime_function_") && function_str.contains("_invalid"),
            "Frame 0 function should contain lossy-converted invalid UTF-8, got: {}",
            function_str
        );
        // Should contain replacement character (�) for invalid UTF-8
        assert!(
            function_str.contains("�"),
            "Frame 0 function should contain replacement character for invalid UTF-8, got: {}",
            function_str
        );
    }

    // Frame 2: Invalid UTF-8 in type name
    let frame2 = &frames[1];
    if let Some(type_name) = frame2.get("type_name") {
        let type_name_str = type_name.as_str().unwrap();
        assert!(
            type_name_str.contains("TestModule") && type_name_str.contains("TestClass"),
            "Frame 1 type_name should contain lossy-converted invalid UTF-8, got: {}",
            type_name_str
        );
        assert!(
            type_name_str.contains("�"),
            "Frame 1 type_name should contain replacement character for invalid UTF-8, got: {}",
            type_name_str
        );
    }

    // Frame 3: Invalid UTF-8 in file name
    let frame3 = &frames[2];
    if let Some(file) = frame3.get("file") {
        let file_str = file.as_str().unwrap();
        assert!(
            file_str.contains("script_") && file_str.contains(".py"),
            "Frame 2 file should contain lossy-converted invalid UTF-8, got: {}",
            file_str
        );
        assert!(
            file_str.contains("�"),
            "Frame 2 file should contain replacement character for invalid UTF-8, got: {}",
            file_str
        );
    }

    // Frame 4: Valid UTF-8 for comparison (should be unchanged)
    let frame4 = &frames[3];
    if let Some(function) = frame4.get("function") {
        assert_eq!(
            function.as_str().unwrap(),
            "valid_runtime_function",
            "Frame 3 function should be valid UTF-8"
        );
    }
    if let Some(file) = frame4.get("file") {
        assert_eq!(
            file.as_str().unwrap(),
            "valid_script.py",
            "Frame 3 file should be valid UTF-8"
        );
    }

    // Frame 5: Mixed invalid UTF-8 sequences
    let frame5 = &frames[4];
    if let Some(function) = frame5.get("function") {
        let function_str = function.as_str().unwrap();
        assert!(
            function_str.contains("func_") && function_str.contains("_invalid_overlong"),
            "Frame 4 function should contain lossy-converted invalid UTF-8, got: {}",
            function_str
        );
        assert!(
            function_str.contains("�"),
            "Frame 4 function should contain replacement character for invalid UTF-8, got: {}",
            function_str
        );
    }

    if let Some(type_name) = frame5.get("type_name") {
        let type_name_str = type_name.as_str().unwrap();
        assert!(
            type_name_str.contains("Class") && type_name_str.contains("Name"),
            "Frame 4 type_name should contain lossy-converted invalid UTF-8, got: {}",
            type_name_str
        );
        assert!(
            type_name_str.contains("�"),
            "Frame 4 type_name should contain replacement character for invalid UTF-8, got: {}",
            type_name_str
        );
    }

    // Frame 6: Null bytes (should be handled without truncation)
    let frame6 = &frames[5];
    if let Some(function) = frame6.get("function") {
        let function_str = function.as_str().unwrap();
        assert!(
            function_str.contains("func_with_") && function_str.contains("_null_byte"),
            "Frame 5 function should contain null byte content, got: {}",
            function_str
        );
        // Null bytes should be preserved (unlike C strings, Rust strings can contain them)
        assert!(
            function_str.contains('\0'),
            "Frame 5 function should preserve null byte, got: {}",
            function_str
        );
    }

    if let Some(type_name) = frame6.get("type_name") {
        let type_name_str = type_name.as_str().unwrap();
        assert!(
            type_name_str.contains("Type") && type_name_str.contains("WithNull"),
            "Frame 5 type_name should contain null byte content, got: {}",
            type_name_str
        );
        assert!(
            type_name_str.contains('\0'),
            "Frame 5 type_name should preserve null byte, got: {}",
            type_name_str
        );
    }

    // Frame 7: Empty fields (edge case) - should not have fields
    let frame7 = &frames[6];
    // Empty fields should be omitted from the JSON output
    assert!(
        frame7.get("function").is_none() || frame7["function"].as_str().unwrap_or("").is_empty(),
        "Frame 6 function should be empty or omitted"
    );
    assert!(
        frame7.get("type_name").is_none() || frame7["type_name"].as_str().unwrap_or("").is_empty(),
        "Frame 6 type_name should be empty or omitted"
    );
    assert!(
        frame7.get("file").is_none() || frame7["file"].as_str().unwrap_or("").is_empty(),
        "Frame 6 file should be empty or omitted"
    );

    // Ensure stacktrace_string is null for frame mode
    assert!(
        runtime_stack.get("stacktrace_string").is_none()
            || runtime_stack["stacktrace_string"].is_null(),
        "Stacktrace string should be null/absent for frame mode"
    );
}

fn validate_runtime_callback_string_data(crash_payload: &Value) {
    // Look for runtime stacktrace string in the experimental section
    let experimental = crash_payload.get("experimental");
    assert!(
        experimental.is_some(),
        "Experimental section should be present in crash payload for runtime callback test"
    );

    let runtime_stack = experimental.unwrap().get("runtime_stack");
    assert!(
        runtime_stack.is_some(),
        "{}",
        format!(
            "Runtime stack should be present in experimental section for string mode. Got: {:?}",
            experimental
        )
    );

    let runtime_stack = runtime_stack.unwrap();

    // Check the format field
    assert_eq!(
        runtime_stack["format"].as_str().unwrap(),
        "Datadog Runtime Callback 1.0",
        "Runtime stack format should be correct"
    );

    // The stacktrace_string should be present
    let stacktrace_string = runtime_stack.get("stacktrace_string");
    assert!(
        stacktrace_string.is_some(),
        "Runtime stack should have stacktrace_string field for string mode"
    );

    let stacktrace_str = stacktrace_string.unwrap().as_str();
    assert!(
        stacktrace_str.is_some(),
        "Runtime stacktrace_string should be a string"
    );

    let stacktrace_str = stacktrace_str.unwrap();
    // Validate that it contains the expected content from our test callback
    assert_eq!(
        stacktrace_str, "test_stacktrace_string",
        "Runtime stacktrace_string should be correct"
    );

    // Ensure frames array is empty for string mode
    let frames = runtime_stack.get("frames");
    if let Some(frames_array) = frames
        && let Some(array) = frames_array.as_array()
    {
        assert!(
            array.is_empty(),
            "Frames array should be empty for string mode"
        );
    }
}

fn validate_no_runtime_callback_data(crash_payload: &Value) {
    // Check if experimental section exists
    let experimental = crash_payload.get("experimental");

    if let Some(experimental) = experimental {
        // If experimental section exists, runtime_stack should not be present
        let runtime_stack = experimental.get("runtime_stack");
        assert!(
            runtime_stack.is_none(),
            "Runtime stack should NOT be present in experimental section when no callback is registered. Got: {:?}",
            runtime_stack
        );
    }
    // If experimental section doesn't exist at all, that's also fine -
    // it means no experimental features were added to the crash report
}

fn assert_error_message(message: &Value, sig_info: &Value) {
    let expected_message = format!(
        "Process terminated with {} ({})",
        sig_info["si_code_human_readable"].as_str().unwrap(),
        sig_info["si_signo_human_readable"].as_str().unwrap()
    );
    let message_str = message.as_str().unwrap_or("");
    assert_eq!(message_str, expected_message);
}

fn assert_siginfo_message(sig_info: &Value, crash_typ: &str) {
    match crash_typ {
        "null_deref" =>
        // On every platform other than OSX ARM, the si_code is 1: SEGV_MAPERR
        // On OSX ARM, its 2: SEGV_ACCERR
        {
            assert_eq!(sig_info["si_addr"], "0x0000000000000000");
            assert!(
                sig_info["si_code"] == 2 || sig_info["si_code"] == 1,
                "{sig_info:?}"
            );
            assert!(
                sig_info["si_code_human_readable"] == "SEGV_ACCERR"
                    || sig_info["si_code_human_readable"] == "SEGV_MAPERR",
                "{sig_info:?}"
            );
            assert_eq!(sig_info["si_signo"], libc::SIGSEGV);
            assert_eq!(sig_info["si_signo_human_readable"], "SIGSEGV");
        }

        "kill_sigabrt" => {
            assert_eq!(sig_info["si_signo"], libc::SIGABRT);
            assert_eq!(sig_info["si_signo_human_readable"], "SIGABRT");
            // https://vorner.github.io/2021/01/03/dark-side-of-posix-apis.html
            // OSX signal handling is the worst.
            #[cfg(not(target_os = "macos"))]
            assert_eq!(sig_info["si_code_human_readable"], "SI_USER");
        }
        "kill_sigsegv" => {
            assert_eq!(sig_info["si_signo"], libc::SIGSEGV);
            assert_eq!(sig_info["si_signo_human_readable"], "SIGSEGV");
            // https://vorner.github.io/2021/01/03/dark-side-of-posix-apis.html
            // OSX signal handling is the worst.
            #[cfg(not(target_os = "macos"))]
            assert_eq!(sig_info["si_code_human_readable"], "SI_USER");
        }
        "kill_sigbus" => {
            assert_eq!(sig_info["si_signo"], libc::SIGBUS);
            assert_eq!(sig_info["si_signo_human_readable"], "SIGBUS");
            // https://vorner.github.io/2021/01/03/dark-side-of-posix-apis.html
            // OSX signal handling is the worst.
            #[cfg(not(target_os = "macos"))]
            assert_eq!(sig_info["si_code_human_readable"], "SI_USER");
        }
        "kill_sigill" => {
            assert_eq!(sig_info["si_signo"], libc::SIGILL);
            assert_eq!(sig_info["si_signo_human_readable"], "SIGILL");
            // https://vorner.github.io/2021/01/03/dark-side-of-posix-apis.html
            // OSX signal handling is the worst.
            #[cfg(not(target_os = "macos"))]
            assert_eq!(sig_info["si_code_human_readable"], "SI_USER");
        }
        "raise_sigabrt" => {
            assert_eq!(sig_info["si_signo"], libc::SIGABRT);
            assert_eq!(sig_info["si_signo_human_readable"], "SIGABRT");
        }
        "raise_sigsegv" => {
            assert_eq!(sig_info["si_signo"], libc::SIGSEGV);
            assert_eq!(sig_info["si_signo_human_readable"], "SIGSEGV");
        }
        "raise_sigbus" => {
            assert_eq!(sig_info["si_signo"], libc::SIGBUS);
            assert_eq!(sig_info["si_signo_human_readable"], "SIGBUS");
        }
        "raise_sigill" => {
            assert_eq!(sig_info["si_signo"], libc::SIGILL);
            assert_eq!(sig_info["si_signo_human_readable"], "SIGILL");
        }
        "unhandled_exception" => {
            assert!(
                sig_info.is_null()
                    || sig_info.is_object() && sig_info.as_object().is_none_or(|m| m.is_empty())
            );
        }
        "assert_fail" => {
            assert_eq!(sig_info["si_signo"], libc::SIGABRT);
            assert_eq!(sig_info["si_signo_human_readable"], "SIGABRT");
        }
        _ => panic!("unexpected crash_typ {crash_typ}"),
    }
}

// Takes bytes of telemetry and deserializes it into a Value.
// The kind parameter determines which part of the telemetry to deserialize.
// - CrashReport: deserializes the first JSON payload (crash report)
// - Whole: deserializes the whole telemetry payload
// TODO (gyuheon): Refactor test helpers to have shared functionality for testing crash pings
/// Helper function to validate telemetry file (used by refactored tests)
fn validate_telemetry(telemetry_path: &Path, crash_type_str: &str) -> anyhow::Result<()> {
    let crash_telemetry = fs::read(telemetry_path).with_context(|| {
        format!(
            "reading crashtracker telemetry payload at {:?}",
            telemetry_path
        )
    })?;

    // Errors when no line is a crash payload, so this can't pass without checking anything.
    let payloads = bin_tests::validation::crash_telemetry_payloads(&crash_telemetry)
        .with_context(|| format!("selecting crash payloads in {telemetry_path:?}"))?;
    for payload in payloads {
        assert_telemetry_message(payload, crash_type_str);
    }
    Ok(())
}

fn assert_telemetry_message(crash_telemetry: &[u8], crash_typ: &str) {
    let telemetry_payload: Value = serde_json::from_slice::<Value>(crash_telemetry)
        .context("deserializing whole telemetry payload to JSON")
        .unwrap();

    assert_eq!(telemetry_payload["request_type"], "logs");
    assert_eq!(
        serde_json::json!({
          "service_name": "foo",
          "service_version": "bar",
          "language_name": "native",
          "language_version": "unknown",
          "tracer_version": "unknown"
        }),
        telemetry_payload["application"]
    );
    assert_eq!(
        telemetry_payload["payload"]["logs"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let log_entry = &telemetry_payload["payload"]["logs"][0];
    let tags_raw = log_entry["tags"].as_str().unwrap();
    let is_crash_ping = tags_raw.contains("is_crash_ping:true");

    let tags = tags_raw
        .split(',')
        .filter(|t| !t.starts_with("uuid:"))
        .map(|t| t.to_string())
        .collect::<std::collections::HashSet<_>>();

    let current_schema_version = libdd_crashtracker::CrashInfo::current_schema_version();

    let base_expected_tags: std::collections::HashSet<String> =
        std::collections::HashSet::from_iter([
            format!("data_schema_version:{current_schema_version}"),
            "incomplete:false".to_string(),
            "is_crash:true".to_string(),
            "profiler_collecting_sample:1".to_string(),
            "profiler_inactive:0".to_string(),
            "profiler_serializing:0".to_string(),
            "profiler_unwinding:0".to_string(),
        ]);

    assert!(base_expected_tags.is_subset(&tags), "{tags:?}");

    match crash_typ {
        "null_deref" => {
            assert!(tags.contains("si_addr:0x0000000000000000"), "{tags:?}");
            assert!(
                tags.contains("si_code_human_readable:SEGV_ACCERR")
                    || tags.contains("si_code_human_readable:SEGV_MAPERR"),
                "{tags:?}"
            );
            assert!(tags.contains("si_signo_human_readable:SIGSEGV"), "{tags:?}");
            assert!(tags.contains("si_signo:11"), "{tags:?}");
            assert!(
                tags.contains("si_code:1") || tags.contains("si_code:2"),
                "{tags:?}"
            );
        }
        "kill_sigabrt" => {
            assert!(tags.contains("si_signo_human_readable:SIGABRT"), "{tags:?}");
            assert!(tags.contains("si_signo:6"), "{tags:?}");
        }
        "kill_sigill" => {
            assert!(tags.contains("si_signo_human_readable:SIGILL"), "{tags:?}");
            assert!(tags.contains("si_signo:4"), "{tags:?}");
        }
        "kill_sigbus" => {
            assert!(tags.contains("si_signo_human_readable:SIGBUS"), "{tags:?}");
            // SIGBUS can be 7 or 10, depending on the os.
            assert!(
                tags.contains(format!("si_signo:{}", libc::SIGBUS).as_str()),
                "{tags:?}"
            );
        }
        "kill_sigsegv" => {
            assert!(tags.contains("si_signo_human_readable:SIGSEGV"), "{tags:?}");
            assert!(tags.contains("si_signo:11"), "{tags:?}");
        }
        "raise_sigabrt" => {
            assert!(tags.contains("si_signo_human_readable:SIGABRT"), "{tags:?}");
            assert!(tags.contains("si_signo:6"), "{tags:?}");
        }
        "raise_sigill" => {
            assert!(tags.contains("si_signo_human_readable:SIGILL"), "{tags:?}");
            assert!(tags.contains("si_signo:4"), "{tags:?}");
        }
        "raise_sigbus" => {
            assert!(tags.contains("si_signo_human_readable:SIGBUS"), "{tags:?}");
            // SIGBUS can be 7 or 10, depending on the os.
            assert!(
                tags.contains(format!("si_signo:{}", libc::SIGBUS).as_str()),
                "{tags:?}"
            );
        }
        "raise_sigsegv" => {
            assert!(tags.contains("si_signo_human_readable:SIGSEGV"), "{tags:?}");
            assert!(tags.contains("si_signo:11"), "{tags:?}");
        }
        "unhandled_exception" => {
            // Unhandled exceptions have no signal info tags
        }
        "assert_fail" => {
            assert!(tags.contains("si_signo_human_readable:SIGABRT"), "{tags:?}");
            assert!(tags.contains("si_signo:6"), "{tags:?}");
        }
        _ => panic!("{crash_typ}"),
    }

    assert_eq!(log_entry["is_sensitive"], true);

    if !is_crash_ping {
        let message_str = log_entry["message"]
            .as_str()
            .expect("Crash report telemetry should have a JSON message body");
        let crash_report_json: Value = serde_json::from_str(message_str)
            .expect("Crash report telemetry message should be valid JSON");

        assert_os_info_matches(
            &crash_report_json["os_info"],
            "telemetry crash report message",
        );
    }
}

fn assert_os_info_matches(os_info_val: &Value, context: &str) {
    assert!(
        os_info_val.is_object(),
        "os_info missing in {context}: {os_info_val:?}"
    );
    let expected_os_info = ::os_info::get();
    assert_eq!(
        os_info_val["architecture"].as_str().unwrap_or(""),
        expected_os_info.architecture().unwrap_or("unknown"),
        "mismatched architecture in os_info for {context}"
    );
    assert_eq!(
        os_info_val["bitness"].as_str().unwrap_or(""),
        expected_os_info.bitness().to_string(),
        "mismatched bitness in os_info for {context}"
    );
    assert_eq!(
        os_info_val["os_type"].as_str().unwrap_or(""),
        expected_os_info.os_type().to_string(),
        "mismatched os_type in os_info for {context}"
    );
    assert_eq!(
        os_info_val["version"].as_str().unwrap_or(""),
        expected_os_info.version().to_string(),
        "mismatched version in os_info for {context}"
    );
}

/// Verifies graceful degradation: when the receiver's timeout fires before the collector
/// sends all data, the receiver still uploads a partial crash report (incomplete=true)
/// rather than silently discarding everything collected up to that point.
#[test]
#[cfg_attr(miri, ignore)]
#[cfg(unix)]
fn test_receiver_uploads_partial_report_on_timeout() -> anyhow::Result<()> {
    use libdd_crashtracker::ErrorKind;
    use std::time::{Duration, Instant};

    let receiver = artifacts::crashtracker_receiver(BuildProfile::Debug);
    let artifacts = fetch_built_artifacts(&[&receiver])?;
    let fixtures = bin_tests::test_runner::TestFixtures::new()?;

    let socket_path = fixtures.output_dir.join("trace_agent.socket");
    let config = CrashtrackerConfiguration::builder()
        .endpoint_url(&format!("unix://{}", socket_path.display()))
        .create_alt_stack(true)
        .demangle_names(false)
        .resolve_frames(StacktraceCollection::WithoutSymbols)
        .signals(libdd_crashtracker::default_signals())
        .timeout(Duration::from_millis(500))
        .use_alt_stack(true)
        .build()?;

    let metadata = Metadata {
        library_name: "libdatadog".to_owned(),
        library_version: "1.0.0".to_owned(),
        family: "native".to_owned(),
        tags: vec![
            "service:foo".into(),
            "service_version:bar".into(),
            "runtime-id:xyz".into(),
            "language:native".into(),
        ],
    };

    let siginfo = SigInfo {
        si_addr: None,
        si_code: 1,
        si_code_human_readable: SiCodes::SEGV_MAPERR,
        si_signo: libc::SIGSEGV,
        si_signo_human_readable: SignalNames::SIGSEGV,
    };

    let listener = std::os::unix::net::UnixListener::bind(&socket_path)
        .context("binding mock agent socket")?;
    listener
        .set_nonblocking(true)
        .context("setting socket nonblocking")?;

    let mut child = process::Command::new(&artifacts[&receiver])
        .stdin(process::Stdio::piped())
        .stdout(process::Stdio::null())
        .stderr(process::Stdio::null())
        .env("DD_CRASHTRACKER_RECEIVER_TIMEOUT_MS", "500")
        .spawn()
        .context("spawning receiver")?;

    let mut stdin = std::io::BufWriter::new(child.stdin.take().context("child stdin missing")?);

    // Two stack frames to include in the partial trace.
    let frame0 = StackFrame {
        ip: Some("0x00007f1234560000".to_owned()),
        function: Some("crash_site".to_owned()),
        file: Some("src/lib.rs".to_owned()),
        line: Some(42),
        ..StackFrame::default()
    };
    let frame1 = StackFrame {
        ip: Some("0x00007f1234561000".to_owned()),
        function: Some("caller_fn".to_owned()),
        file: Some("src/main.rs".to_owned()),
        line: Some(10),
        ..StackFrame::default()
    };

    // Send config, kind, metadata, siginfo, then begin a stacktrace with two frames
    // but deliberately omit DD_CRASHTRACK_END_STACKTRACE and DD_CRASHTRACK_DONE.
    // The receiver blocks mid-stacktrace and times out after ~500ms.
    for line in [
        "DD_CRASHTRACK_BEGIN_CONFIG".to_string(),
        serde_json::to_string(&config)?,
        "DD_CRASHTRACK_END_CONFIG".to_string(),
        "DD_CRASHTRACK_BEGIN_KIND".to_string(),
        serde_json::to_string(&ErrorKind::UnixSignal)?,
        "DD_CRASHTRACK_END_KIND".to_string(),
        "DD_CRASHTRACK_BEGIN_METADATA".to_string(),
        serde_json::to_string(&metadata)?,
        "DD_CRASHTRACK_END_METADATA".to_string(),
        "DD_CRASHTRACK_BEGIN_SIGINFO".to_string(),
        serde_json::to_string(&siginfo)?,
        "DD_CRASHTRACK_END_SIGINFO".to_string(),
        "DD_CRASHTRACK_BEGIN_STACKTRACE".to_string(),
        serde_json::to_string(&frame0)?,
        serde_json::to_string(&frame1)?,
        // no DD_CRASHTRACK_END_STACKTRACE so the receiver times out mid-stacktrace
    ] {
        writeln!(stdin, "{line}")?;
    }
    stdin.flush()?;
    // stdin stays open so the receiver keeps blocking on the next read.
    // The accept loop below runs while the receiver is waiting.

    // The receiver times out ~500ms after the first line arrives, then uploads what it has.
    let mut found_incomplete_report = false;
    let mut found_timeout_log = false;
    let mut found_crash_frame = false;
    let deadline = Instant::now() + Duration::from_secs(3);

    while Instant::now() < deadline {
        match listener.accept() {
            Ok((mut stream, _)) => {
                // Makes the stream blocking again (on macOS/BSD it inherits the listener's
                // non-blocking flag) with a read timeout, then reads the full body.
                let body = read_http_request_body_from_unix_stream(&mut stream)?;
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
                if body.contains("receiver_issue:timeout") {
                    found_timeout_log = true;
                }
                if body.contains("crash_site") {
                    found_crash_frame = true;
                }
                // The crash report telemetry carries is_crash:true; incomplete:true
                // indicates the report was cut short by the timeout.
                if body.contains("is_crash:true") && body.contains("incomplete:true") {
                    found_incomplete_report = true;
                }
                if found_incomplete_report && found_timeout_log && found_crash_frame {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e.into()),
        }
    }

    drop(stdin);
    let status = child.wait()?;
    assert!(
        status.success(),
        "receiver should exit cleanly after timeout; got: {status:?}"
    );
    assert!(
        found_incomplete_report,
        "receiver should upload a partial crash report (incomplete=true) on timeout, \
         not silently drop everything it has collected"
    );
    assert!(
        found_crash_frame,
        "receiver should contain the crash frame function name `crash_site` in the body on timeout"
    );
    assert!(
        found_timeout_log,
        "receiver should emit a receiver_issue:timeout debug telemetry log when read times out"
    );

    Ok(())
}

/// The receiver must exit through its read timeout even when the collector
/// never writes a single byte and keeps its end of the socket open.
#[test]
#[cfg_attr(miri, ignore)]
#[cfg(unix)]
fn test_receiver_exits_on_timeout_without_collector_input() -> anyhow::Result<()> {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    let receiver = artifacts::crashtracker_receiver(BuildProfile::Debug);
    let artifacts = fetch_built_artifacts(&[&receiver])?;
    let (collector_socket, receiver_socket) = UnixStream::pair()?;
    let mut child = process::Command::new(&artifacts[&receiver])
        .stdin(process::Stdio::from(OwnedFd::from(receiver_socket)))
        .stderr(process::Stdio::piped())
        .stdout(process::Stdio::null())
        .env("DD_CRASHTRACKER_RECEIVER_TIMEOUT_MS", "500")
        .spawn()
        .context("spawning receiver")?;

    // Don't write anything, just hold the socket open. The deadline is only a
    // safety net so a regression fails instead of hanging the suite
    let status = wait_or_kill(&mut child, Duration::from_secs(60));

    // Keep the collector end alive until after the receiver exits so it
    // can't see EOF from the socket closing.
    drop(collector_socket);

    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        pipe.read_to_string(&mut stderr)?;
    }

    // The receiver must exit on its own: being killed at the safety-net
    // deadline (a signal, no exit code) means it hung on the blocking read.
    assert!(
        status.code().is_some(),
        "receiver did not exit on its own (status: {status:?}), stderr:\n{stderr}"
    );
    // ...and it must have exited because the read timeout fired, not because
    // of EOF or an IO error on stdin.
    assert!(
        stderr.contains("Timeout: Err(Elapsed(()))"),
        "receiver should exit through its read timeout (status: {status:?}), stderr:\n{stderr}"
    );
    Ok(())
}

/// The sidecar collector skips ptracing the crashing thread to prevent
/// deadlocks. Verify the crashing thread's entry in error.threads still
/// gets the collector's local backtrace (from error.stack) even when
/// unwind_from_ucontext is false.
#[test]
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[cfg_attr(miri, ignore)]
fn test_sidecar_crashing_thread_has_stack_without_ucontext() {
    const RECEIVER_TIMEOUT_MS: &str = "15000";
    const RECEIVER_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

    let profile = BuildProfile::Release;
    let socket_receiver = artifacts::crashtracker_unix_socket_receiver(profile);
    let artifacts = StandardArtifacts::new(profile);
    let all_artifacts: Vec<&ArtifactsBuild> = vec![
        &artifacts.crashtracker_bin,
        &artifacts.crashtracker_receiver,
        &socket_receiver,
    ];
    let artifacts_map = fetch_built_artifacts(&all_artifacts).unwrap();

    let fixtures = bin_tests::test_runner::TestFixtures::new().unwrap();
    let socket_path = fixtures.output_dir.join("crashtracker.sock");
    let socket_path_str = socket_path.to_str().unwrap();

    let mut receiver_proc = KillOnDrop::new(
        process::Command::new(&artifacts_map[&socket_receiver])
            .arg(socket_path_str)
            .env("DD_CRASHTRACKER_RECEIVER_TIMEOUT_MS", RECEIVER_TIMEOUT_MS)
            .spawn()
            .unwrap(),
    );

    assert!(
        wait_for_socket(socket_path_str, std::time::Duration::from_secs(5)),
        "Sidecar receiver did not bind socket within timeout"
    );

    // Explicitly not set DD_TEST_UNWIND_FROM_UCONTEXT.
    let mut cmd = process::Command::new(&artifacts_map[&artifacts.crashtracker_bin]);
    cmd.arg(format!("file://{}", fixtures.crash_profile_path.display()))
        .arg(&artifacts_map[&artifacts.crashtracker_receiver])
        .arg(&fixtures.output_dir)
        .arg(TestMode::SidecarMultiThreadCollection.as_str())
        .arg(CrashType::NullDeref.as_str())
        .env("DD_TEST_UNIX_SOCKET_PATH", socket_path_str)
        .env("DD_TEST_RECEIVER_PID", receiver_proc.id().to_string())
        .env("DD_CRASHTRACKER_RECEIVER_TIMEOUT_MS", RECEIVER_TIMEOUT_MS);

    let mut child = cmd.spawn().unwrap();
    let exit_status = child.wait().unwrap();
    assert!(
        !exit_status.success(),
        "Expected crash, got: {exit_status:?}"
    );

    let receiver_status = wait_or_kill(&mut receiver_proc, RECEIVER_WAIT_TIMEOUT);
    assert!(
        receiver_status.success(),
        "Sidecar receiver error: {receiver_status:?}"
    );

    let crash_payload =
        bin_tests::validation::read_and_parse_crash_payload(&fixtures.crash_profile_path).unwrap();

    // Find the crashed thread.
    let all_threads = crash_payload["error"]["threads"]
        .as_array()
        .expect("error.threads should be an array");
    let crashed = all_threads
        .iter()
        .find(|t| t["crashed"].as_bool() == Some(true))
        .expect("no crashed thread found");

    // The crashing thread should have a non-empty stack from the collector's
    // local backtrace, even though unwind_from_ucontext is off and the
    // collector skipped ptracing it.
    let frames = crashed["stack"]["frames"]
        .as_array()
        .expect("crashed thread stack.frames should be an array");
    assert!(
        !frames.is_empty(),
        "crashed thread should have a non-empty stack from the collector's local backtrace \
         (recover_received_stack fallback), got empty stack"
    );
}

#[test]
#[cfg_attr(miri, ignore)]
#[cfg(unix)]
fn test_receiver_emits_debug_logs_on_receiver_issue() -> anyhow::Result<()> {
    use std::time::Duration;

    let receiver = artifacts::crashtracker_receiver(BuildProfile::Debug);
    let artifacts = fetch_built_artifacts(&[&receiver])?;
    let fixtures = bin_tests::test_runner::TestFixtures::new()?;

    let missing_file = fixtures.output_dir.join("missing_additional_file.txt");

    let socket_path = fixtures.output_dir.join("trace_agent.socket");
    let config = CrashtrackerConfiguration::builder()
        .endpoint_url(&format!("unix://{}", socket_path.display()))
        .additional_files(vec![missing_file.display().to_string()])
        .create_alt_stack(true)
        .demangle_names(true)
        .resolve_frames(StacktraceCollection::WithoutSymbols)
        .signals(libdd_crashtracker::default_signals())
        .timeout(Duration::from_millis(500))
        .use_alt_stack(true)
        .build()?;

    let metadata = Metadata {
        library_name: "libdatadog".to_owned(),
        library_version: "1.0.0".to_owned(),
        family: "native".to_owned(),
        tags: vec![
            "service:foo".into(),
            "service_version:bar".into(),
            "runtime-id:xyz".into(),
            "language:native".into(),
        ],
    };

    let siginfo = SigInfo {
        si_addr: None,
        si_code: 1,
        si_code_human_readable: SiCodes::SEGV_MAPERR,
        si_signo: libc::SIGSEGV,
        si_signo_human_readable: SignalNames::SIGSEGV,
    };

    let listener = std::os::unix::net::UnixListener::bind(&socket_path)
        .context("binding unix socket for agent interception")?;
    listener
        .set_nonblocking(true)
        .context("setting socket nonblocking")?;

    let mut child = process::Command::new(&artifacts[&receiver])
        .stdin(process::Stdio::piped())
        .stdout(process::Stdio::null())
        .stderr(process::Stdio::null())
        .spawn()
        .context("spawning receiver process")?;

    {
        use libdd_crashtracker::ErrorKind;

        let mut stdin = BufWriter::new(child.stdin.take().context("child stdin missing")?);
        for line in [
            "DD_CRASHTRACK_BEGIN_CONFIG".to_string(),
            serde_json::to_string(&config)?,
            "DD_CRASHTRACK_END_CONFIG".to_string(),
            "DD_CRASHTRACK_BEGIN_KIND".to_string(),
            serde_json::to_string(&ErrorKind::UnixSignal)?,
            "DD_CRASHTRACK_END_KIND".to_string(),
            "DD_CRASHTRACK_BEGIN_METADATA".to_string(),
            serde_json::to_string(&metadata)?,
            "DD_CRASHTRACK_END_METADATA".to_string(),
            "DD_CRASHTRACK_BEGIN_SIGINFO".to_string(),
            serde_json::to_string(&siginfo)?,
            "DD_CRASHTRACK_END_SIGINFO".to_string(),
            "UNEXPECTED_LINE_FROM_TEST".to_string(),
        ] {
            writeln!(stdin, "{line}")?;
        }
        stdin.flush()?;
    }

    let status = child.wait()?;
    assert!(
        status.success(),
        "receiver process should exit successfully"
    );

    let mut bodies = Vec::new();
    let mut found_receiver_issue_attach = false;
    let mut found_receiver_issue_unexpected = false;
    let mut found_receiver_issue_incomplete = false;
    let mut found_crash_report = false;

    let start = std::time::Instant::now();
    let timeout = std::time::Duration::from_secs(5);
    while start.elapsed() < timeout && bodies.len() < 16 {
        match listener.accept() {
            Ok((mut stream, _)) => {
                // Makes the stream blocking again (on macOS/BSD it inherits the listener's
                // non-blocking flag) with a read timeout, then reads the full body.
                let body = read_http_request_body_from_unix_stream(&mut stream)?;
                bodies.push(body.clone());
                // Update flags immediately to decide whether we can stop
                if body.contains("receiver_issue:attach_additional_file_error") {
                    found_receiver_issue_attach = true;
                }
                if body.contains("receiver_issue:unexpected_line") {
                    found_receiver_issue_unexpected = true;
                }
                if body.contains("receiver_issue:incomplete_stacktrace") {
                    found_receiver_issue_incomplete = true;
                }
                if body.contains("is_crash:true") {
                    found_crash_report = true;
                }
                if found_receiver_issue_attach
                    && found_receiver_issue_unexpected
                    && found_receiver_issue_incomplete
                    && found_crash_report
                {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(e) => return Err(e.into()),
        }
    }

    let check_warn = |body: &str, tag: &str| {
        assert!(
            body.contains("is_crash_debug:true"),
            "expected crash debug tag for {tag} in body: {body}"
        );
        assert!(
            body.contains("\"level\":\"WARN\""),
            "expected WARN level for {tag} in body: {body}"
        );
    };

    for body in &bodies {
        if body.contains("receiver_issue:attach_additional_file_error") {
            check_warn(body, "attach_additional_file_error");
            found_receiver_issue_attach = true;
        }
        if body.contains("receiver_issue:unexpected_line") {
            check_warn(body, "unexpected_line");
            found_receiver_issue_unexpected = true;
        }
        if body.contains("receiver_issue:incomplete_stacktrace") {
            check_warn(body, "incomplete_stacktrace");
            found_receiver_issue_incomplete = true;
        }
        if body.contains("is_crash:true") {
            found_crash_report = true;
        }
    }

    assert!(
        found_receiver_issue_attach,
        "expected attach additional file debug telemetry log via agent socket; bodies: {:?}",
        bodies
    );
    assert!(
        found_receiver_issue_unexpected,
        "expected unexpected line debug telemetry log via agent socket; bodies: {:?}",
        bodies
    );
    assert!(
        found_receiver_issue_incomplete,
        "expected incomplete stacktrace debug telemetry log via agent socket; bodies: {:?}",
        bodies
    );
    assert!(
        found_crash_report,
        "expected crash report telemetry to be emitted alongside debug log; bodies: {:?}",
        bodies
    );

    Ok(())
}

fn assert_crash_ping_message(body: &str) {
    let telemetry_payload: serde_json::Value =
        serde_json::from_str(body).expect("Crash ping should be valid JSON");

    assert_eq!(telemetry_payload["request_type"], "logs");
    assert_eq!(
        telemetry_payload["payload"]["logs"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let log_entry = &telemetry_payload["payload"]["logs"][0];

    let tags = log_entry["tags"].as_str().unwrap();
    assert!(
        tags.contains("is_crash_ping:true"),
        "Expected crash ping telemetry with is_crash_ping:true, but got tags: {tags}"
    );

    // Check for specific signal information in tags (for null_deref crash type)
    assert!(
        tags.contains("si_signo:11"),
        "Expected si_signo:11 (SIGSEGV) in tags, but got tags: {tags}"
    );
    assert!(
        tags.contains("si_signo_human_readable:SIGSEGV"),
        "Expected si_signo_human_readable:SIGSEGV in tags, but got tags: {tags}"
    );
    assert!(
        tags.contains("si_code_human_readable:SEGV_ACCERR")
            || tags.contains("si_code_human_readable:SEGV_MAPERR"),
        "Expected si_code_human_readable:SEGV_ACCERR or SEGV_MAPERR in tags, but got tags: {tags}"
    );

    let message_str = log_entry["message"]
        .as_str()
        .expect("Message field should exist as a string");
    let message_json: serde_json::Value =
        serde_json::from_str(message_str).expect("Message should be valid JSON");

    let crash_uuid = message_json["crash_uuid"]
        .as_str()
        .expect("crash_uuid should be present and be a string");
    assert!(!crash_uuid.is_empty(), "crash_uuid should be non-empty");

    assert_eq!(message_json["version"].as_str(), Some("1.0"));

    assert_eq!(message_json["kind"].as_str(), Some("UnixSignal"));
}

// Old TestFixtures struct kept for UDS socket tests that weren't migrated
#[allow(dead_code)]
struct TestFixtures<'a> {
    tmpdir: tempfile::TempDir,
    crash_profile_path: PathBuf,
    crash_telemetry_path: PathBuf,
    output_dir: PathBuf,

    artifacts: HashMap<&'a ArtifactsBuild, PathBuf>,
}

fn setup_test_fixtures<'a>(crates: &[&'a ArtifactsBuild]) -> TestFixtures<'a> {
    let artifacts = fetch_built_artifacts(crates).unwrap();

    let tmpdir = tempfile::TempDir::new().unwrap();
    let dirpath = tmpdir.path();
    TestFixtures {
        crash_profile_path: extend_path(dirpath, "crash"),
        crash_telemetry_path: extend_path(dirpath, "crash.telemetry"),
        output_dir: dirpath.to_path_buf(),

        artifacts,
        tmpdir,
    }
}

fn setup_crashtracking_crates(
    crash_tracking_receiver_profile: BuildProfile,
) -> (ArtifactsBuild, ArtifactsBuild) {
    let crashtracker_bin = artifacts::crashtracker_bin_test(crash_tracking_receiver_profile);
    let crashtracker_receiver = artifacts::crashtracker_receiver(crash_tracking_receiver_profile);
    (crashtracker_bin, crashtracker_receiver)
}

/// Where the mock agent for [`test_crash_tracking_bin_with_errors_intake_uds`] listens.
#[cfg(unix)]
enum UdsAgent {
    /// `unix://<output_dir>/apm.socket`, passed as the endpoint.
    ExplicitEndpoint,
    /// The default agent socket, found by auto-detection (empty endpoint).
    AutoDetected,
}

#[cfg(unix)]
fn test_crash_tracking_bin_with_errors_intake_uds(
    crash_tracking_receiver_profile: BuildProfile,
    mode: &str,
    crash_typ: &str,
    agent: UdsAgent,
) {
    use std::time::{Duration, Instant};

    let (crashtracker_bin, crashtracker_receiver) =
        setup_crashtracking_crates(crash_tracking_receiver_profile);
    let fixtures = setup_test_fixtures(&[&crashtracker_receiver, &crashtracker_bin]);

    let (socket_path, endpoint) = match agent {
        UdsAgent::ExplicitEndpoint => {
            let socket_path = fixtures.output_dir.join("apm.socket");
            let endpoint = format!("unix://{}", socket_path.display());
            (socket_path, endpoint)
        }
        UdsAgent::AutoDetected => {
            // Hard-coded in libdd-crashtracker (errors intake) and libdd-telemetry.
            let socket_path = PathBuf::from("/var/run/datadog/apm.socket");
            if let Some(parent) = socket_path.parent() {
                std::fs::create_dir_all(parent).unwrap_or_else(|e| {
                    panic!("cannot create {}: {e}", parent.display());
                });
            }
            // Never replace an existing socket: it may belong to a live agent.
            assert!(
                !socket_path.exists(),
                "{} already exists (possibly a running agent); refusing to replace it",
                socket_path.display()
            );
            // Empty endpoint so both telemetry and errors intake use agent detection.
            (socket_path, String::new())
        }
    };

    let listener = std::os::unix::net::UnixListener::bind(&socket_path)
        .unwrap_or_else(|e| panic!("cannot bind {}: {e}", socket_path.display()));
    // Remove the socket we created even if an assert below fails: for the auto-detect variant a
    // leftover /var/run/datadog/apm.socket would otherwise block every later run.
    struct RemoveOnDrop<'a>(&'a Path);
    impl Drop for RemoveOnDrop<'_> {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.0);
        }
    }
    let _socket_cleanup = RemoveOnDrop(&socket_path);
    listener
        .set_nonblocking(true)
        .expect("setting socket nonblocking");

    let mut p = KillOnDrop::new(
        process::Command::new(&fixtures.artifacts[&crashtracker_bin])
            .arg(&endpoint)
            .arg(fixtures.artifacts[&crashtracker_receiver].as_os_str())
            .arg(&fixtures.output_dir)
            .arg(mode)
            .arg(crash_typ)
            .env("DD_CRASHTRACKING_ERRORS_INTAKE_ENABLED", "true")
            .spawn()
            .unwrap(),
    );

    // Serve the mock agent while the crash is processed: 2 requests from telemetry (crash ping +
    // crash report) and 2 from errors intake (crash ping + crash report), each answered 200.
    let mut all_bodies = Vec::new();
    let mut exit_status = None;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if exit_status.is_none() {
            exit_status = p.try_wait().unwrap();
        }
        let pings = all_bodies
            .iter()
            .filter(|b: &&String| b.contains("is_crash_ping:true"))
            .count();
        let reports = all_bodies
            .iter()
            .filter(|b: &&String| !b.contains("is_crash_ping:true") && b.contains("is_crash:true"))
            .count();
        if exit_status.is_some() && pings >= 2 && reports >= 2 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the crash to be uploaded (exit status: {exit_status:?}); \
             got {pings} crash pings and {reports} crash reports in bodies: {all_bodies:?}"
        );
        match listener.accept() {
            Ok((mut stream, _)) => {
                let body = read_http_request_body_from_unix_stream(&mut stream).unwrap();
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
                all_bodies.push(body);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => panic!("accept on {} failed: {e}", socket_path.display()),
        }
    }
    let exit_status = exit_status.expect("loop only exits once the process has exited");

    match crash_typ {
        "kill_sigabrt" | "kill_sigill" | "null_deref" | "raise_sigabrt" | "raise_sigill" => {
            assert!(!exit_status.success())
        }
        "kill_sigbus" | "kill_sigsegv" | "raise_sigbus" | "raise_sigsegv" => {
            assert!(exit_status.success())
        }
        _ => unreachable!("{crash_typ} shouldn't happen"),
    }

    // Separate crash pings from crash reports
    let mut crash_pings = Vec::new();
    let mut crash_reports = Vec::new();

    for (i, body) in all_bodies.iter().enumerate() {
        if body.contains("is_crash_ping:true") {
            crash_pings.push((i + 1, body));
        } else if body.contains("is_crash:true") {
            crash_reports.push((i + 1, body));
        }
    }

    assert_eq!(
        crash_pings.len(),
        2,
        "Expected 2 crash pings (telemetry + errors intake), got {}",
        crash_pings.len()
    );
    assert_eq!(
        crash_reports.len(),
        2,
        "Expected 2 crash reports (telemetry + errors intake), got {}",
        crash_reports.len()
    );

    // Find telemetry requests
    let telemetry_crash_ping = crash_pings
        .iter()
        .find(|(_, body)| body.contains("api_version") && body.contains("request_type"))
        .expect("Should have telemetry crash ping");
    assert_crash_ping_message(telemetry_crash_ping.1);

    let telemetry_crash_report = crash_reports
        .iter()
        .find(|(_, body)| {
            body.contains("api_version")
                && body.contains("request_type")
                && body.contains("is_crash:true")
        })
        .expect("Should have telemetry crash report");
    assert_telemetry_message(telemetry_crash_report.1.as_bytes(), crash_typ);

    // Find errors intake requests (contain ddsource: crashtracker but no api_version)
    let errors_crash_ping = crash_pings
        .iter()
        .find(|(_, body)| {
            body.contains("\"ddsource\":\"crashtracker\"") && !body.contains("api_version")
        })
        .expect("Should have errors intake crash ping");

    let errors_crash_report = crash_reports
        .iter()
        .find(|(_, body)| {
            body.contains("\"ddsource\":\"crashtracker\"") && !body.contains("api_version")
        })
        .expect("Should have errors intake crash report");

    // Parse and validate errors intake payloads
    let errors_ping_payload: serde_json::Value = serde_json::from_str(errors_crash_ping.1).unwrap();
    let errors_report_payload: serde_json::Value =
        serde_json::from_str(errors_crash_report.1).unwrap();

    // Validate errors intake crash ping (is_crash: false)
    assert_eq!(errors_ping_payload["ddsource"], "crashtracker");
    assert_eq!(errors_ping_payload["error"]["is_crash"], false);

    // Validate errors intake crash report (is_crash: true)
    assert_eq!(errors_report_payload["ddsource"], "crashtracker");
    assert_eq!(errors_report_payload["error"]["is_crash"], true);

    drop(listener);
}

fn assert_errors_intake_payload(errors_intake_content: &[u8], crash_typ: &str) {
    let payload = serde_json::from_slice::<serde_json::Value>(errors_intake_content)
        .context("deserializing errors intake payload to json")
        .unwrap();

    // Validate basic structure
    assert_eq!(payload["ddsource"], "crashtracker");
    assert!(payload["timestamp"].is_number());
    assert!(payload["ddtags"].is_string());
    assert_os_info_matches(&payload["os_info"], "errors intake payload");

    let ddtags = payload["ddtags"].as_str().unwrap();
    assert!(ddtags.contains("service:foo"));
    assert!(ddtags.contains("uuid:"));

    let error = &payload["error"];
    assert_eq!(error["source_type"], "Crashtracking");
    assert!(error["type"].is_string());
    assert!(error["message"].is_string());

    // Check if this is a crash ping or crash report
    if ddtags.contains("is_crash_ping:true") {
        assert_eq!(error["is_crash"], false);
        assert!(error["stack"].is_null());
    } else {
        assert_eq!(error["is_crash"], true);
    }

    // Validate sig_info when present
    if payload.get("sig_info").is_some() && payload["sig_info"].is_object() {
        let sig = &payload["sig_info"];
        let expected = match crash_typ {
            "null_deref" | "kill_sigsegv" | "raise_sigsegv" => ("SIGSEGV", libc::SIGSEGV),
            "kill_sigabrt" | "raise_sigabrt" => ("SIGABRT", libc::SIGABRT),
            "kill_sigill" | "raise_sigill" => ("SIGILL", libc::SIGILL),
            "kill_sigbus" | "raise_sigbus" => ("SIGBUS", libc::SIGBUS),
            other => panic!("Unexpected crash_typ: {other}"),
        };
        assert_eq!(
            sig["si_signo"].as_i64().unwrap_or_default(),
            expected.1 as i64
        );
        assert_eq!(
            sig["si_signo_human_readable"].as_str().unwrap_or(""),
            expected.0
        );
    }

    // error.type is signal name for signal-based crashes, ErrorKind otherwise
    let expected_error_type = match crash_typ {
        "null_deref" | "kill_sigsegv" | "raise_sigsegv" => "SIGSEGV",
        "kill_sigabrt" | "raise_sigabrt" => "SIGABRT",
        "kill_sigill" | "raise_sigill" => "SIGILL",
        "kill_sigbus" | "raise_sigbus" => "SIGBUS",
        "unhandled_exception" => "UnhandledException",
        other => panic!("Unexpected crash_typ for error.type: {other}"),
    };
    assert_eq!(
        error["type"], expected_error_type,
        "error.type mismatch, got: {}",
        error["type"]
    );

    // error.message should come from crash_info.error.message or fall back to signal description
    match crash_typ {
        "null_deref" => {
            assert_eq!(error["type"], "SIGSEGV");
            assert!(
                error["message"]
                    .as_str()
                    .unwrap()
                    .contains("Process terminated")
            );
            assert!(error["message"].as_str().unwrap().contains("SIGSEGV"));
        }
        "kill_sigabrt" | "raise_sigabrt" => {
            assert_eq!(error["type"], "SIGABRT");
            assert!(error["message"].as_str().unwrap().contains("SIGABRT"));
        }
        "kill_sigill" | "raise_sigill" => {
            assert_eq!(error["type"], "SIGILL");
            assert!(error["message"].as_str().unwrap().contains("SIGILL"));
        }
        "kill_sigbus" | "raise_sigbus" => {
            assert_eq!(error["type"], "SIGBUS");
            assert!(error["message"].as_str().unwrap().contains("SIGBUS"));
        }
        "kill_sigsegv" | "raise_sigsegv" => {
            assert_eq!(error["type"], "SIGSEGV");
            assert!(error["message"].as_str().unwrap().contains("SIGSEGV"));
        }
        _ => panic!("Unexpected crash_typ: {crash_typ}"),
    }
}

fn extend_path<T: AsRef<Path>>(parent: &Path, path: T) -> PathBuf {
    let mut parent = parent.to_path_buf();
    parent.push(path);
    parent
}

/// Verify that the receiver reads OTel thread contexts from all threads.
#[test]
#[cfg_attr(miri, ignore)]
#[cfg(target_os = "linux")]
fn test_crash_tracking_otel_thread_ctx() {
    use bin_tests::modes::unix::test_022_otel_thread_ctx::{MAIN_SPAN_ID, MAIN_TRACE_ID};

    let config = CrashTestConfig::new(
        BuildProfile::Release,
        TestMode::OtelThreadCtx,
        CrashType::NullDeref,
    );
    let artifacts = StandardArtifacts::new(config.profile);
    let artifacts_map = fetch_built_artifacts(&artifacts.as_slice()).unwrap();

    let validator: ValidatorFn = Box::new(move |payload, _fixtures| {
        let contexts = payload["experimental"]["otel_thread_contexts"]
            .as_array()
            .expect("experimental.otel_thread_contexts should be an array");
        assert!(
            contexts.len() >= 3,
            "expected at least 3 OTel thread contexts (main + 2 workers), got {}",
            contexts.len()
        );

        // Find the crashing thread's context by trace_id.
        let main_ctx = contexts
            .iter()
            .find(|c| c["trace_id"].as_str() == Some(MAIN_TRACE_ID))
            .expect("crashing thread context not found");
        assert_eq!(main_ctx["span_id"].as_str(), Some(MAIN_SPAN_ID));
        assert_eq!(main_ctx["trace_flags"].as_u64(), Some(0x01));

        // Verify worker threads are present by their trace_ids.
        let has_http = contexts
            .iter()
            .any(|c| c["trace_id"].as_str().is_some_and(|t| t.starts_with("aa")));
        let has_db = contexts
            .iter()
            .any(|c| c["trace_id"].as_str().is_some_and(|t| t.starts_with("cc")));
        assert!(has_http, "worker-http thread context not found");
        assert!(has_db, "worker-db thread context not found");

        Ok(())
    });

    run_crash_test_with_artifacts(&config, &artifacts_map, &artifacts, validator).unwrap();
}

/// Tests that OTel thread context collection works through a sidecar (Unix socket) receiver.
/// The collector reads the crashing thread's OTel record from its own TLS (no ptrace)
/// and ptraces the other threads for their records.
#[test]
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_sidecar_otel_thread_ctx() {
    use bin_tests::modes::unix::test_023_sidecar_otel_thread_ctx::{MAIN_SPAN_ID, MAIN_TRACE_ID};

    const RECEIVER_TIMEOUT_MS: &str = "15000";
    const RECEIVER_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

    let profile = BuildProfile::Release;
    let socket_receiver = artifacts::crashtracker_unix_socket_receiver(profile);
    let artifacts = StandardArtifacts::new(profile);
    let all_artifacts: Vec<&ArtifactsBuild> = vec![
        &artifacts.crashtracker_bin,
        &artifacts.crashtracker_receiver,
        &socket_receiver,
    ];
    let artifacts_map = fetch_built_artifacts(&all_artifacts).unwrap();

    let fixtures = bin_tests::test_runner::TestFixtures::new().unwrap();
    let socket_path = fixtures.output_dir.join("crashtracker.sock");
    let socket_path_str = socket_path.to_str().unwrap();

    let mut receiver_proc = KillOnDrop::new(
        process::Command::new(&artifacts_map[&socket_receiver])
            .arg(socket_path_str)
            .env("DD_CRASHTRACKER_RECEIVER_TIMEOUT_MS", RECEIVER_TIMEOUT_MS)
            .spawn()
            .unwrap(),
    );

    assert!(
        wait_for_socket(socket_path_str, std::time::Duration::from_secs(5)),
        "Sidecar receiver did not bind socket within timeout"
    );

    let mut cmd = process::Command::new(&artifacts_map[&artifacts.crashtracker_bin]);
    cmd.arg(format!("file://{}", fixtures.crash_profile_path.display()))
        .arg(&artifacts_map[&artifacts.crashtracker_receiver])
        .arg(&fixtures.output_dir)
        .arg(TestMode::SidecarOtelThreadCtx.as_str())
        .arg(CrashType::NullDeref.as_str())
        .env("DD_TEST_UNIX_SOCKET_PATH", socket_path_str)
        .env("DD_TEST_RECEIVER_PID", receiver_proc.id().to_string())
        .env("DD_CRASHTRACKER_RECEIVER_TIMEOUT_MS", RECEIVER_TIMEOUT_MS);

    let mut child = cmd.spawn().unwrap();
    let exit_status = child.wait().unwrap();
    assert!(
        !exit_status.success(),
        "Expected crash test to exit with failure (signal), got: {exit_status:?}"
    );

    let receiver_status = wait_or_kill(&mut receiver_proc, RECEIVER_WAIT_TIMEOUT);
    assert!(
        receiver_status.success(),
        "Sidecar receiver exited with error: {receiver_status:?}"
    );

    let crash_payload =
        bin_tests::validation::read_and_parse_crash_payload(&fixtures.crash_profile_path).unwrap();

    let contexts = crash_payload["experimental"]["otel_thread_contexts"]
        .as_array()
        .expect("experimental.otel_thread_contexts should be an array");
    assert!(
        contexts.len() >= 3,
        "expected at least 3 OTel thread contexts (main + 2 workers) via sidecar, got {}",
        contexts.len()
    );

    // Verify crashing thread context
    let main_ctx = contexts
        .iter()
        .find(|c| c["trace_id"].as_str() == Some(MAIN_TRACE_ID))
        .expect("crashing thread context not found in sidecar otel test");
    assert_eq!(main_ctx["span_id"].as_str(), Some(MAIN_SPAN_ID));

    // Verify worker thread contexts
    let has_http = contexts
        .iter()
        .any(|c| c["trace_id"].as_str().is_some_and(|t| t.starts_with("aa")));
    let has_db = contexts
        .iter()
        .any(|c| c["trace_id"].as_str().is_some_and(|t| t.starts_with("cc")));
    assert!(has_http, "worker-http thread context not found (sidecar)");
    assert!(has_db, "worker-db thread context not found (sidecar)");
}

#[test]
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_otel_thread_ctx_with_ucontext() {
    use bin_tests::modes::unix::test_022_otel_thread_ctx::{MAIN_SPAN_ID, MAIN_TRACE_ID};

    let config = CrashTestConfig::new(
        BuildProfile::Release,
        TestMode::OtelThreadCtx,
        CrashType::NullDeref,
    )
    .with_env("DD_TEST_UNWIND_FROM_UCONTEXT", "1");
    let artifacts = StandardArtifacts::new(config.profile);
    let artifacts_map = fetch_built_artifacts(&artifacts.as_slice()).unwrap();

    let validator: ValidatorFn = Box::new(move |payload, _fixtures| {
        // Verify OTel contexts are present.
        let contexts = payload["experimental"]["otel_thread_contexts"]
            .as_array()
            .context("experimental.otel_thread_contexts should be an array")?;
        anyhow::ensure!(
            contexts.len() >= 3,
            "expected at least 3 OTel contexts, got {}",
            contexts.len()
        );
        let main_ctx = contexts
            .iter()
            .find(|c| c["trace_id"].as_str() == Some(MAIN_TRACE_ID))
            .context("crashing thread otel context not found")?;
        anyhow::ensure!(
            main_ctx["span_id"].as_str() == Some(MAIN_SPAN_ID),
            "crashing thread span_id mismatch"
        );

        // Verify thread stacks are present.
        let threads = payload["error"]["threads"]
            .as_array()
            .context("error.threads should be an array")?;
        anyhow::ensure!(threads.len() >= 3, "expected at least 3 threads");

        Ok(())
    });

    run_crash_test_with_artifacts(&config, &artifacts_map, &artifacts, validator).unwrap();
}

#[test]
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_sidecar_multi_thread_with_ucontext() {
    const RECEIVER_TIMEOUT_MS: &str = "15000";
    const RECEIVER_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

    let profile = BuildProfile::Release;
    let socket_receiver = artifacts::crashtracker_unix_socket_receiver(profile);
    let artifacts = StandardArtifacts::new(profile);
    let all_artifacts: Vec<&ArtifactsBuild> = vec![
        &artifacts.crashtracker_bin,
        &artifacts.crashtracker_receiver,
        &socket_receiver,
    ];
    let artifacts_map = fetch_built_artifacts(&all_artifacts).unwrap();

    let fixtures = bin_tests::test_runner::TestFixtures::new().unwrap();
    let socket_path = fixtures.output_dir.join("crashtracker.sock");
    let socket_path_str = socket_path.to_str().unwrap();

    let mut receiver_proc = KillOnDrop::new(
        process::Command::new(&artifacts_map[&socket_receiver])
            .arg(socket_path_str)
            .env("DD_CRASHTRACKER_RECEIVER_TIMEOUT_MS", RECEIVER_TIMEOUT_MS)
            .spawn()
            .unwrap(),
    );

    assert!(
        wait_for_socket(socket_path_str, std::time::Duration::from_secs(5)),
        "Sidecar receiver did not bind socket within timeout"
    );

    let mut cmd = process::Command::new(&artifacts_map[&artifacts.crashtracker_bin]);
    cmd.arg(format!("file://{}", fixtures.crash_profile_path.display()))
        .arg(&artifacts_map[&artifacts.crashtracker_receiver])
        .arg(&fixtures.output_dir)
        .arg(TestMode::SidecarMultiThreadCollection.as_str())
        .arg(CrashType::NullDeref.as_str())
        .env("DD_TEST_UNIX_SOCKET_PATH", socket_path_str)
        .env("DD_TEST_RECEIVER_PID", receiver_proc.id().to_string())
        .env("DD_TEST_UNWIND_FROM_UCONTEXT", "1")
        .env("DD_CRASHTRACKER_RECEIVER_TIMEOUT_MS", RECEIVER_TIMEOUT_MS);

    let mut child = cmd.spawn().unwrap();
    let exit_status = child.wait().unwrap();
    assert!(
        !exit_status.success(),
        "Expected crash, got: {exit_status:?}"
    );

    let receiver_status = wait_or_kill(&mut receiver_proc, RECEIVER_WAIT_TIMEOUT);
    assert!(
        receiver_status.success(),
        "Sidecar receiver error: {receiver_status:?}"
    );

    let crash_payload =
        bin_tests::validation::read_and_parse_crash_payload(&fixtures.crash_profile_path).unwrap();

    let all_threads = crash_payload["error"]["threads"]
        .as_array()
        .expect("error.threads should be an array");
    assert!(
        all_threads.len() >= 3,
        "expected at least 3 threads (sidecar + ucontext), got {}",
        all_threads.len()
    );

    for expected in ["ct_worker_0", "ct_worker_1"] {
        let worker = all_threads
            .iter()
            .find(|t| t["name"].as_str() == Some(expected));
        assert!(worker.is_some(), "{expected} not found in threads");
        let frames = worker.unwrap()["stack"]["frames"]
            .as_array()
            .expect("stack.frames should be an array");
        assert!(
            !frames.is_empty(),
            "{expected} should have non-empty stack (sidecar + ucontext)"
        );
    }
}

#[test]
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_sidecar_otel_with_ucontext() {
    use bin_tests::modes::unix::test_023_sidecar_otel_thread_ctx::{MAIN_SPAN_ID, MAIN_TRACE_ID};

    const RECEIVER_TIMEOUT_MS: &str = "15000";
    const RECEIVER_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

    let profile = BuildProfile::Release;
    let socket_receiver = artifacts::crashtracker_unix_socket_receiver(profile);
    let artifacts = StandardArtifacts::new(profile);
    let all_artifacts: Vec<&ArtifactsBuild> = vec![
        &artifacts.crashtracker_bin,
        &artifacts.crashtracker_receiver,
        &socket_receiver,
    ];
    let artifacts_map = fetch_built_artifacts(&all_artifacts).unwrap();

    let fixtures = bin_tests::test_runner::TestFixtures::new().unwrap();
    let socket_path = fixtures.output_dir.join("crashtracker.sock");
    let socket_path_str = socket_path.to_str().unwrap();

    let mut receiver_proc = KillOnDrop::new(
        process::Command::new(&artifacts_map[&socket_receiver])
            .arg(socket_path_str)
            .env("DD_CRASHTRACKER_RECEIVER_TIMEOUT_MS", RECEIVER_TIMEOUT_MS)
            .spawn()
            .unwrap(),
    );

    assert!(
        wait_for_socket(socket_path_str, std::time::Duration::from_secs(5)),
        "Sidecar receiver did not bind socket within timeout"
    );

    let mut cmd = process::Command::new(&artifacts_map[&artifacts.crashtracker_bin]);
    cmd.arg(format!("file://{}", fixtures.crash_profile_path.display()))
        .arg(&artifacts_map[&artifacts.crashtracker_receiver])
        .arg(&fixtures.output_dir)
        .arg(TestMode::SidecarOtelThreadCtx.as_str())
        .arg(CrashType::NullDeref.as_str())
        .env("DD_TEST_UNIX_SOCKET_PATH", socket_path_str)
        .env("DD_TEST_RECEIVER_PID", receiver_proc.id().to_string())
        .env("DD_TEST_UNWIND_FROM_UCONTEXT", "1")
        .env("DD_CRASHTRACKER_RECEIVER_TIMEOUT_MS", RECEIVER_TIMEOUT_MS);

    let mut child = cmd.spawn().unwrap();
    let exit_status = child.wait().unwrap();
    assert!(
        !exit_status.success(),
        "Expected crash, got: {exit_status:?}"
    );

    let receiver_status = wait_or_kill(&mut receiver_proc, RECEIVER_WAIT_TIMEOUT);
    assert!(
        receiver_status.success(),
        "Sidecar receiver error: {receiver_status:?}"
    );

    let crash_payload =
        bin_tests::validation::read_and_parse_crash_payload(&fixtures.crash_profile_path).unwrap();

    // Verify OTel contexts.
    let contexts = crash_payload["experimental"]["otel_thread_contexts"]
        .as_array()
        .expect("experimental.otel_thread_contexts should be an array");
    assert!(
        contexts.len() >= 3,
        "expected at least 3 OTel contexts (sidecar + ucontext), got {}",
        contexts.len()
    );
    let main_ctx = contexts
        .iter()
        .find(|c| c["trace_id"].as_str() == Some(MAIN_TRACE_ID))
        .expect("crashing thread context not found (sidecar + ucontext)");
    assert_eq!(main_ctx["span_id"].as_str(), Some(MAIN_SPAN_ID));

    // Verify threads are collected.
    let all_threads = crash_payload["error"]["threads"]
        .as_array()
        .expect("error.threads should be an array");
    assert!(
        all_threads.len() >= 3,
        "expected at least 3 threads (sidecar + otel + ucontext), got {}",
        all_threads.len()
    );
}

/// Verify that the receiver reads the OTel process context, thread context, and
/// resolves thread context attribute key indices to names from the process
/// context's `threadlocal.attribute_key_map`. Fork-exec receiver path.
#[test]
#[cfg_attr(miri, ignore)]
#[cfg(target_os = "linux")]
fn test_crash_tracking_otel_process_ctx() {
    use bin_tests::modes::unix::test_027_otel_process_ctx::{
        ARRAY_ATTR_KEY, ARRAY_ATTR_VALUE, BOOL_ATTR_KEY, BOOL_ATTR_VALUE, DOUBLE_ATTR_KEY,
        DOUBLE_ATTR_VALUE, EXTRA_ATTR_KEY, EXTRA_ATTR_VALUE, HTTP_METHOD, HTTP_ROUTE, INT_ATTR_KEY,
        INT_ATTR_VALUE, SDK_LANGUAGE, SDK_VERSION, SERVICE_NAME, TRACE_ID,
    };

    let config = CrashTestConfig::new(
        BuildProfile::Release,
        TestMode::OtelProcessCtx,
        CrashType::NullDeref,
    );
    let artifacts = StandardArtifacts::new(config.profile);
    let artifacts_map = fetch_built_artifacts(&artifacts.as_slice()).unwrap();

    let validator: ValidatorFn = Box::new(move |payload, _fixtures| {
        // --- Process context ---
        let proc_ctx = &payload["experimental"]["otel_process_context"];
        assert!(
            !proc_ctx.is_null(),
            "experimental.otel_process_context should be present"
        );

        let resource_attrs = proc_ctx["resource_attributes"]
            .as_array()
            .expect("resource_attributes should be an array");

        let find_attr = |attrs: &[Value], key: &str| -> Option<Value> {
            attrs
                .iter()
                .find(|a| a["key"].as_str() == Some(key))
                .map(|a| a["value"].clone())
        };

        assert_eq!(
            find_attr(resource_attrs, "service.name"),
            Some(Value::String(SERVICE_NAME.to_string())),
        );
        assert_eq!(
            find_attr(resource_attrs, "telemetry.sdk.language"),
            Some(Value::String(SDK_LANGUAGE.to_string())),
        );
        assert_eq!(
            find_attr(resource_attrs, "telemetry.sdk.version"),
            Some(Value::String(SDK_VERSION.to_string())),
        );
        assert_eq!(
            find_attr(resource_attrs, INT_ATTR_KEY),
            Some(Value::Number(INT_ATTR_VALUE.into())),
        );
        assert_eq!(
            find_attr(resource_attrs, DOUBLE_ATTR_KEY),
            Some(Value::Number(
                serde_json::Number::from_f64(DOUBLE_ATTR_VALUE).unwrap()
            )),
        );
        assert_eq!(
            find_attr(resource_attrs, BOOL_ATTR_KEY),
            Some(Value::Bool(BOOL_ATTR_VALUE)),
        );
        let expected_array: Vec<Value> = ARRAY_ATTR_VALUE
            .iter()
            .map(|s| Value::String(s.to_string()))
            .collect();
        assert_eq!(
            find_attr(resource_attrs, ARRAY_ATTR_KEY),
            Some(Value::Array(expected_array)),
        );

        let extra_attrs = proc_ctx["extra_attributes"]
            .as_array()
            .expect("extra_attributes should be an array");
        assert_eq!(
            find_attr(extra_attrs, EXTRA_ATTR_KEY),
            Some(Value::String(EXTRA_ATTR_VALUE.to_string())),
        );

        // --- Thread context with resolved keys ---
        let contexts = payload["experimental"]["otel_thread_contexts"]
            .as_array()
            .expect("otel_thread_contexts should be an array");

        let main_ctx = contexts
            .iter()
            .find(|c| c["trace_id"].as_str() == Some(TRACE_ID))
            .expect("crashing thread context not found");

        let attrs = main_ctx["attributes"]
            .as_array()
            .expect("attributes should be an array");

        let find_thread_attr = |key: &str| -> Option<String> {
            attrs
                .iter()
                .find(|a| a["key"].as_str() == Some(key))
                .and_then(|a| a["value"].as_str().map(String::from))
        };

        assert_eq!(
            find_thread_attr("local_root_span_id"),
            Some("deadbeefcafebabe".to_string()),
        );
        assert_eq!(
            find_thread_attr("http.method"),
            Some(HTTP_METHOD.to_string()),
        );
        assert_eq!(find_thread_attr("http.route"), Some(HTTP_ROUTE.to_string()),);

        Ok(())
    });

    run_crash_test_with_artifacts(&config, &artifacts_map, &artifacts, validator).unwrap();
}

/// Verify that the collector reads and emits the OTel process context via the
/// sidecar (Unix socket) path, exercising `emit_otel_process_context`.
#[test]
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[cfg_attr(miri, ignore)]
fn test_crash_tracking_sidecar_otel_process_ctx() {
    use bin_tests::modes::unix::test_028_sidecar_otel_process_ctx::{
        ARRAY_ATTR_KEY, ARRAY_ATTR_VALUE, BOOL_ATTR_KEY, BOOL_ATTR_VALUE, DOUBLE_ATTR_KEY,
        DOUBLE_ATTR_VALUE, EXTRA_ATTR_KEY, EXTRA_ATTR_VALUE, HTTP_METHOD, HTTP_ROUTE, INT_ATTR_KEY,
        INT_ATTR_VALUE, SDK_LANGUAGE, SDK_VERSION, SERVICE_NAME, TRACE_ID,
    };

    const RECEIVER_TIMEOUT_MS: &str = "15000";
    const RECEIVER_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

    let profile = BuildProfile::Release;
    let socket_receiver = artifacts::crashtracker_unix_socket_receiver(profile);
    let artifacts = StandardArtifacts::new(profile);
    let all_artifacts: Vec<&ArtifactsBuild> = vec![
        &artifacts.crashtracker_bin,
        &artifacts.crashtracker_receiver,
        &socket_receiver,
    ];
    let artifacts_map = fetch_built_artifacts(&all_artifacts).unwrap();

    let fixtures = bin_tests::test_runner::TestFixtures::new().unwrap();
    let socket_path = fixtures.output_dir.join("crashtracker.sock");
    let socket_path_str = socket_path.to_str().unwrap();

    let mut receiver_proc = KillOnDrop::new(
        process::Command::new(&artifacts_map[&socket_receiver])
            .arg(socket_path_str)
            .env("DD_CRASHTRACKER_RECEIVER_TIMEOUT_MS", RECEIVER_TIMEOUT_MS)
            .spawn()
            .unwrap(),
    );

    assert!(
        wait_for_socket(socket_path_str, std::time::Duration::from_secs(5)),
        "Sidecar receiver did not bind socket within timeout"
    );

    let mut cmd = process::Command::new(&artifacts_map[&artifacts.crashtracker_bin]);
    cmd.arg(format!("file://{}", fixtures.crash_profile_path.display()))
        .arg(&artifacts_map[&artifacts.crashtracker_receiver])
        .arg(&fixtures.output_dir)
        .arg(TestMode::SidecarOtelProcessCtx.as_str())
        .arg(CrashType::NullDeref.as_str())
        .env("DD_TEST_UNIX_SOCKET_PATH", socket_path_str)
        .env("DD_TEST_RECEIVER_PID", receiver_proc.id().to_string())
        .env("DD_CRASHTRACKER_RECEIVER_TIMEOUT_MS", RECEIVER_TIMEOUT_MS);

    let mut child = cmd.spawn().unwrap();
    let exit_status = child.wait().unwrap();
    assert!(
        !exit_status.success(),
        "Expected crash test to exit with failure (signal), got: {exit_status:?}"
    );

    let receiver_status = wait_or_kill(&mut receiver_proc, RECEIVER_WAIT_TIMEOUT);
    assert!(
        receiver_status.success(),
        "Sidecar receiver exited with error: {receiver_status:?}"
    );

    let crash_payload =
        bin_tests::validation::read_and_parse_crash_payload(&fixtures.crash_profile_path).unwrap();

    // --- Process context ---
    let proc_ctx = &crash_payload["experimental"]["otel_process_context"];
    assert!(
        !proc_ctx.is_null(),
        "experimental.otel_process_context should be present (sidecar)"
    );

    let resource_attrs = proc_ctx["resource_attributes"]
        .as_array()
        .expect("resource_attributes should be an array");

    let find_attr = |attrs: &[Value], key: &str| -> Option<Value> {
        attrs
            .iter()
            .find(|a| a["key"].as_str() == Some(key))
            .map(|a| a["value"].clone())
    };

    assert_eq!(
        find_attr(resource_attrs, "service.name"),
        Some(Value::String(SERVICE_NAME.to_string())),
    );
    assert_eq!(
        find_attr(resource_attrs, "telemetry.sdk.language"),
        Some(Value::String(SDK_LANGUAGE.to_string())),
    );
    assert_eq!(
        find_attr(resource_attrs, "telemetry.sdk.version"),
        Some(Value::String(SDK_VERSION.to_string())),
    );
    assert_eq!(
        find_attr(resource_attrs, INT_ATTR_KEY),
        Some(Value::Number(INT_ATTR_VALUE.into())),
    );
    assert_eq!(
        find_attr(resource_attrs, DOUBLE_ATTR_KEY),
        Some(Value::Number(
            serde_json::Number::from_f64(DOUBLE_ATTR_VALUE).unwrap()
        )),
    );
    assert_eq!(
        find_attr(resource_attrs, BOOL_ATTR_KEY),
        Some(Value::Bool(BOOL_ATTR_VALUE)),
    );
    let expected_array: Vec<Value> = ARRAY_ATTR_VALUE
        .iter()
        .map(|s| Value::String(s.to_string()))
        .collect();
    assert_eq!(
        find_attr(resource_attrs, ARRAY_ATTR_KEY),
        Some(Value::Array(expected_array)),
    );

    let extra_attrs = proc_ctx["extra_attributes"]
        .as_array()
        .expect("extra_attributes should be an array");
    assert_eq!(
        find_attr(extra_attrs, EXTRA_ATTR_KEY),
        Some(Value::String(EXTRA_ATTR_VALUE.to_string())),
    );

    // --- Thread context with resolved keys ---
    let contexts = crash_payload["experimental"]["otel_thread_contexts"]
        .as_array()
        .expect("otel_thread_contexts should be an array (sidecar)");

    let main_ctx = contexts
        .iter()
        .find(|c| c["trace_id"].as_str() == Some(TRACE_ID))
        .expect("crashing thread context not found (sidecar)");

    let attrs = main_ctx["attributes"]
        .as_array()
        .expect("attributes should be an array");

    let find_thread_attr = |key: &str| -> Option<String> {
        attrs
            .iter()
            .find(|a| a["key"].as_str() == Some(key))
            .and_then(|a| a["value"].as_str().map(String::from))
    };

    assert_eq!(
        find_thread_attr("local_root_span_id"),
        Some("deadbeefcafebabe".to_string()),
    );
    assert_eq!(
        find_thread_attr("http.method"),
        Some(HTTP_METHOD.to_string()),
    );
    assert_eq!(find_thread_attr("http.route"), Some(HTTP_ROUTE.to_string()),);
}
