// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// A rate limiter whose state is the deadline of its virtual-time debt and
/// the admission cost of that debt.
///
/// The rate is supplied by the caller and is not part of the limiter state.
/// An `inc_at_rate` call whose admission cost is below the recorded cost has
/// a raised rate. It drops the debt beyond its own burst, so that the raised
/// rate applies without waiting for debt taken at a lower rate. All other
/// calls keep all outstanding debt.
#[repr(C)]
#[derive(Default)]
pub struct LocalLimiter {
    /// The monotonic time, as `u64` nanoseconds, at which the outstanding
    /// debt is repaid.
    deadline: AtomicU64,
    /// The admission cost, as `u64` nanoseconds, of the outstanding debt: the
    /// highest cost of the call that last raised the rate and of the
    /// admissions since.
    debt_cost_ns: AtomicU64,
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
    /// Clear all accumulated virtual-time debt and its admission cost.
    pub fn reset(&self) {
        self.deadline.store(0, Ordering::Relaxed);
        self.debt_cost_ns.store(0, Ordering::Relaxed);
    }

    /// Try to consume one of `limit` admissions per `granularity`.
    ///
    /// The call keeps all outstanding debt, including debt left by calls with
    /// a longer `granularity`.
    pub fn inc(&self, limit: u32, granularity: Duration) -> bool {
        duration_nanos(granularity)
            .and_then(|interval_ns| interval_admission(interval_ns, limit))
            .is_some_and(|admission| self.admit(admission, monotonic_now))
    }

    /// Try to consume one admission at `admissions_per_second`, which may be fractional.
    ///
    /// Each admission costs `1 / admissions_per_second` seconds of virtual time. The limiter
    /// accepts a burst of `floor(admissions_per_second)` admissions, and at least one, so a
    /// rate below 1 admits one event and then one per `1 / admissions_per_second` seconds.
    /// NaN, infinite, zero and negative rates admit nothing.
    pub fn inc_at_rate(&self, admissions_per_second: f64) -> bool {
        rate_admission(admissions_per_second)
            .is_some_and(|admission| self.admit(admission, monotonic_now))
    }

    /// Atomically add one admission's virtual-time debt at the time `clock`
    /// returns.
    ///
    /// Idle time clears debt, and the limiter accepts at most
    /// `admission.burst` outstanding costs. A call at a raised rate, whose
    /// `admission` drops lower-rate debt, reduces outstanding debt beyond that
    /// capacity to the capacity. A `clock` returning `None` admits nothing.
    fn admit(&self, admission: Admission, mut clock: impl FnMut() -> Option<u64>) -> bool {
        let Admission {
            cost_ns,
            burst,
            drops_lower_rate_debt,
        } = admission;
        let Some(capacity_ns) = burst.checked_mul(cost_ns) else {
            return false;
        };
        // The deadline and the debt cost are separate words. A raised call
        // lowers the debt cost before it may drop debt, and an admission
        // raises the debt cost after it adds debt. With sequentially
        // consistent ordering, debt that a concurrent admission adds at a
        // higher cost is either dropped by the update of the raised call, or
        // leaves that higher cost recorded for the next call.
        let rate_raised =
            drops_lower_rate_debt && cost_ns < self.debt_cost_ns.load(Ordering::SeqCst);
        if rate_raised {
            self.debt_cost_ns.fetch_min(cost_ns, Ordering::SeqCst);
        }
        let mut admitted = false;
        // `try_update` is the new name, but is not available on the workspace MSRV.
        #[allow(deprecated)]
        let update =
            self.deadline
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |previous_deadline| {
                    // The clock is read after the deadline, on every attempt,
                    // so it is no earlier than the time of any admission that
                    // the deadline includes. Dropping debt beyond the capacity
                    // therefore cannot undo such an admission.
                    let now = clock()?;
                    let max_deadline = now.checked_add(capacity_ns)?;
                    let next_deadline = previous_deadline
                        .max(now)
                        .checked_add(cost_ns)
                        .filter(|next_deadline| *next_deadline <= max_deadline);
                    admitted = next_deadline.is_some();
                    next_deadline.or_else(|| {
                        (rate_raised && previous_deadline > max_deadline).then_some(max_deadline)
                    })
                });
        let admitted = update.is_ok() && admitted;
        if admitted {
            self.debt_cost_ns.fetch_max(cost_ns, Ordering::SeqCst);
        }
        admitted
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
    /// The `bool` flag for whether a call at this price drops outstanding
    /// debt that only a lower rate can have left.
    drops_lower_rate_debt: bool,
}

/// Return the admission price for `limit` admissions per `interval_ns`.
///
/// Each admission costs `ceil(interval_ns / limit)` nanoseconds, and the burst is `limit`.
/// The capacity is measured in rounded costs, rather than `interval_ns`, so rounding still
/// permits the full initial burst.
///
/// Calls at this price keep all outstanding debt. Callers of one limiter can
/// use different intervals, and a shorter interval must not cut the deadline
/// that a longer one set.
fn interval_admission(interval_ns: u64, limit: u32) -> Option<Admission> {
    if limit == 0 {
        return None;
    }
    let burst = u64::from(limit);
    Some(Admission {
        cost_ns: interval_ns.div_ceil(burst),
        burst,
        drops_lower_rate_debt: false,
    })
}

/// Return the admission price for `admissions_per_second`, which may be fractional.
///
/// Each admission costs `ceil(1s / admissions_per_second)` nanoseconds. The burst is the
/// rate's whole part, at least 1 and at most `u32::MAX`, the largest `limit` of `inc`.
/// Rates whose cost does not fit in `u64` nanoseconds have no price. Calls at
/// this price drop debt that only a lower rate can have left.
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
        drops_lower_rate_debt: true,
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
        MOCK_NOW.store(nanos, Ordering::Relaxed);
    }

    fn advance_mock_time(nanos: u64) {
        MOCK_NOW.fetch_add(nanos, Ordering::Relaxed);
    }

    fn admit_at(limiter: &LocalLimiter, admission: Admission, now: u64) -> bool {
        limiter.admit(admission, || Some(now))
    }

    fn cost_and_burst(admission: Option<Admission>) -> Option<(u64, u64)> {
        admission.map(|admission| (admission.cost_ns, admission.burst))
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
            assert!(admit_at(&limiter, admission, 1000));
        }
        assert!(!admit_at(&limiter, admission, 1000));
        assert_eq!(limiter.deadline.load(Ordering::Relaxed), 1102);
        assert_eq!(debt(&limiter.deadline, 100, 1000), 1.02);
        assert!(!admit_at(&limiter, admission, 1033));
        assert!(admit_at(&limiter, admission, 1034));

        assert_eq!(duration_nanos(Duration::ZERO), None);
        assert_eq!(duration_nanos(Duration::from_secs(1)), Some(1_000_000_000));

        let limiter = LocalLimiter::default();
        limiter.deadline.store(42, Ordering::Relaxed);
        limiter.debt_cost_ns.store(42, Ordering::Relaxed);
        limiter.reset();
        assert_eq!(limiter.deadline.load(Ordering::Relaxed), 0);
        assert_eq!(limiter.debt_cost_ns.load(Ordering::Relaxed), 0);
    }

    #[cfg_attr(miri, ignore = "pure arithmetic; no unsafe in path")]
    #[test]
    fn rate_admission_costs_one_over_the_rate_with_a_burst_of_the_whole_part() {
        assert_eq!(
            rate_admission(0.5),
            Some(Admission {
                cost_ns: 2 * TIME_PER_SECOND,
                burst: 1,
                drops_lower_rate_debt: true,
            })
        );
        assert_eq!(
            rate_admission(2.5),
            Some(Admission {
                cost_ns: 400_000_000,
                burst: 2,
                drops_lower_rate_debt: true,
            })
        );
        assert_eq!(
            cost_and_burst(rate_admission(3.0)),
            cost_and_burst(interval_admission(TIME_PER_SECOND, 3))
        );
        assert_eq!(
            cost_and_burst(rate_admission(5000.0)),
            cost_and_burst(interval_admission(TIME_PER_SECOND, 5000))
        );
        assert_eq!(
            rate_admission(1e12),
            Some(Admission {
                cost_ns: 1,
                burst: u64::from(u32::MAX),
                drops_lower_rate_debt: true,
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
        assert!(admit_at(&limiter, half_per_second, 1000));
        assert!(!admit_at(&limiter, half_per_second, 1000));
        assert!(!admit_at(
            &limiter,
            half_per_second,
            1000 + 2 * TIME_PER_SECOND - 1
        ));
        assert!(admit_at(
            &limiter,
            half_per_second,
            1000 + 2 * TIME_PER_SECOND
        ));

        let limiter = LocalLimiter::default();
        let two_and_a_half_per_second = rate_admission(2.5).unwrap();
        assert!(admit_at(&limiter, two_and_a_half_per_second, 1000));
        assert!(admit_at(&limiter, two_and_a_half_per_second, 1000));
        assert!(!admit_at(&limiter, two_and_a_half_per_second, 1000));
        assert!(admit_at(
            &limiter,
            two_and_a_half_per_second,
            1000 + 400_000_000
        ));
    }

    #[cfg_attr(miri, ignore = "pure atomic admission algorithm; no unsafe in path")]
    #[test]
    fn a_raised_rate_applies_without_waiting_for_the_debt_left_at_a_lower_rate() {
        let limiter = LocalLimiter::default();
        let once_per_thousand_seconds = rate_admission(0.001).unwrap();
        let two_and_a_half_per_second = rate_admission(2.5).unwrap();
        assert!(admit_at(&limiter, once_per_thousand_seconds, 1000));

        // The debt of 1000 s exceeds the 800 ms burst of 2.5 per second, and is reduced to it.
        assert!(!admit_at(&limiter, two_and_a_half_per_second, 1000));
        assert!(!admit_at(
            &limiter,
            two_and_a_half_per_second,
            1000 + 400_000_000 - 1
        ));
        assert!(admit_at(
            &limiter,
            two_and_a_half_per_second,
            1000 + 400_000_000
        ));
    }

    #[cfg_attr(miri, ignore = "pure atomic admission algorithm; no unsafe in path")]
    #[test]
    fn a_lowered_rate_waits_for_the_debt_left_at_a_higher_rate() {
        let limiter = LocalLimiter::default();
        let two_and_a_half_per_second = rate_admission(2.5).unwrap();
        let half_per_second = rate_admission(0.5).unwrap();
        assert!(admit_at(&limiter, two_and_a_half_per_second, 1000));

        assert!(!admit_at(&limiter, half_per_second, 1000));
        assert!(!admit_at(&limiter, half_per_second, 1000 + 400_000_000 - 1));
        assert!(admit_at(&limiter, half_per_second, 1000 + 400_000_000));
    }

    #[cfg_attr(miri, ignore = "pure atomic admission algorithm; no unsafe in path")]
    #[test]
    fn a_lowered_rate_waits_for_debt_beyond_its_own_burst_left_at_a_higher_rate() {
        let limiter = LocalLimiter::default();
        let two_per_second = rate_admission(2.0).unwrap();
        let one_and_a_quarter_per_second = rate_admission(1.25).unwrap();
        assert!(admit_at(&limiter, two_per_second, 1000));
        assert!(admit_at(&limiter, two_per_second, 1000));

        assert!(!admit_at(&limiter, one_and_a_quarter_per_second, 1000));
        assert!(!admit_at(
            &limiter,
            one_and_a_quarter_per_second,
            1000 + TIME_PER_SECOND - 1
        ));
        assert!(admit_at(
            &limiter,
            one_and_a_quarter_per_second,
            1000 + TIME_PER_SECOND
        ));
    }

    #[cfg_attr(miri, ignore = "pure atomic admission algorithm; no unsafe in path")]
    #[test]
    fn a_delayed_call_at_an_unchanged_rate_keeps_the_deadline_of_a_later_admission() {
        let limiter = LocalLimiter::default();
        let once_per_second = rate_admission(1.0).unwrap();
        assert!(admit_at(&limiter, once_per_second, 2 * TIME_PER_SECOND));

        assert!(!admit_at(&limiter, once_per_second, TIME_PER_SECOND));
        assert!(!admit_at(
            &limiter,
            once_per_second,
            3 * TIME_PER_SECOND - 1
        ));
        assert!(admit_at(&limiter, once_per_second, 3 * TIME_PER_SECOND));
    }

    #[cfg_attr(miri, ignore = "pure atomic admission algorithm; no unsafe in path")]
    #[test]
    fn an_interval_call_with_a_shorter_interval_keeps_the_deadline_of_a_longer_one() {
        let limiter = LocalLimiter::default();
        let once_per_hour = interval_admission(3600 * TIME_PER_SECOND, 1).unwrap();
        let once_per_minute = interval_admission(60 * TIME_PER_SECOND, 1).unwrap();
        assert!(admit_at(&limiter, once_per_hour, 1000));

        assert!(!admit_at(&limiter, once_per_minute, 1000 + TIME_PER_SECOND));
        assert!(!admit_at(
            &limiter,
            once_per_minute,
            1000 + 3600 * TIME_PER_SECOND - 1
        ));
        assert!(admit_at(
            &limiter,
            once_per_minute,
            1000 + 3600 * TIME_PER_SECOND
        ));
    }

    #[cfg_attr(miri, ignore = "pure atomic admission algorithm; no unsafe in path")]
    #[test]
    fn a_call_admits_nothing_without_a_clock_reading_or_a_representable_deadline() {
        let limiter = LocalLimiter::default();
        let once_per_second = rate_admission(1.0).unwrap();

        assert!(!limiter.admit(once_per_second, || None));
        assert!(!admit_at(&limiter, once_per_second, u64::MAX));
        assert!(admit_at(&limiter, once_per_second, 1000));
    }

    #[cfg_attr(miri, ignore = "pure atomic admission algorithm; no unsafe in path")]
    #[test]
    fn a_raised_rate_keeps_an_admission_made_between_a_callers_clock_reading_and_its_update() {
        let limiter = LocalLimiter::default();
        let once_per_thousand_seconds = rate_admission(0.001).unwrap();
        let two_and_a_half_per_second = rate_admission(2.5).unwrap();
        assert!(admit_at(&limiter, once_per_thousand_seconds, 1000));
        let first_reading = 1000 + 1000 * TIME_PER_SECOND;
        let concurrent_admissions_time = first_reading + 100_000_000;

        let mut clock_readings = 0;
        let admitted = limiter.admit(two_and_a_half_per_second, || {
            clock_readings += 1;
            if clock_readings > 1 {
                return Some(concurrent_admissions_time);
            }
            assert!(admit_at(
                &limiter,
                two_and_a_half_per_second,
                concurrent_admissions_time
            ));
            assert!(admit_at(
                &limiter,
                two_and_a_half_per_second,
                concurrent_admissions_time
            ));
            Some(first_reading)
        });

        assert!(!admitted);
        assert!(!admit_at(
            &limiter,
            two_and_a_half_per_second,
            concurrent_admissions_time + 400_000_000 - 1
        ));
        assert!(admit_at(
            &limiter,
            two_and_a_half_per_second,
            concurrent_admissions_time + 400_000_000
        ));
    }
}
