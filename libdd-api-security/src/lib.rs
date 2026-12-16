// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Structural schema extraction for API Security.
//!
//! Extracts types, property names, array lengths, and truncation flags without scalar values.

use core::cmp::Ordering;
use serde::{Serialize, Serializer};
use serde_json::Value;
extern crate alloc;
use alloc::borrow::Cow;

mod json;
mod serialization;
mod source;
pub use source::{SchemaSource, SourceKind, extract_schema_from_source};

/// Maximum visited value levels, including the root.
pub const MAX_CONTAINER_DEPTH: usize = 18;
/// Maximum array elements selected before deduplication.
pub const MAX_ARRAY_NODES: usize = 10;
/// Maximum object entries selected, including skipped empty keys.
pub const MAX_RECORD_NODES: usize = 255;
/// Maximum total value nodes visited across a single extraction.
pub const MAX_TOTAL_NODES: usize = 10_000;
/// Maximum retained byte length of an object property name.
pub const MAX_KEY_LENGTH: usize = 4096;
/// Maximum accepted JSON input size in bytes.
pub const MAX_JSON_INPUT_BYTES: usize = 1024 * 1024;
/// Maximum serialized schema output size in bytes.
pub const MAX_OUTPUT_BYTES: usize = 256 * 1024;

/// Scalar value type, serialized as its numeric schema code.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ScalarType {
    /// Unrecognized value type from an input adapter.
    Unknown,
    Null,
    Boolean,
    Integer,
    String,
    Float,
}

impl ScalarType {
    /// Numeric type code used in the wire format.
    #[must_use]
    pub const fn code(&self) -> u8 {
        match self {
            Self::Unknown => 0,
            Self::Null => 1,
            Self::Boolean => 2,
            Self::Integer => 4,
            Self::String => 8,
            Self::Float => 16,
        }
    }
}

impl Serialize for ScalarType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u8(self.code())
    }
}

/// Extracted structure of a value.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Schema<'a> {
    Scalar(ScalarType),
    Array {
        /// Sorted, deduplicated element schemas.
        variants: Vec<Self>,
        /// Original array length (capped by [`SchemaOptions::array_length_limit`]).
        len: usize,
        /// True if input exceeded [`MAX_ARRAY_NODES`] or [`MAX_TOTAL_NODES`].
        truncated: bool,
    },
    Object {
        /// Sorted non-empty fields.
        fields: Vec<Field<'a>>,
        /// True if input exceeded [`MAX_RECORD_NODES`] or [`MAX_TOTAL_NODES`].
        truncated: bool,
    },
}

/// Object property name and value schema.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Field<'a> {
    /// Property name, truncated to [`MAX_KEY_LENGTH`] bytes on a UTF-8 boundary.
    pub name: Cow<'a, str>,
    pub schema: Schema<'a>,
}

/// Extract a schema borrowing property names from a parsed `serde_json::Value`.
///
/// Object selection follows the map's iteration order.
///
/// # Examples
///
/// ```
/// use libdd_api_security::{ScalarType, Schema, extract_schema};
///
/// let input = serde_json::json!(["alice", "bob"]);
/// assert_eq!(
///     extract_schema(&input),
///     Schema::Array {
///         variants: vec![Schema::Scalar(ScalarType::String)],
///         len: 2,
///         truncated: false,
///     }
/// );
/// ```
#[must_use]
pub fn extract_schema(input: &Value) -> Schema<'_> {
    let mut remaining_nodes = MAX_TOTAL_NODES - 1;
    extract_at_depth(input, MAX_CONTAINER_DEPTH, &mut remaining_nodes)
}

/// Normalization options applied before array deduplication.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default)]
pub struct SchemaOptions {
    /// Emit integers as [`ScalarType::Float`].
    pub numbers_as_float: bool,
    /// Cap reported array lengths without changing truncation flags.
    pub array_length_limit: Option<usize>,
}

impl SchemaOptions {
    /// Create default schema normalization options.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            numbers_as_float: false,
            array_length_limit: None,
        }
    }

    /// Emit integers as [`ScalarType::Float`].
    #[must_use]
    pub const fn with_numbers_as_float(mut self, enabled: bool) -> Self {
        self.numbers_as_float = enabled;
        self
    }

    /// Cap reported array lengths without changing truncation flags.
    #[must_use]
    pub const fn with_array_length_limit(mut self, limit: Option<usize>) -> Self {
        self.array_length_limit = limit;
        self
    }
}

/// Errors from JSON schema extraction and serialization.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum SchemaError {
    /// Input exceeded [`MAX_JSON_INPUT_BYTES`].
    #[error("JSON input size {len} exceeds maximum allowed {limit} bytes")]
    InputTooLarge { len: usize, limit: usize },
    /// Invalid JSON syntax, unsupported number, or trailing data.
    #[error("invalid JSON input: {0}")]
    InvalidJson(#[source] serde_json::Error),
    /// Serialized schema exceeded [`MAX_OUTPUT_BYTES`].
    #[error("serialized schema exceeds maximum allowed {limit} bytes")]
    OutputTooLarge { limit: usize },
    /// Failed to serialize the extracted schema.
    #[error("could not serialize schema: {0}")]
    Serialization(#[source] serde_json::Error),
}

/// Stream JSON text directly into a [`Schema`], borrowing unescaped keys.
///
/// # Errors
///
/// Fails if input exceeds [`MAX_JSON_INPUT_BYTES`], is invalid JSON, or has trailing data.
pub fn extract_schema_from_json(input: &str) -> Result<Schema<'_>, serde_json::Error> {
    json::parse(input, SchemaOptions::default())
}

/// Parse JSON text and return its schema as compact JSON.
///
/// # Errors
///
/// Returns [`SchemaError`] on invalid JSON or when input/output size limits are exceeded.
///
/// # Examples
///
/// ```
/// use libdd_api_security::extract_schema_json;
/// assert_eq!(
///     extract_schema_json(r#"["a", "b"]"#)?,
///     r#"[[[8]],{"len":2}]"#
/// );
/// # Ok::<(), libdd_api_security::SchemaError>(())
/// ```
pub fn extract_schema_json(input: &str) -> Result<String, SchemaError> {
    extract_schema_json_with_options(input, SchemaOptions::default())
}

/// Like [`extract_schema_json`], applying [`SchemaOptions`] before deduplication.
///
/// # Errors
///
/// Returns the same [`SchemaError`] variants as [`extract_schema_json`].
pub fn extract_schema_json_with_options(
    input: &str,
    options: SchemaOptions,
) -> Result<String, SchemaError> {
    if input.len() > MAX_JSON_INPUT_BYTES {
        return Err(SchemaError::InputTooLarge {
            len: input.len(),
            limit: MAX_JSON_INPUT_BYTES,
        });
    }
    let schema = json::parse(input, options).map_err(SchemaError::InvalidJson)?;
    schema.to_json()
}

fn extract_at_depth<'a>(
    input: &'a Value,
    remaining_depth: usize,
    remaining_nodes: &mut usize,
) -> Schema<'a> {
    match input {
        Value::Null => Schema::Scalar(ScalarType::Null),
        Value::Bool(_) => Schema::Scalar(ScalarType::Boolean),
        Value::Number(number) if number.is_i64() || number.is_u64() => {
            Schema::Scalar(ScalarType::Integer)
        }
        Value::Number(_) => Schema::Scalar(ScalarType::Float),
        Value::String(_) => Schema::Scalar(ScalarType::String),
        Value::Array(values) => {
            let limit = if remaining_depth > 1 {
                MAX_ARRAY_NODES
            } else {
                0
            };
            let mut variants = Vec::new();
            let mut budget_truncated = false;
            for value in values.iter().take(limit) {
                if *remaining_nodes == 0 {
                    budget_truncated = true;
                    break;
                }
                *remaining_nodes -= 1;
                insert_variant(
                    &mut variants,
                    extract_at_depth(value, remaining_depth - 1, remaining_nodes),
                );
            }
            Schema::array(variants, values.len(), None, budget_truncated)
        }
        Value::Object(object) => {
            let limit = if remaining_depth > 1 {
                MAX_RECORD_NODES
            } else {
                0
            };
            let mut fields = Vec::with_capacity(object.len().min(limit).min(*remaining_nodes));
            let mut budget_truncated = false;
            // Select before skipping empty keys so they still consume quota.
            for (name, value) in object.iter().take(limit) {
                if *remaining_nodes == 0 {
                    budget_truncated = true;
                    break;
                }
                *remaining_nodes -= 1;
                if name.is_empty() {
                    continue;
                }
                fields.push(Field {
                    name: truncate_key(Cow::Borrowed(name)),
                    schema: extract_at_depth(value, remaining_depth - 1, remaining_nodes),
                });
            }
            Schema::record(fields, object.len(), budget_truncated)
        }
    }
}

pub(crate) fn truncate_key(name: Cow<'_, str>) -> Cow<'_, str> {
    if name.len() <= MAX_KEY_LENGTH {
        return name;
    }
    let end = name.floor_char_boundary(MAX_KEY_LENGTH);
    match name {
        Cow::Borrowed(s) => Cow::Borrowed(s.get(..end).unwrap_or(s)),
        Cow::Owned(mut s) => {
            s.truncate(end);
            s.shrink_to_fit();
            Cow::Owned(s)
        }
    }
}

pub(crate) fn insert_variant<'a>(variants: &mut Vec<Schema<'a>>, value: Schema<'a>) {
    let Some((last, prefix)) = variants.split_last() else {
        variants.reserve_exact(1);
        variants.push(value);
        return;
    };
    match value.cmp(last) {
        Ordering::Equal => {}
        Ordering::Greater => variants.push(value),
        Ordering::Less => {
            if let Err(index) = prefix.binary_search(&value) {
                variants.insert(index, value);
            }
        }
    }
}

impl<'a> Schema<'a> {
    /// Serialize this schema as compact JSON within [`MAX_OUTPUT_BYTES`].
    ///
    /// # Errors
    ///
    /// Returns [`SchemaError::OutputTooLarge`] if the output exceeds [`MAX_OUTPUT_BYTES`], or
    /// [`SchemaError::Serialization`] if encoding fails.
    pub fn to_json(&self) -> Result<String, SchemaError> {
        if self.serialized_len_within(MAX_OUTPUT_BYTES).is_none() {
            return Err(SchemaError::OutputTooLarge {
                limit: MAX_OUTPUT_BYTES,
            });
        }
        serde_json::to_string(self).map_err(SchemaError::Serialization)
    }

    fn array(
        variants: Vec<Self>,
        len: usize,
        length_limit: Option<usize>,
        budget_truncated: bool,
    ) -> Self {
        Self::Array {
            variants,
            len: length_limit.map_or(len, |limit| len.min(limit)),
            truncated: len > MAX_ARRAY_NODES || budget_truncated,
        }
    }

    fn record(mut fields: Vec<Field<'a>>, len: usize, budget_truncated: bool) -> Self {
        if !fields.is_sorted_by(|left, right| left.name < right.name) {
            // Stable sorting preserves the first selected duplicate key.
            fields.sort_by(|left, right| left.name.cmp(&right.name));
            fields.dedup_by(|left, right| left.name == right.name);
        }
        Self::Object {
            fields,
            truncated: len > MAX_RECORD_NODES || budget_truncated,
        }
    }
}

#[cfg(test)]
mod tests;
