// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! This module holds constants/structures that are shared between the collector and receiver

pub(crate) mod configuration;

#[cfg(not(feature = "benchmarking"))]
pub(crate) mod constants;

#[cfg(feature = "benchmarking")]
pub mod constants;

#[cfg(all(target_os = "linux", any(feature = "collector", feature = "receiver")))]
pub(crate) const CRASHING_THREAD_STACK_SUFFIX: &str = " crashing-thread";

/// The flattened empty stack is the legacy primary stack. Older receivers ignore the update.
#[cfg(all(target_os = "linux", any(feature = "collector", feature = "receiver")))]
#[derive(serde::Deserialize, serde::Serialize)]
pub(crate) struct CrashingThreadStackUpdate {
    #[serde(flatten)]
    pub(crate) primary: crate::StackTrace,
    pub(crate) crashing_thread_stack: crate::StackTrace,
}
