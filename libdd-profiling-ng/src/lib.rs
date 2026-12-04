// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Continuous profiling library supporting pprof and OTLP formats.

#![no_std]

pub mod link;

#[cfg(test)]
extern crate std;
