// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The rate limiter slot of a live debugging config file across its versions.

use libdd_ipc::rate_limiter::ShmLimiter;
use libdd_live_debugger::LiveDebuggingData;
use libdd_remote_config::{RemoteConfigContent, RemoteConfigPath};
use tracing::warn;

/// The consequence of a failed slot allocation for a config file that has no slot.
const NO_SLOT_CONSEQUENCE: &str = "not rate limited (will retry on the next update)";

/// The consequence of a failed slot allocation for a version that raises the snapshot rate.
const RAISED_RATE_CONSEQUENCE: &str =
    "the raised snapshot rate waits for the debt of the lower rate (will retry on the next update)";

/// The rate limiter slot of a live debugging config file, with the lowest snapshot rate at
/// which tracers used the slot.
///
/// A slot keeps all debt, and the debt left at a low rate lasts up to the cost of one admission
/// at that rate. A version that raises the snapshot rate therefore gets a new slot, so that the
/// raised rate applies without waiting for that debt. Tracers that still apply an older version
/// use the old slot until they apply the update. Other versions keep the slot and its debt.
#[derive(Default)]
pub(super) struct LiveDebuggingLimiter {
    /// The allocated slot, absent while no slot could be allocated.
    slot: Option<ShmLimiter<()>>,
    /// The lowest snapshot rate, in snapshots per second, of the versions that used `slot`,
    /// absent while no such version had a snapshot rate.
    lowest_snapshot_rate: Option<f64>,
}

impl LiveDebuggingLimiter {
    /// Return the allocated slot.
    pub(super) fn slot(&self) -> Option<&ShmLimiter<()>> {
        self.slot.as_ref()
    }

    /// Apply a config version whose snapshot rate is `snapshot_rate`.
    ///
    /// A file without a slot gets a slot. A version whose rate is above the lowest rate of the
    /// slot gets a new slot, and keeps the slot when no slot can be allocated.
    ///
    /// # Arguments
    ///
    /// * `snapshot_rate` - The snapshot rate of the version, absent for a version that has none or
    ///   that does not parse.
    /// * `allocate` - Allocates a slot, and receives the consequence to report when no slot is
    ///   available.
    pub(super) fn apply_version(
        &mut self,
        snapshot_rate: Option<f64>,
        allocate: impl FnOnce(&'static str) -> Option<ShmLimiter<()>>,
    ) {
        let raised = snapshot_rate
            .zip(self.lowest_snapshot_rate)
            .is_some_and(|(rate, lowest_rate)| rate > lowest_rate);
        if self.slot.is_none() {
            self.slot = allocate(NO_SLOT_CONSEQUENCE);
            self.lowest_snapshot_rate = snapshot_rate;
        } else if raised {
            if let Some(slot) = allocate(RAISED_RATE_CONSEQUENCE) {
                self.slot = Some(slot);
                self.lowest_snapshot_rate = snapshot_rate;
            }
        } else if snapshot_rate.is_some() {
            self.lowest_snapshot_rate = snapshot_rate;
        }
    }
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
    use super::{LiveDebuggingLimiter, snapshot_rate};
    use libdd_ipc::rate_limiter::{ShmLimiter, ShmLimiterMemory};
    use libdd_remote_config::RemoteConfigPath;
    use std::ffi::CString;

    struct Arena {
        memory: ShmLimiterMemory<()>,
    }

    impl Arena {
        fn create(name: &str) -> Self {
            let path = CString::new(format!("/ddlimiters-{name}-{}", std::process::id())).unwrap();
            Arena {
                memory: ShmLimiterMemory::create(path).unwrap(),
            }
        }

        fn apply(&mut self, limiter: &mut LiveDebuggingLimiter, snapshot_rate: f64) {
            limiter.apply_version(Some(snapshot_rate), |_| self.memory.alloc());
        }
    }

    impl Drop for Arena {
        fn drop(&mut self) {
            self.memory.unlink();
        }
    }

    fn slot_index(limiter: &LiveDebuggingLimiter) -> u32 {
        limiter.slot().map(ShmLimiter::index).unwrap()
    }

    fn no_slot_available(_consequence: &'static str) -> Option<ShmLimiter<()>> {
        None
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_raised_snapshot_rate_gets_a_new_slot_that_admits_its_first_hit() {
        let mut arena = Arena::create("ld-raise");
        let mut limiter = LiveDebuggingLimiter::default();
        arena.apply(&mut limiter, 0.01);
        let lower_rate_slot = slot_index(&limiter);
        assert!(limiter.slot().unwrap().inc_at_rate(0.01));

        arena.apply(&mut limiter, 0.02);

        assert_ne!(slot_index(&limiter), lower_rate_slot);
        assert!(limiter.slot().unwrap().inc_at_rate(0.02));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_lowered_or_unchanged_snapshot_rate_keeps_the_slot() {
        let mut arena = Arena::create("ld-lower");
        let mut limiter = LiveDebuggingLimiter::default();
        arena.apply(&mut limiter, 0.02);
        let slot = slot_index(&limiter);

        arena.apply(&mut limiter, 0.01);
        assert_eq!(slot_index(&limiter), slot);
        arena.apply(&mut limiter, 0.01);
        assert_eq!(slot_index(&limiter), slot);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_rate_above_the_lowest_rate_of_the_slot_gets_a_new_slot() {
        let mut arena = Arena::create("ld-lowest");
        let mut limiter = LiveDebuggingLimiter::default();
        arena.apply(&mut limiter, 0.02);
        arena.apply(&mut limiter, 0.01);
        let slot = slot_index(&limiter);

        arena.apply(&mut limiter, 0.015);

        assert_ne!(slot_index(&limiter), slot);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_version_without_a_snapshot_rate_keeps_the_slot_and_its_lowest_rate() {
        let mut arena = Arena::create("ld-norate");
        let mut limiter = LiveDebuggingLimiter::default();
        arena.apply(&mut limiter, 0.01);
        let slot = slot_index(&limiter);

        limiter.apply_version(None, |_| arena.memory.alloc());
        assert_eq!(slot_index(&limiter), slot);

        arena.apply(&mut limiter, 0.02);
        assert_ne!(slot_index(&limiter), slot);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_raise_without_an_available_slot_keeps_the_slot_until_a_later_version_gets_one() {
        let mut arena = Arena::create("ld-full");
        let mut limiter = LiveDebuggingLimiter::default();
        arena.apply(&mut limiter, 0.01);
        let slot = slot_index(&limiter);

        limiter.apply_version(Some(0.02), no_slot_available);
        assert_eq!(slot_index(&limiter), slot);

        arena.apply(&mut limiter, 0.02);
        assert_ne!(slot_index(&limiter), slot);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_file_without_a_slot_gets_one_with_its_next_version() {
        let mut arena = Arena::create("ld-retry");
        let mut limiter = LiveDebuggingLimiter::default();
        limiter.apply_version(Some(1.0), no_slot_available);
        assert!(limiter.slot().is_none());

        arena.apply(&mut limiter, 1.0);

        assert!(limiter.slot().is_some());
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
