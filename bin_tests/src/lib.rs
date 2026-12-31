// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

pub mod artifacts;
pub mod child_guard;
pub mod http;
pub mod modes;
pub mod test_runner;
pub mod test_types;
pub mod validation;

use std::{collections::HashMap, env, path::PathBuf, process};

use once_cell::sync::OnceCell;

/// Returns the base target directory (e.g., `/path/to/target`).
/// This is cached for the lifetime of the process.
fn get_base_target_dir() -> &'static PathBuf {
    static BASE_TARGET_DIR: OnceCell<PathBuf> = OnceCell::new();
    BASE_TARGET_DIR.get_or_init(|| {
        // If the CARGO_TARGET_DIR env var is set, use that.
        if let Ok(env_target_dir) = env::var("CARGO_TARGET_DIR") {
            return PathBuf::from(env_target_dir);
        }

        // Otherwise, find the target directory by walking up from the current binary.
        let test_bin_location = PathBuf::from(env::args().next().unwrap());
        let mut location_components = test_bin_location.components().rev().peekable();
        while let Some(c) = location_components.peek() {
            if c.as_os_str() == "target" {
                break;
            }
            location_components.next();
        }
        location_components.rev().collect::<PathBuf>()
    })
}

/// Computes the path where the artifact will be located after building.
pub fn compute_artifact_path(c: &ArtifactsBuild) -> anyhow::Result<PathBuf> {
    let mut artifact_path = get_base_target_dir().clone();

    // Each profile writes to its own `target/` subdirectory. The `PanicAbort`
    // profile is a custom Cargo profile, so it lives directly under
    // `target/panic-abort/` rather than under `debug`/`release`.
    artifact_path.push(match c.build_profile {
        BuildProfile::Debug => "debug",
        BuildProfile::Release => "release",
        BuildProfile::PanicAbort => "panic-abort",
    });

    artifact_path.push(artifact_file_name(c));
    Ok(artifact_path)
}

/// File name cargo gives the artifact. Artifacts are always built for the
/// platform the tests run on (`cargo_build_batch` never passes `--target`), so
/// the naming follows the compile-time target of this crate: e.g. `.exe` for
/// Windows binaries, `lib*.so` / `lib*.dylib` / `*.dll` for cdylibs.
fn artifact_file_name(c: &ArtifactsBuild) -> String {
    match c.artifact_type {
        ArtifactType::ExecutablePackage | ArtifactType::Bin => {
            format!("{}{}", c.name, env::consts::EXE_SUFFIX)
        }
        ArtifactType::CDylib => {
            let lib_name = match c.lib_name_override.as_deref() {
                Some(name) => name.to_owned(),
                None => c.name.replace('-', "_"),
            };
            format!(
                "{}{}{}",
                env::consts::DLL_PREFIX,
                lib_name,
                env::consts::DLL_SUFFIX
            )
        }
    }
}

/// This crate implements an abstraction over compilation with cargo with the purpose
/// of testing full binaries or dynamic libraries, instead of just rust static libraries.
///
/// Artifacts are built upfront by the prebuild step via [`rebuild_artifacts`], which
/// invokes `cargo build` and lets cargo handle staleness. Tests then use
/// [`fetch_built_artifacts`] to look up the prebuilt paths, failing if any are missing
/// (indicating the prebuild script needs to be updated).
///
/// It is assumed that functions in this crate are invoked in the context of a cargo #[test]
/// item, or a `cargo run` command to be able to locate artifacts built by cargo from the position
/// of the current binary.

#[derive(Debug, Default, PartialEq, Eq, Hash, Clone, Copy)]
pub enum ArtifactType {
    #[default]
    ExecutablePackage,
    CDylib,
    Bin,
}

#[derive(Debug, Default, PartialEq, Eq, Hash, Clone, Copy)]
pub enum BuildProfile {
    #[default]
    Debug,
    Release,
    /// Debug opt-level built with `panic = "abort"` (via the dedicated
    /// `panic-abort` Cargo profile). Used by crash-handler tests that must
    /// exercise the abort path. Making this a `BuildProfile` variant — rather than
    /// a separate flag — keeps illegal combinations (e.g. release + panic=abort)
    /// unrepresentable.
    PanicAbort,
}

#[derive(Debug, Default, PartialEq, Eq, Hash, Clone)]
pub struct ArtifactsBuild {
    pub name: String,
    pub lib_name_override: Option<String>,
    pub artifact_type: ArtifactType,
    pub build_profile: BuildProfile,
}

/// Runs a single `cargo build` that builds every artifact in `crates` under
/// `profile`. All artifacts must share the same target-selector kind (`--bin`
/// vs `-p`); see [`rebuild_artifacts`] for why the two kinds are not mixed.
fn cargo_build_batch(profile: BuildProfile, crates: &[&ArtifactsBuild]) -> anyhow::Result<()> {
    if crates.is_empty() {
        return Ok(());
    }

    let mut build_cmd = process::Command::new(env!("CARGO"));
    build_cmd.arg("build");

    match profile {
        BuildProfile::Debug => {}
        BuildProfile::Release => {
            build_cmd.arg("--release");
        }
        BuildProfile::PanicAbort => {
            // Build with the dedicated `panic-abort` Cargo profile (defined in the
            // workspace root Cargo.toml with `panic = "abort"`), so artifacts land
            // in `target/panic-abort/` under the standard target layout and
            // Swatinem/rust-cache manages and cleans them like any other profile.
            build_cmd.arg("--profile").arg("panic-abort");

            // `-C force-unwind-tables=yes` has no profile equivalent, so it stays a
            // scoped RUSTFLAG applied only to this build invocation. `panic=abort`
            // strips the `.eh_frame` unwind tables that the aarch64 backtrace
            // unwinder relies on; without them `RUST_BACKTRACE` can loop forever on
            // certain binary layouts (rust-lang/rust#123733), hanging the test until
            // the runner OOMs. Keep until #123733 (fix: rust-lang/rust#143613) ships
            // in a stable toolchain.
            let existing_rustflags = std::env::var("RUSTFLAGS").unwrap_or_default();
            let new_rustflags = if existing_rustflags.is_empty() {
                "-C force-unwind-tables=yes".to_string()
            } else {
                format!("{} -C force-unwind-tables=yes", existing_rustflags)
            };
            build_cmd.env("RUSTFLAGS", new_rustflags);
        }
    }

    for &c in crates {
        match c.artifact_type {
            ArtifactType::ExecutablePackage | ArtifactType::CDylib => build_cmd.arg("-p"),
            ArtifactType::Bin => build_cmd.arg("--bin"),
        };
        build_cmd.arg(&c.name);
    }

    // Stream the batch's output instead of capturing it: the per-batch
    // `Compiling`/`Finished` lines are the only visibility into where
    // prebuild time goes once it runs inside a nextest setup script.
    let status = build_cmd.status()?;
    if !status.success() {
        anyhow::bail!("Cargo build failed: {status}");
    }

    Ok(())
}

/// Returns the paths of prebuilt artifacts, failing if any are missing.
/// Tests should use this: if an artifact doesn't exist, it means the prebuild
/// script needs to be updated rather than silently building inline (which would
/// slow down CI).
pub fn fetch_built_artifacts<'b>(
    crates: &[&'b ArtifactsBuild],
) -> anyhow::Result<HashMap<&'b ArtifactsBuild, PathBuf>> {
    let mut res = HashMap::new();
    for &c in crates {
        let artifact_path = compute_artifact_path(c)?;
        anyhow::ensure!(
            artifact_path.exists(),
            "Prebuilt artifact not found at {path}. \
             Add this artifact to `artifacts::all_prebuild_artifacts()` \
             and re-run the prebuild step.",
            path = artifact_path.display(),
        );
        res.insert(c, artifact_path);
    }
    Ok(res)
}

/// Builds all requested artifacts, batching them into one `cargo build` per
/// profile so cargo compiles each profile's shared dependency graph once rather
/// than once per artifact, and lets cargo's own dependency tracking decide what
/// needs recompiling.
pub fn rebuild_artifacts<'b>(
    crates: &[&'b ArtifactsBuild],
) -> anyhow::Result<HashMap<&'b ArtifactsBuild, PathBuf>> {
    for profile in [
        BuildProfile::Debug,
        BuildProfile::Release,
        BuildProfile::PanicAbort,
    ] {
        // cargo scopes `--bin`/`--lib` target selectors to the packages named by
        // `-p` when both appear in one invocation, so bin and package artifacts
        // are built in separate invocations to keep each selector workspace-wide.
        let (bins, packages): (Vec<_>, Vec<_>) = crates
            .iter()
            .copied()
            .filter(|c| c.build_profile == profile)
            .partition(|c| c.artifact_type == ArtifactType::Bin);
        cargo_build_batch(profile, &bins)?;
        cargo_build_batch(profile, &packages)?;
    }

    crates
        .iter()
        .map(|&c| Ok((c, compute_artifact_path(c)?)))
        .collect()
}

#[macro_export]
macro_rules! timeit {
    ($op_name:literal, $op:block) => {{
        let start = std::time::Instant::now();
        let res = $op;
        let delta = start.elapsed();
        println!(
            concat!($op_name, " took {} ms"),
            delta.as_secs_f64() * 1000.0
        );
        res
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg_attr(miri, ignore = "pure string formatting")]
    #[test]
    fn artifact_file_name_bin_uses_host_exe_suffix() {
        let bin = ArtifactsBuild {
            name: "crashtracker_bin_test".to_owned(),
            artifact_type: ArtifactType::Bin,
            ..Default::default()
        };
        let expected = if cfg!(windows) {
            "crashtracker_bin_test.exe"
        } else {
            "crashtracker_bin_test"
        };
        assert_eq!(artifact_file_name(&bin), expected);
    }

    #[cfg_attr(miri, ignore = "pure string formatting")]
    #[test]
    fn artifact_file_name_cdylib_uses_host_library_naming() {
        let cdylib = ArtifactsBuild {
            name: "libdd-profiling-ffi".to_owned(),
            lib_name_override: Some("datadog_profiling_ffi".to_owned()),
            artifact_type: ArtifactType::CDylib,
            ..Default::default()
        };
        let no_override = ArtifactsBuild {
            name: "my-crate".to_owned(),
            artifact_type: ArtifactType::CDylib,
            ..Default::default()
        };
        let (with_override, without_override) = if cfg!(target_os = "macos") {
            ("libdatadog_profiling_ffi.dylib", "libmy_crate.dylib")
        } else if cfg!(windows) {
            ("datadog_profiling_ffi.dll", "my_crate.dll")
        } else {
            ("libdatadog_profiling_ffi.so", "libmy_crate.so")
        };
        assert_eq!(artifact_file_name(&cdylib), with_override);
        assert_eq!(artifact_file_name(&no_override), without_override);
    }
}
