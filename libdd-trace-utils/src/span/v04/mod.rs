// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::span::{BytesData, SliceData, SpanKeyParseError, TraceData};
use crate::tracer_payload::TraceChunks;
use libdd_trace_model::{AttributeRef, Attributes, SPAN_LINK_FLAGS_SET_SENTINEL, f64_to_exact_i64};
use serde::Serialize;
use serde::ser::SerializeStruct;
use std::borrow::Borrow;
use std::collections::HashMap;
use std::str::FromStr;

pub use super::vec_map::VecMap;

/// Wire names of the v0.4 span map keys, as raw bytes so decoders can match on them without
/// first validating them as UTF-8.
pub(crate) mod raw_keys {
    pub(crate) const SERVICE: &[u8] = b"service";
    pub(crate) const NAME: &[u8] = b"name";
    pub(crate) const RESOURCE: &[u8] = b"resource";
    pub(crate) const TRACE_ID: &[u8] = b"trace_id";
    pub(crate) const SPAN_ID: &[u8] = b"span_id";
    pub(crate) const PARENT_ID: &[u8] = b"parent_id";
    pub(crate) const START: &[u8] = b"start";
    pub(crate) const DURATION: &[u8] = b"duration";
    pub(crate) const ERROR: &[u8] = b"error";
    pub(crate) const META: &[u8] = b"meta";
    pub(crate) const METRICS: &[u8] = b"metrics";
    pub(crate) const TYPE: &[u8] = b"type";
    pub(crate) const META_STRUCT: &[u8] = b"meta_struct";
    pub(crate) const SPAN_LINKS: &[u8] = b"span_links";
    pub(crate) const SPAN_EVENTS: &[u8] = b"span_events";
}

#[derive(Debug, PartialEq)]
pub enum SpanKey {
    Service,
    Name,
    Resource,
    TraceId,
    SpanId,
    ParentId,
    Start,
    Duration,
    Error,
    Meta,
    Metrics,
    Type,
    MetaStruct,
    SpanLinks,
    SpanEvents,
}

impl FromStr for SpanKey {
    type Err = SpanKeyParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.as_bytes() {
            raw_keys::SERVICE => Ok(SpanKey::Service),
            raw_keys::NAME => Ok(SpanKey::Name),
            raw_keys::RESOURCE => Ok(SpanKey::Resource),
            raw_keys::TRACE_ID => Ok(SpanKey::TraceId),
            raw_keys::SPAN_ID => Ok(SpanKey::SpanId),
            raw_keys::PARENT_ID => Ok(SpanKey::ParentId),
            raw_keys::START => Ok(SpanKey::Start),
            raw_keys::DURATION => Ok(SpanKey::Duration),
            raw_keys::ERROR => Ok(SpanKey::Error),
            raw_keys::META => Ok(SpanKey::Meta),
            raw_keys::METRICS => Ok(SpanKey::Metrics),
            raw_keys::TYPE => Ok(SpanKey::Type),
            raw_keys::META_STRUCT => Ok(SpanKey::MetaStruct),
            raw_keys::SPAN_LINKS => Ok(SpanKey::SpanLinks),
            raw_keys::SPAN_EVENTS => Ok(SpanKey::SpanEvents),
            _ => Err(SpanKeyParseError::new(format!("Invalid span key: {s}"))),
        }
    }
}

/// Checks if the `value` represents an empty string. Used to skip serializing empty strings
/// with serde.
fn is_empty_str<T: Borrow<str>>(value: &T) -> bool {
    value.borrow().is_empty()
}

/// The generic representation of a V04 span.
///
/// `T` is the type used to represent strings in the span, it can be either owned (e.g. BytesString)
/// or borrowed (e.g. &str). To define a generic function taking any `Span<T>` you can use the
/// [`TraceData`] trait:
/// ```
/// use libdd_trace_utils::span::{TraceData, v04::Span};
/// fn foo<T: TraceData>(span: Span<T>) {
///     let _ = span.meta.get("foo");
/// }
/// ```
#[derive(Debug, Default, Serialize)]
#[cfg_attr(any(test, feature = "test-utils"), derive(PartialEq))]
pub struct Span<T: TraceData> {
    pub service: T::Text,
    pub name: T::Text,
    pub resource: T::Text,
    #[serde(skip_serializing_if = "is_empty_str")]
    pub r#type: T::Text,
    #[serde(serialize_with = "serialize_lower_64_bits")]
    pub trace_id: u128,
    pub span_id: u64,
    #[serde(skip_serializing_if = "is_default")]
    pub parent_id: u64,
    pub start: i64,
    pub duration: i64,
    #[serde(skip_serializing_if = "is_default")]
    pub error: i32,
    #[serde(skip_serializing_if = "VecMap::is_empty")]
    pub meta: VecMap<T::Text, T::Text>,
    #[serde(skip_serializing_if = "VecMap::is_empty")]
    pub metrics: VecMap<T::Text, f64>,
    #[serde(skip_serializing_if = "VecMap::is_empty")]
    pub meta_struct: VecMap<T::Text, T::Bytes>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub span_links: Vec<SpanLink<T>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub span_events: Vec<SpanEvent<T>>,
}

impl<T: TraceData> Clone for Span<T>
where
    T::Text: Clone,
    T::Bytes: Clone,
{
    fn clone(&self) -> Self {
        Span {
            service: self.service.clone(),
            name: self.name.clone(),
            resource: self.resource.clone(),
            r#type: self.r#type.clone(),
            trace_id: self.trace_id,
            span_id: self.span_id,
            parent_id: self.parent_id,
            start: self.start,
            duration: self.duration,
            error: self.error,
            meta: self.meta.clone(),
            metrics: self.metrics.clone(),
            meta_struct: self.meta_struct.clone(),
            span_links: self.span_links.clone(),
            span_events: self.span_events.clone(),
        }
    }
}

fn serialize_lower_64_bits<S>(v: &u128, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_u64(*v as u64)
}

/// v04 spans keep strings and numbers in the separate `meta` and `metrics` maps, which the typed
/// reads look up directly. A key present in both maps stays reachable through both.
impl<T: TraceData> Attributes for Span<T> {
    type Text = T::Text;
    type Bytes = T::Bytes;
    type Values = T;

    fn attribute_str(&self, key: &str) -> Option<&str> {
        self.meta.get(key).map(Borrow::borrow)
    }

    fn attribute_f64(&self, key: &str) -> Option<f64> {
        self.metrics.get(key).copied()
    }

    /// A `meta` string first, then a `metrics` float, as the typed getters read them.
    fn attribute(&self, key: &str) -> Option<AttributeRef<'_, T>> {
        if let Some(s) = self.meta.get(key) {
            return Some(AttributeRef::String(s.borrow()));
        }
        self.metrics.get(key).copied().map(AttributeRef::Float)
    }
}

impl<T: TraceData> libdd_trace_model::Span for Span<T> {
    type SpanEvent = SpanEvent<T>;
    type SpanLink = SpanLink<T>;

    fn service(&self) -> &str {
        self.service.borrow()
    }

    fn resource(&self) -> &str {
        self.resource.borrow()
    }

    fn name(&self) -> &str {
        self.name.borrow()
    }

    fn typ(&self) -> &str {
        self.r#type.borrow()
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
        self.error != 0
    }

    // v04 has no dedicated fields for these; they are regular `meta` tags.
    fn span_kind(&self) -> Option<&str> {
        self.meta.get("span.kind").map(Borrow::borrow)
    }

    fn env(&self) -> Option<&str> {
        self.meta.get("env").map(Borrow::borrow)
    }

    fn version(&self) -> Option<&str> {
        self.meta.get("version").map(Borrow::borrow)
    }

    fn component(&self) -> Option<&str> {
        self.meta.get("component").map(Borrow::borrow)
    }

    fn span_events(&self) -> impl Iterator<Item = &Self::SpanEvent> {
        self.span_events.iter()
    }

    fn span_links(&self) -> impl Iterator<Item = &Self::SpanLink> {
        self.span_links.iter()
    }
}

/// v04 span links only carry string attributes.
impl<T: TraceData> Attributes for SpanLink<T> {
    type Text = T::Text;
    type Bytes = T::Bytes;
    type Values = T;

    fn attribute_str(&self, key: &str) -> Option<&str> {
        self.attributes.get(key).map(Borrow::borrow)
    }

    fn attribute_f64(&self, _key: &str) -> Option<f64> {
        None
    }

    fn attribute(&self, key: &str) -> Option<AttributeRef<'_, T>> {
        self.attributes
            .get(key)
            .map(|s| AttributeRef::String(s.borrow()))
    }
}

impl<T: TraceData> libdd_trace_model::SpanLink for SpanLink<T> {
    fn trace_id(&self) -> u128 {
        (u128::from(self.trace_id_high) << 64) | u128::from(self.trace_id)
    }

    fn span_id(&self) -> u64 {
        self.span_id
    }

    fn tracestate(&self) -> &str {
        self.tracestate.borrow()
    }

    fn flags(&self) -> u32 {
        self.flags & !SPAN_LINK_FLAGS_SET_SENTINEL
    }
}

/// Typed reads only see single values; array attributes read as missing, also through
/// [`Attributes::attribute`].
impl<T: TraceData> Attributes for SpanEvent<T> {
    type Text = T::Text;
    type Bytes = T::Bytes;
    type Values = T;

    fn attribute_str(&self, key: &str) -> Option<&str> {
        match self.attributes.get(key)? {
            AttributeAnyValue::SingleValue(AttributeArrayValue::String(s)) => Some(s.borrow()),
            _ => None,
        }
    }

    fn attribute_f64(&self, key: &str) -> Option<f64> {
        match self.attributes.get(key)? {
            AttributeAnyValue::SingleValue(AttributeArrayValue::Double(f)) => Some(*f),
            // Lossy above 2^53, which is acceptable for the metric-like values read as floats.
            #[allow(clippy::cast_precision_loss)]
            AttributeAnyValue::SingleValue(AttributeArrayValue::Integer(i)) => Some(*i as f64),
            _ => None,
        }
    }

    fn attribute_i64(&self, key: &str) -> Option<i64> {
        match self.attributes.get(key)? {
            AttributeAnyValue::SingleValue(AttributeArrayValue::Integer(i)) => Some(*i),
            AttributeAnyValue::SingleValue(AttributeArrayValue::Double(f)) => f64_to_exact_i64(*f),
            _ => None,
        }
    }

    fn attribute(&self, key: &str) -> Option<AttributeRef<'_, T>> {
        match self.attributes.get(key)? {
            AttributeAnyValue::SingleValue(value) => Some(match value {
                AttributeArrayValue::String(s) => AttributeRef::String(s.borrow()),
                AttributeArrayValue::Boolean(b) => AttributeRef::Bool(*b),
                AttributeArrayValue::Integer(i) => AttributeRef::Int(*i),
                AttributeArrayValue::Double(f) => AttributeRef::Float(*f),
            }),
            // A v04 array isn't stored as the `T::Array` type.
            AttributeAnyValue::Array(_) => None,
        }
    }
}

impl<T: TraceData> libdd_trace_model::SpanEvent for SpanEvent<T> {
    fn name(&self) -> &str {
        self.name.borrow()
    }

    fn time_unix_nano(&self) -> u64 {
        self.time_unix_nano
    }
}

/// The generic representation of a V04 span link.
/// `T` is the type used to represent strings in the span link.
#[derive(Debug, Default, PartialEq, Serialize)]
pub struct SpanLink<T: TraceData> {
    pub trace_id: u64,
    pub trace_id_high: u64,
    pub span_id: u64,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub attributes: HashMap<T::Text, T::Text>,
    #[serde(skip_serializing_if = "is_empty_str")]
    pub tracestate: T::Text,
    #[serde(skip_serializing_if = "is_default")]
    pub flags: u32,
}

impl<T: TraceData> Clone for SpanLink<T>
where
    T::Text: Clone,
{
    fn clone(&self) -> Self {
        SpanLink {
            trace_id: self.trace_id,
            trace_id_high: self.trace_id_high,
            span_id: self.span_id,
            attributes: self.attributes.clone(),
            tracestate: self.tracestate.clone(),
            flags: self.flags,
        }
    }
}

/// The generic representation of a V04 span event.
/// `T` is the type used to represent strings in the span event.
#[derive(Debug, Default, PartialEq, Serialize)]
pub struct SpanEvent<T: TraceData> {
    pub time_unix_nano: u64,
    pub name: T::Text,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub attributes: HashMap<T::Text, AttributeAnyValue<T>>,
}

impl<T: TraceData> Clone for SpanEvent<T>
where
    T::Text: Clone,
{
    fn clone(&self) -> Self {
        SpanEvent {
            time_unix_nano: self.time_unix_nano,
            name: self.name.clone(),
            attributes: self.attributes.clone(),
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum AttributeAnyValue<T: TraceData> {
    SingleValue(AttributeArrayValue<T>),
    Array(Vec<AttributeArrayValue<T>>),
}

#[derive(Serialize)]
struct ArrayValueWrapper<'a, T: TraceData> {
    #[serde(bound(serialize = "T::Text: Serialize"))]
    values: &'a Vec<AttributeArrayValue<T>>,
}

impl<T: TraceData> Serialize for AttributeAnyValue<T> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut state = serializer.serialize_struct("AttributeAnyValue", 2)?;

        match self {
            AttributeAnyValue::SingleValue(attribute) => {
                serialize_attribute_array::<S, T>(&mut state, attribute)?;
            }
            AttributeAnyValue::Array(value) => {
                let value_type: u8 = self.into();
                state.serialize_field("type", &value_type)?;
                let wrapped_value = ArrayValueWrapper { values: value };
                state.serialize_field("array_value", &wrapped_value)?;
            }
        }

        state.end()
    }
}

impl<T: TraceData> From<&AttributeAnyValue<T>> for u8 {
    fn from(attribute: &AttributeAnyValue<T>) -> u8 {
        match attribute {
            AttributeAnyValue::SingleValue(value) => value.into(),
            AttributeAnyValue::Array(_) => 4,
        }
    }
}

impl<T: TraceData> Clone for AttributeAnyValue<T>
where
    T::Text: Clone,
{
    fn clone(&self) -> Self {
        match self {
            AttributeAnyValue::SingleValue(v) => AttributeAnyValue::SingleValue(v.clone()),
            AttributeAnyValue::Array(vec) => AttributeAnyValue::Array(vec.clone()),
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum AttributeArrayValue<T: TraceData> {
    String(T::Text),
    Boolean(bool),
    Integer(i64),
    Double(f64),
}

impl<T: TraceData> Clone for AttributeArrayValue<T>
where
    T::Text: Clone,
{
    fn clone(&self) -> Self {
        match self {
            AttributeArrayValue::String(v) => AttributeArrayValue::String(v.clone()),
            AttributeArrayValue::Boolean(v) => AttributeArrayValue::Boolean(*v),
            AttributeArrayValue::Integer(v) => AttributeArrayValue::Integer(*v),
            AttributeArrayValue::Double(v) => AttributeArrayValue::Double(*v),
        }
    }
}

impl<T: TraceData> Serialize for AttributeArrayValue<T> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut state = serializer.serialize_struct("AttributeArrayValue", 2)?;
        serialize_attribute_array::<S, T>(&mut state, self)?;
        state.end()
    }
}

fn serialize_attribute_array<S, T>(
    state: &mut S::SerializeStruct,
    attribute: &AttributeArrayValue<T>,
) -> Result<(), <S>::Error>
where
    T: TraceData,
    S: serde::Serializer,
{
    let attribute_type: u8 = attribute.into();
    state.serialize_field("type", &attribute_type)?;
    match attribute {
        AttributeArrayValue::String(value) => state.serialize_field("string_value", value),
        AttributeArrayValue::Boolean(value) => state.serialize_field("bool_value", value),
        AttributeArrayValue::Integer(value) => state.serialize_field("int_value", value),
        AttributeArrayValue::Double(value) => state.serialize_field("double_value", value),
    }
}

impl<T: TraceData> From<&AttributeArrayValue<T>> for u8 {
    fn from(attribute: &AttributeArrayValue<T>) -> u8 {
        match attribute {
            AttributeArrayValue::String(_) => 0,
            AttributeArrayValue::Boolean(_) => 1,
            AttributeArrayValue::Integer(_) => 2,
            AttributeArrayValue::Double(_) => 3,
        }
    }
}

impl<T: TraceData> Span<T> {
    /// Deduplicate the [VecMap] parts of this span. See [VecMap::dedup].
    pub fn dedup(&mut self) {
        self.meta.dedup();
        self.metrics.dedup();
        self.meta_struct.dedup();
    }
}

fn is_default<T: Default + PartialEq>(t: &T) -> bool {
    t == &T::default()
}

pub type SpanBytes = Span<BytesData>;
pub type SpanLinkBytes = SpanLink<BytesData>;
pub type SpanEventBytes = SpanEvent<BytesData>;
pub type AttributeAnyValueBytes = AttributeAnyValue<BytesData>;
pub type AttributeArrayValueBytes = AttributeArrayValue<BytesData>;

pub type SpanSlice<'a> = Span<SliceData<'a>>;
pub type SpanLinkSlice<'a> = SpanLink<SliceData<'a>>;
pub type SpanEventSlice<'a> = SpanEvent<SliceData<'a>>;
pub type AttributeAnyValueSlice<'a> = AttributeAnyValue<SliceData<'a>>;
pub type AttributeArrayValueSlice<'a> = AttributeArrayValue<SliceData<'a>>;

pub type TraceChunksBytes = TraceChunks<BytesData>;

#[cfg(test)]
mod tests {
    use super::{AttributeAnyValue, AttributeArrayValue, Span, SpanEvent, SpanLink};
    use crate::msgpack_decoder::decode::buffer::Buffer;
    use crate::msgpack_decoder::v04::span::decode_span;
    use crate::span::SliceData;
    use std::borrow::Cow;
    use std::collections::HashMap;

    #[cfg_attr(miri, ignore = "pure cow-based span trait reads; no unsafe in path")]
    #[test]
    fn model_traits_expose_v04_links_and_events() {
        use libdd_trace_model::{
            AttributeRef, Attributes, SPAN_LINK_FLAGS_SET_SENTINEL, Span as _, SpanLink as _,
        };

        let link = SpanLink::<SliceData> {
            trace_id: 2,
            trace_id_high: 1,
            span_id: 3,
            attributes: HashMap::from([(Cow::Borrowed("k"), Cow::Borrowed("v"))]),
            flags: SPAN_LINK_FLAGS_SET_SENTINEL | 1,
            ..Default::default()
        };
        assert_eq!(link.trace_id(), (1u128 << 64) | 2);
        // The "flags set" sentinel isn't part of the W3C flags.
        assert_eq!(link.flags(), 1);
        assert_eq!(link.attribute_str("k"), Some("v"));

        let event = SpanEvent::<SliceData> {
            attributes: HashMap::from([
                (
                    Cow::Borrowed("int"),
                    AttributeAnyValue::SingleValue(AttributeArrayValue::Integer(i64::MAX)),
                ),
                (
                    Cow::Borrowed("whole"),
                    AttributeAnyValue::SingleValue(AttributeArrayValue::Double(4.0)),
                ),
                (
                    Cow::Borrowed("frac"),
                    AttributeAnyValue::SingleValue(AttributeArrayValue::Double(4.5)),
                ),
                (
                    Cow::Borrowed("bool"),
                    AttributeAnyValue::SingleValue(AttributeArrayValue::Boolean(true)),
                ),
                (
                    Cow::Borrowed("array"),
                    AttributeAnyValue::Array(vec![AttributeArrayValue::Integer(1)]),
                ),
            ]),
            ..Default::default()
        };
        assert_eq!(event.attribute("int"), Some(AttributeRef::Int(i64::MAX)));
        assert_eq!(event.attribute("frac"), Some(AttributeRef::Float(4.5)));
        assert_eq!(event.attribute("bool"), Some(AttributeRef::Bool(true)));
        assert_eq!(event.attribute("array"), None);
        assert_eq!(link.attribute("k"), Some(AttributeRef::String("v")));
        assert_eq!(event.attribute_i64("int"), Some(i64::MAX));
        assert_eq!(event.attribute_i64("whole"), Some(4));
        assert_eq!(event.attribute_i64("frac"), None);
        assert_eq!(event.attribute_f64("frac"), Some(4.5));

        let span = Span::<SliceData> {
            span_links: vec![link],
            span_events: vec![event],
            meta: vec![(Cow::Borrowed("shared"), Cow::Borrowed("str"))].into(),
            metrics: vec![(Cow::Borrowed("shared"), 2.0), (Cow::Borrowed("m"), 3.0)].into(),
            ..Default::default()
        };
        assert_eq!(span.attribute("shared"), Some(AttributeRef::String("str")));
        assert_eq!(span.attribute("m"), Some(AttributeRef::Float(3.0)));
        assert_eq!(span.attribute("missing"), None);
        assert_eq!(span.span_links().count(), 1);
        assert_eq!(span.span_events().count(), 1);
    }

    #[cfg_attr(
        miri,
        ignore = "cow-based span rmp-serde serialization; no unsafe in path"
    )]
    #[test]
    fn skip_serializing_empty_fields_test() {
        let expected = b"\x87\xa7service\xa0\xa4name\xa0\xa8resource\xa0\xa8trace_id\x00\xa7span_id\x00\xa5start\x00\xa8duration\x00";
        let val: Span<SliceData<'_>> = Span::default();
        let serialized = rmp_serde::encode::to_vec_named(&val).unwrap();
        assert_eq!(expected, serialized.as_slice());
    }

    #[test]
    fn serialize_deserialize_test() {
        let span: Span<SliceData<'_>> = Span {
            name: Cow::Borrowed("tracing.operation"),
            resource: Cow::Borrowed("MyEndpoint"),
            span_links: vec![SpanLink {
                trace_id: 42,
                attributes: HashMap::from([(Cow::Borrowed("span"), Cow::Borrowed("link"))]),
                tracestate: Cow::Borrowed("running"),
                ..Default::default()
            }],
            span_events: vec![SpanEvent {
                time_unix_nano: 1727211691770716000,
                name: Cow::Borrowed("exception"),
                attributes: HashMap::from([
                    (
                        Cow::Borrowed("exception.message"),
                        AttributeAnyValue::SingleValue(AttributeArrayValue::String(Cow::Borrowed(
                            "Cannot divide by zero",
                        ))),
                    ),
                    (
                        Cow::Borrowed("exception.type"),
                        AttributeAnyValue::SingleValue(AttributeArrayValue::String(Cow::Borrowed(
                            "RuntimeError",
                        ))),
                    ),
                    (
                        Cow::Borrowed("exception.escaped"),
                        AttributeAnyValue::SingleValue(AttributeArrayValue::Boolean(false)),
                    ),
                    (
                        Cow::Borrowed("exception.count"),
                        AttributeAnyValue::SingleValue(AttributeArrayValue::Integer(1)),
                    ),
                    (
                        Cow::Borrowed("exception.lines"),
                        AttributeAnyValue::Array(vec![
                            AttributeArrayValue::String(Cow::Borrowed(
                                "  File \"<string>\", line 1, in <module>",
                            )),
                            AttributeArrayValue::String(Cow::Borrowed(
                                "  File \"<string>\", line 1, in divide",
                            )),
                            AttributeArrayValue::String(Cow::Borrowed(
                                "RuntimeError: Cannot divide by zero",
                            )),
                        ]),
                    ),
                ]),
            }],
            ..Default::default()
        };

        let serialized = rmp_serde::encode::to_vec_named(&span).unwrap();
        let mut serialized_slice = Buffer::<SliceData<'_>>::new(serialized.as_ref());
        let deserialized = decode_span(&mut serialized_slice).unwrap();

        assert_eq!(span.name, deserialized.name);
        assert_eq!(span.resource, deserialized.resource);
        assert_eq!(
            span.span_links[0].trace_id,
            deserialized.span_links[0].trace_id
        );
        assert_eq!(
            span.span_links[0].tracestate,
            deserialized.span_links[0].tracestate
        );
        assert_eq!(span.span_events[0].name, deserialized.span_events[0].name);
        assert_eq!(
            span.span_events[0].time_unix_nano,
            deserialized.span_events[0].time_unix_nano
        );
        for attribut in &deserialized.span_events[0].attributes {
            assert!(span.span_events[0].attributes.contains_key(attribut.0))
        }
    }

    #[cfg_attr(
        miri,
        ignore = "cow-based span rmp-serde serialization; no unsafe in path"
    )]
    #[test]
    fn serialize_event_test() {
        // `expected` is created by transforming the span into bytes
        // and passing each bytes through `escaped_default`
        let expected = b"\x88\xa7service\xa0\xa4name\xa0\xa8resource\xa0\xa8trace_id\x00\xa7span_id\x00\xa5start\x00\xa8duration\x00\xabspan_events\x91\x83\xaetime_unix_nano\xcf\x17\xf8I\xe1\xeb\xe5\x1f`\xa4name\xa4test\xaaattributes\x81\xaatest.event\x82\xa4type\x03\xacdouble_value\xcb@\x10\xcc\xcc\xcc\xcc\xcc\xcd";

        let span: Span<SliceData<'_>> = Span {
            span_events: vec![SpanEvent {
                time_unix_nano: 1727211691770716000,
                name: Cow::Borrowed("test"),
                attributes: HashMap::from([(
                    Cow::Borrowed("test.event"),
                    AttributeAnyValue::SingleValue(AttributeArrayValue::Double(4.2)),
                )]),
            }],
            ..Default::default()
        };

        let serialized = rmp_serde::encode::to_vec_named(&span).unwrap();
        assert_eq!(expected, serialized.as_slice());
    }

    #[test]
    fn model_attributes_read_dedicated_maps() {
        use crate::span::v04::SpanBytes;
        use libdd_tinybytes::BytesString;
        use libdd_trace_model::{Attributes, Span as _};

        let mut span = SpanBytes {
            parent_id: 0,
            error: 1,
            ..Default::default()
        };
        span.meta
            .insert(BytesString::from("shared"), BytesString::from("str"));
        span.metrics.insert(BytesString::from("shared"), 2.0);
        span.metrics.insert(BytesString::from("_dd.measured"), 1.0);
        span.meta
            .insert(BytesString::from("span.kind"), BytesString::from("Server"));

        // A key in both maps stays reachable through both typed reads.
        assert_eq!(span.attribute_str("shared"), Some("str"));
        assert_eq!(span.attribute_f64("shared"), Some(2.0));
        assert_eq!(span.attribute_str("missing"), None);
        assert_eq!(span.attribute_f64("missing"), None);

        // span.kind is returned verbatim, without normalization.
        assert_eq!(span.span_kind(), Some("Server"));
        assert!(span.is_measured());
        assert!(span.is_error());
        assert!(span.is_trace_root());
        assert!(!span.has_top_level());
    }
}
