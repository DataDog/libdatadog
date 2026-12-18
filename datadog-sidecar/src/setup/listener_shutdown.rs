// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Bounded shutdown of the thread of an in-process (thread mode) master listener.

use std::io;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long `MasterListener::shutdown` waits for the listener thread to end.
///
/// A healthy listener ends after its final flush, which retries an unreachable agent for a few
/// seconds. This is twice the flush budget of a failed listener (`entry::FAILED_FLUSH_TIMEOUT`).
pub(crate) const LISTENER_JOIN_TIMEOUT: Duration = Duration::from_secs(10);

/// Joins `handle` if its thread ends within `timeout`.
///
/// Otherwise the thread is detached and an error is returned, instead of blocking the host's
/// shutdown forever, for example on a lock that a `fork()` left held. Before detaching, the module
/// containing this code is pinned for the rest of the process: the host may unload it right after
/// (PHP unloads its extensions after their module shutdown), and the detached thread must never
/// run code that is no longer mapped.
pub(crate) fn join_within(handle: JoinHandle<()>, timeout: Duration) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            let pinned = pin_this_module();
            drop(handle);
            let message = match pinned {
                Ok(()) => format!(
                    "Listener thread still running after {timeout:?}; detached it and kept its code \
                     loaded"
                ),
                Err(e) => format!(
                    "Listener thread still running after {timeout:?}; detached it, but could not \
                     keep its code loaded: {e}"
                ),
            };
            return Err(io::Error::new(io::ErrorKind::TimedOut, message));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    handle
        .join()
        .map_err(|_| io::Error::other("Failed to join listener thread"))
}

/// Keeps the loaded object containing this function mapped until the process exits.
#[cfg(unix)]
fn pin_this_module() -> io::Result<()> {
    let address = pin_this_module as fn() -> io::Result<()> as *const libc::c_void;
    let mut info = core::mem::MaybeUninit::<libc::Dl_info>::zeroed();
    // SAFETY: `dladdr` only reads the address and fills `info`.
    let found = unsafe { libc::dladdr(address, info.as_mut_ptr()) };
    // SAFETY: `info` was zero-initialized, which is a valid `Dl_info`, and `dladdr` only fills it.
    let info = unsafe { info.assume_init() };
    if found == 0 || info.dli_fname.is_null() {
        return Err(io::Error::other(
            "no loaded object contains the listener code",
        ));
    }
    // SAFETY: `dli_fname` names the object containing this function, as a C string valid while it
    // stays loaded. `RTLD_NOLOAD` only returns that already loaded object, and `RTLD_NODELETE`
    // keeps it mapped until the process exits. The handle is deliberately never closed. The main
    // executable, which is never unloaded, may not be found by its name: that error is harmless.
    let handle = unsafe {
        libc::dlopen(
            info.dli_fname,
            libc::RTLD_NOW | libc::RTLD_NOLOAD | libc::RTLD_NODELETE,
        )
    };
    if handle.is_null() {
        return Err(io::Error::other(
            "dlopen(RTLD_NOLOAD | RTLD_NODELETE) did not find the object of the listener code",
        ));
    }
    Ok(())
}

/// Keeps the module containing this function loaded until the process exits.
#[cfg(windows)]
fn pin_this_module() -> io::Result<()> {
    use windows_sys::Win32::Foundation::HMODULE;
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_PIN, GetModuleHandleExW,
    };

    let address = pin_this_module as fn() -> io::Result<()> as *const u16;
    // SAFETY: an all-zero `HMODULE` is the null handle; it is only written by the call below.
    let mut module: HMODULE = unsafe { core::mem::zeroed() };
    // SAFETY: with `FROM_ADDRESS`, the name argument is an address inside the module to look up,
    // here this function. `PIN` keeps that module loaded until the process exits.
    let found = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
            address,
            &mut module,
        )
    };
    if found == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    #[cfg_attr(miri, ignore)]
    fn joins_a_thread_that_ends_in_time() {
        let handle = std::thread::spawn(|| std::thread::sleep(Duration::from_millis(50)));
        join_within(handle, Duration::from_secs(10)).unwrap();
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn detaches_a_thread_that_does_not_end_in_time() {
        let (release, blocked) = mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let _ = blocked.recv();
        });

        let started = Instant::now();
        let error = join_within(handle, Duration::from_millis(200)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));
        // Let the detached thread end.
        drop(release);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn reports_a_listener_thread_that_panicked() {
        let handle = std::thread::Builder::new()
            .name("listener-panics-on-purpose".to_owned())
            .spawn(|| panic!("listener thread panics on purpose"))
            .unwrap();
        let error = join_within(handle, Duration::from_secs(10)).unwrap_err();
        assert_ne!(error.kind(), io::ErrorKind::TimedOut);
    }
}
