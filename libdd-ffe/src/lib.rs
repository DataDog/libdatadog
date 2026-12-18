// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

mod flag_type;
mod privacy;

#[cfg(feature = "remote-config")]
mod remote_config;
pub mod rules_based;
#[cfg(any(
    feature = "exposure-events",
    feature = "evaluation-metrics",
    feature = "flagevaluation-evp"
))]
pub mod telemetry;

pub use flag_type::{ExpectedFlagType, FlagType};

#[cfg(feature = "cdn")]
pub mod cdn;

#[cfg(all(
    test,
    any(
        feature = "cdn",
        feature = "exposure-events",
        feature = "flagevaluation-evp"
    )
))]
mod test_logging;
