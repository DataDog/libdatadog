// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// A rate limiter whose complete mutable state is one atomic deadline.
///
/// Granularity is supplied by the caller and is not part of the limiter state. Calls at a lower
/// rate can leave more debt than the burst of a higher rate allows. A call at the higher rate
/// drops that excess, so that the higher rate applies without waiting for the excess to expire.
#[repr(transparent)]
#[derive(Default)]
pub struct LocalLimiter {
    deadline: AtomicU64,
}

const TIME_PER_SECOND: u64 = 1_000_000_000; // nanoseconds

/// When set to a non-zero value, `now()` returns this instead of the real clock.
/// This allows tests to control time deterministically, avoiding flakiness from
/// wall-clock timing on CI machines.
#[cfg(test)]
static MOCK_NOW: AtomicU64 = AtomicU64::new(0);

/// Monotonic nanoseconds from a system-wide clock, comparable across processes.
pub fn now() -> u64 {
    monotonic_now().unwrap_or(0)
}

fn monotonic_now() -> Option<u64> {
    #[cfg(test)]
    {
        let mock = MOCK_NOW.load(Ordering::Relaxed);
        if mock != 0 {
            return Some(mock);
        }
    }
    #[cfg(windows)]
    let now = {
        use windows_sys::Win32::System::Performance::{
            QueryPerformanceCounter, QueryPerformanceFrequency,
        };

        static FREQUENCY: AtomicU64 = AtomicU64::new(0);

        let mut frequency = FREQUENCY.load(Ordering::Relaxed);
        if frequency == 0 {
            let mut measured_frequency = 0;
            // SAFETY: the output pointer refers to valid writable storage.
            if unsafe { QueryPerformanceFrequency(&mut measured_frequency) } == 0 {
                return None;
            }
            frequency = u64::try_from(measured_frequency)
                .ok()
                .filter(|frequency| *frequency != 0)?;
            FREQUENCY.store(frequency, Ordering::Relaxed);
        }

        let mut ticks = 0;
        // SAFETY: the output pointer refers to valid writable storage.
        if unsafe { QueryPerformanceCounter(&mut ticks) } == 0 {
            return None;
        }
        let nanos = u128::try_from(ticks)
            .ok()?
            .checked_mul(u128::from(TIME_PER_SECOND))?
            .checked_div(u128::from(frequency))?;
        u64::try_from(nanos).ok()?
    };
    #[cfg(not(windows))]
    let now = {
        let mut ts: libc::timespec = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: ts points to valid writable storage.
        if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
            return None;
        }
        u64::try_from(ts.tv_sec)
            .ok()?
            .checked_mul(TIME_PER_SECOND)?
            .checked_add(u64::try_from(ts.tv_nsec).ok()?)?
    };
    Some(now)
}

impl LocalLimiter {
    /// Clear all accumulated virtual-time debt.
    pub fn reset(&self) {
        self.deadline.store(0, Ordering::Relaxed);
    }

    /// Try to consume one of `limit` admissions per `granularity`.
    pub fn inc(&self, limit: u32, granularity: Duration) -> bool {
        duration_nanos(granularity)
            .and_then(|interval_ns| interval_admission(interval_ns, limit))
            .is_some_and(|admission| self.admit_now(admission))
    }

    /// Try to consume one admission at `admissions_per_second`, which may be fractional.
    ///
    /// Each admission costs `1 / admissions_per_second` seconds of virtual time. The limiter
    /// accepts a burst of `floor(admissions_per_second)` admissions, and at least one, so a
    /// rate below 1 admits one event and then one per `1 / admissions_per_second` seconds.
    /// NaN, infinite, zero and negative rates admit nothing.
    pub fn inc_at_rate(&self, admissions_per_second: f64) -> bool {
        rate_admission(admissions_per_second).is_some_and(|admission| self.admit_now(admission))
    }

    /// Try to consume one admission priced at `admission`, at the current time.
    fn admit_now(&self, admission: Admission) -> bool {
        monotonic_now().is_some_and(|now| admit(&self.deadline, admission, now))
    }

    /// Return the outstanding virtual-time debt as a fraction of `granularity`.
    pub fn rate(&self, granularity: Duration) -> f64 {
        let Some(granularity) = duration_nanos(granularity) else {
            return 1.0;
        };
        monotonic_now().map_or(1.0, |now| {
            debt(&self.deadline, granularity, now).clamp(0.0, 1.0)
        })
    }

    /// Return whether the limiter still has outstanding virtual-time debt.
    pub fn is_active(&self) -> bool {
        monotonic_now().is_none_or(|now| self.deadline.load(Ordering::Relaxed) > now)
    }
}

fn duration_nanos(duration: Duration) -> Option<u64> {
    let nanos = u64::try_from(duration.as_nanos()).ok()?;
    (nanos > 0).then_some(nanos)
}

/// The virtual-time price of admissions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Admission {
    /// The virtual time one admission adds to the deadline, in nanoseconds.
    cost_ns: u64,
    /// The number of outstanding admission costs the limiter accepts.
    burst: u64,
}

/// Return the admission price for `limit` admissions per `interval_ns`.
///
/// Each admission costs `ceil(interval_ns / limit)` nanoseconds, and the burst is `limit`.
/// The capacity is measured in rounded costs, rather than `interval_ns`, so rounding still
/// permits the full initial burst.
fn interval_admission(interval_ns: u64, limit: u32) -> Option<Admission> {
    if limit == 0 {
        return None;
    }
    let burst = u64::from(limit);
    Some(Admission {
        cost_ns: interval_ns.div_ceil(burst),
        burst,
    })
}

/// Return the admission price for `admissions_per_second`, which may be fractional.
///
/// Each admission costs `ceil(1s / admissions_per_second)` nanoseconds. The burst is the
/// rate's whole part, at least 1 and at most `u32::MAX`, the largest `limit` of `inc`.
/// Rates whose cost does not fit in `u64` nanoseconds have no price.
fn rate_admission(admissions_per_second: f64) -> Option<Admission> {
    if !(admissions_per_second.is_finite() && admissions_per_second > 0.0) {
        return None;
    }
    // One second in nanoseconds is exactly representable as `f64`.
    let cost_ns = (TIME_PER_SECOND as f64 / admissions_per_second).ceil();
    // `u64::MAX as f64` rounds up to 2^64, the first value that does not fit in `u64`.
    if cost_ns >= u64::MAX as f64 {
        return None;
    }
    let burst = admissions_per_second
        .floor()
        .clamp(1.0, f64::from(u32::MAX));
    // Both values are whole numbers checked to be within `u64` range, so the casts are exact.
    Some(Admission {
        cost_ns: cost_ns as u64,
        burst: burst as u64,
    })
}

/// Atomically add one admission's virtual-time debt.
///
/// Idle time clears debt, and the limiter accepts at most `admission.burst` outstanding
/// costs. Outstanding debt beyond that capacity is reduced to the capacity.
fn admit(deadline: &AtomicU64, admission: Admission, now: u64) -> bool {
    let Admission { cost_ns, burst } = admission;
    let Some(capacity_ns) = burst.checked_mul(cost_ns) else {
        return false;
    };
    let Some(max_deadline) = now.checked_add(capacity_ns) else {
        return false;
    };
    let mut admitted = false;
    // `try_update` is the new name, but is not available on the workspace MSRV.
    #[allow(deprecated)]
    let update = deadline.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |previous_deadline| {
        let next_deadline = previous_deadline
            .max(now)
            .checked_add(cost_ns)
            .filter(|next_deadline| *next_deadline <= max_deadline);
        admitted = next_deadline.is_some();
        if admitted || previous_deadline <= max_deadline {
            next_deadline
        } else {
            Some(max_deadline)
        }
    });
    update.is_ok() && admitted
}

fn debt(deadline: &AtomicU64, granularity: u64, now: u64) -> f64 {
    // Floating-point precision is sufficient for this diagnostic ratio.
    deadline.load(Ordering::Relaxed).saturating_sub(now) as f64 / granularity as f64
}

#[cfg(test)]
mod tests {
    use super::{
        Admission, LocalLimiter, MOCK_NOW, TIME_PER_SECOND, admit, debt, duration_nanos,
        interval_admission, now, rate_admission,
    };
    use core::sync::atomic::{AtomicU64, Ordering};
    use core::time::Duration;

    fn set_mock_time(nanos: u64) {
        MOCK_NOW.store(nanos, Ordering::Relaxed);
    }

    fn advance_mock_time(nanos: u64) {
        MOCK_NOW.fetch_add(nanos, Ordering::Relaxed);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_rate_limiter() {
        set_mock_time(TIME_PER_SECOND);
        let limiter = LocalLimiter::default();
        let granularity = Duration::from_secs(1);

        assert!(limiter.inc(2, granularity));
        assert_eq!(limiter.rate(granularity), 0.5);
        assert!(limiter.inc(2, granularity));
        assert_eq!(limiter.rate(granularity), 1.0);
        assert!(!limiter.inc(2, granularity));

        advance_mock_time(TIME_PER_SECOND / 2);
        assert_eq!(limiter.rate(granularity), 0.5);
        assert!(limiter.inc(2, granularity));
        assert_eq!(limiter.rate(granularity), 1.0);

        advance_mock_time(TIME_PER_SECOND);
        assert_eq!(limiter.rate(granularity), 0.0);
        assert!(!limiter.inc(0, granularity));
        assert!(!limiter.inc(1, Duration::ZERO));

        let fractional = LocalLimiter::default();
        assert!(fractional.inc_at_rate(0.5));
        assert!(!fractional.inc_at_rate(0.5));
        advance_mock_time(2 * TIME_PER_SECOND - 1);
        assert!(!fractional.inc_at_rate(0.5));
        advance_mock_time(1);
        assert!(fractional.inc_at_rate(0.5));
        assert!(!LocalLimiter::default().inc_at_rate(0.0));

        set_mock_time(0);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_now_monotonic() {
        let t1 = now();
        assert!(t1 > 0);
        let t2 = now();
        assert!(t2 >= t1);
    }

    #[cfg_attr(miri, ignore = "pure atomic admission algorithm; no unsafe in path")]
    #[test]
    fn test_local_limiter_algorithm() {
        let deadline = AtomicU64::new(0);
        assert_eq!(interval_admission(100, 0), None);
        let admission = interval_admission(100, 3).unwrap();
        for _ in 0..3 {
            assert!(admit(&deadline, admission, 1000));
        }
        assert!(!admit(&deadline, admission, 1000));
        assert_eq!(deadline.load(Ordering::Relaxed), 1102);
        assert_eq!(debt(&deadline, 100, 1000), 1.02);
        assert!(!admit(&deadline, admission, 1033));
        assert!(admit(&deadline, admission, 1034));

        assert_eq!(duration_nanos(Duration::ZERO), None);
        assert_eq!(duration_nanos(Duration::from_secs(1)), Some(1_000_000_000));

        let limiter = LocalLimiter::default();
        assert_eq!(size_of::<LocalLimiter>(), size_of::<AtomicU64>());
        limiter.deadline.store(42, Ordering::Relaxed);
        limiter.reset();
        assert_eq!(limiter.deadline.load(Ordering::Relaxed), 0);
    }

    #[cfg_attr(miri, ignore = "pure arithmetic; no unsafe in path")]
    #[test]
    fn rate_admission_costs_one_over_the_rate_with_a_burst_of_the_whole_part() {
        assert_eq!(
            rate_admission(0.5),
            Some(Admission {
                cost_ns: 2 * TIME_PER_SECOND,
                burst: 1,
            })
        );
        assert_eq!(
            rate_admission(2.5),
            Some(Admission {
                cost_ns: 400_000_000,
                burst: 2,
            })
        );
        assert_eq!(rate_admission(3.0), interval_admission(TIME_PER_SECOND, 3));
        assert_eq!(
            rate_admission(5000.0),
            interval_admission(TIME_PER_SECOND, 5000)
        );
        assert_eq!(
            rate_admission(1e12),
            Some(Admission {
                cost_ns: 1,
                burst: u64::from(u32::MAX),
            })
        );
    }

    #[cfg_attr(miri, ignore = "pure arithmetic; no unsafe in path")]
    #[test]
    fn rate_admission_refuses_rates_whose_cost_is_not_representable() {
        for rate in [0.0, -0.0, -1.0, f64::NAN, f64::INFINITY, 1e-12] {
            assert_eq!(rate_admission(rate), None, "rate {rate}");
        }
    }

    #[cfg_attr(miri, ignore = "pure atomic admission algorithm; no unsafe in path")]
    #[test]
    fn fractional_rates_admit_a_burst_of_the_whole_part_and_then_one_per_cost() {
        let deadline = AtomicU64::new(0);
        let half_per_second = rate_admission(0.5).unwrap();
        assert!(admit(&deadline, half_per_second, 1000));
        assert!(!admit(&deadline, half_per_second, 1000));
        assert!(!admit(
            &deadline,
            half_per_second,
            1000 + 2 * TIME_PER_SECOND - 1
        ));
        assert!(admit(
            &deadline,
            half_per_second,
            1000 + 2 * TIME_PER_SECOND
        ));

        let deadline = AtomicU64::new(0);
        let two_and_a_half_per_second = rate_admission(2.5).unwrap();
        assert!(admit(&deadline, two_and_a_half_per_second, 1000));
        assert!(admit(&deadline, two_and_a_half_per_second, 1000));
        assert!(!admit(&deadline, two_and_a_half_per_second, 1000));
        assert!(admit(
            &deadline,
            two_and_a_half_per_second,
            1000 + 400_000_000
        ));
    }

    #[cfg_attr(miri, ignore = "pure atomic admission algorithm; no unsafe in path")]
    #[test]
    fn a_raised_rate_applies_without_waiting_for_the_debt_left_at_a_lower_rate() {
        let deadline = AtomicU64::new(0);
        let once_per_thousand_seconds = rate_admission(0.001).unwrap();
        let two_and_a_half_per_second = rate_admission(2.5).unwrap();
        assert!(admit(&deadline, once_per_thousand_seconds, 1000));

        // The debt of 1000 s exceeds the 800 ms burst of 2.5 per second, and is reduced to it.
        assert!(!admit(&deadline, two_and_a_half_per_second, 1000));
        assert!(!admit(
            &deadline,
            two_and_a_half_per_second,
            1000 + 400_000_000 - 1
        ));
        assert!(admit(
            &deadline,
            two_and_a_half_per_second,
            1000 + 400_000_000
        ));
    }

    #[cfg_attr(miri, ignore = "pure atomic admission algorithm; no unsafe in path")]
    #[test]
    fn a_lowered_rate_waits_for_the_debt_left_at_a_higher_rate() {
        let deadline = AtomicU64::new(0);
        let two_and_a_half_per_second = rate_admission(2.5).unwrap();
        let half_per_second = rate_admission(0.5).unwrap();
        assert!(admit(&deadline, two_and_a_half_per_second, 1000));

        assert!(!admit(&deadline, half_per_second, 1000));
        assert!(!admit(&deadline, half_per_second, 1000 + 400_000_000 - 1));
        assert!(admit(&deadline, half_per_second, 1000 + 400_000_000));
    }
}
