// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

mod attributes;
mod configuration;
mod error;
mod eval;
#[cfg(feature = "protobuf")]
mod protobuf;
mod sharder;
mod str;
mod timestamp;
mod ufc;

#[cfg(feature = "protobuf")]
pub use protobuf::ProtobufConfigurationError;

pub use attributes::Attribute;
pub use configuration::Configuration;
pub use error::{EvaluationError, EvaluationErrorSource};
pub use eval::{
    EvaluationContext, EvaluationOptions, EvaluationRecord, EvaluationResult,
    ExperimentationOptOutMode, get_assignment,
};
pub use str::Str;
pub use timestamp::{Timestamp, now};
pub use ufc::{
    Assignment, AssignmentReason, AssignmentValue, Feature, FeatureValue, UniversalFlagConfig,
};

pub use crate::{ExpectedFlagType, FlagType};
