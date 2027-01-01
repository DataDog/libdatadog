// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The handoff of rate limiter debt between the revisions of a live
//! debugging config that a tracer applies.

use libdd_ipc::rate_limiter::{ShmLimiter, ShmLimiterMemory};
use libdd_remote_config::RemoteConfigPath;
use std::collections::HashMap;
use tracing::warn;

/// The rate limiter debt handoff of the live debugging configs that a
/// tracer applies.
///
/// When the tracer replaces the applied revision of a config, the slot
/// of the new revision takes the debt of the slot of the applied
/// revision, unless the new snapshot rate is above the applied rate or
/// either rate is unknown. A raised rate thus applies without waiting for
/// the debt of the lower rate.
pub(super) struct LimiterHandoff {
    /// The probe rate limiter slots of the connected sidecar.
    limiters: ShmLimiterMemory<()>,
    /// The slot index and snapshot rate of each applied config.
    applied: HashMap<RemoteConfigPath, AppliedLimiter>,
    /// The slot and snapshot rate of each config removed in the current
    /// update cycle.
    released: HashMap<RemoteConfigPath, ReleasedLimiter>,
}

/// The rate limiter slot of an applied revision of a config.
struct AppliedLimiter {
    /// The index of the slot.
    index: u32,
    /// The snapshot rate of the revision, in snapshots per second, absent
    /// for a revision that has none.
    snapshot_rate: Option<f64>,
}

/// The rate limiter slot of a revision that the tracer removed and has
/// not yet replaced.
///
/// The handle keeps the slot allocated until the replacement takes its
/// debt, though the tracer released its own reference with the removal.
struct ReleasedLimiter {
    /// The slot of the removed revision.
    limiter: ShmLimiter<()>,
    /// The snapshot rate of the removed revision, in snapshots per
    /// second, absent for a revision that has none.
    snapshot_rate: Option<f64>,
}

impl LimiterHandoff {
    /// Return a handoff over the probe rate limiter slots of `limiters`.
    pub(super) fn new(limiters: ShmLimiterMemory<()>) -> Self {
        LimiterHandoff {
            limiters,
            applied: HashMap::new(),
            released: HashMap::new(),
        }
    }

    /// Record the revision of the config at `path` that the tracer
    /// applies, whose slot index is `limiter_index`, 0 without a slot.
    ///
    /// When the tracer removed a revision of the config in the current
    /// update cycle, the slot of this revision takes the debt of the slot
    /// of the removed revision under the rate condition of the handoff.
    pub(super) fn apply(
        &mut self,
        path: &RemoteConfigPath,
        limiter_index: u32,
        snapshot_rate: Option<f64>,
    ) {
        if let Some(released) = self.released.remove(path) {
            let takes_debt = limiter_index != 0
                && limiter_index != released.limiter.index()
                && snapshot_rate
                    .zip(released.snapshot_rate)
                    .is_some_and(|(rate, released_rate)| rate <= released_rate);
            if takes_debt
                && !self
                    .limiters
                    .get(limiter_index)
                    .is_some_and(|limiter| limiter.absorb_debt(&released.limiter))
            {
                warn!(
                    "Failed carrying the rate limiter debt of live debugging config {path} to \
                     rate limiter slot {limiter_index}"
                );
            }
        }
        if limiter_index == 0 {
            self.applied.remove(path);
        } else {
            self.applied.insert(
                path.clone(),
                AppliedLimiter {
                    index: limiter_index,
                    snapshot_rate,
                },
            );
        }
    }

    /// Record that the tracer removes the applied revision of the config
    /// at `path`, keeping its slot until the end of the update cycle.
    ///
    /// A slot that is no longer allocated has no debt to hand off.
    pub(super) fn release(&mut self, path: &RemoteConfigPath) {
        if let Some(applied) = self.applied.remove(path)
            && let Some(limiter) = self.limiters.get(applied.index)
        {
            self.released.insert(
                path.clone(),
                ReleasedLimiter {
                    limiter,
                    snapshot_rate: applied.snapshot_rate,
                },
            );
        }
    }

    /// Release the slots of the revisions that the current update cycle
    /// removed without a replacement.
    pub(super) fn end_update_cycle(&mut self) {
        self.released.clear();
    }

    /// Forget the slots of the applied revisions, whose indices name
    /// slots of a replaced arena.
    pub(super) fn forget_applied(&mut self) {
        self.applied.clear();
        self.released.clear();
    }

    /// Follow the arena of the sidecar that the tracer connects to, and
    /// forget the slots of the previous sidecar.
    pub(super) fn reconnect(&mut self) {
        self.limiters.reconnect();
        self.forget_applied();
    }
}

#[cfg(test)]
mod tests {
    use super::LimiterHandoff;
    use libdd_ipc::rate_limiter::{ShmLimiter, ShmLimiterMemory};
    use libdd_remote_config::RemoteConfigPath;
    use std::ffi::CString;
    use std::sync::{Arc, Mutex};

    struct Arena {
        memory: ShmLimiterMemory<()>,
        handoff: LimiterHandoff,
        path: RemoteConfigPath,
    }

    impl Arena {
        fn create(name: &str) -> Self {
            let arena_path =
                CString::new(format!("/ddlimiters-{name}-{}", std::process::id())).unwrap();
            let memory = ShmLimiterMemory::create(arena_path.clone()).unwrap();
            Arena {
                memory,
                handoff: LimiterHandoff::new(ShmLimiterMemory::new_reader(arena_path)),
                path: RemoteConfigPath::parse("employee/LIVE_DEBUGGING/handoff/config").unwrap(),
            }
        }

        fn slot(&mut self) -> ShmLimiter<()> {
            self.memory.alloc().unwrap()
        }

        /// Replace the applied revision with the revision on `slot` at
        /// `snapshot_rate`, as a tracer update cycle does.
        fn switch(&mut self, slot: &ShmLimiter<()>, snapshot_rate: Option<f64>) {
            self.handoff.release(&self.path);
            self.handoff.apply(&self.path, slot.index(), snapshot_rate);
            self.handoff.end_update_cycle();
        }
    }

    impl Drop for Arena {
        fn drop(&mut self) {
            self.memory.unlink();
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_lowered_rate_takes_the_debt_of_the_applied_slot() {
        let mut arena = Arena::create("handoff-lower");
        let applied = arena.slot();
        let replacement = arena.slot();
        arena
            .handoff
            .apply(&arena.path, applied.index(), Some(0.02));
        assert!(applied.inc_at_rate(0.02));

        arena.switch(&replacement, Some(0.01));

        assert!(!replacement.inc_at_rate(0.01));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_raised_rate_leaves_the_debt_of_the_applied_slot() {
        let mut arena = Arena::create("handoff-raise");
        let applied = arena.slot();
        let replacement = arena.slot();
        arena
            .handoff
            .apply(&arena.path, applied.index(), Some(0.01));
        assert!(applied.inc_at_rate(0.01));

        arena.switch(&replacement, Some(0.02));

        assert!(replacement.inc_at_rate(0.02));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn an_unknown_rate_leaves_the_debt_of_the_applied_slot() {
        let mut arena = Arena::create("handoff-unknown");
        let applied = arena.slot();
        let replacement = arena.slot();
        arena
            .handoff
            .apply(&arena.path, applied.index(), Some(0.02));
        assert!(applied.inc_at_rate(0.02));

        arena.switch(&replacement, None);

        assert!(replacement.inc_at_rate(0.01));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_revision_applied_without_a_removal_takes_no_debt() {
        let mut arena = Arena::create("handoff-noremove");
        let applied = arena.slot();
        let other = arena.slot();
        arena
            .handoff
            .apply(&arena.path, applied.index(), Some(0.02));
        assert!(applied.inc_at_rate(0.02));

        arena.handoff.apply(&arena.path, other.index(), Some(0.01));

        assert!(other.inc_at_rate(0.01));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_removal_without_a_replacement_in_the_cycle_releases_the_slot() {
        let mut arena = Arena::create("handoff-end");
        let applied = arena.slot();
        let index = applied.index();
        arena.handoff.apply(&arena.path, index, Some(0.02));
        arena.handoff.release(&arena.path);
        drop(applied);
        assert!(arena.memory.get(index).is_some());

        arena.handoff.end_update_cycle();

        assert!(arena.memory.get(index).is_none());
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_removed_slot_is_kept_until_its_replacement_takes_its_debt() {
        let mut arena = Arena::create("handoff-keep");
        let applied = arena.slot();
        let index = applied.index();
        arena.handoff.apply(&arena.path, index, Some(0.02));
        assert!(applied.inc_at_rate(0.02));
        arena.handoff.release(&arena.path);
        drop(applied);
        let replacement = arena.slot();

        arena
            .handoff
            .apply(&arena.path, replacement.index(), Some(0.01));

        assert_ne!(replacement.index(), index);
        assert!(!replacement.inc_at_rate(0.01));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn forgotten_slots_hand_off_no_debt() {
        let mut arena = Arena::create("handoff-forget");
        let applied = arena.slot();
        let replacement = arena.slot();
        arena
            .handoff
            .apply(&arena.path, applied.index(), Some(0.02));
        assert!(applied.inc_at_rate(0.02));

        arena.handoff.forget_applied();
        arena.switch(&replacement, Some(0.01));

        assert!(replacement.inc_at_rate(0.01));
    }

    #[cfg(feature = "tracing")]
    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_replacement_slot_that_cannot_be_opened_is_logged() {
        #[derive(Clone, Default)]
        struct CapturedLog(Arc<Mutex<Vec<u8>>>);

        impl std::io::Write for CapturedLog {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut arena = Arena::create("handoff-unopened");
        let applied = arena.slot();
        arena
            .handoff
            .apply(&arena.path, applied.index(), Some(0.02));
        let log = CapturedLog::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer({
                let log = log.clone();
                move || log.clone()
            })
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            arena.handoff.release(&arena.path);
            arena.handoff.apply(&arena.path, 1, Some(0.01));
        });

        let logged = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert!(logged.contains("rate limiter slot 1"), "{logged}");
    }
}
