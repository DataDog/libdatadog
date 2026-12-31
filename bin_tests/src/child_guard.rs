// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Keeps helper processes spawned by tests from outliving a failed test.

use std::ops::{Deref, DerefMut};
use std::process::Child;

/// Owns a spawned [`Child`] and kills and reaps it on drop if it is still running.
///
/// Wrap long-lived helpers (e.g. a sidecar receiver blocked in `accept`) in this so that an
/// assertion failing before the test's own wait/kill doesn't leak the process. It derefs to the
/// inner [`Child`], so existing `&mut Child` helpers keep working.
#[derive(Debug)]
pub struct KillOnDrop(Child);

impl KillOnDrop {
    pub fn new(child: Child) -> Self {
        Self(child)
    }
}

impl From<Child> for KillOnDrop {
    fn from(child: Child) -> Self {
        Self::new(child)
    }
}

impl Deref for KillOnDrop {
    type Target = Child;

    fn deref(&self) -> &Child {
        &self.0
    }
}

impl DerefMut for KillOnDrop {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        // `try_wait` returns the cached status once the child has been reaped, so a child the
        // test already waited for is left alone.
        if let Ok(None) = self.0.try_wait() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::process::Command;

    fn is_running(pid: u32) -> bool {
        let pid = libc::pid_t::try_from(pid).unwrap();
        // SAFETY: signal 0 only checks that the process exists; nothing is delivered.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[cfg_attr(miri, ignore = "spawns a process")]
    #[test]
    fn kill_on_drop_kills_and_reaps_running_child() {
        let guard = KillOnDrop::new(Command::new("sleep").arg("30").spawn().unwrap());
        let pid = guard.id();
        assert!(is_running(pid));

        drop(guard);

        // Killed and reaped: the pid no longer names a process (not even a zombie).
        assert!(
            !is_running(pid),
            "child {pid} outlived its KillOnDrop guard"
        );
    }

    #[cfg_attr(miri, ignore = "spawns a process")]
    #[test]
    fn kill_on_drop_keeps_exit_status_of_waited_child() {
        let mut guard = KillOnDrop::new(Command::new("true").spawn().unwrap());
        let status = guard.wait().unwrap();
        assert!(status.success());
        drop(guard);
    }
}
