// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! In-memory implementations of the [`libdd_trace_model`] traits, for the tests and fuzz targets
//! of the V1 normalizer.

use libdd_trace_model::{
    AttributeRef, AttributeValue, Attributes, AttributesMut, Span, SpanMut, StringData,
};
use std::cell::Cell;
use std::collections::HashMap;

pub(crate) type Value = AttributeValue<StringData>;

#[derive(Clone, Debug, Default)]
pub(crate) struct TestLink {
    pub(crate) attrs: HashMap<String, Value>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct TestSpan {
    pub(crate) service: String,
    pub(crate) name: String,
    pub(crate) resource: String,
    pub(crate) typ: String,
    pub(crate) span_id: u64,
    pub(crate) parent_id: u64,
    pub(crate) start: i64,
    pub(crate) duration: i64,
    pub(crate) env: Option<String>,
    pub(crate) component: Option<String>,
    pub(crate) attrs: HashMap<String, Value>,
    pub(crate) links: Vec<TestLink>,
}

#[cfg(test)]
#[derive(Clone, Debug, Default)]
pub(crate) struct TestChunk {
    pub(crate) trace_id: u128,
    pub(crate) spans: Vec<TestSpan>,
    pub(crate) attrs: HashMap<String, Value>,
}

/// Whether `a` and `b` are equal, comparing floats by their bits so that a NaN equals itself.
fn value_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Float(a), Value::Float(b)) => a.to_bits() == b.to_bits(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| value_eq(a, b))
        }
        (Value::KeyValueList(a), Value::KeyValueList(b)) => attrs_eq(a, b),
        _ => a == b,
    }
}

/// Whether `a` and `b` are equal, comparing floats by their bits so that a NaN equals itself.
pub(crate) fn attrs_eq(a: &HashMap<String, Value>, b: &HashMap<String, Value>) -> bool {
    a.len() == b.len()
        && a.iter()
            .all(|(k, v)| b.get(k).is_some_and(|w| value_eq(v, w)))
}

// The `PartialEq` impls of the test types are written by hand rather than derived so that NaN
// floats compare equal: the derived impls would compare the attributes with the `PartialEq` of
// `AttributeValue`, where `NaN != NaN`, and a span holding a NaN would not equal itself. The
// attributes are compared with [`attrs_eq`] instead.
impl PartialEq for TestLink {
    fn eq(&self, other: &Self) -> bool {
        attrs_eq(&self.attrs, &other.attrs)
    }
}

impl PartialEq for TestSpan {
    fn eq(&self, other: &Self) -> bool {
        self.service == other.service
            && self.name == other.name
            && self.resource == other.resource
            && self.typ == other.typ
            && self.span_id == other.span_id
            && self.parent_id == other.parent_id
            && self.start == other.start
            && self.duration == other.duration
            && self.env == other.env
            && self.component == other.component
            && attrs_eq(&self.attrs, &other.attrs)
            && self.links == other.links
    }
}

#[cfg(test)]
impl PartialEq for TestChunk {
    fn eq(&self, other: &Self) -> bool {
        self.trace_id == other.trace_id
            && self.spans == other.spans
            && attrs_eq(&self.attrs, &other.attrs)
    }
}

thread_local! {
    static ATTRIBUTE_MUT_CALLS: Cell<usize> = const { Cell::new(0) };
}

/// The number of `AttributesMut::attribute_mut` calls on the test types, on this thread.
#[cfg(test)]
pub(crate) fn attribute_mut_calls() -> usize {
    ATTRIBUTE_MUT_CALLS.with(Cell::get)
}

macro_rules! impl_attributes {
    ($($ty:ty),*) => {$(
        impl Attributes for $ty {
            type Text = String;
            type Bytes = Vec<u8>;
            type Values = StringData;
            fn attribute_str(&self, key: &str) -> Option<&str> {
                self.attrs.get(key).and_then(Value::as_str)
            }
            fn attribute_f64(&self, key: &str) -> Option<f64> {
                self.attrs.get(key).and_then(Value::as_f64)
            }
            fn has_attribute(&self, key: &str) -> bool {
                self.attrs.contains_key(key)
            }
            fn attribute(&self, key: &str) -> Option<AttributeRef<'_, StringData>> {
                self.attrs.get(key).map(Into::into)
            }
        }
        impl AttributesMut for $ty {
            fn retain_attributes(&mut self, mut f: impl FnMut(&str, &mut Value) -> bool) {
                self.attrs.retain(|k, v| f(k, v));
            }
            fn attribute_mut(&mut self, key: &str) -> Option<&mut Value> {
                ATTRIBUTE_MUT_CALLS.with(|n| n.set(n.get() + 1));
                self.attrs.get_mut(key)
            }
            fn set_attribute(&mut self, key: String, value: Value) {
                self.attrs.insert(key, value);
            }
            fn remove_attribute(&mut self, key: &str) -> Option<Value> {
                self.attrs.remove(key)
            }
        }
    )*};
}
impl_attributes!(TestLink, TestSpan);
#[cfg(test)]
impl_attributes!(TestChunk);

impl libdd_trace_model::SpanEvent for TestLink {
    fn name(&self) -> &str {
        ""
    }
    fn time_unix_nano(&self) -> u64 {
        0
    }
}

impl libdd_trace_model::SpanLink for TestLink {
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

impl Span for TestSpan {
    type SpanEvent = TestLink;
    type SpanLink = TestLink;
    fn service(&self) -> &str {
        &self.service
    }
    fn resource(&self) -> &str {
        &self.resource
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn typ(&self) -> &str {
        &self.typ
    }
    fn span_id(&self) -> u64 {
        self.span_id
    }
    fn parent_id(&self) -> u64 {
        self.parent_id
    }
    fn start(&self) -> i64 {
        self.start
    }
    fn duration(&self) -> i64 {
        self.duration
    }
    fn is_error(&self) -> bool {
        false
    }
    fn span_kind(&self) -> Option<&str> {
        None
    }
    fn env(&self) -> Option<&str> {
        self.env.as_deref()
    }
    fn version(&self) -> Option<&str> {
        None
    }
    fn component(&self) -> Option<&str> {
        self.component.as_deref()
    }
    fn span_events(&self) -> impl Iterator<Item = &TestLink> {
        std::iter::empty()
    }
    fn span_links(&self) -> impl Iterator<Item = &TestLink> {
        self.links.iter()
    }
}

impl SpanMut for TestSpan {
    fn set_service(&mut self, value: String) {
        self.service = value;
    }
    fn set_resource(&mut self, value: String) {
        self.resource = value;
    }
    fn set_name(&mut self, value: String) {
        self.name = value;
    }
    fn set_type(&mut self, value: String) {
        self.typ = value;
    }
    fn set_parent_id(&mut self, value: u64) {
        self.parent_id = value;
    }
    fn set_start(&mut self, value: i64) {
        self.start = value;
    }
    fn set_duration(&mut self, value: i64) {
        self.duration = value;
    }
    fn set_error(&mut self, _: bool) {}
    fn set_span_kind(&mut self, _: &str) {}
    fn set_env(&mut self, value: String) {
        self.env = Some(value);
    }
    fn set_version(&mut self, _: String) {}
    fn set_component(&mut self, value: String) {
        self.component = (!value.is_empty()).then_some(value);
    }
    fn span_events_mut(&mut self) -> impl Iterator<Item = &mut TestLink> {
        std::iter::empty()
    }
    fn span_links_mut(&mut self) -> impl Iterator<Item = &mut TestLink> {
        self.links.iter_mut()
    }
}

#[cfg(test)]
impl libdd_trace_model::TraceChunk for TestChunk {
    type Span = TestSpan;
    fn trace_id(&self) -> u128 {
        self.trace_id
    }
    fn origin(&self) -> &str {
        ""
    }
    fn spans(&self) -> impl Iterator<Item = &TestSpan> {
        self.spans.iter()
    }
    fn priority(&self) -> Option<i32> {
        None
    }
    fn sampling_mechanism(&self) -> Option<u32> {
        None
    }
    fn dropped_trace(&self) -> bool {
        false
    }
}

#[cfg(test)]
impl libdd_trace_model::TraceChunkMut for TestChunk {
    fn set_origin(&mut self, _: String) {}
    fn set_priority(&mut self, _: i32) {}
    fn set_sampling_mechanism(&mut self, _: u32) {}
    fn set_dropped_trace(&mut self, _: bool) {}
    fn spans_mut(&mut self) -> impl Iterator<Item = &mut TestSpan> {
        self.spans.iter_mut()
    }
    fn retain_spans(&mut self, f: impl FnMut(&mut TestSpan) -> bool) {
        self.spans.retain_mut(f);
    }
}

/// A span that is already normalized, with the fields and attributes that `normalizer_v1` reads.
// Used by the benchmarks and `tests/no_alloc.rs`, which include this file with `#[path]`.
#[allow(dead_code)]
pub(crate) fn normalized_span() -> TestSpan {
    let string = |s: &str| Value::String(s.to_owned());
    TestSpan {
        service: "django".to_owned(),
        name: "django.controller".to_owned(),
        resource: "GET /some/raclette".to_owned(),
        typ: "http".to_owned(),
        span_id: 1388,
        parent_id: 1111,
        start: 1_448_466_874_000_000_000,
        duration: 10_000_000,
        env: Some("prod".to_owned()),
        component: Some("django".to_owned()),
        attrs: HashMap::from([
            ("peer.service".to_owned(), string("postgres")),
            ("_dd.base_service".to_owned(), string("django-app")),
            ("http.status_code".to_owned(), string("200")),
            ("user".to_owned(), string("leo")),
            ("cheese_weight".to_owned(), Value::Float(100000.0)),
        ]),
        links: vec![TestLink {
            attrs: HashMap::from([("link.name".to_owned(), string("next_request"))]),
        }],
    }
}
