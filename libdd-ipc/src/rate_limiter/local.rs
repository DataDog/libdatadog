// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#[cfg(test)]
use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// A rate limiter whose complete mutable state is one atomic deadline.
///
/// The rate is supplied by the caller and is not part of the limiter state.
/// Calls keep all outstanding debt, so a call at a raised rate waits for the
/// debt that a lower rate left.
#[repr(transparent)]
#[derive(Default)]
pub struct LocalLimiter {
    /// The monotonic time, as `u64` nanoseconds, at which the outstanding
    /// debt is repaid.
    deadline: AtomicU64,
}

const TIME_PER_SECOND: u64 = 1_000_000_000; // nanoseconds

#[cfg(test)]
thread_local! {
    /// When set to a non-zero value, `now()` returns this instead of the real clock.
    /// This allows tests to control time deterministically, avoiding flakiness from
    /// wall-clock timing on CI machines.
    ///
    /// The value is per thread, so that tests running concurrently on
    /// other threads read the real clock.
    static MOCK_NOW: Cell<u64> = const { Cell::new(0) };
}

/// Monotonic nanoseconds from a system-wide clock, comparable across processes.
pub fn now() -> u64 {
    monotonic_now().unwrap_or(0)
}

fn monotonic_now() -> Option<u64> {
    #[cfg(test)]
    {
        let mock = MOCK_NOW.with(Cell::get);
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
        monotonic_now().is_some_and(|now| self.admit(admission, now))
    }

    /// Atomically add one admission's virtual-time debt at the time `now`.
    ///
    /// Idle time clears debt, and the limiter accepts at most `admission.burst` outstanding
    /// costs.
    fn admit(&self, admission: Admission, now: u64) -> bool {
        let Admission { cost_ns, burst } = admission;
        let Some(capacity_ns) = burst.checked_mul(cost_ns) else {
            return false;
        };
        let Some(max_deadline) = now.checked_add(capacity_ns) else {
            return false;
        };
        // `try_update` is the new name, but is not available on the workspace MSRV.
        #[allow(deprecated)]
        let update =
            self.deadline
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |previous_deadline| {
                    let next_deadline = previous_deadline.max(now).checked_add(cost_ns)?;
                    (next_deadline <= max_deadline).then_some(next_deadline)
                });
        update.is_ok()
    }

    /// Raise the outstanding debt to at least the outstanding debt of
    /// `other`, up to the largest debt that `admissions_per_second`
    /// allows.
    ///
    /// A rate that admits nothing has no debt to carry. Returns false when
    /// the monotonic clock cannot be read.
    pub fn absorb_debt(&self, other: &LocalLimiter, admissions_per_second: f64) -> bool {
        let Some(admission) = rate_admission(admissions_per_second) else {
            return true;
        };
        monotonic_now()
            .map(|now| self.absorb_debt_at(other, admission, now))
            .is_some()
    }

    /// Raise the outstanding debt at the time `now` to at least the
    /// outstanding debt of `other`, up to the burst of `admission`.
    fn absorb_debt_at(&self, other: &LocalLimiter, admission: Admission, now: u64) {
        let capacity_ns = admission.burst.saturating_mul(admission.cost_ns);
        let largest_deadline = now.saturating_add(capacity_ns);
        let absorbed_deadline = other.deadline.load(Ordering::Relaxed).min(largest_deadline);
        self.deadline
            .fetch_max(absorbed_deadline, Ordering::Relaxed);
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

fn debt(deadline: &AtomicU64, granularity: u64, now: u64) -> f64 {
    // Floating-point precision is sufficient for this diagnostic ratio.
    deadline.load(Ordering::Relaxed).saturating_sub(now) as f64 / granularity as f64
}

#[cfg(test)]
mod tests {
    use super::{
        Admission, LocalLimiter, MOCK_NOW, TIME_PER_SECOND, debt, duration_nanos,
        interval_admission, now, rate_admission,
    };
    use core::sync::atomic::Ordering;
    use core::time::Duration;

    fn set_mock_time(nanos: u64) {
        MOCK_NOW.with(|mock| mock.set(nanos));
    }

    fn advance_mock_time(nanos: u64) {
        MOCK_NOW.with(|mock| mock.set(mock.get() + nanos));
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
        let limiter = LocalLimiter::default();
        assert_eq!(interval_admission(100, 0), None);
        let admission = interval_admission(100, 3).unwrap();
        for _ in 0..3 {
            assert!(limiter.admit(admission, 1000));
        }
        assert!(!limiter.admit(admission, 1000));
        assert_eq!(limiter.deadline.load(Ordering::Relaxed), 1102);
        assert_eq!(debt(&limiter.deadline, 100, 1000), 1.02);
        assert!(!limiter.admit(admission, 1033));
        assert!(limiter.admit(admission, 1034));

        assert_eq!(duration_nanos(Duration::ZERO), None);
        assert_eq!(duration_nanos(Duration::from_secs(1)), Some(1_000_000_000));

        let limiter = LocalLimiter::default();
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
        let limiter = LocalLimiter::default();
        let half_per_second = rate_admission(0.5).unwrap();
        assert!(limiter.admit(half_per_second, 1000));
        assert!(!limiter.admit(half_per_second, 1000));
        assert!(!limiter.admit(half_per_second, 1000 + 2 * TIME_PER_SECOND - 1));
        assert!(limiter.admit(half_per_second, 1000 + 2 * TIME_PER_SECOND));

        let limiter = LocalLimiter::default();
        let two_and_a_half_per_second = rate_admission(2.5).unwrap();
        assert!(limiter.admit(two_and_a_half_per_second, 1000));
        assert!(limiter.admit(two_and_a_half_per_second, 1000));
        assert!(!limiter.admit(two_and_a_half_per_second, 1000));
        assert!(limiter.admit(two_and_a_half_per_second, 1000 + 400_000_000));
    }

    #[cfg_attr(miri, ignore = "pure atomic admission algorithm; no unsafe in path")]
    #[test]
    fn a_raised_rate_waits_for_the_debt_left_at_a_lower_rate() {
        let limiter = LocalLimiter::default();
        let once_per_hundred_seconds = rate_admission(0.01).unwrap();
        let once_per_fifty_seconds = rate_admission(0.02).unwrap();
        assert!(limiter.admit(once_per_hundred_seconds, 1000));

        assert!(!limiter.admit(once_per_fifty_seconds, 1000 + 49 * TIME_PER_SECOND));
        assert!(!limiter.admit(once_per_fifty_seconds, 1000 + 100 * TIME_PER_SECOND - 1));
        assert!(limiter.admit(once_per_fifty_seconds, 1000 + 100 * TIME_PER_SECOND));
    }

    #[cfg_attr(miri, ignore = "pure atomic admission algorithm; no unsafe in path")]
    #[test]
    fn a_limiter_that_absorbs_the_debt_of_another_waits_for_the_larger_debt() {
        let once_per_hundred_seconds = rate_admission(0.01).unwrap();
        let indebted = LocalLimiter::default();
        let idle = LocalLimiter::default();
        assert!(indebted.admit(once_per_hundred_seconds, 1000));

        idle.absorb_debt_at(&indebted, once_per_hundred_seconds, 1000);
        indebted.absorb_debt_at(&LocalLimiter::default(), once_per_hundred_seconds, 1000);

        for limiter in [&idle, &indebted] {
            assert!(!limiter.admit(once_per_hundred_seconds, 1000 + 100 * TIME_PER_SECOND - 1));
        }
        assert!(idle.admit(once_per_hundred_seconds, 1000 + 100 * TIME_PER_SECOND));
    }

    #[cfg_attr(miri, ignore = "pure atomic admission algorithm; no unsafe in path")]
    #[test]
    fn an_absorbed_debt_is_capped_at_the_largest_debt_of_the_absorbing_rate() {
        let once_per_hundred_seconds = rate_admission(0.01).unwrap();
        let once_per_fifty_seconds = rate_admission(0.02).unwrap();
        let indebted = LocalLimiter::default();
        let idle = LocalLimiter::default();
        assert!(indebted.admit(once_per_hundred_seconds, 1000));

        idle.absorb_debt_at(&indebted, once_per_fifty_seconds, 1000);

        assert!(!idle.admit(once_per_fifty_seconds, 1000 + 50 * TIME_PER_SECOND - 1));
        assert!(idle.admit(once_per_fifty_seconds, 1000 + 50 * TIME_PER_SECOND));
    }

    #[cfg_attr(miri, ignore = "reads the monotonic clock")]
    #[test]
    fn absorb_debt_reads_the_clock_and_carries_nothing_for_a_rate_that_admits_nothing() {
        let indebted = LocalLimiter::default();
        let absorbing = LocalLimiter::default();
        let admitting_nothing = LocalLimiter::default();
        assert!(indebted.inc_at_rate(0.01));

        assert!(absorbing.absorb_debt(&indebted, 0.01));
        assert!(admitting_nothing.absorb_debt(&indebted, 0.0));

        assert!(!absorbing.inc_at_rate(0.01));
        assert!(admitting_nothing.inc_at_rate(0.01));
    }

    #[cfg_attr(miri, ignore = "pure atomic admission algorithm; no unsafe in path")]
    #[test]
    fn a_lowered_rate_waits_for_the_debt_left_at_a_higher_rate() {
        let limiter = LocalLimiter::default();
        let two_and_a_half_per_second = rate_admission(2.5).unwrap();
        let half_per_second = rate_admission(0.5).unwrap();
        assert!(limiter.admit(two_and_a_half_per_second, 1000));

        assert!(!limiter.admit(half_per_second, 1000));
        assert!(!limiter.admit(half_per_second, 1000 + 400_000_000 - 1));
        assert!(limiter.admit(half_per_second, 1000 + 400_000_000));
    }

    #[cfg_attr(miri, ignore = "pure atomic admission algorithm; no unsafe in path")]
    #[test]
    fn a_lowered_rate_waits_for_debt_beyond_its_own_burst_left_at_a_higher_rate() {
        let limiter = LocalLimiter::default();
        let two_per_second = rate_admission(2.0).unwrap();
        let one_and_a_quarter_per_second = rate_admission(1.25).unwrap();
        assert!(limiter.admit(two_per_second, 1000));
        assert!(limiter.admit(two_per_second, 1000));

        assert!(!limiter.admit(one_and_a_quarter_per_second, 1000));
        assert!(!limiter.admit(one_and_a_quarter_per_second, 1000 + TIME_PER_SECOND - 1));
        assert!(limiter.admit(one_and_a_quarter_per_second, 1000 + TIME_PER_SECOND));
    }

    #[cfg_attr(miri, ignore = "pure atomic admission algorithm; no unsafe in path")]
    #[test]
    fn a_fractional_rate_waits_for_the_debt_of_interval_calls() {
        let limiter = LocalLimiter::default();
        let sixty_per_minute = interval_admission(60 * TIME_PER_SECOND, 60).unwrap();
        let half_per_second = rate_admission(0.5).unwrap();
        for _ in 0..5 {
            assert!(limiter.admit(sixty_per_minute, 1000));
        }

        assert!(!limiter.admit(half_per_second, 1000));
        assert!(!limiter.admit(half_per_second, 1000 + 5 * TIME_PER_SECOND - 1));
        assert!(limiter.admit(half_per_second, 1000 + 5 * TIME_PER_SECOND));
    }

    #[cfg_attr(miri, ignore = "pure atomic admission algorithm; no unsafe in path")]
    #[test]
    fn a_delayed_call_at_an_unchanged_rate_keeps_the_deadline_of_a_later_admission() {
        let limiter = LocalLimiter::default();
        let once_per_second = rate_admission(1.0).unwrap();
        assert!(limiter.admit(once_per_second, 2 * TIME_PER_SECOND));

        assert!(!limiter.admit(once_per_second, TIME_PER_SECOND));
        assert!(!limiter.admit(once_per_second, 3 * TIME_PER_SECOND - 1));
        assert!(limiter.admit(once_per_second, 3 * TIME_PER_SECOND));
    }

    #[cfg_attr(miri, ignore = "pure atomic admission algorithm; no unsafe in path")]
    #[test]
    fn a_delayed_call_at_a_raised_rate_keeps_the_admissions_made_after_its_clock_reading() {
        let limiter = LocalLimiter::default();
        let once_per_five_seconds = rate_admission(0.2).unwrap();
        let two_and_a_half_per_second = rate_admission(2.5).unwrap();
        assert!(limiter.admit(once_per_five_seconds, 1000));
        let delayed_reading = 1000 + TIME_PER_SECOND / 2;
        let burst_time = 1000 + 5 * TIME_PER_SECOND;
        assert!(limiter.admit(two_and_a_half_per_second, burst_time));
        assert!(limiter.admit(two_and_a_half_per_second, burst_time));

        assert!(!limiter.admit(two_and_a_half_per_second, delayed_reading));
        assert!(!limiter.admit(two_and_a_half_per_second, burst_time + 400_000_000 - 1));
        assert!(limiter.admit(two_and_a_half_per_second, burst_time + 400_000_000));
    }

    #[cfg_attr(miri, ignore = "pure atomic admission algorithm; no unsafe in path")]
    #[test]
    fn an_interval_call_with_a_shorter_interval_keeps_the_deadline_of_a_longer_one() {
        let limiter = LocalLimiter::default();
        let once_per_hour = interval_admission(3600 * TIME_PER_SECOND, 1).unwrap();
        let once_per_minute = interval_admission(60 * TIME_PER_SECOND, 1).unwrap();
        assert!(limiter.admit(once_per_hour, 1000));

        assert!(!limiter.admit(once_per_minute, 1000 + TIME_PER_SECOND));
        assert!(!limiter.admit(once_per_minute, 1000 + 3600 * TIME_PER_SECOND - 1));
        assert!(limiter.admit(once_per_minute, 1000 + 3600 * TIME_PER_SECOND));
    }

    #[cfg_attr(miri, ignore = "pure atomic admission algorithm; no unsafe in path")]
    #[test]
    fn a_call_admits_nothing_without_a_representable_deadline() {
        let limiter = LocalLimiter::default();
        let once_per_second = rate_admission(1.0).unwrap();

        assert!(!limiter.admit(once_per_second, u64::MAX));
        assert!(limiter.admit(once_per_second, 1000));
    }
}
