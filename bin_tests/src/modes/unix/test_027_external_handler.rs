// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Tests that `init_without_handlers` + `report_signal_crash` works as a
//! two-step API for external signal handlers.
//!
//! The test binary calls `init_without_handlers()` (not `init()`) for this
//! mode. The behavior installs its own SIGSEGV handler which calls
//! `report_signal_crash()` — consuming the pre-stored config/metadata with
//! only async-signal-safe operations.

use crate::modes::behavior::Behavior;
use libdd_crashtracker::CrashtrackerConfiguration;
use std::path::Path;

pub struct Test;

impl Behavior for Test {
    fn setup(
        &self,
        _output_dir: &Path,
        _config: &mut CrashtrackerConfiguration,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn pre(&self, _output_dir: &Path) -> anyhow::Result<()> {
        Ok(())
    }

    fn post(&self, _output_dir: &Path) -> anyhow::Result<()> {
        // init_without_handlers() was called by the test binary (instead of
        // init()). Config, metadata, and receiver config are pre-stored.
        // Now install our own signal handler.
        install_external_handler();
        Ok(())
    }
}

/// Custom SIGSEGV handler. Calls report_signal_crash to consume the
/// pre-stored config/metadata via async-signal-safe operations, then
/// restores SIG_DFL.
unsafe extern "C" fn external_segv_handler(
    sig: libc::c_int,
    info: *mut libc::siginfo_t,
    ctx: *mut libc::c_void,
) {
    let _ = libdd_crashtracker::report_signal_crash(
        info as *const libc::siginfo_t,
        ctx as *const libc::ucontext_t,
        Some("Crash reported by external handler"),
    );

    // Restore default handler and return — the kernel re-delivers the signal
    unsafe {
        let mut sa: libc::sigaction = core::mem::zeroed();
        sa.sa_sigaction = libc::SIG_DFL;
        libc::sigaction(sig, &sa, core::ptr::null_mut());
    }
}

fn install_external_handler() {
    unsafe {
        let mut sa: libc::sigaction = core::mem::zeroed();
        sa.sa_sigaction = external_segv_handler as *const () as usize;
        sa.sa_flags = libc::SA_SIGINFO | libc::SA_NODEFER;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGSEGV, &sa, core::ptr::null_mut());
    }
}
