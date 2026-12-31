// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#![cfg_attr(not(test), deny(clippy::panic))]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::expect_used))]
#![cfg_attr(not(test), deny(clippy::todo))]
#![cfg_attr(not(test), deny(clippy::unimplemented))]
// The async call chain (entry → sidecar_server → sidecar_interface → flush →
// ...) is deep enough that nightly rustc's trait solver trips its recursion
// depth lint (`recursion_depth_exceeding_limit`, rust-lang/rust#159228) at the
// default limit of 128 when evaluating Send for the spawned coroutines.
#![recursion_limit = "256"]

pub mod agent_remote_config;
#[cfg(unix)]
pub mod appsec;
pub mod auth;
pub mod config;
#[cfg(unix)]
pub mod crashtracker;
mod dump;
mod endpoint_version;
pub mod entry;
mod fd_limits;
#[cfg(feature = "tracing")]
pub mod log;
mod self_telemetry;
pub mod setup;
mod shm_path;
pub mod shm_remote_config;
#[cfg(all(test, target_os = "linux"))]
mod test_util;
pub mod tracer;
mod watchdog;

pub use entry::*;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;

pub mod service;
mod tokio_util;
#[cfg(windows)]
pub mod windows;

#[cfg(windows)]
pub use self::windows::{
    ddog_daemon_entry_point, ddog_setup_crashtracking, primary_sidecar_identifier,
    setup_daemon_process, shm_namespace,
};

macro_rules! sidecar_version {
    () => {
        datadog_sidecar_macros::env_or_default!("SIDECAR_VERSION", env!("CARGO_PKG_VERSION"))
    };
}
pub(crate) use sidecar_version;

/// The version that the names of the sidecar's IPC endpoints carry.
///
/// A client reuses a running sidecar only if both have the same endpoint version. Builds can
/// share a sidecar version, so the endpoint version adds the slot layout version of the probe
/// limiter arena, whose slots clients open at the indices that the sidecar publishes.
macro_rules! sidecar_endpoint_version {
    () => {
        concat!(
            crate::sidecar_version!(),
            "+pl",
            crate::tracer::probe_limiter_layout_version!()
        )
    };
}
pub(crate) use sidecar_endpoint_version;
