// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Minimal, `no_std`-compatible wrappers around POSIX signal APIs.
//!
//! These replace the `nix` crate's signal types in the collector with thin
//! wrappers over raw `libc` calls. All functions used here are
//! async-signal-safe per POSIX.

use core::mem::MaybeUninit;

// ---------------------------------------------------------------------------
// sigset_t wrapper
// ---------------------------------------------------------------------------

/// A thin wrapper around `libc::sigset_t`.
#[derive(Clone, Copy)]
pub(crate) struct SigSet(libc::sigset_t);

impl SigSet {
    /// Create an empty signal set.
    pub fn empty() -> Self {
        let mut set = MaybeUninit::<libc::sigset_t>::uninit();
        // SAFETY: sigemptyset is async-signal-safe and initializes the set.
        unsafe {
            libc::sigemptyset(set.as_mut_ptr());
            Self(set.assume_init())
        }
    }

    /// Add a signal to the set.
    pub fn add(&mut self, signum: libc::c_int) {
        // SAFETY: sigaddset is async-signal-safe. The set was initialized by
        // `empty()`.
        unsafe {
            libc::sigaddset(&mut self.0, signum);
        }
    }

    /// Return a pointer to the inner `sigset_t` for passing to libc functions.
    pub fn as_ptr(&self) -> *const libc::sigset_t {
        &self.0
    }

    /// Return a mutable pointer to the inner `sigset_t`.
    pub fn as_mut_ptr(&mut self) -> *mut libc::sigset_t {
        &mut self.0
    }
}

// ---------------------------------------------------------------------------
// sigaction wrapper
// ---------------------------------------------------------------------------

/// The kind of handler installed for a signal.
#[derive(Clone, Copy)]
pub(crate) enum SigHandler {
    /// Default signal disposition.
    SigDfl,
    /// Ignore the signal.
    SigIgn,
    /// Simple handler: `extern "C" fn(signum)`.
    Handler(extern "C" fn(libc::c_int)),
    /// Extended handler: `extern "C" fn(signum, *mut siginfo_t, *mut c_void)`.
    SigAction(extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void)),
}

/// Flags for `sigaction`. Wraps `libc::SA_*` constants.
#[derive(Clone, Copy)]
pub(crate) struct SaFlags(libc::c_int);

impl SaFlags {
    pub const fn empty() -> Self {
        Self(0)
    }

    pub const SA_ONSTACK: Self = Self(libc::SA_ONSTACK);
    pub const SA_NODEFER: Self = Self(libc::SA_NODEFER);
}

impl core::ops::BitOr for SaFlags {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

/// A saved signal action, suitable for restoring later.
///
/// Wraps a raw `libc::sigaction` struct. Stored by `SaGuard` and
/// `signal_handler_manager` to chain/restore previous handlers.
#[derive(Clone, Copy)]
pub(crate) struct SavedSigAction {
    inner: libc::sigaction,
}

impl SavedSigAction {
    /// Inspect the handler type for chaining purposes.
    pub fn handler(&self) -> SigHandler {
        let sa = &self.inner;
        if sa.sa_sigaction == libc::SIG_DFL {
            SigHandler::SigDfl
        } else if sa.sa_sigaction == libc::SIG_IGN {
            SigHandler::SigIgn
        } else if sa.sa_flags & libc::SA_SIGINFO != 0 {
            // SAFETY: When SA_SIGINFO is set, sa_sigaction is a pointer to
            // an `extern "C" fn(c_int, *mut siginfo_t, *mut c_void)`.
            let f: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
                unsafe { core::mem::transmute(sa.sa_sigaction) };
            SigHandler::SigAction(f)
        } else {
            // SAFETY: When SA_SIGINFO is not set, sa_sigaction (which aliases
            // sa_handler) is a pointer to an `extern "C" fn(c_int)`.
            let f: extern "C" fn(libc::c_int) = unsafe { core::mem::transmute(sa.sa_sigaction) };
            SigHandler::Handler(f)
        }
    }
}

/// Install a new signal handler and return the previous one.
///
/// # Safety
/// The caller must ensure that `handler` is valid for the given signal and
/// that concurrent signal delivery is acceptable during the brief window
/// between the old and new handler.
pub(crate) unsafe fn set_sigaction(
    signum: libc::c_int,
    handler: SigHandler,
    flags: SaFlags,
    mask: &SigSet,
) -> Result<SavedSigAction, i32> {
    let mut sa: libc::sigaction = unsafe { core::mem::zeroed() };
    sa.sa_mask = *unsafe { &*mask.as_ptr() };
    sa.sa_flags = flags.0;

    match handler {
        SigHandler::SigDfl => {
            sa.sa_sigaction = libc::SIG_DFL;
        }
        SigHandler::SigIgn => {
            sa.sa_sigaction = libc::SIG_IGN;
        }
        SigHandler::Handler(f) => {
            sa.sa_sigaction = f as usize;
        }
        SigHandler::SigAction(f) => {
            sa.sa_sigaction = f as usize;
            sa.sa_flags |= libc::SA_SIGINFO;
        }
    }

    let mut old_sa: libc::sigaction = unsafe { core::mem::zeroed() };
    // SAFETY: sigaction is async-signal-safe.
    let ret = unsafe { libc::sigaction(signum, &sa, &mut old_sa) };
    if ret != 0 {
        return Err(errno_raw());
    }
    Ok(SavedSigAction { inner: old_sa })
}

/// Restore a previously saved signal action.
///
/// # Safety
/// Same constraints as `set_sigaction`.
pub(crate) unsafe fn restore_sigaction(
    signum: libc::c_int,
    saved: &SavedSigAction,
) -> Result<(), i32> {
    // SAFETY: sigaction is async-signal-safe.
    let ret = unsafe { libc::sigaction(signum, &saved.inner, core::ptr::null_mut()) };
    if ret != 0 {
        return Err(errno_raw());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// sigprocmask wrapper
// ---------------------------------------------------------------------------

/// Block additional signals (SIG_BLOCK), saving the old mask.
pub(crate) fn sigprocmask_block(to_block: &SigSet, old_mask: &mut SigSet) -> Result<(), i32> {
    // SAFETY: sigprocmask is async-signal-safe.
    let ret =
        unsafe { libc::sigprocmask(libc::SIG_BLOCK, to_block.as_ptr(), old_mask.as_mut_ptr()) };
    if ret != 0 {
        return Err(errno_raw());
    }
    Ok(())
}

/// Restore a signal mask (SIG_SETMASK).
pub(crate) fn sigprocmask_setmask(mask: &SigSet) -> Result<(), i32> {
    // SAFETY: sigprocmask is async-signal-safe.
    let ret = unsafe { libc::sigprocmask(libc::SIG_SETMASK, mask.as_ptr(), core::ptr::null_mut()) };
    if ret != 0 {
        return Err(errno_raw());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// socketpair wrapper
// ---------------------------------------------------------------------------

/// Create a Unix-domain stream socket pair. Returns `(fd_a, fd_b)`.
pub(crate) fn unix_socketpair() -> Result<(i32, i32), i32> {
    let mut fds = [0i32; 2];
    // SAFETY: socketpair is not async-signal-safe per POSIX, but it only
    // allocates kernel resources (no user-space locks). It is called in the
    // signal handler path only before forking the receiver child.
    let ret = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
    if ret != 0 {
        return Err(errno_raw());
    }
    Ok((fds[0], fds[1]))
}

// ---------------------------------------------------------------------------
// errno helper
// ---------------------------------------------------------------------------

/// Read the raw errno value. Async-signal-safe.
pub(crate) fn errno_raw() -> i32 {
    // SAFETY: reading errno is always safe and async-signal-safe.
    // The function name differs by platform.
    #[cfg(target_os = "linux")]
    unsafe {
        *libc::__errno_location()
    }
    #[cfg(target_os = "macos")]
    unsafe {
        *libc::__error()
    }
}

/// Set the raw errno value. Async-signal-safe.
pub(crate) fn set_errno_raw(val: i32) {
    #[cfg(target_os = "linux")]
    unsafe {
        *libc::__errno_location() = val;
    }
    #[cfg(target_os = "macos")]
    unsafe {
        *libc::__error() = val;
    }
}

// ---------------------------------------------------------------------------
// MonotonicInstant (no_std replacement for std::time::Instant)
// ---------------------------------------------------------------------------

/// A monotonic timestamp backed by `clock_gettime(CLOCK_MONOTONIC)`.
///
/// Replaces `std::time::Instant` for deadline tracking in the collector.
/// All operations are async-signal-safe.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct MonotonicInstant {
    nanos: u64,
}

impl MonotonicInstant {
    /// Capture the current monotonic time.
    pub fn now() -> Self {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: clock_gettime is async-signal-safe.
        unsafe {
            libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
        }
        Self {
            nanos: ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64,
        }
    }

    /// Time elapsed since this instant.
    #[allow(dead_code)]
    pub fn elapsed(&self) -> core::time::Duration {
        let now = Self::now();
        let diff = now.nanos.saturating_sub(self.nanos);
        core::time::Duration::from_nanos(diff)
    }
}

impl MonotonicInstant {
    /// Convert to `std::time::Instant` by computing the remaining duration
    /// and adding it to `Instant::now()`. Used at the boundary where std-gated
    /// code (ptrace_collector) still expects `std::time::Instant`.
    #[cfg(feature = "std")]
    pub fn to_std_instant(self) -> std::time::Instant {
        let now = Self::now();
        let remaining = core::time::Duration::from_nanos(self.nanos.saturating_sub(now.nanos));
        std::time::Instant::now() + remaining
    }
}

impl core::ops::Add<core::time::Duration> for MonotonicInstant {
    type Output = Self;
    fn add(self, rhs: core::time::Duration) -> Self {
        Self {
            nanos: self.nanos.saturating_add(rhs.as_nanos() as u64),
        }
    }
}

// ---------------------------------------------------------------------------
// waitpid wrapper
// ---------------------------------------------------------------------------

/// Non-blocking reap of a child process, with a busy-loop timeout.
///
/// Returns:
/// - `Ok(true)` — child was successfully reaped.
/// - `Ok(false)` — child was already reaped by someone else (`ECHILD`), no zombie risk.
/// - `Err(errno)` — `waitpid` failed with an unexpected error, or timeout.
///
/// Uses `WNOHANG` so each iteration is non-blocking. The timeout is checked
/// via `TimeoutManager::elapsed()` vs `TimeoutManager::timeout()`.
pub(crate) fn reap_child_non_blocking(
    pid: libc::pid_t,
    timeout_manager: &libdd_process_utils::timeout::TimeoutManager,
) -> Result<bool, i32> {
    loop {
        let mut status: libc::c_int = 0;
        // SAFETY: waitpid is async-signal-safe.
        let ret = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if ret > 0 {
            // Child reaped successfully
            return Ok(true);
        } else if ret == 0 {
            // Still alive — check timeout
            if timeout_manager.elapsed() > timeout_manager.timeout() {
                return Err(libc::ETIMEDOUT);
            }
        } else {
            // ret < 0 — error
            let errno = errno_raw();
            if errno == libc::ECHILD {
                // Already reaped — no zombie risk
                return Ok(false);
            }
            return Err(errno);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg_attr(miri, ignore)]
    #[test]
    fn test_sigset_empty_and_add() {
        let mut set = SigSet::empty();
        // Should not panic
        set.add(libc::SIGURG);
        set.add(libc::SIGWINCH);
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn test_set_sigaction_and_restore() {
        // Install SIG_IGN for SIGURG, then restore
        let mask = SigSet::empty();
        let saved =
            unsafe { set_sigaction(libc::SIGURG, SigHandler::SigIgn, SaFlags::empty(), &mask) }
                .unwrap();

        // The saved handler should be SigDfl (default for SIGURG)
        assert!(matches!(saved.handler(), SigHandler::SigDfl));

        // Restore
        unsafe { restore_sigaction(libc::SIGURG, &saved) }.unwrap();
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn test_set_sigaction_with_handler() {
        extern "C" fn my_handler(_: libc::c_int) {}

        let mask = SigSet::empty();
        let saved = unsafe {
            set_sigaction(
                libc::SIGWINCH,
                SigHandler::Handler(my_handler),
                SaFlags::empty(),
                &mask,
            )
        }
        .unwrap();

        // Now read it back
        let saved2 =
            unsafe { set_sigaction(libc::SIGWINCH, SigHandler::SigDfl, SaFlags::empty(), &mask) }
                .unwrap();

        // saved2 should be our Handler
        assert!(matches!(saved2.handler(), SigHandler::Handler(_)));

        // Restore original
        unsafe { restore_sigaction(libc::SIGWINCH, &saved) }.unwrap();
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn test_set_sigaction_with_sigaction_handler() {
        extern "C" fn my_sa_handler(_: libc::c_int, _: *mut libc::siginfo_t, _: *mut libc::c_void) {
        }

        let mask = SigSet::empty();
        let saved = unsafe {
            set_sigaction(
                libc::SIGURG,
                SigHandler::SigAction(my_sa_handler),
                SaFlags::SA_NODEFER,
                &mask,
            )
        }
        .unwrap();

        // Read it back
        let saved2 =
            unsafe { set_sigaction(libc::SIGURG, SigHandler::SigDfl, SaFlags::empty(), &mask) }
                .unwrap();

        assert!(matches!(saved2.handler(), SigHandler::SigAction(_)));

        // Restore
        unsafe { restore_sigaction(libc::SIGURG, &saved) }.unwrap();
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn test_sigprocmask_block_and_restore() {
        let mut to_block = SigSet::empty();
        to_block.add(libc::SIGURG);

        let mut old_mask = SigSet::empty();
        sigprocmask_block(&to_block, &mut old_mask).unwrap();

        // Restore
        sigprocmask_setmask(&old_mask).unwrap();
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn test_unix_socketpair() {
        let (fd_a, fd_b) = unix_socketpair().unwrap();
        assert!(fd_a >= 0);
        assert!(fd_b >= 0);
        assert_ne!(fd_a, fd_b);
        unsafe {
            libc::close(fd_a);
            libc::close(fd_b);
        }
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn test_sa_flags_bitor() {
        let flags = SaFlags::SA_ONSTACK | SaFlags::SA_NODEFER;
        assert_eq!(flags.0, libc::SA_ONSTACK | libc::SA_NODEFER);
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn test_sa_flags_empty() {
        assert_eq!(SaFlags::empty().0, 0);
    }
}
