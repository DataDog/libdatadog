// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0
//
// Checks that a signal filter callback returning `HandledReturnImmediately` does not chain to the
// previous handler, emits no crash report, and leaves the crashtracker armed.
//
// 1. setup() installs this test's SIGSEGV handler (chained by crashtracker).
// 2. post() registers the filter, then raises SIGSEGV: the filter returns
//    `HandledReturnImmediately`, so the chained handler is not called.
// 3. The app then does a null deref: the filter returns `ReportCrash`, crashtracker reports it, and
//    the chained handler exits.
//
// The integration test checks that the report is for the null deref (not the raised SIGSEGV),
// and that the status file is "FILTER_CALLS=2 CHAINED_CALLS=1".
use crate::modes::behavior::{Behavior, handler_write_msg, set_handler_path};
use libdd_crashtracker::{
    CrashtrackerConfiguration, SignalFilterAction, register_signal_filter_callback,
};
use nix::sys::signal::{self, SaFlags, SigAction, SigHandler, SigSet, Signal, raise};
use std::ffi::CString;
use std::path::Path;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

pub const STATUS_FILENAME: &str = "signal_filter_status";
static STATUS_PATH: AtomicPtr<CString> = AtomicPtr::new(std::ptr::null_mut());
static FILTER_CALLS: AtomicUsize = AtomicUsize::new(0);
static CHAINED_CALLS: AtomicUsize = AtomicUsize::new(0);

pub struct Test;

impl Behavior for Test {
    fn setup(
        &self,
        output_dir: &Path,
        _config: &mut CrashtrackerConfiguration,
    ) -> anyhow::Result<()> {
        set_handler_path(&STATUS_PATH, &output_dir.join(STATUS_FILENAME))?;
        let sig_action = SigAction::new(
            SigHandler::SigAction(segv_sigaction),
            SaFlags::empty(),
            SigSet::empty(),
        );
        // SAFETY: the handler only uses async-signal-safe calls.
        unsafe { signal::sigaction(signal::SIGSEGV, &sig_action) }?;
        Ok(())
    }

    fn pre(&self, _output_dir: &Path) -> anyhow::Result<()> {
        Ok(())
    }

    fn post(&self, _output_dir: &Path) -> anyhow::Result<()> {
        register_signal_filter_callback(filter)?;
        raise(Signal::SIGSEGV)?;
        anyhow::ensure!(
            FILTER_CALLS.load(Ordering::SeqCst) == 1,
            "filter was not called for the raised signal"
        );
        Ok(())
    }
}

unsafe extern "C" fn filter(
    _signum: i32,
    _sig_info: *mut libc::siginfo_t,
    _ucontext: *mut libc::c_void,
) -> SignalFilterAction {
    if FILTER_CALLS.fetch_add(1, Ordering::SeqCst) == 0 {
        SignalFilterAction::HandledReturnImmediately
    } else {
        SignalFilterAction::ReportCrash
    }
}

extern "C" fn segv_sigaction(_: i32, _: *mut libc::siginfo_t, _: *mut libc::c_void) {
    let chained_calls = CHAINED_CALLS.fetch_add(1, Ordering::SeqCst) + 1;
    let msg: &[u8] = if FILTER_CALLS.load(Ordering::SeqCst) == 2 && chained_calls == 1 {
        b"FILTER_CALLS=2 CHAINED_CALLS=1"
    } else {
        b"UNEXPECTED_CALLS"
    };
    handler_write_msg(&STATUS_PATH, msg);
    // SAFETY: _exit is async-signal-safe.
    unsafe { libc::_exit(128 + libc::SIGSEGV) };
}
