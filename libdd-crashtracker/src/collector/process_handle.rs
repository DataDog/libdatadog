// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use libdd_process_utils::timeout::TimeoutManager;
use libdd_process_utils::unix_utils::wait_for_pollhup;

type RawFd = i32;

pub(crate) struct ProcessHandle {
    pub uds_fd: RawFd,
    pub pid: Option<i32>,
}

impl ProcessHandle {
    pub fn new(uds_fd: RawFd, pid: Option<i32>) -> Self {
        Self { uds_fd, pid }
    }

    pub fn finish(&self, timeout_manager: &TimeoutManager) {
        let result = wait_for_pollhup(self.uds_fd, timeout_manager);
        debug_assert_eq!(result, Ok(true), "wait_for_pollhup failed: {result:?}");

        if let Some(pid) = self.pid {
            // If we have less than the minimum amount of time, give ourselves a few scheduler
            // slices worth of headroom to help guarantee that we don't leak a zombie process.
            let kill_result = unsafe { libc::kill(pid, libc::SIGKILL) };
            if kill_result != 0 {
                let errno = super::signal_safe::errno_raw();
                if errno == libc::ESRCH {
                    // Child has already exited, which is fine; no action needed
                } else {
                    super::crash_writer::stderr_write_num("Warning: kill(", pid, "");
                    super::crash_writer::stderr_write_num(
                        ", SIGKILL) failed with errno ",
                        errno,
                        "\n",
                    );
                    debug_assert_eq!(
                        errno,
                        libc::ESRCH,
                        "kill failed with result: {kill_result}, errno: {errno}"
                    );
                }
            }

            let result = super::signal_safe::reap_child_non_blocking(pid, timeout_manager);
            // Ok(true):  child was successfully reaped
            // Ok(false): child was already reaped (ECHILD) -> no zombie risk
            //            This can happen because we defer SIGCHLD during crash handling
            debug_assert!(
                matches!(result, Ok(true) | Ok(false)),
                "reap_child_non_blocking failed: {result:?}"
            );
        }
    }
}
