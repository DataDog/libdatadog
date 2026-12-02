// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Protobuf ingestion into the existing compiled evaluator. No network or global state.

#[allow(missing_docs, clippy::enum_variant_names)]
mod wire {
    include!("datadog.ffe.flagging.ufc.v1.rs");
}

use chrono::{DateTime, Utc};
use prost::Message;
use serde_json::{Value, json};

use super::UniversalFlagConfig;
use wire::{FlagsConfiguration, condition, partition_key, variation};

/// A whole-response protobuf or configuration-envelope error. Messages never quote input.
#[derive(Debug, thiserror::Error)]
pub enum ProtobufConfigurationError {
    /// The response is not a valid protobuf message.
    #[error("invalid protobuf rules response")]
    Decode(#[source] prost::DecodeError),
    /// The top-level timestamp is invalid.
    #[error("invalid protobuf configuration timestamp")]
    Timestamp,
    /// The decoded response could not be compiled.
    #[error("invalid protobuf configuration")]
    Configuration(#[source] serde_json::Error),
}

type Checked<T> = Result<T, ()>;
const MAX_DEPTH: usize = 64;
const MAX_RULES: usize = 128;
const MAX_CONDITIONS: usize = 4096;

impl UniversalFlagConfig {
    /// Decode portable protobuf rules using the existing evaluator's supported operations.
    /// Invalid or unsupported flags remain flag-scoped errors; valid siblings are retained.
    pub fn from_protobuf(bytes: &[u8]) -> Result<Self, ProtobufConfigurationError> {
        let config =
            FlagsConfiguration::decode(bytes).map_err(ProtobufConfigurationError::Decode)?;
        let created_at = timestamp(config.created_at.as_ref())
            .map_err(|()| ProtobufConfigurationError::Timestamp)?;
        let flags: serde_json::Map<String, Value> = config
            .flags
            .iter()
            .map(|(key, flag)| (key.clone(), config.flag(key, flag).unwrap_or(Value::Null)))
            .collect();
        let mut value = json!({
            "createdAt": created_at,
            "environment": {"name": config.environment_name},
            "observeFullEvaluationData": config.observe_full_evaluation_data,
            "flags": flags,
        });
        if let Some(depth) = config
            .evaluator_params
            .and_then(|params| params.max_dependency_depth)
        {
            value["evaluatorParams"] = json!({"maxDependencyDepth": depth});
        }
        let json = serde_json::to_vec(&value).map_err(ProtobufConfigurationError::Configuration)?;
        Self::from_json(json).map_err(ProtobufConfigurationError::Configuration)
    }
}

fn timestamp(value: Option<&prost_types::Timestamp>) -> Checked<String> {
    let (seconds, nanos) = value.map_or((0, 0), |value| (value.seconds, value.nanos));
    if !(0..1_000_000_000).contains(&nanos) {
        return Err(());
    }
    DateTime::<Utc>::from_timestamp(seconds, nanos as u32)
        .map(|value| value.to_rfc3339())
        .ok_or(())
}

fn get<T>(values: &[T], index: u32) -> Checked<&T> {
    values.get(index as usize).ok_or(())
}

impl FlagsConfiguration {
    fn string(&self, index: u32) -> Checked<&str> {
        Ok(get(&self.strings, index)?.as_str())
    }

    fn attribute(&self, index: u32) -> Checked<&str> {
        use wire::{attribute_path_segment::Kind as Segment, attribute_reference::Kind};
        let Some(Kind::AttributePath(path)) = &get(&self.attributes, index)?.kind else {
            return Err(());
        };
        let [segment] = path.segments.as_slice() else {
            return Err(());
        };
        let Some(Segment::ObjectKeyStringIndex(index)) = segment.kind else {
            return Err(());
        };
        let key = self.string(index)?;
        // The JSON evaluator reserves id as a fallback for targeting_key; protobuf does not.
        if key == "id" {
            return Err(());
        }
        Ok(key)
    }

    fn flag(&self, key: &str, flag: &wire::Flag) -> Checked<Value> {
        if flag.minimum_feature_level != 0 {
            return Err(());
        }
        let variation_type = match flag.variation_type {
            1 => "STRING",
            2 => "INTEGER",
            3 => "NUMERIC",
            4 => "BOOLEAN",
            5 => "JSON",
            _ => return Err(()),
        };
        let mut variations = serde_json::Map::new();
        for variation in &flag.variations {
            let key = self.string(variation.key_string_index)?;
            let value = match (&variation.value, flag.variation_type) {
                (Some(variation::Value::StringValueIndex(index)), 1) => json!(self.string(*index)?),
                (Some(variation::Value::IntegerValue(value)), 2) => json!(value),
                (Some(variation::Value::NumericValue(value)), 3) if value.is_finite() => {
                    json!(value)
                }
                (Some(variation::Value::BooleanValue(value)), 4) => json!(value),
                (Some(variation::Value::JsonStringIndex(index)), 5) => {
                    serde_json::from_str(get(&self.json_strings, *index)?).map_err(|_| ())?
                }
                _ => return Err(()),
            };
            if variations
                .insert(key.to_owned(), json!({"key":key,"value":value}))
                .is_some()
            {
                return Err(());
            }
        }
        let mut allocations = Vec::new();
        for allocation in &flag.allocations {
            allocations.extend(self.allocation(flag, allocation)?);
        }
        Ok(
            json!({"key":key, "enabled":true, "variationType":variation_type, "variations":variations, "allocations":allocations}),
        )
    }

    fn allocation(&self, flag: &wire::Flag, allocation: &wire::Allocation) -> Checked<Vec<Value>> {
        let rules = match allocation.targeting_condition_index {
            Some(index) => self.rules(index, 0, &mut 0)?,
            None => vec![Vec::new()],
        };
        if rules.is_empty() {
            return Ok(Vec::new());
        }
        let rules: Vec<Value> = rules
            .into_iter()
            .map(|conditions| json!({"conditions":conditions}))
            .collect();
        let mut allocations = Vec::new();
        for split in &allocation.splits {
            if split.ranges.len() != allocation.partition_key.len() {
                return Err(());
            }
            let mut shards = Vec::new();
            let mut start = None;
            let mut end = None;
            for (partition, range) in allocation.partition_key.iter().zip(&split.ranges) {
                match &partition.kind {
                    Some(partition_key::Kind::ShardMd5(shard)) => {
                        if !matches!(
                            get(&self.attributes, shard.attribute_index)?.kind,
                            Some(wire::attribute_reference::Kind::TargetingKey(()))
                        ) {
                            return Err(());
                        }
                        let total = u32::try_from(shard.total_shards).map_err(|_| ())?;
                        let from = range.from.unwrap_or(0);
                        let to = range.to.unwrap_or(shard.total_shards);
                        if total == 0 || from >= to || to > shard.total_shards {
                            return Err(());
                        }
                        shards.push(json!({"salt":shard.salt, "saltIncludesSeparator":true, "totalShards":total, "ranges":[{"start":from,"end":to}]}));
                    }
                    Some(partition_key::Kind::Time(_)) => {
                        if start.is_some() || end.is_some() {
                            return Err(());
                        }
                        start = range
                            .from
                            .map(|value| time_bound(value, false))
                            .transpose()?;
                        end = range.to.map(|value| time_bound(value, false)).transpose()?;
                        if range
                            .from
                            .zip(range.to)
                            .is_some_and(|(from, to)| from >= to)
                        {
                            return Err(());
                        }
                    }
                    None => return Err(()),
                }
            }
            let variation = get(&flag.variations, split.variation_index)?;
            let reason = match split.reason {
                1 => "TARGETING_MATCH",
                2 => "SPLIT",
                3 => "STATIC",
                4 => "DEFAULT",
                _ => return Err(()),
            };
            let features: Vec<Value> = split.features.iter().filter_map(|feature| {
                let value = match &feature.value {
                    Some(wire::feature::Value::StringValue(value)) => json!(value),
                    Some(wire::feature::Value::NumberValue(value)) if value.is_finite() => json!(value),
                    Some(wire::feature::Value::BoolValue(value)) => json!(value),
                    _ => return None,
                };
                Some(json!({"key":feature.key,"value":value,"destinations":feature.destinations}))
            }).collect();
            let mut value = json!({"key":allocation.key,"rules":rules,"doLog":allocation.log_exposure_event,
                "splits":[{"variationKey":self.string(variation.key_string_index)?,"shards":shards,"serialId":split.serial_id,"features":features,"reason":reason}]});
            if let Some(start) = start {
                value["startAt"] = json!(start);
            }
            if let Some(end) = end {
                value["endAt"] = json!(end);
                value["endAtExclusive"] = json!(true);
            }
            if let Some(activation) = &allocation.randomization_activated_at {
                value["randomizationActivatedAt"] = json!(timestamp(Some(activation))?);
            }
            allocations.push(value);
        }
        Ok(allocations)
    }

    fn rules(&self, index: u32, depth: usize, budget: &mut usize) -> Checked<Vec<Vec<Value>>> {
        *budget += 1;
        if depth >= MAX_DEPTH || *budget > MAX_CONDITIONS {
            return Err(());
        }
        let kind = get(&self.conditions, index)?.kind.as_ref().ok_or(())?;
        if let condition::Kind::All(operands) | condition::Kind::Any(operands) = kind {
            let all = matches!(kind, condition::Kind::All(_));
            let mut result = if all { vec![Vec::new()] } else { Vec::new() };
            for child in &operands.condition_indexes {
                let children = self.rules(*child, depth + 1, budget)?;
                if all {
                    if result.len().saturating_mul(children.len()) > MAX_RULES {
                        return Err(());
                    }
                    result = result
                        .into_iter()
                        .flat_map(|left| {
                            children.iter().map(move |right| {
                                let mut rule = left.clone();
                                rule.extend(right.iter().cloned());
                                rule
                            })
                        })
                        .collect();
                } else {
                    result.extend(children);
                }
                if result.len() > MAX_RULES || result.iter().any(|rule| rule.len() > MAX_CONDITIONS)
                {
                    return Err(());
                }
            }
            return Ok(result);
        }
        let (attribute, operator, value) = match kind {
            condition::Kind::Numeric(value) if value.comparand.is_finite() => (
                value.attribute_index,
                match value.comparator {
                    1 => "LT",
                    2 => "LTE",
                    3 => "GT",
                    4 => "GTE",
                    _ => return Err(()),
                },
                json!(value.comparand),
            ),
            condition::Kind::Regex(value) => (
                value.attribute_index,
                if value.negate {
                    "NOT_MATCHES"
                } else {
                    "MATCHES"
                },
                json!(get(&self.regexes, value.regex_index)?),
            ),
            condition::Kind::StringMembership(value) => (
                value.attribute_index,
                if value.negate { "NOT_ONE_OF" } else { "ONE_OF" },
                json!(
                    value
                        .string_indexes
                        .iter()
                        .map(|index| self.string(*index))
                        .collect::<Checked<Vec<_>>>()?
                ),
            ),
            condition::Kind::AttributePresence(value) => {
                (value.attribute_index, "IS_NULL", json!(value.expect_null))
            }
            condition::Kind::Version(value) => {
                let version = get(&self.versions, value.version_index)?;
                let mut text = version.components.join(".");
                if !version.prerelease.is_empty() {
                    text.push('-');
                    text.push_str(&version.prerelease.join("."));
                }
                (
                    value.attribute_index,
                    match value.comparator {
                        1 => "SEMVER_EQ",
                        2 => "SEMVER_NEQ",
                        3 => "SEMVER_LT",
                        4 => "SEMVER_LTE",
                        5 => "SEMVER_GT",
                        6 => "SEMVER_GTE",
                        _ => return Err(()),
                    },
                    json!(text),
                )
            }
            condition::Kind::FlagEvaluationStringMembership(value) => {
                return Ok(vec![vec![
                    json!({"flagEvaluation":{"key":self.string(value.flag_key_string_index)?},"operator":if value.negate {"NOT_ONE_OF"} else {"ONE_OF"},"value":value.variant_key_string_indexes.iter().map(|index| self.string(*index)).collect::<Checked<Vec<_>>>()?}),
                ]]);
            }
            _ => return Err(()),
        };
        Ok(vec![vec![
            json!({"attribute":self.attribute(attribute)?,"operator":operator,"value":value}),
        ]])
    }
}

fn time_bound(value: u64, inclusive_end: bool) -> Checked<String> {
    let value = i64::try_from(value).map_err(|_| ())?;
    let value = value.checked_sub(i64::from(inclusive_end)).ok_or(())?;
    DateTime::<Utc>::from_timestamp_millis(value)
        .map(|value| value.to_rfc3339())
        .ok_or(())
}

#[cfg(test)]
mod tests;
