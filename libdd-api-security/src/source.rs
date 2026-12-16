// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use alloc::borrow::Cow;

use crate::{
    Field, MAX_ARRAY_NODES, MAX_CONTAINER_DEPTH, MAX_RECORD_NODES, MAX_TOTAL_NODES, ScalarType,
    Schema, SchemaOptions, insert_variant, truncate_key,
};

/// Value kind and original container length.
#[non_exhaustive]
#[derive(Clone, Copy, Debug)]
pub enum SourceKind {
    Scalar(ScalarType),
    /// Original element count.
    Array(usize),
    /// Original entry count.
    Record(usize),
}

/// Lazy adapter over a caller-owned value tree.
///
/// Container lengths and entry order must stay stable during extraction; adapters
/// own cycle detection.
pub trait SchemaSource<'a>: Sized {
    type Error;

    /// Return this node's kind and length without reading children.
    fn kind(&self) -> SourceKind;

    /// Read array element at `index` (always `< len` on arrays).
    ///
    /// # Errors
    ///
    /// Returns the adapter error if reading the element fails.
    fn element(&self, index: usize) -> Result<Self, Self::Error>;

    /// Read record entry at `index`; return `None` to omit empty-key or unsupported values.
    ///
    /// # Errors
    ///
    /// Returns the adapter error if reading the entry fails.
    fn entry(&self, index: usize) -> Result<(Cow<'a, str>, Option<Self>), Self::Error>;
}

/// Extract a schema from a [`SchemaSource`], reading only selected children.
///
/// # Errors
///
/// Propagates the first adapter error from a visited child.
pub fn extract_schema_from_source<'a, S: SchemaSource<'a>>(
    input: &S,
    options: SchemaOptions,
) -> Result<Schema<'a>, S::Error> {
    let mut remaining_nodes = MAX_TOTAL_NODES - 1;
    extract(input, MAX_CONTAINER_DEPTH, options, &mut remaining_nodes)
}

fn extract<'a, S: SchemaSource<'a>>(
    input: &S,
    depth: usize,
    options: SchemaOptions,
    remaining_nodes: &mut usize,
) -> Result<Schema<'a>, S::Error> {
    Ok(match input.kind() {
        SourceKind::Scalar(ScalarType::Integer) if options.numbers_as_float => {
            Schema::Scalar(ScalarType::Float)
        }
        SourceKind::Scalar(kind) => Schema::Scalar(kind),
        SourceKind::Array(len) => {
            let limit = if depth > 1 { MAX_ARRAY_NODES } else { 0 };
            let mut variants = Vec::new();
            let mut budget_truncated = false;
            for index in 0..len.min(limit) {
                if *remaining_nodes == 0 {
                    budget_truncated = true;
                    break;
                }
                *remaining_nodes -= 1;
                insert_variant(
                    &mut variants,
                    extract(&input.element(index)?, depth - 1, options, remaining_nodes)?,
                );
            }
            Schema::array(variants, len, options.array_length_limit, budget_truncated)
        }
        SourceKind::Record(len) => {
            let limit = if depth > 1 { MAX_RECORD_NODES } else { 0 };
            let mut fields = Vec::with_capacity(len.min(limit).min(*remaining_nodes));
            let mut budget_truncated = false;
            for index in 0..len.min(limit) {
                if *remaining_nodes == 0 {
                    budget_truncated = true;
                    break;
                }
                *remaining_nodes -= 1;
                let (key, value) = input.entry(index)?;
                if !key.is_empty()
                    && let Some(value) = value
                {
                    fields.push(Field {
                        name: truncate_key(key),
                        schema: extract(&value, depth - 1, options, remaining_nodes)?,
                    });
                }
            }
            Schema::record(fields, len, budget_truncated)
        }
    })
}
