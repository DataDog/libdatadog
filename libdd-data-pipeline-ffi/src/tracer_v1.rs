// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! FFI functions for building native V1 spans and trace chunks, and sending them through the
//! in-process [`TraceExporter`]. V1 counterpart of [`crate::tracer`], with the same conventions.
//!
//! - [`TracerSpanV1`] wraps a V1 `Span<BytesData>`
//! - [`TracerTraceChunksV1`] wraps `Vec<TraceChunk<BytesData>>`, with chunk-level fields.
//!
//! Payload-level metadata comes from the exporter's configuration.

use crate::error::{ExporterError, ExporterErrorCode as ErrorCode};
use crate::ffi_utils::{
    TokioCancellationToken, charslice_to_bytesstring, slice_to_rust_slice, vec_with_capacity_hint,
};
use crate::response::ExporterResponse;
use crate::structured_value::{TracerValueToken, encode_value};
use crate::trace_exporter::TraceExporter;
use crate::tracer::TracerSpanLink;
use crate::{catch_panic, gen_error};
use libdd_tinybytes::{Bytes, BytesString};
use libdd_trace_utils::span::BytesData;
use libdd_trace_utils::span::v1::span_pool::PooledTraceChunks;
use libdd_trace_utils::span::v1::{
    AttributeValueBytes, SpanBytes, SpanEventBytes, SpanKind, SpanLinkBytes, TraceChunkBytes,
};
use libdd_trace_utils::span::vec_map::VecMap;
use libdd_types_ffi::CharSlice;
use libdd_types_ffi::slice::{AsBytes, ByteSlice, Slice};
use std::ptr::NonNull;

type FfiResult<T> = Result<T, Option<Box<ExporterError>>>;
type AttributeMap = VecMap<BytesString, AttributeValueBytes>;

#[inline]
fn trace_id_bytes(high: u64, low: u64) -> [u8; 16] {
    ((u128::from(high) << 64) | u128::from(low)).to_be_bytes()
}

// ---------------------------------------------------------------------------
// TracerSpanV1
// ---------------------------------------------------------------------------

/// Opaque handle wrapping a single V1 `Span<BytesData>`.
pub struct TracerSpanV1(pub(crate) SpanBytes);

/// FFI-safe bundle of scalar fields for creating a [`TracerSpanV1`]. The trace id is set on the
/// chunk (see [`TracerTraceChunkV1Fields`]).
///
/// Passed by reference to [`ddog_tracer_span_v1_new`]. Adding a field changes the struct layout, so
/// callers must rebuild against the matching header.
#[derive(Debug)]
#[repr(C)]
pub struct TracerSpanV1Fields<'a> {
    pub service: CharSlice<'a>,
    pub name: CharSlice<'a>,
    pub resource: CharSlice<'a>,
    pub span_type: CharSlice<'a>,
    pub env: CharSlice<'a>,
    pub version: CharSlice<'a>,
    pub component: CharSlice<'a>,
    pub span_id: u64,
    pub parent_id: u64,
    pub start: i64,
    pub duration: i64,
    pub error: bool,
    /// OpenTelemetry SpanKind wire value: 0 unspecified, 1 internal, 2 server, 3 client,
    /// 4 producer, 5 consumer. Unknown values map to internal.
    pub span_kind: u32,
}

/// Create a new V1 span with all scalar fields set.
///
/// String fields are copied. Attributes, links and events start empty.
///
/// Returns an error if `fields` is null, if any string field is not valid UTF-8, or if any of
/// its slices is malformed.
///
/// # Safety
///
/// `out_handle` must point to valid, writable memory for a `Box<TracerSpanV1>`. All `CharSlice`
/// fields in `fields` must point to valid memory for their stated length.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_tracer_span_v1_new(
    out_handle: NonNull<Box<TracerSpanV1>>,
    fields: Option<&TracerSpanV1Fields>,
) -> Option<Box<ExporterError>> {
    catch_panic!(
        {
            let inner = || -> FfiResult<()> {
                let fields = fields.ok_or_else(|| gen_error!(ErrorCode::InvalidArgument))?;
                let span = SpanBytes {
                    service: charslice_to_bytesstring(fields.service)?,
                    name: charslice_to_bytesstring(fields.name)?,
                    resource: charslice_to_bytesstring(fields.resource)?,
                    r#type: charslice_to_bytesstring(fields.span_type)?,
                    env: charslice_to_bytesstring(fields.env)?,
                    version: charslice_to_bytesstring(fields.version)?,
                    component: charslice_to_bytesstring(fields.component)?,
                    span_id: fields.span_id,
                    parent_id: fields.parent_id,
                    start: fields.start,
                    duration: fields.duration,
                    error: fields.error,
                    span_kind: SpanKind::from(fields.span_kind),
                    ..Default::default()
                };
                // SAFETY: the caller guarantees `out_handle` is valid and writable.
                unsafe { out_handle.as_ptr().write(Box::new(TracerSpanV1(span))) };
                Ok(())
            };
            inner().err().flatten()
        },
        gen_error!(ErrorCode::Panic)
    )
}

/// Free a [`TracerSpanV1`] and all its contents.
///
/// # Safety
///
/// `handle` must have been created by [`ddog_tracer_span_v1_new`] and must not be used after
/// this call.
// allow(ffi-panic-boundary): only drops owned span data (strings, maps, vecs), which cannot panic.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_tracer_span_v1_free(handle: Option<Box<TracerSpanV1>>) {
    drop(handle);
}

// ---------------------------------------------------------------------------
// Attributes (shared by spans and chunks)
// ---------------------------------------------------------------------------

#[inline]
fn insert_attribute(
    attributes: Option<&mut AttributeMap>,
    key: CharSlice,
    value: impl FnOnce() -> FfiResult<AttributeValueBytes>,
) -> Option<Box<ExporterError>> {
    let inner = || -> FfiResult<()> {
        let attributes = attributes.ok_or_else(|| gen_error!(ErrorCode::InvalidArgument))?;
        let key = charslice_to_bytesstring(key)?;
        let value = value()?;
        // VecMap keeps the last write for a duplicated key once deduped at encode time.
        attributes.insert(key, value);
        Ok(())
    };
    inner().err().flatten()
}

fn string_value(value: CharSlice) -> FfiResult<AttributeValueBytes> {
    charslice_to_bytesstring(value).map(AttributeValueBytes::String)
}

fn bytes_value(value: ByteSlice) -> FfiResult<AttributeValueBytes> {
    value
        .try_as_bytes()
        .map(|b| AttributeValueBytes::Bytes(Bytes::copy_from_slice(b)))
        .map_err(|_| gen_error!(ErrorCode::InvalidArgument))
}

fn structured_value(tokens: Slice<TracerValueToken<'_>>) -> FfiResult<AttributeValueBytes> {
    encode_value(tokens)
        .map(|v| AttributeValueBytes::Bytes(Bytes::from(v)))
        .map_err(Some)
}

fn span_attributes(span: Option<&mut TracerSpanV1>) -> Option<&mut AttributeMap> {
    span.map(|s| &mut s.0.attributes)
}

/// Add or overwrite a string attribute on the span (the V1 equivalent of a v0.4 `meta` tag).
/// The key and value are copied.
///
/// # Safety
///
/// `span` must be a valid `TracerSpanV1` or null. Slices must point to valid memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_tracer_span_v1_set_attr_string(
    span: Option<&mut TracerSpanV1>,
    key: CharSlice,
    value: CharSlice,
) -> Option<Box<ExporterError>> {
    catch_panic!(
        insert_attribute(span_attributes(span), key, || string_value(value)),
        gen_error!(ErrorCode::Panic)
    )
}

/// Add or overwrite a floating-point attribute on the span (the V1 equivalent of a v0.4
/// `metrics` entry).
///
/// # Safety
///
/// `span` must be a valid `TracerSpanV1` or null. `key` must point to valid memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_tracer_span_v1_set_attr_double(
    span: Option<&mut TracerSpanV1>,
    key: CharSlice,
    value: f64,
) -> Option<Box<ExporterError>> {
    catch_panic!(
        insert_attribute(span_attributes(span), key, || Ok(
            AttributeValueBytes::Float(value)
        )),
        gen_error!(ErrorCode::Panic)
    )
}

/// Add or overwrite a signed integer attribute on the span.
///
/// # Safety
///
/// `span` must be a valid `TracerSpanV1` or null. `key` must point to valid memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_tracer_span_v1_set_attr_int(
    span: Option<&mut TracerSpanV1>,
    key: CharSlice,
    value: i64,
) -> Option<Box<ExporterError>> {
    catch_panic!(
        insert_attribute(span_attributes(span), key, || Ok(AttributeValueBytes::Int(
            value
        ))),
        gen_error!(ErrorCode::Panic)
    )
}

/// Add or overwrite a boolean attribute on the span.
///
/// # Safety
///
/// `span` must be a valid `TracerSpanV1` or null. `key` must point to valid memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_tracer_span_v1_set_attr_bool(
    span: Option<&mut TracerSpanV1>,
    key: CharSlice,
    value: bool,
) -> Option<Box<ExporterError>> {
    catch_panic!(
        insert_attribute(span_attributes(span), key, || Ok(
            AttributeValueBytes::Bool(value)
        )),
        gen_error!(ErrorCode::Panic)
    )
}

/// Add or overwrite an opaque bytes attribute on the span (the V1 equivalent of a v0.4
/// `meta_struct` blob). The bytes are copied and not interpreted.
///
/// # Safety
///
/// `span` must be a valid `TracerSpanV1` or null. Slices must point to valid memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_tracer_span_v1_set_attr_bytes(
    span: Option<&mut TracerSpanV1>,
    key: CharSlice,
    value: ByteSlice,
) -> Option<Box<ExporterError>> {
    catch_panic!(
        insert_attribute(span_attributes(span), key, || bytes_value(value)),
        gen_error!(ErrorCode::Panic)
    )
}

/// Encode structured-value tokens to MessagePack and store them as a bytes attribute on the
/// span (the V1 equivalent of [`crate::tracer::ddog_tracer_span_set_meta_struct`]). The span is
/// unchanged on failure.
///
/// # Safety
///
/// `span` must be a valid `TracerSpanV1` or null. `tokens` and every byte slice they reference
/// must remain valid for this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_tracer_span_v1_set_attr_structured(
    span: Option<&mut TracerSpanV1>,
    key: CharSlice,
    tokens: Slice<TracerValueToken<'_>>,
) -> Option<Box<ExporterError>> {
    catch_panic!(
        insert_attribute(span_attributes(span), key, || structured_value(tokens)),
        gen_error!(ErrorCode::Panic)
    )
}

// ---------------------------------------------------------------------------
// Links
// ---------------------------------------------------------------------------

fn convert_link(link: &TracerSpanLink) -> FfiResult<SpanLinkBytes> {
    let attributes = link
        .attributes
        .try_as_slice()
        .map_err(|_| gen_error!(ErrorCode::InvalidArgument))?;
    let mut converted = VecMap::with_capacity(attributes.len());
    for attribute in attributes {
        converted.insert(
            charslice_to_bytesstring(attribute.key)?,
            string_value(attribute.value)?,
        );
    }
    Ok(SpanLinkBytes {
        trace_id: trace_id_bytes(link.trace_id_high, link.trace_id_low),
        span_id: link.span_id,
        attributes: converted,
        tracestate: charslice_to_bytesstring(link.tracestate)?,
        flags: link.flags,
    })
}

/// Replace all span links in one atomic operation, reusing the v0.4 [`TracerSpanLink`] type.
///
/// Everything is copied before this function returns. If any slice or string is invalid, the
/// span's existing links are unchanged. Link order is preserved.
///
/// # Safety
///
/// `span` must be a valid `TracerSpanV1` or null. All slices must point to valid memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_tracer_span_v1_set_links(
    span: Option<&mut TracerSpanV1>,
    links: Slice<TracerSpanLink>,
) -> Option<Box<ExporterError>> {
    catch_panic!(
        {
            let inner = || -> FfiResult<()> {
                let span = span.ok_or_else(|| gen_error!(ErrorCode::InvalidArgument))?;
                let converted = slice_to_rust_slice(links)?
                    .iter()
                    .map(convert_link)
                    .collect::<FfiResult<_>>()?;
                span.0.span_links = converted;
                Ok(())
            };
            inner().err().flatten()
        },
        gen_error!(ErrorCode::Panic)
    )
}

// ---------------------------------------------------------------------------
// Span events
// ---------------------------------------------------------------------------

/// Opaque, owned V1 span event under construction. Attach it to a span with
/// [`ddog_tracer_span_v1_add_event`].
pub struct TracerSpanEventV1(pub(crate) SpanEventBytes);

/// Create a detached V1 span event. The name is copied.
///
/// Returns an error if `name` is not valid UTF-8 or is malformed.
///
/// # Safety
///
/// `out_handle` must point to valid, writable memory for a `Box<TracerSpanEventV1>`. `name` must
/// point to valid memory for its stated length.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_tracer_span_event_v1_new(
    out_handle: NonNull<Box<TracerSpanEventV1>>,
    name: CharSlice,
    time_unix_nano: u64,
) -> Option<Box<ExporterError>> {
    catch_panic!(
        match charslice_to_bytesstring(name) {
            Ok(name) => {
                let event = SpanEventBytes {
                    time_unix_nano,
                    name,
                    attributes: VecMap::new(),
                };
                // SAFETY: the caller guarantees `out_handle` is valid and writable.
                unsafe {
                    out_handle
                        .as_ptr()
                        .write(Box::new(TracerSpanEventV1(event)))
                };
                None
            }
            Err(e) => e,
        },
        gen_error!(ErrorCode::Panic)
    )
}

/// Free a detached V1 span event. Only needed for an event that is never attached to a span.
///
/// # Safety
///
/// `handle` must have been created by [`ddog_tracer_span_event_v1_new`] and must not be used
/// after this call.
// allow(ffi-panic-boundary): only drops owned event data (strings, maps, vecs), which cannot panic.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_tracer_span_event_v1_free(handle: Option<Box<TracerSpanEventV1>>) {
    drop(handle);
}

fn event_attributes(event: Option<&mut TracerSpanEventV1>) -> Option<&mut AttributeMap> {
    event.map(|e| &mut e.0.attributes)
}

fn array_value<T: Copy>(
    values: Slice<T>,
    to_value: fn(T) -> AttributeValueBytes,
) -> FfiResult<AttributeValueBytes> {
    let values = slice_to_rust_slice(values)?;
    Ok(AttributeValueBytes::Array(
        values.iter().copied().map(to_value).collect(),
    ))
}

/// Add or overwrite a string event attribute. The key and value are copied.
///
/// # Safety
///
/// `event` must be a valid `TracerSpanEventV1` or null. Slices must point to valid memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_tracer_span_event_v1_set_string(
    event: Option<&mut TracerSpanEventV1>,
    key: CharSlice,
    value: CharSlice,
) -> Option<Box<ExporterError>> {
    catch_panic!(
        insert_attribute(event_attributes(event), key, || string_value(value)),
        gen_error!(ErrorCode::Panic)
    )
}

/// Add or overwrite a boolean event attribute.
///
/// # Safety
///
/// `event` must be a valid `TracerSpanEventV1` or null. `key` must point to valid memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_tracer_span_event_v1_set_bool(
    event: Option<&mut TracerSpanEventV1>,
    key: CharSlice,
    value: bool,
) -> Option<Box<ExporterError>> {
    catch_panic!(
        insert_attribute(event_attributes(event), key, || Ok(
            AttributeValueBytes::Bool(value)
        )),
        gen_error!(ErrorCode::Panic)
    )
}

/// Add or overwrite a signed integer event attribute.
///
/// # Safety
///
/// `event` must be a valid `TracerSpanEventV1` or null. `key` must point to valid memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_tracer_span_event_v1_set_int(
    event: Option<&mut TracerSpanEventV1>,
    key: CharSlice,
    value: i64,
) -> Option<Box<ExporterError>> {
    catch_panic!(
        insert_attribute(event_attributes(event), key, || Ok(
            AttributeValueBytes::Int(value)
        )),
        gen_error!(ErrorCode::Panic)
    )
}

/// Add or overwrite a floating-point event attribute.
///
/// # Safety
///
/// `event` must be a valid `TracerSpanEventV1` or null. `key` must point to valid memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_tracer_span_event_v1_set_double(
    event: Option<&mut TracerSpanEventV1>,
    key: CharSlice,
    value: f64,
) -> Option<Box<ExporterError>> {
    catch_panic!(
        insert_attribute(event_attributes(event), key, || Ok(
            AttributeValueBytes::Float(value)
        )),
        gen_error!(ErrorCode::Panic)
    )
}

/// Add or overwrite a string array event attribute. The key and values are copied; the event is
/// unchanged if any value is invalid.
///
/// # Safety
///
/// `event` must be a valid `TracerSpanEventV1` or null. Slices must point to valid memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_tracer_span_event_v1_set_string_array(
    event: Option<&mut TracerSpanEventV1>,
    key: CharSlice,
    values: Slice<CharSlice>,
) -> Option<Box<ExporterError>> {
    catch_panic!(
        insert_attribute(event_attributes(event), key, || {
            slice_to_rust_slice(values)?
                .iter()
                .map(|v| string_value(*v))
                .collect::<FfiResult<_>>()
                .map(AttributeValueBytes::Array)
        }),
        gen_error!(ErrorCode::Panic)
    )
}

/// Add or overwrite a boolean array event attribute.
///
/// # Safety
///
/// `event` must be a valid `TracerSpanEventV1` or null. Slices must point to valid memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_tracer_span_event_v1_set_bool_array(
    event: Option<&mut TracerSpanEventV1>,
    key: CharSlice,
    values: Slice<bool>,
) -> Option<Box<ExporterError>> {
    catch_panic!(
        insert_attribute(event_attributes(event), key, || array_value(
            values,
            AttributeValueBytes::Bool
        )),
        gen_error!(ErrorCode::Panic)
    )
}

/// Add or overwrite a signed integer array event attribute.
///
/// # Safety
///
/// `event` must be a valid `TracerSpanEventV1` or null. Slices must point to valid memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_tracer_span_event_v1_set_int_array(
    event: Option<&mut TracerSpanEventV1>,
    key: CharSlice,
    values: Slice<i64>,
) -> Option<Box<ExporterError>> {
    catch_panic!(
        insert_attribute(event_attributes(event), key, || array_value(
            values,
            AttributeValueBytes::Int
        )),
        gen_error!(ErrorCode::Panic)
    )
}

/// Add or overwrite a floating-point array event attribute.
///
/// # Safety
///
/// `event` must be a valid `TracerSpanEventV1` or null. Slices must point to valid memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_tracer_span_event_v1_set_double_array(
    event: Option<&mut TracerSpanEventV1>,
    key: CharSlice,
    values: Slice<f64>,
) -> Option<Box<ExporterError>> {
    catch_panic!(
        insert_attribute(event_attributes(event), key, || array_value(
            values,
            AttributeValueBytes::Float
        )),
        gen_error!(ErrorCode::Panic)
    )
}

/// Attach a completed event to a V1 span, consuming the event.
///
/// A non-null `event` is always consumed, including on error; the span is unchanged on error.
///
/// # Safety
///
/// `span` must be a valid `TracerSpanV1` or null. `event` must not be used after this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_tracer_span_v1_add_event(
    span: Option<&mut TracerSpanV1>,
    event: Option<Box<TracerSpanEventV1>>,
) -> Option<Box<ExporterError>> {
    catch_panic!(
        match (span, event) {
            (Some(span), Some(event)) => {
                span.0.span_events.push(event.0);
                None
            }
            _ => gen_error!(ErrorCode::InvalidArgument),
        },
        gen_error!(ErrorCode::Panic)
    )
}

// ---------------------------------------------------------------------------
// TracerTraceChunksV1
// ---------------------------------------------------------------------------

/// Opaque handle wrapping `Vec<TraceChunk<BytesData>>`, a list of V1 trace chunks.
pub struct TracerTraceChunksV1(pub(crate) Vec<TraceChunkBytes>);

impl TracerTraceChunksV1 {
    pub(crate) fn into_pooled(self) -> PooledTraceChunks<'static, BytesData> {
        PooledTraceChunks::unpooled(self.0)
    }
}

/// FFI-safe bundle of chunk-level fields for [`ddog_tracer_trace_chunks_v1_begin_chunk`].
#[derive(Debug)]
#[repr(C)]
pub struct TracerTraceChunkV1Fields<'a> {
    pub trace_id_low: u64,
    pub trace_id_high: u64,
    /// Sampling priority, only sent when `has_priority` is true.
    pub priority: i32,
    pub has_priority: bool,
    /// Trace origin (e.g. `synthetics`); empty when unset.
    pub origin: CharSlice<'a>,
    /// Sampling mechanism (decision maker), only sent when `has_sampling_mechanism` is true.
    pub sampling_mechanism: u32,
    pub has_sampling_mechanism: bool,
    /// Hint for the expected number of spans in the chunk; 0 if unknown.
    pub span_capacity: usize,
}

/// Create a new empty V1 trace chunks container.
///
/// `capacity` is a hint for the expected number of chunks; pass 0 if unknown.
///
/// # Safety
///
/// `out_handle` must point to valid, writable memory for a `Box<TracerTraceChunksV1>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_tracer_trace_chunks_v1_new(
    capacity: usize,
    out_handle: NonNull<Box<TracerTraceChunksV1>>,
) -> Option<Box<ExporterError>> {
    catch_panic!(
        {
            let chunks = TracerTraceChunksV1(vec_with_capacity_hint(capacity));
            // SAFETY: the caller guarantees `out_handle` is valid and writable.
            unsafe { out_handle.as_ptr().write(Box::new(chunks)) };
            None
        },
        gen_error!(ErrorCode::Panic)
    )
}

/// Free a V1 trace chunks container and all its contents.
///
/// # Safety
///
/// `handle` must have been created by [`ddog_tracer_trace_chunks_v1_new`] and must not be used
/// after this call.
// allow(ffi-panic-boundary): only drops owned chunk data (strings, maps, vecs), which cannot panic.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_tracer_trace_chunks_v1_free(
    handle: Option<Box<TracerTraceChunksV1>>,
) {
    drop(handle);
}

/// Start a new chunk (trace) inside the container.
///
/// Subsequent [`ddog_tracer_trace_chunks_v1_push_span`] and
/// `ddog_tracer_trace_chunks_v1_set_attr_*` calls apply to this chunk until the next
/// `begin_chunk` call. The container is unchanged on error.
///
/// # Safety
///
/// `handle` must be a valid `TracerTraceChunksV1` or null. `fields.origin` must point to valid
/// memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_tracer_trace_chunks_v1_begin_chunk(
    handle: Option<&mut TracerTraceChunksV1>,
    fields: Option<&TracerTraceChunkV1Fields>,
) -> Option<Box<ExporterError>> {
    catch_panic!(
        {
            let inner = || -> FfiResult<()> {
                let (Some(chunks), Some(fields)) = (handle, fields) else {
                    return Err(gen_error!(ErrorCode::InvalidArgument));
                };
                chunks.0.push(TraceChunkBytes {
                    trace_id: trace_id_bytes(fields.trace_id_high, fields.trace_id_low),
                    priority: fields.has_priority.then_some(fields.priority),
                    origin: charslice_to_bytesstring(fields.origin)?,
                    sampling_mechanism: fields
                        .has_sampling_mechanism
                        .then_some(fields.sampling_mechanism),
                    spans: vec_with_capacity_hint(fields.span_capacity),
                    ..Default::default()
                });
                Ok(())
            };
            inner().err().flatten()
        },
        gen_error!(ErrorCode::Panic)
    )
}

fn current_chunk_attributes(handle: Option<&mut TracerTraceChunksV1>) -> Option<&mut AttributeMap> {
    handle?.0.last_mut().map(|c| &mut c.attributes)
}

/// Add or overwrite a string attribute on the current chunk (trace-level tag).
///
/// Origin (`_dd.origin`), sampling priority (`_sampling_priority_v1`) and decision maker
/// (`_dd.p.dm`) have dedicated fields: set them through [`TracerTraceChunkV1Fields`], not as
/// attributes.
///
/// Returns `InvalidArgument` if no chunk has been started.
///
/// # Safety
///
/// `handle` must be a valid `TracerTraceChunksV1` or null. Slices must point to valid memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_tracer_trace_chunks_v1_set_attr_string(
    handle: Option<&mut TracerTraceChunksV1>,
    key: CharSlice,
    value: CharSlice,
) -> Option<Box<ExporterError>> {
    catch_panic!(
        insert_attribute(current_chunk_attributes(handle), key, || string_value(
            value
        )),
        gen_error!(ErrorCode::Panic)
    )
}

/// Add or overwrite a floating-point attribute on the current chunk (trace-level metric).
///
/// Origin (`_dd.origin`), sampling priority (`_sampling_priority_v1`) and decision maker
/// (`_dd.p.dm`) have dedicated fields: set them through [`TracerTraceChunkV1Fields`], not as
/// attributes.
///
/// Returns `InvalidArgument` if no chunk has been started.
///
/// # Safety
///
/// `handle` must be a valid `TracerTraceChunksV1` or null. `key` must point to valid memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_tracer_trace_chunks_v1_set_attr_double(
    handle: Option<&mut TracerTraceChunksV1>,
    key: CharSlice,
    value: f64,
) -> Option<Box<ExporterError>> {
    catch_panic!(
        insert_attribute(current_chunk_attributes(handle), key, || Ok(
            AttributeValueBytes::Float(value)
        )),
        gen_error!(ErrorCode::Panic)
    )
}

/// Move a span into the current (last) chunk, consuming the span.
///
/// A non-null `span` is always consumed, including on error. Returns `InvalidArgument` if no
/// chunk has been started.
///
/// # Safety
///
/// `handle` must be a valid `TracerTraceChunksV1` or null. `span` must not be used after this
/// call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_tracer_trace_chunks_v1_push_span(
    handle: Option<&mut TracerTraceChunksV1>,
    span: Option<Box<TracerSpanV1>>,
) -> Option<Box<ExporterError>> {
    catch_panic!(
        match (handle.and_then(|c| c.0.last_mut()), span) {
            (Some(chunk), Some(span)) => {
                chunk.spans.push(span.0);
                None
            }
            _ => gen_error!(ErrorCode::InvalidArgument),
        },
        gen_error!(ErrorCode::Panic)
    )
}

// ---------------------------------------------------------------------------
// Send
// ---------------------------------------------------------------------------

/// Send V1 trace chunks through a [`TraceExporter`], consuming the chunks.
///
/// Computes stats, serializes and sends to the agent with retries. The chunks are encoded as V1
/// (`/v1.0/traces`) only when the exporter was built with V1 output
/// (`ddog_trace_exporter_builder_enable_v1_protocol`) and the agent advertises `/v1.0/traces`;
/// otherwise they are downgraded to v0.4 at serialization time.
///
/// When `cancel` is non-null, cancelling that token aborts the in-flight request; see
/// `ddog_trace_exporter_cancel_token_cancel`.
///
/// On success, if `response_out` is non-null, a heap-allocated [`ExporterResponse`] is written
/// there. The caller owns it and must free it with `ddog_trace_exporter_response_free`.
///
/// # Safety
///
/// * `chunks` is consumed on every return path and must not be used after this call.
/// * If `response_out` is non-null it must point to valid writable memory for a
///   `Box<ExporterResponse>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_trace_exporter_send_trace_chunks_v1(
    exporter: Option<&TraceExporter>,
    chunks: Option<Box<TracerTraceChunksV1>>,
    response_out: Option<NonNull<Box<ExporterResponse>>>,
    cancel: Option<&TokioCancellationToken>,
) -> Option<Box<ExporterError>> {
    catch_panic!(
        {
            let (Some(exporter), Some(chunks)) = (exporter, chunks) else {
                return gen_error!(ErrorCode::InvalidArgument);
            };
            match exporter.send_trace_chunks_v1(chunks.into_pooled(), cancel) {
                Ok(resp) => {
                    if let Some(out) = response_out {
                        // SAFETY: the caller guarantees `response_out` is valid and writable.
                        unsafe { out.as_ptr().write(Box::new(ExporterResponse::from(resp))) };
                    }
                    None
                }
                Err(e) => Some(Box::new(ExporterError::from(e))),
            }
        },
        gen_error!(ErrorCode::Panic)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tracer::TracerSpanLinkAttribute;
    use std::mem::MaybeUninit;

    fn cs(s: &str) -> CharSlice<'_> {
        CharSlice::from_bytes(s.as_bytes())
    }

    fn fields<'a>() -> TracerSpanV1Fields<'a> {
        TracerSpanV1Fields {
            service: cs("svc"),
            name: cs("web.request"),
            resource: cs("GET /"),
            span_type: cs("web"),
            env: cs("prod"),
            version: cs("1.2.3"),
            component: cs("rack"),
            span_id: 2,
            parent_id: 1,
            start: 100,
            duration: 50,
            error: true,
            span_kind: 2,
        }
    }

    fn new_span(fields: &TracerSpanV1Fields) -> Box<TracerSpanV1> {
        let mut handle = MaybeUninit::<Box<TracerSpanV1>>::uninit();
        let out = NonNull::new(handle.as_mut_ptr()).unwrap();
        let err = unsafe { ddog_tracer_span_v1_new(out, Some(fields)) };
        assert!(err.is_none());
        unsafe { handle.assume_init() }
    }

    fn new_chunks() -> Box<TracerTraceChunksV1> {
        let mut handle = MaybeUninit::<Box<TracerTraceChunksV1>>::uninit();
        let out = NonNull::new(handle.as_mut_ptr()).unwrap();
        assert!(unsafe { ddog_tracer_trace_chunks_v1_new(0, out) }.is_none());
        unsafe { handle.assume_init() }
    }

    fn chunk_fields<'a>() -> TracerTraceChunkV1Fields<'a> {
        TracerTraceChunkV1Fields {
            trace_id_low: 0xdead,
            trace_id_high: 1,
            priority: 2,
            has_priority: true,
            origin: cs("synthetics"),
            sampling_mechanism: 3,
            has_sampling_mechanism: true,
            span_capacity: 1,
        }
    }

    // Field values, attributes, links and events are checked on the wire by
    // `send_encodes_v1_payload_when_agent_supports_it`; these cover what never reaches it.

    #[test]
    fn null_handles_and_invalid_input_are_rejected() {
        let mut handle = MaybeUninit::<Box<TracerSpanV1>>::uninit();
        let out = NonNull::new(handle.as_mut_ptr()).unwrap();
        let err = unsafe { ddog_tracer_span_v1_new(out, None) }.unwrap();
        assert_eq!(err.code, ErrorCode::InvalidArgument);

        let bad = [0xff_u8, 0xfe];
        let mut f = fields();
        f.service = CharSlice::from_bytes(&bad);
        let err = unsafe { ddog_tracer_span_v1_new(out, Some(&f)) }.unwrap();
        assert_eq!(err.code, ErrorCode::InvalidInput);

        unsafe {
            let err = ddog_tracer_span_v1_set_attr_string(None, cs("k"), cs("v")).unwrap();
            assert_eq!(err.code, ErrorCode::InvalidArgument);

            let mut chunks = new_chunks();
            let err = ddog_tracer_trace_chunks_v1_begin_chunk(Some(&mut chunks), None).unwrap();
            assert_eq!(err.code, ErrorCode::InvalidArgument);
            // No chunk started yet: pushing (which still consumes the span) and chunk attributes
            // are rejected.
            let span = new_span(&fields());
            let err = ddog_tracer_trace_chunks_v1_push_span(Some(&mut chunks), Some(span)).unwrap();
            assert_eq!(err.code, ErrorCode::InvalidArgument);
            let err =
                ddog_tracer_trace_chunks_v1_set_attr_string(Some(&mut chunks), cs("k"), cs("v"))
                    .unwrap();
            assert_eq!(err.code, ErrorCode::InvalidArgument);
            assert!(chunks.0.is_empty());

            // add_event rejects a null span (still consuming the event) and a null event.
            let mut event = MaybeUninit::<Box<TracerSpanEventV1>>::uninit();
            let out = NonNull::new(event.as_mut_ptr()).unwrap();
            assert!(ddog_tracer_span_event_v1_new(out, cs("e"), 1).is_none());
            let err = ddog_tracer_span_v1_add_event(None, Some(event.assume_init())).unwrap();
            assert_eq!(err.code, ErrorCode::InvalidArgument);
            let mut span = new_span(&fields());
            let err = ddog_tracer_span_v1_add_event(Some(&mut span), None).unwrap();
            assert_eq!(err.code, ErrorCode::InvalidArgument);
            assert!(span.0.span_events.is_empty());

            // Event name and string array values are validated; the event is unchanged on error.
            let mut event = MaybeUninit::<Box<TracerSpanEventV1>>::uninit();
            let out = NonNull::new(event.as_mut_ptr()).unwrap();
            let err = ddog_tracer_span_event_v1_new(out, CharSlice::from_bytes(&bad), 1).unwrap();
            assert_eq!(err.code, ErrorCode::InvalidInput);
            assert!(ddog_tracer_span_event_v1_new(out, cs("e"), 1).is_none());
            let mut event = event.assume_init();
            let values = [cs("ok"), CharSlice::from_bytes(&bad)];
            let err = ddog_tracer_span_event_v1_set_string_array(
                Some(&mut event),
                cs("arr"),
                Slice::from(&values[..]),
            )
            .unwrap();
            assert_eq!(err.code, ErrorCode::InvalidInput);
            assert!(event.0.attributes.is_empty());

            // A structured value that fails to encode leaves the span unchanged.
            let invalid = [TracerValueToken {
                kind: 255,
                bool_value: 0,
                child_count: 0,
                i64_value: 0,
                u64_value: 0,
                f64_value: 0.0,
                bytes: ByteSlice::empty(),
            }];
            let err = ddog_tracer_span_v1_set_attr_structured(
                Some(&mut span),
                cs("k"),
                Slice::from(&invalid[..]),
            );
            assert!(err.is_some());
            assert!(span.0.attributes.is_empty());

            // An invalid origin fails begin_chunk without adding a chunk.
            let mut bad_origin = chunk_fields();
            bad_origin.origin = CharSlice::from_bytes(&bad);
            let err = ddog_tracer_trace_chunks_v1_begin_chunk(Some(&mut chunks), Some(&bad_origin))
                .unwrap();
            assert_eq!(err.code, ErrorCode::InvalidInput);
            assert!(chunks.0.is_empty());
        }
    }

    #[test]
    fn chunk_optional_fields_can_be_unset() {
        let mut chunks = new_chunks();
        let mut unset = chunk_fields();
        unset.has_priority = false;
        unset.has_sampling_mechanism = false;
        unset.origin = cs("");
        unsafe {
            assert!(
                ddog_tracer_trace_chunks_v1_begin_chunk(Some(&mut chunks), Some(&unset)).is_none()
            );
        }
        let chunk = &chunks.0[0];
        assert_eq!((chunk.priority, chunk.sampling_mechanism), (None, None));
        assert!(chunk.origin.as_str().is_empty());
    }

    #[test]
    fn push_and_attributes_target_the_last_chunk() {
        let mut chunks = new_chunks();
        let mut second_fields = chunk_fields();
        second_fields.trace_id_low = 0xbeef;
        unsafe {
            for (chunk_f, key, span_id) in
                [(chunk_fields(), "first", 1), (second_fields, "second", 2)]
            {
                assert!(
                    ddog_tracer_trace_chunks_v1_begin_chunk(Some(&mut chunks), Some(&chunk_f))
                        .is_none()
                );
                assert!(
                    ddog_tracer_trace_chunks_v1_set_attr_string(
                        Some(&mut chunks),
                        cs(key),
                        cs("v")
                    )
                    .is_none()
                );
                let mut f = fields();
                f.span_id = span_id;
                assert!(
                    ddog_tracer_trace_chunks_v1_push_span(Some(&mut chunks), Some(new_span(&f)))
                        .is_none()
                );
            }
        }
        let [first, second] = &chunks.0[..] else {
            panic!("expected two chunks, got {}", chunks.0.len());
        };
        let span_ids = |c: &TraceChunkBytes| c.spans.iter().map(|s| s.span_id).collect::<Vec<_>>();
        assert_eq!(span_ids(first), [1]);
        assert_eq!(span_ids(second), [2]);
        assert!(first.attributes.contains_key("first") && !first.attributes.contains_key("second"));
        assert!(
            second.attributes.contains_key("second") && !second.attributes.contains_key("first")
        );
        assert_eq!(u128::from_be_bytes(second.trace_id) & 0xffff, 0xbeef);
    }

    // Capacity overflow panics inside the FFI call; with `catch_panic` it must come back as a
    // `Panic` error instead of aborting the process (mirrors the v0.4 tests).
    #[cfg(all(feature = "catch_panic", panic = "unwind"))]
    #[test]
    fn trace_chunks_new_with_overflow_capacity_returns_panic_error() {
        let mut handle = MaybeUninit::<Box<TracerTraceChunksV1>>::uninit();
        let out = NonNull::new(handle.as_mut_ptr()).unwrap();
        let err = unsafe { ddog_tracer_trace_chunks_v1_new(usize::MAX, out) }.unwrap();
        assert_eq!(err.code, ErrorCode::Panic);
    }

    #[cfg(all(feature = "catch_panic", panic = "unwind"))]
    #[test]
    fn begin_chunk_with_overflow_capacity_returns_panic_error() {
        let mut chunks = new_chunks();
        let mut fields = chunk_fields();
        fields.span_capacity = usize::MAX;
        let err =
            unsafe { ddog_tracer_trace_chunks_v1_begin_chunk(Some(&mut chunks), Some(&fields)) }
                .unwrap();
        assert_eq!(err.code, ErrorCode::Panic);
        assert!(chunks.0.is_empty());
    }

    // A capacity hint is advisory: a huge one that would not overflow must not make the
    // allocator abort the host process.
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn trace_chunks_v1_accept_large_capacity_hints() {
        const LARGE_HINT: usize = 1 << 40;
        let mut handle = MaybeUninit::<Box<TracerTraceChunksV1>>::uninit();
        let out = NonNull::new(handle.as_mut_ptr()).unwrap();
        let err = unsafe { ddog_tracer_trace_chunks_v1_new(LARGE_HINT, out) };
        assert!(err.is_none());
        let mut chunks = unsafe { handle.assume_init() };

        let mut fields = chunk_fields();
        fields.span_capacity = LARGE_HINT;
        let err =
            unsafe { ddog_tracer_trace_chunks_v1_begin_chunk(Some(&mut chunks), Some(&fields)) };
        assert!(err.is_none());
        assert_eq!(chunks.0.len(), 1);
        unsafe { ddog_tracer_trace_chunks_v1_free(Some(chunks)) };
    }

    #[test]
    fn set_links_replaces_atomically() {
        let mut span = new_span(&fields());
        let link_ids = |span: &TracerSpanV1| -> Vec<u64> {
            span.0.span_links.iter().map(|l| l.span_id).collect()
        };
        let set = |span: &mut TracerSpanV1, links: &[TracerSpanLink]| unsafe {
            ddog_tracer_span_v1_set_links(Some(span), Slice::from(links))
        };

        assert!(set(&mut span, &[link(1, 0), link(2, 0)]).is_none());
        assert_eq!(link_ids(&span), [1, 2]);

        // An invalid entry fails the whole call and leaves the existing links untouched.
        let bad = [0xff_u8, 0xfe];
        let mut invalid = link(4, 0);
        invalid.tracestate = CharSlice::from_bytes(&bad);
        let err = set(&mut span, &[link(3, 0), invalid]).unwrap();
        assert_eq!(err.code, ErrorCode::InvalidInput);
        assert_eq!(link_ids(&span), [1, 2]);

        // Each call replaces all links; an empty slice clears them.
        assert!(set(&mut span, &[link(5, 0)]).is_none());
        assert_eq!(link_ids(&span), [5]);
        assert!(set(&mut span, &[]).is_none());
        assert!(span.0.span_links.is_empty());
    }

    // -----------------------------------------------------------------------------------------
    // End-to-end: send to a mock agent and decode what actually went on the wire.
    //
    // The agent info cache is process-global: these tests rely on nextest's process-per-test
    // isolation.
    // -----------------------------------------------------------------------------------------

    use httpmock::prelude::*;
    /// Bit 31 marks link flags as set (`libdd_trace_model::SPAN_LINK_FLAGS_SET_SENTINEL`); Ruby
    /// sets it in `SpanLink#to_hash` whenever trace flags are known.
    const SPAN_LINK_FLAGS_SET_SENTINEL: u32 = 1 << 31;
    use std::sync::{Arc, Mutex};

    const V1_AND_V04: &str = r#""/v1.0/traces","/v0.4/traces""#;
    const V04_ONLY: &str = r#""/v0.4/traces""#;

    /// A traces endpoint recording the last body it received. Requests are counted with
    /// [`httpmock::Mock::calls`]: httpmock 0.8.0-alpha.1 registers an `is_true` closure under
    /// both its `is_true` and `is_false` matchers, so the closure runs twice per request and only
    /// records the body.
    struct Endpoint {
        mock: httpmock::Mock<'static>,
        last_body: Arc<Mutex<Option<Vec<u8>>>>,
    }

    impl Endpoint {
        fn calls(&self) -> usize {
            self.mock.calls()
        }

        /// The body of the single request this endpoint received.
        fn single_body(&self) -> Vec<u8> {
            assert_eq!(self.calls(), 1, "expected exactly one request");
            self.last_body.lock().unwrap().clone().unwrap()
        }
    }

    struct MockAgent {
        server: &'static MockServer,
        v1: Endpoint,
        v04: Endpoint,
    }

    fn capture(
        path: &'static str,
        server: &'static MockServer,
        status: u16,
        delay: std::time::Duration,
    ) -> Endpoint {
        let last_body = Arc::new(Mutex::new(None));
        let sink = last_body.clone();
        let mock = server.mock(move |when, then| {
            when.method(POST).path(path).is_true(
                move |req: &httpmock::prelude::HttpMockRequest| {
                    *sink.lock().unwrap() = Some(req.body_ref().to_vec());
                    true
                },
            );
            then.status(status)
                .delay(delay)
                .body(r#"{"rate_by_service":{"service:,env:":0.5}}"#);
        });
        Endpoint { mock, last_body }
    }

    fn mock_agent(endpoints: &str, traces_status: u16) -> MockAgent {
        mock_agent_with_delay(endpoints, traces_status, std::time::Duration::ZERO)
    }

    /// Like [`mock_agent`], with traces endpoints answering only after `delay`.
    fn mock_agent_with_delay(
        endpoints: &str,
        traces_status: u16,
        delay: std::time::Duration,
    ) -> MockAgent {
        // Leaked so the endpoints' `Mock<'static>` can live next to it; test-only.
        let server: &'static MockServer = Box::leak(Box::new(MockServer::start()));
        let v1 = capture("/v1.0/traces", server, traces_status, delay);
        let v04 = capture("/v0.4/traces", server, traces_status, delay);
        server.mock(|when, then| {
            when.method(GET).path("/info");
            then.status(200)
                .header("content-type", "application/json")
                .header("datadog-agent-state", "1")
                .body(format!(r#"{{"version":"1","endpoints":[{endpoints}]}}"#));
        });
        MockAgent { server, v1, v04 }
    }

    /// Builds an exporter with V1 output enabled and waits until `/info` has been cached.
    fn v1_exporter(agent: &MockAgent) -> Box<TraceExporter> {
        use crate::trace_exporter::builder::ddog_trace_exporter_builder_build;
        use libdd_data_pipeline::trace_exporter::TraceExporterBuilder;
        use libdd_shared_runtime::ForkSafeRuntime;
        use std::time::{Duration, Instant};

        let mut builder = Box::<TraceExporterBuilder<ForkSafeRuntime>>::default();
        builder
            .set_url(&agent.server.url("/"))
            .set_service("svc")
            .set_tracer_version("2.0.0")
            .set_language("ruby")
            .set_language_version("3.3")
            .set_hostname("host-1")
            .enable_v1_protocol();
        let mut exporter = MaybeUninit::<Box<TraceExporter>>::uninit();
        let err = unsafe {
            ddog_trace_exporter_builder_build(
                Some(builder),
                NonNull::new(exporter.as_mut_ptr()).unwrap(),
            )
        };
        assert!(err.is_none(), "build failed: {err:?}");

        let start = Instant::now();
        while libdd_data_pipeline::agent_info::get_agent_info().is_none() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "timeout waiting for /info"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        unsafe { exporter.assume_init() }
    }

    fn free_exporter(exporter: Box<TraceExporter>) {
        unsafe { crate::trace_exporter::ddog_trace_exporter_free(exporter) };
    }

    fn link<'a>(span_id: u64, flags: u32) -> TracerSpanLink<'a> {
        TracerSpanLink {
            trace_id_low: 5,
            trace_id_high: 0,
            span_id,
            attributes: Slice::empty(),
            tracestate: cs(""),
            flags,
        }
    }

    const SAMPLED_LINK_FLAGS: u32 = SPAN_LINK_FLAGS_SET_SENTINEL | 1;

    /// One chunk with a fully decorated root span and a child span: typed, structured and
    /// duplicated attributes, span links covering every flag state, an event, and chunk-level
    /// fields and attributes.
    fn rich_chunks() -> Box<TracerTraceChunksV1> {
        let mut chunks = new_chunks();
        unsafe {
            assert!(
                ddog_tracer_trace_chunks_v1_begin_chunk(Some(&mut chunks), Some(&chunk_fields()))
                    .is_none()
            );
            assert!(
                ddog_tracer_trace_chunks_v1_set_attr_string(
                    Some(&mut chunks),
                    cs("_dd.p.ts"),
                    cs("02")
                )
                .is_none()
            );
            assert!(
                ddog_tracer_trace_chunks_v1_set_attr_double(
                    Some(&mut chunks),
                    cs("_dd.rule_psr"),
                    0.5
                )
                .is_none()
            );

            let mut root_fields = fields();
            root_fields.span_id = 1;
            root_fields.parent_id = 0;
            let mut root = new_span(&root_fields);
            let r = Some(&mut *root);
            assert!(ddog_tracer_span_v1_set_attr_string(r, cs("http.method"), cs("GET")).is_none());
            let r = Some(&mut *root);
            assert!(ddog_tracer_span_v1_set_attr_double(r, cs("_sample_rate"), 0.25).is_none());
            let r = Some(&mut *root);
            assert!(ddog_tracer_span_v1_set_attr_int(r, cs("http.status_code"), 200).is_none());
            let r = Some(&mut *root);
            assert!(ddog_tracer_span_v1_set_attr_bool(r, cs("cached"), true).is_none());
            let r = Some(&mut *root);
            assert!(
                ddog_tracer_span_v1_set_attr_bytes(r, cs("blob"), ByteSlice::from(&[9u8, 8][..]))
                    .is_none()
            );
            // Duplicated keys: the last write must be what goes on the wire.
            let r = Some(&mut *root);
            assert!(ddog_tracer_span_v1_set_attr_string(r, cs("dup"), cs("old")).is_none());
            let r = Some(&mut *root);
            assert!(ddog_tracer_span_v1_set_attr_string(r, cs("dup"), cs("new")).is_none());
            let r = Some(&mut *root);
            assert!(ddog_tracer_span_v1_set_attr_double(r, cs("dup_num"), 1.0).is_none());
            let r = Some(&mut *root);
            assert!(ddog_tracer_span_v1_set_attr_double(r, cs("dup_num"), 2.0).is_none());
            // Structured value: {"a": 1}
            let r = Some(&mut *root);
            assert!(
                ddog_tracer_span_v1_set_attr_structured(
                    r,
                    cs("_dd.stack"),
                    Slice::from(&structured_map_a_1()[..])
                )
                .is_none()
            );

            let link_attrs = [TracerSpanLinkAttribute {
                key: cs("link.kind"),
                value: cs("follows_from"),
            }];
            let mut links = [
                link(10, 0),                            // unknown: no flags set
                link(11, SPAN_LINK_FLAGS_SET_SENTINEL), // known, not sampled
                link(12, SAMPLED_LINK_FLAGS),           // known, sampled
            ];
            links[0].attributes = Slice::from(&link_attrs[..]);
            links[0].tracestate = cs("dd=s:1");
            let r = Some(&mut *root);
            assert!(ddog_tracer_span_v1_set_links(r, Slice::from(&links[..])).is_none());

            let mut event = MaybeUninit::<Box<TracerSpanEventV1>>::uninit();
            let out = NonNull::new(event.as_mut_ptr()).unwrap();
            assert!(ddog_tracer_span_event_v1_new(out, cs("exception"), 77).is_none());
            let mut event = event.assume_init();
            assert!(ddog_tracer_span_event_v1_set_int(Some(&mut event), cs("n"), 3).is_none());
            let values = [cs("a"), cs("b")];
            assert!(
                ddog_tracer_span_event_v1_set_string_array(
                    Some(&mut event),
                    cs("arr"),
                    Slice::from(&values[..])
                )
                .is_none()
            );
            let e = Some(&mut *event);
            assert!(ddog_tracer_span_event_v1_set_bool(e, cs("handled"), true).is_none());
            let e = Some(&mut *event);
            assert!(ddog_tracer_span_event_v1_set_double(e, cs("ratio"), 0.5).is_none());
            let doubles = [1.5, 2.5];
            let e = Some(&mut *event);
            assert!(
                ddog_tracer_span_event_v1_set_double_array(
                    e,
                    cs("doubles"),
                    Slice::from(&doubles[..])
                )
                .is_none()
            );
            let e = Some(&mut *event);
            assert!(ddog_tracer_span_event_v1_set_string(e, cs("message"), cs("boom")).is_none());
            let (ints, bools) = ([1i64, 2], [true, false]);
            let e = Some(&mut *event);
            assert!(
                ddog_tracer_span_event_v1_set_int_array(e, cs("ints"), Slice::from(&ints[..]))
                    .is_none()
            );
            let e = Some(&mut *event);
            assert!(
                ddog_tracer_span_event_v1_set_bool_array(e, cs("bools"), Slice::from(&bools[..]))
                    .is_none()
            );
            assert!(ddog_tracer_span_v1_add_event(Some(&mut root), Some(event)).is_none());

            assert!(ddog_tracer_trace_chunks_v1_push_span(Some(&mut chunks), Some(root)).is_none());

            let mut child_fields = fields();
            child_fields.span_id = 2;
            child_fields.parent_id = 1;
            child_fields.span_kind = 3;
            child_fields.error = false;
            let child = new_span(&child_fields);
            assert!(
                ddog_tracer_trace_chunks_v1_push_span(Some(&mut chunks), Some(child)).is_none()
            );
        }
        chunks
    }

    fn structured_map_a_1() -> [TracerValueToken<'static>; 3] {
        use crate::structured_value::*;
        let token = |kind, child_count, i64_value, bytes: &'static [u8]| TracerValueToken {
            kind,
            bool_value: 0,
            child_count,
            i64_value,
            u64_value: 0,
            f64_value: 0.0,
            bytes: ByteSlice::from(bytes),
        };
        [
            token(DDOG_TRACER_VALUE_MAP, 1, 0, b""),
            token(DDOG_TRACER_VALUE_STRING, 0, 0, b"a"),
            token(DDOG_TRACER_VALUE_I64, 0, 1, b""),
        ]
    }

    fn send(exporter: &TraceExporter, chunks: Box<TracerTraceChunksV1>) {
        let mut response = MaybeUninit::<Box<ExporterResponse>>::uninit();
        let err = unsafe {
            ddog_trace_exporter_send_trace_chunks_v1(
                Some(exporter),
                Some(chunks),
                NonNull::new(response.as_mut_ptr()),
                None,
            )
        };
        assert!(err.is_none(), "send failed: {err:?}");
        let response = unsafe { response.assume_init() };
        let body =
            String::from_utf8_lossy(response.body.as_deref().unwrap_or_default()).into_owned();
        assert!(
            body.contains("rate_by_service"),
            "sampling feedback lost: {body}"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn send_encodes_v1_payload_when_agent_supports_it() {
        let agent = mock_agent(V1_AND_V04, 200);
        let exporter = v1_exporter(&agent);
        send(&exporter, rich_chunks());
        free_exporter(exporter);
        assert_eq!(agent.v04.calls(), 0);

        let body = agent.v1.single_body();
        let (payload, _) =
            libdd_trace_utils::msgpack_decoder::v1::from_bytes(Bytes::from(body)).unwrap();

        // Payload metadata comes from the exporter configuration.
        assert_eq!(payload.language_name.as_str(), "ruby");
        assert_eq!(payload.language_version.as_str(), "3.3");
        assert_eq!(payload.tracer_version.as_str(), "2.0.0");
        assert_eq!(payload.hostname.as_str(), "host-1");

        assert_eq!(payload.chunks.len(), 1);
        let chunk = &payload.chunks[0];
        assert_eq!(u128::from_be_bytes(chunk.trace_id), (1u128 << 64) | 0xdead);
        assert_eq!(chunk.priority, Some(2));
        assert_eq!(chunk.origin.as_str(), "synthetics");
        assert_eq!(chunk.sampling_mechanism, Some(3));
        // The decision maker is only carried by its field, never as a chunk attribute.
        assert!(!chunk.attributes.contains_key("_dd.p.dm"));
        assert_eq!(attr_str(&chunk.attributes, "_dd.p.ts"), Some("02"));
        assert_eq!(attr_f64(&chunk.attributes, "_dd.rule_psr"), Some(0.5));

        assert_eq!(chunk.spans.len(), 2);
        let root = &chunk.spans[0];
        assert_eq!(root.service.as_str(), "svc");
        assert_eq!(root.name.as_str(), "web.request");
        assert_eq!(root.resource.as_str(), "GET /");
        assert_eq!(root.r#type.as_str(), "web");
        assert_eq!(root.env.as_str(), "prod");
        assert_eq!(root.version.as_str(), "1.2.3");
        assert_eq!(root.component.as_str(), "rack");
        assert_eq!(
            (root.span_id, root.parent_id, root.start, root.duration),
            (1, 0, 100, 50)
        );
        assert!(root.error);
        assert_eq!(root.span_kind, SpanKind::Server);

        let a = &root.attributes;
        assert_eq!(attr_str(a, "http.method"), Some("GET"));
        // `_sample_rate` stays on the span, where the agent reads it for stats weighting.
        assert_eq!(attr_f64(a, "_sample_rate"), Some(0.25));
        assert!(matches!(
            a.get("http.status_code"),
            Some(AttributeValueBytes::Int(200))
        ));
        assert!(matches!(
            a.get("cached"),
            Some(AttributeValueBytes::Bool(true))
        ));
        assert!(
            matches!(a.get("blob"), Some(AttributeValueBytes::Bytes(b)) if b.as_ref() == [9, 8])
        );

        // Duplicated keys: exactly one entry on the wire, holding the last write.
        assert_eq!(count_key(a, "dup"), 1);
        assert_eq!(attr_str(a, "dup"), Some("new"));
        assert_eq!(count_key(a, "dup_num"), 1);
        assert_eq!(attr_f64(a, "dup_num"), Some(2.0));

        // Structured value: msgpack-encoded {"a": 1} carried as bytes.
        let Some(AttributeValueBytes::Bytes(stack)) = a.get("_dd.stack") else {
            panic!(
                "structured attribute missing or not bytes: {:?}",
                a.get("_dd.stack")
            );
        };
        let decoded: std::collections::HashMap<String, i64> =
            rmp_serde::from_slice(stack.as_ref()).unwrap();
        assert_eq!(
            decoded,
            std::collections::HashMap::from([("a".to_owned(), 1)])
        );

        // Span link flags are carried as given: unset stays unset, the sentinel is preserved.
        let flags: Vec<(u64, u32)> = root
            .span_links
            .iter()
            .map(|l| (l.span_id, l.flags))
            .collect();
        assert_eq!(
            flags,
            [
                (10, 0),
                (11, SPAN_LINK_FLAGS_SET_SENTINEL),
                (12, SAMPLED_LINK_FLAGS)
            ]
        );
        let first_link = &root.span_links[0];
        assert_eq!(u128::from_be_bytes(first_link.trace_id), 5);
        assert_eq!(first_link.tracestate.as_str(), "dd=s:1");
        assert_eq!(
            attr_str(&first_link.attributes, "link.kind"),
            Some("follows_from")
        );

        let event = &root.span_events[0];
        assert_eq!(
            (event.name.as_str(), event.time_unix_nano),
            ("exception", 77)
        );
        // Every v0.4 event attribute type is converted to the matching V1 value.
        let ev = |k: &str| event.attributes.get(k);
        assert_eq!(ev("n"), Some(&AttributeValueBytes::Int(3)));
        assert_eq!(ev("handled"), Some(&AttributeValueBytes::Bool(true)));
        assert_eq!(ev("ratio"), Some(&AttributeValueBytes::Float(0.5)));
        let string =
            |s: &str| AttributeValueBytes::String(BytesString::from_slice(s.as_bytes()).unwrap());
        assert_eq!(
            ev("arr"),
            Some(&AttributeValueBytes::Array(vec![string("a"), string("b")]))
        );
        assert_eq!(
            ev("doubles"),
            Some(&AttributeValueBytes::Array(vec![
                AttributeValueBytes::Float(1.5),
                AttributeValueBytes::Float(2.5),
            ]))
        );
        assert_eq!(ev("message"), Some(&string("boom")));
        assert_eq!(
            ev("ints"),
            Some(&AttributeValueBytes::Array(vec![
                AttributeValueBytes::Int(1),
                AttributeValueBytes::Int(2),
            ]))
        );
        assert_eq!(
            ev("bools"),
            Some(&AttributeValueBytes::Array(vec![
                AttributeValueBytes::Bool(true),
                AttributeValueBytes::Bool(false),
            ]))
        );
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn send_downgrades_to_v04_when_agent_lacks_v1() {
        let agent = mock_agent(V04_ONLY, 200);
        let exporter = v1_exporter(&agent);
        send(&exporter, rich_chunks());
        free_exporter(exporter);
        assert_eq!(agent.v1.calls(), 0);

        let body = agent.v04.single_body();
        let (traces, _) =
            libdd_trace_utils::msgpack_decoder::v04::from_bytes(Bytes::from(body)).unwrap();
        assert_eq!(traces.len(), 1);
        assert_eq!(traces[0].len(), 2);
        let root = &traces[0][0];
        let meta = |k: &str| root.meta.get(k).map(|v| v.as_str());
        let metric = |k: &str| root.metrics.get(k).copied();
        assert_eq!((root.span_id, root.parent_id), (1, 0));
        assert_eq!(meta("http.method"), Some("GET"));
        // v0.4 carries the low 64 bits on the span and the high 64 bits in `_dd.p.tid`.
        assert_eq!(root.trace_id, 0xdead);
        assert_eq!(meta("_dd.p.tid"), Some("0000000000000001"));
        // Read by the agent for stats weighting, so it must stay a span metric.
        assert_eq!(metric("_sample_rate"), Some(0.25));
        // Keys written twice keep the last value.
        assert_eq!(meta("dup"), Some("new"));
        assert_eq!(metric("dup_num"), Some(2.0));
        // The structured value lands in `meta_struct`, still encoding {"a": 1}.
        let stack = root
            .meta_struct
            .get("_dd.stack")
            .expect("structured value missing from meta_struct");
        let decoded: std::collections::HashMap<String, i64> =
            rmp_serde::from_slice(stack.as_ref()).unwrap();
        assert_eq!(
            decoded,
            std::collections::HashMap::from([("a".to_owned(), 1)])
        );
    }

    fn attr_str<'a>(attributes: &'a AttributeMap, key: &str) -> Option<&'a str> {
        attributes.get(key).and_then(|v| v.as_str())
    }

    fn attr_f64(attributes: &AttributeMap, key: &str) -> Option<f64> {
        attributes.get(key).and_then(|v| v.as_f64())
    }

    fn count_key(attributes: &AttributeMap, key: &str) -> usize {
        attributes.iter().filter(|(k, _)| k.as_str() == key).count()
    }

    #[cfg(feature = "external-observations")]
    mod observed {
        use super::*;
        use crate::observations::ddog_trace_exporter_send_trace_chunks_v1_observed;
        use libdd_data_pipeline::trace_exporter::observations::TraceExporterObservations;

        fn send_observed(
            exporter: Option<&TraceExporter>,
            chunks: Option<Box<TracerTraceChunksV1>>,
            cancel: Option<&TokioCancellationToken>,
        ) -> (
            Option<Box<ExporterError>>,
            Option<Box<ExporterResponse>>,
            TraceExporterObservations,
        ) {
            // Poison the output slots to check they are initialised on every path.
            let mut response = MaybeUninit::<Option<Box<ExporterResponse>>>::uninit();
            let mut observations =
                MaybeUninit::<TraceExporterObservations>::new(TraceExporterObservations {
                    requests_count: 999,
                    ..Default::default()
                });
            let err = unsafe {
                ddog_trace_exporter_send_trace_chunks_v1_observed(
                    exporter,
                    chunks,
                    NonNull::new(response.as_mut_ptr()),
                    NonNull::new(observations.as_mut_ptr()),
                    cancel,
                )
            };
            unsafe { (err, response.assume_init(), observations.assume_init()) }
        }

        #[test]
        fn observed_rejects_null_observations() {
            let mut response = MaybeUninit::<Option<Box<ExporterResponse>>>::uninit();
            let err = unsafe {
                ddog_trace_exporter_send_trace_chunks_v1_observed(
                    None,
                    Some(new_chunks()), // consumed even on this early return
                    NonNull::new(response.as_mut_ptr()),
                    None,
                    None,
                )
            };
            assert_eq!(err.unwrap().code, ErrorCode::InvalidArgument);
            // The response slot is initialised before the observations slot is checked.
            assert!(unsafe { response.assume_init() }.is_none());
        }

        #[test]
        #[cfg_attr(miri, ignore)]
        fn observed_rejects_null_chunks() {
            let agent = mock_agent(V1_AND_V04, 200);
            let exporter = v1_exporter(&agent);
            let (err, response, observations) = send_observed(Some(exporter.as_ref()), None, None);
            free_exporter(exporter);
            assert_eq!(err.unwrap().code, ErrorCode::InvalidArgument);
            assert!(response.is_none());
            assert_eq!(observations.requests_count, 0);
            assert_eq!(agent.v1.calls(), 0);
        }

        #[test]
        #[cfg_attr(miri, ignore)]
        fn observed_succeeds_without_response_out() {
            let agent = mock_agent(V1_AND_V04, 200);
            let exporter = v1_exporter(&agent);
            let mut observations = MaybeUninit::<TraceExporterObservations>::uninit();
            let err = unsafe {
                ddog_trace_exporter_send_trace_chunks_v1_observed(
                    Some(exporter.as_ref()),
                    Some(rich_chunks()),
                    None,
                    NonNull::new(observations.as_mut_ptr()),
                    None,
                )
            };
            free_exporter(exporter);
            assert!(err.is_none(), "send failed: {err:?}");
            let observations = unsafe { observations.assume_init() };
            assert_eq!(agent.v1.calls(), 1);
            assert_eq!(
                (observations.requests_count, observations.status_code),
                (1, 200)
            );
            assert_eq!(observations.chunks_sent, 1);
        }

        #[test]
        fn observed_rejects_null_arguments_and_initialises_outputs() {
            let (err, response, observations) = send_observed(None, Some(new_chunks()), None);
            assert_eq!(err.unwrap().code, ErrorCode::InvalidArgument);
            assert!(response.is_none());
            assert_eq!(observations.requests_count, 0);
            assert_eq!(observations.chunks_sent, 0);
        }

        #[test]
        #[cfg_attr(miri, ignore)]
        fn observed_reports_a_successful_v1_send() {
            let agent = mock_agent(V1_AND_V04, 200);
            let exporter = v1_exporter(&agent);
            let (err, response, observations) =
                send_observed(Some(exporter.as_ref()), Some(rich_chunks()), None);
            free_exporter(exporter);
            assert!(err.is_none(), "send failed: {err:?}");

            let body = agent.v1.single_body();
            let response = response.expect("response must be set on success");
            let response_body =
                String::from_utf8_lossy(response.body.as_deref().unwrap_or_default()).into_owned();
            assert!(response_body.contains("rate_by_service"));

            assert_eq!(observations.requests_count, 1);
            assert_eq!(observations.responses_count, 1);
            assert_eq!(observations.status_code, 200);
            assert_eq!(observations.bytes_sent, u64::try_from(body.len()).unwrap());
            assert_eq!(observations.chunks_sent, 1);
            assert_eq!(observations.spans_enqueued_for_serialization, 2);
            assert_eq!(observations.errors_network, 0);
            assert_eq!(observations.errors_status_code, 0);
            assert_eq!(observations.chunks_dropped_send_failure, 0);
            assert_eq!(observations.chunks_dropped_serialization_error, 0);
        }

        #[test]
        #[cfg_attr(miri, ignore)]
        fn observed_reports_a_rejected_v1_send() {
            let agent = mock_agent(V1_AND_V04, 400);
            let exporter = v1_exporter(&agent);
            let (err, response, observations) =
                send_observed(Some(exporter.as_ref()), Some(rich_chunks()), None);
            free_exporter(exporter);

            assert!(err.is_some(), "a 400 must surface as an error");
            assert!(response.is_none());
            assert!(agent.v1.calls() >= 1);
            assert_eq!(observations.status_code, 400);
            assert!(observations.requests_count >= 1);
            assert!(observations.errors_status_code >= 1);
            assert_eq!(observations.chunks_sent, 0);
            assert_eq!(observations.chunks_dropped_send_failure, 1);
            assert_eq!(observations.spans_dropped_api_error, 2);
        }

        /// Cancelling while the request is blocked on the agent interrupts the send, returns no
        /// response, and does not invent a terminal HTTP result (same contract as v0.4).
        #[test]
        #[cfg_attr(miri, ignore)]
        fn observed_cancellation_interrupts_an_in_flight_v1_send() {
            use std::time::{Duration, Instant};

            const AGENT_DELAY: Duration = Duration::from_secs(30);
            let agent = mock_agent_with_delay(V1_AND_V04, 200, AGENT_DELAY);
            let exporter = v1_exporter(&agent);
            let token = TokioCancellationToken::new();

            let started = Instant::now();
            let (err, response, observations) = std::thread::scope(|scope| {
                let canceller = token.clone();
                let request_received = agent.v1.last_body.clone();
                scope.spawn(move || {
                    // Cancel once the agent holds the request.
                    while request_received.lock().unwrap().is_none() {
                        assert!(
                            started.elapsed() < AGENT_DELAY,
                            "request never reached the agent"
                        );
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    canceller.cancel();
                });
                send_observed(Some(exporter.as_ref()), Some(rich_chunks()), Some(&token))
            });
            assert!(
                started.elapsed() < AGENT_DELAY,
                "the send waited for the agent"
            );
            free_exporter(exporter);

            let err = err.expect("a cancelled send must return an error");
            assert_eq!(err.code, ErrorCode::IoError);
            assert!(response.is_none());
            // No terminal result: the request never completed.
            assert_eq!(
                (observations.status_code, observations.responses_count),
                (0, 0)
            );
            assert_eq!(observations.errors_status_code, 0);
            assert_eq!(observations.chunks_sent, 0);
        }
    }

    #[test]
    fn send_rejects_null_arguments_and_consumes_chunks() {
        unsafe {
            let err =
                ddog_trace_exporter_send_trace_chunks_v1(None, Some(new_chunks()), None, None)
                    .unwrap();
            assert_eq!(err.code, ErrorCode::InvalidArgument);
        }
    }
}
