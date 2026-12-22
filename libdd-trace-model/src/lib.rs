// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Shared data model for Datadog trace data: the [`TraceText`] / [`TraceBytes`] storage types,
//! typed [`AttributeValue`]s, the [`ValueMap`] / [`ValueArray`] traits over the containers
//! backing them, and read access to spans ([`Span`]) and trace chunks ([`TraceChunk`]). Storage
//! crates implement these traits for their own types.

extern crate alloc;

mod chunk_span_view;
mod compat;
pub use chunk_span_view::ChunkSpanView;
pub use compat::CompatSpan;

use alloc::borrow::Cow;
use alloc::sync::Arc;
use core::borrow::Borrow;
use core::fmt::Debug;
use core::fmt::Write as _;
use core::hash::{BuildHasher, Hash};
use std::collections::HashMap;

pub trait TraceText: Borrow<str> + Clone + Eq + Hash + Debug + From<String> {
    /// Create a `TraceText` from a static string
    fn from_static(s: &'static str) -> Self;

    /// Get a `&str` representation of this `TraceText`
    fn as_str(&self) -> &str {
        self.borrow()
    }
}

impl TraceText for String {
    fn from_static(s: &'static str) -> Self {
        s.to_owned()
    }
}

impl TraceText for Arc<str> {
    fn from_static(s: &'static str) -> Self {
        Self::from(s)
    }
}

impl TraceText for alloc::borrow::Cow<'_, str> {
    fn from_static(s: &'static str) -> Self {
        alloc::borrow::Cow::Borrowed(s)
    }
}

pub trait TraceBytes: Borrow<[u8]> + Clone + Debug + PartialEq {}

impl<T: Borrow<[u8]> + Clone + Debug + PartialEq> TraceBytes for T {}

/// The attribute value type of `A`.
pub type Value<A> = AttributeValue<<A as Attributes>::Values>;

/// Metric set to 1 by the tracer on top-level spans.
const TRACER_TOP_LEVEL_KEY: &str = "_dd.top_level";
/// Metric set to 1 by the agent / trace-utils on top-level spans.
const TOP_LEVEL_KEY: &str = "_top_level";
/// Metric set to 1 on spans that should get trace metrics computed.
const MEASURED_KEY: &str = "_dd.measured";
/// Metric present (and non-negative) on partial snapshots of long-running spans.
const PARTIAL_VERSION_KEY: &str = "_dd.partial_version";
/// Tag name of the span kind, promoted to [`Span::span_kind`].
pub const SPAN_KIND_KEY: &str = "span.kind";
/// Tag name of the environment, promoted to [`Span::env`].
pub const ENV_KEY: &str = "env";
/// Tag name of the application version, promoted to [`Span::version`].
pub const VERSION_KEY: &str = "version";
/// Tag name of the instrumentation component, promoted to [`Span::component`].
pub const COMPONENT_KEY: &str = "component";
/// The span tags promoted to dedicated fields, see [`Attributes`].
pub const PROMOTED_SPAN_TAGS: [&str; 4] = [SPAN_KIND_KEY, ENV_KEY, VERSION_KEY, COMPONENT_KEY];

/// Whether `key` is one of the [`PROMOTED_SPAN_TAGS`].
pub(crate) fn is_promoted(key: &str) -> bool {
    PROMOTED_SPAN_TAGS.contains(&key)
}

/// Tag name of the origin, promoted to [`TraceChunk::origin`].
pub const ORIGIN_KEY: &str = "_dd.origin";
/// Tag name of the sampling priority, promoted to [`TraceChunk::priority`].
pub const SAMPLING_PRIORITY_KEY: &str = "_sampling_priority_v1";
/// Tag name of the sampling decision maker, promoted to [`TraceChunk::sampling_mechanism`]. Its
/// value is the mechanism, negated (e.g. `"-4"`).
pub const DECISION_MAKER_KEY: &str = "_dd.p.dm";
/// The chunk tags promoted to dedicated fields, see [`Attributes`].
pub const PROMOTED_CHUNK_TAGS: [&str; 3] = [ORIGIN_KEY, SAMPLING_PRIORITY_KEY, DECISION_MAKER_KEY];

/// Read access to something that has key value "attributes" on it like a span, span event, or
/// trace chunk.
///
/// # Promoted tags
///
/// Tags with a dedicated field (see [`PROMOTED_SPAN_TAGS`] and [`PROMOTED_CHUNK_TAGS`]) live only
/// in that field, never in the attributes: the attribute getters don't see them, and
/// [`AttributesMut`] writes don't reach them. Where a span tag must be looked up or written by its
/// v0.4 name wherever it is stored (e.g. user-configured tag keys), wrap the span in a
/// [`CompatSpan`]. The chunk tags have no such compatibility: use their [`TraceChunk`] getters and
/// [`TraceChunkMut`] setters.
pub trait Attributes {
    type Text: TraceText;
    type Bytes: TraceBytes;
    type Values: ValueTypes<Text = Self::Text, Bytes = Self::Bytes>;

    /// Get the string value of the attribute for a given key, `None` if it is missing or not a
    /// string.
    fn attribute_str(&self, key: &str) -> Option<&str>;

    /// Get the numeric value of the attribute for a given key, `None` if it is missing or not a
    /// number. Integers are converted to `f64`.
    fn attribute_f64(&self, key: &str) -> Option<f64>;

    /// Get the integer value of the attribute for a given key, `None` if it is missing, not a
    /// number, or a float that isn't exactly an integer.
    ///
    /// The default goes through [`Attributes::attribute_f64`], which suits storage that only holds
    /// floats. Storage holding integers should override it so values above 2^53 stay exact.
    fn attribute_i64(&self, key: &str) -> Option<i64> {
        self.attribute_f64(key).and_then(f64_to_exact_i64)
    }

    /// Returns true if an attribute (of any type) exists for `key`.
    ///
    /// The default goes through the typed getters, which suits storage that only holds strings and
    /// numbers. Storage holding other types should override it.
    fn has_attribute(&self, key: &str) -> bool {
        self.attribute_str(key).is_some() || self.attribute_f64(key).is_some()
    }

    /// Get the value of the attribute for a given key, of any type, `None` if it is missing.
    fn attribute(&self, key: &str) -> Option<AttributeRef<'_, Self::Values>>;
}

/// Converts `f` to an `i64` if it is exactly an integer within range.
#[must_use]
pub fn f64_to_exact_i64(f: f64) -> Option<i64> {
    // -2^63 and 2^63 are both exactly representable, and `f` is checked to be an integer within
    // [-2^63, 2^63), so the casts below are exact.
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    {
        (f.fract() == 0.0 && f >= i64::MIN as f64 && f < i64::MAX as f64).then_some(f as i64)
    }
}

/// Iteration over attributes.
///
/// Implementations must yield each key at most once, with the value lookups return for it, even if
/// the underlying storage tolerates duplicate entries.
pub trait AttributesIter: Attributes {
    /// Iterate over all `(key, value)` attribute pairs, each key at most once
    fn attributes(&self) -> impl Iterator<Item = (&str, AttributeRef<'_, Self::Values>)>;
}

/// Write access to the attributes of a span, span event, or trace chunk.
///
/// Like the getters, span, span event and chunk implementations only touch the attributes, never
/// the fields of promoted tags (see [`Attributes`]). The [`CompatSpan`] view is the exception: it
/// redirects writes to promoted span tags to their fields, and its
/// [`retain_attributes`](AttributesMut::retain_attributes) and
/// [`attribute_mut`](AttributesMut::attribute_mut) skip them.
pub trait AttributesMut: Attributes {
    /// Keep only the attributes for which `f` returns `true`; `f` may mutate the values it keeps.
    /// Like [`AttributesIter::attributes`], `f` sees each key once.
    fn retain_attributes(&mut self, f: impl FnMut(&str, &mut Value<Self>) -> bool);
    /// Get a mutable reference to the value for a given key, `None` if it is missing
    fn attribute_mut(&mut self, key: &str) -> Option<&mut Value<Self>>;
    /// Set the attribute for `key`, replacing any existing value for that key
    fn set_attribute(&mut self, key: Self::Text, value: Value<Self>);
    /// Remove the attribute for `key`, returning its value if it was present
    fn remove_attribute(&mut self, key: &str) -> Option<Value<Self>>;
}

/// A timestamped event attached to a span, carrying its own attributes.
pub trait SpanEvent: Attributes {
    fn name(&self) -> &str;
    fn time_unix_nano(&self) -> u64;
}

/// Bit 31 of a span link's stored `flags`, set when the flags were explicitly set. It isn't part of
/// the W3C trace flags: [`SpanLink::flags`] masks it off.
pub const SPAN_LINK_FLAGS_SET_SENTINEL: u32 = 1 << 31;

/// A link from a span to another span, possibly in another trace, carrying its own attributes.
pub trait SpanLink: Attributes {
    /// The 128-bit trace id of the linked span
    fn trace_id(&self) -> u128;
    /// The span id of the linked span
    fn span_id(&self) -> u64;
    /// The W3C tracestate of the linked span, empty if unset
    fn tracestate(&self) -> &str;
    /// The W3C trace flags of the linked span, without [`SPAN_LINK_FLAGS_SET_SENTINEL`]
    fn flags(&self) -> u32;
}

/// Read access to a span.
pub trait Span: Attributes {
    type SpanEvent: SpanEvent<Values = Self::Values>;
    type SpanLink: SpanLink<Values = Self::Values>;

    fn service(&self) -> &str;
    fn resource(&self) -> &str;
    /// The operation name
    fn name(&self) -> &str;
    /// The span type (e.g. "web", "db")
    fn typ(&self) -> &str;
    /// The id of this span
    fn span_id(&self) -> u64;
    /// The span id of this span's parent, 0 for a trace root
    fn parent_id(&self) -> u64;
    /// The start timestamp, in nanoseconds since the unix epoch
    ///
    /// # V1 spans
    ///
    /// The V1 protocol encodes the start and the duration as `u64`, but this trait returns
    /// `i64`. An implementation that stores them as `u64` has to convert them itself: it can't
    /// return a value above `i64::MAX`, and it can't leave that case for the agent to handle.
    /// **Bit-cast them** (`value as i64`) in [`Span::start`] and [`Span::duration`], and bit-cast
    /// back (`value as u64`) in [`SpanMut::set_start`] and [`SpanMut::set_duration`].
    ///
    /// With bit-casting, `libdd-trace-normalization`'s `normalizer_v1` gives the same start and
    /// duration as the agent for every start up to `i64::MAX` (the year 2262), whatever the
    /// duration. A start above `i64::MAX` is the only case it can't match: the agent keeps that
    /// start, while the normalizer sees a negative start and replaces it with `now - duration`
    /// (or `now`). Saturating that start to `i64::MAX` doesn't match the agent either: the
    /// normalizer then keeps the start but sets a non-zero duration to 0.
    fn start(&self) -> i64;
    /// The duration, in nanoseconds
    ///
    /// # V1 spans
    ///
    /// Bit-cast the `u64` duration to `i64`, as described in [`Span::start`]. A duration above
    /// `i64::MAX` then becomes a negative `i64`, which the normalizer sets to 0, as the agent does.
    /// Don't saturate it: a duration saturated to `i64::MAX` on a span with a start of 0 is kept
    /// by the normalizer, where the agent sets it to 0.
    fn duration(&self) -> i64;
    /// Returns true if the span is an error
    fn is_error(&self) -> bool;

    /// The span kind (e.g. "server", "client"), `None` if unset.
    fn span_kind(&self) -> Option<&str>;
    /// The `env` the span was emitted from, `None` if unset.
    fn env(&self) -> Option<&str>;
    /// The application `version`, `None` if unset.
    fn version(&self) -> Option<&str>;
    /// The instrumentation `component`, `None` if unset.
    fn component(&self) -> Option<&str>;

    /// View this span's attributes the way v0.4 `meta`/`metrics` would hold them, promoted tags
    /// included. See [`CompatSpan`].
    fn compat(&self) -> &CompatSpan<Self>
    where
        Self: Sized,
    {
        CompatSpan::from_ref(self)
    }

    /// Iterate over the events attached to this span
    fn span_events(&self) -> impl Iterator<Item = &Self::SpanEvent>;
    /// Iterate over the links attached to this span
    fn span_links(&self) -> impl Iterator<Item = &Self::SpanLink>;

    /// Returns true if the span is a trace root
    fn is_trace_root(&self) -> bool {
        self.parent_id() == 0
    }

    /// Returns true if the span is marked as top-level, by either the tracer or trace-utils.
    ///
    /// Prefer `libdd_trace_utils::span::is_top_level` when registry-backed precedence is needed
    /// (first readable integer wins instead of OR'ing `_dd.top_level` and `_top_level`).
    fn has_top_level(&self) -> bool {
        self.attribute_f64(TRACER_TOP_LEVEL_KEY) == Some(1.0)
            || self.attribute_f64(TOP_LEVEL_KEY) == Some(1.0)
    }

    /// Returns true if the span should be measured (i.e., it should get trace metrics computed).
    ///
    /// Prefer `libdd_trace_utils::span::is_measured` when registry-backed lookups are needed.
    fn is_measured(&self) -> bool {
        self.attribute_f64(MEASURED_KEY) == Some(1.0)
    }

    /// Returns true if the span is a partial snapshot of a long-running span.
    ///
    /// Prefer `libdd_trace_utils::span::is_partial_snapshot` when registry-backed lookups are
    /// needed.
    fn is_partial_snapshot(&self) -> bool {
        self.attribute_f64(PARTIAL_VERSION_KEY)
            .is_some_and(|v| v >= 0.0)
    }
}

/// Write access to a span.
///
/// Setting `env`, `version` or `component` to the empty string, or the span kind to an
/// unrecognized value, unsets it.
pub trait SpanMut: Span<SpanEvent: AttributesMut, SpanLink: AttributesMut> + AttributesMut {
    fn set_service(&mut self, value: Self::Text);
    fn set_resource(&mut self, value: Self::Text);
    /// Set the operation name
    fn set_name(&mut self, value: Self::Text);
    /// Set the span type (e.g. "web", "db")
    fn set_type(&mut self, value: Self::Text);
    /// Set the span id of this span's parent, 0 for a trace root
    fn set_parent_id(&mut self, value: u64);
    /// Set the start timestamp, in nanoseconds since the unix epoch
    fn set_start(&mut self, value: i64);
    /// Set the duration, in nanoseconds
    fn set_duration(&mut self, value: i64);
    fn set_error(&mut self, value: bool);
    /// Set the span kind (e.g. "server", "client"). Implementations storing the kind as an enum
    /// map unrecognized values to their default kind.
    fn set_span_kind(&mut self, value: &str);
    fn set_env(&mut self, value: Self::Text);
    fn set_version(&mut self, value: Self::Text);
    fn set_component(&mut self, value: Self::Text);

    /// View this span mutably the way v0.4 `meta`/`metrics` would hold its attributes, promoted
    /// tags included. See [`CompatSpan`].
    fn compat_mut(&mut self) -> &mut CompatSpan<Self>
    where
        Self: Sized,
    {
        CompatSpan::from_mut(self)
    }

    /// Iterate mutably over the events attached to this span
    fn span_events_mut(&mut self) -> impl Iterator<Item = &mut Self::SpanEvent>;
    /// Iterate mutably over the links attached to this span
    fn span_links_mut(&mut self) -> impl Iterator<Item = &mut Self::SpanLink>;
}

/// Read access to a trace chunk: a group of spans sharing the same trace id, plus chunk-level
/// attributes common to all of them.
pub trait TraceChunk: Attributes {
    type Span: Span<Values = Self::Values>;

    /// The 128-bit trace id shared by every span in the chunk
    fn trace_id(&self) -> u128;
    /// The `_dd.origin` value shared by every span in the chunk, empty if unset
    fn origin(&self) -> &str;
    /// Iterate over the spans of this chunk
    fn spans(&self) -> impl Iterator<Item = &Self::Span>;
    /// The sampling priority of the chunk, `None` if no decision was made
    fn priority(&self) -> Option<i32>;
    /// The sampling mechanism (decision maker) of the chunk, `None` if unset
    fn sampling_mechanism(&self) -> Option<u32>;
    /// Returns true if the trace-agent's samplers dropped this trace. This is agent-owned output:
    /// the agent overwrites any incoming value with its own decision, which is primarily driven
    /// by `priority`. Senders should base sampling decisions on [`Self::priority`], not on this
    /// flag.
    fn dropped_trace(&self) -> bool;
}

/// Write access to a trace chunk.
///
/// The sampling priority and mechanism can be set but not unset.
pub trait TraceChunkMut: TraceChunk<Span: SpanMut> + AttributesMut {
    /// Set the `_dd.origin` value shared by every span in the chunk, empty to unset it
    fn set_origin(&mut self, value: Self::Text);
    /// Set the sampling priority of the chunk
    fn set_priority(&mut self, priority: i32);
    /// Set the sampling mechanism (decision maker) of the chunk
    fn set_sampling_mechanism(&mut self, mechanism: u32);
    /// Set the agent-owned dropped flag, see [`TraceChunk::dropped_trace`]. Senders don't need to
    /// set it: it is ignored on send paths, and the agent overwrites it.
    fn set_dropped_trace(&mut self, value: bool);
    /// Iterate mutably over the spans of this chunk
    fn spans_mut(&mut self) -> impl Iterator<Item = &mut Self::Span>;
    /// Keep only the spans for which `f` returns `true`; `f` may mutate the spans it keeps.
    fn retain_spans(&mut self, f: impl FnMut(&mut Self::Span) -> bool);
}

/// Read access to a map of attribute values (the payload of [`AttributeValue::KeyValueList`]).
///
/// Keys are unique: implementations backed by storage that tolerates duplicate entries must hide
/// the shadowed ones, so that [`ValueMap::iter`] yields each key once with the value
/// [`ValueMap::get`] returns, and [`ValueMap::len`] counts distinct keys. The same holds for
/// [`ValueMapMut::iter_mut`] and [`ValueMapMut::retain`].
pub trait ValueMap<T: ValueTypes> {
    /// Get the value for a given key, `None` if it is missing
    fn get(&self, key: &str) -> Option<&AttributeValue<T>>;
    /// Returns true if a value exists for `key`
    fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }
    /// The number of distinct keys
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Iterate over all `(key, value)` pairs
    fn iter<'a>(&'a self) -> impl Iterator<Item = (&'a str, &'a AttributeValue<T>)>
    where
        T: 'a;
}

/// Write access to a map of attribute values.
pub trait ValueMapMut<T: ValueTypes>: ValueMap<T> {
    /// Get a mutable reference to the value for a given key
    fn get_mut(&mut self, key: &str) -> Option<&mut AttributeValue<T>>;
    /// Set the value for `key`, returning the value it replaced, if any
    fn insert(&mut self, key: T::Text, value: AttributeValue<T>) -> Option<AttributeValue<T>>;
    /// Remove the value for `key`, returning it if it was present
    fn remove(&mut self, key: &str) -> Option<AttributeValue<T>>;
    /// Keep only the entries for which `f` returns `true`; `f` may mutate the values it keeps.
    fn retain(&mut self, f: impl FnMut(&str, &mut AttributeValue<T>) -> bool);
    /// Iterate mutably over all `(key, value)` pairs
    fn iter_mut<'a>(&'a mut self) -> impl Iterator<Item = (&'a str, &'a mut AttributeValue<T>)>
    where
        T: 'a;
}

/// Read access to a list of attribute values (the payload of [`AttributeValue::Array`]).
pub trait ValueArray<T: ValueTypes> {
    /// Get the value at `index`, `None` if out of bounds
    fn get(&self, index: usize) -> Option<&AttributeValue<T>>;
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn iter<'a>(&'a self) -> impl Iterator<Item = &'a AttributeValue<T>>
    where
        T: 'a;
}

/// Write access to a list of attribute values.
pub trait ValueArrayMut<T: ValueTypes>: ValueArray<T> {
    /// Get a mutable reference to the value at `index`, `None` if out of bounds
    fn get_mut(&mut self, index: usize) -> Option<&mut AttributeValue<T>>;
    /// Append a value to the end of the list
    fn push(&mut self, value: AttributeValue<T>);
    /// Keep only the values for which `f` returns `true`; `f` may mutate the values it keeps.
    fn retain(&mut self, f: impl FnMut(&mut AttributeValue<T>) -> bool);
    fn iter_mut<'a>(&'a mut self) -> impl Iterator<Item = &'a mut AttributeValue<T>>
    where
        T: 'a;
}

impl<T: ValueTypes, S: BuildHasher> ValueMap<T> for HashMap<T::Text, AttributeValue<T>, S> {
    fn get(&self, key: &str) -> Option<&AttributeValue<T>> {
        Self::get(self, key)
    }

    fn contains_key(&self, key: &str) -> bool {
        Self::contains_key(self, key)
    }

    fn len(&self) -> usize {
        Self::len(self)
    }

    fn iter<'a>(&'a self) -> impl Iterator<Item = (&'a str, &'a AttributeValue<T>)>
    where
        T: 'a,
    {
        Self::iter(self).map(|(k, v)| (k.as_str(), v))
    }
}

impl<T: ValueTypes, S: BuildHasher> ValueMapMut<T> for HashMap<T::Text, AttributeValue<T>, S> {
    fn get_mut(&mut self, key: &str) -> Option<&mut AttributeValue<T>> {
        Self::get_mut(self, key)
    }

    fn insert(&mut self, key: T::Text, value: AttributeValue<T>) -> Option<AttributeValue<T>> {
        Self::insert(self, key, value)
    }

    fn remove(&mut self, key: &str) -> Option<AttributeValue<T>> {
        Self::remove(self, key)
    }

    fn retain(&mut self, mut f: impl FnMut(&str, &mut AttributeValue<T>) -> bool) {
        Self::retain(self, |k, v| f(k.as_str(), v));
    }

    fn iter_mut<'a>(&'a mut self) -> impl Iterator<Item = (&'a str, &'a mut AttributeValue<T>)>
    where
        T: 'a,
    {
        Self::iter_mut(self).map(|(k, v)| (k.as_str(), v))
    }
}

impl<T: ValueTypes> ValueArray<T> for Vec<AttributeValue<T>> {
    fn get(&self, index: usize) -> Option<&AttributeValue<T>> {
        self.as_slice().get(index)
    }

    fn len(&self) -> usize {
        Self::len(self)
    }

    fn iter<'a>(&'a self) -> impl Iterator<Item = &'a AttributeValue<T>>
    where
        T: 'a,
    {
        self.as_slice().iter()
    }
}

impl<T: ValueTypes> ValueArrayMut<T> for Vec<AttributeValue<T>> {
    fn get_mut(&mut self, index: usize) -> Option<&mut AttributeValue<T>> {
        self.as_mut_slice().get_mut(index)
    }

    fn push(&mut self, value: AttributeValue<T>) {
        Self::push(self, value);
    }

    fn retain(&mut self, f: impl FnMut(&mut AttributeValue<T>) -> bool) {
        self.retain_mut(f);
    }

    fn iter_mut<'a>(&'a mut self) -> impl Iterator<Item = &'a mut AttributeValue<T>>
    where
        T: 'a,
    {
        self.as_mut_slice().iter_mut()
    }
}

pub trait ValueTypes: Sized {
    type Text: TraceText;
    type Bytes: TraceBytes;
    type Array: ValueArrayMut<Self> + Clone + Debug + PartialEq;
    type Map: ValueMapMut<Self> + Clone + Debug + PartialEq;
}

/// [`ValueTypes`] backed by owned `String`s, `Vec`s and `HashMap`s, for span types that store
/// plain owned strings (e.g. protobuf spans).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StringData;

impl ValueTypes for StringData {
    type Text = String;
    type Bytes = Vec<u8>;
    type Array = Vec<AttributeValue<Self>>;
    type Map = HashMap<String, AttributeValue<Self>>;
}

/// The value in a map of attributes
pub enum AttributeValue<T: ValueTypes> {
    String(T::Text),
    Bool(bool),
    Int(i64),
    Float(f64),
    Bytes(T::Bytes),
    Array(T::Array),
    KeyValueList(T::Map),
}

impl<T: ValueTypes> AttributeValue<T> {
    /// The string value, `None` if this isn't a string.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    /// The integer value, `None` if this isn't a number or is a float that isn't exactly an
    /// integer.
    #[must_use]
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(i) => Some(*i),
            Self::Float(f) => f64_to_exact_i64(*f),
            _ => None,
        }
    }

    /// The value formatted as a string, see [`AttributeRef::format_as_string`].
    #[must_use]
    pub fn format_as_string(&self) -> Cow<'_, str> {
        AttributeRef::from(self).format_as_string()
    }

    /// The numeric value, `None` if this isn't a number. Integers are converted to `f64`.
    #[must_use]
    pub const fn as_f64(&self) -> Option<f64> {
        match self {
            // Lossy above 2^53, which is acceptable for the metric-like values read as floats.
            #[allow(clippy::cast_precision_loss)]
            Self::Int(i) => Some(*i as f64),
            Self::Float(f) => Some(*f),
            _ => None,
        }
    }
}

impl<T: ValueTypes> Clone for AttributeValue<T> {
    fn clone(&self) -> Self {
        match self {
            Self::String(arg0) => Self::String(arg0.clone()),
            Self::Bool(arg0) => Self::Bool(*arg0),
            Self::Int(arg0) => Self::Int(*arg0),
            Self::Float(arg0) => Self::Float(*arg0),
            Self::Bytes(arg0) => Self::Bytes(arg0.clone()),
            Self::Array(arg0) => Self::Array(arg0.clone()),
            Self::KeyValueList(arg0) => Self::KeyValueList(arg0.clone()),
        }
    }
}

impl<T: ValueTypes> PartialEq for AttributeValue<T> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::String(l0), Self::String(r0)) => l0 == r0,
            (Self::Bool(l0), Self::Bool(r0)) => l0 == r0,
            (Self::Int(l0), Self::Int(r0)) => l0 == r0,
            (Self::Float(l0), Self::Float(r0)) => l0 == r0,
            (Self::Bytes(l0), Self::Bytes(r0)) => l0 == r0,
            (Self::Array(l0), Self::Array(r0)) => l0 == r0,
            (Self::KeyValueList(l0), Self::KeyValueList(r0)) => l0 == r0,
            _ => false,
        }
    }
}

impl<T: ValueTypes> Debug for AttributeValue<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::String(arg0) => f.debug_tuple("String").field(arg0).finish(),
            Self::Bool(arg0) => f.debug_tuple("Bool").field(arg0).finish(),
            Self::Int(arg0) => f.debug_tuple("Int").field(arg0).finish(),
            Self::Float(arg0) => f.debug_tuple("Float").field(arg0).finish(),
            Self::Bytes(arg0) => f.debug_tuple("Bytes").field(arg0).finish(),
            Self::Array(arg0) => f.debug_tuple("Array").field(arg0).finish(),
            Self::KeyValueList(arg0) => f.debug_tuple("KeyValueList").field(arg0).finish(),
        }
    }
}

/// A borrowed [`AttributeValue`], or a value read from a dedicated field.
pub enum AttributeRef<'a, T: ValueTypes> {
    String(&'a str),
    Bool(bool),
    Int(i64),
    Float(f64),
    Bytes(&'a [u8]),
    Array(&'a T::Array),
    KeyValueList(&'a T::Map),
}

impl<'a, T: ValueTypes> AttributeRef<'a, T> {
    /// The string value, `None` if this isn't a string.
    #[must_use]
    pub const fn as_str(&self) -> Option<&'a str> {
        match *self {
            Self::String(s) => Some(s),
            _ => None,
        }
    }

    /// The integer value, `None` if this isn't a number or is a float that isn't exactly an
    /// integer.
    #[must_use]
    pub fn as_i64(&self) -> Option<i64> {
        match *self {
            Self::Int(i) => Some(i),
            Self::Float(f) => f64_to_exact_i64(f),
            _ => None,
        }
    }

    /// The numeric value, `None` if this isn't a number. Integers are converted to `f64`.
    #[must_use]
    pub const fn as_f64(&self) -> Option<f64> {
        match *self {
            // Lossy above 2^53, which is acceptable for the metric-like values read as floats.
            #[allow(clippy::cast_precision_loss)]
            Self::Int(i) => Some(i as f64),
            Self::Float(f) => Some(f),
            _ => None,
        }
    }
}

impl<'a, T: ValueTypes> AttributeRef<'a, T> {
    /// The value formatted as a string, as the agent's `AnyValue.AsString` does for a V1
    /// attribute (`pkg/proto/pbgo/trace/idx`).
    ///
    /// - A string is returned as is, without copying it.
    /// - A boolean is `true` or `false`, and an integer is in decimal.
    /// - A float is formatted as Go's `strconv.FormatFloat(f, 'f', -1, 64)`: the shortest decimal
    ///   representation that round-trips, never in exponent form. The infinities are `+Inf` and
    ///   `-Inf`, and NaN is `NaN`.
    /// - Bytes are read as UTF-8. Unlike Go, which keeps them byte for byte, invalid UTF-8
    ///   sequences are replaced with `U+FFFD`: a Rust string must be valid UTF-8.
    /// - An array is `[a,b]`, and a map is `{k=v,l=w}`, with the entries in the iteration order of
    ///   the map.
    #[must_use]
    pub fn format_as_string(&self) -> Cow<'a, str> {
        self.format_as_string_truncated(usize::MAX)
    }

    /// [`Self::format_as_string`] truncated to at most `max_len` bytes, on a UTF-8 character
    /// boundary, without formatting what is cut off.
    ///
    /// The V1 string table lets a payload reference one string many times for a few bytes each,
    /// so the full formatting of an array or a map can be orders of magnitude larger than the
    /// payload. Use this whenever only a bounded prefix of the value is needed.
    #[must_use]
    pub fn format_as_string_truncated(&self, max_len: usize) -> Cow<'a, str> {
        match *self {
            Self::String(s) => Cow::Borrowed(&s[..s.floor_char_boundary(max_len)]),
            Self::Bool(b) => {
                let s = if b { "true" } else { "false" };
                Cow::Borrowed(&s[..s.floor_char_boundary(max_len)])
            }
            _ => {
                let mut out = String::new();
                self.write_as_string(&mut out, max_len);
                out.truncate(out.floor_char_boundary(max_len));
                Cow::Owned(out)
            }
        }
    }

    /// Appends the formatting of `self` to `out`, stopping once `out` is at least `limit` bytes
    /// long: `out` then holds a prefix of the full formatting at least `limit` bytes long, or all
    /// of it if it is shorter.
    fn write_as_string(&self, out: &mut String, limit: usize) {
        // Appends a prefix of `s` that brings `out` to at least `limit` bytes, if `s` is long
        // enough.
        fn push_bounded(out: &mut String, s: &str, limit: usize) {
            let needed = limit.saturating_sub(out.len());
            out.push_str(&s[..s.ceil_char_boundary(needed)]);
        }
        if out.len() >= limit {
            return;
        }
        // Writing to a `String` doesn't fail, so the `write!` results are ignored.
        match *self {
            Self::String(s) => push_bounded(out, s, limit),
            Self::Bool(b) => out.push_str(if b { "true" } else { "false" }),
            Self::Int(i) => {
                let _ = write!(out, "{i}");
            }
            Self::Float(f) => {
                if f == f64::INFINITY {
                    out.push_str("+Inf");
                } else if f == f64::NEG_INFINITY {
                    out.push_str("-Inf");
                } else {
                    // `Display` gives the shortest representation that round-trips, without an
                    // exponent, and `NaN`, as Go's `FormatFloat` does.
                    let _ = write!(out, "{f}");
                }
            }
            // A bytes value isn't shared through the string table, so its conversion is bounded
            // by the size of the payload.
            Self::Bytes(b) => push_bounded(out, &String::from_utf8_lossy(b), limit),
            Self::Array(values) => {
                out.push('[');
                for (i, v) in values.iter().enumerate() {
                    if out.len() >= limit {
                        return;
                    }
                    if i > 0 {
                        out.push(',');
                    }
                    AttributeRef::from(v).write_as_string(out, limit);
                }
                out.push(']');
            }
            Self::KeyValueList(entries) => {
                out.push('{');
                for (i, (k, v)) in entries.iter().enumerate() {
                    if out.len() >= limit {
                        return;
                    }
                    if i > 0 {
                        out.push(',');
                    }
                    push_bounded(out, k, limit);
                    out.push('=');
                    AttributeRef::from(v).write_as_string(out, limit);
                }
                out.push('}');
            }
        }
    }
}

impl<'a, T: ValueTypes> From<&'a AttributeValue<T>> for AttributeRef<'a, T> {
    fn from(value: &'a AttributeValue<T>) -> Self {
        match value {
            AttributeValue::String(s) => Self::String(s.as_str()),
            AttributeValue::Bool(b) => Self::Bool(*b),
            AttributeValue::Int(i) => Self::Int(*i),
            AttributeValue::Float(f) => Self::Float(*f),
            AttributeValue::Bytes(b) => Self::Bytes(b.borrow()),
            AttributeValue::Array(a) => Self::Array(a),
            AttributeValue::KeyValueList(m) => Self::KeyValueList(m),
        }
    }
}

// Not derived: the derive would require `T: Clone` / `T: Copy` on the `ValueTypes` marker.
impl<T: ValueTypes> Clone for AttributeRef<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: ValueTypes> Copy for AttributeRef<'_, T> {}

// Not derived: the derive would require `T: PartialEq` on the `ValueTypes` marker.
impl<T: ValueTypes> PartialEq for AttributeRef<'_, T> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::String(l0), Self::String(r0)) => l0 == r0,
            (Self::Bool(l0), Self::Bool(r0)) => l0 == r0,
            (Self::Int(l0), Self::Int(r0)) => l0 == r0,
            (Self::Float(l0), Self::Float(r0)) => l0 == r0,
            (Self::Bytes(l0), Self::Bytes(r0)) => l0 == r0,
            (Self::Array(l0), Self::Array(r0)) => l0 == r0,
            (Self::KeyValueList(l0), Self::KeyValueList(r0)) => l0 == r0,
            _ => false,
        }
    }
}

// Not derived: the derive would require `T: Debug` on the `ValueTypes` marker.
impl<T: ValueTypes> Debug for AttributeRef<'_, T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::String(arg0) => f.debug_tuple("String").field(arg0).finish(),
            Self::Bool(arg0) => f.debug_tuple("Bool").field(arg0).finish(),
            Self::Int(arg0) => f.debug_tuple("Int").field(arg0).finish(),
            Self::Float(arg0) => f.debug_tuple("Float").field(arg0).finish(),
            Self::Bytes(arg0) => f.debug_tuple("Bytes").field(arg0).finish(),
            Self::Array(arg0) => f.debug_tuple("Array").field(arg0).finish(),
            Self::KeyValueList(arg0) => f.debug_tuple("KeyValueList").field(arg0).finish(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type V = AttributeValue<StringData>;
    type Map = HashMap<String, V>;

    fn str_value(s: &str) -> V {
        V::String(s.to_owned())
    }

    #[cfg_attr(miri, ignore = "pure f64 to i64 conversion; no unsafe in path")]
    #[test]
    fn exact_i64_conversion() {
        assert_eq!(f64_to_exact_i64(-3.0), Some(-3));
        assert_eq!(f64_to_exact_i64(3.5), None);
        assert_eq!(f64_to_exact_i64(f64::NAN), None);
        assert_eq!(f64_to_exact_i64(f64::INFINITY), None);
        // ±2^63 as literals: `powi` is not exact under Miri.
        assert_eq!(
            f64_to_exact_i64(-9_223_372_036_854_775_808.0),
            Some(i64::MIN)
        );
        assert_eq!(f64_to_exact_i64(9_223_372_036_854_775_808.0), None);
        assert_eq!(V::Int(i64::MAX).as_i64(), Some(i64::MAX));
        assert_eq!(V::Float(2.0).as_i64(), Some(2));
        assert_eq!(str_value("2").as_i64(), None);
    }

    #[cfg_attr(miri, ignore = "pure value formatting; no unsafe in path")]
    #[test]
    fn format_as_string() {
        let cases = [
            (str_value("a b"), "a b"),
            (V::Bool(false), "false"),
            (V::Int(-42), "-42"),
            (V::Float(503.0), "503"),
            (V::Float(-2.5), "-2.5"),
            (V::Float(0.1), "0.1"),
            (V::Float(1e21), "1000000000000000000000"),
            (V::Float(1e-7), "0.0000001"),
            (V::Float(-0.0), "-0"),
            (V::Float(f64::NAN), "NaN"),
            (V::Float(f64::INFINITY), "+Inf"),
            (V::Float(f64::NEG_INFINITY), "-Inf"),
            (V::Bytes(b"200".to_vec()), "200"),
            (V::Bytes(vec![b'a', 0xff, b'b']), "a\u{FFFD}b"),
            (V::Array(vec![]), "[]"),
            (
                V::Array(vec![
                    V::Int(1),
                    V::Array(vec![V::Bool(true), V::Float(2.5)]),
                ]),
                "[1,[true,2.5]]",
            ),
            (V::KeyValueList(Map::new()), "{}"),
            (
                V::KeyValueList(Map::from([(
                    "k".to_owned(),
                    V::Array(vec![str_value("v")]),
                )])),
                "{k=[v]}",
            ),
        ];
        for (value, expected) in cases {
            assert_eq!(value.format_as_string(), expected, "{value:?}");
            assert_eq!(
                AttributeRef::from(&value).format_as_string(),
                expected,
                "{value:?}"
            );
        }
        assert!(matches!(
            str_value("s").format_as_string(),
            Cow::Borrowed("s")
        ));
    }

    #[cfg_attr(miri, ignore = "pure value formatting; no unsafe in path")]
    #[test]
    fn format_as_string_truncated() {
        let values = [
            str_value("aé b"),
            V::Bool(false),
            V::Int(-42),
            V::Float(-2.5),
            V::Bytes(vec![b'a', 0xff, b'b']),
            V::Array(vec![
                V::Int(1),
                str_value("é"),
                V::Array(vec![V::Bool(true), V::Float(2.5)]),
            ]),
            V::KeyValueList(Map::from([(
                "ké".to_owned(),
                V::Array(vec![str_value("v")]),
            )])),
        ];
        for value in values {
            let full = value.format_as_string();
            for max_len in 0..=full.len() + 1 {
                let expected = &full[..full.floor_char_boundary(max_len)];
                let value_ref = AttributeRef::from(&value);
                assert_eq!(
                    value_ref.format_as_string_truncated(max_len),
                    expected,
                    "{value:?} {max_len}"
                );
            }
        }
    }

    #[cfg_attr(miri, ignore = "pure value formatting; no unsafe in path")]
    #[test]
    fn format_as_string_truncated_stops_early() {
        // One shared string referenced many times, as the V1 string table allows.
        let value = V::Array(vec![str_value(&"x".repeat(1 << 10)); 1 << 10]);
        let Cow::Owned(truncated) = AttributeRef::from(&value).format_as_string_truncated(100)
        else {
            panic!("an array is formatted into an owned string");
        };
        assert_eq!(truncated, format!("[{}", "x".repeat(99)));
        // Only the needed prefix of the first element was formatted.
        assert!(truncated.capacity() < 1 << 10, "{}", truncated.capacity());
    }

    #[test]
    fn hash_map_value_map_mut() {
        let mut map = Map::new();
        assert!(ValueMap::is_empty(&map));
        assert_eq!(ValueMapMut::insert(&mut map, "a".into(), V::Int(1)), None);
        assert_eq!(
            ValueMapMut::insert(&mut map, "a".into(), V::Int(2)),
            Some(V::Int(1))
        );
        ValueMapMut::insert(&mut map, "b".into(), str_value("x"));
        assert_eq!(ValueMap::len(&map), 2);
        assert_eq!(ValueMap::get(&map, "a"), Some(&V::Int(2)));

        ValueMapMut::retain(&mut map, |k, v| {
            if let V::Int(i) = v {
                *i += 1;
            }
            k != "b"
        });
        assert!(!ValueMap::contains_key(&map, "b"));
        assert_eq!(ValueMapMut::remove(&mut map, "a"), Some(V::Int(3)));
        assert!(ValueMap::is_empty(&map));
    }

    /// Arbitrary values, with arrays and maps nested up to 3 levels.
    fn arbitrary_value() -> impl proptest::strategy::Strategy<Value = V> {
        use proptest::prelude::{Strategy, any, prop, prop_oneof};
        let leaf = prop_oneof![
            "\\PC{0,20}".prop_map(V::String),
            any::<bool>().prop_map(V::Bool),
            any::<i64>().prop_map(V::Int),
            any::<f64>().prop_map(V::Float),
            prop::collection::vec(any::<u8>(), 0..20).prop_map(V::Bytes),
        ];
        leaf.prop_recursive(3, 32, 4, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..4).prop_map(V::Array),
                prop::collection::hash_map("\\PC{0,4}", inner, 0..4).prop_map(V::KeyValueList),
            ]
        })
    }

    proptest::proptest! {
        #[cfg_attr(miri, ignore = "pure value formatting; no unsafe in path")]
        #[test]
        fn format_as_string_truncated_is_a_bounded_prefix(
            value in arbitrary_value(),
            max_len in 0usize..128,
        ) {
            let full = value.format_as_string();
            let truncated = AttributeRef::from(&value).format_as_string_truncated(max_len);
            proptest::prop_assert!(truncated.len() <= max_len);
            proptest::prop_assert_eq!(&*truncated, &full[..full.floor_char_boundary(max_len)]);
        }
    }
}
