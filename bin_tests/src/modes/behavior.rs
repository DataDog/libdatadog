// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#![cfg(unix)]
use anyhow::{Context, Result};
use errno::{errno, set_errno};
use libdd_crashtracker::CrashtrackerConfiguration;
use std::ffi::CString;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::time::{Duration, Instant};

use crate::modes::unix::*;
use nix::sys::socket;
use std::os::unix::io::AsRawFd;

/// Defines the additional behavior for a given crashtracking test
pub trait Behavior {
    fn setup(&self, output_dir: &Path, config: &mut CrashtrackerConfiguration) -> Result<()>;
    fn pre(&self, output_dir: &Path) -> Result<()>;
    fn post(&self, output_dir: &Path) -> Result<()>;
}

pub fn fileat_content_equals(dir: &Path, filename: &str, contents: &str) -> anyhow::Result<bool> {
    let filepath = dir.join(filename);
    file_content_equals(&filepath, contents)
}

pub fn file_content_equals(filepath: &Path, contents: &str) -> anyhow::Result<bool> {
    let file_contents = std::fs::read_to_string(filepath)
        .with_context(|| format!("Failed to read file: {}", filepath.display()))?;
    Ok(file_contents.trim() == contents)
}

/// How long to wait for an asynchronously delivered signal's handler to publish its result.
pub const SIGNAL_HANDLER_TIMEOUT: Duration = Duration::from_secs(5);

const SIGNAL_HANDLER_POLL_INTERVAL: Duration = Duration::from_millis(1);

/// Waits for `filepath` to contain `contents`, polling until `timeout` elapses.
pub fn wait_for_file_content(filepath: &Path, contents: &str, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        // Reading directly (rather than through `file_content_equals`) keeps whatever the last
        // observation was around for the error message.
        let observed = std::fs::read_to_string(filepath);
        if matches!(&observed, Ok(found) if found.trim() == contents) {
            return Ok(());
        }

        if Instant::now() >= deadline {
            anyhow::bail!(
                "File {} did not contain {contents:?} within {timeout:?}, last read: {observed:?}",
                filepath.display()
            );
        }

        std::thread::sleep(SIGNAL_HANDLER_POLL_INTERVAL);
    }
}

/// Publishes `path` for a signal handler to write to later, in a form that needs no allocation at
/// delivery time. The previous value is leaked, since a late signal may still be reading it.
pub fn set_handler_path(atom: &AtomicPtr<CString>, path: &Path) -> Result<()> {
    let cpath = CString::new(path.as_os_str().as_encoded_bytes())
        .with_context(|| format!("Path is not a valid C string: {}", path.display()))?;
    atom.store(Box::into_raw(Box::new(cpath)), Ordering::SeqCst);
    Ok(())
}

/// Writes `contents` to the path published by [`set_handler_path`], using only async-signal-safe
/// calls and leaving `errno` as it was found.
///
/// A handler must not allocate. `fork()` can hold the alloctor's lock across its atfork hooks, and
/// these tests fork to generate the very signal being handled, so an allocating handler can
/// interrupt the lock holder and re-enter that lock
pub fn handler_write_msg(atom: &AtomicPtr<CString>, contents: &[u8]) {
    handler_open_and_write(atom, contents, libc::O_TRUNC);
}

/// Like [`handler_write_msg`], but appends instead of truncating, so a handler that runs twice
/// leaves its message twice (callers that expect exactly one delivery can detect a second one).
pub fn handler_append_msg(atom: &AtomicPtr<CString>, contents: &[u8]) {
    handler_open_and_write(atom, contents, libc::O_APPEND);
}

fn handler_open_and_write(atom: &AtomicPtr<CString>, contents: &[u8], mode: libc::c_int) {
    let path = atom.load(Ordering::SeqCst);
    if path.is_null() {
        return;
    }

    let saved_errno = errno();
    // SAFETY: `atom` only ever holds null or a leaked, still-live `CString`.
    unsafe {
        let fd = libc::open(
            (*path).as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | mode,
            0o644,
        );
        if fd >= 0 {
            libc::write(fd, contents.as_ptr().cast(), contents.len());
            libc::close(fd);
        }
    }
    set_errno(saved_errno);
}

pub fn file_append_msg(filepath: &Path, contents: &str) -> Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(filepath)
        .with_context(|| format!("Failed to open file: {}", filepath.display()))?;

    file.write_all(contents.as_bytes())
        .with_context(|| format!("Failed to write to file: {}", filepath.display()))?;

    Ok(())
}

pub fn file_write_msg(filepath: &Path, contents: &str) -> Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(filepath)
        .with_context(|| format!("Failed to open file: {}", filepath.display()))?;

    file.write_all(contents.as_bytes())
        .with_context(|| format!("Failed to write to file: {}", filepath.display()))?;

    Ok(())
}

pub fn atom_to_clone<T: Clone>(atom: &AtomicPtr<T>) -> Result<T> {
    let ptr = atom.load(Ordering::SeqCst);
    anyhow::ensure!(!ptr.is_null(), "Pointer was null");

    // If not null, clone the referenced value
    unsafe {
        ptr.as_ref()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Failed to clone"))
    }
}

/// Publishes `value` through `atom` for a signal handler to read. Like [`set_handler_path`], the
/// previous value is leaked rather than freed, since a late signal may still be reading it.
pub fn set_atomic<T>(atom: &AtomicPtr<T>, value: T) {
    atom.store(Box::into_raw(Box::new(value)), Ordering::SeqCst);
}

pub fn removeat_permissive(dir: &Path, filename: &str) {
    let filepath = dir.join(filename);
    remove_permissive(&filepath);
}

pub fn remove_permissive(filepath: &Path) {
    // Removes the file if it exists.  If it doesn't exist, it's not an error or anything.
    let _ = std::fs::remove_file(filepath);
}

// This helper function is used to trigger a SIGPIPE signal. This is useful to
// verify that the crashtracker correctly suppresses the SIGPIPE signal while it
// emitts information to the collector, and that the SIGPIPE signal can be emitted
// and used normally afterwards, as tested in the following tests:
// - test_001_sigpipe
// - test_005_sigpipe_sigstack
pub fn trigger_sigpipe() -> Result<()> {
    let (reader_fd, writer_fd) = socket::socketpair(
        socket::AddressFamily::Unix,
        socket::SockType::Stream,
        None,
        socket::SockFlag::empty(),
    )?;
    drop(reader_fd);

    let writer_raw_fd = writer_fd.as_raw_fd();
    let write_result =
        unsafe { libc::write(writer_raw_fd, b"Hello".as_ptr() as *const libc::c_void, 5) };

    if write_result != -1 {
        anyhow::bail!("Expected write to fail with SIGPIPE, but it succeeded");
    }

    Ok(())
}

pub fn get_behavior(mode_str: &str) -> Box<dyn Behavior> {
    match mode_str {
        "donothing" => Box::new(test_000_donothing::Test),
        "sigpipe" => Box::new(test_001_sigpipe::Test),
        "sigchld" => Box::new(test_002_sigchld::Test),
        "sigchld_exec" => Box::new(test_003_sigchld_with_exec::Test),
        "donothing_sigstack" => Box::new(test_004_donothing_sigstack::Test),
        "sigpipe_sigstack" => Box::new(test_005_sigpipe_sigstack::Test),
        "sigchld_sigstack" => Box::new(test_006_sigchld_sigstack::Test),
        "chained" => Box::new(test_007_chaining::Test),
        "fork" => Box::new(test_008_fork::Test),
        "prechain_abort" => Box::new(test_009_prechain_with_abort::Test),
        "runtime_callback_frame" => Box::new(test_010_runtime_callback_frame::Test),
        "runtime_callback_string" => Box::new(test_011_runtime_callback_string::Test),
        "runtime_callback_frame_invalid_utf8" => {
            Box::new(test_012_runtime_callback_frame_invalid_utf8::Test)
        }
        "panic_hook_after_fork" => Box::new(test_013_panic_hook_after_fork::Test),
        "panic_hook_string" => Box::new(test_014_panic_hook_string::Test),
        "panic_hook_unknown_type" => Box::new(test_015_panic_hook_unknown_type::Test),
        "errno_preservation" => Box::new(test_016_errno_preservation::Test),
        "multi_thread_collection" => Box::new(test_017_multi_thread_collection::Test),
        "thread_limit" => Box::new(test_018_thread_limit::Test),
        "sidecar_donothing" => Box::new(test_019_sidecar_donothing::Test),
        "sidecar_multi_thread_collection" => {
            Box::new(test_020_sidecar_multi_thread_collection::Test)
        }
        "unhandled_exception_multi_thread" => {
            Box::new(test_021_unhandled_exception_multi_thread::Test)
        }
        "runtime_preload_logger" => Box::new(test_000_donothing::Test),
        "otel_thread_ctx" => Box::new(test_022_otel_thread_ctx::Test),
        "sidecar_otel_thread_ctx" => Box::new(test_023_sidecar_otel_thread_ctx::Test),
        "otel_process_ctx" => Box::new(test_027_otel_process_ctx::Test),
        "sidecar_otel_process_ctx" => Box::new(test_028_sidecar_otel_process_ctx::Test),
        "signal_filter_skip_and_chain" => Box::new(test_024_signal_filter_skip_and_chain::Test),
        "signal_filter_handled_return" => Box::new(test_025_signal_filter_handled_return::Test),
        "signal_filter_reentrant" => Box::new(test_026_signal_filter_reentrant::Test),
        _ => panic!("Unknown mode: {mode_str}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    static SIGPIPE_CAUGHT: AtomicBool = AtomicBool::new(false);

    extern "C" fn sigpipe_handler(_: libc::c_int) {
        SIGPIPE_CAUGHT.store(true, Ordering::SeqCst);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_trigger_sigpipe() {
        use std::mem;
        use std::thread;

        let result = thread::spawn(|| {
            SIGPIPE_CAUGHT.store(false, Ordering::SeqCst);

            let mut sigset: libc::sigset_t = unsafe { mem::zeroed() };
            unsafe {
                libc::sigemptyset(&mut sigset);
            }

            let sigpipe_action = libc::sigaction {
                sa_sigaction: sigpipe_handler as *const () as usize,
                sa_mask: sigset,
                sa_flags: libc::SA_RESTART | libc::SA_SIGINFO,
                #[cfg(target_os = "linux")]
                sa_restorer: None,
            };

            let mut old_action: libc::sigaction = unsafe { mem::zeroed() };
            let install_result =
                unsafe { libc::sigaction(libc::SIGPIPE, &sigpipe_action, &mut old_action) };

            if install_result != 0 {
                return Err("Failed to set up SIGPIPE handler".to_string());
            }

            let trigger_result = trigger_sigpipe();

            thread::sleep(std::time::Duration::from_millis(10));

            let handler_called = SIGPIPE_CAUGHT.load(Ordering::SeqCst);

            unsafe {
                libc::sigaction(libc::SIGPIPE, &old_action, std::ptr::null_mut());
            }

            if trigger_result.is_err() {
                return Err(format!(
                    "trigger_sigpipe should succeed: {:?}",
                    trigger_result
                ));
            }

            if !handler_called {
                return Err("SIGPIPE handler should have been called".to_string());
            }

            Ok(())
        })
        .join();

        match result {
            Ok(Ok(())) => {} // Test passed
            Ok(Err(e)) => panic!("{}", e),
            Err(_) => panic!("Thread panicked during SIGPIPE test"),
        }
    }

    /// A SIGPIPE during crashtracker init makes the handler write "O" to `INVALID`; `post` must
    /// report that before running its own SIGPIPE round.
    fn assert_post_rejects_stray_sigpipe(mode: &str) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("INVALID"), "O").unwrap();

        let err = get_behavior(mode)
            .post(dir.path())
            .expect_err("post must fail when INVALID was written");
        assert!(
            err.to_string().contains("INVALID"),
            "{mode}: unexpected error: {err:#}"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn sigpipe_post_rejects_sigpipe_written_to_invalid() {
        assert_post_rejects_stray_sigpipe("sigpipe");
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn sigpipe_sigstack_post_rejects_sigpipe_written_to_invalid() {
        assert_post_rejects_stray_sigpipe("sigpipe_sigstack");
    }
}
