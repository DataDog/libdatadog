// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The rate limiter slots that the versions of each live debugging config share.

use libdd_ipc::rate_limiter::ShmLimiter;
use libdd_live_debugger::LiveDebuggingData;
use libdd_remote_config::{RemoteConfigContent, RemoteConfigPath};
use libdd_types::MutexExt;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use tracing::warn;

/// The consequence of a failed slot allocation for a config that has no slot.
const NO_SLOT_CONSEQUENCE: &str = "not rate limited (will retry on the next update)";

/// The consequence of a failed slot allocation for a version that raises the snapshot rate.
const RAISED_RATE_CONSEQUENCE: &str =
    "the raised snapshot rate waits for the debt of the lower rate (will retry on the next update)";

/// The rate limiter slots of live debugging configs, by config path.
///
/// A slot keeps all debt, and the debt left at a low rate lasts up to the cost of one admission
/// at that rate. A version that raises the snapshot rate above the lowest rate of its config's
/// slot therefore gets a new slot, so that the raised rate applies without waiting for that debt.
/// Other versions share the slot of the latest version and its debt. Tracers that still apply an
/// older version use the slot of that version until they apply the update.
#[derive(Clone, Default)]
pub(super) struct LiveDebuggingLimiters {
    /// The slot of the latest version of each config.
    latest: Arc<Mutex<HashMap<Arc<RemoteConfigPath>, LatestSlot>>>,
}

/// The slot of the latest version of a live debugging config.
struct LatestSlot {
    /// The slot, which is allocated while a stored version uses it.
    slot: Weak<ShmLimiter<()>>,
    /// The lowest snapshot rate, in snapshots per second, of the versions that used the slot,
    /// absent while no such version had a snapshot rate.
    lowest_snapshot_rate: Option<f64>,
}

impl LiveDebuggingLimiters {
    /// Return the slot for a version of the config at `path` whose snapshot rate is
    /// `snapshot_rate`, or `None` when no slot can be allocated.
    ///
    /// The version shares the slot of the latest version of the config. It gets a new slot when
    /// no stored version uses a slot, or when its rate is above the lowest rate of the slot and a
    /// slot can be allocated.
    ///
    /// # Arguments
    ///
    /// * `snapshot_rate` - The snapshot rate of the version, absent for a version that has none or
    ///   that does not parse.
    /// * `allocate` - Allocates a slot, and receives the consequence to report when no slot is
    ///   available.
    pub(super) fn slot_for_version(
        &self,
        path: &Arc<RemoteConfigPath>,
        snapshot_rate: Option<f64>,
        allocate: impl FnOnce(&'static str) -> Option<ShmLimiter<()>>,
    ) -> Option<Arc<ShmLimiter<()>>> {
        let mut latest = self.latest.lock_or_panic();
        latest.retain(|_, latest_slot| latest_slot.slot.strong_count() > 0);
        let current = latest.get(path).and_then(|latest_slot| {
            Some((
                latest_slot.slot.upgrade()?,
                latest_slot.lowest_snapshot_rate,
            ))
        });
        let (slot, lowest_snapshot_rate) = match current {
            Some((slot, lowest_rate)) if !raises(snapshot_rate, lowest_rate) => {
                (slot, snapshot_rate.or(lowest_rate))
            }
            Some((slot, lowest_rate)) => match allocate(RAISED_RATE_CONSEQUENCE) {
                Some(new_slot) => (Arc::new(new_slot), snapshot_rate),
                None => (slot, lowest_rate),
            },
            None => (Arc::new(allocate(NO_SLOT_CONSEQUENCE)?), snapshot_rate),
        };
        latest.insert(
            path.clone(),
            LatestSlot {
                slot: Arc::downgrade(&slot),
                lowest_snapshot_rate,
            },
        );
        Some(slot)
    }
}

/// Return whether `snapshot_rate` is above `lowest_rate`, when both are known.
fn raises(snapshot_rate: Option<f64>, lowest_rate: Option<f64>) -> bool {
    snapshot_rate
        .zip(lowest_rate)
        .is_some_and(|(rate, lowest_rate)| rate > lowest_rate)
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
    use super::{LiveDebuggingLimiters, snapshot_rate};
    use libdd_ipc::rate_limiter::{ShmLimiter, ShmLimiterMemory};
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

        fn slot(&mut self, snapshot_rate: Option<f64>) -> Option<Arc<ShmLimiter<()>>> {
            self.limiters
                .slot_for_version(&self.path, snapshot_rate, |_| self.memory.alloc())
        }

        fn slot_without_free_slots(
            &self,
            snapshot_rate: Option<f64>,
        ) -> Option<Arc<ShmLimiter<()>>> {
            self.limiters
                .slot_for_version(&self.path, snapshot_rate, |_| None)
        }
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
        let lower_rate_slot = arena.slot(Some(0.01)).unwrap();
        assert!(lower_rate_slot.inc_at_rate(0.01));

        let raised_rate_slot = arena.slot(Some(0.02)).unwrap();

        assert!(!Arc::ptr_eq(&raised_rate_slot, &lower_rate_slot));
        assert!(raised_rate_slot.inc_at_rate(0.02));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_lowered_or_unchanged_snapshot_rate_shares_the_slot() {
        let mut arena = Arena::create("ld-lower");
        let slot = arena.slot(Some(0.02)).unwrap();

        assert!(Arc::ptr_eq(&arena.slot(Some(0.01)).unwrap(), &slot));
        assert!(Arc::ptr_eq(&arena.slot(Some(0.01)).unwrap(), &slot));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_rate_above_the_lowest_rate_of_the_slot_gets_a_new_slot() {
        let mut arena = Arena::create("ld-lowest");
        let first_slot = arena.slot(Some(0.02)).unwrap();
        let lowered_slot = arena.slot(Some(0.01)).unwrap();

        let raised_slot = arena.slot(Some(0.015)).unwrap();

        assert!(Arc::ptr_eq(&lowered_slot, &first_slot));
        assert!(!Arc::ptr_eq(&raised_slot, &first_slot));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_version_without_a_snapshot_rate_shares_the_slot_and_keeps_its_lowest_rate() {
        let mut arena = Arena::create("ld-norate");
        let slot = arena.slot(Some(0.01)).unwrap();

        let rateless_slot = arena.slot(None).unwrap();
        let raised_slot = arena.slot(Some(0.02)).unwrap();

        assert!(Arc::ptr_eq(&rateless_slot, &slot));
        assert!(!Arc::ptr_eq(&raised_slot, &slot));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_raise_without_an_available_slot_shares_the_slot_until_a_later_version_gets_one() {
        let mut arena = Arena::create("ld-full");
        let slot = arena.slot(Some(0.01)).unwrap();

        let unallocated_raise_slot = arena.slot_without_free_slots(Some(0.02)).unwrap();
        let later_raise_slot = arena.slot(Some(0.02)).unwrap();

        assert!(Arc::ptr_eq(&unallocated_raise_slot, &slot));
        assert!(!Arc::ptr_eq(&later_raise_slot, &slot));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_config_without_a_slot_gets_one_with_its_next_version() {
        let mut arena = Arena::create("ld-retry");
        assert!(arena.slot_without_free_slots(Some(1.0)).is_none());

        assert!(arena.slot(Some(1.0)).is_some());
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_config_whose_stored_versions_are_all_dropped_gets_a_new_slot() {
        let mut arena = Arena::create("ld-dropped");
        drop(arena.slot(Some(1.0)));

        assert!(arena.slot_without_free_slots(Some(0.5)).is_none());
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
