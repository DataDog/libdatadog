// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use core::str::FromStr;
use libdd_trace_protobuf::deserializers::deserialize_null_into_default;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

use crate::{
    json::JsonObfuscator,
    replacer::{self, ReplaceRule},
};

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct MemcachedConfig {
    // Agent sent pascal case fields here in versions <7.79.0
    #[serde(alias = "Enabled")]
    pub enabled: bool,
    #[serde(alias = "KeepCommand")]
    pub keep_command: bool,
}

/// Mirrors the Datadog Agent defaults
/// see `pkg/config/schema/yaml/apm_config.yaml`
impl Default for MemcachedConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            keep_command: false,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct CreditCardConfig {
    pub enabled: bool,
    pub luhn: bool,
    #[serde(deserialize_with = "deserialize_null_into_default")]
    pub keep_values: HashSet<String>,
}

/// Mirrors the Datadog Agent defaults
/// see `pkg/config/schema/yaml/apm_config.yaml`
impl Default for CreditCardConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            luhn: false,
            keep_values: HashSet::new(),
        }
    }
}

/// Plain data: what a [`JsonObfuscator`] keeps and what it hands to a caller's transform. The
/// transform itself is not configuration and is passed per call; see
/// [`JsonObfuscator::obfuscate_with`].
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct JsonObfuscatorConfig {
    pub enabled: bool,
    /// `keep_keys` will specify a set of keys for which their values will
    /// not be obfuscated.
    // Accept both `/info`'s `keep_keys` and the Agent config's `keep_values`.
    #[serde(alias = "keep_values")]
    #[serde(deserialize_with = "deserialize_null_into_default")]
    pub keep_keys: HashSet<String>,
    /// `transform_keys` will specify a set of keys whose string values are passed to the
    /// transform callback given to [`JsonObfuscator::obfuscate_with`] or
    /// [`JsonObfuscator::obfuscate_into`]. Entry points that take no callback obfuscate these
    /// values like any other.
    // The Agent's only transform is SQL obfuscation, so its config calls this
    // `obfuscate_sql_values`. Its `/info` does not report the set at all, so a config built from
    // `/info` leaves this empty.
    #[serde(alias = "obfuscate_sql_values")]
    pub transform_keys: HashSet<String>,
}

/// Mirrors the Datadog Agent defaults for the elasticsearch,
/// opensearch and mongodb (`:374`) obfuscators, which are all enabled by default.
/// see `pkg/config/schema/yaml/apm_config.yaml`
impl Default for JsonObfuscatorConfig {
    fn default() -> Self {
        Self::enabled()
    }
}

impl JsonObfuscatorConfig {
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            keep_keys: HashSet::new(),
            transform_keys: HashSet::new(),
        }
    }

    #[must_use]
    pub fn enabled() -> Self {
        Self {
            enabled: true,
            keep_keys: HashSet::new(),
            transform_keys: HashSet::new(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct RedisConfig {
    // Agent sent pascal case fields here in versions <7.79.0
    #[serde(alias = "Enabled")]
    pub enabled: bool,
    #[serde(alias = "RemoveAllArgs")]
    pub remove_all_args: bool,
}

/// Mirrors the Datadog Agent defaults for both `redis` and `valkey`
/// which share the same schema and defaults.
/// see `pkg/config/schema/yaml/apm_config.yaml`
impl Default for RedisConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            remove_all_args: false,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Default, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct HttpConfig {
    pub remove_query_string: bool,
    pub remove_path_digits: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ObfuscationConfig {
    pub tag_replace_rules: Vec<ReplaceRule>,
    pub http: HttpConfig,
    pub memcached: MemcachedConfig,
    pub redis: RedisConfig,
    pub valkey: RedisConfig,
    pub credit_cards: CreditCardConfig,
    pub sql: SqlConfig,
    pub elasticsearch: JsonObfuscator,
    pub opensearch: JsonObfuscator,
    pub mongodb: JsonObfuscator,
}

// Small subset of `ObfuscationConfig` for stats obfuscation only
#[derive(Default)]
pub struct StatsObfuscationConfig {
    pub sql_obfuscation_mode: SqlObfuscationMode,
}

/// Reads a boolean flag from the environment, defaulting to `false`.
#[cfg(not(target_arch = "wasm32"))]
fn env_flag(name: &str) -> bool {
    libdd_env::env_bool(name).unwrap_or(false)
}

impl ObfuscationConfig {
    /// Builds the obfuscation config from environment variables.
    ///
    /// # Errors
    ///
    /// Returns an error if one of the regular expressions used by the config cannot be compiled.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn new_from_env() -> Result<Self, Box<dyn core::error::Error>> {
        use log::{debug, error};
        use std::env;

        let tag_replace_rules: Vec<ReplaceRule> = match env::var("DD_APM_REPLACE_TAGS") {
            Ok(replace_rules_str) => match replacer::parse_rules_from_string(&replace_rules_str) {
                Ok(res) => {
                    debug!("Successfully parsed DD_APM_REPLACE_TAGS: {res:?}");
                    res
                }
                Err(e) => {
                    error!("Failed to parse DD_APM_REPLACE_TAGS: {e}");
                    Vec::new()
                }
            },
            Err(_) => Vec::new(),
        };
        let http_remove_query_string = env_flag("DD_APM_OBFUSCATION_HTTP_REMOVE_QUERY_STRING");
        let http_remove_path_digits = env_flag("DD_APM_OBFUSCATION_HTTP_REMOVE_PATHS_WITH_DIGITS");
        let obfuscation_redis_enabled = env_flag("DD_APM_OBFUSCATION_REDIS_ENABLED");
        let obfuscation_redis_remove_all_args =
            env_flag("DD_APM_OBFUSCATION_REDIS_REMOVE_ALL_ARGS");

        let obfuscate_memcached = env_flag("DD_APM_OBFUSCATION_MEMCACHED_ENABLED");

        Ok(Self {
            tag_replace_rules,
            http: HttpConfig {
                remove_query_string: http_remove_query_string,
                remove_path_digits: http_remove_path_digits,
            },
            memcached: MemcachedConfig {
                enabled: obfuscate_memcached,
                keep_command: true,
            },
            credit_cards: CreditCardConfig {
                enabled: true,
                luhn: true,
                keep_values: HashSet::new(),
            },
            redis: RedisConfig {
                enabled: obfuscation_redis_enabled,
                remove_all_args: obfuscation_redis_remove_all_args,
            },
            ..Default::default()
        })
    }
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DbmsKind {
    #[default]
    Generic,
    Mssql,
    Mysql,
    Postgresql,
    Oracle,
    Db2,
}

/// See `DbmsKind` for the list of supported DBMS.
pub struct UnknownDBMSError;

impl FromStr for DbmsKind {
    type Err = UnknownDBMSError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let res = match value.to_lowercase().as_str() {
            "" => Self::Generic,
            "mssql" => Self::Mssql,
            "mysql" => Self::Mysql,
            "postgresql" => Self::Postgresql,
            "oracle" => Self::Oracle,
            "db2" | "ibm_db2" => Self::Db2,
            _ => return Err(UnknownDBMSError),
        };
        Ok(res)
    }
}

impl TryFrom<&str> for DbmsKind {
    type Error = UnknownDBMSError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        value.parse()
    }
}

#[allow(deprecated)]
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SqlObfuscationMode {
    #[default]
    #[deprecated(
        since = "3.0.0",
        note = "kept for compatibility with agent's obfuscator but has unintuitive behavior"
    )]
    #[serde(alias = "")]
    Unspecified,
    NormalizeOnly,
    ObfuscateOnly,
    ObfuscateAndNormalize,
}

/// How SQL is obfuscated.
///
/// In the default (`Unspecified`) mode only `replace_digits`, `keep_sql_alias` and
/// `dollar_quoted_func` have an effect, as in the Agent.
#[derive(Clone, Serialize, Deserialize, Default, Debug, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "public config schema, should not be refactored"
)]
#[serde(default)]
pub struct SqlConfig {
    pub replace_digits: bool,
    pub keep_sql_alias: bool,
    pub dollar_quoted_func: bool,
    pub keep_null: bool,
    pub keep_boolean: bool,
    pub keep_positional_parameter: bool,
    pub keep_trailing_semicolon: bool,
    pub keep_identifier_quotation: bool,
    pub replace_bind_parameter: bool,
    pub remove_space_between_parentheses: bool,
    pub keep_json_path: bool,
    pub obfuscation_mode: SqlObfuscationMode,
}

#[cfg(test)]
mod tests {
    use super::{DbmsKind, JsonObfuscatorConfig};

    #[test]
    fn test_db2_from_str() {
        for name in ["db2", "ibm_db2", "IBM_DB2"] {
            assert_eq!(name.parse().ok(), Some(DbmsKind::Db2), "{name}");
        }
    }

    /// Accept `/info` and obfuscation-config field names, ignoring unknown fields.
    #[cfg_attr(miri, ignore = "pure serde config parsing; no unsafe in path")]
    #[test]
    fn test_agent_json_obfuscation_field_names() {
        let from_info: JsonObfuscatorConfig =
            serde_json::from_str(r#"{"enabled":true,"keep_keys":["id"]}"#).unwrap();
        let from_agent_config: JsonObfuscatorConfig = serde_json::from_str(
            r#"{"enabled":true,"keep_values":["id"],"obfuscate_sql_values":["query"]}"#,
        )
        .unwrap();

        assert!(from_info.keep_keys.contains("id"));
        assert!(from_info.transform_keys.is_empty());
        assert_eq!(from_info.keep_keys, from_agent_config.keep_keys);
        assert!(from_agent_config.transform_keys.contains("query"));

        // An `/info` payload from a newer Agent carries fields this config does not have.
        let forward: JsonObfuscatorConfig =
            serde_json::from_str(r#"{"enabled":true,"keep_keys":[],"some_new_thing":3}"#).unwrap();
        assert!(forward.enabled);
    }
}
