// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use std::borrow::Cow;

use chrono::{DateTime, Utc};

use crate::rules_based::{Str, ufc::UniversalFlagConfig};

/// Remote configuration for the feature flagging client. It's a central piece that defines client
/// behavior.
#[derive(Debug)]
pub struct Configuration {
    /// Timestamp when configuration was fetched by the SDK.
    #[allow(dead_code)]
    pub(crate) fetched_at: DateTime<Utc>,
    /// Flags configuration.
    pub(crate) flags: UniversalFlagConfig,
}

impl Configuration {
    /// Create a new configuration from server responses.
    pub fn from_server_response(config: UniversalFlagConfig) -> Configuration {
        let now = Utc::now();

        Configuration {
            fetched_at: now,
            flags: config,
        }
    }

    pub fn created_at(&self) -> DateTime<Utc> {
        self.flags.compiled.created_at
    }

    pub fn environment(&self) -> &str {
        &self.flags.compiled.environment.name
    }

    pub fn observe_full_evaluation_data(&self) -> bool {
        self.flags.compiled.observe_full_evaluation_data
    }

    /// Returns an iterator over all flag keys. Note that this may return both disabled flags and
    /// flags with bad configuration. Mostly useful for debugging.
    pub fn flag_keys(&self) -> impl Iterator<Item = &Str> {
        self.flags.compiled.flags.keys()
    }

    /// Returns bytes representing flags configuration.
    ///
    /// The return value should be treated as opaque and passed on to another feature flagging
    /// client for initialization.
    pub fn get_flags_configuration(&self) -> Option<Cow<'_, [u8]>> {
        Some(Cow::Borrowed(self.flags.to_json()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg_attr(miri, ignore = "no unsafe in path; pure configuration parsing logic")]
    #[test]
    fn observe_full_evaluation_data_is_exposed_from_server_response() {
        let json = br#"
              {
                "createdAt": "2024-07-18T00:00:00Z",
                "environment": { "name": "test" },
                "observeFullEvaluationData": true,
                "flags": {}
              }
            "#;
        let config = Configuration::from_server_response(
            UniversalFlagConfig::from_json(json.to_vec()).unwrap(),
        );
        assert!(config.observe_full_evaluation_data());
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure configuration parsing logic")]
    #[test]
    fn observe_full_evaluation_data_defaults_to_false_from_server_response() {
        let json = br#"
              {
                "createdAt": "2024-07-18T00:00:00Z",
                "environment": { "name": "test" },
                "flags": {}
              }
            "#;
        let config = Configuration::from_server_response(
            UniversalFlagConfig::from_json(json.to_vec()).unwrap(),
        );
        assert!(!config.observe_full_evaluation_data());
    }

    fn configuration_with_flags(flags: &str) -> Configuration {
        let json = format!(
            r#"{{"createdAt":"2026-01-01T00:00:00Z","environment":{{"name":"test"}},"flags":{{{flags}}}}}"#
        );
        Configuration::from_server_response(
            UniversalFlagConfig::from_json(json.into_bytes()).unwrap(),
        )
    }

    fn evaluate(
        config: &Configuration,
        flag_key: &str,
        expected_type: crate::ExpectedFlagType,
        attributes: &[(&str, crate::rules_based::Attribute)],
    ) -> Result<crate::rules_based::Assignment, crate::rules_based::EvaluationError> {
        let attributes = attributes
            .iter()
            .map(|(key, value)| ((*key).into(), value.clone()))
            .collect();
        let context = crate::rules_based::EvaluationContext::new(
            Some("alice".into()),
            std::sync::Arc::new(attributes),
        );
        config.eval_flag(flag_key, &context, expected_type, chrono::Utc::now())
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure configuration parsing logic")]
    #[test]
    fn numeric_variations_parse_to_the_nearest_double() {
        for literal in [
            "70869e-23",
            "2.4703282292062328e-324",
            "2.2250738585072011e-308",
            "1.7976931348623158e308",
        ] {
            let config = configuration_with_flags(&format!(
                r#""f":{{"key":"f","enabled":true,"variationType":"NUMERIC","variations":{{"on":{{"key":"on","value":{literal}}}}},"allocations":[{{"key":"a0","rules":[],"splits":[{{"variationKey":"on","shards":[]}}],"doLog":false}}]}}"#
            ));
            let expected: f64 = literal.parse().unwrap();
            let assignment = evaluate(&config, "f", crate::ExpectedFlagType::Float, &[])
                .unwrap_or_else(|error| panic!("{literal}: {error:?}"));
            assert_eq!(
                assignment.value.as_float().map(f64::to_bits),
                Some(expected.to_bits()),
                "{literal}"
            );
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure configuration parsing logic")]
    #[test]
    fn comparison_operands_parse_to_the_nearest_double() {
        use crate::rules_based::{Attribute, EvaluationError};

        for (enabled, expected) in [
            (true, Ok("off")),
            (false, Err(EvaluationError::FlagDisabled)),
        ] {
            // DBL_MAX written with one more digit than its shortest form.
            let config = configuration_with_flags(&format!(
                r#""g":{{"key":"g","enabled":{enabled},"variationType":"STRING","variations":{{"on":{{"key":"on","value":"on"}},"off":{{"key":"off","value":"off"}}}},"allocations":[{{"key":"a0","rules":[{{"conditions":[{{"attribute":"s","operator":"GTE","value":1.7976931348623158e308}}]}}],"splits":[{{"variationKey":"on","shards":[]}}],"doLog":false}},{{"key":"a1","rules":[],"splits":[{{"variationKey":"off","shards":[]}}],"doLog":false}}]}}"#
            ));
            let result = evaluate(
                &config,
                "g",
                crate::ExpectedFlagType::String,
                &[("s", Attribute::from("10"))],
            );
            assert_eq!(
                result.map(|assignment| assignment.variation_key.to_string()),
                expected.map(str::to_owned),
                "enabled={enabled}"
            );
        }

        // `s` equals the nearest double to 70869e-23, so GTE matches only if the comparand
        // is parsed exactly.
        let config = configuration_with_flags(
            r#""h":{"key":"h","enabled":true,"variationType":"STRING","variations":{"on":{"key":"on","value":"on"},"off":{"key":"off","value":"off"}},"allocations":[{"key":"a0","rules":[{"conditions":[{"attribute":"s","operator":"GTE","value":70869e-23}]}],"splits":[{"variationKey":"on","shards":[]}],"doLog":false},{"key":"a1","rules":[],"splits":[{"variationKey":"off","shards":[]}],"doLog":false}]}"#,
        );
        let subject: f64 = "70869e-23".parse().unwrap();
        let assignment = evaluate(
            &config,
            "h",
            crate::ExpectedFlagType::String,
            &[("s", Attribute::from(subject))],
        )
        .unwrap();
        assert_eq!(assignment.variation_key.as_str(), "on");
    }
}
