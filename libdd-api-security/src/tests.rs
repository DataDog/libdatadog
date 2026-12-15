// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use super::{
    Field, MAX_KEY_LENGTH, ScalarType, Schema, extract_schema, extract_schema_from_json,
    insert_variant, truncate_key,
};
use alloc::borrow::Cow;
use serde_json::{Map, Value, json};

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
    let result = extract_schema_from_json(input);
    assert!(
        matches!(&result, Ok(schema) if schema == &expected),
        "result: {result:?}"
    );
}

#[test]
fn json_null_is_a_successful_schema() {
    assert!(matches!(
        extract_schema_from_json("null"),
        Ok(Schema::Scalar(ScalarType::Null))
    ));
}

#[test]
fn malformed_json_preserves_the_error_location() {
    let result = extract_schema_from_json("{\n  \"id\": }\n");
    assert!(
        matches!(
            &result,
            Err(error) if error.is_syntax() && error.line() == 2 && error.column() == 9
        ),
        "result: {result:?}"
    );
}

#[test]
fn json_text_rejects_trailing_data() {
    for input in ["true false", r#"{"id":1}{"id":2}"#, "[] trailing"] {
        assert!(extract_schema_from_json(input).is_err(), "input: {input}");
    }
}

#[test]
fn malformed_json_beyond_the_array_selection_limit_is_rejected() {
    let input = "[0,0,0,0,0,0,0,0,0,0,invalid]";
    assert!(extract_schema_from_json(input).is_err());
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
fn serialized_len_within_matches_serde_json_output() {
    let cases = [
        Schema::Scalar(ScalarType::Unknown),
        Schema::Scalar(ScalarType::Float),
        array_schema(vec![], 0),
        Schema::Array {
            variants: vec![
                Schema::Scalar(ScalarType::Boolean),
                Schema::Scalar(ScalarType::Float),
            ],
            len: 123_456,
            truncated: true,
        },
        object_schema(vec![]),
        Schema::Object {
            fields: vec![
                Field {
                    name: Cow::Borrowed("quote\"slash\\\x08\t\n\x0c\r\x00\x1f\x7fé漢字😀"),
                    schema: array_schema(vec![Schema::Scalar(ScalarType::String)], 10),
                },
                Field {
                    name: Cow::Borrowed("plain"),
                    schema: Schema::Scalar(ScalarType::Integer),
                },
            ],
            truncated: true,
        },
    ];

    for schema in &cases {
        let encoded = serde_json::to_string(schema);
        assert!(encoded.is_ok(), "serialization failed: {encoded:?}");
        if let Ok(encoded) = encoded {
            let exact = encoded.len();
            assert_eq!(schema.serialized_len_within(exact), Some(exact));
            assert_eq!(schema.serialized_len_within(exact - 1), None);
        }
    }
}

#[test]
fn truncate_key_respects_utf8_boundaries_and_preserves_cow() {
    let exact = "a".repeat(MAX_KEY_LENGTH);
    let borrowed = truncate_key(Cow::Borrowed(&exact));
    assert!(matches!(borrowed, Cow::Borrowed(s) if s.len() == MAX_KEY_LENGTH));

    let over_ascii = "a".repeat(MAX_KEY_LENGTH + 50);
    let borrowed_over = truncate_key(Cow::Borrowed(&over_ascii));
    assert!(matches!(borrowed_over, Cow::Borrowed(s) if s.len() == MAX_KEY_LENGTH));

    let owned_over = truncate_key(Cow::Owned(over_ascii));
    assert!(matches!(owned_over, Cow::Owned(ref s) if s.len() == MAX_KEY_LENGTH));

    for (prefix_len, ch, expected_len) in [
        (MAX_KEY_LENGTH - 1, 'é', MAX_KEY_LENGTH - 1),
        (MAX_KEY_LENGTH - 2, '漢', MAX_KEY_LENGTH - 2),
        (MAX_KEY_LENGTH - 3, '😀', MAX_KEY_LENGTH - 3),
        (MAX_KEY_LENGTH - 4, '😀', MAX_KEY_LENGTH),
    ] {
        let mut key = "x".repeat(prefix_len);
        key.push(ch);
        key.push('z');
        let truncated_b = truncate_key(Cow::Borrowed(&key));
        assert!(matches!(truncated_b, Cow::Borrowed(s) if s.len() == expected_len));
        let truncated_o = truncate_key(Cow::Owned(key));
        assert!(matches!(truncated_o, Cow::Owned(ref s) if s.len() == expected_len));
    }
}

#[test]
fn json_keys_borrow_unescaped_and_own_escaped_even_when_truncated() {
    let long_plain = "p".repeat(MAX_KEY_LENGTH + 32);
    let long_escaped = format!("\\n{}", "e".repeat(MAX_KEY_LENGTH + 32));
    let input = format!(r#"{{"{long_plain}":1,"{long_escaped}":2}}"#);
    let result = extract_schema_from_json(&input);
    assert!(
        matches!(
            &result,
            Ok(Schema::Object { fields, truncated: false })
                if fields.len() == 2
                    && matches!(&fields[0].name, Cow::Owned(s) if s.len() == MAX_KEY_LENGTH && s.starts_with('\n'))
                    && matches!(&fields[1].name, Cow::Borrowed(s) if s.len() == MAX_KEY_LENGTH)
        ),
        "result: {result:?}"
    );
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
fn sorted_and_unsorted_record_inputs_produce_identical_schemas() {
    let sorted = r#"{"a":1,"b":true,"c":"x"}"#;
    let reversed = r#"{"c":"x","b":true,"a":1}"#;
    let with_dup = r#"{"a":1,"b":true,"a":"ignored","c":"x"}"#;
    let s1 = extract_schema_from_json(sorted);
    let s2 = extract_schema_from_json(reversed);
    let s3 = extract_schema_from_json(with_dup);
    assert!(matches!((&s1, &s2, &s3), (Ok(a), Ok(b), Ok(c)) if a == b && b == c));
}

#[test]
fn literal_arbitrary_precision_token_key_stays_an_object() {
    let input = r#"{"$serde_json::private::Number":"1.5"}"#;
    let result = extract_schema_from_json(input);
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
        extract_schema_from_json(&deep).ok(),
        Some(nest_array_schemas(object_schema(vec![]), 17))
    );
}
