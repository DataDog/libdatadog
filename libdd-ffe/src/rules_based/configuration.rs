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

    #[cfg_attr(miri, ignore = "no unsafe in path; pure configuration parsing logic")]
    #[test]
    fn integer_variation_negative_zero_is_served_as_zero() {
        use crate::rules_based::{EvaluationContext, EvaluationError};

        let flag = |on: &str| {
            format!(
                r#"{{"createdAt":"2026-01-01T00:00:00Z","environment":{{"name":"test"}},"flags":{{"f":{{"key":"f","enabled":true,"variationType":"INTEGER","variations":{{"on":{{"key":"on","value": {on} }},"off":{{"key":"off","value":1}}}},"allocations":[{{"key":"a0","rules":[],"splits":[{{"variationKey":"on","shards":[]}}],"doLog":false}}]}}}}}}"#
            )
        };
        let context = EvaluationContext::new(
            Some("alice".into()),
            std::sync::Arc::new(Default::default()),
        );
        for (on, expected) in [
            ("-0", Ok(Some(0))),
            ("-1", Ok(Some(-1))),
            ("1.5", Err(EvaluationError::FlagConfigurationInvalid)),
            ("-0.0", Err(EvaluationError::FlagConfigurationInvalid)),
        ] {
            let config = Configuration::from_server_response(
                UniversalFlagConfig::from_json(flag(on).into_bytes()).unwrap(),
            );
            let result = config.eval_flag(
                "f",
                &context,
                crate::ExpectedFlagType::Integer,
                chrono::Utc::now(),
            );
            assert_eq!(
                result.map(|assignment| assignment.value.as_integer()),
                expected,
                "{on}"
            );
        }
    }
}
