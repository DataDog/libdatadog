// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Evaluates every case of the `scale` suite of ffe-system-test-data: lists of 10,000 entries,
//! 10,000 flags, 1,000 variations and the other dimensions a customer can reach. The cases check
//! behavior only; the suite sets no time or memory limits.

use std::{collections::HashMap, fs, path::PathBuf, sync::Arc};

use chrono::Utc;
use libdd_ffe::rules_based::{
    Assignment, AssignmentReason, Attribute, Configuration, EvaluationContext, EvaluationError,
    FeatureValue, FlagType, Str, UniversalFlagConfig,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

/// Every case file of the suite. A new dimension upstream fails `lists_every_case_file` until it
/// is added here.
const CASE_FILES: &[&str] = &[
    "flags.json",
    "numeric.json",
    "one-of-many.json",
    "one-of-small-numbers.json",
    "one-of.json",
    "regex-many.json",
    "regex.json",
    "rules-sweep.json",
    "rules.json",
    "semver.json",
    "splits.json",
    "time-windows.json",
    "variations.json",
    "wide-context.json",
];

const FEATURE_DESTINATIONS: [&str; 3] = ["HOOK", "EXPOSURE", "EVALUATION"];

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TestCase {
    flag: String,
    variation_type: FlagType,
    default_value: Value,
    targeting_key: Option<Str>,
    attributes: HashMap<Str, Attribute>,
    result: TestResult,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TestResult {
    value: Value,
    reason: String,
    /// `Some(Value::Null)` when the case expects no serial ID; `None` when it does not check one.
    #[serde(default, deserialize_with = "present")]
    serial_id: Option<Value>,
    do_log: Option<bool>,
    features: Option<Value>,
}

/// Keeps an explicit `null`, which `Option<Value>` would read as a missing field.
fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

fn suite_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ffe-system-test-data/evaluation-suites/scale")
}

#[cfg_attr(miri, ignore = "pure directory listing; no unsafe in path")]
#[test]
fn lists_every_case_file() {
    let mut found: Vec<String> = fs::read_dir(suite_root().join("cases"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".json"))
        .collect();
    found.sort();
    assert_eq!(found, CASE_FILES, "scale case files changed upstream");
}

#[test]
#[cfg_attr(miri, ignore)] // parses an 8 MB configuration
fn evaluates_every_scale_case() {
    let root = suite_root();
    let config = Configuration::from_server_response(
        UniversalFlagConfig::from_json(fs::read(root.join("ufc-config.json")).unwrap()).unwrap(),
    );
    let now = Utc::now();

    let mut count = 0;
    for file in CASE_FILES {
        let path = root.join("cases").join(file);
        let cases: Vec<TestCase> = serde_json::from_slice(&fs::read(&path).unwrap())
            .unwrap_or_else(|err| panic!("failed to parse {}: {err}", path.display()));
        assert!(!cases.is_empty(), "{file} has no cases");
        for (index, case) in cases.into_iter().enumerate() {
            let at = format!("{file} case {index} ({})", case.flag);
            let subject = EvaluationContext::new(
                case.targeting_key.clone(),
                Arc::new(case.attributes.clone()),
            );
            // Twice: anything built on the first evaluation must give the same result.
            for _ in 0..2 {
                let result =
                    config.eval_flag(&case.flag, &subject, case.variation_type.into(), now);
                check(&case, result, &at);
            }
            count += 1;
        }
    }
    assert!(count >= 100, "scale coverage was reduced: {count} cases");
}

fn check(case: &TestCase, result: Result<Assignment, EvaluationError>, at: &str) {
    let expected = &case.result;
    let assignment = match result {
        Ok(assignment) => assignment,
        Err(err) => {
            let reason = match err {
                EvaluationError::FlagDisabled => "DISABLED",
                EvaluationError::DefaultAllocationNull => "DEFAULT",
                _ => panic!("{at}: unexpected error {err:?}"),
            };
            assert_eq!(case.default_value, expected.value, "{at}: value");
            assert_eq!(reason, expected.reason, "{at}: reason");
            return;
        }
    };
    assert_eq!(
        assignment.value.variation_value(),
        expected.value,
        "{at}: value"
    );
    let reason = match assignment.reason {
        AssignmentReason::TargetingMatch => "TARGETING_MATCH",
        AssignmentReason::Split => "SPLIT",
        AssignmentReason::Default => "DEFAULT",
        AssignmentReason::Static => "STATIC",
        AssignmentReason::Unknown => "UNKNOWN",
        other => panic!("unexpected assignment reason: {other:?}"),
    };
    assert_eq!(reason, expected.reason, "{at}: reason");
    if let Some(serial_id) = &expected.serial_id {
        assert_eq!(json!(assignment.serial_id), *serial_id, "{at}: serialId");
    }
    if let Some(do_log) = expected.do_log {
        assert_eq!(assignment.do_log, do_log, "{at}: doLog");
    }
    if let Some(features) = &expected.features {
        let actual: Map<String, Value> = FEATURE_DESTINATIONS
            .iter()
            .map(|destination| {
                let features = assignment
                    .features_slice()
                    .iter()
                    .filter(|feature| {
                        feature
                            .destinations
                            .iter()
                            .any(|d| d.as_str() == *destination)
                    })
                    .map(|feature| {
                        let value = match &feature.value {
                            FeatureValue::String(s) => json!(s.as_str()),
                            FeatureValue::Number(n) => json!(n),
                            FeatureValue::Boolean(b) => json!(b),
                        };
                        (feature.key.to_string(), value)
                    })
                    .collect::<Map<_, _>>();
                (destination.to_string(), Value::Object(features))
            })
            .collect();
        assert_eq!(Value::Object(actual), *features, "{at}: features");
    }
}
