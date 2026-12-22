// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#![cfg(feature = "protobuf")]

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::PathBuf,
    sync::Arc,
};

use chrono::Utc;
use libdd_ffe::rules_based::{
    Attribute, Configuration, EvaluationContext, FlagType, Str, UniversalFlagConfig, get_assignment,
};
use serde::Deserialize;

/// Converted flags whose canonical JSON expectation does not apply to protobuf ingestion.
const KNOWN_DIVERGENCES: &[&str] = &[
    // The converter encodes JSON `id` with explicit targeting-key and `id` conditions,
    // which this adapter rejects.
    "new-user-onboarding",
    // Malformed JSON shards are normalized by the converter, so no parse error remains.
    "missing-split-shards-flag",
    "null-shard-range-flag",
];

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TestCase {
    flag: String,
    variation_type: FlagType,
    default_value: serde_json::Value,
    targeting_key: Option<Str>,
    attributes: HashMap<Str, serde_json::Value>,
    result: TestResult,
}

#[derive(Deserialize)]
struct TestResult {
    value: serde_json::Value,
}

#[test]
#[cfg_attr(miri, ignore)]
fn protobuf_canonical_fixture_matches_json_expectations() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ffe-system-test-data");
    let generated = root.join("rules-resources/generated");
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(generated.join("manifest.json")).unwrap()).unwrap();
    let resource = manifest["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|resource| resource["id"] == "canonical-evaluator")
        .unwrap();
    let converted: HashSet<&str> = resource["convertedFlagKeys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| key.as_str().unwrap())
        .filter(|key| !KNOWN_DIVERGENCES.contains(key))
        .collect();
    let bytes = fs::read(generated.join("canonical-evaluator/ufc.pb")).unwrap();
    let config =
        Configuration::from_server_response(UniversalFlagConfig::from_protobuf(&bytes).unwrap());
    let now = Utc::now();
    let mut checked = 0;
    for entry in fs::read_dir(root.join("evaluation-cases")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let cases: Vec<TestCase> = serde_json::from_reader(fs::File::open(&path).unwrap()).unwrap();
        for case in cases
            .into_iter()
            .filter(|case| converted.contains(case.flag.as_str()))
        {
            let attributes = case
                .attributes
                .into_iter()
                .map(|(key, value)| {
                    // Attribute has no container variants. Preserve this reserved input as
                    // present but invalid, as canonical_fixtures.rs does.
                    let value = if key.as_str() == "dd_experimentation_opt_out_at"
                        && (value.is_array() || value.is_object())
                    {
                        serde_json::Value::Null
                    } else {
                        value
                    };
                    (key, serde_json::from_value::<Attribute>(value).unwrap())
                })
                .collect();
            let subject = EvaluationContext::new(case.targeting_key, Arc::new(attributes));
            let actual = match get_assignment(
                Some(&config),
                &case.flag,
                &subject,
                case.variation_type.into(),
                now,
            ) {
                Ok(assignment) => assignment.value.variation_value(),
                Err(_) => case.default_value.clone(),
            };
            assert_eq!(
                actual,
                case.result.value,
                "protobuf {} in {}",
                case.flag,
                path.display()
            );
            checked += 1;
        }
    }
    assert!(checked >= 300, "parity coverage too small: {checked}");
}
