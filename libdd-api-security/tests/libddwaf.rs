// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

// Ported from libddwaf extract_schema_test.cpp @ 4b46c924647637b00f65ec7c8d3962728c940761.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::unreachable,
    clippy::panic
)]

use libdd_api_security::{
    ScalarType, SchemaOptions, SchemaSource, SourceKind, extract_schema,
    extract_schema_from_source, extract_schema_json,
};
use serde::de::{MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
extern crate alloc;
use alloc::{borrow::Cow, fmt};
use core::convert::Infallible;

// Test-only input tree retains duplicate keys and non-JSON invalid values,
// both of which serde_json::Value cannot represent.
enum Input {
    Scalar(Value),
    Array(Vec<Self>),
    Record(Vec<(String, Self)>),
    Unknown,
}

impl<'de> Deserialize<'de> for Input {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct InputVisitor;
        impl<'de> Visitor<'de> for InputVisitor {
            type Value = Input;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a value")
            }
            fn visit_unit<E>(self) -> Result<Input, E> {
                Ok(Input::Scalar(Value::Null))
            }
            fn visit_bool<E>(self, v: bool) -> Result<Input, E> {
                Ok(Input::Scalar(json!(v)))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Input, E> {
                Ok(Input::Scalar(json!(v)))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Input, E> {
                Ok(Input::Scalar(json!(v)))
            }
            fn visit_f64<E>(self, v: f64) -> Result<Input, E> {
                Ok(Input::Scalar(json!(v)))
            }
            fn visit_str<E>(self, v: &str) -> Result<Input, E> {
                Ok(Input::Scalar(json!(v)))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Input, A::Error> {
                let mut values = Vec::new();
                while let Some(value) = a.next_element()? {
                    values.push(value);
                }
                Ok(Input::Array(values))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Input, A::Error> {
                let mut fields = Vec::new();
                while let Some(entry) = a.next_entry()? {
                    fields.push(entry);
                }
                Ok(Input::Record(fields))
            }
        }
        d.deserialize_any(InputVisitor)
    }
}

struct Source<'a>(&'a Input);
impl<'a> SchemaSource<'a> for Source<'a> {
    type Error = Infallible;
    fn kind(&self) -> SourceKind {
        match self.0 {
            Input::Unknown => SourceKind::Scalar(ScalarType::Unknown),
            Input::Array(values) => SourceKind::Array(values.len()),
            Input::Record(fields) => SourceKind::Record(fields.len()),
            Input::Scalar(value) => SourceKind::Scalar(match value {
                Value::Null => ScalarType::Null,
                Value::Bool(_) => ScalarType::Boolean,
                Value::String(_) => ScalarType::String,
                Value::Number(n) if n.is_i64() || n.is_u64() => ScalarType::Integer,
                Value::Number(_) => ScalarType::Float,
                _ => unreachable!("test parser separates containers"),
            }),
        }
    }
    fn element(&self, index: usize) -> Result<Self, Self::Error> {
        let Input::Array(values) = self.0 else {
            unreachable!()
        };
        Ok(Self(&values[index]))
    }
    fn entry(&self, index: usize) -> Result<(Cow<'a, str>, Option<Self>), Self::Error> {
        let Input::Record(fields) = self.0 else {
            unreachable!()
        };
        let (key, value) = &fields[index];
        Ok((Cow::Borrowed(key), Some(Self(value))))
    }
}

fn mark_unknown(input: &mut Input, path: &[Value]) {
    let Some((head, tail)) = path.split_first() else {
        *input = Input::Unknown;
        return;
    };
    match input {
        Input::Array(values) => mark_unknown(
            &mut values[usize::try_from(head.as_u64().unwrap()).unwrap()],
            tail,
        ),
        Input::Record(fields) => {
            let (_, value) = fields
                .iter_mut()
                .find(|(key, _)| key == head.as_str().unwrap())
                .unwrap();
            mark_unknown(value, tail);
        }
        _ => panic!("invalid reference path"),
    }
}

fn canonical(schema: &mut Value) {
    match &mut schema.as_array_mut().unwrap()[0] {
        Value::Array(variants) => {
            for child in variants.iter_mut() {
                canonical(child);
            }
            variants.sort_by_cached_key(|v| serde_json::to_string(v).unwrap());
        }
        Value::Object(fields) => {
            for child in fields.values_mut() {
                canonical(child);
            }
            fields.sort_keys();
        }
        _ => {}
    }
}

fn assert_schema(mut actual: Value, mut expected: Value) {
    canonical(&mut actual);
    canonical(&mut expected);
    assert_eq!(actual, expected);
}

fn check_reference(name: &str) {
    let cases: Value = serde_json::from_str(include_str!("fixtures/libddwaf-schema.json")).unwrap();
    let case = cases
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap();
    for encoded in case["inputs"].as_array().unwrap() {
        let text = encoded.as_str().unwrap();
        let mut input: Input = serde_json::from_str(text).unwrap();
        if let Some(paths) = case["unknown_paths"].as_array() {
            for path in paths {
                mark_unknown(&mut input, path.as_array().unwrap());
            }
        }
        let schema = extract_schema_from_source(&Source(&input), SchemaOptions::default()).unwrap();
        assert_schema(
            serde_json::to_value(schema).unwrap(),
            case["schema"].clone(),
        );
        if case.get("unknown_paths").is_none() {
            let schema = extract_schema_json(text).unwrap();
            assert_schema(
                serde_json::from_str(&schema).unwrap(),
                case["schema"].clone(),
            );
        }
        if case["parsed_value_representable"] == true {
            let parsed: Value = serde_json::from_str(text).unwrap();
            assert_schema(
                serde_json::to_value(extract_schema(&parsed)).unwrap(),
                case["schema"].clone(),
            );
        }
    }
}

mod extract_schema {
    use super::check_reference;
    macro_rules! reference_tests {
        ($($test:ident => $name:literal),* $(,)?) => {$(
            #[test] fn $test() { check_reference($name); }
        )*};
    }
    reference_tests!(
        unknown_scalar_schema => "UnknownScalarSchema",
        null_scalar_schema => "NullScalarSchema",
        bool_scalar_schema => "BoolScalarSchema",
        int_scalar_schema => "IntScalarSchema",
        string_scalar_schema => "StringScalarSchema",
        float_scalar_schema => "FloatScalarSchema",
        empty_array_schema => "EmptyArraySchema",
        array_schema => "ArraySchema",
        array_with_duplicate_scalar_schema => "ArrayWithDuplicateScalarSchema",
        array_with_duplicate_maps_schema => "ArrayWithDuplicateMapsSchema",
        array_with_duplicate_arrays_schema => "ArrayWithDuplicateArraysSchema",
        array_with_duplicate_containers_schema => "ArrayWithDuplicateContainersSchema",
        empty_map_schema => "EmptyMapSchema",
        map_schema => "MapSchema",
        depth_limit => "DepthLimit",
        array_nodes_limit => "ArrayNodesLimit",
        record_nodes_limit => "RecordNodesLimit",
    );
}
