// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Continuous profiling library supporting pprof and OTLP formats.

#![no_std]

#[cfg(target_os = "android")]
compile_error!("libdd-profiling-ng is not supported on Android");

// The `alloc` crate backs `collections::alloc::Global`. Unit tests use it to
// collect results, and std's test harness and panics.
#[cfg(any(test, feature = "alloc"))]
extern crate alloc as rust_alloc;
#[cfg(test)]
extern crate std;

pub mod collections;
#[cfg(any(test, feature = "alloc"))]
pub mod compress;
#[cfg(all(not(target_os = "android"), any(feature = "pprof", feature = "otel")))]
pub mod encode;
pub mod error;
pub mod link;
#[cfg(all(not(target_os = "android"), any(test, feature = "alloc")))]
pub mod profile;
#[cfg(all(not(target_os = "android"), any(feature = "pprof", feature = "otel")))]
pub mod request;
#[cfg(not(target_os = "android"))]
pub mod tables;

// Indices and counts are stored as `u32`; widening one to `usize` must never
// truncate.
const _: () = assert!(usize::BITS >= u32::BITS);

/// Widens a stored `u32` index or count to `usize`. Lossless: the assertion
/// above rules out targets where `usize` is narrower than `u32`.
#[inline]
pub(crate) const fn usize_from(index: u32) -> usize {
    index as usize
}
