// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The validation `build.rs` applies to `mappings.json`.

#[path = "../codegen/mod.rs"]
#[allow(dead_code)]
mod codegen;

use codegen::{Error, Predicate, constant_name, parse, variant_name};

fn registry(concepts: &str) -> String {
    format!(r#"{{"version":"v1","metadata":{{"content_hash":"h"}},"concepts":{{{concepts}}}}}"#)
}

const HTTP_METHOD: &str = r#""http.method":{"canonical":"http.method","fallbacks":[{"name":"http.method","provider":"otel","type":"string"}]}"#;

fn rejected(json: &str) -> String {
    match parse(json) {
        Ok(_) => "accepted".to_owned(),
        Err(Error::Invalid(msg)) => msg,
        Err(Error::Json(e)) => e.to_string(),
    }
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn accepts_the_embedded_file() {
    let registry = parse(include_str!("../mappings.json")).expect("valid");
    assert!(!registry.concepts.is_empty());
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn accepts_a_minimal_registry() {
    let registry = parse(&registry(HTTP_METHOD)).expect("valid");
    assert_eq!(registry.version, "v1");
    assert_eq!(registry.content_hash, "h");
    assert_eq!(registry.concepts[0].variant, "HttpMethod");
    assert_eq!(registry.concepts[0].constant, "HTTP_METHOD");
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn missing_type_is_a_string() {
    let json = registry(r#""a":{"canonical":"a","fallbacks":[{"name":"a","provider":"datadog"}]}"#);
    let registry = parse(&json).expect("valid");
    assert_eq!(
        registry.concepts[0].entries[0].value_type,
        codegen::ValueType::String
    );
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn conditions_become_predicates() {
    let json = registry(
        r#""a":{"canonical":"a","fallbacks":[{"name":"a","provider":"otel","when":[
            {"attribute":"p","present":true},
            {"attribute":"q","present":false},
            {"attribute":"r","eq":"x"},
            {"attribute":"s","eq":"y","present":true}
        ]}]}"#,
    );
    let registry = parse(&json).expect("valid");
    let predicates: Vec<_> = registry.concepts[0].entries[0]
        .when
        .iter()
        .map(|c| (c.attribute.as_str(), &c.predicate))
        .collect();
    assert_eq!(
        predicates,
        [
            ("p", &Predicate::Present),
            ("q", &Predicate::Absent),
            ("r", &Predicate::Equals("x".to_owned())),
            // `eq` implies presence.
            ("s", &Predicate::Equals("y".to_owned())),
        ]
    );
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn unknown_top_level_and_metadata_fields_are_allowed() {
    let json = format!(
        r#"{{"version":"v1","extra":1,"metadata":{{"content_hash":"h","timestamp":"t"}},"concepts":{{{HTTP_METHOD}}}}}"#
    );
    parse(&json).expect("valid");
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn rejects_invalid_registries() {
    let cases = [
        (
            r#"{"metadata":{"content_hash":"h"},"concepts":{}}"#.to_owned(),
            "missing field `version`",
        ),
        (
            r#"{"version":"","metadata":{"content_hash":"h"},"concepts":{"a":{"canonical":"a","fallbacks":[{"name":"a","provider":"otel"}]}}}"#.to_owned(),
            "`version` is empty",
        ),
        (
            r#"{"version":"v1","metadata":{},"concepts":{}}"#.to_owned(),
            "missing field `content_hash`",
        ),
        (
            r#"{"version":"v1","metadata":{"content_hash":" "},"concepts":{}}"#.to_owned(),
            "`metadata.content_hash` is empty",
        ),
        (registry(""), "there are no concepts"),
        (
            registry(&format!("{HTTP_METHOD},{HTTP_METHOD}")),
            "duplicate concept `http.method`",
        ),
        (
            registry(r#""a":{"canonical":"b","fallbacks":[{"name":"a","provider":"otel"}]}"#),
            "concept `a` has canonical name `b`",
        ),
        (
            registry(r#""a":{"canonical":"a","fallbacks":[]}"#),
            "concept `a` has no fallbacks",
        ),
        (
            registry(r#""a":{"canonical":"a","fallbacks":[{"name":"a","provider":"otel"}],"x":1}"#),
            "unknown field `x`",
        ),
        (
            registry(r#""a":{"canonical":"a","fallbacks":[{"name":"","provider":"otel"}]}"#),
            "has a fallback with no name",
        ),
        (
            registry(r#""a":{"canonical":"a","fallbacks":[{"name":"a","provider":"aws"}]}"#),
            "unknown variant `aws`",
        ),
        (
            registry(r#""a":{"canonical":"a","fallbacks":[{"name":"a","provider":"otel","type":"bool"}]}"#),
            "unknown variant `bool`",
        ),
        (
            registry(r#""a":{"canonical":"a","fallbacks":[{"name":"a","provider":"otel","version":""}]}"#),
            "has an empty version",
        ),
        (
            registry(r#""a":{"canonical":"a","fallbacks":[{"name":"a","provider":"otel","priority":1}]}"#),
            "unknown field `priority`",
        ),
        (
            registry(r#""a":{"canonical":"a","fallbacks":[{"name":"a","provider":"otel","when":[{"attribute":"b"}]}]}"#),
            "with neither `eq` nor `present`",
        ),
        (
            registry(r#""a":{"canonical":"a","fallbacks":[{"name":"a","provider":"otel","when":[{"attribute":"","eq":"x"}]}]}"#),
            "has a condition with no attribute",
        ),
        (
            registry(r#""a":{"canonical":"a","fallbacks":[{"name":"a","provider":"otel","when":[{"attribute":"b","neq":"x"}]}]}"#),
            "unknown field `neq`",
        ),
        (
            registry(r#""a":{"canonical":"a","fallbacks":[{"name":"a","provider":"otel","when":[{"attribute":"b","eq":""}]}]}"#),
            "with an empty `eq`",
        ),
        (
            registry(r#""a":{"canonical":"a","fallbacks":[{"name":"a","provider":"otel","when":[{"attribute":"b","eq":"x","present":false}]}]}"#),
            "with both `eq` and `present: false`",
        ),
        (
            registry(r#""self":{"canonical":"self","fallbacks":[{"name":"a","provider":"otel"}]}"#),
            "does not give a valid Rust name",
        ),
        (
            registry(r#""a.b":{"canonical":"a.b","fallbacks":[{"name":"a","provider":"otel"}]},"a_b":{"canonical":"a_b","fallbacks":[{"name":"a","provider":"otel"}]}"#),
            "concepts `a.b` and `a_b` both map to the Rust name `AB`",
        ),
        (
            registry(r#""x.ab":{"canonical":"x.ab","fallbacks":[{"name":"a","provider":"otel"}]},"x.aB":{"canonical":"x.aB","fallbacks":[{"name":"a","provider":"otel"}]}"#),
            "concepts `x.ab` and `x.aB` both map to the Rust name `X_AB`",
        ),
    ];
    for (json, want) in cases {
        let msg = rejected(&json);
        assert!(msg.contains(want), "{json}: got `{msg}`, want `{want}`");
    }
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn variant_names() {
    for (concept, want) in [
        ("http.method", "HttpMethod"),
        ("_dd.top_level", "DdTopLevel"),
        ("peer.aws.s3.bucket", "PeerAwsS3Bucket"),
        ("_sampling_priority_v1", "SamplingPriorityV1"),
        ("k8s.pod.uid", "K8sPodUid"),
        ("a-b", "AB"),
    ] {
        assert_eq!(variant_name(concept).expect("valid"), want);
    }
    for concept in ["", "1a", "_.", "a b", "a/b", "é", "self", "_self"] {
        assert!(variant_name(concept).is_err(), "{concept}");
    }
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn constant_names() {
    for (concept, want) in [
        ("http.method", "HTTP_METHOD"),
        ("_dd.top_level", "DD_TOP_LEVEL"),
        ("peer.aws.s3.bucket", "PEER_AWS_S3_BUCKET"),
        ("_sampling_priority_v1", "SAMPLING_PRIORITY_V1"),
        ("k8s.pod.uid", "K8S_POD_UID"),
        ("a-b", "A_B"),
    ] {
        assert_eq!(constant_name(concept), want);
    }
}

#[test]
fn generates_default_peer_tag_keys() {
    let json = registry(
        r#"
        "http.method":{"canonical":"http.method","fallbacks":[{"name":"http.method","provider":"otel"}]},
        "peer.b":{"canonical":"peer.b","fallbacks":[
            {"name":"z.tag","provider":"otel","when":[{"attribute":"cond","eq":"v"}]},
            {"name":"shared.tag","provider":"datadog"}
        ]},
        "peer.a":{"canonical":"peer.a","fallbacks":[
            {"name":"shared.tag","provider":"otel"},
            {"name":"a.tag","provider":"datadog"}
        ]},
        "_dd.base_service":{"canonical":"_dd.base_service","fallbacks":[
            {"name":"_dd.base_service","provider":"datadog"}
        ]}
    "#,
    );
    let generated = parse(&json).expect("valid").generate();
    assert!(
        generated.contains(
            r#"static DEFAULT_PEER_TAG_KEYS : [& str ; 4] = ["_dd.base_service" , "a.tag" , "shared.tag" , "z.tag"] ;"#
        ),
        "unexpected generated code:\n{generated}"
    );
}

#[test]
fn generates_empty_default_peer_tag_keys() {
    let generated = parse(&registry(HTTP_METHOD)).expect("valid").generate();
    assert!(
        generated.contains("static DEFAULT_PEER_TAG_KEYS : [& str ; 0] = [] ;"),
        "unexpected generated code:\n{generated}"
    );

    let empty = codegen::Registry {
        version: "v1".to_owned(),
        content_hash: "h".to_owned(),
        concepts: Vec::new(),
    };
    let generated_empty = empty.generate();
    assert!(
        generated_empty.contains("static DEFAULT_PEER_TAG_KEYS : [& str ; 0] = [] ;"),
        "unexpected generated code:\n{generated_empty}"
    );
}

#[test]
fn generates_an_opaque_concept() {
    let generated = parse(&registry(HTTP_METHOD)).expect("valid").generate();
    for want in [
        "pub struct Concept (ConceptId) ;",
        "# [non_exhaustive] # [derive (Clone , Copy , Debug , PartialEq , Eq , Hash)] enum ConceptId { HttpMethod , }",
        "pub const HTTP_METHOD : Self = Self (ConceptId :: HttpMethod) ;",
    ] {
        assert!(
            generated.contains(want),
            "missing `{want}` in generated code:\n{generated}"
        );
    }
}
