// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use super::process_handle::ProcessHandle;
use super::receiver_manager::Receiver;
use super::signal_safe::MonotonicInstant;
use libdd_process_utils::timeout::TimeoutManager;

use super::crash_writer::FdWriter;
use super::emitters::{CrashKindData, emit_crashreport};
use super::signal_safe::{SaFlags, SigHandler, SigSet, set_sigaction};
use crate::shared::configuration::CrashtrackerConfiguration;
use libdd_process_utils::unix_utils::alt_fork;
use thiserror::Error;

type RawFd = i32;

pub(crate) struct Collector {
    pub handle: ProcessHandle,
}

#[derive(Debug, Error)]
pub enum CollectorSpawnError {
    #[error("Failed to fork collector process (error code: {0})")]
    ForkFailed(i32),
}

impl Collector {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn(
        receiver: &Receiver,
        config: &CrashtrackerConfiguration,
        config_str: &str,
        metadata_str: &str,
        message: Option<&str>,
        crash: CrashKindData,
        threads_deadline: MonotonicInstant,
        collector_threads: bool,
    ) -> Result<Self, CollectorSpawnError> {
        // When we spawn the child, our pid becomes the ppid.
        // SAFETY: This function has no safety requirements.
        let pid = unsafe { libc::getpid() };

        // Get the current tid to identify thread info
        let tid = current_tid();

        // The collector needs ptrace only when it is responsible for thread
        // collection. OTel TLS reading is handled in a single pass during
        // thread collection.
        #[cfg(target_os = "linux")]
        let collector_needs_ptrace = collector_threads;
        #[cfg(target_os = "linux")]
        let ptrace_gate = if collector_needs_ptrace {
            make_ptrace_gate()
        } else {
            None
        };
        #[cfg(not(target_os = "linux"))]
        let ptrace_gate = None;

        let fork_result = alt_fork();
        match fork_result {
            0 => {
                // Child (does not exit from this function)
                run_collector_child(
                    config,
                    config_str,
                    metadata_str,
                    message,
                    crash,
                    receiver.handle.uds_fd,
                    pid,
                    tid,
                    ptrace_gate,
                    threads_deadline,
                    collector_threads,
                );
            }
            pid if pid > 0 => {
                #[cfg(target_os = "linux")]
                if let Some((read_fd, write_fd)) = ptrace_gate {
                    // SAFETY: both calls are async-signal-safe. Closing the write end is what
                    // releases the child, so it must come after the grant.
                    unsafe {
                        libc::prctl(libc::PR_SET_PTRACER, pid as libc::c_ulong);
                        libc::close(read_fd);
                        libc::close(write_fd);
                    }
                }
                Ok(Self {
                    handle: ProcessHandle::new(receiver.handle.uds_fd, Some(pid)),
                })
            }
            code => {
                // Error
                Err(CollectorSpawnError::ForkFailed(code))
            }
        }
    }

    pub fn finish(self, timeout_manager: &TimeoutManager) {
        self.handle.finish(timeout_manager);
    }
}

/// A pipe the collector child blocks on until we have granted it ptrace permission.
///
/// `None` when the pipe cannot be created: the child then proceeds without waiting and simply
/// collects no threads, rather than blocking on a gate that will never open.
#[cfg(target_os = "linux")]
fn make_ptrace_gate() -> Option<(RawFd, RawFd)> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: pipe() fills the two-element array and is async-signal-safe.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return None;
    }
    Some((fds[0], fds[1]))
}

#[cfg(target_os = "linux")]
fn current_tid() -> libc::pid_t {
    // Prefer the raw syscall to avoid linking against libc's gettid symbol on glibc versions
    // where it may not be exposed.
    unsafe { libc::syscall(libc::SYS_gettid) as libc::pid_t }
}

#[cfg(not(target_os = "linux"))]
fn current_tid() -> libc::pid_t {
    0
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_collector_child(
    config: &CrashtrackerConfiguration,
    config_str: &str,
    metadata_str: &str,
    message: Option<&str>,
    crash: CrashKindData,
    uds_fd: RawFd,
    ppid: libc::pid_t,
    crashing_tid: libc::pid_t,
    ptrace_gate: Option<(RawFd, RawFd)>,
    threads_deadline: MonotonicInstant,
    collector_threads: bool,
) -> ! {
    // Close stdio
    let _ = unsafe { libc::close(0) };
    let _ = unsafe { libc::close(1) };
    let _ = unsafe { libc::close(2) };

    // Disable SIGPIPE
    let _ = unsafe {
        set_sigaction(
            libc::SIGPIPE,
            SigHandler::SigIgn,
            SaFlags::empty(),
            &SigSet::empty(),
        )
    };

    // Wait for the crashing process to grant us ptrace permission before touching its
    // threads; it closes the write end once the grant is in place.
    #[cfg(target_os = "linux")]
    if let Some((read_fd, write_fd)) = ptrace_gate {
        // SAFETY: read and close are async-signal-safe, and these fds are ours after the fork.
        unsafe {
            libc::close(write_fd);
            let mut byte = 0u8;
            while libc::read(read_fd, &mut byte as *mut u8 as *mut libc::c_void, 1) > 0 {}
            libc::close(read_fd);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = ptrace_gate;

    // Emit crashreport
    let mut writer = FdWriter::new(uds_fd);

    let report = emit_crashreport(
        &mut writer,
        config,
        config_str,
        metadata_str,
        message,
        crash,
        ppid,
        crashing_tid,
        threads_deadline,
        collector_threads,
    );
    if let Err(_e) = report {
        // Give the receiver EOF so it can exit cleanly, then exit with failure.
        writer.shutdown_write();
        unsafe { libc::_exit(libc::EXIT_FAILURE) };
    }

    // Exit normally
    unsafe { libc::_exit(0) };
}
