// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#![deny(clippy::panic)]
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]

//! Runtime-independent APM data-pipeline operations.
//!
//! Enable `stats-obfuscation` to use the agentless v0.4 stats exporter.

mod agentless;
mod peer_tags;

pub use agentless::{
    AgentlessError, AgentlessTraceConfig, DEFAULT_AGENTLESS_TIMEOUT, send_agentless_traces,
    send_agentless_traces_v1, send_agentless_traces_with_observer,
    send_agentless_traces_with_observer_v1,
};
#[cfg(feature = "stats-obfuscation")]
pub use agentless::{
    AgentlessStatsConfig, AgentlessV04Error, AgentlessV04Exporter, agentless_stats_version,
};
pub use libdd_trace_utils::tracer_metadata::TracerMetadata;
pub use peer_tags::merged_default_peer_tags;
