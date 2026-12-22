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
#[non_exhaustive]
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
    /// Expanding the response would exceed the ingestion resource budget.
    #[error("protobuf configuration resource limit exceeded")]
    ResourceLimit,
}

/// Why adapter conversion failed. Flag-scoped failures are logged at debug level
/// without input values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reject {
    /// The flag uses an unsupported construct or an unknown variant.
    Unsupported,
    /// The flag references missing data or contains invalid values.
    Malformed,
    /// The flag exceeds an expansion limit. Response budget exhaustion also reports this,
    /// and `from_protobuf` then rejects the whole response.
    Limit,
}

type Checked<T> = Result<T, Reject>;
const MAX_DEPTH: usize = 64;
const MAX_RULES: usize = 128;
const MAX_CONDITIONS: usize = 4096;
// Protobuf deduplicates strings and conditions, so input size is not a bound on
// legitimate expansion. Keep an input-independent limit on accounted work.
const RESPONSE_BUDGET: usize = 128 * 1024 * 1024;
const SHARD_JSON_COST: usize = 256;
const RULE_JSON_COST: usize = 256;

// Account for referenced text before copying it out of the protobuf tables. Charges
// approximate JSON escaping and Value overhead; they bound work, not peak memory.
struct ResponseBudget {
    remaining: usize,
    exceeded: bool,
}

impl ResponseBudget {
    fn new() -> Self {
        Self {
            remaining: RESPONSE_BUDGET,
            exceeded: false,
        }
    }

    fn charge(&mut self, amount: usize) -> Checked<()> {
        match self.remaining.checked_sub(amount) {
            Some(remaining) => {
                self.remaining = remaining;
                Ok(())
            }
            None => {
                self.exceeded = true;
                Err(Reject::Limit)
            }
        }
    }

    fn text<'a>(&mut self, value: &'a str) -> Checked<&'a str> {
        self.charge(value.len().saturating_mul(8).saturating_add(64))?;
        Ok(value)
    }
}

#[derive(Default)]
struct FlagBudget {
    visits: usize,
    expanded_conditions: usize,
}

#[derive(Debug)]
struct ExpandedRules {
    rules: Vec<Vec<u32>>,
    has_dependencies: bool,
}

impl UniversalFlagConfig {
    /// Decode portable protobuf rules using the existing evaluator's supported operations.
    /// Invalid or unsupported flags remain flag-scoped errors; valid siblings are retained.
    /// Aggregate resource-budget exhaustion rejects the entire response.
    /// Expansions that would change dependency short-circuiting within one targeting
    /// expression are unsupported. Time windows are checked before targeting, as in the
    /// JSON evaluator.
    pub fn from_protobuf(bytes: &[u8]) -> Result<Self, ProtobufConfigurationError> {
        let config =
            FlagsConfiguration::decode(bytes).map_err(ProtobufConfigurationError::Decode)?;
        let created_at = timestamp(config.created_at.as_ref())
            .map_err(|_| ProtobufConfigurationError::Timestamp)?;
        let mut budget = ResponseBudget::new();
        budget
            .text(&config.environment_name)
            .and_then(|_| budget.text(&config.environment_id))
            .map_err(|_| ProtobufConfigurationError::ResourceLimit)?;
        let mut flags = serde_json::Map::new();
        for (key, flag) in &config.flags {
            let value = budget
                .text(key)
                .and_then(|_| config.flag(key, flag, &mut budget));
            // Reject the entire response on aggregate exhaustion, independent of
            // HashMap traversal order. Other flag errors remain isolated.
            if budget.exceeded {
                return Err(ProtobufConfigurationError::ResourceLimit);
            }
            let value = value.unwrap_or_else(|reason| {
                tracing::debug!("rejected protobuf flag configuration {key:?}: {reason:?}");
                Value::Null
            });
            flags.insert(key.clone(), value);
        }
        let mut value = json!({
            "createdAt": created_at,
            "environment": {"name": config.environment_name},
            "observeFullEvaluationData": config.observe_full_evaluation_data,
            "flags": flags,
        });
        // Configurations produced before identity was included leave the ID empty.
        if !config.environment_id.is_empty() {
            value["environment"]["id"] = json!(config.environment_id);
        }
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
    if !(-62_135_596_800..=253_402_300_799).contains(&seconds) {
        return Err(Reject::Malformed);
    }
    let nanos = u32::try_from(nanos)
        .ok()
        .filter(|nanos| *nanos < 1_000_000_000)
        .ok_or(Reject::Malformed)?;
    DateTime::<Utc>::from_timestamp(seconds, nanos)
        .map(|value| value.to_rfc3339())
        .ok_or(Reject::Malformed)
}

fn get<T>(values: &[T], index: u32) -> Checked<&T> {
    usize::try_from(index)
        .ok()
        .and_then(|index| values.get(index))
        .ok_or(Reject::Malformed)
}

impl FlagsConfiguration {
    fn string(&self, index: u32, budget: &mut ResponseBudget) -> Checked<&str> {
        budget.text(get(&self.strings, index)?.as_str())
    }

    fn attribute(&self, index: u32, budget: &mut ResponseBudget) -> Checked<&str> {
        use wire::{attribute_path_segment::Kind as Segment, attribute_reference::Kind};
        let path = match &get(&self.attributes, index)?.kind {
            Some(Kind::AttributePath(path)) => path,
            // Explicit targeting-key conditions and unknown references are unsupported.
            _ => return Err(Reject::Unsupported),
        };
        let segment = match path.segments.as_slice() {
            [segment] => segment,
            [] => return Err(Reject::Malformed),
            _ => return Err(Reject::Unsupported),
        };
        let Some(Segment::ObjectKeyStringIndex(index)) = segment.kind else {
            return Err(Reject::Malformed);
        };
        let key = self.string(index, budget)?;
        // The JSON evaluator reserves id as a fallback for targeting_key; protobuf does not.
        if key == "id" {
            return Err(Reject::Unsupported);
        }
        Ok(key)
    }

    fn flag(&self, key: &str, flag: &wire::Flag, budget: &mut ResponseBudget) -> Checked<Value> {
        budget.charge(flag.encoded_len().saturating_mul(8).saturating_add(256))?;
        if flag.minimum_feature_level != 0 {
            return Err(Reject::Unsupported);
        }
        use wire::VariationType;
        let kind = VariationType::try_from(flag.variation_type).map_err(|_| Reject::Unsupported)?;
        let variation_type = match kind {
            VariationType::String => "STRING",
            VariationType::Integer => "INTEGER",
            VariationType::Numeric => "NUMERIC",
            VariationType::Boolean => "BOOLEAN",
            VariationType::Json => "JSON",
            _ => return Err(Reject::Malformed),
        };
        let mut variations = serde_json::Map::new();
        for variation in &flag.variations {
            let key = self.string(variation.key_string_index, budget)?;
            let value = match (&variation.value, kind) {
                (Some(variation::Value::StringValueIndex(index)), VariationType::String) => {
                    json!(self.string(*index, budget)?)
                }
                (Some(variation::Value::IntegerValue(value)), VariationType::Integer) => {
                    json!(value)
                }
                (Some(variation::Value::NumericValue(value)), VariationType::Numeric)
                    if value.is_finite() =>
                {
                    json!(value)
                }
                (Some(variation::Value::BooleanValue(value)), VariationType::Boolean) => {
                    json!(value)
                }
                (Some(variation::Value::JsonStringIndex(index)), VariationType::Json) => {
                    serde_json::from_str(budget.text(get(&self.json_strings, *index)?)?)
                        .map_err(|_| Reject::Malformed)?
                }
                _ => return Err(Reject::Malformed),
            };
            if variations
                .insert(key.to_owned(), json!({"key":key,"value":value}))
                .is_some()
            {
                return Err(Reject::Malformed);
            }
        }
        let mut allocations = Vec::new();
        let mut flag_budget = FlagBudget::default();
        for allocation in &flag.allocations {
            allocations.extend(self.allocation(flag, allocation, &mut flag_budget, budget)?);
        }
        Ok(
            json!({"key":key, "enabled":true, "variationType":variation_type, "variations":variations, "allocations":allocations}),
        )
    }

    fn allocation(
        &self,
        flag: &wire::Flag,
        allocation: &wire::Allocation,
        flag_budget: &mut FlagBudget,
        budget: &mut ResponseBudget,
    ) -> Checked<Vec<Value>> {
        let mut rules = match allocation.targeting_condition_index {
            Some(index) => self.rules(index, 0, &mut flag_budget.visits, budget)?.rules,
            None => vec![Vec::new()],
        };
        // Validate dependency lowering first, then omit rules that can never run.
        if let Some(first) = rules.iter().position(Vec::is_empty) {
            rules.truncate(first + 1);
        }
        // Statically false targeting never reaches its splits, but its activation
        // metadata still participates in the flag's future-experiment validation.
        let splits: &[wire::Split] = if rules.is_empty() {
            &[]
        } else {
            &allocation.splits
        };
        let mut groups: Vec<(Option<String>, Option<String>, Vec<Value>)> = Vec::new();
        for split in splits {
            budget.charge(256_usize.saturating_add(split.features.len().saturating_mul(256)))?;
            if split.ranges.len() != allocation.partition_key.len() {
                return Err(Reject::Malformed);
            }
            let mut shards = Vec::new();
            let mut start = None;
            let mut end = None;
            let mut has_time = false;
            let mut empty = false;
            for (partition, range) in allocation.partition_key.iter().zip(&split.ranges) {
                match &partition.kind {
                    Some(partition_key::Kind::ShardMd5(shard)) => {
                        if !matches!(
                            get(&self.attributes, shard.attribute_index)?.kind,
                            Some(wire::attribute_reference::Kind::TargetingKey(()))
                        ) {
                            return Err(Reject::Unsupported);
                        }
                        let total =
                            u32::try_from(shard.total_shards).map_err(|_| Reject::Malformed)?;
                        let from = range
                            .from
                            .map(u32::try_from)
                            .transpose()
                            .map_err(|_| Reject::Malformed)?;
                        let to = range
                            .to
                            .map(u32::try_from)
                            .transpose()
                            .map_err(|_| Reject::Malformed)?;
                        if total == 0 {
                            return Err(Reject::Malformed);
                        }
                        if from.is_none() && to.is_none() {
                            continue;
                        }
                        // Match the half-open range check: inverted ranges are empty and
                        // ranges past total_shards cover the remaining buckets.
                        let to = to.unwrap_or(total).min(total);
                        let from = from.unwrap_or(0).min(to);
                        empty |= from == to;
                        // Each emitted shard is a nested JSON object with a range array.
                        budget.charge(SHARD_JSON_COST)?;
                        budget.text(&shard.salt)?;
                        shards.push(json!({"salt":shard.salt, "saltIncludesSeparator":true, "totalShards":total, "ranges":[{"start":from,"end":to}]}));
                    }
                    Some(partition_key::Kind::Time(_)) => {
                        if has_time {
                            return Err(Reject::Unsupported);
                        }
                        has_time = true;
                        if range
                            .from
                            .zip(range.to)
                            .is_some_and(|(from, to)| from >= to)
                        {
                            empty = true;
                            continue;
                        }
                        // An unrepresentable start is never reached and an
                        // unrepresentable end leaves the range open, as in JS.
                        start = match range.from.map(time_bound) {
                            Some(None) => {
                                empty = true;
                                continue;
                            }
                            bound => bound.flatten(),
                        };
                        end = range.to.and_then(time_bound);
                    }
                    None => return Err(Reject::Unsupported),
                }
            }
            if empty {
                continue;
            }
            let variation = get(&flag.variations, split.variation_index)?;
            let reason = match wire::Reason::try_from(split.reason) {
                Ok(wire::Reason::TargetingMatch) => "TARGETING_MATCH",
                Ok(wire::Reason::Split) => "SPLIT",
                Ok(wire::Reason::Static) => "STATIC",
                Ok(wire::Reason::Default) => "DEFAULT",
                _ => "UNKNOWN",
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
            let value = json!({"variationKey":self.string(variation.key_string_index, budget)?,"shards":shards,"serialId":split.serial_id,"features":features,"protobufReason":reason});
            if let Some((last_start, last_end, splits)) = groups.last_mut()
                && *last_start == start
                && *last_end == end
            {
                splits.push(value);
            } else {
                groups.push((start, end, vec![value]));
            }
        }
        if groups.is_empty() {
            // Targeting dependencies and activation metadata still apply when no
            // split can assign. An empty split list preserves that without assigning.
            groups.push((None, None, Vec::new()));
        }
        // Empty rules still become JSON objects in every time group. Check the
        // complete retained expansion before emitting any group so a per-flag
        // limit remains isolated from healthy sibling flags.
        let conditions_per_group = rules.iter().map(|rule| rule.len().max(1)).sum::<usize>();
        flag_budget.expanded_conditions = flag_budget
            .expanded_conditions
            .saturating_add(conditions_per_group.saturating_mul(groups.len()));
        if flag_budget.expanded_conditions > MAX_CONDITIONS {
            return Err(Reject::Limit);
        }
        let mut allocations = Vec::new();
        for (start, end, splits) in groups {
            budget.text(&allocation.key)?;
            budget.charge(256)?;
            budget.charge(rules.len().saturating_mul(RULE_JSON_COST))?;
            let rules = rules
                .iter()
                .map(|conditions| {
                    let conditions = conditions
                        .iter()
                        .map(|index| self.condition(*index, budget))
                        .collect::<Checked<Vec<_>>>()?;
                    Ok(json!({"conditions": conditions}))
                })
                .collect::<Checked<Vec<_>>>()?;
            let mut value = json!({"key":allocation.key,"rules":rules,"doLog":allocation.log_exposure_event,"splits":splits});
            if let Some(start) = start {
                value["startAt"] = json!(start);
            }
            if let Some(end) = end {
                value["endAt"] = json!(end);
                value["endAtExclusive"] = json!(true);
            }
            if let Some(activation) = &allocation.randomization_activated_at {
                // Invalid activation metadata only matters to future-only opt-out.
                value["randomizationActivatedAt"] = timestamp(Some(activation))
                    .map_or_else(|_| json!("invalid"), |value| json!(value));
            }
            allocations.push(value);
        }
        Ok(allocations)
    }

    fn rules(
        &self,
        index: u32,
        depth: usize,
        visits: &mut usize,
        budget: &mut ResponseBudget,
    ) -> Checked<ExpandedRules> {
        *visits += 1;
        if depth >= MAX_DEPTH || *visits > MAX_CONDITIONS {
            return Err(Reject::Limit);
        }
        budget.charge(64)?;
        let kind = get(&self.conditions, index)?
            .kind
            .as_ref()
            .ok_or(Reject::Unsupported)?;
        if let condition::Kind::All(operands) | condition::Kind::Any(operands) = kind {
            let all = matches!(kind, condition::Kind::All(_));
            let mut result = if all { vec![Vec::new()] } else { Vec::new() };
            let mut has_dependencies = false;
            for child in &operands.condition_indexes {
                // As in the browser evaluator, operands must precede their group, preventing
                // cycles. Check only reached operands so a false conjunction still
                // short-circuits.
                if *child >= index {
                    return Err(Reject::Malformed);
                }
                let ExpandedRules {
                    rules: children,
                    has_dependencies: child_has_dependencies,
                } = self.rules(*child, depth + 1, visits, budget)?;
                let left_has_dependencies = has_dependencies;
                has_dependencies |= child_has_dependencies;
                if all {
                    if children.is_empty() {
                        // A later false operand cannot erase a dependency already reached.
                        if left_has_dependencies {
                            return Err(Reject::Unsupported);
                        }
                        return Ok(ExpandedRules {
                            rules: Vec::new(),
                            has_dependencies: false,
                        });
                    }
                    let left_conditions = result.iter().map(Vec::len).sum::<usize>();
                    let right_conditions = children.iter().map(Vec::len).sum::<usize>();
                    // Distributing a suffix across alternatives can visit previously skipped
                    // dependencies. Duplicating a dependent prefix also changes its lifecycle.
                    if (result.len() > 1 && right_conditions > 0 && has_dependencies)
                        || (children.len() > 1 && left_conditions > 0 && left_has_dependencies)
                    {
                        return Err(Reject::Unsupported);
                    }
                    let size = left_conditions
                        .saturating_mul(children.len())
                        .saturating_add(right_conditions.saturating_mul(result.len()));
                    if result.len().saturating_mul(children.len()) > MAX_RULES
                        || size > MAX_CONDITIONS
                    {
                        return Err(Reject::Limit);
                    }
                    if let [child] = children.as_slice() {
                        budget.charge(
                            child
                                .len()
                                .saturating_mul(result.len())
                                .saturating_mul(size_of::<u32>()),
                        )?;
                        for rule in &mut result {
                            rule.extend_from_slice(child);
                        }
                        continue;
                    }
                    budget.charge(size.saturating_mul(size_of::<u32>()))?;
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
                    if result.len().saturating_add(children.len()) > MAX_RULES
                        || result.iter().chain(&children).map(Vec::len).sum::<usize>()
                            > MAX_CONDITIONS
                    {
                        return Err(Reject::Limit);
                    }
                    result.extend(children);
                }
            }
            return Ok(ExpandedRules {
                rules: result,
                has_dependencies,
            });
        }
        Ok(ExpandedRules {
            rules: vec![vec![index]],
            has_dependencies: matches!(kind, condition::Kind::FlagEvaluationStringMembership(_)),
        })
    }

    fn condition(&self, index: u32, budget: &mut ResponseBudget) -> Checked<Value> {
        budget.charge(256)?;
        let kind = get(&self.conditions, index)?
            .kind
            .as_ref()
            .ok_or(Reject::Unsupported)?;
        let (attribute, operator, value) = match kind {
            condition::Kind::Numeric(value) if value.comparand.is_finite() => (
                value.attribute_index,
                match wire::NumericComparator::try_from(value.comparator) {
                    Ok(wire::NumericComparator::LessThan) => "LT",
                    Ok(wire::NumericComparator::LessThanOrEqual) => "LTE",
                    Ok(wire::NumericComparator::GreaterThan) => "GT",
                    Ok(wire::NumericComparator::GreaterThanOrEqual) => "GTE",
                    _ => return Err(Reject::Unsupported),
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
                json!(budget.text(get(&self.regexes, value.regex_index)?)?),
            ),
            condition::Kind::StringMembership(value) => {
                budget.charge(value.string_indexes.len().saturating_mul(size_of::<&str>()))?;
                (
                    value.attribute_index,
                    if value.negate { "NOT_ONE_OF" } else { "ONE_OF" },
                    json!(
                        value
                            .string_indexes
                            .iter()
                            .map(|index| self.string(*index, budget))
                            .collect::<Checked<Vec<_>>>()?
                    ),
                )
            }
            condition::Kind::AttributePresence(value) => {
                (value.attribute_index, "IS_NULL", json!(value.expect_null))
            }
            condition::Kind::Version(value) => {
                let version = get(&self.versions, value.version_index)?;
                // Charge before validating so a shared invalid version is not rescanned for free.
                for part in version.components.iter().chain(&version.prerelease) {
                    budget.text(part)?;
                }
                let valid_numeric = |part: &str| {
                    !part.is_empty()
                        && part.bytes().all(|byte| byte.is_ascii_digit())
                        && (part == "0" || !part.starts_with('0'))
                };
                if version.components.is_empty()
                    || !version.components.iter().all(|part| valid_numeric(part))
                    || !version.prerelease.iter().all(|part| {
                        !part.is_empty()
                            && part
                                .bytes()
                                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                            && (!part.bytes().all(|byte| byte.is_ascii_digit())
                                || valid_numeric(part))
                    })
                {
                    return Err(Reject::Malformed);
                }
                let mut text = version.components.join(".");
                if !version.prerelease.is_empty() {
                    text.push('-');
                    text.push_str(&version.prerelease.join("."));
                }
                (
                    value.attribute_index,
                    match wire::VersionComparator::try_from(value.comparator) {
                        Ok(wire::VersionComparator::Equal) => "SEMVER_EQ",
                        Ok(wire::VersionComparator::NotEqual) => "SEMVER_NEQ",
                        Ok(wire::VersionComparator::LessThan) => "SEMVER_LT",
                        Ok(wire::VersionComparator::LessThanOrEqual) => "SEMVER_LTE",
                        Ok(wire::VersionComparator::GreaterThan) => "SEMVER_GT",
                        Ok(wire::VersionComparator::GreaterThanOrEqual) => "SEMVER_GTE",
                        _ => return Err(Reject::Unsupported),
                    },
                    json!(text),
                )
            }
            condition::Kind::FlagEvaluationStringMembership(value) => {
                budget.charge(
                    value
                        .variant_key_string_indexes
                        .len()
                        .saturating_mul(size_of::<&str>()),
                )?;
                return Ok(
                    json!({"flagEvaluation":{"key":self.string(value.flag_key_string_index, budget)?},"operator":if value.negate {"NOT_ONE_OF"} else {"ONE_OF"},"value":value.variant_key_string_indexes.iter().map(|index| self.string(*index, budget)).collect::<Checked<Vec<_>>>()?}),
                );
            }
            _ => return Err(Reject::Unsupported),
        };
        Ok(
            json!({"attribute":self.attribute(attribute, budget)?,"operator":operator,"value":value}),
        )
    }
}

/// Latest millisecond bound the JSON timestamp model represents (9999-12-31T23:59:59.999Z).
const MAX_TIME_BOUND_MS: u64 = 253_402_300_799_999;

fn time_bound(value: u64) -> Option<String> {
    if value > MAX_TIME_BOUND_MS {
        return None;
    }
    DateTime::<Utc>::from_timestamp_millis(i64::try_from(value).ok()?)
        .map(|value| value.to_rfc3339())
}

#[cfg(test)]
mod tests;
