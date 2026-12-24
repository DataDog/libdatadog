// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#![cfg_attr(not(test), deny(clippy::panic))]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::expect_used))]
#![cfg_attr(not(test), deny(clippy::todo))]
#![cfg_attr(not(test), deny(clippy::unimplemented))]

mod arc_handle;
mod exporter;
mod profile_error;
mod profile_status;
mod profiles;
mod string_storage;

pub use arc_handle::*;
pub use profile_error::*;
pub use profile_status::*;

#[cfg(all(feature = "symbolizer", not(target_os = "windows")))]
pub use symbolizer_ffi::*;

// re-export crashtracker ffi
#[cfg(feature = "crashtracker-ffi")]
pub use libdd_crashtracker_ffi::*;

// re-export telemetry ffi
#[cfg(feature = "ddtelemetry-ffi")]
pub use libdd_telemetry_ffi::*;

#[cfg(feature = "data-pipeline-ffi")]
#[allow(unused_imports)]
pub use libdd_data_pipeline_ffi::*;

// re-export ddsketch ffi
#[cfg(feature = "ddsketch-ffi")]
#[allow(unused_imports)]
pub use libdd_ddsketch_ffi::*;

// re-export library-config ffi
#[cfg(feature = "datadog-library-config-ffi")]
pub use libdd_library_config_ffi::*;

// re-export log ffi
#[cfg(feature = "datadog-log-ffi")]
pub use libdd_log_ffi::*;

// re-export ffe ffi
#[cfg(feature = "libdd-ffe-ffi")]
pub use libdd_ffe_ffi;

// re-export shared-runtime ffi (fork-lifecycle management)
#[cfg(feature = "shared-runtime")]
#[allow(unused_imports)]
pub use libdd_shared_runtime_ffi::*;

// re-export tracer metadata functions
#[cfg(feature = "ddtypes-ffi")]
pub use libdd_types_ffi::*;

// re-export otel-thread-ctx ffi
#[cfg(feature = "otel-thread-ctx-ffi")]
#[allow(unused_imports)]
pub use libdd_otel_thread_ctx_ffi::*;

// re-export http-client ffi
#[cfg(feature = "http-client-ffi")]
#[allow(unused_imports)]
pub use libdd_http_client_ffi::*;

// re-export remote-config ffi
#[cfg(feature = "remote-config-ffi")]
#[allow(unused_imports)]
pub use libdd_remote_config_ffi::*;

// re-export trace-semantics ffi
#[cfg(feature = "trace-semantics-ffi")]
pub use libdd_trace_semantics_ffi::*;
