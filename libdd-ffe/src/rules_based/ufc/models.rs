// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    num::NonZeroU32,
    sync::Arc,
};

use libdd_regex::Regex;
use serde::{Deserialize, Serialize};

use super::MembershipValues;
use crate::rules_based::timestamp::OptOutTimestamp;
use crate::rules_based::{EvaluationError, FlagType, Str, Timestamp};

/// Universal Flag Configuration attributes. This contains the actual flag configuration data.
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UniversalFlagConfigWire {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evaluator_params: Option<serde_json::Value>,
    /// When configuration was last updated.
    pub created_at: Timestamp,
    /// Environment this configuration belongs to.
    pub environment: EnvironmentWire,
    /// Opt-in boolean for emitting full flag evaluation data from SDKs to Datadog. Flag evaluation
    /// data may contain PII; defaults to `false` for privacy.
    ///
    /// Deserialized leniently: an absent, `null`, or non-boolean value falls back to `false`
    /// instead of failing the parse of the whole configuration.
    #[serde(default, deserialize_with = "deserialize_lenient_bool")]
    pub observe_full_evaluation_data: bool,
    /// Flags configuration.
    ///
    /// Value is wrapped in `TryParse` so that if we fail to parse one flag (e.g., new server
    /// format), we can still serve other flags.
    pub flags: HashMap<Str, TryParse<FlagWire>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Environment {
    /// Name of the environment.
    pub name: Str,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EnvironmentWire {
    /// Stable identifier of the environment. Absent in legacy configurations.
    ///
    /// Deserialized leniently: an absent, `null`, empty, or non-string value becomes `None`
    /// instead of failing the parse of the whole configuration.
    #[serde(
        default,
        deserialize_with = "deserialize_lenient_environment_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub id: Option<Str>,
    /// Name of the environment.
    pub name: Str,
}

/// Deserializes a boolean, falling back to `false` for any value that is not a JSON boolean.
///
/// Server-controlled optional booleans must never fail the parse of the whole configuration. A
/// `null` or mistyped value would otherwise discard every flag and force SDKs onto their defaults.
fn deserialize_lenient_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // Deserialize to a generic `Value` first so that any JSON shape is consumed without error,
    // then keep only a real boolean. Anything else becomes `false`.
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value.as_bool().unwrap_or(false))
}

/// Deserializes an environment ID, keeping only a non-empty JSON string.
///
/// An empty ID means absent, matching the protobuf decoder, so both formats expose the same
/// identity.
fn deserialize_lenient_environment_id<'de, D>(deserializer: D) -> Result<Option<Str>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value.as_str().filter(|id| !id.is_empty()).map(Str::from))
}

fn deserialize_lenient_reason<'de, D>(
    deserializer: D,
) -> Result<Option<super::AssignmentReason>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

/// `TryParse` allows the subfield to fail parsing without failing the parsing of the whole
/// structure.
///
/// This can be helpful to isolate errors in a subtree. e.g., if configuration for one flag parses,
/// the rest of the flags are still usable.
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(untagged, from = "&serde_json::value::RawValue")]
pub enum TryParse<T> {
    /// Successfully parsed.
    Parsed(T),
    /// Parsing failed.
    ParseFailed(Box<serde_json::value::RawValue>),
}
impl<'de, T: Deserialize<'de>> From<&'de serde_json::value::RawValue> for TryParse<T> {
    fn from(raw_value: &'de serde_json::value::RawValue) -> Self {
        match serde_json::from_str(raw_value.get()) {
            Ok(value) => TryParse::Parsed(value),
            Err(_) => TryParse::ParseFailed(raw_value.to_owned()),
        }
    }
}
impl<T> From<TryParse<T>> for Option<T> {
    fn from(value: TryParse<T>) -> Self {
        match value {
            TryParse::Parsed(v) => Some(v),
            TryParse::ParseFailed(_) => None,
        }
    }
}
impl<'a, T> From<&'a TryParse<T>> for Option<&'a T> {
    fn from(value: &TryParse<T>) -> Option<&T> {
        match value {
            TryParse::Parsed(v) => Some(v),
            TryParse::ParseFailed(_) => None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
#[allow(missing_docs)]
pub(crate) struct FlagWire {
    pub key: Str,
    pub enabled: bool,
    pub variation_type: VariationType,
    pub variations: HashMap<String, VariationWire>,
    pub allocations: Vec<AllocationWire>,
}

/// Type of the variation.
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[allow(missing_docs)]
pub enum VariationType {
    String,
    Integer,
    Numeric,
    Boolean,
    Json,
}

impl From<VariationType> for FlagType {
    fn from(value: VariationType) -> FlagType {
        match value {
            VariationType::String => FlagType::String,
            VariationType::Integer => FlagType::Integer,
            VariationType::Numeric => FlagType::Float,
            VariationType::Boolean => FlagType::Boolean,
            VariationType::Json => FlagType::Object,
        }
    }
}

impl From<FlagType> for VariationType {
    fn from(value: FlagType) -> VariationType {
        match value {
            FlagType::String => VariationType::String,
            FlagType::Integer => VariationType::Integer,
            FlagType::Float => VariationType::Numeric,
            FlagType::Boolean => VariationType::Boolean,
            FlagType::Object => VariationType::Json,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
#[allow(missing_docs)]
pub(crate) struct VariationWire {
    pub key: Str,
    pub value: Arc<serde_json::value::RawValue>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
#[allow(missing_docs)]
pub(crate) struct AllocationWire {
    /// libdd-ffe extension preserving protobuf's exclusive time range end.
    #[serde(
        default,
        deserialize_with = "deserialize_lenient_bool",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub end_at_exclusive: bool,
    pub key: Str,
    #[serde(default)]
    pub rules: Option<Box<[RuleWire<ConditionWire>]>>,
    #[serde(default)]
    pub start_at: Option<Timestamp>,
    #[serde(default)]
    pub end_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub randomization_activated_at: Option<TryParse<OptOutTimestamp>>,
    pub splits: Vec<SplitWire>,
    #[serde(default = "default_do_log")]
    pub do_log: bool,
}

fn default_do_log() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(missing_docs)]
pub(crate) struct RuleWire<C = Condition> {
    pub conditions: Vec<C>,
}

// Dropped after one configuration is compiled. Cache failures too, so invalid
// flags cannot repeatedly compile the same pattern.
pub(super) type RegexCache = HashMap<Str, Option<Arc<Regex>>>;

impl RuleWire<ConditionWire> {
    pub(super) fn compile(self, regexes: &mut RegexCache) -> Result<RuleWire, EvaluationError> {
        Ok(RuleWire {
            conditions: self
                .conditions
                .into_iter()
                .map(|condition| Condition::compile(condition, regexes))
                .collect::<Result<_, _>>()?,
        })
    }
}

/// `Condition` is a check that given user `attribute` matches the condition `value` under the given
/// `operator`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "ConditionWire", into = "ConditionWire")]
pub(crate) struct Condition {
    pub attribute: Box<str>,
    pub check: ConditionCheck,
}

#[derive(Debug, Clone)]
pub(crate) enum ConditionCheck {
    FlagEvaluation {
        key: Str,
        expected_membership: bool,
        values: Box<[Box<str>]>,
    },
    Comparison {
        operator: ComparisonOperator,
        comparand: f64,
    },
    Regex {
        expected_match: bool,
        // Compile user-supplied regexes during ingestion so a failure rejects only the containing
        // flag before evaluation.
        regex: Arc<Regex>,
    },
    Membership {
        expected_membership: bool,
        values: MembershipValues,
    },
    Null {
        expected_null: bool,
    },
    SemverComparison {
        operator: SemverComparisonOperator,
        comparand: ExtendedVersion,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum ComparisonOperator {
    Gte,
    Gt,
    Lte,
    Lt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum SemverComparisonOperator {
    Eq,
    Neq,
    Lt,
    Lte,
    Gt,
    Gte,
}

impl From<ComparisonOperator> for ConditionOperator {
    fn from(value: ComparisonOperator) -> ConditionOperator {
        match value {
            ComparisonOperator::Gte => ConditionOperator::Gte,
            ComparisonOperator::Gt => ConditionOperator::Gt,
            ComparisonOperator::Lte => ConditionOperator::Lte,
            ComparisonOperator::Lt => ConditionOperator::Lt,
        }
    }
}

impl From<SemverComparisonOperator> for ConditionOperator {
    fn from(value: SemverComparisonOperator) -> ConditionOperator {
        match value {
            SemverComparisonOperator::Eq => ConditionOperator::SemverEq,
            SemverComparisonOperator::Neq => ConditionOperator::SemverNeq,
            SemverComparisonOperator::Lt => ConditionOperator::SemverLt,
            SemverComparisonOperator::Lte => ConditionOperator::SemverLte,
            SemverComparisonOperator::Gt => ConditionOperator::SemverGt,
            SemverComparisonOperator::Gte => ConditionOperator::SemverGte,
        }
    }
}

/// Wire (JSON) format for the `Condition`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(missing_docs)]
pub(crate) struct ConditionWire {
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub attribute: Option<Box<str>>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub flag_evaluation: Option<FlagEvaluationWire>,
    pub operator: ConditionOperator,
    pub value: ConditionValue,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct FlagEvaluationWire {
    pub key: Str,
}

// An absent selector is allowed, but an explicit null must not be treated as absent.
fn deserialize_present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

impl From<Condition> for ConditionWire {
    fn from(condition: Condition) -> Self {
        if let ConditionCheck::FlagEvaluation {
            key,
            expected_membership,
            values,
        } = condition.check
        {
            return Self {
                attribute: None,
                flag_evaluation: Some(FlagEvaluationWire { key }),
                operator: if expected_membership {
                    ConditionOperator::OneOf
                } else {
                    ConditionOperator::NotOneOf
                },
                value: ConditionValue::Multiple(values),
            };
        }
        let (operator, value) = match condition.check {
            ConditionCheck::FlagEvaluation { .. } => unreachable!("handled above"),
            ConditionCheck::Comparison {
                operator,
                comparand,
            } => (operator.into(), comparand.into()),
            ConditionCheck::Regex {
                expected_match,
                regex,
            } => (
                if expected_match {
                    ConditionOperator::Matches
                } else {
                    ConditionOperator::NotMatches
                },
                ConditionValue::Single(SingleConditionValue::String(Str::from(regex.as_str()))),
            ),
            ConditionCheck::Membership {
                expected_membership,
                values,
            } => (
                if expected_membership {
                    ConditionOperator::OneOf
                } else {
                    ConditionOperator::NotOneOf
                },
                ConditionValue::Multiple(values.into_values()),
            ),
            ConditionCheck::Null { expected_null } => {
                (ConditionOperator::IsNull, expected_null.into())
            }
            ConditionCheck::SemverComparison {
                operator,
                comparand,
            } => (
                operator.into(),
                ConditionValue::Single(SingleConditionValue::String(Str::from(
                    comparand.original.as_ref(),
                ))),
            ),
        };
        ConditionWire {
            attribute: Some(condition.attribute),
            flag_evaluation: None,
            operator,
            value,
        }
    }
}

impl From<ConditionWire> for Option<Condition> {
    fn from(value: ConditionWire) -> Self {
        Condition::try_from(value).ok()
    }
}

impl TryFrom<ConditionWire> for Condition {
    type Error = EvaluationError;

    fn try_from(condition: ConditionWire) -> Result<Self, Self::Error> {
        Self::compile(condition, &mut RegexCache::new())
    }
}

impl Condition {
    fn compile(
        condition: ConditionWire,
        regexes: &mut RegexCache,
    ) -> Result<Self, EvaluationError> {
        if let Some(reference) = condition.flag_evaluation {
            if condition.attribute.is_some() || reference.key.is_empty() {
                return Err(EvaluationError::ConfigurationParseError);
            }
            let expected_membership = match condition.operator {
                ConditionOperator::OneOf => true,
                ConditionOperator::NotOneOf => false,
                _ => return Err(EvaluationError::ConfigurationParseError),
            };
            let ConditionValue::Multiple(values) = condition.value else {
                return Err(EvaluationError::ConfigurationParseError);
            };
            return Ok(Self {
                attribute: "".into(),
                check: ConditionCheck::FlagEvaluation {
                    key: reference.key,
                    expected_membership,
                    values,
                },
            });
        }
        let attribute = condition
            .attribute
            .ok_or(EvaluationError::ConfigurationParseError)?;
        let check = match condition.operator {
            ConditionOperator::Matches | ConditionOperator::NotMatches => {
                let expected_match = condition.operator == ConditionOperator::Matches;

                let regex_string = match condition.value.singleton() {
                    Some(SingleConditionValue::String(s)) => s,
                    _ => {
                        tracing::warn!(
                            "failed to parse condition: {:?} condition with non-string condition value",
                            condition.operator
                        );
                        return Err(EvaluationError::ConfigurationParseError);
                    }
                };
                let regex = regexes
                    .entry(regex_string)
                    .or_insert_with_key(|pattern| Regex::new(pattern).ok().map(Arc::new))
                    .clone()
                    .ok_or_else(|| {
                        tracing::warn!("failed to parse condition: failed to compile regex");
                        EvaluationError::ConfigurationParseError
                    })?;

                ConditionCheck::Regex {
                    expected_match,
                    regex,
                }
            }
            ConditionOperator::Gte
            | ConditionOperator::Gt
            | ConditionOperator::Lte
            | ConditionOperator::Lt => {
                let operator = match condition.operator {
                    ConditionOperator::Gte => ComparisonOperator::Gte,
                    ConditionOperator::Gt => ComparisonOperator::Gt,
                    ConditionOperator::Lte => ComparisonOperator::Lte,
                    ConditionOperator::Lt => ComparisonOperator::Lt,
                    _ => unreachable!(),
                };

                // numeric comparison only
                let Some(condition_value) = condition.value.singleton().and_then(|v| v.as_number())
                else {
                    tracing::warn!("failed to parse condition: comparison value is not a number");
                    return Err(EvaluationError::ConfigurationParseError);
                };
                ConditionCheck::Comparison {
                    operator,
                    comparand: condition_value,
                }
            }
            ConditionOperator::OneOf | ConditionOperator::NotOneOf => {
                let expected_membership = condition.operator == ConditionOperator::OneOf;
                let values = match condition.value {
                    ConditionValue::Multiple(v) => v,
                    _ => {
                        tracing::warn!(
                            "failed to parse condition: membership condition with non-array value"
                        );
                        return Err(EvaluationError::ConfigurationParseError);
                    }
                };
                ConditionCheck::Membership {
                    expected_membership,
                    values: MembershipValues::new(values),
                }
            }
            ConditionOperator::IsNull => {
                let Some(expected_null) = condition.value.singleton().and_then(|v| v.as_boolean())
                else {
                    tracing::warn!(
                        "failed to parse condition: IS_NULL condition with non-boolean condition value"
                    );
                    return Err(EvaluationError::ConfigurationParseError);
                };
                ConditionCheck::Null { expected_null }
            }
            ConditionOperator::SemverEq
            | ConditionOperator::SemverNeq
            | ConditionOperator::SemverLt
            | ConditionOperator::SemverLte
            | ConditionOperator::SemverGt
            | ConditionOperator::SemverGte => {
                let operator = match condition.operator {
                    ConditionOperator::SemverEq => SemverComparisonOperator::Eq,
                    ConditionOperator::SemverNeq => SemverComparisonOperator::Neq,
                    ConditionOperator::SemverLt => SemverComparisonOperator::Lt,
                    ConditionOperator::SemverLte => SemverComparisonOperator::Lte,
                    ConditionOperator::SemverGt => SemverComparisonOperator::Gt,
                    ConditionOperator::SemverGte => SemverComparisonOperator::Gte,
                    _ => unreachable!(),
                };
                let semver_string = match condition.value.singleton() {
                    Some(SingleConditionValue::String(s)) => s,
                    _ => {
                        tracing::warn!(
                            "failed to parse condition: {:?} condition with non-string condition value",
                            condition.operator
                        );
                        return Err(EvaluationError::ConfigurationParseError);
                    }
                };
                let comparand = ExtendedVersion::parse(&semver_string).ok_or_else(|| {
                    tracing::warn!("failed to parse condition: invalid semver");
                    EvaluationError::ConfigurationParseError
                })?;
                ConditionCheck::SemverComparison {
                    operator,
                    comparand,
                }
            }
        };
        Ok(Condition { attribute, check })
    }
}

/// A semantic version with one or more numeric core components.
///
/// The UFC format permits abbreviated and extended core versions. Missing components compare as
/// zero; build metadata does not affect precedence, matching SemVer's comparison rules.
#[derive(Debug, Clone)]
pub(crate) struct ExtendedVersion {
    original: Box<str>,
    core: Box<[u64]>,
    normalized: semver::Version,
}

impl ExtendedVersion {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        let (without_build, build) = match value.split_once('+') {
            Some((version, build)) if !build.is_empty() && !build.contains('+') => {
                (version, Some(build))
            }
            Some(_) => return None,
            None => (value, None),
        };
        let (core, prerelease) = match without_build.split_once('-') {
            Some((core, prerelease)) if !prerelease.is_empty() => (core, Some(prerelease)),
            Some(_) => return None,
            None => (without_build, None),
        };

        let core: Box<[u64]> = core
            .split('.')
            .map(|component| {
                (!component.is_empty()
                    && component.bytes().all(|byte| byte.is_ascii_digit())
                    && (component == "0" || !component.starts_with('0')))
                .then(|| component.parse().ok())?
            })
            .collect::<Option<Vec<_>>>()?
            .into();
        if core.is_empty() {
            return None;
        }

        let mut normalized = format!(
            "{}.{}.{}",
            core[0],
            *core.get(1).unwrap_or(&0),
            *core.get(2).unwrap_or(&0)
        );
        if let Some(prerelease) = prerelease {
            normalized.push('-');
            normalized.push_str(prerelease);
        }
        if let Some(build) = build {
            normalized.push('+');
            normalized.push_str(build);
        }

        Some(Self {
            original: value.into(),
            core,
            normalized: semver::Version::parse(&normalized).ok()?,
        })
    }

    pub(crate) fn cmp_precedence(&self, other: &Self) -> Ordering {
        let component_ordering = self
            .core
            .iter()
            .copied()
            .chain(std::iter::repeat(0))
            .zip(other.core.iter().copied().chain(std::iter::repeat(0)))
            .take(self.core.len().max(other.core.len()))
            .find_map(|(left, right)| (left != right).then(|| left.cmp(&right)));

        component_ordering.unwrap_or_else(|| self.normalized.cmp_precedence(&other.normalized))
    }
}

/// Possible condition types.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub(crate) enum ConditionOperator {
    /// Matches regex. Condition value must be a regex string.
    Matches,
    /// Regex does not match. Condition value must be a regex string.
    NotMatches,
    /// Greater than or equal. Attribute and condition value must be numbers.
    Gte,
    /// Greater than. Attribute and condition value must be numbers.
    Gt,
    /// Less than or equal. Attribute and condition value must be numbers.
    Lte,
    /// Less than. Attribute and condition value must be numbers.
    Lt,
    /// One of values. Condition value must be a list of strings. Match is case-sensitive.
    OneOf,
    /// Not one of values. Condition value must be a list of strings. Match is case-sensitive.
    ///
    /// Null/absent attributes fail this condition automatically. (i.e., `null NOT_ONE_OF
    /// ["hello"]` is `false`)
    NotOneOf,
    /// Null check.
    ///
    /// Condition value must be a boolean. If it's `true`, this is a null check. If it's `false`,
    /// this is a not null check.
    IsNull,
    /// Semantic version equal. Condition value must be a semver string.
    SemverEq,
    /// Semantic version not equal. Condition value must be a semver string.
    SemverNeq,
    /// Semantic version less than. Condition value must be a semver string.
    SemverLt,
    /// Semantic version less than or equal. Condition value must be a semver string.
    SemverLte,
    /// Semantic version greater than. Condition value must be a semver string.
    SemverGt,
    /// Semantic version greater than or equal. Condition value must be a semver string.
    SemverGte,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
#[allow(missing_docs)]
pub(crate) enum ConditionValue {
    Single(SingleConditionValue),
    // Only string arrays are currently supported.
    Multiple(Box<[Box<str>]>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, derive_more::From)]
#[serde(untagged)]
#[allow(missing_docs)]
pub(crate) enum SingleConditionValue {
    Boolean(bool),
    Number(f64),
    String(Str),
}

impl SingleConditionValue {
    pub fn as_number(&self) -> Option<f64> {
        if let Self::Number(n) = self {
            Some(*n)
        } else {
            None
        }
    }

    pub fn as_boolean(&self) -> Option<bool> {
        if let Self::Boolean(v) = self {
            Some(*v)
        } else {
            None
        }
    }
}

impl ConditionValue {
    pub fn singleton(&self) -> Option<SingleConditionValue> {
        match self {
            ConditionValue::Single(v) => Some(v.clone()),
            ConditionValue::Multiple(arr) if arr.len() == 1 => {
                Some(SingleConditionValue::String(arr[0].as_ref().into()))
            }
            _ => None,
        }
    }
}

impl<T: Into<SingleConditionValue>> From<T> for ConditionValue {
    fn from(value: T) -> Self {
        Self::Single(value.into())
    }
}
impl From<Vec<String>> for ConditionValue {
    fn from(value: Vec<String>) -> Self {
        Self::Multiple(value.into_iter().map(|it| it.into()).collect())
    }
}

/// Value of a feature attached to a split. The server emits string, number or boolean values;
/// other value types are rejected during parsing.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum FeatureValue {
    String(Str),
    Number(f64),
    Boolean(bool),
}

/// A feature attached to a split.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Feature {
    pub key: Str,
    pub value: FeatureValue,
    pub destinations: Box<[Str]>,
}

/// Deserializes split `features` leniently: a missing, `null`, non-list or malformed field never
/// fails the flag. Entries with an unsupported value type, an empty key or no non-empty
/// destination are skipped; on a repeated key the first valid feature wins.
fn deserialize_features<'de, D>(deserializer: D) -> Result<Box<[Feature]>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde_json::{Value, value::RawValue};

    // Entries stay raw until each is parsed on its own: a number serde_json cannot represent,
    // such as 1e400, then skips its entry instead of failing the whole flag.
    let Some(raw) = Option::<&RawValue>::deserialize(deserializer)? else {
        return Ok(Box::default());
    };
    let Ok(entries) = serde_json::from_str::<Vec<&RawValue>>(raw.get()) else {
        return Ok(Box::default());
    };

    let mut features = Vec::new();
    let mut seen_keys = HashSet::new();
    for entry in entries {
        let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(entry.get()) else {
            continue;
        };

        let Some(key) = entry
            .get("key")
            .and_then(Value::as_str)
            .filter(|key| !key.is_empty())
        else {
            continue;
        };

        let value = match entry.get("value") {
            Some(Value::String(s)) => FeatureValue::String(Str::from(s.as_str())),
            Some(Value::Number(n)) => match n.as_f64() {
                Some(n) => FeatureValue::Number(n),
                None => continue,
            },
            Some(Value::Bool(b)) => FeatureValue::Boolean(*b),
            _ => continue,
        };

        let destinations: Vec<Str> = match entry.get("destinations") {
            Some(Value::Array(destinations)) => destinations
                .iter()
                .filter_map(Value::as_str)
                .filter(|destination| !destination.is_empty())
                .map(Str::from)
                .collect(),
            _ => Vec::new(),
        };
        if destinations.is_empty() {
            continue;
        }

        let key = Str::from(key);
        if seen_keys.insert(key.clone()) {
            features.push(Feature {
                key,
                value,
                destinations: destinations.into(),
            });
        }
    }

    Ok(features.into())
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
#[allow(missing_docs)]
pub(crate) struct SplitWire {
    /// libdd-ffe extension preserving the protobuf assignment reason. Backend `reason` fields
    /// are ignored, as they were before protobuf support.
    #[serde(
        rename = "protobufReason",
        default,
        deserialize_with = "deserialize_lenient_reason",
        skip_serializing_if = "Option::is_none"
    )]
    pub reason: Option<super::AssignmentReason>,
    pub shards: Vec<ShardWire>,
    pub variation_key: Str,
    #[serde(default)]
    pub serial_id: Option<i32>,
    #[serde(default, deserialize_with = "deserialize_features")]
    pub features: Box<[Feature]>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(missing_docs)]
pub(crate) struct ShardWire {
    /// libdd-ffe extension: protobuf salts already contain any separator. Full-range shards
    /// with this flag are kept, so they still require a targeting key.
    #[serde(
        default,
        deserialize_with = "deserialize_lenient_bool",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub salt_includes_separator: bool,
    pub salt: String,
    pub total_shards: NonZeroU32,
    pub ranges: Box<[ShardRange]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(missing_docs)]
pub struct ShardRange {
    pub start: u32,
    pub end: u32,
}
impl ShardRange {
    pub(crate) fn contains(&self, v: u32) -> bool {
        self.start <= v && v < self.end
    }
}

#[cfg(test)]
mod tests {
    use super::{Feature, FeatureValue, TryParse, UniversalFlagConfigWire};

    #[test]
    fn invalid_condition_diagnostics_do_not_log_rule_values() {
        for (operator, value) in [
            ("MATCHES", serde_json::json!("private-condition-canary[")),
            (
                "NOT_MATCHES",
                serde_json::json!("private-condition-canary["),
            ),
            ("GT", serde_json::json!("private-condition-canary")),
            ("ONE_OF", serde_json::json!("private-condition-canary")),
            ("SEMVER_EQ", serde_json::json!("private-condition-canary")),
        ] {
            let condition: super::ConditionWire = serde_json::from_value(serde_json::json!({
                "attribute":"country", "operator":operator, "value":value,
            }))
            .unwrap();
            crate::test_logging::start_log_capture();
            assert!(super::Condition::try_from(condition).is_err());
            let logs = crate::test_logging::captured_logs();
            assert!(
                logs.iter()
                    .any(|record| record.level == tracing::Level::WARN)
            );
            assert!(
                logs.iter()
                    .all(|record| !record.message.contains("private-condition-canary"))
            );
        }
    }

    #[test]
    fn protobuf_json_extensions_do_not_reject_previously_ignored_values() {
        for value in [
            serde_json::Value::Null,
            serde_json::json!("FUTURE_REASON"),
            serde_json::json!(42),
            serde_json::json!({"future":true}),
        ] {
            let allocation: super::AllocationWire = serde_json::from_value(serde_json::json!({
                "key":"allocation", "endAtExclusive":value, "splits":[{
                    "variationKey":"on", "protobufReason":value, "shards":[{
                        "salt":"salt", "saltIncludesSeparator":value, "totalShards":100,
                        "ranges":[{"start":0,"end":100}]
                    }]
                }]
            }))
            .unwrap();
            assert!(!allocation.end_at_exclusive);
            assert!(allocation.splits[0].reason.is_none());
            assert!(!allocation.splits[0].shards[0].salt_includes_separator);
        }
    }

    #[test]
    fn known_protobuf_json_extensions_round_trip() {
        let value = serde_json::json!({
            "key":"allocation", "endAtExclusive":true, "splits":[{
                "variationKey":"on", "protobufReason":"UNKNOWN", "shards":[{
                    "salt":"salt", "saltIncludesSeparator":true, "totalShards":100,
                    "ranges":[{"start":0,"end":100}]
                }]
            }]
        });
        let allocation: super::AllocationWire = serde_json::from_value(value).unwrap();
        let roundtrip: super::AllocationWire =
            serde_json::from_slice(&serde_json::to_vec(&allocation).unwrap()).unwrap();
        assert!(roundtrip.end_at_exclusive);
        assert_eq!(
            roundtrip.splits[0].reason,
            Some(super::super::AssignmentReason::Unknown)
        );
        assert!(roundtrip.splits[0].shards[0].salt_includes_separator);
    }

    #[test]
    fn backend_split_reasons_do_not_override_derived_reasons() {
        let allocation: super::AllocationWire = serde_json::from_value(serde_json::json!({
            "key":"allocation", "splits":[{"variationKey":"on", "reason":"STATIC", "shards":[]}]
        }))
        .unwrap();
        assert!(allocation.splits[0].reason.is_none());
    }

    fn parse_features(features_json: &str) -> Vec<Feature> {
        let json = format!(
            r#"{{
              "createdAt": "2024-07-18T00:00:00Z",
              "environment": {{ "name": "test" }},
              "flags": {{ "my_flag": {{
                "key": "my_flag",
                "enabled": true,
                "variationType": "BOOLEAN",
                "variations": {{}},
                "allocations": [{{
                  "key": "static",
                  "splits": [{{
                    "variationKey": "on",
                    "shards": [],
                    "features": {features_json}
                  }}]
                }}]
              }} }}
            }}"#
        );
        let ufc: UniversalFlagConfigWire =
            serde_json::from_str(&json).unwrap_or_else(|e| panic!("must parse: {e}"));
        match ufc.flags.get("my_flag").unwrap() {
            TryParse::Parsed(flag) => flag.allocations[0].splits[0].features.clone().into(),
            TryParse::ParseFailed(_) => panic!("flag must parse"),
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; serde parsing of server responses")]
    #[test]
    fn features_parse_with_mixed_value_types() {
        let features = parse_features(
            r#"[
                { "key": "holdout.key", "value": "abc", "destinations": ["HOOK"] },
                { "key": "holdout.fraction", "value": 0.25,
                  "destinations": ["EXPOSURE", "not-a-known-destination"] },
                { "key": "holdout.enabled", "value": false, "destinations": ["HOOK"] },
                { "key": "holdout.count", "value": 3, "destinations": ["EVALUATION"] }
            ]"#,
        );

        assert_eq!(features.len(), 4);
        assert_eq!(
            &features[0],
            &Feature {
                key: "holdout.key".into(),
                value: FeatureValue::String("abc".into()),
                destinations: ["HOOK"].into_iter().map(|d: &str| d.into()).collect(),
            }
        );
        assert_eq!(features[1].value, FeatureValue::Number(0.25));
        // Unknown destinations pass through; language SDKs decide what to do with them.
        assert_eq!(features[1].destinations.len(), 2);
        assert_eq!(features[2].value, FeatureValue::Boolean(false));
        assert_eq!(features[3].value, FeatureValue::Number(3.0));
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; serde parsing of server responses")]
    #[test]
    fn features_field_is_lenient() {
        // A missing, `null`, non-list or malformed `features` field never fails the flag.
        for features_json in [
            r#"null"#,
            r#""text""#,
            r#"3"#,
            r#"{}"#,
            r#"[0, "text", null]"#,
            r#"1e400"#,
        ] {
            let features = parse_features(features_json);
            assert!(
                features.is_empty(),
                "features {features_json} must parse leniently to nothing"
            );
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; serde parsing of server responses")]
    #[test]
    fn features_skip_entries_with_unrepresentable_numbers() {
        let features = parse_features(
            r#"[
                { "key": "too-large", "value": 1e400, "destinations": ["HOOK"] },
                { "key": "valid", "value": "v", "destinations": ["HOOK"] }
            ]"#,
        );

        assert_eq!(features.len(), 1);
        assert_eq!(features[0].key.as_str(), "valid");
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; serde parsing of server responses")]
    #[test]
    fn features_skip_invalid_entries() {
        let features = parse_features(
            r#"[
                { "key": "unsupported-value", "value": [1, 2], "destinations": ["HOOK"] },
                { "key": "unsupported-value-object", "value": {}, "destinations": ["HOOK"] },
                { "key": "null-value", "value": null, "destinations": ["HOOK"] },
                { "key": "", "value": "empty-key", "destinations": ["HOOK"] },
                { "key": "no-destinations", "value": "v" },
                { "key": "empty-destinations", "value": "v", "destinations": [] },
                { "key": "blank-destinations", "value": "v", "destinations": ["", ""] },
                { "key": "non-string-destinations", "value": "v", "destinations": [1, true] },
                { "key": "non-list-destinations", "value": "v", "destinations": "HOOK" },
                { "key": "valid", "value": "v", "destinations": ["HOOK", ""] }
            ]"#,
        );

        assert_eq!(features.len(), 1);
        assert_eq!(features[0].key.as_str(), "valid");
        assert_eq!(features[0].destinations.len(), 1);
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; serde parsing of server responses")]
    #[test]
    fn features_keep_first_valid_entry_on_repeated_key() {
        let features = parse_features(
            r#"[
                { "key": "repeated", "value": "first", "destinations": ["HOOK"] },
                { "key": "repeated", "value": "second", "destinations": ["EXPOSURE"] },
                { "key": "invalid-first", "value": [], "destinations": ["HOOK"] },
                { "key": "invalid-first", "value": "valid-after-invalid", "destinations": ["HOOK"] }
            ]"#,
        );

        assert_eq!(features.len(), 2);
        assert_eq!(features[0].value, FeatureValue::String("first".into()));
        assert_eq!(features[0].destinations.len(), 1);
        assert_eq!(
            features[1].value,
            FeatureValue::String("valid-after-invalid".into())
        );
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; serde parsing of server responses")]
    #[test]
    fn observe_full_evaluation_data_defaults_to_false_when_absent() {
        let ufc: UniversalFlagConfigWire = serde_json::from_str(
            r#"
              {
                "createdAt": "2024-07-18T00:00:00Z",
                "environment": { "name": "test" },
                "flags": {}
              }
            "#,
        )
        .unwrap();
        assert!(!ufc.observe_full_evaluation_data);
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; serde parsing of server responses")]
    #[test]
    fn observe_full_evaluation_data_parses_when_present() {
        let ufc: UniversalFlagConfigWire = serde_json::from_str(
            r#"
              {
                "createdAt": "2024-07-18T00:00:00Z",
                "environment": { "name": "test" },
                "observeFullEvaluationData": true,
                "flags": {}
              }
            "#,
        )
        .unwrap();
        assert!(ufc.observe_full_evaluation_data);
    }

    /// A malformed value for this field must never discard the rest of the configuration. Each
    /// case must parse, fall back to `false`, and keep the sibling flag usable.
    #[cfg_attr(miri, ignore = "no unsafe in path; serde parsing of server responses")]
    #[test]
    fn observe_full_evaluation_data_falls_back_to_false_when_malformed() {
        for malformed in [r#"null"#, r#""true""#, r#"1"#, r#"{}"#, r#"[]"#] {
            let json = format!(
                r#"
                  {{
                    "createdAt": "2024-07-18T00:00:00Z",
                    "environment": {{ "name": "test" }},
                    "observeFullEvaluationData": {malformed},
                    "flags": {{ "my_flag": {{
                      "key": "my_flag",
                      "enabled": true,
                      "variationType": "BOOLEAN",
                      "variations": {{}},
                      "allocations": []
                    }} }}
                  }}
                "#
            );
            let ufc: UniversalFlagConfigWire = serde_json::from_str(&json)
                .unwrap_or_else(|e| panic!("value {malformed} must not fail the parse: {e}"));
            assert!(
                !ufc.observe_full_evaluation_data,
                "value {malformed} must fall back to false"
            );
            assert!(
                ufc.flags.contains_key("my_flag"),
                "value {malformed} must not discard sibling flags"
            );
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; serde parsing of server responses")]
    #[test]
    fn parse_partially_if_unexpected() {
        let ufc: UniversalFlagConfigWire = serde_json::from_str(
            r#"
              {
                "id": "1",
                "createdAt": "2024-07-18T00:00:00Z",
                "format": "SERVER",
                "environment": {
                  "name": "test"
                },
                "flags": {
                  "success": {
                    "key": "success",
                    "enabled": true,
                    "variationType": "BOOLEAN",
                    "variations": {},
                    "allocations": []
                  },
                  "fail_parsing": {
                    "key": "fail_parsing",
                    "enabled": true,
                    "variationType": "NEW_TYPE",
                    "variations": {},
                    "allocations": []
                  }
                }
              }
            "#,
        )
        .unwrap();
        assert!(
            matches!(ufc.flags.get("success").unwrap(), TryParse::Parsed(_)),
            "{:?} should match TryParse::Parsed(_)",
            ufc.flags.get("success").unwrap()
        );
        assert!(
            matches!(
                ufc.flags.get("fail_parsing").unwrap(),
                TryParse::ParseFailed(_)
            ),
            "{:?} should match TryParse::ParseFailed(_)",
            ufc.flags.get("fail_parsing").unwrap()
        );
    }
}
