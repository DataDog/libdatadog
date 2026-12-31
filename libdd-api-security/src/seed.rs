// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use alloc::borrow::Cow;
use alloc::vec::Vec;
use core::fmt;
use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};

use crate::{
    Field, MAX_ARRAY_NODES, MAX_CONTAINER_DEPTH, MAX_RECORD_NODES, ScalarType, Schema,
    SchemaOptions, insert_variant,
};

const ARBITRARY_PRECISION_NUMBER_TOKEN: &str = "$serde_json::private::Number";
const INITIAL_RECORD_CAPACITY: usize = 8;

/// Serde [`DeserializeSeed`] that extracts a [`Schema`] from any [`Deserializer`].
///
/// Works with streaming format deserializers (such as `serde_json::Deserializer`) as well as
/// in-memory values implementing [`Deserializer`] (such as `&serde_json::Value`).
///
/// Serde `bytes` map to [`ScalarType::String`], `none` and `unit` map to [`ScalarType::Null`],
/// `some` and newtype structs unwrap transparently, and map keys must deserialize as strings.
#[derive(Clone, Copy, Debug)]
pub struct SchemaSeed {
    depth: usize,
    options: SchemaOptions,
    serde_json_arbitrary_precision: bool,
}

impl Default for SchemaSeed {
    fn default() -> Self {
        Self::new(SchemaOptions::new())
    }
}

impl SchemaSeed {
    /// Create a seed using `options` starting at [`MAX_CONTAINER_DEPTH`].
    #[must_use]
    pub const fn new(options: SchemaOptions) -> Self {
        Self {
            depth: MAX_CONTAINER_DEPTH,
            options,
            serde_json_arbitrary_precision: false,
        }
    }

    /// Recognize `serde_json`'s internal number token when its `arbitrary_precision` feature is
    /// enabled.
    ///
    /// Leave this disabled (the default) for non-`serde_json` deserializers.
    #[must_use]
    pub const fn with_serde_json_arbitrary_precision(mut self, enabled: bool) -> Self {
        self.serde_json_arbitrary_precision = enabled;
        self
    }

    const fn child(self) -> Self {
        Self {
            depth: self.depth.saturating_sub(1),
            ..self
        }
    }

    const fn integer(self) -> Schema<'static> {
        Schema::Scalar(if self.options.numbers_as_float {
            ScalarType::Float
        } else {
            ScalarType::Integer
        })
    }

    fn select_field<'de, A: MapAccess<'de>>(
        self,
        input: &mut A,
        key: Cow<'de, str>,
        fields: &mut Vec<Field<'de>>,
    ) -> Result<(), A::Error> {
        if key.is_empty() {
            input.next_value::<IgnoredAny>()?;
        } else {
            let value = input.next_value_seed(self.child())?;
            if fields.is_empty() {
                fields.reserve(INITIAL_RECORD_CAPACITY);
            }
            fields.push(Field {
                name: key,
                schema: value,
            });
        }
        Ok(())
    }

    fn visit_map_with_arbitrary_precision<'de, A: MapAccess<'de>>(
        self,
        mut input: A,
        limit: usize,
    ) -> Result<Schema<'de>, A::Error> {
        let Some(first) = input.next_key_seed(FirstKeySeed { keep: limit > 0 })? else {
            return Ok(Schema::record(Vec::new(), 0));
        };
        let mut fields = Vec::new();
        let mut len = 1;
        match first {
            FirstKey::Number => {
                let kind = input.next_value_seed(NumberKindSeed {
                    numbers_as_float: self.options.numbers_as_float,
                })?;
                return Ok(Schema::Scalar(kind));
            }
            FirstKey::Discarded => {
                input.next_value::<IgnoredAny>()?;
            }
            FirstKey::Map(key) => {
                self.select_field(&mut input, key, &mut fields)?;
                while len < limit {
                    let Some(Key(key)) = input.next_key()? else {
                        return Ok(Schema::record(fields, len));
                    };
                    self.select_field(&mut input, key, &mut fields)?;
                    len += 1;
                }
            }
        }
        while input.next_key::<IgnoredAny>()?.is_some() {
            input.next_value::<IgnoredAny>()?;
            len += 1;
        }
        Ok(Schema::record(fields, len))
    }
}

impl<'de> DeserializeSeed<'de> for SchemaSeed {
    type Value = Schema<'de>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for SchemaSeed {
    type Value = Schema<'de>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any structured value")
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(Schema::Scalar(ScalarType::Boolean))
    }

    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
        Ok(self.integer())
    }

    fn visit_i128<E: de::Error>(self, _: i128) -> Result<Self::Value, E> {
        Ok(self.integer())
    }

    fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
        Ok(self.integer())
    }

    fn visit_u128<E: de::Error>(self, _: u128) -> Result<Self::Value, E> {
        Ok(self.integer())
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok(Schema::Scalar(ScalarType::Float))
    }

    fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
        Ok(Schema::Scalar(ScalarType::String))
    }

    fn visit_bytes<E: de::Error>(self, _: &[u8]) -> Result<Self::Value, E> {
        Ok(Schema::Scalar(ScalarType::String))
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(Schema::Scalar(ScalarType::Null))
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        self.deserialize(deserializer)
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(Schema::Scalar(ScalarType::Null))
    }

    fn visit_newtype_struct<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        self.deserialize(deserializer)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut input: A) -> Result<Self::Value, A::Error> {
        let mut variants = Vec::new();
        let mut len = 0;
        let limit = if self.depth > 1 { MAX_ARRAY_NODES } else { 0 };
        while len < limit {
            let Some(value) = input.next_element_seed(self.child())? else {
                return Ok(Schema::array(
                    variants,
                    len,
                    self.options.array_length_limit,
                ));
            };
            insert_variant(&mut variants, value);
            len += 1;
        }
        while input.next_element::<IgnoredAny>()?.is_some() {
            len += 1;
        }
        Ok(Schema::array(
            variants,
            len,
            self.options.array_length_limit,
        ))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut input: A) -> Result<Self::Value, A::Error> {
        let limit = if self.depth > 1 { MAX_RECORD_NODES } else { 0 };
        if self.serde_json_arbitrary_precision {
            return self.visit_map_with_arbitrary_precision(input, limit);
        }
        let mut fields = Vec::new();
        let mut len = 0;
        while len < limit {
            let Some(Key(key)) = input.next_key()? else {
                return Ok(Schema::record(fields, len));
            };
            self.select_field(&mut input, key, &mut fields)?;
            len += 1;
        }
        while input.next_key::<IgnoredAny>()?.is_some() {
            input.next_value::<IgnoredAny>()?;
            len += 1;
        }
        Ok(Schema::record(fields, len))
    }
}

#[derive(Deserialize)]
#[serde(transparent)]
struct Key<'a>(#[serde(borrow)] Cow<'a, str>);

// serde_json's arbitrary_precision represents numbers as a single-entry map
// whose key deserializer forwards deserialize_newtype_struct to
// visit_str(TOKEN), whereas real JSON keys invoke visit_newtype_struct.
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

struct NumberKindSeed {
    numbers_as_float: bool,
}

impl<'de> DeserializeSeed<'de> for NumberKindSeed {
    type Value = ScalarType;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl Visitor<'_> for NumberKindSeed {
    type Value = ScalarType;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON number")
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        if !self.numbers_as_float && (value.parse::<i64>().is_ok() || value.parse::<u64>().is_ok())
        {
            Ok(ScalarType::Integer)
        } else {
            Ok(ScalarType::Float)
        }
    }
}
