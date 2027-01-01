// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The rate limiter slots that the versions of each live debugging config share.

use libdd_ipc::rate_limiter::ShmLimiter;
use libdd_live_debugger::LiveDebuggingData;
use libdd_remote_config::{RemoteConfigContent, RemoteConfigPath};
use libdd_types::MutexExt;
use std::collections::{BTreeMap, HashMap};
use std::ops::Bound::{Excluded, Unbounded};
use std::sync::{Arc, Mutex, Weak};
use tracing::warn;

/// The consequence of a failed slot allocation for a version that has no slot to share.
const NO_SLOT_CONSEQUENCE: &str = "not rate limited (will retry on the next update)";

/// The consequence of a failed slot allocation for a version that raises the snapshot rate.
const RAISED_RATE_CONSEQUENCE: &str =
    "the raised snapshot rate waits for the debt of the lower rate (will retry on the next update)";

/// The consequence of a failed slot allocation for a version whose snapshot rate is below the rate
/// of a newer version that uses the slot it would share.
const DELAYS_NEWER_VERSION_CONSEQUENCE: &str =
    "its lower snapshot rate delays newer versions on the slot (will retry on the next update)";

/// The rate limiters of the stored versions of live debugging configs.
///
/// A slot keeps all debt, and the debt left at a low rate lasts up to
/// the cost of one admission at that rate. A new version shares the slot
/// of the newest stored older version of its config, and its debt. A
/// version can share a slot when its snapshot rate is not above the
/// lowest rate of the slot, so that a raised rate applies without waiting
/// for that debt. Its rate must also be at least the rate of each newer
/// version that uses the slot, so that a version stored late leaves no
/// debt that delays the newer versions. When the version cannot share
/// the slot of the newest older version, or no older version is stored,
/// it shares the slot of the oldest stored newer version under the same
/// conditions, as for a released version that the agent sends again. It
/// gets a new slot when it can share neither slot. Tracers that still
/// apply an older version use the slot of that version until they apply
/// the update.
///
/// A new version with a snapshot rate also takes the debt of the slot of
/// each stored older version whose lowest rate is known and not below
/// its own rate. A tracer that skips a version thus keeps the debt of the
/// version it applied, though a raise moved the skipped version to
/// another slot. The transfer requires known rates, so that a config
/// that does not parse leaves the debt of the other slots unchanged.
#[derive(Clone, Default)]
pub(super) struct LiveDebuggingLimiters {
    /// The stored versions of each config.
    registry: Arc<Registry>,
}

/// The stored versions of each live debugging config.
type Registry = Mutex<HashMap<Arc<RemoteConfigPath>, StoredVersions>>;

/// The stored versions of a live debugging config, by version.
type StoredVersions = BTreeMap<u64, StoredVersion>;

/// The registry entry of a stored version of a live debugging config.
///
/// The entry holds the slot and the snapshot rate of the version, so
/// that a lookup under the registry lock reads them without upgrading
/// `limiter`. Releasing the last reference to a `VersionLimiter` takes
/// that lock.
struct StoredVersion {
    /// The limiter of the version, which removes this entry when the
    /// stored version releases it.
    limiter: Weak<VersionLimiter>,
    /// The slot that the version uses.
    slot: Arc<LimiterSlot>,
    /// The snapshot rate of the version, in snapshots per second, absent
    /// for a version that has none or that does not parse.
    snapshot_rate: Option<f64>,
}

/// The reason that a version cannot share a slot.
#[derive(Clone, Copy)]
enum SharingConflict {
    /// The snapshot rate of the version is above the lowest rate of the
    /// slot.
    RaisesRate,
    /// A newer version that uses the slot has a snapshot rate above the
    /// rate of the version.
    DelaysNewerVersion,
}

impl SharingConflict {
    /// Return the consequence to report when no slot can be allocated to
    /// avoid the conflict.
    fn unavailable_consequence(self) -> &'static str {
        match self {
            SharingConflict::RaisesRate => RAISED_RATE_CONSEQUENCE,
            SharingConflict::DelaysNewerVersion => DELAYS_NEWER_VERSION_CONSEQUENCE,
        }
    }
}

/// The rate limiter of a stored version of a live debugging config.
///
/// The stored version owns it, so its entry in `LiveDebuggingLimiters` is released with the
/// version, while the slot is shared with other versions.
pub(super) struct VersionLimiter {
    /// The slot that the version uses.
    slot: Arc<LimiterSlot>,
    /// The registry that holds the entry of the version.
    registry: Arc<Registry>,
    /// The path of the config.
    path: Arc<RemoteConfigPath>,
    /// The version of the config.
    version: u64,
}

impl VersionLimiter {
    /// Return the allocated slot.
    pub(super) fn limiter(&self) -> &ShmLimiter<()> {
        &self.slot.limiter
    }
}

impl Drop for VersionLimiter {
    /// Remove the registry entry of the version, and the entry of its
    /// config when no other version is stored.
    ///
    /// A store of the same version that replaced the entry before this
    /// drop took the lock keeps its entry.
    fn drop(&mut self) {
        let mut configs = self.registry.lock_or_panic();
        if let Some(versions) = configs.get_mut(&self.path) {
            if versions
                .get(&self.version)
                .is_some_and(|stored| stored.limiter.strong_count() == 0)
            {
                versions.remove(&self.version);
            }
            if versions.is_empty() {
                configs.remove(&self.path);
            }
        }
    }
}

/// A rate limiter slot that versions of a live debugging config share.
struct LimiterSlot {
    /// The allocated slot.
    limiter: ShmLimiter<()>,
    /// The lowest snapshot rate, in snapshots per second, of the versions that used the slot,
    /// absent while no such version had a snapshot rate.
    lowest_snapshot_rate: Mutex<Option<f64>>,
}

impl LimiterSlot {
    /// Return a shared slot for `limiter`, first used at `snapshot_rate`.
    fn new(limiter: ShmLimiter<()>, snapshot_rate: Option<f64>) -> Arc<Self> {
        Arc::new(LimiterSlot {
            limiter,
            lowest_snapshot_rate: Mutex::new(snapshot_rate),
        })
    }

    /// Return the reason that `version`, whose snapshot rate is
    /// `snapshot_rate`, cannot share this slot with the stored `versions`
    /// of its config, or `None` when it can.
    fn sharing_conflict(
        self: &Arc<Self>,
        versions: &StoredVersions,
        version: u64,
        snapshot_rate: Option<f64>,
    ) -> Option<SharingConflict> {
        if is_above(snapshot_rate, *self.lowest_snapshot_rate.lock_or_panic()) {
            return Some(SharingConflict::RaisesRate);
        }
        let mut newer_versions = versions.range((Excluded(version), Unbounded));
        newer_versions
            .any(|(_, newer)| {
                Arc::ptr_eq(&newer.slot, self) && is_above(newer.snapshot_rate, snapshot_rate)
            })
            .then_some(SharingConflict::DelaysNewerVersion)
    }

    /// Record `snapshot_rate` as the rate of a version that uses the slot.
    fn record_snapshot_rate(&self, snapshot_rate: Option<f64>) {
        let mut lowest_rate = self.lowest_snapshot_rate.lock_or_panic();
        *lowest_rate = match (*lowest_rate, snapshot_rate) {
            (Some(lowest), Some(rate)) => Some(lowest.min(rate)),
            (lowest, rate) => lowest.or(rate),
        };
    }
}

impl LiveDebuggingLimiters {
    /// Return the limiter of `version` of the config at `path`, whose snapshot rate is
    /// `snapshot_rate`, or `None` when no slot can be allocated.
    ///
    /// A version that is already stored keeps its limiter. Another
    /// version shares the slot of the newest stored older version, or of
    /// the oldest stored newer version when it cannot share the older
    /// slot or no older version is stored. It cannot share a slot when its
    /// rate is above the lowest rate of that slot or below the rate of a
    /// newer version that uses that slot. It gets a new slot when no other
    /// version is stored, and when it can share neither slot and a slot
    /// can be allocated. When it has a snapshot rate, its slot takes the
    /// debt of the slots of stored older versions whose lowest rate is
    /// known and not below its rate.
    ///
    /// # Arguments
    ///
    /// * `snapshot_rate` - The snapshot rate of the version, absent for a version that has none or
    ///   that does not parse.
    /// * `allocate` - Allocates a slot, and receives the consequence to report when no slot is
    ///   available.
    pub(super) fn limiter_for_version(
        &self,
        path: &Arc<RemoteConfigPath>,
        version: u64,
        snapshot_rate: Option<f64>,
        allocate: impl FnOnce(&'static str) -> Option<ShmLimiter<()>>,
    ) -> Option<Arc<VersionLimiter>> {
        let mut configs = self.registry.lock_or_panic();
        let no_versions = StoredVersions::new();
        let versions = configs.get(path).unwrap_or(&no_versions);
        if let Some(limiter) = versions
            .get(&version)
            .and_then(|stored| stored.limiter.upgrade())
        {
            return Some(limiter);
        }
        let older_slot = versions
            .range(..version)
            .next_back()
            .map(|(_, older)| &older.slot);
        let newer_slot = versions
            .range((Excluded(version), Unbounded))
            .next()
            .map(|(_, newer)| &newer.slot)
            .filter(|newer| older_slot.is_none_or(|older| !Arc::ptr_eq(older, newer)));
        let mut shareable_slot = None;
        let mut first_conflict = None;
        for candidate in older_slot.into_iter().chain(newer_slot) {
            match candidate.sharing_conflict(versions, version, snapshot_rate) {
                None => {
                    shareable_slot = Some(candidate);
                    break;
                }
                Some(conflict) => {
                    first_conflict.get_or_insert((candidate, conflict));
                }
            }
        }
        let slot = match (shareable_slot, first_conflict) {
            (Some(shared), _) => shared.clone(),
            (None, Some((conflicted, conflict))) => {
                match allocate(conflict.unavailable_consequence()) {
                    Some(limiter) => LimiterSlot::new(limiter, snapshot_rate),
                    None => conflicted.clone(),
                }
            }
            (None, None) => LimiterSlot::new(allocate(NO_SLOT_CONSEQUENCE)?, snapshot_rate),
        };
        slot.record_snapshot_rate(snapshot_rate);
        for (older_version, older) in versions.range(..version) {
            let older_lowest_rate = *older.slot.lowest_snapshot_rate.lock_or_panic();
            let takes_debt = !Arc::ptr_eq(&older.slot, &slot)
                && snapshot_rate
                    .zip(older_lowest_rate)
                    .is_some_and(|(rate, older_rate)| rate <= older_rate);
            if takes_debt && !slot.limiter.absorb_debt(&older.slot.limiter) {
                warn!(
                    "Failed carrying the rate limiter debt of live debugging config {path} \
                     version {older_version} to version {version}"
                );
            }
        }
        let limiter = Arc::new(VersionLimiter {
            slot: slot.clone(),
            registry: self.registry.clone(),
            path: path.clone(),
            version,
        });
        configs.entry(path.clone()).or_default().insert(
            version,
            StoredVersion {
                limiter: Arc::downgrade(&limiter),
                slot,
                snapshot_rate,
            },
        );
        Some(limiter)
    }
}

/// Return whether `rate` is above `other_rate`, when both are known.
fn is_above(rate: Option<f64>, other_rate: Option<f64>) -> bool {
    rate.zip(other_rate)
        .is_some_and(|(rate, other_rate)| rate > other_rate)
}

/// Return the snapshot rate of the live debugging config `contents` stored at `path`.
///
/// Contents that do not parse have no snapshot rate. The parse failure is logged.
pub(super) fn snapshot_rate(path: &RemoteConfigPath, contents: &[u8]) -> Option<f64> {
    match LiveDebuggingData::parse(contents) {
        Ok(data) => data.sampling_snapshots_per_second(),
        Err(_) => {
            // The parse error can quote probe expressions, whose literals may be customer data,
            // so the sidecar log names the config alone.
            warn!("Failed parsing live debugging config {path}; its rate limiter slot is kept");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{LiveDebuggingLimiters, VersionLimiter, snapshot_rate};
    use libdd_ipc::rate_limiter::ShmLimiterMemory;
    use libdd_remote_config::RemoteConfigPath;
    use std::ffi::CString;
    use std::sync::Arc;

    struct Arena {
        memory: ShmLimiterMemory<()>,
        limiters: LiveDebuggingLimiters,
        path: Arc<RemoteConfigPath>,
    }

    impl Arena {
        fn create(name: &str) -> Self {
            let arena_path =
                CString::new(format!("/ddlimiters-{name}-{}", std::process::id())).unwrap();
            Arena {
                memory: ShmLimiterMemory::create(arena_path).unwrap(),
                limiters: LiveDebuggingLimiters::default(),
                path: Arc::new(
                    RemoteConfigPath::parse("employee/LIVE_DEBUGGING/slots/config").unwrap(),
                ),
            }
        }

        fn slot(
            &mut self,
            version: u64,
            snapshot_rate: Option<f64>,
        ) -> Option<Arc<VersionLimiter>> {
            self.limiters
                .limiter_for_version(&self.path, version, snapshot_rate, |_| self.memory.alloc())
        }

        fn slot_without_free_slots(
            &self,
            version: u64,
            snapshot_rate: Option<f64>,
        ) -> Option<Arc<VersionLimiter>> {
            self.limiters
                .limiter_for_version(&self.path, version, snapshot_rate, |_| None)
        }

        fn stored_versions(&self) -> Vec<u64> {
            self.limiters
                .registry
                .lock()
                .unwrap()
                .get(&self.path)
                .map_or_else(Vec::new, |versions| versions.keys().copied().collect())
        }

        fn has_stored_configs(&self) -> bool {
            !self.limiters.registry.lock().unwrap().is_empty()
        }
    }

    fn same_slot(first: &VersionLimiter, second: &VersionLimiter) -> bool {
        Arc::ptr_eq(&first.slot, &second.slot)
    }

    impl Drop for Arena {
        fn drop(&mut self) {
            self.memory.unlink();
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_raised_snapshot_rate_gets_a_new_slot_that_admits_its_first_hit() {
        let mut arena = Arena::create("ld-raise");
        let lower_rate_slot = arena.slot(1, Some(0.01)).unwrap();
        assert!(lower_rate_slot.limiter().inc_at_rate(0.01));

        let raised_rate_slot = arena.slot(2, Some(0.02)).unwrap();

        assert!(!same_slot(&raised_rate_slot, &lower_rate_slot));
        assert!(raised_rate_slot.limiter().inc_at_rate(0.02));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_lowered_rate_on_the_slot_of_a_raise_keeps_the_debt_of_the_slot_before_the_raise() {
        let mut arena = Arena::create("ld-skip");
        let before_raise = arena.slot(1, Some(0.02)).unwrap();
        let raised = arena.slot(2, Some(0.04)).unwrap();
        assert!(before_raise.limiter().inc_at_rate(0.02));

        let lowered = arena.slot(3, Some(0.01)).unwrap();

        assert!(same_slot(&lowered, &raised));
        assert!(!lowered.limiter().inc_at_rate(0.01));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_version_without_a_snapshot_rate_leaves_the_debt_of_older_slots() {
        let mut arena = Arena::create("ld-nodebt");
        let before_raise = arena.slot(1, Some(0.01)).unwrap();
        let raised = arena.slot(2, Some(0.02)).unwrap();
        assert!(before_raise.limiter().inc_at_rate(0.01));

        let rateless = arena.slot(3, None).unwrap();

        assert!(same_slot(&rateless, &raised));
        assert!(raised.limiter().inc_at_rate(0.02));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_rate_above_the_lowest_rate_of_an_older_slot_leaves_the_debt_of_that_slot() {
        let mut arena = Arena::create("ld-keepraise");
        let before_raise = arena.slot(1, Some(0.01)).unwrap();
        let raised = arena.slot(2, Some(0.04)).unwrap();
        assert!(before_raise.limiter().inc_at_rate(0.01));

        let lowered = arena.slot(3, Some(0.02)).unwrap();

        assert!(same_slot(&lowered, &raised));
        assert!(lowered.limiter().inc_at_rate(0.02));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_lowered_or_unchanged_snapshot_rate_shares_the_slot() {
        let mut arena = Arena::create("ld-lower");
        let slot = arena.slot(1, Some(0.02)).unwrap();

        assert!(same_slot(&arena.slot(2, Some(0.01)).unwrap(), &slot));
        assert!(same_slot(&arena.slot(3, Some(0.01)).unwrap(), &slot));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_rate_above_the_lowest_rate_of_the_slot_gets_a_new_slot() {
        let mut arena = Arena::create("ld-lowest");
        let first_slot = arena.slot(1, Some(0.02)).unwrap();
        let lowered_slot = arena.slot(2, Some(0.01)).unwrap();

        let raised_slot = arena.slot(3, Some(0.015)).unwrap();

        assert!(same_slot(&lowered_slot, &first_slot));
        assert!(!same_slot(&raised_slot, &first_slot));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_version_without_a_snapshot_rate_shares_the_slot_and_keeps_its_lowest_rate() {
        let mut arena = Arena::create("ld-norate");
        let slot = arena.slot(1, Some(0.01)).unwrap();

        let rateless_slot = arena.slot(2, None).unwrap();
        let raised_slot = arena.slot(3, Some(0.02)).unwrap();

        assert!(same_slot(&rateless_slot, &slot));
        assert!(!same_slot(&raised_slot, &slot));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_raise_without_an_available_slot_shares_the_slot_until_a_later_version_gets_one() {
        let mut arena = Arena::create("ld-full");
        let slot = arena.slot(1, Some(0.01)).unwrap();

        let unallocated_raise_slot = arena.slot_without_free_slots(2, Some(0.02)).unwrap();
        let later_raise_slot = arena.slot(3, Some(0.02)).unwrap();

        assert!(same_slot(&unallocated_raise_slot, &slot));
        assert!(!same_slot(&later_raise_slot, &slot));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_config_without_a_slot_gets_one_with_its_next_version() {
        let mut arena = Arena::create("ld-retry");
        assert!(arena.slot_without_free_slots(1, Some(1.0)).is_none());

        assert!(arena.slot(2, Some(1.0)).is_some());
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_config_whose_stored_versions_are_all_dropped_gets_a_new_slot() {
        let mut arena = Arena::create("ld-dropped");
        drop(arena.slot(1, Some(1.0)));

        assert!(arena.slot_without_free_slots(2, Some(0.5)).is_none());
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_version_stored_again_keeps_its_slot() {
        let mut arena = Arena::create("ld-again");
        let slot = arena.slot(1, Some(0.01)).unwrap();
        let raised_slot = arena.slot(2, Some(0.02)).unwrap();

        let stored_again_slot = arena.slot_without_free_slots(1, Some(0.01)).unwrap();

        assert!(Arc::ptr_eq(&stored_again_slot, &slot));
        assert!(!same_slot(&stored_again_slot, &raised_slot));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_version_shares_the_slot_of_the_newest_stored_older_version_when_a_newer_slot_is_released()
    {
        let mut arena = Arena::create("ld-released");
        let first_slot = arena.slot(1, Some(0.01)).unwrap();
        drop(arena.slot(2, Some(0.02)).unwrap());

        let lowered_slot = arena.slot(3, Some(0.01)).unwrap();

        assert!(same_slot(&lowered_slot, &first_slot));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_late_version_without_an_older_slot_below_the_rate_of_a_newer_version_gets_a_new_slot() {
        let mut arena = Arena::create("ld-late");
        let newer_slot = arena.slot(2, Some(0.02)).unwrap();

        let late_slot = arena.slot(1, Some(0.01)).unwrap();

        assert!(!same_slot(&late_slot, &newer_slot));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_replayed_version_that_raises_the_older_rate_shares_the_slot_of_a_newer_version() {
        let mut arena = Arena::create("ld-replayraise");
        let _first = arena.slot(1, Some(0.01)).unwrap();
        let second = arena.slot(2, Some(0.02)).unwrap();
        let third = arena.slot(3, Some(0.02)).unwrap();
        assert!(third.limiter().inc_at_rate(0.02));
        drop(second);

        let replayed = arena.slot(2, Some(0.02)).unwrap();

        assert!(same_slot(&replayed, &third));
        assert!(!replayed.limiter().inc_at_rate(0.02));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_replayed_version_at_the_rate_of_a_newer_version_shares_its_slot_and_debt() {
        let mut arena = Arena::create("ld-replay");
        let first = arena.slot(1, Some(0.01)).unwrap();
        let newer = arena.slot(2, Some(0.01)).unwrap();
        assert!(first.limiter().inc_at_rate(0.01));
        drop(first);

        let replayed = arena.slot(1, Some(0.01)).unwrap();

        assert!(same_slot(&replayed, &newer));
        assert!(!replayed.limiter().inc_at_rate(0.01));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_late_version_above_the_lowest_rate_of_the_older_slot_gets_a_new_slot() {
        let mut arena = Arena::create("ld-shared");
        let first_slot = arena.slot(1, Some(0.02)).unwrap();
        let newest_slot = arena.slot(3, Some(0.01)).unwrap();

        let late_slot = arena.slot(2, Some(0.015)).unwrap();

        assert!(same_slot(&newest_slot, &first_slot));
        assert!(!same_slot(&late_slot, &first_slot));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_late_version_below_the_rate_of_a_newer_version_on_the_older_slot_gets_a_new_slot() {
        let mut arena = Arena::create("ld-delay");
        let first_slot = arena.slot(1, Some(0.04)).unwrap();
        let newer_slot = arena.slot(3, Some(0.02)).unwrap();

        let late_slot = arena.slot(2, Some(0.01)).unwrap();
        let unchanged_slot = arena.slot(4, Some(0.02)).unwrap();

        assert!(same_slot(&newer_slot, &first_slot));
        assert!(!same_slot(&late_slot, &first_slot));
        assert!(same_slot(&unchanged_slot, &newer_slot));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_late_version_on_a_new_slot_keeps_the_debt_of_the_older_slot() {
        let mut arena = Arena::create("ld-latedebt");
        let first_slot = arena.slot(1, Some(0.04)).unwrap();
        let _newer_slot = arena.slot(3, Some(0.02)).unwrap();
        assert!(first_slot.limiter().inc_at_rate(0.04));

        let late_slot = arena.slot(2, Some(0.01)).unwrap();

        assert!(!same_slot(&late_slot, &first_slot));
        assert!(!late_slot.limiter().inc_at_rate(0.01));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_late_version_at_the_rate_of_the_newer_versions_on_the_older_slot_shares_it() {
        let mut arena = Arena::create("ld-equal");
        let first_slot = arena.slot(1, Some(0.04)).unwrap();
        let newer_slot = arena.slot(3, Some(0.02)).unwrap();

        let late_slot = arena.slot(2, Some(0.02)).unwrap();

        assert!(same_slot(&late_slot, &first_slot));
        assert!(same_slot(&late_slot, &newer_slot));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_late_version_below_the_rate_of_a_newer_version_shares_the_slot_when_none_is_available() {
        let mut arena = Arena::create("ld-delayfull");
        let first_slot = arena.slot(1, Some(0.04)).unwrap();
        let newer_slot = arena.slot(3, Some(0.02)).unwrap();

        let late_slot = arena.slot_without_free_slots(2, Some(0.01)).unwrap();
        let raised_slot = arena.slot(4, Some(0.02)).unwrap();

        assert!(same_slot(&newer_slot, &first_slot));
        assert!(same_slot(&late_slot, &first_slot));
        assert!(!same_slot(&raised_slot, &first_slot));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_released_version_leaves_the_registry_while_newer_versions_share_its_slot() {
        let mut arena = Arena::create("ld-prune");
        let first = arena.slot(1, Some(0.01)).unwrap();
        let second = arena.slot(2, Some(0.01)).unwrap();

        drop(first);

        assert_eq!(arena.stored_versions(), vec![2]);
        assert!(same_slot(&arena.slot(3, Some(0.01)).unwrap(), &second));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_config_whose_versions_are_all_released_leaves_the_registry() {
        let mut arena = Arena::create("ld-empty");
        let first = arena.slot(1, Some(0.01)).unwrap();
        let second = arena.slot(2, Some(0.02)).unwrap();

        drop(first);
        drop(second);

        assert!(!arena.has_stored_configs());
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_config_without_an_available_slot_leaves_no_registry_entry() {
        let arena = Arena::create("ld-noentry");

        assert!(arena.slot_without_free_slots(1, Some(0.01)).is_none());

        assert!(!arena.has_stored_configs());
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure serde deserialization")]
    #[test]
    fn snapshot_rate_reads_the_rate_of_parsed_contents() {
        let path = RemoteConfigPath::parse("employee/LIVE_DEBUGGING/rate/config").unwrap();

        assert_eq!(
            snapshot_rate(
                &path,
                br#"{"id": "rate", "type": "SERVICE_CONFIGURATION",
                     "sampling": {"snapshotsPerSecond": 0.25}}"#
            ),
            Some(0.25)
        );
        assert_eq!(snapshot_rate(&path, b"not json"), None);
    }

    #[cfg(feature = "tracing")]
    #[cfg_attr(miri, ignore = "no unsafe in path; pure serde deserialization")]
    #[test]
    fn a_parse_failure_is_logged_with_the_config_path_alone() {
        use libdd_live_debugger::LiveDebuggingData;
        use libdd_remote_config::RemoteConfigContent;
        use std::sync::{Arc, Mutex};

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

        let path = RemoteConfigPath::parse("employee/LIVE_DEBUGGING/quoted/config").unwrap();
        let contents = br#"{"id": "quoted", "type": "LOG_PROBE", "where": {"methodName": "f"},
                            "segments": [], "when": {"dsl": "x", "json": "customer-1234"}}"#;
        let parse_error = LiveDebuggingData::parse(contents).unwrap_err().to_string();
        assert!(parse_error.contains("customer-1234"), "{parse_error}");
        let log = CapturedLog::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer({
                let log = log.clone();
                move || log.clone()
            })
            .finish();

        let rate = tracing::subscriber::with_default(subscriber, || snapshot_rate(&path, contents));

        let logged = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert_eq!(rate, None);
        assert!(logged.contains(&path.to_string()), "{logged}");
        assert!(!logged.contains("customer-1234"), "{logged}");
    }
}
