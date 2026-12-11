// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! OTel process-level context captured from the crashing process.
//!
//! The process context is published as a protobuf-encoded payload in a
//! memory-mapped region discoverable via `/proc/<pid>/maps`. This module
//! defines the JSON-serializable representation stored in the crash report.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Key used in `extra_attributes` for the thread-local attribute key map.
const THREADLOCAL_KEY_MAP_ATTR: &str = "threadlocal.attribute_key_map";

/// Decoded OTel process context from the crashing process.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct OtelProcessContext {
    /// Resource attributes (service.name, telemetry.sdk.language, etc.)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resource_attributes: Vec<OtelProcessAttribute>,
    /// Extra attributes (e.g. threadlocal.attribute_key_map)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_attributes: Vec<OtelProcessAttribute>,
}

impl OtelProcessContext {
    /// Extract the `threadlocal.attribute_key_map` from `extra_attributes`,
    /// if present. This is an ordered list of key names; thread context
    /// `OtelAttribute::key_index` values are indices into this list.
    pub fn threadlocal_attribute_key_map(&self) -> Option<Vec<String>> {
        let attr = self
            .extra_attributes
            .iter()
            .find(|a| a.key == THREADLOCAL_KEY_MAP_ATTR)?;
        match &attr.value {
            OtelProcessAttributeValue::StringArray(arr) => Some(arr.clone()),
            _ => None,
        }
    }
}

/// A single key-value attribute from the OTel process context.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct OtelProcessAttribute {
    /// Attribute key (e.g. "service.name").
    pub key: String,
    /// Attribute value.
    pub value: OtelProcessAttributeValue,
}

/// Value of a process context attribute.
///
/// Covers the subset of OTel `AnyValue` types that appear in practice.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum OtelProcessAttributeValue {
    String(String),
    Int(i64),
    Double(f64),
    Bool(bool),
    StringArray(Vec<String>),
}
