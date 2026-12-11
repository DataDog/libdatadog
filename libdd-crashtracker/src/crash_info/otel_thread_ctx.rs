// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! OTel thread-level context captured from the crashing process.
//!
//! Each entry represents the `otel_thread_ctx_v1` TLS record for one thread,
//! decoded from the crashing process's memory

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A decoded OTel thread-level context from one thread
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct OtelThreadContext {
    /// Thread ID that owned this context.
    pub tid: i32,
    /// Thread name
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_name: Option<String>,
    /// trace-id as 32 lowercase hex characters.
    pub trace_id: String,
    /// Span-id as 16 lowercase hex characters.
    pub span_id: String,
    /// trace-flags byte.
    pub trace_flags: u8,
    /// Decoded key-value attributes from the record's packed `attrs_data`
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attributes: Vec<OtelAttribute>,
}

/// A single key-value attribute from the OTel thread context record.
///
/// During collection the key is stored as the numeric index into the process
/// context's `threadlocal.attribute_key_map`. The builder resolves it to the
/// actual key name before the crash report is finalized.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct OtelAttribute {
    /// Attribute key name. When the process context is available, this is
    /// resolved from its `threadlocal.attribute_key_map`. Otherwise it is the
    /// numeric key index as a string (e.g. `"0"`, `"1"`).
    pub key: String,
    /// The attribute value as a UTF-8 string.
    pub value: String,
}
