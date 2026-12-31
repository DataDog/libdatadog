// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Tells dependents where the C header is, and which encoders and compressors
//! are built in, through the `links` metadata.

fn main() {
    let manifest = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    println!("cargo::metadata=include={manifest}/include");
    println!("cargo::rerun-if-changed=include/datadog/profiling_ng.h");
    for feature in ["pprof", "otel", "gzip", "zstd"] {
        let enabled =
            std::env::var_os(format!("CARGO_FEATURE_{}", feature.to_uppercase())).is_some();
        println!("cargo::metadata={feature}={}", u8::from(enabled));
    }
}
