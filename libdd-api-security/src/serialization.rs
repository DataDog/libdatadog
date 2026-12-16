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
