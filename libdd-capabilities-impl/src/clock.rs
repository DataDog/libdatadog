// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Native clock implementation backed by `std::time::Instant`.
//!
//! `std::time::Instant` exposes no raw count and cannot be fabricated, so a
//! process-wide baseline epoch is fixed on first use and timestamps are
//! reported as nanoseconds elapsed since that baseline. This preserves
//! monotonicity while keeping the capability-owned [`Instant`] type
//! constructible (unlike the standard-library type, which a wasm
//! implementation could not produce).

use std::sync::OnceLock;
use std::time::Instant as StdInstant;

use libdd_capabilities::clock::{ClockCapability, Instant};

#[derive(Clone, Copy, Debug)]
pub struct NativeClockCapability;

impl NativeClockCapability {
    /// The process-wide baseline all native timestamps are measured from.
    fn epoch() -> StdInstant {
        static EPOCH: OnceLock<StdInstant> = OnceLock::new();
        *EPOCH.get_or_init(StdInstant::now)
    }
}

impl Default for NativeClockCapability {
    fn default() -> Self {
        Self
    }
}

impl ClockCapability for NativeClockCapability {
    fn new() -> Self {
        Self
    }

    fn now(&self) -> Instant {
        let nanos = Self::epoch().elapsed().as_nanos();
        // u64 nanoseconds cover ~584 years; saturate rather than wrap.
        Instant::from_nanos(nanos.try_into().unwrap_or(u64::MAX))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn clock_is_monotonic() {
        let clock = NativeClockCapability::new();
        let a = clock.now();
        let b = clock.now();
        assert!(b >= a, "clock must not go backwards");
    }

    #[test]
    fn duration_between_timestamps_is_positive() {
        let clock = NativeClockCapability::new();
        let start = clock.now();
        // A busy-wait rather than a sleep: no runtime or timer is involved, so
        // this test holds outside any async context.
        while clock.now().duration_since(start) == Duration::ZERO {}
        let end = clock.now();
        assert!(end.duration_since(start) > Duration::ZERO);
    }
}
