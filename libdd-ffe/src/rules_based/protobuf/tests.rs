// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::rules_based::{
    AssignmentReason, AssignmentValue, Configuration, EvaluationContext, EvaluationError,
    ExpectedFlagType,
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
