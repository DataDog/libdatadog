// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::{Field, Schema};
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Serialize, Serializer};

#[derive(Serialize)]
struct ArrayMetadata {
    len: usize,
    #[serde(skip_serializing_if = "core::ops::Not::not")]
    truncated: bool,
}

#[derive(Serialize)]
struct RecordMetadata {
    truncated: bool,
}

struct Fields<'a, 'b>(&'a [Field<'b>]);

impl Serialize for Fields<'_, '_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for field in self.0 {
            map.serialize_entry(&field.name, &field.schema)?;
        }
        map.end()
    }
}

impl Serialize for Schema<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Scalar(code) => {
                let mut seq = serializer.serialize_seq(Some(1))?;
                seq.serialize_element(code)?;
                seq.end()
            }
            Self::Array {
                variants,
                len,
                truncated,
            } => {
                let mut seq = serializer.serialize_seq(Some(2))?;
                seq.serialize_element(variants)?;
                seq.serialize_element(&ArrayMetadata {
                    len: *len,
                    truncated: *truncated,
                })?;
                seq.end()
            }
            Self::Object { fields, truncated } => {
                let mut seq = serializer.serialize_seq(Some(1 + usize::from(*truncated)))?;
                seq.serialize_element(&Fields(fields))?;
                if *truncated {
                    seq.serialize_element(&RecordMetadata { truncated: true })?;
                }
                seq.end()
            }
        }
    }
}

impl Schema<'_> {
    /// Compute the exact compact JSON serialized byte length if it does not exceed `limit`.
    pub(crate) fn serialized_len_within(&self, limit: usize) -> Option<usize> {
        let mut total = 0;
        self.add_serialized_len(&mut total, limit).then_some(total)
    }

    fn add_serialized_len(&self, total: &mut usize, limit: usize) -> bool {
        let added = match self {
            Self::Scalar(code) => {
                // `[<code>]`
                2 + decimal_len(usize::from(code.code()))
            }
            Self::Array {
                variants,
                len,
                truncated,
            } => {
                // `[[...],{"len":<len>}]` or `[[...],{"len":<len>,"truncated":true}]`
                let fixed: usize = if *truncated { 30 } else { 13 };
                fixed
                    .saturating_add(decimal_len(*len))
                    .saturating_add(variants.len().saturating_sub(1))
            }
            Self::Object { fields, truncated } => {
                // `[{...}]` or `[{...},{"truncated":true}]`
                let fixed: usize = if *truncated { 23 } else { 4 };
                fixed.saturating_add(fields.len().saturating_sub(1))
            }
        };
        *total = total.saturating_add(added);
        if *total > limit {
            return false;
        }
        match self {
            Self::Scalar(_) => true,
            Self::Array { variants, .. } => variants
                .iter()
                .all(|variant| variant.add_serialized_len(total, limit)),
            Self::Object { fields, .. } => fields.iter().all(|field| {
                // `"<escaped-name>":`
                *total = total
                    .saturating_add(json_string_len(&field.name))
                    .saturating_add(1);
                *total <= limit && field.schema.add_serialized_len(total, limit)
            }),
        }
    }
}

const fn decimal_len(mut value: usize) -> usize {
    let mut digits = 1;
    while value >= 10 {
        value /= 10;
        digits += 1;
    }
    digits
}

fn json_string_len(value: &str) -> usize {
    let mut len: usize = 2;
    for byte in value.bytes() {
        len = len.saturating_add(match byte {
            b'"' | b'\\' | b'\x08' | b'\x09' | b'\x0A' | b'\x0C' | b'\x0D' => 2,
            0x00..=0x1F => 6,
            _ => 1,
        });
    }
    len
}
