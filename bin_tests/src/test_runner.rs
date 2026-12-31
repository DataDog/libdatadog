// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Generic test runner infrastructure for crash tracking tests.
//! This module provides a configurable test runner that eliminates code duplication
//! across different test scenarios.

use crate::{
    ArtifactsBuild, BuildProfile,
    artifacts::StandardArtifacts,
    fetch_built_artifacts,
    test_types::{CrashType, TestMode},
    validation::{read_and_parse_crash_payload, validate_std_outputs},
};
use anyhow::{Context, Result};
use serde_json::Value;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process,
};

/// Type alias for validator functions used in test runners.
/// A validator takes a crash payload and test fixtures, returning a Result.
pub type ValidatorFn = Box<dyn Fn(&Value, &TestFixtures) -> Result<()>>;

/// Configuration for a crash tracking test.
#[derive(Debug, Clone)]
pub struct CrashTestConfig<'a> {
    /// Build profile for the test binaries
    pub profile: BuildProfile,
    /// Test mode (behavior)
    pub mode: TestMode,
    /// Type of crash to trigger
    pub crash_type: CrashType,
    /// Additional environment variables to set
    pub env_vars: Vec<(&'a str, &'a str)>,
}

impl<'a> CrashTestConfig<'a> {
    /// Creates a new test configuration with the given profile, mode, and crash type.
    pub fn new(profile: BuildProfile, mode: TestMode, crash_type: CrashType) -> Self {
        Self {
            profile,
            mode,
            crash_type,
            env_vars: vec![],
        }
    }

    /// Creates a test configuration from string arguments (for backward compatibility).
    pub fn from_strings(
        profile: BuildProfile,
        mode: &str,
        crash_type: &str,
    ) -> Result<Self, String> {
        let mode = mode.parse::<TestMode>()?;
        let crash_type = crash_type.parse::<CrashType>()?;
        Ok(Self::new(profile, mode, crash_type))
    }

    /// Adds an environment variable to the test configuration.
    pub fn with_env(mut self, key: &'a str, value: &'a str) -> Self {
        self.env_vars.push((key, value));
        self
    }
}

/// Result of setting up test fixtures.
pub struct TestFixtures {
    pub crash_profile_path: PathBuf,
    pub crash_telemetry_path: PathBuf,
    pub output_dir: PathBuf,
    #[allow(dead_code)]
    tmpdir: tempfile::TempDir,
}

impl TestFixtures {
    pub fn new() -> Result<Self> {
        let tmpdir = tempfile::TempDir::new().context("Failed to create temporary directory")?;
        let dirpath = tmpdir.path();

        Ok(Self {
            crash_profile_path: extend_path(dirpath, "crash"),
            crash_telemetry_path: extend_path(dirpath, "crash.telemetry"),
            output_dir: dirpath.to_path_buf(),
            tmpdir,
        })
    }
}

fn extend_path(dir: &Path, file: &str) -> PathBuf {
    let mut path = dir.to_path_buf();
    path.push(file);
    path
}

/// Generic crash test runner that handles common test logic.
///
/// This function:
/// 1. Sets up test fixtures and builds artifacts
/// 2. Spawns the test process with appropriate arguments
/// 3. Waits for the process to complete
/// 4. Validates standard outputs and crash payload
/// 5. Calls the provided validator for custom validation
///
/// # Arguments
/// * `config` - Test configuration
/// * `artifacts_map` - Map of artifacts to their paths
/// * `artifacts` - The standard artifacts to use
/// * `validator` - Custom validation function for the crash payload
pub fn run_crash_test_with_artifacts<F>(
    config: &CrashTestConfig,
    artifacts_map: &HashMap<&ArtifactsBuild, PathBuf>,
    artifacts: &StandardArtifacts,
    validator: F,
) -> Result<()>
where
    F: FnOnce(&Value, &TestFixtures) -> Result<()>,
{
    let fixtures = TestFixtures::new()?;

    let mut cmd = process::Command::new(&artifacts_map[&artifacts.crashtracker_bin]);
    cmd.arg(format!("file://{}", fixtures.crash_profile_path.display()))
        .arg(&artifacts_map[&artifacts.crashtracker_receiver])
        .arg(&fixtures.output_dir)
        .arg(config.mode.as_str())
        .arg(config.crash_type.as_str());

    for (key, val) in &config.env_vars {
        cmd.env(key, val);
    }

    let mut p = cmd.spawn().context("Failed to spawn test process")?;

    let exit_status = crate::timeit!("exit after signal", { p.wait()? });

    // Validate exit status
    assert_exit_status(exit_status, config.crash_type)?;

    // Validate standard outputs
    validate_std_outputs(&fixtures.output_dir)?;

    // Read and parse crash payload
    let crash_payload = read_and_parse_crash_payload(&fixtures.crash_profile_path)?;

    // Run custom validator
    validator(&crash_payload, &fixtures)?;

    Ok(())
}

/// Run a crash test with custom artifacts and command builder.
/// This is more flexible than `run_crash_test_with_artifacts` and allows for:
/// - Custom binary selection (e.g., crashing_test_app instead of crashtracker_bin_test)
/// - Custom command arguments
///
/// Note: This function always expects the test to crash (exit with non-success status).
/// All current uses of this function test crash scenarios, not successful exits.
///
/// # Example
/// ```no_run
/// use bin_tests::test_runner::run_custom_crash_test;
/// use bin_tests::{ArtifactType, ArtifactsBuild, BuildProfile, fetch_built_artifacts};
///
/// # fn main() -> anyhow::Result<()> {
/// let receiver = ArtifactsBuild {
///     name: "test_crashtracker_receiver".to_owned(),
///     build_profile: BuildProfile::Release,
///     artifact_type: ArtifactType::Bin,
///     ..Default::default()
/// };
///
/// let crashing_app = ArtifactsBuild {
///     name: "crashing_test_app".to_owned(),
///     build_profile: BuildProfile::Debug,
///     artifact_type: ArtifactType::Bin,
///     ..Default::default()
/// };
///
/// let artifacts_map = fetch_built_artifacts(&[&receiver, &crashing_app])?;
///
/// run_custom_crash_test(
///     &artifacts_map[&crashing_app],
///     |cmd, fixtures| {
///         cmd.arg(format!("file://{}", fixtures.crash_profile_path.display()))
///             .arg(&artifacts_map[&receiver])
///             .arg(&fixtures.output_dir);
///     },
///     |payload, _fixtures| {
///         // Custom validation
///         Ok(())
///     },
/// )?;
/// # Ok(())
/// # }
/// ```
pub fn run_custom_crash_test<CB, V>(
    binary_path: &std::path::Path,
    command_builder: CB,
    validator: V,
) -> Result<()>
where
    CB: FnOnce(&mut process::Command, &TestFixtures),
    V: FnOnce(&Value, &TestFixtures) -> Result<()>,
{
    let fixtures = TestFixtures::new()?;

    let mut cmd = process::Command::new(binary_path);
    command_builder(&mut cmd, &fixtures);

    let mut p = cmd.spawn().context("Failed to spawn test process")?;

    let exit_status = crate::timeit!("exit after signal", { p.wait()? });

    // Validate exit status - custom crash tests always expect failure
    anyhow::ensure!(
        !exit_status.success(),
        "Expected test to crash (non-success exit), but it succeeded with code: {:?}",
        exit_status.code()
    );

    // Validate standard outputs
    validate_std_outputs(&fixtures.output_dir)?;

    // Read and parse crash payload
    let crash_payload = read_and_parse_crash_payload(&fixtures.crash_profile_path)?;

    // Run custom validator
    validator(&crash_payload, &fixtures)?;

    Ok(())
}

/// Minimal runner for scenarios where the process may not emit a crash report
/// (preload allocation detector). It just runs the binary, waits, and returns its exit status
/// without validating it: the caller decides what a crash (or an abort) means for its scenario.
pub fn run_crash_no_op(config: &CrashTestConfig) -> Result<process::ExitStatus> {
    let artifacts = StandardArtifacts::new(config.profile);
    let artifacts_map = fetch_built_artifacts(&artifacts.as_slice())?;
    let fixtures = TestFixtures::new()?;

    let mut cmd = process::Command::new(&artifacts_map[&artifacts.crashtracker_bin]);
    cmd.arg(format!("file://{}", fixtures.crash_profile_path.display()))
        .arg(&artifacts_map[&artifacts.crashtracker_receiver])
        .arg(&fixtures.output_dir)
        .arg(config.mode.as_str())
        .arg(config.crash_type.as_str());

    for (key, val) in &config.env_vars {
        cmd.env(key, val);
    }

    let mut child = cmd.spawn().context("Failed to spawn test process")?;
    child.wait().context("Failed to wait for test process")
}

/// Validates the process exit status matches expectations for the crash type.
fn assert_exit_status(exit_status: process::ExitStatus, crash_type: CrashType) -> Result<()> {
    let expected_success = crash_type.expects_success();
    let actual_success = exit_status.success();

    anyhow::ensure!(
        expected_success == actual_success,
        "Exit status mismatch for {:?}: expected success={}, got success={} (exit code: {:?})",
        crash_type,
        expected_success,
        actual_success,
        exit_status.code()
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg_attr(miri, ignore = "no unsafe in path; pure config construction")]
    #[test]
    fn test_config_creation() {
        let config = CrashTestConfig::new(
            BuildProfile::Debug,
            TestMode::DoNothing,
            CrashType::NullDeref,
        );

        assert_eq!(config.profile, BuildProfile::Debug);
        assert_eq!(config.mode, TestMode::DoNothing);
        assert_eq!(config.crash_type, CrashType::NullDeref);
        assert!(config.env_vars.is_empty());
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure config construction")]
    #[test]
    fn test_config_with_env() {
        let config = CrashTestConfig::new(
            BuildProfile::Release,
            TestMode::DoNothing,
            CrashType::NullDeref,
        )
        .with_env("TEST_VAR", "test_value");

        assert_eq!(config.env_vars.len(), 1);
        assert_eq!(config.env_vars[0], ("TEST_VAR", "test_value"));
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure config construction")]
    #[test]
    fn test_config_from_strings() {
        let config =
            CrashTestConfig::from_strings(BuildProfile::Debug, "donothing", "null_deref").unwrap();

        assert_eq!(config.mode, TestMode::DoNothing);
        assert_eq!(config.crash_type, CrashType::NullDeref);
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure config construction")]
    #[test]
    fn test_config_from_invalid_strings() {
        let result =
            CrashTestConfig::from_strings(BuildProfile::Debug, "invalid_mode", "null_deref");

        assert!(result.is_err());
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure config construction")]
    #[test]
    fn test_crash_type_exit_status() {
        // These should expect failure
        assert!(!CrashType::NullDeref.expects_success());
        assert!(!CrashType::KillSigAbrt.expects_success());
        assert!(!CrashType::RaiseSigAbrt.expects_success());

        // These should expect success
        assert!(CrashType::KillSigBus.expects_success());
        assert!(CrashType::KillSigSegv.expects_success());
    }
}
