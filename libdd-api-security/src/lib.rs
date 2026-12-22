// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Structural schema extraction for API Security.
//!
//! Extracts types, property names, array lengths, and truncation flags without scalar values.

use core::cmp::Ordering;
use serde::de::DeserializeSeed;
use serde::{Deserializer, Serialize, Serializer};
extern crate alloc;
use alloc::borrow::Cow;

mod seed;
mod serialization;

pub use seed::SchemaSeed;

/// Maximum visited value levels, including the root (matches `libddwaf`'s `extract_schema`).
pub const MAX_CONTAINER_DEPTH: usize = 18;
/// Maximum array elements selected before deduplication (matches `libddwaf`'s `extract_schema`).
pub const MAX_ARRAY_NODES: usize = 10;
/// Maximum object entries selected, including skipped empty keys (matches `libddwaf`'s
/// `extract_schema`).
pub const MAX_RECORD_NODES: usize = 255;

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
        /// True if input exceeded [`MAX_ARRAY_NODES`].
        truncated: bool,
    },
    Object {
        /// Sorted non-empty fields.
        fields: Vec<Field<'a>>,
        /// True if input exceeded [`MAX_RECORD_NODES`].
        truncated: bool,
    },
}

/// Object property name and value schema.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Field<'a> {
    pub name: Cow<'a, str>,
    pub schema: Schema<'a>,
}

/// Extract a schema from any Serde [`Deserializer`].
///
/// Works with streaming format deserializers (such as `serde_json::Deserializer`) as well as
/// in-memory values that implement [`Deserializer`] (such as `&serde_json::Value`).
///
/// # Errors
///
/// Returns any error reported by `deserializer`.
///
/// # Examples
///
/// ```
/// use libdd_api_security::{ScalarType, Schema, SchemaOptions, extract_schema};
///
/// let mut deserializer = serde_json::Deserializer::from_str(r#"["alice", "bob"]"#);
/// let schema = extract_schema(&mut deserializer, SchemaOptions::new())?;
/// assert_eq!(
///     schema,
///     Schema::Array {
///         variants: vec![Schema::Scalar(ScalarType::String)],
///         len: 2,
///         truncated: false,
///     }
/// );
/// # Ok::<(), serde_json::Error>(())
/// ```
pub fn extract_schema<'de, D: Deserializer<'de>>(
    deserializer: D,
    options: SchemaOptions,
) -> Result<Schema<'de>, D::Error> {
    SchemaSeed::new(options).deserialize(deserializer)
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
    /// Invalid JSON syntax, unsupported number, or trailing data.
    #[error("invalid JSON input: {0}")]
    InvalidJson(#[source] serde_json::Error),
    /// Failed to serialize the extracted schema.
    #[error("could not serialize schema: {0}")]
    Serialization(#[source] serde_json::Error),
}

/// Stream JSON text directly into a [`Schema`], borrowing unescaped keys.
///
/// Unlike calling [`extract_schema`] on a `serde_json::Deserializer` directly,
/// this helper rejects trailing tokens after the root value and enables
/// [`SchemaSeed::with_serde_json_arbitrary_precision`] so downstream
/// `serde_json/arbitrary_precision` feature unification does not change results.
///
/// # Errors
///
/// Returns [`SchemaError::InvalidJson`] if input is invalid JSON or has trailing data.
pub fn extract_schema_from_json(
    input: &str,
    options: SchemaOptions,
) -> Result<Schema<'_>, SchemaError> {
    let mut deserializer = serde_json::Deserializer::from_str(input);
    let schema = SchemaSeed::new(options)
        .with_serde_json_arbitrary_precision(true)
        .deserialize(&mut deserializer)
        .map_err(SchemaError::InvalidJson)?;
    deserializer.end().map_err(SchemaError::InvalidJson)?;
    Ok(schema)
}

/// Parse JSON text and return its schema as compact JSON.
///
/// Applies [`SchemaOptions`] before deduplication and enforces the same
/// trailing-data and `arbitrary_precision` handling as [`extract_schema_from_json`].
///
/// # Errors
///
/// Returns [`SchemaError`] on invalid JSON or serialization failure.
///
/// # Examples
///
/// ```
/// use libdd_api_security::{SchemaOptions, extract_schema_json};
/// assert_eq!(
///     extract_schema_json(r#"["a", "b"]"#, SchemaOptions::new())?,
///     r#"[[[8]],{"len":2}]"#
/// );
/// # Ok::<(), libdd_api_security::SchemaError>(())
/// ```
pub fn extract_schema_json(input: &str, options: SchemaOptions) -> Result<String, SchemaError> {
    extract_schema_from_json(input, options)?.to_json()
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
    /// Serialize this schema as compact JSON.
    ///
    /// # Errors
    ///
    /// Returns [`SchemaError::Serialization`] if encoding fails.
    pub fn to_json(&self) -> Result<String, SchemaError> {
        serde_json::to_string(self).map_err(SchemaError::Serialization)
    }

    pub(crate) fn array(variants: Vec<Self>, len: usize, length_limit: Option<usize>) -> Self {
        Self::Array {
            variants,
            len: length_limit.map_or(len, |limit| len.min(limit)),
            truncated: len > MAX_ARRAY_NODES,
        }
    }

    pub(crate) fn record(mut fields: Vec<Field<'a>>, len: usize) -> Self {
        if !fields.is_sorted_by(|left, right| left.name < right.name) {
            // Stable sorting preserves the first selected duplicate key.
            fields.sort_by(|left, right| left.name.cmp(&right.name));
            fields.dedup_by(|left, right| left.name == right.name);
        }
        Self::Object {
            fields,
            truncated: len > MAX_RECORD_NODES,
        }
    }
}

#[cfg(test)]
mod tests;
