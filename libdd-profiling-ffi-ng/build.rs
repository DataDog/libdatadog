// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Tells dependents where the C header is, through the `links` metadata.

fn main() {
    let manifest = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    println!("cargo::metadata=include={manifest}/include");
    println!("cargo::rerun-if-changed=include/datadog/profiling_ng.h");
}
