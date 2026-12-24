// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Bounded shutdown of the thread of an in-process (thread mode) master listener.

use std::io;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long `MasterListener::shutdown` waits for the listener thread to end.
///
/// A healthy listener ends after its final flush, which retries an unreachable agent for a few
/// seconds. This is twice the flush budget of a failed listener (`entry::FAILED_FLUSH_TIMEOUT`).
pub(crate) const LISTENER_JOIN_TIMEOUT: Duration = Duration::from_secs(10);

/// Joins `handle` if its thread ends within `timeout`, thread-local destructors included.
///
/// Otherwise the thread is detached and an error is returned, instead of blocking the host's
/// shutdown forever, for example on a lock that a `fork()` left held. Before detaching, the module
/// containing this code is pinned for the rest of the process: the host may unload it right after
/// (PHP unloads its extensions after their module shutdown), and the detached thread must never
/// run code that is no longer mapped.
///
/// The standard library has no join with a timeout, and `JoinHandle::is_finished` turns true
/// before the thread-local destructors of the thread run, which `JoinHandle::join` then waits for.
/// So a helper thread joins, and only the wait for its outcome is bounded.
pub(crate) fn join_within(handle: JoinHandle<()>, timeout: Duration) -> io::Result<()> {
    let (handle_tx, handle_rx) = mpsc::sync_channel::<JoinHandle<()>>(1);
    let (outcome_tx, outcome_rx) = mpsc::sync_channel::<bool>(1);
    let joiner = std::thread::Builder::new()
        .name("dd-listener-join".to_owned())
        .spawn(move || {
            if let Ok(handle) = handle_rx.recv() {
                // Separate statements: a panic payload is dropped before the caller wakes up.
                let joined = handle.join().is_ok();
                let _ = outcome_tx.send(joined);
            }
        });
    let joiner = match joiner {
        Ok(joiner) => joiner,
        Err(spawn_error) => {
            // No thread to join with, and a join could wait on thread-local destructors for good.
            // Give the closure its time to end, then detach the thread either way. This is an
            // error even if the closure returned: its thread-local destructors may still run.
            let deadline = Instant::now() + timeout;
            while !handle.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let (kind, what) = if handle.is_finished() {
                (
                    io::ErrorKind::Other,
                    format!(
                        "Could not start a thread to join the listener thread ({spawn_error}); \
                         its function returned, but its thread-local destructors may still run"
                    ),
                )
            } else {
                (
                    io::ErrorKind::TimedOut,
                    format!(
                        "Listener thread still running after {timeout:?}, and no thread could \
                         join it ({spawn_error})"
                    ),
                )
            };
            return Err(detach(handle, kind, what));
        }
    };
    // Cannot fail: the joiner holds the receiver until it receives.
    let _ = handle_tx.send(handle);
    match outcome_rx.recv_timeout(timeout) {
        Ok(joined) => {
            // The joiner only returns now. Joining it keeps the host from unloading this code
            // while the joiner still runs it.
            let _ = joiner.join();
            if joined {
                Ok(())
            } else {
                Err(io::Error::other("Failed to join listener thread"))
            }
        }
        // The joiner, and the listener thread it waits for, run on detached.
        Err(_) => Err(detach(
            joiner,
            io::ErrorKind::TimedOut,
            format!("Listener thread still running after {timeout:?}"),
        )),
    }
}

/// Pins this module, drops `handle`, which detaches its thread, and returns an error of `kind`
/// that starts with `what` and tells whether the pin worked.
fn detach<T>(handle: JoinHandle<T>, kind: io::ErrorKind, what: String) -> io::Error {
    let pinned = pin_this_module();
    drop(handle);
    let message = match pinned {
        Ok(()) => format!("{what}; detached it and kept its code loaded"),
        Err(e) => format!("{what}; detached it, but could not keep its code loaded: {e}"),
    };
    io::Error::new(kind, message)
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
    use std::cell::RefCell;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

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

    /// Runs `on_drop` when the thread that stored it ends, after its closure returned.
    struct OnThreadExit(Option<Box<dyn FnOnce()>>);
    impl Drop for OnThreadExit {
        fn drop(&mut self) {
            if let Some(on_drop) = self.0.take() {
                on_drop();
            }
        }
    }
    thread_local! {
        static ON_EXIT: RefCell<OnThreadExit> = const { RefCell::new(OnThreadExit(None)) };
    }

    /// `is_finished` turns true before thread-local destructors run: the timeout must cover them.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn detaches_a_thread_whose_thread_local_destructor_does_not_end_in_time() {
        let (release, blocked) = mpsc::channel::<()>();
        let (entered_tx, entered) = mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            ON_EXIT.with(|on_exit| {
                on_exit.borrow_mut().0 = Some(Box::new(move || {
                    let _ = entered_tx.send(());
                    let _ = blocked.recv();
                }))
            });
        });
        // Only the destructor is left: the closure returned, which `is_finished` reports.
        entered.recv().unwrap();
        assert!(handle.is_finished());

        let started = Instant::now();
        let error = join_within(handle, Duration::from_millis(200)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));
        // Let the detached thread end.
        drop(release);
    }

    /// A join that succeeds returns once the thread-local destructors of the thread ran.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn joins_a_thread_once_its_thread_local_destructors_ran() {
        let destructed = Arc::new(AtomicBool::new(false));
        let flag = destructed.clone();
        let handle = std::thread::spawn(move || {
            ON_EXIT.with(|on_exit| {
                on_exit.borrow_mut().0 = Some(Box::new(move || {
                    std::thread::sleep(Duration::from_millis(100));
                    flag.store(true, Ordering::SeqCst);
                }))
            });
        });
        join_within(handle, Duration::from_secs(10)).unwrap();
        assert!(destructed.load(Ordering::SeqCst));
    }
}
