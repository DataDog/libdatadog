// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Continuous profiling library supporting pprof and OTLP formats.

#![no_std]

// Unit tests use std's test harness and panics, and alloc to collect results.
#[cfg(test)]
extern crate alloc as rust_alloc;
#[cfg(test)]
extern crate std;

pub mod collections;
pub mod link;
