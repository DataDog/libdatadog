// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The generated registry matches `mappings.json`.

use libdd_trace_model::{PROMOTED_CHUNK_TAGS, PROMOTED_SPAN_TAGS};
use libdd_trace_semantics::{
    Concept, Predicate, Provider, ValueType, concept, concepts, content_hash,
    default_peer_tag_keys, version,
};
use serde_json::Value;

fn mappings() -> Value {
    // Invalid JSON gives `null`, which fails the tests below.
    serde_json::from_str(include_str!("../mappings.json")).unwrap_or_default()
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn version_and_hash_come_from_the_json() {
    let json = mappings();
    assert_eq!(version(), json["version"].as_str().expect("version"));
    assert_eq!(
        content_hash(),
        json["metadata"]["content_hash"]
            .as_str()
            .expect("content_hash")
    );
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn every_concept_is_generated_with_its_entries_in_order() {
    let json = mappings();
    let json_concepts = json["concepts"].as_object().expect("concepts");
    assert_eq!(concepts().len(), json_concepts.len());

    for (name, mapping) in json_concepts {
        let c = concept(name).unwrap_or_else(|| panic!("missing concept {name}"));
        assert_eq!(c.name(), name);
        assert!(concepts().contains(&c), "{name}");

        let fallbacks = mapping["fallbacks"].as_array().expect("fallbacks");
        let entries = c.entries();
        assert_eq!(entries.len(), fallbacks.len(), "{name}");
        for (entry, fallback) in entries.iter().zip(fallbacks) {
            assert_eq!(entry.name, fallback["name"], "{name}");
            assert_eq!(entry.version, fallback["version"].as_str(), "{name}");
            let provider = match entry.provider {
                Provider::Datadog => "datadog",
                Provider::Otel => "otel",
                _ => "unknown",
            };
            assert_eq!(provider, fallback["provider"], "{name}");
            let value_type = match entry.value_type {
                ValueType::String => "string",
                ValueType::Int64 => "int64",
                ValueType::Float64 => "float64",
                _ => "unknown",
            };
            assert_eq!(
                value_type,
                fallback["type"].as_str().unwrap_or("string"),
                "{name}"
            );

            let when = fallback["when"].as_array().map_or(&[][..], Vec::as_slice);
            assert_eq!(entry.when.len(), when.len(), "{name}");
            for (condition, raw) in entry.when.iter().zip(when) {
                assert_eq!(condition.attribute, raw["attribute"], "{name}");
                // `eq` implies presence, so `eq` with `present: true` is `Equals` too.
                let (present, eq) = (raw["present"].as_bool(), raw["eq"].as_str());
                match condition.predicate {
                    Predicate::Equals(value) => {
                        assert_eq!(Some(value), eq, "{name}");
                        assert_ne!(present, Some(false), "{name}");
                    }
                    Predicate::Present => assert_eq!((present, eq), (Some(true), None), "{name}"),
                    Predicate::Absent => assert_eq!((present, eq), (Some(false), None), "{name}"),
                    _ => panic!("{name}: unknown predicate {:?}", condition.predicate),
                }
            }
        }
    }
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn concept_by_name() {
    assert_eq!(concept("http.method"), Some(Concept::HTTP_METHOD));
    assert_eq!(concept("_dd.top_level"), Some(Concept::DD_TOP_LEVEL));
    assert_eq!(
        concept("peer.aws.s3.bucket"),
        Some(Concept::PEER_AWS_S3_BUCKET)
    );
    // Fallback names are not concepts.
    assert_eq!(concept("http.request.method"), None);
    assert_eq!(concept(""), None);
}

// `Concept` is opaque, so outside the crate a `match` on its constants needs a `_` arm.
const fn kind(concept: Concept) -> &'static str {
    match concept {
        Concept::HTTP_METHOD => "http",
        Concept::DD_TOP_LEVEL => "dd",
        _ => "other",
    }
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn match_on_concept_constants() {
    const HTTP_METHOD_KIND: &str = kind(Concept::HTTP_METHOD);
    assert_eq!(HTTP_METHOD_KIND, "http");
    assert_eq!(kind(Concept::DD_TOP_LEVEL), "dd");
    for &c in concepts() {
        if c != Concept::HTTP_METHOD && c != Concept::DD_TOP_LEVEL {
            assert_eq!(kind(c), "other", "{}", c.name());
        }
    }
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn concept_debug_shows_the_canonical_name() {
    assert_eq!(
        format!("{:?}", Concept::HTTP_METHOD),
        r#"Concept("http.method")"#
    );
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn http_method_prefers_otel_name() {
    let names: Vec<_> = Concept::HTTP_METHOD
        .entries()
        .iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(names, ["http.request.method", "http.method"]);
}

/// Callers read promoted tags with their trait-model getters (e.g. `Span::span_kind`), not with
/// lookups, so a registry update that gives one of them another name would be silently missed.
#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn promoted_tags_have_no_other_names() {
    for tag in PROMOTED_SPAN_TAGS.into_iter().chain(PROMOTED_CHUNK_TAGS) {
        let action = format!(
            "promoted tag `{tag}` gained registry fallbacks (or is referenced elsewhere); callers \
             read it with its trait-model getter and would miss them. Decide how to handle it \
             before merging this registry update."
        );
        let promoted = concept(tag).unwrap_or_else(|| {
            panic!(
                "promoted tag `{tag}` is no longer a registry concept; callers read it with its \
                 trait-model getter. Decide how to handle it before merging this registry update."
            )
        });
        let names: Vec<_> = promoted.entries().iter().map(|e| e.name).collect();
        assert_eq!(names, [tag], "{action} Its entries are {names:?}.");
        assert!(
            promoted.entries().iter().all(|e| e.when.is_empty()),
            "promoted tag `{tag}` gained registry conditions; callers read it with its \
             trait-model getter, which ignores them. Decide how to handle it before merging this \
             registry update."
        );

        for &other in concepts() {
            for entry in other.entries() {
                assert!(
                    other == promoted || entry.name != tag,
                    "{action} Concept `{}` has an entry named `{tag}`.",
                    other.name()
                );
                assert!(
                    entry.when.iter().all(|c| c.attribute != tag),
                    "{action} Entry `{}` of concept `{}` has a condition on `{tag}`.",
                    entry.name,
                    other.name()
                );
            }
        }
    }
}

#[test]
fn default_peer_tag_keys_are_the_peer_concept_entries() {
    let keys = default_peer_tag_keys();
    assert!(
        keys.windows(2).all(|w| w[0] < w[1]),
        "default_peer_tag_keys() must be strictly sorted and deduplicated"
    );

    let mut expected: Vec<&str> = concepts()
        .iter()
        .filter(|c| c.name() == "_dd.base_service" || c.name().starts_with("peer."))
        .flat_map(|c| c.entries().iter().map(|e| e.name))
        .collect();
    expected.sort_unstable();
    expected.dedup();
    assert_eq!(keys, expected.as_slice());
}

struct MarkerSpan<'a> {
    present: Option<(&'a str, f64)>,
    queried: core::cell::RefCell<Vec<String>>,
}

impl<'a> MarkerSpan<'a> {
    const fn empty() -> Self {
        Self {
            present: None,
            queried: core::cell::RefCell::new(Vec::new()),
        }
    }

    const fn with(key: &'a str, value: f64) -> Self {
        Self {
            present: Some((key, value)),
            queried: core::cell::RefCell::new(Vec::new()),
        }
    }

    fn queried_keys(&self) -> Vec<String> {
        self.queried.borrow().clone()
    }
}

impl libdd_trace_model::Attributes for MarkerSpan<'_> {
    type Text = String;
    type Bytes = Vec<u8>;
    type Values = libdd_trace_model::StringData;

    fn attribute_str(&self, _key: &str) -> Option<&str> {
        None
    }

    fn attribute_f64(&self, key: &str) -> Option<f64> {
        self.queried.borrow_mut().push(key.to_owned());
        self.present.and_then(|(k, v)| (k == key).then_some(v))
    }

    fn attribute(&self, key: &str) -> Option<libdd_trace_model::AttributeRef<'_, Self::Values>> {
        self.attribute_f64(key)
            .map(libdd_trace_model::AttributeRef::Float)
    }
}

#[allow(clippy::unnecessary_literal_bound)]
impl libdd_trace_model::SpanEvent for MarkerSpan<'_> {
    fn name(&self) -> &str {
        ""
    }
    fn time_unix_nano(&self) -> u64 {
        0
    }
}

#[allow(clippy::unnecessary_literal_bound)]
impl libdd_trace_model::SpanLink for MarkerSpan<'_> {
    fn trace_id(&self) -> u128 {
        0
    }
    fn span_id(&self) -> u64 {
        0
    }
    fn tracestate(&self) -> &str {
        ""
    }
    fn flags(&self) -> u32 {
        0
    }
}

#[allow(clippy::unnecessary_literal_bound)]
impl libdd_trace_model::Span for MarkerSpan<'_> {
    type SpanEvent = Self;
    type SpanLink = Self;

    fn service(&self) -> &str {
        ""
    }
    fn resource(&self) -> &str {
        ""
    }
    fn name(&self) -> &str {
        ""
    }
    fn typ(&self) -> &str {
        ""
    }
    fn span_id(&self) -> u64 {
        1
    }
    fn parent_id(&self) -> u64 {
        0
    }
    fn start(&self) -> i64 {
        0
    }
    fn duration(&self) -> i64 {
        0
    }
    fn is_error(&self) -> bool {
        false
    }
    fn span_kind(&self) -> Option<&str> {
        None
    }
    fn env(&self) -> Option<&str> {
        None
    }
    fn version(&self) -> Option<&str> {
        None
    }
    fn component(&self) -> Option<&str> {
        None
    }
    fn span_events(&self) -> impl Iterator<Item = &Self::SpanEvent> {
        core::iter::empty()
    }
    fn span_links(&self) -> impl Iterator<Item = &Self::SpanLink> {
        core::iter::empty()
    }
}

/// `libdd_trace_model::Span` keeps hardcoded eligibility defaults because `libdd-trace-model`
/// cannot depend on `libdd-trace-semantics`. Assert that the keys queried by those defaults match
/// the registry concepts in both directions (no added or removed aliases, no conditions, numeric
/// types only) so a registry update cannot silently drift.
#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn eligibility_defaults_cover_registry_keys() {
    use libdd_trace_model::Span;

    type EligibilityCheck = fn(&MarkerSpan<'static>) -> bool;
    let cases: &[(Concept, f64, EligibilityCheck, &str)] = &[
        (
            Concept::DD_TOP_LEVEL,
            1.0,
            MarkerSpan::has_top_level,
            "Span::has_top_level",
        ),
        (
            Concept::DD_MEASURED,
            1.0,
            MarkerSpan::is_measured,
            "Span::is_measured",
        ),
        (
            Concept::DD_PARTIAL_VERSION,
            0.0,
            MarkerSpan::is_partial_snapshot,
            "Span::is_partial_snapshot",
        ),
    ];

    for &(concept, value, check, method) in cases {
        let mut expected: Vec<&str> = Vec::new();
        for entry in concept.entries() {
            assert!(
                entry.when.is_empty(),
                "`{}` entry `{}` gained conditions; update `{method}`",
                concept.name(),
                entry.name
            );
            assert!(
                matches!(entry.value_type, ValueType::Int64 | ValueType::Float64),
                "`{}` entry `{}` is no longer numeric; update `{method}`",
                concept.name(),
                entry.name
            );
            assert!(
                check(&MarkerSpan::with(entry.name, value)),
                "`{method}` does not recognize registry key `{}`",
                entry.name
            );
            expected.push(entry.name);
        }

        // Calling on an empty span visits every fallback key without short-circuiting, catching
        // keys that were removed from the registry but still hardcoded in `libdd-trace-model`.
        let empty = MarkerSpan::empty();
        assert!(!check(&empty));
        let queried = empty.queried_keys();
        let queried_refs: Vec<&str> = queried.iter().map(String::as_str).collect();
        assert_eq!(
            queried_refs,
            expected,
            "`{method}` keys drifted from registry concept `{}`",
            concept.name()
        );
    }
}
