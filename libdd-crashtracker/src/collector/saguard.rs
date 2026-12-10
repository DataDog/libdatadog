// Copyright 2024-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0
use super::signal_safe::{
    SaFlags, SavedSigAction, SigHandler, SigSet, restore_sigaction, set_sigaction,
    sigprocmask_block, sigprocmask_setmask,
};

// Provides a lexically-scoped guard for signal suppression.
//
// During crash handling we may generate signals such as SIGPIPE (pipe writes) and SIGCHLD
// (fork/exec child lifecycle). We want to prevent re-entrant handling while preserving process
// semantics needed by cleanup code.
//
// This guard supports per-signal policy:
// - IgnoreAndBlock: block delivery and temporarily set disposition to SIG_IGN.
// - BlockOnly: block delivery while leaving disposition unchanged.
//
// In practice, SIGPIPE is usually IgnoreAndBlock, while SIGCHLD should usually be BlockOnly
// because SIG_IGN for SIGCHLD can change child-reaping semantics (waitpid/ECHILD behavior).
pub struct SaGuard<const N: usize> {
    old_sigactions: [(libc::c_int, Option<SavedSigAction>); N],
    old_sigmask: SigSet,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SuppressionMode {
    /// Block delivery and set disposition to SIG_IGN while the guard is active.
    IgnoreAndBlock,
    /// Only block delivery while the guard is active
    BlockOnly,
}

impl<const N: usize> SaGuard<N> {
    pub fn new_with_modes(signals: &[(libc::c_int, SuppressionMode); N]) -> Result<Self, i32> {
        // Create an empty signal set for suppressing signals
        let mut suppressed_signals = SigSet::empty();
        for &(signum, _) in signals {
            suppressed_signals.add(signum);
        }

        // Save the current signal mask and block the specified signals
        let mut old_sigmask = SigSet::empty();
        sigprocmask_block(&suppressed_signals, &mut old_sigmask)?;

        // Initialize array for saving old signal actions
        let mut old_sigactions = [(0i32, None); N];

        // Set SIG_IGN for configured signals and save old handlers when disposition changes
        for (i, &(signum, mode)) in signals.iter().enumerate() {
            let old_sigaction = match mode {
                SuppressionMode::IgnoreAndBlock => Some(unsafe {
                    set_sigaction(
                        signum,
                        SigHandler::SigIgn,
                        SaFlags::empty(),
                        &SigSet::empty(),
                    )?
                }),
                SuppressionMode::BlockOnly => None,
            };
            old_sigactions[i] = (signum, old_sigaction);
        }

        Ok(Self {
            old_sigactions,
            old_sigmask,
        })
    }
}

impl<const N: usize> Drop for SaGuard<N> {
    fn drop(&mut self) {
        // Restore the original signal actions first, before unblocking signals.
        // This prevents a window where deferred signals could fire with the wrong handler.
        for &(signum, old_sigaction) in &self.old_sigactions {
            if let Some(ref saved) = old_sigaction {
                unsafe {
                    let _ = restore_sigaction(signum, saved);
                }
            }
        }

        // Now restore the original signal mask, which will deliver any deferred signals
        let _ = sigprocmask_setmask(&self.old_sigmask);
    }
}

#[cfg(test)]
mod single_threaded_tests {
    use super::*;
    use core::sync::atomic::{AtomicBool, Ordering};

    #[test]
    #[cfg_attr(miri, ignore)]
    fn signal_is_ignored_while_guard_is_active() {
        let _guard =
            SaGuard::<1>::new_with_modes(&[(libc::SIGURG, SuppressionMode::IgnoreAndBlock)])
                .unwrap();

        // Send SIGURG to the process. The default action is to ignore, so if
        // the guard fails, the test will fail gracefully instead of killing the process
        unsafe { libc::raise(libc::SIGURG) };
    }

    /// After the guard is dropped, the original handler should be restored.
    /// Install a custom handler, create a guard, drop the guard, then send the
    /// signal and verify the custom handler fires
    #[test]
    #[cfg_attr(miri, ignore)]
    fn original_handler_restored_after_drop() {
        static HANDLER_CALLED: AtomicBool = AtomicBool::new(false);

        extern "C" fn custom_handler(_: libc::c_int) {
            HANDLER_CALLED.store(true, Ordering::SeqCst);
        }

        // Install a custom handler
        let mask = SigSet::empty();
        let prev = unsafe {
            set_sigaction(
                libc::SIGWINCH,
                SigHandler::Handler(custom_handler),
                SaFlags::empty(),
                &mask,
            )
            .unwrap()
        };

        // Create then drop the guard (dropped when out of scope)
        {
            let _guard =
                SaGuard::<1>::new_with_modes(&[(libc::SIGWINCH, SuppressionMode::IgnoreAndBlock)])
                    .unwrap();
            unsafe { libc::raise(libc::SIGWINCH) };
            assert!(
                !HANDLER_CALLED.load(Ordering::SeqCst),
                "custom handler should not fire while guard is active"
            );
        }
        // Guard is dropped; custom handler should be restored
        HANDLER_CALLED.store(false, Ordering::SeqCst);
        unsafe {
            libc::raise(libc::SIGWINCH);
        }
        assert!(
            HANDLER_CALLED.load(Ordering::SeqCst),
            "custom handler should fire after guard is dropped"
        );

        // Restore original handler
        unsafe {
            restore_sigaction(libc::SIGWINCH, &prev).unwrap();
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn multiple_signals_ignored() {
        let _guard = SaGuard::<2>::new_with_modes(&[
            (libc::SIGURG, SuppressionMode::IgnoreAndBlock),
            (libc::SIGWINCH, SuppressionMode::IgnoreAndBlock),
        ])
        .unwrap();

        // Both signals should be safely ignored
        unsafe {
            libc::raise(libc::SIGURG);
            libc::raise(libc::SIGWINCH);
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn block_only_defers_signal_delivery() {
        static SIGURG_COUNT: AtomicBool = AtomicBool::new(false);

        extern "C" fn sigurg_handler(_: libc::c_int) {
            SIGURG_COUNT.store(true, Ordering::SeqCst);
        }

        let mask = SigSet::empty();

        // Install a known handler and save the previous one so we can restore it
        let old_action = unsafe {
            set_sigaction(
                libc::SIGURG,
                SigHandler::Handler(sigurg_handler),
                SaFlags::empty(),
                &mask,
            )
            .unwrap()
        };

        // Reset handler state
        SIGURG_COUNT.store(false, Ordering::SeqCst);

        {
            let _guard =
                SaGuard::<1>::new_with_modes(&[(libc::SIGURG, SuppressionMode::BlockOnly)])
                    .unwrap();

            // Send SIGURG to ourselves while it is blocked
            unsafe { libc::raise(libc::SIGURG) };

            // Because the signal is blocked, the handler should not have run yet
            assert!(
                !SIGURG_COUNT.load(Ordering::SeqCst),
                "Handler should not be called while signal is blocked by BlockOnly guard"
            );
        } // guard drops here; old mask is restored, SIGURG should now be delivered
        // After unblocking, the signal should be handled
        assert!(
            SIGURG_COUNT.load(Ordering::SeqCst),
            "Handler should be called after BlockOnly guard drops and pending signal is delivered"
        );
        // Restore the prev disposition
        unsafe {
            restore_sigaction(libc::SIGURG, &old_action).unwrap();
        }
    }
}
