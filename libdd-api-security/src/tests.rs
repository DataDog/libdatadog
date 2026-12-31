// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use super::{
    Field, MAX_ARRAY_NODES, MAX_CONTAINER_DEPTH, MAX_RECORD_NODES, ScalarType, Schema, SchemaError,
    SchemaOptions, SchemaSeed, extract_schema_from_json, insert_variant,
};
use alloc::borrow::Cow;
use serde::de::value::{
    BorrowedBytesDeserializer, CharDeserializer, Error as ValueError, F32Deserializer,
    I128Deserializer, MapDeserializer, SeqDeserializer, U128Deserializer,
};
use serde::de::{self, DeserializeSeed, MapAccess, Visitor};
use serde::{Deserializer, forward_to_deserialize_any};
use serde_json::{Map, Value, json};

fn extract_schema(input: &Value) -> Schema<'_> {
    super::extract_schema(input, SchemaOptions::new()).expect("serde_json::Value deserialization")
}

fn record_entries(count: usize) -> Map<String, Value> {
    let mut entries = Map::new();
    for index in 0..count {
        entries.insert(format!("key_{index:03}"), json!(index));
    }
    entries
}

fn record_fields(count: usize) -> Vec<Field<'static>> {
    let mut fields = Vec::new();
    for index in 0..count {
        fields.push(Field {
            name: format!("key_{index:03}").into(),
            schema: Schema::Scalar(ScalarType::Integer),
        });
    }
    fields
}

fn nest_arrays(mut input: Value, count: usize) -> Value {
    for _ in 0..count {
        input = Value::Array(vec![input]);
    }
    input
}

fn nest_array_schemas(mut schema: Schema<'_>, count: usize) -> Schema<'_> {
    for _ in 0..count {
        schema = array_schema(vec![schema], 1);
    }
    schema
}

fn nest_objects(mut input: Value, count: usize) -> Value {
    for _ in 0..count {
        let mut fields = Map::new();
        fields.insert(String::from("child"), input);
        input = Value::Object(fields);
    }
    input
}

fn nest_object_schemas(mut schema: Schema<'_>, count: usize) -> Schema<'_> {
    for _ in 0..count {
        schema = object_schema(vec![Field {
            name: String::from("child").into(),
            schema,
        }]);
    }
    schema
}

const fn array_schema(variants: Vec<Schema<'_>>, len: usize) -> Schema<'_> {
    Schema::Array {
        variants,
        len,
        truncated: false,
    }
}

const fn object_schema(fields: Vec<Field<'_>>) -> Schema<'_> {
    Schema::Object {
        fields,
        truncated: false,
    }
}

#[test]
fn scalar_type_codes_match_schema_format() {
    assert_eq!(ScalarType::Unknown.code(), 0);
    assert_eq!(ScalarType::Null.code(), 1);
    assert_eq!(ScalarType::Boolean.code(), 2);
    assert_eq!(ScalarType::Integer.code(), 4);
    assert_eq!(ScalarType::String.code(), 8);
    assert_eq!(ScalarType::Float.code(), 16);
}

#[test]
fn reading_the_code_keeps_the_scalar_available() {
    let kind = ScalarType::String;

    let first = kind.code();
    let second = kind.code();

    assert_eq!(first, second);
}

#[test]
fn extracts_null_as_a_scalar() {
    assert!(matches!(
        extract_schema(&json!(null)),
        Schema::Scalar(ScalarType::Null)
    ));
}

#[test]
fn boolean_values_have_the_same_schema() {
    for input in [json!(true), json!(false)] {
        assert!(matches!(
            extract_schema(&input),
            Schema::Scalar(ScalarType::Boolean)
        ));
    }
}

#[test]
fn signed_and_unsigned_integers_have_the_integer_schema() {
    for input in [
        json!(i64::MIN),
        json!(-1),
        json!(0),
        json!(i64::MAX),
        json!(u64::MAX),
    ] {
        assert!(
            matches!(extract_schema(&input), Schema::Scalar(ScalarType::Integer)),
            "input: {input}"
        );
    }
}

#[test]
fn floating_point_representation_is_preserved() {
    for input in [json!(0.0), json!(1.0), json!(1.5), json!(-2.5)] {
        assert!(
            matches!(extract_schema(&input), Schema::Scalar(ScalarType::Float)),
            "input: {input}"
        );
    }
}

#[test]
fn string_contents_do_not_change_the_schema() {
    for text in ["", "alice@example.com", "{\"id\":42}", "é🦀"] {
        assert!(matches!(
            extract_schema(&json!(text)),
            Schema::Scalar(ScalarType::String)
        ));
    }
}

#[test]
fn extracts_an_empty_array() {
    assert_eq!(extract_schema(&json!([])), array_schema(vec![], 0));
}

#[test]
fn extracts_an_empty_object() {
    assert_eq!(extract_schema(&json!({})), object_schema(vec![]));
}

#[test]
fn object_fields_keep_names_and_scalar_types() {
    let input = json!({
        "active": true,
        "email": "alice@example.com",
        "nickname": null
    });
    let expected = object_schema(vec![
        Field {
            name: String::from("active").into(),
            schema: Schema::Scalar(ScalarType::Boolean),
        },
        Field {
            name: String::from("email").into(),
            schema: Schema::Scalar(ScalarType::String),
        },
        Field {
            name: String::from("nickname").into(),
            schema: Schema::Scalar(ScalarType::Null),
        },
    ]);
    assert_eq!(extract_schema(&input), expected);
}

#[test]
fn extracts_nested_objects() {
    let input = json!({"user": {"contact": {"email": "alice@example.com"}}});
    let expected = object_schema(vec![Field {
        name: String::from("user").into(),
        schema: object_schema(vec![Field {
            name: String::from("contact").into(),
            schema: object_schema(vec![Field {
                name: String::from("email").into(),
                schema: Schema::Scalar(ScalarType::String),
            }]),
        }]),
    }]);
    assert_eq!(extract_schema(&input), expected);
}

#[test]
fn empty_keys_are_skipped_before_extracting_children() {
    let input = json!({"": [], " ": true, "café": 1});
    let expected = object_schema(vec![
        Field {
            name: String::from(" ").into(),
            schema: Schema::Scalar(ScalarType::Boolean),
        },
        Field {
            name: String::from("café").into(),
            schema: Schema::Scalar(ScalarType::Integer),
        },
    ]);
    assert_eq!(extract_schema(&input), expected);
}

#[test]
fn integer_and_float_array_variants_remain_distinct() {
    assert_eq!(
        extract_schema(&json!([1, 1.0, 2, 2.0])),
        array_schema(
            vec![
                Schema::Scalar(ScalarType::Integer),
                Schema::Scalar(ScalarType::Float),
            ],
            4
        )
    );
}

#[test]
fn objects_can_contain_arrays() {
    let input = json!({
        "empty": [],
        "user": {"items": [{"id": 1}, {"id": 2}]}
    });
    let expected = object_schema(vec![
        Field {
            name: String::from("empty").into(),
            schema: array_schema(vec![], 0),
        },
        Field {
            name: String::from("user").into(),
            schema: object_schema(vec![Field {
                name: String::from("items").into(),
                schema: array_schema(
                    vec![object_schema(vec![Field {
                        name: String::from("id").into(),
                        schema: Schema::Scalar(ScalarType::Integer),
                    }])],
                    2,
                ),
            }]),
        },
    ]);
    assert_eq!(extract_schema(&input), expected);
}

#[test]
fn array_values_with_the_same_type_share_one_variant() {
    assert_eq!(
        extract_schema(&json!(["alice", "bob", "alice"])),
        array_schema(vec![Schema::Scalar(ScalarType::String)], 3)
    );
}

#[test]
fn mixed_array_variants_are_deduplicated_and_ordered() {
    let input = json!(["alice", 42, true, "bob", false, 7]);
    let expected = array_schema(
        vec![
            Schema::Scalar(ScalarType::Boolean),
            Schema::Scalar(ScalarType::Integer),
            Schema::Scalar(ScalarType::String),
        ],
        6,
    );
    assert_eq!(extract_schema(&input), expected);
}

#[test]
fn objects_with_the_same_structure_share_one_array_variant() {
    let input = json!([
        {"active": true, "id": 1},
        {"id": 2, "active": false}
    ]);
    let expected = array_schema(
        vec![object_schema(vec![
            Field {
                name: String::from("active").into(),
                schema: Schema::Scalar(ScalarType::Boolean),
            },
            Field {
                name: String::from("id").into(),
                schema: Schema::Scalar(ScalarType::Integer),
            },
        ])],
        2,
    );
    assert_eq!(extract_schema(&input), expected);
}

#[test]
fn different_object_fields_and_types_keep_distinct_array_variants() {
    let input = json!([{"id": 1}, {"id": "text"}, {"name": "alice"}]);
    let expected = array_schema(
        vec![
            object_schema(vec![Field {
                name: String::from("id").into(),
                schema: Schema::Scalar(ScalarType::Integer),
            }]),
            object_schema(vec![Field {
                name: String::from("id").into(),
                schema: Schema::Scalar(ScalarType::String),
            }]),
            object_schema(vec![Field {
                name: String::from("name").into(),
                schema: Schema::Scalar(ScalarType::String),
            }]),
        ],
        3,
    );
    assert_eq!(extract_schema(&input), expected);
}

#[test]
fn nested_array_variants_ignore_element_order() {
    let input = json!([[1, "alice"], ["bob", 2]]);
    let expected = array_schema(
        vec![array_schema(
            vec![
                Schema::Scalar(ScalarType::Integer),
                Schema::Scalar(ScalarType::String),
            ],
            2,
        )],
        2,
    );
    assert_eq!(extract_schema(&input), expected);
}

#[test]
fn array_size_boundary_preserves_original_length() {
    for (len, truncated) in [(0, false), (9, false), (10, false), (11, true)] {
        let input = Value::Array(vec![json!(1); len]);
        let variants = if len == 0 {
            vec![]
        } else {
            vec![Schema::Scalar(ScalarType::Integer)]
        };
        assert_eq!(
            extract_schema(&input),
            Schema::Array {
                variants,
                len,
                truncated,
            }
        );
    }
}

#[test]
fn array_selection_happens_before_deduplication() {
    let mut values = vec![json!(1); 10];
    values.push(json!("excluded tail"));
    assert_eq!(
        extract_schema(&Value::Array(values)),
        Schema::Array {
            variants: vec![Schema::Scalar(ScalarType::Integer)],
            len: 11,
            truncated: true,
        }
    );
}

#[test]
fn array_selection_includes_the_last_allowed_element() {
    let mut values = vec![json!(1); 9];
    values.push(json!("included"));
    assert_eq!(
        extract_schema(&Value::Array(values)),
        array_schema(
            vec![
                Schema::Scalar(ScalarType::Integer),
                Schema::Scalar(ScalarType::String),
            ],
            10,
        )
    );
}

#[test]
fn object_size_boundary_preserves_selected_entries() {
    for (count, selected, truncated) in [(254, 254, false), (255, 255, false), (256, 255, true)] {
        let input = Value::Object(record_entries(count));
        assert_eq!(
            extract_schema(&input),
            Schema::Object {
                fields: record_fields(selected),
                truncated,
            }
        );
    }
}

#[test]
fn empty_keys_consume_the_object_selection_quota() {
    let mut entries = Map::new();
    entries.insert(String::new(), json!([]));
    for (name, value) in record_entries(255) {
        entries.insert(name, value);
    }
    assert_eq!(
        extract_schema(&Value::Object(entries)),
        Schema::Object {
            fields: record_fields(254),
            truncated: true,
        }
    );
}

#[test]
fn depth_limit_keeps_the_scalar_at_level_eighteen() {
    let input = nest_arrays(json!(true), 17);
    let expected = nest_array_schemas(Schema::Scalar(ScalarType::Boolean), 17);
    assert_eq!(extract_schema(&input), expected);
}

#[test]
fn depth_limit_stops_array_descent_without_size_truncation() {
    for depth in [18, 64] {
        let input = nest_arrays(json!(true), depth);
        let expected = nest_array_schemas(array_schema(vec![], 1), 17);
        assert_eq!(extract_schema(&input), expected);
    }
}

#[test]
fn depth_limit_stops_object_descent_without_size_truncation() {
    for depth in [18, 64] {
        let input = nest_objects(json!(true), depth);
        let expected = nest_object_schemas(object_schema(vec![]), 17);
        assert_eq!(extract_schema(&input), expected);
    }
}

#[test]
fn size_metadata_survives_depth_exhaustion() {
    let array = nest_arrays(Value::Array(vec![json!(true); 11]), 17);
    let expected_array = nest_array_schemas(
        Schema::Array {
            variants: vec![],
            len: 11,
            truncated: true,
        },
        17,
    );
    assert_eq!(extract_schema(&array), expected_array);

    let object = nest_arrays(Value::Object(record_entries(256)), 17);
    let expected_object = nest_array_schemas(
        Schema::Object {
            fields: vec![],
            truncated: true,
        },
        17,
    );
    assert_eq!(extract_schema(&object), expected_object);
}

#[test]
fn nested_array_lengths_prevent_incorrect_deduplication() {
    let input = json!([[1], [2, 3], [4]]);
    let expected = array_schema(
        vec![
            array_schema(vec![Schema::Scalar(ScalarType::Integer)], 1),
            array_schema(vec![Schema::Scalar(ScalarType::Integer)], 2),
        ],
        3,
    );
    assert_eq!(extract_schema(&input), expected);
}

#[test]
fn object_truncation_metadata_prevents_incorrect_deduplication() {
    let input = Value::Array(vec![
        Value::Object(record_entries(255)),
        Value::Object(record_entries(256)),
    ]);
    let expected = array_schema(
        vec![
            Schema::Object {
                fields: record_fields(255),
                truncated: false,
            },
            Schema::Object {
                fields: record_fields(255),
                truncated: true,
            },
        ],
        2,
    );
    assert_eq!(extract_schema(&input), expected);
}

#[test]
fn json_text_produces_the_expected_schema() {
    let input = r#"{"active":true,"items":[1,2]}"#;
    let expected = object_schema(vec![
        Field {
            name: String::from("active").into(),
            schema: Schema::Scalar(ScalarType::Boolean),
        },
        Field {
            name: String::from("items").into(),
            schema: array_schema(vec![Schema::Scalar(ScalarType::Integer)], 2),
        },
    ]);
    let result = extract_schema_from_json(input, SchemaOptions::new());
    assert!(
        matches!(&result, Ok(schema) if schema == &expected),
        "result: {result:?}"
    );
}

#[test]
fn extract_schema_from_json_applies_options() {
    let options = SchemaOptions::new()
        .with_numbers_as_float(true)
        .with_array_length_limit(Some(2));
    let result = extract_schema_from_json("[1, 2.5, 3]", options);
    assert!(
        matches!(
            &result,
            Ok(schema) if schema == &array_schema(vec![Schema::Scalar(ScalarType::Float)], 2)
        ),
        "result: {result:?}"
    );
}

#[test]
fn json_null_is_a_successful_schema() {
    assert!(matches!(
        extract_schema_from_json("null", SchemaOptions::new()),
        Ok(Schema::Scalar(ScalarType::Null))
    ));
}

#[test]
fn malformed_json_preserves_the_error_location() {
    let result = extract_schema_from_json("{\n  \"id\": }\n", SchemaOptions::new());
    assert!(
        matches!(
            &result,
            Err(SchemaError::InvalidJson(error))
                if error.is_syntax() && error.line() == 2 && error.column() == 9
        ),
        "result: {result:?}"
    );
}

#[test]
fn json_text_rejects_trailing_data() {
    for input in ["true false", r#"{"id":1}{"id":2}"#, "[] trailing"] {
        assert!(
            extract_schema_from_json(input, SchemaOptions::new()).is_err(),
            "input: {input}"
        );
    }
}

#[test]
fn malformed_json_beyond_the_array_selection_limit_is_rejected() {
    let input = "[0,0,0,0,0,0,0,0,0,0,invalid]";
    assert!(extract_schema_from_json(input, SchemaOptions::new()).is_err());
}

#[test]
fn scalar_wire_schemas_use_numeric_type_codes() {
    for (kind, expected) in [
        (ScalarType::Unknown, "[0]"),
        (ScalarType::Null, "[1]"),
        (ScalarType::Boolean, "[2]"),
        (ScalarType::Integer, "[4]"),
        (ScalarType::String, "[8]"),
        (ScalarType::Float, "[16]"),
    ] {
        let encoded = serde_json::to_string(&[kind]);
        assert!(
            matches!(&encoded, Ok(json) if json.as_str() == expected),
            "encoded: {encoded:?}"
        );
    }
}

#[test]
fn incremental_array_dedup_matches_sort_and_dedup() {
    let inputs = [
        Schema::Scalar(ScalarType::Float),
        Schema::Scalar(ScalarType::String),
        Schema::Scalar(ScalarType::Integer),
        Schema::Scalar(ScalarType::Float),
        Schema::Scalar(ScalarType::Boolean),
        Schema::Scalar(ScalarType::Null),
        Schema::Scalar(ScalarType::Integer),
        Schema::Scalar(ScalarType::Unknown),
    ];
    let mut incremental = Vec::new();
    for item in inputs.iter().cloned() {
        insert_variant(&mut incremental, item);
    }
    let mut reference = inputs.to_vec();
    reference.sort_unstable();
    reference.dedup();
    assert_eq!(incremental, reference);
}

#[test]
fn large_payload_truncates_to_exact_limit_bounds() {
    let mut large_array = Vec::with_capacity(1_000);
    for i in 0..MAX_ARRAY_NODES {
        large_array.push(json!(i));
    }
    // Tail elements past MAX_ARRAY_NODES use different types to ensure none leak into variants.
    for i in MAX_ARRAY_NODES..1_000 {
        large_array.push(if i % 2 == 0 {
            json!("tail_string")
        } else {
            json!({"tail_nested": true})
        });
    }

    let mut entries = Map::new();
    entries.insert(String::from("a_large_array"), Value::Array(large_array));
    entries.insert(
        String::from("b_deep"),
        nest_objects(json!("deep_leaf"), MAX_CONTAINER_DEPTH + 12),
    );
    for index in 0..998 {
        entries.insert(format!("c_{index:04}"), json!(index));
    }
    assert_eq!(entries.len(), 1_000);

    let input = Value::Object(entries);
    let schema = extract_schema(&input);

    let mut expected_fields = Vec::with_capacity(MAX_RECORD_NODES);
    expected_fields.push(Field {
        name: Cow::Borrowed("a_large_array"),
        schema: Schema::Array {
            variants: vec![Schema::Scalar(ScalarType::Integer)],
            len: 1_000,
            truncated: true,
        },
    });
    expected_fields.push(Field {
        name: Cow::Borrowed("b_deep"),
        schema: nest_object_schemas(object_schema(vec![]), MAX_CONTAINER_DEPTH - 2),
    });
    for index in 0..(MAX_RECORD_NODES - 2) {
        expected_fields.push(Field {
            name: Cow::Owned(format!("c_{index:04}")),
            schema: Schema::Scalar(ScalarType::Integer),
        });
    }
    let expected = Schema::Object {
        fields: expected_fields,
        truncated: true,
    };

    assert_eq!(schema, expected);
    let encoded = schema.to_json();
    assert!(encoded.is_ok(), "to_json failed: {encoded:?}");
    if let Ok(json) = encoded {
        assert!(json.contains("\"len\":1000"));
        assert!(json.contains("\"truncated\":true"));
        assert!(json.contains("\"c_0252\""));
        assert!(!json.contains("\"c_0253\""));
        assert!(!json.contains("tail_nested"));
    }
}

#[test]
fn streaming_json_deserializer_borrows_unescaped_keys_and_keeps_first_duplicate() {
    let raw = r#"{"plain":1,"plain":"second","esc\nkey":true}"#;
    let mut de = serde_json::Deserializer::from_str(raw);
    let schema = super::extract_schema(&mut de, SchemaOptions::new()).expect("valid JSON");
    de.end().expect("no trailing input");

    let Schema::Object { fields, truncated } = schema else {
        panic!("expected object schema, got {schema:?}");
    };
    assert!(!truncated);
    assert_eq!(fields.len(), 2);
    assert!(matches!(&fields[0].name, Cow::Owned(name) if name == "esc\nkey"));
    assert_eq!(fields[0].schema, Schema::Scalar(ScalarType::Boolean));
    assert!(matches!(&fields[1].name, Cow::Borrowed("plain")));
    assert_eq!(fields[1].schema, Schema::Scalar(ScalarType::Integer));
}

#[test]
fn options_normalize_numbers_and_cap_reported_array_length() {
    let raw = "[1, 2.5, 3, 4, 5, 6, 7, 8, 9, 10, 11]";
    let options = SchemaOptions::new()
        .with_numbers_as_float(true)
        .with_array_length_limit(Some(8));
    let mut de = serde_json::Deserializer::from_str(raw);
    let schema = super::extract_schema(&mut de, options).expect("valid JSON");
    assert_eq!(
        schema,
        Schema::Array {
            variants: vec![Schema::Scalar(ScalarType::Float)],
            len: 8,
            truncated: true,
        }
    );
}

#[test]
fn format_agnostic_serde_deserializers_map_all_visitor_types() {
    let opts = SchemaOptions::new();

    assert_eq!(
        super::extract_schema(I128Deserializer::<ValueError>::new(-42), opts).unwrap(),
        Schema::Scalar(ScalarType::Integer)
    );
    assert_eq!(
        super::extract_schema(U128Deserializer::<ValueError>::new(42), opts).unwrap(),
        Schema::Scalar(ScalarType::Integer)
    );
    assert_eq!(
        super::extract_schema(
            I128Deserializer::<ValueError>::new(42),
            opts.with_numbers_as_float(true),
        )
        .unwrap(),
        Schema::Scalar(ScalarType::Float)
    );
    assert_eq!(
        super::extract_schema(F32Deserializer::<ValueError>::new(1.5), opts).unwrap(),
        Schema::Scalar(ScalarType::Float)
    );
    assert_eq!(
        super::extract_schema(CharDeserializer::<ValueError>::new('x'), opts).unwrap(),
        Schema::Scalar(ScalarType::String)
    );
    assert_eq!(
        super::extract_schema(
            BorrowedBytesDeserializer::<ValueError>::new(b"\x00\xff"),
            opts,
        )
        .unwrap(),
        Schema::Scalar(ScalarType::String)
    );

    let seq = SeqDeserializer::<_, ValueError>::new([1_i32, 2, 3].into_iter());
    assert_eq!(
        super::extract_schema(seq, opts).unwrap(),
        array_schema(vec![Schema::Scalar(ScalarType::Integer)], 3)
    );

    let map = MapDeserializer::<_, ValueError>::new([("b", 1_i32), ("a", 2)].into_iter());
    assert_eq!(
        super::extract_schema(map, opts).unwrap(),
        object_schema(vec![
            Field {
                name: Cow::Borrowed("a"),
                schema: Schema::Scalar(ScalarType::Integer),
            },
            Field {
                name: Cow::Borrowed("b"),
                schema: Schema::Scalar(ScalarType::Integer),
            },
        ])
    );

    // Non-JSON map key matching serde_json's private number token stays a normal field by default.
    let sentinel_map = MapDeserializer::<_, ValueError>::new(
        [("$serde_json::private::Number", "123")].into_iter(),
    );
    assert_eq!(
        super::extract_schema(sentinel_map, opts).unwrap(),
        object_schema(vec![Field {
            name: Cow::Borrowed("$serde_json::private::Number"),
            schema: Schema::Scalar(ScalarType::String),
        }])
    );
}

struct WrapperDeserializer<T>(Option<T>);

impl<'de, T: Deserializer<'de, Error = ValueError>> Deserializer<'de> for WrapperDeserializer<T> {
    type Error = ValueError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self.0 {
            Some(inner) => visitor.visit_some(NewtypeDeserializer(inner)),
            None => visitor.visit_none(),
        }
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map struct enum identifier ignored_any
    }
}

struct NewtypeDeserializer<T>(T);

impl<'de, T: Deserializer<'de, Error = ValueError>> Deserializer<'de> for NewtypeDeserializer<T> {
    type Error = ValueError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        visitor.visit_newtype_struct(self.0)
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map struct enum identifier ignored_any
    }
}

#[test]
fn option_and_newtype_deserializers_unwrap_transparently() {
    let opts = SchemaOptions::new();
    assert_eq!(
        super::extract_schema(
            WrapperDeserializer::<I128Deserializer<ValueError>>(None),
            opts
        )
        .unwrap(),
        Schema::Scalar(ScalarType::Null)
    );
    assert_eq!(
        super::extract_schema(WrapperDeserializer(Some(I128Deserializer::new(7))), opts).unwrap(),
        Schema::Scalar(ScalarType::Integer)
    );
}

// Simulates serde_json's arbitrary_precision NumberDeserializer, which forwards
// deserialize_newtype_struct on its single map key directly to visit_str(TOKEN).
struct ArbitraryPrecisionNumber<'a>(&'a str);

impl<'de> Deserializer<'de> for ArbitraryPrecisionNumber<'de> {
    type Error = ValueError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        visitor.visit_map(ArbitraryPrecisionMap {
            number: Some(self.0),
        })
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map struct enum identifier ignored_any
    }
}

struct ArbitraryPrecisionMap<'a> {
    number: Option<&'a str>,
}

impl<'de> MapAccess<'de> for ArbitraryPrecisionMap<'de> {
    type Error = ValueError;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Self::Error> {
        if self.number.is_some() {
            seed.deserialize(TokenKeyDeserializer).map(Some)
        } else {
            Ok(None)
        }
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> Result<V::Value, Self::Error> {
        let number = self
            .number
            .take()
            .ok_or_else(|| de::Error::custom("missing number"))?;
        seed.deserialize(de::value::BorrowedStrDeserializer::new(number))
    }
}

struct TokenKeyDeserializer;

impl<'de> Deserializer<'de> for TokenKeyDeserializer {
    type Error = ValueError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        visitor.visit_borrowed_str("$serde_json::private::Number")
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map struct enum identifier ignored_any
    }
}

#[test]
fn arbitrary_precision_mode_distinguishes_json_numbers_from_real_keys() {
    let seed = SchemaSeed::new(SchemaOptions::new()).with_serde_json_arbitrary_precision(true);

    // Real JSON object whose key happens to be the sentinel name remains an Object.
    let raw = r#"{"$serde_json::private::Number":"not a number"}"#;
    let mut de = serde_json::Deserializer::from_str(raw);
    assert_eq!(
        seed.deserialize(&mut de).unwrap(),
        object_schema(vec![Field {
            name: Cow::Borrowed("$serde_json::private::Number"),
            schema: Schema::Scalar(ScalarType::String),
        }])
    );

    // Simulated serde_json arbitrary_precision numbers classify accurately.
    assert_eq!(
        seed.deserialize(ArbitraryPrecisionNumber("42")).unwrap(),
        Schema::Scalar(ScalarType::Integer)
    );
    assert_eq!(
        seed.deserialize(ArbitraryPrecisionNumber("1.5")).unwrap(),
        Schema::Scalar(ScalarType::Float)
    );
    assert_eq!(
        seed.deserialize(ArbitraryPrecisionNumber("1e400")).unwrap(),
        Schema::Scalar(ScalarType::Float)
    );

    let float_seed = SchemaSeed::new(SchemaOptions::new().with_numbers_as_float(true))
        .with_serde_json_arbitrary_precision(true);
    assert_eq!(
        float_seed
            .deserialize(ArbitraryPrecisionNumber("42"))
            .unwrap(),
        Schema::Scalar(ScalarType::Float)
    );
}

#[test]
fn sorted_and_unsorted_record_inputs_produce_identical_schemas() {
    let sorted = r#"{"a":1,"b":true,"c":"x"}"#;
    let reversed = r#"{"c":"x","b":true,"a":1}"#;
    let with_dup = r#"{"a":1,"b":true,"a":"ignored","c":"x"}"#;
    let s1 = extract_schema_from_json(sorted, SchemaOptions::new());
    let s2 = extract_schema_from_json(reversed, SchemaOptions::new());
    let s3 = extract_schema_from_json(with_dup, SchemaOptions::new());
    assert!(matches!((&s1, &s2, &s3), (Ok(a), Ok(b), Ok(c)) if a == b && b == c));
}

#[test]
fn literal_arbitrary_precision_token_key_stays_an_object() {
    let input = r#"{"$serde_json::private::Number":"1.5"}"#;
    let result = extract_schema_from_json(input, SchemaOptions::new());
    assert!(
        matches!(
            &result,
            Ok(Schema::Object { fields, truncated: false })
                if fields.len() == 1
                    && fields[0].name == "$serde_json::private::Number"
                    && fields[0].schema == Schema::Scalar(ScalarType::String)
        ),
        "result: {result:?}"
    );

    let deep = format!("{}{input}{}", "[".repeat(17), "]".repeat(17));
    assert_eq!(
        extract_schema_from_json(&deep, SchemaOptions::new()).ok(),
        Some(nest_array_schemas(object_schema(vec![]), 17))
    );
}
