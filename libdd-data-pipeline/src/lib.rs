// Copyright 2024-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0
#![cfg_attr(not(test), deny(clippy::panic))]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::expect_used))]
#![cfg_attr(not(test), deny(clippy::unreachable))]
#![cfg_attr(not(test), deny(clippy::todo))]
#![cfg_attr(not(test), deny(clippy::unimplemented))]

//! TraceExporter provides a minimum viable product (MVP) to send traces to agents. The aim of the
//! project at this state is to provide a basic API in order to test its viability and integration
//! in different languages.

pub mod agent_info;
pub(crate) mod agentless;
mod health_metrics;
pub(crate) mod otlp;
// `OtlpProtocol` (documented on the enum itself) is the only public symbol from the otherwise
// crate-internal `otlp` module; re-exported here so the FFI crate can name it.
pub use otlp::OtlpProtocol;
#[cfg(feature = "telemetry")]
pub(crate) mod telemetry;
#[cfg(not(target_arch = "wasm32"))]
pub mod trace_buffer;
#[allow(missing_docs)]
pub mod trace_exporter;

/// Helpers shared by this crate's tests.
#[cfg(test)]
pub(crate) mod test_utils;
