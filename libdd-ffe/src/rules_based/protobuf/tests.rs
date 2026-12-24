// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::rules_based::{
    AssignmentReason, AssignmentValue, Configuration, EvaluationContext, EvaluationError,
    EvaluationOptions, ExpectedFlagType, ExperimentationOptOutMode,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{collections::HashMap, sync::Arc};

fn fixture() -> FlagsConfiguration {
    let wires: Value =
        serde_json::from_str(include_str!("../../../tests/data/portable-rules.json")).unwrap();
    let bytes = STANDARD
        .decode(wires["initial"]["rules"]["response"].as_str().unwrap())
        .unwrap();
    FlagsConfiguration::decode(bytes.as_slice()).unwrap()
}

fn compile(value: &FlagsConfiguration) -> Configuration {
    Configuration::from_server_response(
        UniversalFlagConfig::from_protobuf(&value.encode_to_vec()).unwrap(),
    )
}

fn context(country: &str) -> EvaluationContext {
    EvaluationContext::new(
        Some("subject".into()),
        Arc::new(HashMap::from([("country".into(), country.into())])),
    )
}

#[test]
fn environment_id_is_preserved_and_empty_means_absent() {
    for (id, expected) in [
        (
            "11111111-1111-4111-8111-111111111111",
            Some("11111111-1111-4111-8111-111111111111"),
        ),
        ("", None),
    ] {
        let mut wire = fixture();
        wire.environment_id = id.into();
        let flags = UniversalFlagConfig::from_protobuf(&wire.encode_to_vec()).unwrap();
        let roundtrip = Configuration::from_server_response(
            UniversalFlagConfig::from_json(flags.to_json().to_vec()).unwrap(),
        );
        for config in [Configuration::from_server_response(flags), roundtrip] {
            assert_eq!(config.environment_id(), expected);
            assert_eq!(config.environment(), "prod");
        }
    }
}

#[test]
fn portable_fixture_uses_existing_evaluator_and_preserves_metadata() {
    let wire = fixture();
    let flags = UniversalFlagConfig::from_protobuf(&wire.encode_to_vec()).unwrap();
    let roundtrip = Configuration::from_server_response(
        UniversalFlagConfig::from_json(flags.to_json().to_vec()).unwrap(),
    );
    for config in [Configuration::from_server_response(flags), roundtrip] {
        assert_eq!(config.environment(), "prod");
        for (country, value, variant, reason, allocation) in [
            (
                "US",
                true,
                "on",
                AssignmentReason::TargetingMatch,
                "allocation",
            ),
            ("FR", false, "off", AssignmentReason::Split, "fallback"),
        ] {
            let result = config
                .eval_flag(
                    "test-flag",
                    &context(country),
                    ExpectedFlagType::Boolean,
                    Utc::now(),
                )
                .unwrap();
            assert_eq!(result.value, AssignmentValue::Boolean(value));
            assert_eq!(result.variation_key.as_str(), variant);
            assert_eq!(result.allocation_key.as_str(), allocation);
            assert_eq!(result.reason, reason);
            assert_eq!(result.serial_id, Some(7));
            assert!(result.do_log);
        }
    }
}

#[test]
fn invalid_and_unsupported_flags_are_isolated() {
    let mut wire = fixture();
    let good = wire.flags["test-flag"].clone();
    let mut future = good.clone();
    future.minimum_feature_level = 1;
    let mut invalid = good.clone();
    invalid.allocations[0].splits[0].variation_index = u32::MAX;
    wire.flags.insert("future".into(), future);
    wire.flags.insert("invalid".into(), invalid);
    let config = compile(&wire);
    for key in ["future", "invalid"] {
        assert!(matches!(
            config.eval_flag(key, &context("US"), ExpectedFlagType::Boolean, Utc::now()),
            Err(EvaluationError::FlagConfigurationInvalid)
        ));
    }
    assert!(
        config
            .eval_flag(
                "test-flag",
                &context("US"),
                ExpectedFlagType::Boolean,
                Utc::now()
            )
            .is_ok()
    );
}

#[test]
fn malformed_protobuf_and_timestamp_have_sanitized_errors() {
    assert!(matches!(
        UniversalFlagConfig::from_protobuf(&[10]),
        Err(ProtobufConfigurationError::Decode(_))
    ));
    let mut wire = fixture();
    wire.created_at = Some(prost_types::Timestamp {
        seconds: 0,
        nanos: -1,
    });
    assert_eq!(
        UniversalFlagConfig::from_protobuf(&wire.encode_to_vec())
            .unwrap_err()
            .to_string(),
        "invalid protobuf configuration timestamp"
    );
}

#[test]
fn invalid_protobuf_regex_diagnostics_do_not_log_rule_values() {
    for negate in [false, true] {
        let mut wire = fixture();
        wire.flags
            .insert("healthy".into(), wire.flags["test-flag"].clone());
        wire.regexes = vec!["private-regex-canary[".into()];
        let index = u32::try_from(wire.conditions.len()).unwrap();
        wire.conditions.push(wire::Condition {
            kind: Some(condition::Kind::Regex(wire::RegexCondition {
                attribute_index: country_attribute(&wire),
                regex_index: 0,
                negate,
            })),
        });
        wire.flags.get_mut("test-flag").unwrap().allocations[0].targeting_condition_index =
            Some(index);
        crate::test_logging::start_log_capture();
        let config = compile(&wire);
        assert_invalid_flag(&config, "test-flag");
        assert!(
            config
                .eval_flag(
                    "healthy",
                    &context("US"),
                    ExpectedFlagType::Boolean,
                    Utc::now()
                )
                .is_ok()
        );
        let logs = crate::test_logging::captured_logs();
        assert!(
            logs.iter()
                .any(|record| record.level == tracing::Level::WARN)
        );
        assert!(
            logs.iter()
                .all(|record| !record.message.contains("private-regex-canary"))
        );
    }
}

#[test]
fn shared_protobuf_regexes_compile_once_per_configuration() {
    use crate::rules_based::ufc::ConditionCheck;

    fn regexes(flags: &UniversalFlagConfig) -> Vec<&Arc<libdd_regex::Regex>> {
        flags
            .compiled
            .flags
            .values()
            .flat_map(|flag| &flag.as_ref().unwrap().allocations)
            .flat_map(|allocation| &allocation.rules)
            .flat_map(|rule| &rule.conditions)
            .filter_map(|condition| match &condition.check {
                ConditionCheck::Regex { regex, .. } => Some(regex),
                _ => None,
            })
            .collect()
    }

    let mut wire = fixture();
    let attribute_index = country_attribute(&wire);
    // Duplicate table entries must also share compilation by pattern text.
    wire.regexes = vec![r"\w{100}".into(); 2];
    wire.conditions[0].kind = Some(condition::Kind::Regex(wire::RegexCondition {
        attribute_index,
        regex_index: 0,
        negate: false,
    }));
    let negated = u32::try_from(wire.conditions.len()).unwrap();
    wire.conditions.push(wire::Condition {
        kind: Some(condition::Kind::Regex(wire::RegexCondition {
            attribute_index,
            regex_index: 1,
            negate: true,
        })),
    });
    let repeated = u32::try_from(wire.conditions.len()).unwrap();
    wire.conditions.push(wire::Condition {
        kind: Some(condition::Kind::All(wire::ConditionOperands {
            condition_indexes: vec![0; 1500],
        })),
    });
    wire.flags.get_mut("test-flag").unwrap().allocations[0].targeting_condition_index =
        Some(repeated);
    let mut sibling = wire.flags["test-flag"].clone();
    let allocation = &mut sibling.allocations[0];
    allocation.targeting_condition_index = Some(negated);
    allocation.partition_key = vec![wire::PartitionKey {
        kind: Some(partition_key::Kind::Time(wire::TimePartitionKey {})),
    }];
    let split = allocation.splits[0].clone();
    allocation.splits = [1000, 1001]
        .into_iter()
        .map(|from| {
            let mut split = split.clone();
            split.ranges = vec![wire::PartitionRange {
                from: Some(from),
                to: None,
            }];
            split
        })
        .collect();
    wire.flags.insert("negated".into(), sibling);

    let flags = UniversalFlagConfig::from_protobuf(&wire.encode_to_vec()).unwrap();
    let shared = regexes(&flags);
    assert_eq!(shared.len(), 1502);
    assert!(shared.iter().all(|regex| Arc::ptr_eq(shared[0], regex)));
    let roundtrip = UniversalFlagConfig::from_json(flags.to_json().to_vec()).unwrap();
    let reloaded = regexes(&roundtrip);
    assert_eq!(reloaded.len(), shared.len());
    assert!(reloaded.iter().all(|regex| Arc::ptr_eq(reloaded[0], regex)));
    // A new configuration owns a fresh cache; no compiled state leaks between loads.
    assert!(!Arc::ptr_eq(shared[0], reloaded[0]));
    assert_eq!(flags.to_json(), roundtrip.to_json());

    for flags in [flags, roundtrip] {
        let config = Configuration::from_server_response(flags);
        for (key, country, expected) in [
            ("test-flag", "x".repeat(100), true),
            ("test-flag", "US".into(), false),
            ("negated", "US".into(), true),
            ("negated", "x".repeat(100), false),
        ] {
            assert_eq!(
                config
                    .eval_flag(
                        key,
                        &context(&country),
                        ExpectedFlagType::Boolean,
                        Utc::now()
                    )
                    .unwrap()
                    .value,
                AssignmentValue::Boolean(expected)
            );
        }
    }
}

#[test]
fn numeric_values_round_trip_exactly() {
    // These finite values lose precision in serde_json's default float parser.
    for value in [1.0715660391465826e-75, 2157596197763573.0] {
        let mut wire = fixture();
        let flag = wire.flags.get_mut("test-flag").unwrap();
        flag.variation_type = i32::from(wire::VariationType::Numeric);
        for variation in &mut flag.variations {
            variation.value = Some(variation::Value::NumericValue(value));
        }
        let flags = UniversalFlagConfig::from_protobuf(&wire.encode_to_vec()).unwrap();
        let roundtrip = UniversalFlagConfig::from_json(flags.to_json().to_vec()).unwrap();
        for flags in [flags, roundtrip] {
            let result = Configuration::from_server_response(flags)
                .eval_flag(
                    "test-flag",
                    &context("US"),
                    ExpectedFlagType::Float,
                    Utc::now(),
                )
                .unwrap();
            let AssignmentValue::Float(actual) = result.value else {
                panic!("unexpected value: {:?}", result.value);
            };
            assert_eq!(
                actual.to_bits(),
                value.to_bits(),
                "{value:e} became {actual:e}"
            );
        }
    }
}

#[test]
fn numeric_comparands_round_trip_exactly() {
    use crate::rules_based::ufc::ConditionCheck;

    for value in [1.0715660391465826e-75, 2157596197763573.0] {
        let mut wire = fixture();
        wire.conditions[0].kind = Some(condition::Kind::Numeric(wire::NumericCondition {
            attribute_index: country_attribute(&wire),
            comparator: i32::from(wire::NumericComparator::LessThanOrEqual),
            comparand: value,
        }));
        let flags = UniversalFlagConfig::from_protobuf(&wire.encode_to_vec()).unwrap();
        let roundtrip = UniversalFlagConfig::from_json(flags.to_json().to_vec()).unwrap();
        for flags in [flags, roundtrip] {
            let check = &flags.compiled.flags["test-flag"]
                .as_ref()
                .unwrap()
                .allocations[0]
                .rules[0]
                .conditions[0]
                .check;
            let ConditionCheck::Comparison { comparand, .. } = check else {
                panic!("unexpected condition: {check:?}");
            };
            assert_eq!(comparand.to_bits(), value.to_bits());
            let subject = EvaluationContext::new(
                Some("subject".into()),
                Arc::new(HashMap::from([("country".into(), value.into())])),
            );
            assert_eq!(
                Configuration::from_server_response(flags)
                    .eval_flag("test-flag", &subject, ExpectedFlagType::Boolean, Utc::now(),)
                    .unwrap()
                    .value,
                AssignmentValue::Boolean(true)
            );
        }
    }
}

#[test]
fn integer_and_json_variations_keep_their_types() {
    let mut wire = fixture();
    let template = wire.flags["test-flag"].clone();
    for (name, kind, value) in [
        (
            "integer",
            2,
            variation::Value::IntegerValue(9_007_199_254_740_993),
        ),
        ("json", 5, variation::Value::JsonStringIndex(0)),
    ] {
        let mut flag = template.clone();
        flag.variation_type = kind;
        for variation in &mut flag.variations {
            variation.value = Some(value);
        }
        wire.flags.insert(name.into(), flag);
    }
    wire.json_strings = vec!["null".into()];
    let config = compile(&wire);
    let result = config
        .eval_flag(
            "integer",
            &context("US"),
            ExpectedFlagType::Integer,
            Utc::now(),
        )
        .unwrap();
    assert_eq!(result.value.as_integer(), Some(9_007_199_254_740_993));
    let result = config
        .eval_flag("json", &context("US"), ExpectedFlagType::Object, Utc::now())
        .unwrap();
    assert_eq!(result.value.as_json(), Some(&Value::Null));
}

#[test]
fn cycles_unknown_conditions_and_bad_references_do_not_match() {
    for kind in [
        None,
        Some(condition::Kind::All(wire::ConditionOperands {
            condition_indexes: vec![0],
        })),
        Some(condition::Kind::StringMembership(
            wire::StringMembershipCondition {
                attribute_index: u32::MAX,
                string_indexes: vec![],
                negate: true,
            },
        )),
    ] {
        let mut wire = fixture();
        wire.conditions[0].kind = kind;
        let config = compile(&wire);
        assert!(matches!(
            config.eval_flag(
                "test-flag",
                &context("US"),
                ExpectedFlagType::Boolean,
                Utc::now()
            ),
            Err(EvaluationError::FlagConfigurationInvalid)
        ));
    }
}

#[test]
fn reached_forward_and_self_condition_references_reject_only_the_affected_flag() {
    for all in [true, false] {
        for child in [0, 1] {
            let mut wire = fixture();
            let mut healthy = wire.flags["test-flag"].clone();
            healthy.allocations[0].targeting_condition_index = None;
            wire.flags.insert("healthy".into(), healthy);
            let leaf = wire.conditions[0].clone();
            let operands = wire::ConditionOperands {
                condition_indexes: vec![child],
            };
            wire.conditions = vec![
                wire::Condition {
                    kind: Some(if all {
                        condition::Kind::All(operands)
                    } else {
                        condition::Kind::Any(operands)
                    }),
                },
                leaf,
            ];
            let mut visits = 0;
            assert!(matches!(
                wire.rules(0, 0, &mut visits, &mut ResponseBudget::new()),
                Err(Reject::Malformed)
            ));
            assert_eq!(visits, 1);
            let config = compile(&wire);
            assert_invalid_flag(&config, "test-flag");
            assert_eq!(
                config
                    .eval_flag(
                        "healthy",
                        &context("US"),
                        ExpectedFlagType::Boolean,
                        Utc::now()
                    )
                    .unwrap()
                    .value,
                AssignmentValue::Boolean(true)
            );
        }
    }
}

#[test]
fn backward_condition_chains_enforce_the_depth_boundary_without_cycles() {
    for (depth, valid) in [(MAX_DEPTH - 1, true), (MAX_DEPTH, false)] {
        let mut wire = fixture();
        let mut previous = 0;
        for _ in 0..depth {
            let index = u32::try_from(wire.conditions.len()).unwrap();
            wire.conditions.push(wire::Condition {
                kind: Some(condition::Kind::All(wire::ConditionOperands {
                    condition_indexes: vec![previous],
                })),
            });
            previous = index;
        }
        wire.flags.get_mut("test-flag").unwrap().allocations[0].targeting_condition_index =
            Some(previous);
        let mut visits = 0;
        let rules = wire.rules(previous, 0, &mut visits, &mut ResponseBudget::new());
        let config = compile(&wire);
        if valid {
            assert!(rules.is_ok());
            assert_eq!(
                config
                    .eval_flag(
                        "test-flag",
                        &context("US"),
                        ExpectedFlagType::Boolean,
                        Utc::now()
                    )
                    .unwrap()
                    .value,
                AssignmentValue::Boolean(true)
            );
        } else {
            assert!(matches!(rules, Err(Reject::Limit)));
            assert_invalid_flag(&config, "test-flag");
        }
        assert_eq!(visits, depth + 1);
    }
}

#[test]
fn empty_boolean_groups_preserve_their_truth_values() {
    for (all, expected) in [(true, true), (false, false)] {
        let mut wire = fixture();
        let operands = wire::ConditionOperands {
            condition_indexes: vec![],
        };
        wire.conditions[0].kind = Some(if all {
            condition::Kind::All(operands)
        } else {
            condition::Kind::Any(operands)
        });
        let result = compile(&wire)
            .eval_flag(
                "test-flag",
                &context("FR"),
                ExpectedFlagType::Boolean,
                Utc::now(),
            )
            .unwrap();
        assert_eq!(result.value, AssignmentValue::Boolean(expected));
    }
}

fn dependency_fixture() -> FlagsConfiguration {
    let mut wire = fixture();
    wire.flags
        .insert("healthy".into(), wire.flags["test-flag"].clone());
    let country = wire.conditions[0].clone();
    let Some(condition::Kind::StringMembership(mut opposite)) = country.kind.clone() else {
        panic!("fixture must contain a country membership condition");
    };
    opposite.negate = !opposite.negate;
    let dependency_key = u32::try_from(wire.strings.len()).unwrap();
    wire.strings.push("dependency".into());
    let variant_key = u32::try_from(wire.strings.len()).unwrap();
    wire.strings.push("on".into());
    // The three leaves are country=US, dependency variant=on, and country!=US.
    wire.conditions = vec![
        country,
        wire::Condition {
            kind: Some(condition::Kind::FlagEvaluationStringMembership(
                wire::FlagEvaluationStringMembershipCondition {
                    flag_key_string_index: dependency_key,
                    variant_key_string_indexes: vec![variant_key],
                    negate: false,
                },
            )),
        },
        wire::Condition {
            kind: Some(condition::Kind::StringMembership(opposite)),
        },
    ];
    wire
}

#[test]
fn dependency_distribution_rejects_only_the_affected_flag() {
    for dependency_exists in [false, true] {
        let mut wire = dependency_fixture();
        if dependency_exists {
            let mut dependency = wire.flags["healthy"].clone();
            dependency.allocations[0].targeting_condition_index = None;
            wire.flags.insert("dependency".into(), dependency);
        }
        wire.conditions.extend([
            wire::Condition {
                kind: Some(condition::Kind::Any(wire::ConditionOperands {
                    condition_indexes: vec![0, 1],
                })),
            },
            wire::Condition {
                kind: Some(condition::Kind::All(wire::ConditionOperands {
                    condition_indexes: vec![3, 2],
                })),
            },
        ]);
        wire.flags.get_mut("test-flag").unwrap().allocations[0].targeting_condition_index = Some(4);
        let config = compile(&wire);
        assert_invalid_flag(&config, "test-flag");
        assert!(
            config
                .eval_flag(
                    "healthy",
                    &context("US"),
                    ExpectedFlagType::Boolean,
                    Utc::now()
                )
                .is_ok()
        );
    }
}

#[test]
fn dependency_rewrites_cannot_duplicate_or_eliminate_evaluations() {
    for (operands, conjunction) in [
        (vec![0, 2], vec![1, 3]),
        (vec![0, 2], vec![3, 1]),
        (vec![], vec![1, 3]),
    ] {
        let mut wire = dependency_fixture();
        wire.conditions.extend([
            wire::Condition {
                kind: Some(condition::Kind::Any(wire::ConditionOperands {
                    condition_indexes: operands,
                })),
            },
            wire::Condition {
                kind: Some(condition::Kind::All(wire::ConditionOperands {
                    condition_indexes: conjunction,
                })),
            },
        ]);
        wire.flags.get_mut("test-flag").unwrap().allocations[0].targeting_condition_index = Some(4);
        assert_invalid_flag(&compile(&wire), "test-flag");
    }
}

#[test]
fn direct_dependency_groups_preserve_short_circuiting() {
    for (all, country, expected, reaches_dependency) in
        [(true, "FR", false, "US"), (false, "US", true, "FR")]
    {
        let mut wire = dependency_fixture();
        let operands = wire::ConditionOperands {
            condition_indexes: vec![0, 1],
        };
        wire.conditions.push(wire::Condition {
            kind: Some(if all {
                condition::Kind::All(operands)
            } else {
                condition::Kind::Any(operands)
            }),
        });
        wire.flags.get_mut("test-flag").unwrap().allocations[0].targeting_condition_index = Some(3);
        let config = compile(&wire);
        let result = config
            .eval_flag(
                "test-flag",
                &context(country),
                ExpectedFlagType::Boolean,
                Utc::now(),
            )
            .unwrap();
        assert_eq!(result.value, AssignmentValue::Boolean(expected));
        assert!(matches!(
            config.eval_flag(
                "test-flag",
                &context(reaches_dependency),
                ExpectedFlagType::Boolean,
                Utc::now()
            ),
            Err(EvaluationError::DependencyEvaluationFailed { .. })
        ));
        let mut dependency = wire.flags["healthy"].clone();
        dependency.allocations[0].targeting_condition_index = None;
        wire.flags.insert("dependency".into(), dependency);
        let result = compile(&wire)
            .eval_flag(
                "test-flag",
                &context(reaches_dependency),
                ExpectedFlagType::Boolean,
                Utc::now(),
            )
            .unwrap();
        assert_eq!(result.value, AssignmentValue::Boolean(true));
    }
}

#[test]
fn pure_prefixes_and_identity_groups_preserve_dependency_short_circuiting() {
    for (disjunction, conjunction, country, expected, reaches_dependency) in [
        (vec![2, 1], vec![0, 3], "FR", false, "US"),
        (vec![0, 1], vec![3, 4], "US", true, "FR"),
        (vec![0, 1], vec![4, 3], "US", true, "FR"),
    ] {
        let mut wire = dependency_fixture();
        wire.conditions.extend([
            wire::Condition {
                kind: Some(condition::Kind::Any(wire::ConditionOperands {
                    condition_indexes: disjunction,
                })),
            },
            wire::Condition {
                kind: Some(condition::Kind::All(wire::ConditionOperands::default())),
            },
            wire::Condition {
                kind: Some(condition::Kind::All(wire::ConditionOperands {
                    condition_indexes: conjunction,
                })),
            },
        ]);
        wire.flags.get_mut("test-flag").unwrap().allocations[0].targeting_condition_index = Some(5);
        let config = compile(&wire);
        let result = config
            .eval_flag(
                "test-flag",
                &context(country),
                ExpectedFlagType::Boolean,
                Utc::now(),
            )
            .unwrap();
        assert_eq!(result.value, AssignmentValue::Boolean(expected));
        assert!(matches!(
            config.eval_flag(
                "test-flag",
                &context(reaches_dependency),
                ExpectedFlagType::Boolean,
                Utc::now()
            ),
            Err(EvaluationError::DependencyEvaluationFailed { .. })
        ));
    }
}

#[test]
fn allocations_without_matching_splits_still_reach_their_dependencies() {
    for no_splits in [true, false] {
        let mut wire = dependency_fixture();
        let allocation = &mut wire.flags.get_mut("test-flag").unwrap().allocations[0];
        allocation.targeting_condition_index = Some(1);
        if no_splits {
            allocation.splits.clear();
        } else {
            for range in allocation
                .splits
                .iter_mut()
                .flat_map(|split| &mut split.ranges)
            {
                *range = wire::PartitionRange {
                    from: Some(5),
                    to: Some(5),
                };
            }
        }
        let config = compile(&wire);
        assert!(matches!(
            config.eval_flag(
                "test-flag",
                &context("US"),
                ExpectedFlagType::Boolean,
                Utc::now()
            ),
            Err(EvaluationError::DependencyEvaluationFailed { .. })
        ));
        assert_eq!(
            config
                .eval_flag(
                    "healthy",
                    &context("US"),
                    ExpectedFlagType::Boolean,
                    Utc::now()
                )
                .unwrap()
                .value,
            AssignmentValue::Boolean(true)
        );

        let mut dependency = wire.flags["healthy"].clone();
        dependency.allocations[0].targeting_condition_index = None;
        wire.flags.insert("dependency".into(), dependency);
        let result = compile(&wire)
            .eval_flag(
                "test-flag",
                &context("US"),
                ExpectedFlagType::Boolean,
                Utc::now(),
            )
            .unwrap();
        assert_eq!(result.allocation_key.as_str(), "fallback");
        assert_eq!(result.value, AssignmentValue::Boolean(false));
    }
}

#[test]
fn nonassigning_allocations_keep_activation_validation() {
    let subject = EvaluationContext::new(
        Some("subject".into()),
        Arc::new(HashMap::from([
            ("country".into(), "US".into()),
            (
                "dd_experimentation_opt_out_at".into(),
                "2020-01-01T00:00:00Z".into(),
            ),
        ])),
    );
    let options = EvaluationOptions {
        experimentation_opt_out_mode: ExperimentationOptOutMode::FutureExperimentsOnly,
    };
    for shape in ["false-targeting", "no-splits", "empty-ranges"] {
        for (seconds, nanos, valid) in [(0, 0, true), (0, -1, false), (i64::MAX, 0, false)] {
            let mut wire = fixture();
            let never = u32::try_from(wire.conditions.len()).unwrap();
            wire.conditions.push(wire::Condition {
                kind: Some(condition::Kind::Any(wire::ConditionOperands::default())),
            });
            let allocations = &mut wire.flags.get_mut("test-flag").unwrap().allocations;
            for allocation in allocations.iter_mut() {
                allocation.randomization_activated_at = Some(prost_types::Timestamp::default());
            }
            let allocation = &mut allocations[0];
            allocation.randomization_activated_at = Some(prost_types::Timestamp { seconds, nanos });
            match shape {
                "false-targeting" => allocation.targeting_condition_index = Some(never),
                "no-splits" => allocation.splits.clear(),
                "empty-ranges" => {
                    for range in allocation
                        .splits
                        .iter_mut()
                        .flat_map(|split| &mut split.ranges)
                    {
                        *range = wire::PartitionRange {
                            from: Some(5),
                            to: Some(5),
                        };
                    }
                }
                _ => unreachable!(),
            }
            let config = compile(&wire);
            // Invalid activation metadata remains irrelevant without future-only opt-out.
            let result = config
                .eval_flag("test-flag", &subject, ExpectedFlagType::Boolean, Utc::now())
                .unwrap();
            assert_eq!(result.allocation_key.as_str(), "fallback");
            assert_eq!(result.value, AssignmentValue::Boolean(false));
            let result = config.eval_flag_with_options(
                "test-flag",
                &subject,
                ExpectedFlagType::Boolean,
                Utc::now(),
                options,
            );
            if valid {
                assert_eq!(
                    result.unwrap().allocation_key.as_str(),
                    "fallback",
                    "{shape}"
                );
            } else {
                assert!(
                    matches!(result, Err(EvaluationError::FlagConfigurationInvalid)),
                    "{shape}: {result:?}"
                );
            }
        }
    }
}

#[test]
fn false_targeting_still_skips_unreachable_dependencies_and_split_data() {
    let mut wire = dependency_fixture();
    wire.conditions.extend([
        wire::Condition {
            kind: Some(condition::Kind::Any(wire::ConditionOperands::default())),
        },
        wire::Condition {
            kind: Some(condition::Kind::All(wire::ConditionOperands {
                condition_indexes: vec![3, 1],
            })),
        },
    ]);
    let allocation = &mut wire.flags.get_mut("test-flag").unwrap().allocations[0];
    allocation.targeting_condition_index = Some(4);
    allocation.splits[0].variation_index = u32::MAX;
    let result = compile(&wire)
        .eval_flag(
            "test-flag",
            &context("US"),
            ExpectedFlagType::Boolean,
            Utc::now(),
        )
        .unwrap();
    assert_eq!(result.allocation_key.as_str(), "fallback");
    assert_eq!(result.value, AssignmentValue::Boolean(false));
}

#[test]
fn optional_privacy_and_retrieval_state_do_not_create_global_effects() {
    let mut wire = fixture();
    wire.observe_full_evaluation_data = true;
    assert!(compile(&wire).observe_full_evaluation_data());
    wire.observe_full_evaluation_data = false;
    assert!(!compile(&wire).observe_full_evaluation_data());
}

#[test]
fn time_ranges_keep_the_exclusive_end_at_submillisecond_precision() {
    let mut wire = fixture();
    let allocation = &mut wire.flags.get_mut("test-flag").unwrap().allocations[0];
    allocation.partition_key.push(wire::PartitionKey {
        kind: Some(partition_key::Kind::Time(wire::TimePartitionKey {})),
    });
    allocation.splits[0].ranges.push(wire::PartitionRange {
        from: Some(1000),
        to: Some(2000),
    });
    let config = compile(&wire);
    for (millis, nanos, expected) in [(1000, 0, true), (1999, 500_000, true), (2000, 0, false)] {
        let now = DateTime::<Utc>::from_timestamp_millis(millis).unwrap()
            + chrono::Duration::nanoseconds(nanos);
        let result = config
            .eval_flag("test-flag", &context("US"), ExpectedFlagType::Boolean, now)
            .unwrap();
        assert_eq!(result.value, AssignmentValue::Boolean(expected));
    }
}

fn assert_invalid_flag(config: &Configuration, key: &str) {
    assert!(matches!(
        config.eval_flag(key, &context("US"), ExpectedFlagType::Boolean, Utc::now()),
        Err(EvaluationError::FlagConfigurationInvalid)
    ));
}

fn country_attribute(wire: &FlagsConfiguration) -> u32 {
    match wire.conditions[0].kind.as_ref().unwrap() {
        condition::Kind::StringMembership(value) => value.attribute_index,
        other => panic!("unexpected fixture condition: {other:?}"),
    }
}

#[test]
fn cross_product_is_rejected_before_expanding_thousands_of_conditions() {
    let mut wire = fixture();
    wire.conditions.push(wire::Condition {
        kind: Some(condition::Kind::Any(wire::ConditionOperands {
            condition_indexes: vec![0; MAX_RULES],
        })),
    });
    wire.conditions.push(wire::Condition {
        kind: Some(condition::Kind::All(wire::ConditionOperands {
            condition_indexes: std::iter::once(1)
                .chain(std::iter::repeat_n(0, 3900))
                .collect(),
        })),
    });
    let mut visits = 0;
    assert!(
        wire.rules(2, 0, &mut visits, &mut ResponseBudget::new())
            .is_err()
    );
    assert!(
        visits < 512,
        "reject the projected size before visiting the full expression"
    );
    let mut oversized = wire.flags["test-flag"].clone();
    oversized.allocations[0].targeting_condition_index = Some(2);
    wire.flags.insert("oversized".into(), oversized);
    let config = compile(&wire);
    assert_invalid_flag(&config, "oversized");
    assert!(
        config
            .eval_flag(
                "test-flag",
                &context("US"),
                ExpectedFlagType::Boolean,
                Utc::now()
            )
            .is_ok()
    );
}

#[test]
fn condition_visits_are_shared_by_allocations_in_one_flag() {
    let mut wire = fixture();
    wire.conditions.push(wire::Condition {
        kind: Some(condition::Kind::All(wire::ConditionOperands {
            condition_indexes: vec![0; 2100],
        })),
    });
    let flag = &wire.flags["test-flag"];
    let mut allocation = flag.allocations[0].clone();
    allocation.targeting_condition_index = Some(1);
    let mut flag_budget = FlagBudget::default();
    let mut response_budget = ResponseBudget::new();
    wire.allocation(flag, &allocation, &mut flag_budget, &mut response_budget)
        .unwrap();
    assert!(
        wire.allocation(flag, &allocation, &mut flag_budget, &mut response_budget)
            .is_err()
    );
    assert!(flag_budget.visits > MAX_CONDITIONS);
    assert!(!response_budget.exceeded);
}

#[test]
fn retained_conditions_are_shared_by_allocations_in_one_flag() {
    let mut wire = fixture();
    wire.conditions.push(wire::Condition {
        kind: Some(condition::Kind::Any(wire::ConditionOperands {
            condition_indexes: vec![0; 128],
        })),
    });
    wire.conditions.push(wire::Condition {
        kind: Some(condition::Kind::All(wire::ConditionOperands {
            condition_indexes: std::iter::once(1)
                .chain(std::iter::repeat_n(0, 20))
                .collect(),
        })),
    });
    let flag = &wire.flags["test-flag"];
    let mut allocation = flag.allocations[0].clone();
    allocation.targeting_condition_index = Some(2);
    let mut flag_budget = FlagBudget::default();
    let mut response_budget = ResponseBudget::new();
    wire.allocation(flag, &allocation, &mut flag_budget, &mut response_budget)
        .unwrap();
    assert!(
        wire.allocation(flag, &allocation, &mut flag_budget, &mut response_budget)
            .is_err()
    );
    assert!(flag_budget.visits < MAX_CONDITIONS);
    assert!(flag_budget.expanded_conditions > MAX_CONDITIONS);
}

#[test]
fn false_conjunction_stops_before_unreachable_operands() {
    let mut wire = fixture();
    wire.conditions = vec![
        wire::Condition {
            kind: Some(condition::Kind::Any(wire::ConditionOperands::default())),
        },
        wire::Condition {
            kind: Some(condition::Kind::All(wire::ConditionOperands {
                condition_indexes: vec![0, u32::MAX],
            })),
        },
    ];
    let mut visits = 0;
    assert!(
        wire.rules(1, 0, &mut visits, &mut ResponseBudget::new())
            .unwrap()
            .rules
            .is_empty()
    );
    assert_eq!(visits, 2);
}

fn set_shard(wire: &mut FlagsConfiguration, from: u64, to: u64) {
    let attribute_index = u32::try_from(wire.attributes.len()).unwrap();
    wire.attributes.push(wire::AttributeReference {
        kind: Some(wire::attribute_reference::Kind::TargetingKey(())),
    });
    let allocation = &mut wire.flags.get_mut("test-flag").unwrap().allocations[0];
    allocation.partition_key = vec![wire::PartitionKey {
        kind: Some(partition_key::Kind::ShardMd5(wire::Md5ShardPartitionKey {
            salt: "salt".into(),
            attribute_index,
            total_shards: 100,
        })),
    }];
    allocation.splits[0].ranges = vec![wire::PartitionRange {
        from: Some(from),
        to: Some(to),
    }];
}

#[test]
fn invalid_shard_counts_and_bounds_are_flag_scoped_errors() {
    let overflow = u64::from(u32::MAX) + 1;
    for (total, from, to) in [
        (0, None, None),
        (overflow, None, None),
        (100, Some(overflow), None),
        (100, None, Some(overflow)),
        (100, Some(overflow), Some(overflow)),
    ] {
        let mut wire = fixture();
        wire.flags
            .insert("healthy".into(), wire.flags["test-flag"].clone());
        set_shard(&mut wire, 0, 100);
        let allocation = &mut wire.flags.get_mut("test-flag").unwrap().allocations[0];
        let Some(partition_key::Kind::ShardMd5(shard)) = &mut allocation.partition_key[0].kind
        else {
            panic!("expected MD5 partition");
        };
        shard.total_shards = total;
        allocation.splits[0].ranges[0] = wire::PartitionRange { from, to };
        let config = compile(&wire);
        assert!(matches!(
            config.eval_flag(
                "test-flag",
                &context("US"),
                ExpectedFlagType::Boolean,
                Utc::now()
            ),
            Err(EvaluationError::FlagConfigurationInvalid)
        ));
        let healthy = config
            .eval_flag(
                "healthy",
                &context("US"),
                ExpectedFlagType::Boolean,
                Utc::now(),
            )
            .unwrap();
        assert_eq!(healthy.value, AssignmentValue::Boolean(true));
    }
}

#[test]
fn uint32_shard_boundaries_keep_their_half_open_comparison() {
    let max = u64::from(u32::MAX);
    for (total, from, to, expected) in [
        (max, 0, max, true),
        (max, max, max, false),
        (100, 0, max, true),
        (100, max, max, false),
    ] {
        let mut wire = fixture();
        set_shard(&mut wire, from, to);
        let allocation = &mut wire.flags.get_mut("test-flag").unwrap().allocations[0];
        let Some(partition_key::Kind::ShardMd5(shard)) = &mut allocation.partition_key[0].kind
        else {
            panic!("expected MD5 partition");
        };
        shard.total_shards = total;
        let result = compile(&wire)
            .eval_flag(
                "test-flag",
                &context("US"),
                ExpectedFlagType::Boolean,
                Utc::now(),
            )
            .unwrap();
        assert_eq!(result.value, AssignmentValue::Boolean(expected));
    }
}

#[test]
fn md5_sharding_does_not_add_a_separator_to_the_protobuf_salt() {
    // The protocol hashes salt + subject: md5("saltsubject") % 100 == 33.
    // The JSON evaluator's legacy salt + "-" + subject would produce 78.
    for (from, to, expected) in [(33, 34, true), (78, 79, false)] {
        let mut wire = fixture();
        set_shard(&mut wire, from, to);
        let result = compile(&wire)
            .eval_flag(
                "test-flag",
                &context("US"),
                ExpectedFlagType::Boolean,
                Utc::now(),
            )
            .unwrap();
        assert_eq!(result.value, AssignmentValue::Boolean(expected));
    }
}

#[test]
fn consecutive_splits_share_rules_without_changing_shard_selection() {
    let mut wire = fixture();
    set_shard(&mut wire, 0, 100);
    let allocation = &mut wire.flags.get_mut("test-flag").unwrap().allocations[0];
    let template = allocation.splits[0].clone();
    allocation.splits = (0..100)
        .map(|index| {
            let mut split = template.clone();
            split.ranges[0] = wire::PartitionRange {
                from: Some(index),
                to: Some(index + 1),
            };
            split.serial_id = Some(i32::try_from(index).unwrap());
            split
        })
        .collect();
    let flags = UniversalFlagConfig::from_protobuf(&wire.encode_to_vec()).unwrap();
    let json: Value = serde_json::from_slice(flags.to_json()).unwrap();
    let allocations = json["flags"]["test-flag"]["allocations"]
        .as_array()
        .unwrap();
    assert_eq!(allocations.len(), 2);
    assert_eq!(allocations[0]["splits"].as_array().unwrap().len(), 100);
    let result = Configuration::from_server_response(flags)
        .eval_flag(
            "test-flag",
            &context("US"),
            ExpectedFlagType::Boolean,
            Utc::now(),
        )
        .unwrap();
    assert_eq!(result.serial_id, Some(33));
}

#[test]
fn split_groups_keep_their_time_windows_and_original_order() {
    let mut wire = fixture();
    let allocation = &mut wire.flags.get_mut("test-flag").unwrap().allocations[0];
    allocation.partition_key = vec![wire::PartitionKey {
        kind: Some(partition_key::Kind::Time(wire::TimePartitionKey {})),
    }];
    let template = allocation.splits[0].clone();
    allocation.splits = [(1000, 2000, 1), (2000, 3000, 2), (1000, 2000, 3)]
        .into_iter()
        .map(|(from, to, serial_id)| {
            let mut split = template.clone();
            split.ranges = vec![wire::PartitionRange {
                from: Some(from),
                to: Some(to),
            }];
            split.serial_id = Some(serial_id);
            split
        })
        .collect();
    let config = compile(&wire);
    for (millis, serial_id) in [(1500, 1), (2500, 2), (3500, 7)] {
        let result = config
            .eval_flag(
                "test-flag",
                &context("US"),
                ExpectedFlagType::Boolean,
                DateTime::from_timestamp_millis(millis).unwrap(),
            )
            .unwrap();
        assert_eq!(result.serial_id, Some(serial_id));
    }
}

fn empty_rule_time_groups(rule_count: usize, group_count: usize) -> FlagsConfiguration {
    let mut wire = fixture();
    wire.conditions = vec![
        wire::Condition {
            kind: Some(condition::Kind::All(wire::ConditionOperands {
                condition_indexes: vec![],
            })),
        },
        wire::Condition {
            kind: Some(condition::Kind::Any(wire::ConditionOperands {
                condition_indexes: vec![0; rule_count],
            })),
        },
    ];
    let flag = wire.flags.get_mut("test-flag").unwrap();
    flag.allocations.truncate(1);
    let allocation = &mut flag.allocations[0];
    allocation.targeting_condition_index = Some(1);
    allocation.partition_key = vec![wire::PartitionKey {
        kind: Some(partition_key::Kind::Time(wire::TimePartitionKey {})),
    }];
    let template = allocation.splits[0].clone();
    allocation.splits = (0..group_count)
        .map(|index| {
            let mut split = template.clone();
            split.ranges = vec![wire::PartitionRange {
                from: Some(1000 + u64::try_from(index % 2).unwrap()),
                to: None,
            }];
            split
        })
        .collect();
    wire
}

#[test]
fn unconditional_rules_are_emitted_once_per_time_group() {
    let mut wire = empty_rule_time_groups(MAX_RULES, 2000);
    let allocation = &mut wire.flags.get_mut("test-flag").unwrap().allocations[0];
    for (index, split) in allocation.splits.iter_mut().enumerate() {
        split.ranges[0].from = Some(1_700_000_000_000 + u64::try_from(index).unwrap());
    }
    let bytes = wire.encode_to_vec();
    let flags = UniversalFlagConfig::from_protobuf(&bytes).unwrap();
    let json: Value = serde_json::from_slice(flags.to_json()).unwrap();
    let allocations = json["flags"]["test-flag"]["allocations"]
        .as_array()
        .unwrap();
    assert_eq!(allocations.len(), 2000);
    assert!(allocations.iter().all(|allocation| {
        allocation["rules"].as_array().unwrap().len() == 1
            && allocation["rules"][0]["conditions"]
                .as_array()
                .unwrap()
                .is_empty()
    }));
    assert!(flags.to_json().len() < 16 * bytes.len());
    assert_eq!(
        Configuration::from_server_response(flags)
            .eval_flag(
                "test-flag",
                &context("US"),
                ExpectedFlagType::Boolean,
                Utc::now()
            )
            .unwrap()
            .value,
        AssignmentValue::Boolean(true)
    );
}

#[test]
fn unconditional_rule_truncation_preserves_earlier_rules_and_dependency_checks() {
    for prefix in [0, 1] {
        let mut wire = dependency_fixture();
        wire.conditions.extend([
            wire::Condition {
                kind: Some(condition::Kind::All(wire::ConditionOperands::default())),
            },
            wire::Condition {
                kind: Some(condition::Kind::Any(wire::ConditionOperands {
                    condition_indexes: vec![prefix, 3, 2],
                })),
            },
        ]);
        wire.flags.get_mut("test-flag").unwrap().allocations[0].targeting_condition_index = Some(4);
        let flags = UniversalFlagConfig::from_protobuf(&wire.encode_to_vec()).unwrap();
        let json: Value = serde_json::from_slice(flags.to_json()).unwrap();
        assert_eq!(
            json["flags"]["test-flag"]["allocations"][0]["rules"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let result = Configuration::from_server_response(flags).eval_flag(
            "test-flag",
            &context("FR"),
            ExpectedFlagType::Boolean,
            Utc::now(),
        );
        if prefix == 1 {
            assert!(matches!(
                result,
                Err(EvaluationError::DependencyEvaluationFailed { .. })
            ));
        } else {
            assert_eq!(result.unwrap().value, AssignmentValue::Boolean(true));
        }
    }
    let mut wire = dependency_fixture();
    wire.conditions.extend([
        wire::Condition {
            kind: Some(condition::Kind::All(wire::ConditionOperands::default())),
        },
        wire::Condition {
            kind: Some(condition::Kind::Any(wire::ConditionOperands {
                condition_indexes: vec![0, 1],
            })),
        },
        wire::Condition {
            kind: Some(condition::Kind::All(wire::ConditionOperands {
                condition_indexes: vec![4, 2],
            })),
        },
        wire::Condition {
            kind: Some(condition::Kind::Any(wire::ConditionOperands {
                condition_indexes: vec![3, 5],
            })),
        },
    ]);
    wire.flags.get_mut("test-flag").unwrap().allocations[0].targeting_condition_index = Some(6);
    assert_invalid_flag(&compile(&wire), "test-flag");
}

#[test]
fn implicit_empty_rules_consume_the_retained_condition_limit() {
    let wire = empty_rule_time_groups(1, 1);
    let flag = &wire.flags["test-flag"];
    let mut allocation = flag.allocations[0].clone();
    allocation.targeting_condition_index = None;
    let mut flag_budget = FlagBudget {
        visits: 0,
        expanded_conditions: MAX_CONDITIONS - 1,
    };
    let mut budget = ResponseBudget::new();
    assert!(
        wire.allocation(flag, &allocation, &mut flag_budget, &mut budget)
            .is_ok()
    );
    assert_eq!(flag_budget.expanded_conditions, MAX_CONDITIONS);
    assert_eq!(
        wire.allocation(flag, &allocation, &mut flag_budget, &mut budget)
            .unwrap_err(),
        Reject::Limit
    );
    assert!(!budget.exceeded);
}

#[test]
fn emitted_empty_rules_consume_the_aggregate_response_budget() {
    let wire = empty_rule_time_groups(1, 16);
    // Exercise a small allowance directly, independently of the production policy.
    let flag = &wire.flags["test-flag"];
    let mut budget = ResponseBudget {
        remaining: 32 * 1024,
        exceeded: false,
    };
    assert!(wire.flag("first", flag, &mut budget).is_ok());
    assert_eq!(
        wire.flag("second", flag, &mut budget).unwrap_err(),
        Reject::Limit
    );
    assert!(budget.exceeded);
}

#[test]
fn explicit_reasons_override_the_json_evaluators_inferred_reasons() {
    for (country, reason, expected) in [
        ("US", wire::Reason::Split, AssignmentReason::Split),
        ("US", wire::Reason::Static, AssignmentReason::Static),
        ("US", wire::Reason::Default, AssignmentReason::Default),
        (
            "FR",
            wire::Reason::TargetingMatch,
            AssignmentReason::TargetingMatch,
        ),
    ] {
        let mut wire = fixture();
        for allocation in &mut wire.flags.get_mut("test-flag").unwrap().allocations {
            for split in &mut allocation.splits {
                split.reason = reason.into();
            }
        }
        let result = compile(&wire)
            .eval_flag(
                "test-flag",
                &context(country),
                ExpectedFlagType::Boolean,
                Utc::now(),
            )
            .unwrap();
        assert_eq!(result.reason, expected);
    }
}

#[test]
fn unspecified_and_future_reasons_round_trip_as_unknown() {
    for reason in [i32::from(wire::Reason::Unspecified), 999] {
        let mut wire = fixture();
        wire.flags.get_mut("test-flag").unwrap().allocations[0].splits[0].reason = reason;
        let flags = UniversalFlagConfig::from_protobuf(&wire.encode_to_vec()).unwrap();
        let flags = UniversalFlagConfig::from_json(flags.to_json().to_vec()).unwrap();
        let result = Configuration::from_server_response(flags)
            .eval_flag(
                "test-flag",
                &context("US"),
                ExpectedFlagType::Boolean,
                Utc::now(),
            )
            .unwrap();
        assert_eq!(result.value, AssignmentValue::Boolean(true));
        assert_eq!(result.reason, AssignmentReason::Unknown);
        assert_eq!(serde_json::to_value(result.reason).unwrap(), "UNKNOWN");
    }
}

#[test]
fn empty_shard_and_time_ranges_skip_the_split_not_the_flag() {
    for (time, bound) in [(false, 33), (true, 33), (true, u64::MAX)] {
        let mut wire = fixture();
        set_shard(&mut wire, bound, bound);
        if time {
            wire.flags.get_mut("test-flag").unwrap().allocations[0].partition_key =
                vec![wire::PartitionKey {
                    kind: Some(partition_key::Kind::Time(wire::TimePartitionKey {})),
                }];
        }
        let result = compile(&wire)
            .eval_flag(
                "test-flag",
                &context("US"),
                ExpectedFlagType::Boolean,
                Utc::now(),
            )
            .unwrap();
        assert_eq!(result.value, AssignmentValue::Boolean(false));
        assert_eq!(result.allocation_key.as_str(), "fallback");
    }
    // Inverted and over-range bounds use the same half-open comparison as JS.
    for (from, to, allocation) in [(34, 33, "fallback"), (0, 200, "allocation")] {
        let mut wire = fixture();
        set_shard(&mut wire, from, to);
        let result = compile(&wire)
            .eval_flag(
                "test-flag",
                &context("US"),
                ExpectedFlagType::Boolean,
                Utc::now(),
            )
            .unwrap();
        assert_eq!(result.allocation_key.as_str(), allocation, "{from}..{to}");
    }
}

#[test]
fn protobuf_version_parts_cannot_inject_separators_or_build_metadata() {
    for (components, prerelease) in [
        (vec![], vec![]),
        (vec!["1", ""], vec![]),
        (vec!["1.2"], vec![]),
        (vec!["01"], vec![]),
        (vec!["1"], vec!["rc+x"]),
        (vec!["1"], vec!["rc.1"]),
        (vec!["1"], vec![""]),
        (vec!["1"], vec!["01"]),
    ] {
        let mut wire = fixture();
        let attribute_index = country_attribute(&wire);
        wire.versions = vec![wire::Version {
            components: components.into_iter().map(str::to_owned).collect(),
            prerelease: prerelease.into_iter().map(str::to_owned).collect(),
        }];
        wire.conditions[0].kind = Some(condition::Kind::Version(wire::VersionCondition {
            attribute_index,
            comparator: wire::VersionComparator::Equal.into(),
            version_index: 0,
        }));
        assert_invalid_flag(&compile(&wire), "test-flag");
    }
}

#[test]
fn protobuf_versions_keep_short_extended_and_prerelease_forms() {
    for (components, prerelease, actual) in [
        (vec!["1"], vec![], "1.0.0"),
        (vec!["1", "2"], vec![], "1.2.0"),
        (vec!["1", "2", "3", "4"], vec![], "1.2.3.4"),
        (vec!["1", "2"], vec!["rc", "1"], "1.2.0-rc.1"),
    ] {
        let mut wire = fixture();
        let attribute_index = country_attribute(&wire);
        wire.versions = vec![wire::Version {
            components: components.into_iter().map(str::to_owned).collect(),
            prerelease: prerelease.into_iter().map(str::to_owned).collect(),
        }];
        wire.conditions[0].kind = Some(condition::Kind::Version(wire::VersionCondition {
            attribute_index,
            comparator: wire::VersionComparator::Equal.into(),
            version_index: 0,
        }));
        let result = compile(&wire)
            .eval_flag(
                "test-flag",
                &context(actual),
                ExpectedFlagType::Boolean,
                Utc::now(),
            )
            .unwrap();
        assert_eq!(result.value, AssignmentValue::Boolean(true));
    }
}

fn membership_fixture(repeats: usize) -> FlagsConfiguration {
    let mut wire = fixture();
    let attribute_index = country_attribute(&wire);
    let string_index = u32::try_from(wire.strings.len()).unwrap();
    wire.strings.push("x".repeat(4096));
    wire.conditions[0].kind = Some(condition::Kind::StringMembership(
        wire::StringMembershipCondition {
            attribute_index,
            string_indexes: vec![string_index; repeats],
            negate: false,
        },
    ));
    wire
}

#[test]
fn copied_membership_text_exhausts_the_response_budget_before_amplification() {
    let wire = membership_fixture(8192);
    assert!(matches!(
        UniversalFlagConfig::from_protobuf(&wire.encode_to_vec()),
        Err(ProtobufConfigurationError::ResourceLimit)
    ));
    assert!(UniversalFlagConfig::from_protobuf(&membership_fixture(1).encode_to_vec()).is_ok());
}

#[test]
fn aggregate_exhaustion_rejects_the_response_for_any_flag_order() {
    let template = membership_fixture(1024);
    // Each flag is within its own limits; together their shared table references
    // exceed the response-wide allowance. Random HashMap iteration cannot select survivors.
    assert!(UniversalFlagConfig::from_protobuf(&template.encode_to_vec()).is_ok());
    for reverse in [false, true] {
        let mut wire = template.clone();
        wire.flags.clear();
        for index in 0..16 {
            let index = if reverse { 15 - index } else { index };
            wire.flags
                .insert(format!("flag-{index}"), template.flags["test-flag"].clone());
        }
        let error = UniversalFlagConfig::from_protobuf(&wire.encode_to_vec()).unwrap_err();
        assert!(matches!(error, ProtobufConfigurationError::ResourceLimit));
        assert_eq!(
            error.to_string(),
            "protobuf configuration resource limit exceeded"
        );
    }
}

#[test]
fn response_budget_has_bounded_allowances_and_accounts_for_regex_text() {
    assert_eq!(ResponseBudget::new().remaining, RESPONSE_BUDGET);
    let mut wire = fixture();
    let attribute_index = country_attribute(&wire);
    wire.regexes = vec!["x".repeat(4096)];
    wire.conditions[0].kind = Some(condition::Kind::Regex(wire::RegexCondition {
        attribute_index,
        regex_index: 0,
        negate: false,
    }));
    let mut budget = ResponseBudget {
        remaining: 1024,
        exceeded: false,
    };
    assert!(wire.condition(0, &mut budget).is_err());
    assert!(budget.exceeded);
}

#[test]
fn condition_visits_consume_the_shared_response_budget() {
    let wire = fixture();
    let mut budget = ResponseBudget {
        remaining: 64,
        exceeded: false,
    };
    let mut visits = 0;
    assert!(wire.rules(0, 0, &mut visits, &mut budget).is_ok());
    assert!(wire.rules(0, 0, &mut visits, &mut budget).is_err());
    assert!(budget.exceeded);
}

#[test]
fn full_range_shards_still_require_a_targeting_key() {
    for (from, to) in [(Some(0), Some(100)), (Some(0), None), (None, Some(100))] {
        let mut wire = fixture();
        set_shard(&mut wire, 0, 100);
        wire.flags.get_mut("test-flag").unwrap().allocations[0].splits[0].ranges[0] =
            wire::PartitionRange { from, to };
        let config = compile(&wire);
        for key in [None, Some("".into())] {
            let subject = EvaluationContext::new(
                key.clone(),
                Arc::new(HashMap::from([("country".into(), "US".into())])),
            );
            let result =
                config.eval_flag("test-flag", &subject, ExpectedFlagType::Boolean, Utc::now());
            if key.is_none() {
                assert!(matches!(result, Err(EvaluationError::TargetingKeyMissing)));
            } else {
                assert_eq!(result.unwrap().value, AssignmentValue::Boolean(true));
            }
        }
    }
}

#[test]
fn unconstrained_shard_dimensions_do_not_require_a_targeting_key() {
    for dimension_count in [1, 2] {
        let mut wire = fixture();
        set_shard(&mut wire, 0, 100);
        let allocation = &mut wire.flags.get_mut("test-flag").unwrap().allocations[0];
        allocation.partition_key = vec![allocation.partition_key[0].clone(); dimension_count];
        allocation.splits[0].ranges = vec![wire::PartitionRange::default(); dimension_count];
        let flags = UniversalFlagConfig::from_protobuf(&wire.encode_to_vec()).unwrap();
        let roundtrip = UniversalFlagConfig::from_json(flags.to_json().to_vec()).unwrap();
        for flags in [flags, roundtrip] {
            let config = Configuration::from_server_response(flags);
            for key in [None, Some("".into())] {
                let subject = EvaluationContext::new(
                    key,
                    Arc::new(HashMap::from([("country".into(), "US".into())])),
                );
                let result = config
                    .eval_flag("test-flag", &subject, ExpectedFlagType::Boolean, Utc::now())
                    .unwrap();
                assert_eq!(result.value, AssignmentValue::Boolean(true));
                assert_eq!(result.allocation_key.as_str(), "allocation");
            }
        }
    }
}

#[test]
fn unconstrained_dimensions_do_not_remove_other_shard_constraints() {
    for unbounded_index in [0, 1] {
        let mut wire = fixture();
        set_shard(&mut wire, 33, 34);
        let allocation = &mut wire.flags.get_mut("test-flag").unwrap().allocations[0];
        allocation
            .partition_key
            .push(allocation.partition_key[0].clone());
        allocation.splits[0].ranges = vec![
            wire::PartitionRange {
                from: Some(33),
                to: Some(34)
            };
            2
        ];
        allocation.splits[0].ranges[unbounded_index] = wire::PartitionRange::default();
        let config = compile(&wire);
        let missing = EvaluationContext::new(
            None,
            Arc::new(HashMap::from([("country".into(), "US".into())])),
        );
        assert!(matches!(
            config.eval_flag("test-flag", &missing, ExpectedFlagType::Boolean, Utc::now()),
            Err(EvaluationError::TargetingKeyMissing)
        ));
        let result = config
            .eval_flag(
                "test-flag",
                &context("US"),
                ExpectedFlagType::Boolean,
                Utc::now(),
            )
            .unwrap();
        assert_eq!(result.value, AssignmentValue::Boolean(true));
    }
}

#[test]
fn invalid_activation_does_not_reject_the_flag_without_future_opt_out() {
    let mut wire = fixture();
    wire.flags.get_mut("test-flag").unwrap().allocations[0].randomization_activated_at =
        Some(prost_types::Timestamp {
            seconds: 0,
            nanos: -1,
        });
    let result = compile(&wire)
        .eval_flag(
            "test-flag",
            &context("US"),
            ExpectedFlagType::Boolean,
            Utc::now(),
        )
        .unwrap();
    assert_eq!(result.variation_key.as_str(), "on");
}

#[test]
fn shard_partition_keys_are_charged_to_the_response_budget() {
    let mut wire = fixture();
    set_shard(&mut wire, 0, 100);
    let allocation = &mut wire.flags.get_mut("test-flag").unwrap().allocations[0];
    let key = allocation.partition_key[0].clone();
    allocation.partition_key = vec![key; 100];
    let mut split = allocation.splits[0].clone();
    split.ranges = vec![
        wire::PartitionRange {
            from: Some(0),
            to: None
        };
        100
    ];
    allocation.splits = vec![split; 100];
    let flag = &wire.flags["test-flag"];
    let mut budget = ResponseBudget {
        remaining: 1024 * 1024,
        exceeded: false,
    };
    assert_eq!(
        wire.flag("test-flag", flag, &mut budget).unwrap_err(),
        Reject::Limit
    );
    assert!(budget.exceeded);
}

#[test]
fn shared_invalid_versions_are_charged_before_validation() {
    let mut wire = fixture();
    let attribute_index = country_attribute(&wire);
    let mut components = vec!["0".to_string(); 50_000];
    *components.last_mut().unwrap() = "01".into();
    wire.versions = vec![wire::Version {
        components,
        prerelease: vec![],
    }];
    wire.conditions[0].kind = Some(condition::Kind::Version(wire::VersionCondition {
        attribute_index,
        comparator: wire::VersionComparator::Equal.into(),
        version_index: 0,
    }));
    let flag = wire.flags["test-flag"].clone();
    for index in 0..50 {
        wire.flags.insert(format!("flag-{index}"), flag.clone());
    }
    assert!(matches!(
        UniversalFlagConfig::from_protobuf(&wire.encode_to_vec()),
        Err(ProtobufConfigurationError::ResourceLimit)
    ));
}

#[test]
fn unrepresentable_time_bounds_use_the_half_open_comparison() {
    for (from, to, allocation_key) in [
        (Some(0), Some(u64::MAX), "allocation"),
        (Some(u64::MAX - 1), None, "fallback"),
    ] {
        let mut wire = fixture();
        let allocation = &mut wire.flags.get_mut("test-flag").unwrap().allocations[0];
        allocation.partition_key = vec![wire::PartitionKey {
            kind: Some(partition_key::Kind::Time(wire::TimePartitionKey {})),
        }];
        allocation.splits[0].ranges = vec![wire::PartitionRange { from, to }];
        let result = compile(&wire)
            .eval_flag(
                "test-flag",
                &context("US"),
                ExpectedFlagType::Boolean,
                Utc::now(),
            )
            .unwrap();
        assert_eq!(
            result.allocation_key.as_str(),
            allocation_key,
            "{from:?}..{to:?}"
        );
    }
}

#[test]
fn invalid_activation_still_fails_future_only_opt_out() {
    let subject = EvaluationContext::new(
        Some("subject".into()),
        Arc::new(HashMap::from([
            ("country".into(), "US".into()),
            (
                "dd_experimentation_opt_out_at".into(),
                "2020-01-01T00:00:00Z".into(),
            ),
        ])),
    );
    let options = EvaluationOptions {
        experimentation_opt_out_mode: ExperimentationOptOutMode::FutureExperimentsOnly,
    };
    for (nanos, valid) in [(0, true), (-1, false)] {
        let mut wire = fixture();
        for allocation in &mut wire.flags.get_mut("test-flag").unwrap().allocations {
            allocation.randomization_activated_at =
                Some(prost_types::Timestamp { seconds: 0, nanos });
        }
        let result = compile(&wire).eval_flag_with_options(
            "test-flag",
            &subject,
            ExpectedFlagType::Boolean,
            Utc::now(),
            options,
        );
        assert_eq!(result.is_ok(), valid, "{result:?}");
    }
}

#[test]
fn rejected_flags_report_their_cause() {
    let mut wire = fixture();
    let any = u32::try_from(wire.conditions.len()).unwrap();
    wire.conditions.push(wire::Condition {
        kind: Some(condition::Kind::Any(wire::ConditionOperands {
            condition_indexes: vec![0; MAX_RULES + 1],
        })),
    });
    let flag = wire.flags["test-flag"].clone();
    let reject = |mutate: fn(&mut wire::Flag, u32)| {
        let mut flag = flag.clone();
        mutate(&mut flag, any);
        wire.flag("flag", &flag, &mut ResponseBudget::new())
            .unwrap_err()
    };
    assert_eq!(
        reject(|flag, _| flag.minimum_feature_level = 1),
        Reject::Unsupported
    );
    assert_eq!(
        reject(|flag, _| flag.allocations[0].splits[0].variation_index = u32::MAX),
        Reject::Malformed
    );
    assert_eq!(
        reject(|flag, any| flag.allocations[0].targeting_condition_index = Some(any)),
        Reject::Limit
    );
}

#[test]
fn deduplicated_allowlists_within_the_json_transport_limit_are_accepted() {
    // Twenty flags share one 10,000-entry allowlist: about 400 KB of protobuf that expands
    // to 7.8 MB of JSON, which the 10 MiB JSON transport limit accepts.
    let mut wire = fixture();
    let attribute_index = country_attribute(&wire);
    let first = u32::try_from(wire.strings.len()).unwrap();
    wire.strings
        .extend((0..10_000).map(|index| format!("{index:08x}-0000-4000-8000-{index:012x}")));
    wire.conditions[0].kind = Some(condition::Kind::StringMembership(
        wire::StringMembershipCondition {
            attribute_index,
            string_indexes: (first..first + 10_000).collect(),
            negate: false,
        },
    ));
    let flag = wire.flags.remove("test-flag").unwrap();
    for index in 0..20 {
        wire.flags.insert(format!("flag-{index}"), flag.clone());
    }
    let result = compile(&wire)
        .eval_flag(
            "flag-19",
            &context("00000007-0000-4000-8000-000000000007"),
            ExpectedFlagType::Boolean,
            Utc::now(),
        )
        .unwrap();
    assert_eq!(result.value, AssignmentValue::Boolean(true));
}

#[test]
fn one_allowlist_combined_with_alternatives_is_accepted() {
    // ALL(allowlist, ANY(eight alternatives)) copies the allowlist into eight rules: about
    // 40 KB of protobuf for 314 KB of JSON.
    let mut wire = fixture();
    let attribute_index = country_attribute(&wire);
    let first = u32::try_from(wire.strings.len()).unwrap();
    wire.strings
        .extend((0..1000).map(|index| format!("{index:08x}-0000-4000-8000-{index:012x}")));
    wire.conditions[0].kind = Some(budget_membership_kind(attribute_index, first..first + 1000));
    let platform = budget_attribute_path(&mut wire, &["platform"]);
    let mut alternatives = Vec::new();
    for alternative in 0..8 {
        let string = u32::try_from(wire.strings.len()).unwrap();
        wire.strings.push(format!("platform-{alternative}"));
        alternatives.push(u32::try_from(wire.conditions.len()).unwrap());
        wire.conditions.push(wire::Condition {
            kind: Some(budget_membership_kind(platform, string..string + 1)),
        });
    }
    let any = u32::try_from(wire.conditions.len()).unwrap();
    wire.conditions.push(wire::Condition {
        kind: Some(condition::Kind::Any(wire::ConditionOperands {
            condition_indexes: alternatives,
        })),
    });
    let all = u32::try_from(wire.conditions.len()).unwrap();
    wire.conditions.push(wire::Condition {
        kind: Some(condition::Kind::All(wire::ConditionOperands {
            condition_indexes: vec![0, any],
        })),
    });
    wire.flags.get_mut("test-flag").unwrap().allocations[0].targeting_condition_index = Some(all);
    let subject = EvaluationContext::new(
        Some("subject".into()),
        Arc::new(HashMap::from([
            (
                "country".into(),
                "000003e7-0000-4000-8000-0000000003e7".into(),
            ),
            ("platform".into(), "platform-7".into()),
        ])),
    );
    let result = compile(&wire)
        .eval_flag("test-flag", &subject, ExpectedFlagType::Boolean, Utc::now())
        .unwrap();
    assert_eq!(result.value, AssignmentValue::Boolean(true));
}

fn budget_membership_kind(attribute_index: u32, strings: std::ops::Range<u32>) -> condition::Kind {
    condition::Kind::StringMembership(wire::StringMembershipCondition {
        attribute_index,
        string_indexes: strings.collect(),
        negate: false,
    })
}

fn budget_attribute_path(wire: &mut FlagsConfiguration, keys: &[&str]) -> u32 {
    let segments = keys
        .iter()
        .map(|key| {
            let index = u32::try_from(wire.strings.len()).unwrap();
            wire.strings.push((*key).to_owned());
            wire::AttributePathSegment {
                kind: Some(wire::attribute_path_segment::Kind::ObjectKeyStringIndex(
                    index,
                )),
            }
        })
        .collect();
    let index = u32::try_from(wire.attributes.len()).unwrap();
    wire.attributes.push(wire::AttributeReference {
        kind: Some(wire::attribute_reference::Kind::AttributePath(
            wire::AttributePath { segments },
        )),
    });
    index
}

fn push_path(wire: &mut FlagsConfiguration, keys: &[&str]) -> u32 {
    let segments = keys
        .iter()
        .map(|key| {
            let index = u32::try_from(wire.strings.len()).unwrap();
            wire.strings.push((*key).to_owned());
            wire::AttributePathSegment {
                kind: Some(wire::attribute_path_segment::Kind::ObjectKeyStringIndex(
                    index,
                )),
            }
        })
        .collect();
    let index = u32::try_from(wire.attributes.len()).unwrap();
    wire.attributes.push(wire::AttributeReference {
        kind: Some(wire::attribute_reference::Kind::AttributePath(
            wire::AttributePath { segments },
        )),
    });
    index
}

fn target_test_flag(wire: &mut FlagsConfiguration, kind: condition::Kind) {
    let index = u32::try_from(wire.conditions.len()).unwrap();
    wire.conditions.push(wire::Condition { kind: Some(kind) });
    wire.flags.get_mut("test-flag").unwrap().allocations[0].targeting_condition_index = Some(index);
}

fn membership(wire: &mut FlagsConfiguration, attribute_index: u32, value: &str) -> condition::Kind {
    let index = u32::try_from(wire.strings.len()).unwrap();
    wire.strings.push(value.to_owned());
    condition::Kind::StringMembership(wire::StringMembershipCondition {
        attribute_index,
        string_indexes: vec![index],
        negate: false,
    })
}

type WireMutation = fn(&mut FlagsConfiguration);

#[test]
fn documented_unsupported_constructs_reject_only_their_flag() {
    let cases: [(&str, WireMutation); 6] = [
        ("attribute-based MD5 shard", |wire| {
            let country = country_attribute(wire);
            let allocation = &mut wire.flags.get_mut("test-flag").unwrap().allocations[0];
            let Some(partition_key::Kind::ShardMd5(shard)) = &mut allocation.partition_key[0].kind
            else {
                panic!("expected an MD5 partition");
            };
            shard.attribute_index = country;
        }),
        ("reserved id attribute", |wire| {
            let attribute = push_path(wire, &["id"]);
            let kind = membership(wire, attribute, "subject");
            target_test_flag(wire, kind);
        }),
        ("nested attribute path", |wire| {
            let attribute = push_path(wire, &["country", "code"]);
            let kind = membership(wire, attribute, "US");
            target_test_flag(wire, kind);
        }),
        ("empty attribute path", |wire| {
            let attribute = push_path(wire, &[]);
            let kind = membership(wire, attribute, "US");
            target_test_flag(wire, kind);
        }),
        ("explicit targeting-key condition", |wire| {
            let attribute = u32::try_from(wire.attributes.len()).unwrap();
            wire.attributes.push(wire::AttributeReference {
                kind: Some(wire::attribute_reference::Kind::TargetingKey(())),
            });
            let kind = membership(wire, attribute, "subject");
            target_test_flag(wire, kind);
        }),
        ("string comparison", |wire| {
            target_test_flag(
                wire,
                condition::Kind::StringComparison(wire::StringComparisonCondition::default()),
            );
        }),
    ];
    for (name, mutate) in cases {
        let mut wire = fixture();
        wire.flags
            .insert("healthy".into(), wire.flags["test-flag"].clone());
        mutate(&mut wire);
        let config = compile(&wire);
        assert!(
            matches!(
                config.eval_flag(
                    "test-flag",
                    &context("US"),
                    ExpectedFlagType::Boolean,
                    Utc::now()
                ),
                Err(EvaluationError::FlagConfigurationInvalid)
            ),
            "{name}"
        );
        assert_eq!(
            config
                .eval_flag(
                    "healthy",
                    &context("US"),
                    ExpectedFlagType::Boolean,
                    Utc::now()
                )
                .unwrap()
                .value,
            AssignmentValue::Boolean(true),
            "{name}"
        );
    }
}

#[test]
fn protobuf_preserves_exposure_eligibility() {
    for do_log in [false, true] {
        let mut wire = fixture();
        wire.flags.get_mut("test-flag").unwrap().allocations[0].log_exposure_event = do_log;
        let flags = UniversalFlagConfig::from_protobuf(&wire.encode_to_vec()).unwrap();
        let roundtrip = UniversalFlagConfig::from_json(flags.to_json().to_vec()).unwrap();
        for flags in [flags, roundtrip] {
            let result = Configuration::from_server_response(flags)
                .eval_flag(
                    "test-flag",
                    &context("US"),
                    ExpectedFlagType::Boolean,
                    Utc::now(),
                )
                .unwrap();
            assert_eq!(result.value, AssignmentValue::Boolean(true));
            assert_eq!(result.do_log, do_log);
        }
    }
}

#[test]
fn protobuf_preserves_valid_split_features_and_filters_invalid_values() {
    use crate::rules_based::FeatureValue;

    let feature = |key: &str, value: Option<wire::feature::Value>| wire::Feature {
        key: key.into(),
        value,
        destinations: vec!["HOOK".into(), "custom-destination".into()],
    };
    let mut wire = fixture();
    wire.flags.get_mut("test-flag").unwrap().allocations[0].splits[0].features = vec![
        feature("string", Some(wire::feature::Value::StringValue("".into()))),
        feature("number", Some(wire::feature::Value::NumberValue(0.0))),
        feature("boolean", Some(wire::feature::Value::BoolValue(false))),
        feature("nan", Some(wire::feature::Value::NumberValue(f64::NAN))),
        feature(
            "positive-infinity",
            Some(wire::feature::Value::NumberValue(f64::INFINITY)),
        ),
        feature(
            "negative-infinity",
            Some(wire::feature::Value::NumberValue(f64::NEG_INFINITY)),
        ),
        feature("missing", None),
    ];
    let flags = UniversalFlagConfig::from_protobuf(&wire.encode_to_vec()).unwrap();
    let roundtrip = UniversalFlagConfig::from_json(flags.to_json().to_vec()).unwrap();
    for flags in [flags, roundtrip] {
        let result = Configuration::from_server_response(flags)
            .eval_flag(
                "test-flag",
                &context("US"),
                ExpectedFlagType::Boolean,
                Utc::now(),
            )
            .unwrap();
        assert_eq!(result.value, AssignmentValue::Boolean(true));
        let features: Vec<_> = result
            .features_slice()
            .iter()
            .map(|feature| (feature.key.as_str(), feature.value.clone()))
            .collect();
        assert_eq!(
            features,
            vec![
                ("string", FeatureValue::String("".into())),
                ("number", FeatureValue::Number(0.0)),
                ("boolean", FeatureValue::Boolean(false)),
            ]
        );
        for feature in result.features_slice() {
            assert_eq!(
                feature
                    .destinations
                    .iter()
                    .map(|destination| destination.as_str())
                    .collect::<Vec<_>>(),
                ["HOOK", "custom-destination"]
            );
        }
    }
}

#[test]
fn protobuf_preserves_dependency_membership_negation() {
    for (matches, negate) in [(true, false), (true, true), (false, false), (false, true)] {
        let mut wire = dependency_fixture();
        let mut dependency = wire.flags["healthy"].clone();
        dependency.allocations[0].targeting_condition_index = None;
        wire.flags.insert("dependency".into(), dependency);
        let Some(condition::Kind::FlagEvaluationStringMembership(condition)) =
            &mut wire.conditions[1].kind
        else {
            panic!("dependency_fixture must contain a flag-evaluation condition");
        };
        condition.negate = negate;
        if !matches {
            wire.strings[usize::try_from(condition.variant_key_string_indexes[0]).unwrap()] =
                "off".into();
        }
        wire.flags.get_mut("test-flag").unwrap().allocations[0].targeting_condition_index = Some(1);
        let result = compile(&wire)
            .eval_flag(
                "test-flag",
                &context("FR"),
                ExpectedFlagType::Boolean,
                Utc::now(),
            )
            .unwrap();
        assert_eq!(
            result.value,
            AssignmentValue::Boolean(matches != negate),
            "matches={matches}, negate={negate}"
        );
    }
}

#[test]
fn protobuf_preserves_timestamp_seconds_and_nanoseconds() {
    for (seconds, nanos) in [(-1, 999_999_999), (1_793_318_400, 5_000_000)] {
        let mut wire = fixture();
        wire.created_at = Some(prost_types::Timestamp { seconds, nanos });
        let flags = UniversalFlagConfig::from_protobuf(&wire.encode_to_vec()).unwrap();
        let roundtrip = UniversalFlagConfig::from_json(flags.to_json().to_vec()).unwrap();
        for flags in [flags, roundtrip] {
            assert_eq!(
                Configuration::from_server_response(flags).created_at(),
                DateTime::<Utc>::from_timestamp(seconds, u32::try_from(nanos).unwrap()).unwrap()
            );
        }
    }
}

#[test]
fn unconditional_rules_skip_unsupported_or_malformed_leaf_suffixes() {
    for unsupported in [true, false] {
        let mut wire = fixture();
        let attribute_index = country_attribute(&wire);
        let always = u32::try_from(wire.conditions.len()).unwrap();
        wire.conditions.push(wire::Condition {
            kind: Some(condition::Kind::All(wire::ConditionOperands::default())),
        });
        let leaf = u32::try_from(wire.conditions.len()).unwrap();
        wire.conditions.push(wire::Condition {
            kind: Some(if unsupported {
                condition::Kind::StringComparison(wire::StringComparisonCondition::default())
            } else {
                condition::Kind::StringMembership(wire::StringMembershipCondition {
                    attribute_index,
                    string_indexes: vec![u32::MAX],
                    negate: false,
                })
            }),
        });
        target_test_flag(
            &mut wire,
            condition::Kind::Any(wire::ConditionOperands {
                condition_indexes: vec![always, leaf],
            }),
        );
        // The boolean tree is valid, and the empty first rule prevents the leaf
        // suffix from being emitted or evaluated, just as ALL(false, ...) skips
        // its remaining operands.
        let result = compile(&wire)
            .eval_flag(
                "test-flag",
                &context("US"),
                ExpectedFlagType::Boolean,
                Utc::now(),
            )
            .unwrap();
        assert_eq!(
            result.value,
            AssignmentValue::Boolean(true),
            "unsupported={unsupported}"
        );
        assert_eq!(result.allocation_key.as_str(), "allocation");
    }
}

#[test]
fn protobuf_timestamp_seconds_contract_boundaries() {
    for (seconds, valid) in [
        (-62_135_596_800_i64, true),
        (253_402_300_799, true),
        (-62_135_596_801, false),
        (253_402_300_800, false),
    ] {
        let mut wire = fixture();
        wire.created_at = Some(prost_types::Timestamp { seconds, nanos: 0 });
        let result = UniversalFlagConfig::from_protobuf(&wire.encode_to_vec());
        if valid {
            assert!(result.is_ok(), "valid seconds={seconds}");
        } else {
            assert!(
                matches!(result, Err(ProtobufConfigurationError::Timestamp)),
                "invalid seconds={seconds}"
            );
        }
    }
}

#[test]
fn protobuf_timestamp_activation_seconds_obey_future_opt_out() {
    let subject = EvaluationContext::new(
        Some("subject".into()),
        Arc::new(HashMap::from([
            ("country".into(), "US".into()),
            (
                "dd_experimentation_opt_out_at".into(),
                "2020-01-01T00:00:00Z".into(),
            ),
        ])),
    );
    for seconds in [-62_135_596_801_i64, 253_402_300_800] {
        let mut wire = fixture();
        for allocation in &mut wire.flags.get_mut("test-flag").unwrap().allocations {
            allocation.randomization_activated_at =
                Some(prost_types::Timestamp { seconds, nanos: 0 });
        }
        let config = compile(&wire);
        assert!(
            config
                .eval_flag(
                    "test-flag",
                    &context("US"),
                    ExpectedFlagType::Boolean,
                    Utc::now()
                )
                .is_ok()
        );
        let result = config.eval_flag_with_options(
            "test-flag",
            &subject,
            ExpectedFlagType::Boolean,
            Utc::now(),
            EvaluationOptions {
                experimentation_opt_out_mode: ExperimentationOptOutMode::FutureExperimentsOnly,
            },
        );
        assert!(
            matches!(result, Err(EvaluationError::FlagConfigurationInvalid)),
            "seconds={seconds}, result={result:?}"
        );
    }
}
