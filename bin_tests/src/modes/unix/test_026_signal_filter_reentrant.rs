// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0
//
// Checks that a signal raised inside the signal filter callback, on the same thread, does not
// call the callback again and is reported as a crash.
//
// 1. setup() installs this test's SIGSEGV handler (chained by crashtracker).
// 2. post() registers a filter that raises SIGSEGV. The app then does a null deref.
// 3. The filter is called for the null deref and raises SIGSEGV. The nested signal skips the
//    filter, crashtracker reports it, and the chained handler exits.
//
// The integration test checks that a report was emitted and that the status file is "FILTER_CALLS=1
// IN_FILTER=1": the callback ran once, and the report and the chained handler came from the nested
// signal, while the callback was still running. (The callback never returns, and its return value,
// `SkipAndChain`, would not report.)
use crate::modes::behavior::{Behavior, handler_write_msg, set_handler_path};
use libdd_crashtracker::{
    CrashtrackerConfiguration, SignalFilterAction, register_signal_filter_callback,
};
use nix::sys::signal::{self, SaFlags, SigAction, SigHandler, SigSet};
use std::ffi::CString;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};

pub const STATUS_FILENAME: &str = "signal_filter_status";
static STATUS_PATH: AtomicPtr<CString> = AtomicPtr::new(std::ptr::null_mut());
static FILTER_CALLS: AtomicUsize = AtomicUsize::new(0);
static IN_FILTER: AtomicBool = AtomicBool::new(false);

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
        Ok(())
    }
}

unsafe extern "C" fn filter(
    signum: i32,
    _sig_info: *mut libc::siginfo_t,
    _ucontext: *mut libc::c_void,
) -> SignalFilterAction {
    FILTER_CALLS.fetch_add(1, Ordering::SeqCst);
    IN_FILTER.store(true, Ordering::SeqCst);
    // SAFETY: raise is async-signal-safe. The crashtracker handler uses SA_NODEFER, so the
    // signal is delivered now, on this thread.
    unsafe { libc::raise(signum) };
    // Not reached: the chained handler exits during the nested signal.
    IN_FILTER.store(false, Ordering::SeqCst);
    SignalFilterAction::SkipAndChain
}

extern "C" fn segv_sigaction(_: i32, _: *mut libc::siginfo_t, _: *mut libc::c_void) {
    let msg: &[u8] = if FILTER_CALLS.load(Ordering::SeqCst) == 1 && IN_FILTER.load(Ordering::SeqCst)
    {
        b"FILTER_CALLS=1 IN_FILTER=1"
    } else {
        b"UNEXPECTED_CALLS"
    };
    handler_write_msg(&STATUS_PATH, msg);
    // SAFETY: _exit is async-signal-safe.
    unsafe { libc::_exit(128 + libc::SIGSEGV) };
}
