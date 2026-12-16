// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use alloc::borrow::Cow;
use core::fmt;
use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};

use crate::{
    Field, MAX_ARRAY_NODES, MAX_CONTAINER_DEPTH, MAX_JSON_INPUT_BYTES, MAX_RECORD_NODES,
    MAX_TOTAL_NODES, ScalarType, Schema, SchemaOptions, insert_variant, truncate_key,
};

const ARBITRARY_PRECISION_NUMBER_TOKEN: &str = "$serde_json::private::Number";
const INITIAL_RECORD_CAPACITY: usize = 8;

pub fn parse(input: &str, options: SchemaOptions) -> Result<Schema<'_>, serde_json::Error> {
    if input.len() > MAX_JSON_INPUT_BYTES {
        return Err(de::Error::custom(format_args!(
            "JSON input size {} exceeds maximum allowed {MAX_JSON_INPUT_BYTES} bytes",
            input.len()
        )));
    }
    let mut deserializer = serde_json::Deserializer::from_str(input);
    let mut remaining_nodes = MAX_TOTAL_NODES;
    let schema = Seed {
        depth: MAX_CONTAINER_DEPTH,
        options,
        remaining_nodes: &mut remaining_nodes,
    }
    .deserialize(&mut deserializer)?;
    deserializer.end()?;
    Ok(schema)
}

#[derive(Deserialize)]
#[serde(transparent)]
struct Key<'a>(#[serde(borrow)] Cow<'a, str>);

// serde_json's arbitrary_precision represents numbers as a single-entry map
// whose key deserializer forwards deserialize_newtype_struct to
// visit_borrowed_str(TOKEN), whereas real JSON keys invoke visit_newtype_struct.
enum FirstKey<'a> {
    Number,
    Map(Cow<'a, str>),
    Discarded,
}

struct FirstKeySeed {
    keep: bool,
}

impl<'de> DeserializeSeed<'de> for FirstKeySeed {
    type Value = FirstKey<'de>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_newtype_struct("Key", self)
    }
}

impl<'de> Visitor<'de> for FirstKeySeed {
    type Value = FirstKey<'de>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a string key")
    }

    fn visit_newtype_struct<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        if self.keep {
            Ok(FirstKey::Map(Key::deserialize(deserializer)?.0))
        } else {
            IgnoredAny::deserialize(deserializer)?;
            Ok(FirstKey::Discarded)
        }
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        if value == ARBITRARY_PRECISION_NUMBER_TOKEN {
            Ok(FirstKey::Number)
        } else {
            Err(E::invalid_value(de::Unexpected::Str(value), &self))
        }
    }
}

struct Seed<'n> {
    depth: usize,
    options: SchemaOptions,
    remaining_nodes: &'n mut usize,
}

impl<'de> DeserializeSeed<'de> for Seed<'_> {
    type Value = Schema<'de>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        *self.remaining_nodes = self.remaining_nodes.saturating_sub(1);
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Seed<'_> {
    type Value = Schema<'de>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(Schema::Scalar(ScalarType::Null))
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(Schema::Scalar(ScalarType::Boolean))
    }

    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
        Ok(Schema::Scalar(if self.options.numbers_as_float {
            ScalarType::Float
        } else {
            ScalarType::Integer
        }))
    }

    fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
        self.visit_i64(0)
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok(Schema::Scalar(ScalarType::Float))
    }

    fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
        Ok(Schema::Scalar(ScalarType::String))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut input: A) -> Result<Self::Value, A::Error> {
        let mut variants = Vec::new();
        let mut len = 0;
        let limit = if self.depth > 1 { MAX_ARRAY_NODES } else { 0 };
        while len < limit && *self.remaining_nodes > 0 {
            let Some(value) = input.next_element_seed(Seed {
                depth: self.depth - 1,
                options: self.options,
                remaining_nodes: self.remaining_nodes,
            })?
            else {
                return Ok(Schema::array(
                    variants,
                    len,
                    self.options.array_length_limit,
                    false,
                ));
            };
            insert_variant(&mut variants, value);
            len += 1;
        }
        let selected = len;
        while input.next_element::<IgnoredAny>()?.is_some() {
            len += 1;
        }
        Ok(Schema::array(
            variants,
            len,
            self.options.array_length_limit,
            selected < limit && len > selected,
        ))
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut input: A) -> Result<Self::Value, A::Error> {
        let limit = if self.depth > 1 { MAX_RECORD_NODES } else { 0 };
        let Some(first) = input.next_key_seed(FirstKeySeed {
            keep: limit > 0 && *self.remaining_nodes > 0,
        })?
        else {
            return Ok(Schema::record(Vec::new(), 0, false));
        };
        let mut fields = Vec::new();
        let mut len = 1;
        let selected = match first {
            FirstKey::Number => {
                input.next_value::<IgnoredAny>()?;
                return Ok(Schema::Scalar(ScalarType::Float));
            }
            FirstKey::Discarded => {
                input.next_value::<IgnoredAny>()?;
                0
            }
            FirstKey::Map(key) => {
                self.select_field(&mut input, key, &mut fields)?;
                while len < limit && *self.remaining_nodes > 0 {
                    let Some(Key(key)) = input.next_key()? else {
                        return Ok(Schema::record(fields, len, false));
                    };
                    self.select_field(&mut input, key, &mut fields)?;
                    len += 1;
                }
                len
            }
        };
        while input.next_key::<IgnoredAny>()?.is_some() {
            input.next_value::<IgnoredAny>()?;
            len += 1;
        }
        Ok(Schema::record(
            fields,
            len,
            selected < limit && len > selected,
        ))
    }
}

impl Seed<'_> {
    fn select_field<'de, A: MapAccess<'de>>(
        &mut self,
        input: &mut A,
        key: Cow<'de, str>,
        fields: &mut Vec<Field<'de>>,
    ) -> Result<(), A::Error> {
        if key.is_empty() {
            *self.remaining_nodes -= 1;
            input.next_value::<IgnoredAny>()?;
        } else {
            let value = input.next_value_seed(Seed {
                depth: self.depth - 1,
                options: self.options,
                remaining_nodes: self.remaining_nodes,
            })?;
            if fields.is_empty() {
                fields.reserve(INITIAL_RECORD_CAPACITY);
            }
            fields.push(Field {
                name: truncate_key(key),
                schema: value,
            });
        }
        Ok(())
    }
}
