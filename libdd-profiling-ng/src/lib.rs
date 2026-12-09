// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Continuous profiling library supporting pprof and OTLP formats.

#![no_std]

// The `alloc` crate backs `collections::alloc::Global`. Unit tests use it to
// collect results, and std's test harness and panics.
#[cfg(any(test, feature = "alloc"))]
extern crate alloc as rust_alloc;
#[cfg(test)]
extern crate std;

pub mod collections;
pub mod link;
