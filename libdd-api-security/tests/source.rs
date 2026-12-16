// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#![allow(clippy::unwrap_used, clippy::expect_used)]

use libdd_api_security::{
    MAX_JSON_INPUT_BYTES, MAX_KEY_LENGTH, MAX_OUTPUT_BYTES, MAX_TOTAL_NODES, ScalarType, Schema,
    SchemaError, SchemaOptions, SchemaSource, SourceKind, extract_schema, extract_schema_from_json,
    extract_schema_from_source,
};
use serde_json::{Value, json};
extern crate alloc;
use alloc::borrow::Cow;
use core::cell::Cell;

struct Source<'a> {
    value: &'a Value,
    reads: &'a Cell<usize>,
}

impl<'a> Source<'a> {
    fn child(&self, value: &'a Value) -> Result<Self, &'static str> {
        self.reads.set(self.reads.get() + 1);
        if value == "poison" {
            return Err("visited poison");
        }
        Ok(Self {
            value,
            reads: self.reads,
        })
    }
}

impl<'a> SchemaSource<'a> for Source<'a> {
    type Error = &'static str;

    fn kind(&self) -> SourceKind {
        match self.value {
            Value::Null => SourceKind::Scalar(ScalarType::Null),
            Value::Bool(_) => SourceKind::Scalar(ScalarType::Boolean),
            Value::String(_) => SourceKind::Scalar(ScalarType::String),
            Value::Number(n) => SourceKind::Scalar(if n.is_i64() || n.is_u64() {
                ScalarType::Integer
            } else {
                ScalarType::Float
            }),
            Value::Array(values) => SourceKind::Array(values.len()),
            Value::Object(fields) => SourceKind::Record(fields.len()),
        }
    }

    fn element(&self, index: usize) -> Result<Self, Self::Error> {
        self.child(&self.value[index])
    }

    fn entry(&self, index: usize) -> Result<(Cow<'a, str>, Option<Self>), Self::Error> {
        let (key, value) = self.value.as_object().unwrap().iter().nth(index).unwrap();
        let child = if key.is_empty() || value == "omitted" {
            None
        } else {
            Some(self.child(value)?)
        };
        Ok((Cow::Borrowed(key), child))
    }
}

fn schema(value: &Value, reads: &Cell<usize>) -> Result<Value, &'static str> {
    extract_schema_from_source(&Source { value, reads }, SchemaOptions::default())
        .map(|schema| serde_json::to_value(schema).unwrap())
}

#[test]
fn matches_parsed_value_extraction_on_every_shared_fixture() {
    let fixtures: Value = serde_json::from_str(include_str!("fixtures/structural.json")).unwrap();
    for fixture in fixtures.as_array().unwrap() {
        let input: Value = serde_json::from_str(fixture["input"].as_str().unwrap()).unwrap();
        assert_eq!(
            schema(&input, &Cell::new(0)).unwrap(),
            serde_json::to_value(extract_schema(&input)).unwrap(),
            "{}",
            fixture["name"],
        );
    }
}

#[test]
fn never_reads_ignored_array_elements() {
    let mut input = vec![json!(true); 10];
    input.extend(vec![json!("poison"); 10_000]);
    let reads = Cell::new(0);
    assert_eq!(
        schema(&json!(input), &reads).unwrap(),
        json!([[[2]], {"len": 10010, "truncated": true}])
    );
    assert_eq!(reads.get(), 10);
}

#[test]
fn never_reads_ignored_record_values() {
    let mut fields = serde_json::Map::new();
    for index in 0..255 {
        fields.insert(format!("field-{index:03}"), json!(true));
    }
    fields.insert("last".into(), json!("poison"));
    let reads = Cell::new(0);
    let actual = schema(&Value::Object(fields), &reads).unwrap();
    assert_eq!(reads.get(), 255);
    assert_eq!(actual[0].as_object().unwrap().len(), 255);
    assert_eq!(actual[1], json!({"truncated":true}));
}

#[test]
fn empty_and_omitted_fields_consume_the_quota() {
    let mut fields = serde_json::Map::new();
    fields.insert(String::new(), json!("poison"));
    for index in 0..254 {
        fields.insert(format!("field-{index:03}"), json!("omitted"));
    }
    fields.insert("last".into(), json!("poison"));
    let reads = Cell::new(0);
    assert_eq!(
        schema(&Value::Object(fields), &reads).unwrap(),
        json!([{}, {"truncated":true}])
    );
    assert_eq!(reads.get(), 0);
}

#[test]
fn never_reads_children_at_depth_limit() {
    let mut input = json!("poison");
    for _ in 0..18 {
        input = json!([input]);
    }
    let reads = Cell::new(0);
    assert!(schema(&input, &reads).is_ok());
    assert_eq!(reads.get(), 17);
}

#[test]
fn preserves_adapter_errors_and_remains_usable() {
    assert_eq!(
        schema(&json!(["poison"]), &Cell::new(0)),
        Err("visited poison")
    );
    assert_eq!(
        schema(&json!({"key":"poison"}), &Cell::new(0)),
        Err("visited poison")
    );
    assert_eq!(schema(&json!(true), &Cell::new(0)).unwrap(), json!([2]));
}

#[test]
fn applies_representation_options_before_deduplication() {
    let input = json!([vec![1; 256], vec![1.5; 500]]);
    let reads = Cell::new(0);
    let schema = extract_schema_from_source(
        &Source {
            value: &input,
            reads: &reads,
        },
        SchemaOptions::new()
            .with_numbers_as_float(true)
            .with_array_length_limit(Some(256)),
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(schema).unwrap(),
        json!([[[[[16]], {"len":256,"truncated":true}]], {"len":2}])
    );
    assert_eq!(reads.get(), 22);
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(512))]
    #[test]
    fn matches_existing_engine(
        values in proptest::collection::vec(proptest::prelude::any::<i64>(), 0..300),
        names in proptest::collection::vec("[a-z]{0,10}", 0..300),
    ) {
        let input = json!({"values":values, "names":names});
        proptest::prop_assert_eq!(schema(&input, &Cell::new(0)).unwrap(),
            serde_json::to_value(extract_schema(&input)).unwrap());
    }
}

#[test]
fn node_budget_stops_exponential_array_dag() {
    struct ArrayDag<'a> {
        remaining_levels: usize,
        calls: &'a Cell<usize>,
    }

    impl<'a> SchemaSource<'a> for ArrayDag<'a> {
        type Error = &'static str;

        fn kind(&self) -> SourceKind {
            if self.remaining_levels == 0 {
                SourceKind::Scalar(ScalarType::Integer)
            } else {
                SourceKind::Array(10)
            }
        }

        fn element(&self, _index: usize) -> Result<Self, Self::Error> {
            self.calls.set(self.calls.get() + 1);
            Ok(Self {
                remaining_levels: self.remaining_levels - 1,
                calls: self.calls,
            })
        }

        fn entry(&self, _index: usize) -> Result<(Cow<'a, str>, Option<Self>), Self::Error> {
            Err("array DAG has no records")
        }
    }

    let calls = Cell::new(0);
    let dag = ArrayDag {
        remaining_levels: 17,
        calls: &calls,
    };
    let schema = extract_schema_from_source(&dag, SchemaOptions::default()).unwrap();
    assert_eq!(calls.get(), MAX_TOTAL_NODES - 1);
    assert!(matches!(
        schema,
        Schema::Array {
            len: 10,
            truncated: true,
            ..
        }
    ));
}

#[test]
fn node_budget_stops_cyclic_record_source() {
    struct CyclicRecord<'a> {
        calls: &'a Cell<usize>,
    }

    impl<'a> SchemaSource<'a> for CyclicRecord<'a> {
        type Error = &'static str;

        fn kind(&self) -> SourceKind {
            SourceKind::Record(2)
        }

        fn element(&self, _index: usize) -> Result<Self, Self::Error> {
            Err("cyclic record has no arrays")
        }

        fn entry(&self, index: usize) -> Result<(Cow<'a, str>, Option<Self>), Self::Error> {
            self.calls.set(self.calls.get() + 1);
            let name = if index == 0 { "left" } else { "right" };
            Ok((Cow::Borrowed(name), Some(Self { calls: self.calls })))
        }
    }

    let calls = Cell::new(0);
    let schema =
        extract_schema_from_source(&CyclicRecord { calls: &calls }, SchemaOptions::default())
            .unwrap();
    assert_eq!(calls.get(), MAX_TOTAL_NODES - 1);
    assert!(matches!(
        schema,
        Schema::Object {
            truncated: true,
            ..
        }
    ));
}

#[test]
fn source_truncates_long_keys_and_deduplicates_first_wins() {
    let prefix = "a".repeat(MAX_KEY_LENGTH - 2);
    let mut fields = serde_json::Map::new();
    fields.insert(format!("{prefix}漢-first"), json!(1));
    fields.insert(format!("{prefix}漢-second"), json!("later"));
    let value = Value::Object(fields);
    let reads = Cell::new(0);
    let schema = extract_schema_from_source(
        &Source {
            value: &value,
            reads: &reads,
        },
        SchemaOptions::default(),
    )
    .unwrap();
    assert!(matches!(
        &schema,
        Schema::Object { fields, truncated: false }
            if fields.len() == 1
                && fields[0].name.as_ref() == prefix.as_str()
                && fields[0].schema == Schema::Scalar(ScalarType::Integer)
    ));
}

#[test]
fn truncated_owned_keys_drop_excess_capacity() {
    struct OwnedHugeKey(usize);

    impl SchemaSource<'static> for OwnedHugeKey {
        type Error = &'static str;

        fn kind(&self) -> SourceKind {
            if self.0 == 0 {
                SourceKind::Scalar(ScalarType::Integer)
            } else {
                SourceKind::Record(1)
            }
        }

        fn element(&self, _index: usize) -> Result<Self, Self::Error> {
            Err("no arrays")
        }

        fn entry(&self, _index: usize) -> Result<(Cow<'static, str>, Option<Self>), Self::Error> {
            Ok((Cow::Owned("a".repeat(self.0)), Some(Self(0))))
        }
    }

    let from_source =
        extract_schema_from_source(&OwnedHugeKey(1024 * 1024), SchemaOptions::default()).unwrap();
    let Schema::Object { fields, .. } = from_source else {
        panic!("expected object schema from source");
    };
    let Cow::Owned(ref key) = fields[0].name else {
        panic!("expected owned key from source");
    };
    assert_eq!(key.len(), MAX_KEY_LENGTH);
    assert!(
        key.capacity() <= MAX_KEY_LENGTH * 2,
        "retained capacity: {}",
        key.capacity()
    );

    let json_input = format!(r#"{{"\n{}":1}}"#, "a".repeat(MAX_JSON_INPUT_BYTES - 16));
    let from_json = extract_schema_from_json(&json_input).unwrap();
    let Schema::Object { fields, .. } = from_json else {
        panic!("expected object schema from json");
    };
    let Cow::Owned(ref key) = fields[0].name else {
        panic!("expected owned key from json");
    };
    assert_eq!(key.len(), MAX_KEY_LENGTH);
    assert!(
        key.capacity() <= MAX_KEY_LENGTH * 2,
        "retained capacity: {}",
        key.capacity()
    );
}

#[test]
fn schema_to_json_enforces_output_byte_limit() {
    struct ControlKeyDag<'a> {
        depth: usize,
        keys: &'a [String],
    }

    impl<'a> SchemaSource<'a> for ControlKeyDag<'a> {
        type Error = &'static str;

        fn kind(&self) -> SourceKind {
            if self.depth == 0 {
                SourceKind::Scalar(ScalarType::Integer)
            } else {
                SourceKind::Record(self.keys.len())
            }
        }

        fn element(&self, _index: usize) -> Result<Self, Self::Error> {
            Err("no arrays")
        }

        fn entry(&self, index: usize) -> Result<(Cow<'a, str>, Option<Self>), Self::Error> {
            Ok((
                Cow::Borrowed(&self.keys[index]),
                Some(Self {
                    depth: self.depth - 1,
                    keys: self.keys,
                }),
            ))
        }
    }

    let input = json!({"id": 42, "active": true});
    assert_eq!(
        extract_schema(&input).to_json().unwrap(),
        r#"[{"active":[2],"id":[4]}]"#
    );

    // 4x4 shared keys of length MAX_KEY_LENGTH with NUL bytes (~24 KiB each when escaped) -> ~384
    // KiB.
    let keys: Vec<String> = (0..4)
        .map(|i| format!("{i}{}", "\0".repeat(MAX_KEY_LENGTH - 1)))
        .collect();
    let dag = ControlKeyDag {
        depth: 2,
        keys: &keys,
    };
    let schema = extract_schema_from_source(&dag, SchemaOptions::default()).unwrap();
    assert!(matches!(
        schema.to_json(),
        Err(SchemaError::OutputTooLarge {
            limit: MAX_OUTPUT_BYTES
        })
    ));
}
