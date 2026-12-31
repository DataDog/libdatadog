// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use std::{collections::HashMap, sync::Arc};

use serde::Deserialize;

use crate::rules_based::{Str, Timestamp, error::EvaluationError, sharder::PreSaltedSharder};

use super::{
    AllocationWire, AssignmentValue, Environment, EnvironmentWire, Feature, FlagWire, RuleWire,
    ShardRange, ShardWire, SplitWire, TryParse, UniversalFlagConfigWire, VariationType,
    models::RegexCache,
};

#[derive(Debug)]
pub struct UniversalFlagConfig {
    /// Original JSON the configuration was compiled from.
    pub(crate) wire_json: Vec<u8>,
    pub(crate) compiled: CompiledFlagsConfig,
}

#[derive(Debug, Deserialize)]
#[serde(from = "UniversalFlagConfigWire")]
pub(crate) struct CompiledFlagsConfig {
    // Preserve absence versus explicit null and defer validation until a dependency is reached.
    pub max_dependency_depth: Option<serde_json::Value>,
    /// When configuration was last updated.
    pub created_at: Timestamp,
    /// Environment this configuration belongs to.
    pub environment: Environment,
    /// Stable environment identifier supplied by current configurations.
    pub environment_id: Option<Str>,
    /// Opt-in boolean for emitting full flag evaluation data from SDKs to Datadog. Flag evaluation
    /// data may contain PII; defaults to `false` for privacy.
    pub observe_full_evaluation_data: bool,
    /// Flags configuration.
    ///
    /// For flags that failed to parse or are disabled, we store the evaluation failure directly.
    pub flags: HashMap<Str, Result<Flag, EvaluationError>>,
}

#[derive(Debug)]
pub(crate) struct Flag {
    pub has_dependencies: bool,
    pub variation_type: VariationType,
    pub allocations: Box<[Allocation]>,
    // Activation errors apply only when an opted-out subject uses future mode.
    pub has_invalid_activation: bool,
}

#[derive(Debug)]
pub(crate) struct Allocation {
    pub end_at_exclusive: bool,
    pub key: Str,
    pub start_at: Option<Timestamp>,
    pub end_at: Option<Timestamp>,
    pub randomization_activated_at: Option<Timestamp>,
    pub rules: Box<[RuleWire]>,
    pub splits: Box<[Split]>,
    pub do_log: bool,
}

#[derive(Debug)]
pub(crate) struct Split {
    pub reason: Option<super::AssignmentReason>,
    pub shards: Vec<Shard>,
    pub has_shards: bool,
    pub variation_key: Str,
    pub value: AssignmentValue,
    pub serial_id: Option<i32>,
    pub features: Option<Arc<[Feature]>>,
}

#[derive(Debug, Clone)]
pub(crate) struct Shard {
    pub sharder: PreSaltedSharder,
    pub ranges: Box<[ShardRange]>,
}

impl UniversalFlagConfig {
    pub fn from_json(json: Vec<u8>) -> Result<Self, serde_json::Error> {
        let config: CompiledFlagsConfig = serde_json::from_slice(&json)?;
        Ok(UniversalFlagConfig {
            wire_json: json,
            compiled: config,
        })
    }

    pub fn to_json(&self) -> &[u8] {
        &self.wire_json
    }
}

impl From<UniversalFlagConfigWire> for CompiledFlagsConfig {
    fn from(config: UniversalFlagConfigWire) -> Self {
        let EnvironmentWire {
            id: environment_id,
            name: environment_name,
        } = config.environment;
        let mut regexes = RegexCache::new();
        let flags = config
            .flags
            .into_iter()
            .map(|(key, flag)| {
                (
                    key,
                    Option::from(flag)
                        .ok_or(EvaluationError::FlagConfigurationInvalid)
                        .and_then(|flag| compile_flag(flag, &mut regexes))
                        .map_err(per_flag_config_error),
                )
            })
            .collect();

        CompiledFlagsConfig {
            max_dependency_depth: config
                .evaluator_params
                .and_then(|params| params.get("maxDependencyDepth").cloned()),
            created_at: config.created_at,
            environment: Environment {
                name: environment_name,
            },
            environment_id,
            observe_full_evaluation_data: config.observe_full_evaluation_data,
            flags,
        }
    }
}

fn per_flag_config_error(err: EvaluationError) -> EvaluationError {
    match err {
        EvaluationError::ConfigurationParseError => EvaluationError::FlagConfigurationInvalid,
        err => err,
    }
}

fn compile_flag(mut flag: FlagWire, regexes: &mut RegexCache) -> Result<Flag, EvaluationError> {
    // Conditions were previously compiled by serde before checking enabled or
    // variations. Preserve that error precedence while sharing regex compilation.
    let rules = flag
        .allocations
        .iter_mut()
        .map(|allocation| {
            allocation
                .rules
                .take()
                .unwrap_or_default()
                .into_vec()
                .into_iter()
                .map(|rule| rule.compile(regexes))
                .collect::<Result<Box<[_]>, _>>()
        })
        .collect::<Result<Vec<_>, _>>()?;
    if !flag.enabled {
        return Err(EvaluationError::FlagDisabled);
    }

    let variation_values = flag
        .variations
        .into_values()
        .map(|variation| {
            let assignment_value = AssignmentValue::from_wire(flag.variation_type, variation.value)
                .ok_or(EvaluationError::ConfigurationParseError)?;

            Ok((variation.key, assignment_value))
        })
        .collect::<Result<HashMap<_, _>, EvaluationError>>()?;

    let has_invalid_activation = flag.allocations.iter().any(|allocation| {
        matches!(
            allocation.randomization_activated_at,
            Some(TryParse::ParseFailed(_))
        )
    });
    let has_dependencies = rules
        .iter()
        .flat_map(|rules| rules.iter())
        .flat_map(|rule| &rule.conditions)
        .any(|condition| {
            matches!(
                condition.check,
                super::ConditionCheck::FlagEvaluation { .. }
            )
        });
    let allocations = flag
        .allocations
        .into_iter()
        .zip(rules)
        .map(|(allocation, rules)| compile_allocation(allocation, rules, &variation_values))
        .collect::<Result<_, _>>()?;

    Ok(Flag {
        has_dependencies,
        variation_type: flag.variation_type,
        allocations,
        has_invalid_activation,
    })
}

fn compile_allocation(
    allocation: AllocationWire,
    rules: Box<[RuleWire]>,
    variation_values: &HashMap<Str, AssignmentValue>,
) -> Result<Allocation, EvaluationError> {
    let splits = allocation
        .splits
        .into_iter()
        .map(|split| compile_split(split, variation_values))
        .collect::<Result<_, _>>()?;
    Ok(Allocation {
        end_at_exclusive: allocation.end_at_exclusive,
        key: allocation.key,
        start_at: allocation.start_at,
        end_at: allocation.end_at,
        randomization_activated_at: allocation
            .randomization_activated_at
            .and_then(|activation| match activation {
                TryParse::Parsed(timestamp) => Some(timestamp.0),
                TryParse::ParseFailed(_) => None,
            }),
        rules,
        splits,
        do_log: allocation.do_log,
    })
}

fn compile_split(
    split: SplitWire,
    variation_values: &HashMap<Str, AssignmentValue>,
) -> Result<Split, EvaluationError> {
    let has_shards = !split.shards.is_empty();
    let shards = split
        .shards
        .into_iter()
        // `compile_shard` may return `None` for shards that are
        // "insignificant", meaning that they *always* match, so they don't even
        // need to be checked. We filter out such shards here with
        // `.filter_map()`.
        .filter_map(compile_shard)
        .collect();

    let result = variation_values
        .get(&split.variation_key)
        .cloned()
        .ok_or(EvaluationError::ConfigurationParseError)?;

    Ok(Split {
        reason: split.reason,
        shards,
        has_shards,
        variation_key: split.variation_key,
        value: result,
        serial_id: split.serial_id,
        features: (!split.features.is_empty()).then(|| split.features.into()),
    })
}

fn compile_shard(shard: ShardWire) -> Option<Shard> {
    // Protobuf shards always require a targeting key, even when the range is full.
    if !shard.salt_includes_separator
        && shard.ranges.contains(&ShardRange {
            start: 0,
            end: shard.total_shards.get(),
        })
    {
        // The shard is "insignificant" because it always matches, so we don't need to waste time
        // checking it.
        None
    } else {
        Some(Shard {
            sharder: if shard.salt_includes_separator {
                PreSaltedSharder::new(&[shard.salt.as_bytes()], shard.total_shards)
            } else {
                PreSaltedSharder::new(&[shard.salt.as_bytes(), b"-"], shard.total_shards)
            },
            ranges: shard.ranges,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_conditions_still_reject_disabled_flags() {
        for (operator, value) in [
            ("MATCHES", serde_json::json!("[")),
            ("GT", serde_json::json!("invalid")),
            ("ONE_OF", serde_json::json!(false)),
            ("SEMVER_EQ", serde_json::json!("invalid")),
        ] {
            let flag = serde_json::json!({
                "key":"disabled", "enabled":false, "variationType":"BOOLEAN",
                "variations":{}, "allocations":[{
                    "key":"allocation", "splits":[], "rules":[{"conditions":[{
                        "attribute":"country", "operator":operator, "value":value
                    }]}]
                }]
            });
            let mut valid = flag.clone();
            valid["allocations"][0]["rules"] = serde_json::json!([]);
            let flags = UniversalFlagConfig::from_json(
                serde_json::to_vec(&serde_json::json!({
                    "createdAt":"2024-07-18T00:00:00Z", "environment":{"name":"test"},
                    "flags":{"invalid":flag,"valid":valid}
                }))
                .unwrap(),
            )
            .unwrap();
            assert!(matches!(
                flags.compiled.flags["invalid"],
                Err(EvaluationError::FlagConfigurationInvalid)
            ));
            assert!(matches!(
                flags.compiled.flags["valid"],
                Err(EvaluationError::FlagDisabled)
            ));
        }
    }
}
