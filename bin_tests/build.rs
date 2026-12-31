// Copyright 2025-Present Datadog, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    // Printing any rerun-if-changed disables cargo's default "rerun on any package file change",
    // so list every input explicitly, on every target.
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=preload/preload.c");
    println!("cargo:rerun-if-changed=src/c/trigger_assert.c");

    // A build script is compiled for the host, so `#[cfg]` here would test the host; read the
    // target from cargo instead. The C compiler and archiver are still the host's `cc`/`ar`.
    let target_family = env::var("CARGO_CFG_TARGET_FAMILY").unwrap_or_default();
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if !target_family.split(',').any(|family| family == "unix") {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let src = PathBuf::from("preload/preload.c");
    let so_path = out_dir.join("libpreload_logger.so");

    let status = Command::new("cc")
        .args(["-std=gnu11", "-fPIC", "-shared", "-Wall", "-Wextra", "-o"])
        .arg(&so_path)
        .arg(&src)
        .status()
        .expect("failed to spawn cc");

    if !status.success() {
        panic!("compiling preload.c failed with status {status}");
    }

    // Make the built shared object path available at compile time for tests/tools.
    println!("cargo:rustc-env=PRELOAD_LOGGER_SO={}", so_path.display());

    // --- trigger_assert static library (Linux only) ---
    if target_os == "linux" {
        let assert_src = PathBuf::from("src/c/trigger_assert.c");
        let assert_obj = out_dir.join("trigger_assert.o");
        let assert_lib = out_dir.join("libtrigger_assert.a");

        let status = Command::new("cc")
            .args([
                "-std=c11", "-fPIC", "-UNDEBUG", "-Wall", "-Wextra", "-c", "-o",
            ])
            .arg(&assert_obj)
            .arg(&assert_src)
            .status()
            .expect("failed to compile trigger_assert.c");
        if !status.success() {
            panic!("compiling trigger_assert.c failed with status {status}");
        }

        let status = Command::new("ar")
            .args(["rcs"])
            .arg(&assert_lib)
            .arg(&assert_obj)
            .status()
            .expect("failed to run ar");
        if !status.success() {
            panic!("creating libtrigger_assert.a failed with status {status}");
        }

        println!("cargo:rustc-link-search=native={}", out_dir.display());
        println!("cargo:rustc-link-lib=static=trigger_assert");
    }
}
