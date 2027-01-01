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
/// the debt of the lower rate. The new slot takes at most the largest
/// debt that the new rate allows, because other tracers that apply the
/// new revision share the slot, including tracers whose own handoff
/// skipped the transfer.
pub(super) struct LimiterHandoff {
    /// The probe rate limiter slots of the connected sidecar.
    limiters: ShmLimiterMemory<()>,
    /// The slot and snapshot rate of each applied config.
    applied: HashMap<RemoteConfigPath, AppliedLimiter>,
    /// The slot and snapshot rate of each config removed in the current
    /// update cycle.
    released: HashMap<RemoteConfigPath, AppliedLimiter>,
}

/// The rate limiter slot of a revision of a config that the tracer
/// applied.
///
/// The handle keeps the slot allocated until the handoff, so that the
/// sidecar cannot give the slot to another probe while the tracer and the
/// sidecar release their own references.
struct AppliedLimiter {
    /// The slot of the revision.
    limiter: ShmLimiter<()>,
    /// The snapshot rate of the revision, in snapshots per second, absent
    /// for a revision that has none.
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
        let limiter = (limiter_index != 0)
            .then(|| self.limiters.get(limiter_index))
            .flatten();
        if let Some(released) = self.released.remove(path)
            && limiter_index != 0
            && limiter_index != released.limiter.index()
            && let Some(rate) = snapshot_rate
            && released
                .snapshot_rate
                .is_some_and(|released_rate| rate <= released_rate)
            && !limiter
                .as_ref()
                .is_some_and(|limiter| limiter.absorb_debt(&released.limiter, rate))
        {
            warn!(
                "Failed carrying the rate limiter debt of live debugging config {path} to \
                 rate limiter slot {limiter_index}"
            );
        }
        match limiter {
            Some(limiter) => {
                self.applied.insert(
                    path.clone(),
                    AppliedLimiter {
                        limiter,
                        snapshot_rate,
                    },
                );
            }
            None => {
                self.applied.remove(path);
            }
        }
    }

    /// Record that the tracer removes the applied revision of the config
    /// at `path`, keeping its slot until the end of the update cycle.
    pub(super) fn release(&mut self, path: &RemoteConfigPath) {
        if let Some(applied) = self.applied.remove(path) {
            self.released.insert(path.clone(), applied);
        }
    }

    /// Release the slots of the revisions that the current update cycle
    /// removed without a replacement.
    pub(super) fn end_update_cycle(&mut self) {
        self.released.clear();
    }

    /// Forget the slots of the applied revisions, which belong to a
    /// replaced arena.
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
    use std::time::Duration;

    struct Arena {
        memory: ShmLimiterMemory<()>,
        handoff: LimiterHandoff,
        path: RemoteConfigPath,
    }

    impl Arena {
        fn create(name: &str) -> Self {
            let arena_path = CString::new(format!("/ddlh-{name}-{}", std::process::id())).unwrap();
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
        drop(applied);
        arena.handoff.release(&arena.path);
        assert!(arena.memory.get(index).is_some());

        arena.handoff.end_update_cycle();

        assert!(arena.memory.get(index).is_none());
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn an_applied_slot_is_kept_until_its_replacement_takes_its_debt() {
        let mut arena = Arena::create("handoff-keep");
        let applied = arena.slot();
        let index = applied.index();
        arena.handoff.apply(&arena.path, index, Some(0.02));
        assert!(applied.inc_at_rate(0.02));
        drop(applied);
        let replacement = arena.slot();

        arena.switch(&replacement, Some(0.01));

        assert_ne!(replacement.index(), index);
        assert!(!replacement.inc_at_rate(0.01));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_handoff_takes_at_most_the_debt_that_the_new_rate_leaves() {
        let mut arena = Arena::create("handoff-cap");
        let applied = arena.slot();
        let replacement = arena.slot();
        arena
            .handoff
            .apply(&arena.path, applied.index(), Some(0.04));
        assert!(applied.inc_at_rate(0.01));

        arena.switch(&replacement, Some(0.02));

        assert!(replacement.rate(Duration::from_secs(100)) <= 0.5);
        assert!(replacement.rate(Duration::from_secs(100)) > 0.4);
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
        use crate::shm_remote_config::log_capture::capture_log;

        let mut arena = Arena::create("handoff-unopened");
        let applied = arena.slot();
        arena
            .handoff
            .apply(&arena.path, applied.index(), Some(0.02));
        arena.handoff.release(&arena.path);

        let ((), logged) = capture_log(|| arena.handoff.apply(&arena.path, 1, Some(0.01)));

        assert!(logged.contains("rate limiter slot 1"), "{logged}");
    }
}
