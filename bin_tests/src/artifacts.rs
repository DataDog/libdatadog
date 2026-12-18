// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Shared artifact definitions for bin_tests.
//!
//! This module contains all artifact configurations used by tests and the prebuild binary.

use crate::{ArtifactType, ArtifactsBuild, BuildProfile};

/// Creates an ArtifactsBuild for the crashtracker receiver binary.
pub fn crashtracker_receiver(profile: BuildProfile) -> ArtifactsBuild {
    ArtifactsBuild {
        name: "test_crashtracker_receiver".to_owned(),
        build_profile: profile,
        artifact_type: ArtifactType::Bin,
        ..Default::default()
    }
}

/// Creates an ArtifactsBuild for the crashtracker_bin_test binary.
pub fn crashtracker_bin_test(profile: BuildProfile) -> ArtifactsBuild {
    ArtifactsBuild {
        name: "crashtracker_bin_test".to_owned(),
        build_profile: profile,
        artifact_type: ArtifactType::Bin,
        ..Default::default()
    }
}

/// Creates an ArtifactsBuild for the crashing_test_app binary.
pub fn crashing_app(profile: BuildProfile) -> ArtifactsBuild {
    ArtifactsBuild {
        name: "crashing_test_app".to_owned(),
        build_profile: profile,
        artifact_type: ArtifactType::Bin,
        ..Default::default()
    }
}

/// Creates an ArtifactsBuild for the Unix socket receiver binary (sidecar-style).
pub fn crashtracker_unix_socket_receiver(profile: BuildProfile) -> ArtifactsBuild {
    ArtifactsBuild {
        name: "crashtracker_unix_socket_receiver".to_owned(),
        build_profile: profile,
        artifact_type: ArtifactType::Bin,
        ..Default::default()
    }
}

/// Creates an ArtifactsBuild for the test_the_tests binary.
pub fn test_the_tests(profile: BuildProfile) -> ArtifactsBuild {
    ArtifactsBuild {
        name: "test_the_tests".to_owned(),
        build_profile: profile,
        artifact_type: ArtifactType::Bin,
        ..Default::default()
    }
}

/// Creates an ArtifactsBuild for the libdd-profiling-ffi CDylib.
pub fn profiling_ffi(profile: BuildProfile) -> ArtifactsBuild {
    ArtifactsBuild {
        name: "libdd-profiling-ffi".to_owned(),
        lib_name_override: Some("datadog_profiling_ffi".to_owned()),
        build_profile: profile,
        artifact_type: ArtifactType::CDylib,
    }
}

/// Standard artifacts used in most crash tracking tests.
pub struct StandardArtifacts {
    pub crashtracker_bin: ArtifactsBuild,
    pub crashtracker_receiver: ArtifactsBuild,
}

impl StandardArtifacts {
    pub fn new(profile: BuildProfile) -> Self {
        Self {
            crashtracker_bin: crashtracker_bin_test(profile),
            crashtracker_receiver: crashtracker_receiver(profile),
        }
    }

    pub fn as_slice(&self) -> Vec<&ArtifactsBuild> {
        vec![&self.crashtracker_bin, &self.crashtracker_receiver]
    }
}

/// Returns all artifacts that should be pre-built for bin_tests.
///
/// Every entry is built on every wave and every platform, so this list must
/// stay limited to the artifacts tests actually fetch: `fetch_built_artifacts`
/// fails loudly when an entry is missing, but nothing notices an unused one —
/// an entry here with no fetcher is pure CI time.
pub fn all_prebuild_artifacts() -> Vec<ArtifactsBuild> {
    let mut artifacts = Vec::new();

    // Standard artifacts for both Debug and Release profiles
    for profile in [BuildProfile::Debug, BuildProfile::Release] {
        artifacts.push(crashtracker_bin_test(profile));
        artifacts.push(crashtracker_receiver(profile));
    }

    // The sidecar tests only fetch the Release socket receiver.
    artifacts.push(crashtracker_unix_socket_receiver(BuildProfile::Release));

    // The callstack test fetches the Debug crashing app; the panic hook test
    // fetches the PanicAbort one (below). No test fetches a Release build.
    artifacts.push(crashing_app(BuildProfile::Debug));

    // Fetched by the unix-only tests/test_the_tests.rs. Only Debug is
    // prebuilt: the Release variants are fetched solely by the `#[ignore]`d
    // test_the_tests_release, which fails loudly if opted in without them.
    artifacts.push(profiling_ffi(BuildProfile::Debug));
    artifacts.push(test_the_tests(BuildProfile::Debug));

    // Panic abort variants (used by panic hook tests)
    artifacts.push(crashtracker_bin_test(BuildProfile::PanicAbort));
    artifacts.push(crashing_app(BuildProfile::PanicAbort));

    artifacts
}
