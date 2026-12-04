// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Clock capability trait.
//!
//! Abstracts reading a monotonic clock so that native code can use
//! `std::time::Instant` while a wasm implementation can delegate to a host
//! clock (`performance.now()`, `Date.now()`).
//!
//! The [`Instant`] type is capability-owned rather than
//! `std::time::Instant` because the standard-library type has no stable
//! constructor: a wasm implementation reading a nanosecond count from the
//! host could not fabricate one. Values are opaque nanoseconds over a
//! platform-chosen epoch; only differences between values are meaningful.

use std::time::Duration;

use crate::maybe_send::{MaybeSend, MaybeSync};

/// A point in time on a platform-monotonic clock.
///
/// Values originate from [`ClockCapability::now`]. Only the duration between
/// two values is meaningful; the raw count is not comparable across
/// capability implementations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Instant {
    /// Nanoseconds elapsed since the platform's arbitrary epoch.
    nanos: u64,
}

impl Instant {
    /// Construct an [`Instant`] from a raw nanosecond count over the
    /// platform epoch.
    ///
    /// Intended for capability implementations; values constructed from
    /// different clock sources are not comparable.
    pub fn from_nanos(nanos: u64) -> Self {
        Self { nanos }
    }

    /// The raw nanosecond count over the platform epoch.
    pub fn as_nanos(&self) -> u64 {
        self.nanos
    }

    /// The duration elapsed from `earlier` to `self`.
    ///
    /// Saturates at zero if `earlier` is later than `self` (defensive;
    /// monotonic clocks should not produce out-of-order values).
    pub fn duration_since(&self, earlier: Instant) -> Duration {
        Duration::from_nanos(self.nanos.saturating_sub(earlier.nanos))
    }
}

/// Capability for reading a monotonic clock.
///
/// Native implementations back this with `std::time::Instant`; wasm
/// implementations typically delegate to `performance.now()` or `Date.now()`.
pub trait ClockCapability: Clone + MaybeSend + MaybeSync + std::fmt::Debug {
    /// Construct a new clock.
    ///
    /// Stateless implementations return a unit struct; stateful
    /// implementations (mock clocks, virtual time sources, etc.) should return
    /// a sensible default.
    fn new() -> Self;

    /// Read the current monotonic timestamp.
    fn now(&self) -> Instant;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instant_roundtrips_raw_nanos() {
        let t = Instant::from_nanos(1234);
        assert_eq!(t.as_nanos(), 1234);
    }

    #[test]
    fn duration_since_orders_correctly() {
        let earlier = Instant::from_nanos(1_000);
        let later = Instant::from_nanos(1_000_000);
        assert_eq!(later.duration_since(earlier), Duration::from_nanos(999_000));
        assert_eq!(earlier.duration_since(later), Duration::ZERO);
    }

    #[test]
    fn instants_are_ordered() {
        let earlier = Instant::from_nanos(1);
        let later = Instant::from_nanos(2);
        assert!(earlier < later);
    }
}
