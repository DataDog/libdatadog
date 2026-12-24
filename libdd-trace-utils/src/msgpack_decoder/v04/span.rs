// Copyright 2024-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::msgpack_decoder::decode::buffer::{Buffer, read_str_bytes_raw};
use crate::msgpack_decoder::decode::error::DecodeError;
use crate::msgpack_decoder::decode::number::read_nullable_number;
use crate::msgpack_decoder::decode::span_event::read_span_events;
use crate::msgpack_decoder::decode::span_link::read_span_links;
use crate::msgpack_decoder::decode::string::{
    read_nullable_str_map_to_strings, read_nullable_string,
};
use crate::msgpack_decoder::decode::{meta_struct::read_meta_struct, metrics::read_metrics};
#[cfg(test)]
use crate::span::v04::SpanKey;
use crate::span::v04::raw_keys;
use crate::span::{DeserializableTraceData, v04::Span};

#[cfg(test)]
pub fn decode_span<T: DeserializableTraceData>(
    buffer: &mut Buffer<T>,
) -> Result<Span<T>, DecodeError> {
    let mut span = Span::<T>::default();
    decode_span_into(buffer, &mut span)?;
    Ok(span)
}

/// Decodes a msgpack span from `buffer` directly into `span`.
///
/// # Arguments
///
/// * `buffer` - A mutable reference to a buffer containing the encoded data.
/// * `span` - Destination `Span` (expected to be default-initialized).
///
/// # Errors
///
/// This function will return an error if:
/// - The map length cannot be read.
/// - Any key or value cannot be decoded.
#[inline]
pub(crate) fn decode_span_into<T: DeserializableTraceData>(
    buffer: &mut Buffer<T>,
    span: &mut Span<T>,
) -> Result<(), DecodeError> {
    let span_size = crate::msgpack_decoder::decode::map::read_map_len(buffer).map_err(|_| {
        DecodeError::InvalidFormat("Unable to get map len for span size".to_owned())
    })?;

    for _ in 0..span_size {
        fill_span(span, buffer)?;
    }

    // Decoded from msgpack maps or empty defaults. Keys are expected to be unique, so mark
    // deduped to skip the defensive dedup (and its warning) at encoding time; a later mutation
    // re-dirties it. A wire map may still repeat a key (e.g. a tracer appending `_dd.origin`
    // after user tags): `get` and `remove` stay correct, while the deduped views, `retain_mut`
    // and the encoders see the repeat as received (see `VecMap::mark_deduped`).
    span.meta.mark_deduped();
    span.metrics.mark_deduped();
    span.meta_struct.mark_deduped();

    Ok(())
}

#[cold]
#[inline(never)]
fn invalid_span_key_error(key_bytes: &[u8]) -> DecodeError {
    match std::str::from_utf8(key_bytes) {
        Ok(s) => DecodeError::InvalidFormat(format!("Invalid span key: {s}")),
        Err(e) => DecodeError::Utf8Error(e.to_string()),
    }
}

#[inline(always)]
fn fill_span<T: DeserializableTraceData>(
    span: &mut Span<T>,
    buf: &mut Buffer<T>,
) -> Result<(), DecodeError> {
    let slice = buf.as_mut_slice();
    let (key_bytes, remaining) = read_str_bytes_raw(slice)?;
    *slice = remaining;

    match key_bytes {
        raw_keys::SERVICE => span.service = read_nullable_string(buf)?,
        raw_keys::NAME => span.name = read_nullable_string(buf)?,
        raw_keys::RESOURCE => span.resource = read_nullable_string(buf)?,
        raw_keys::TRACE_ID => span.trace_id = read_nullable_number::<_, u64>(buf)? as u128,
        raw_keys::SPAN_ID => span.span_id = read_nullable_number(buf)?,
        raw_keys::PARENT_ID => span.parent_id = read_nullable_number(buf)?,
        raw_keys::START => span.start = read_nullable_number(buf)?,
        raw_keys::DURATION => span.duration = read_nullable_number(buf)?,
        raw_keys::ERROR => span.error = read_nullable_number(buf)?,
        raw_keys::TYPE => span.r#type = read_nullable_string(buf)?,
        raw_keys::META => span.meta = read_nullable_str_map_to_strings(buf)?,
        raw_keys::METRICS => span.metrics = read_metrics(buf)?,
        raw_keys::META_STRUCT => span.meta_struct = read_meta_struct(buf)?,
        raw_keys::SPAN_LINKS => span.span_links = read_span_links(buf)?,
        raw_keys::SPAN_EVENTS => span.span_events = read_span_events(buf)?,
        _ => return Err(invalid_span_key_error(key_bytes)),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::SpanKey;
    use crate::span::SpanKeyParseError;
    use std::str::FromStr;

    #[cfg_attr(miri, ignore = "pure FromStr key enum mapping; no unsafe in path")]
    #[test]
    fn test_span_key_from_str() {
        assert_eq!(SpanKey::from_str("service").unwrap(), SpanKey::Service);
        assert_eq!(SpanKey::from_str("name").unwrap(), SpanKey::Name);
        assert_eq!(SpanKey::from_str("resource").unwrap(), SpanKey::Resource);
        assert_eq!(SpanKey::from_str("trace_id").unwrap(), SpanKey::TraceId);
        assert_eq!(SpanKey::from_str("span_id").unwrap(), SpanKey::SpanId);
        assert_eq!(SpanKey::from_str("parent_id").unwrap(), SpanKey::ParentId);
        assert_eq!(SpanKey::from_str("start").unwrap(), SpanKey::Start);
        assert_eq!(SpanKey::from_str("duration").unwrap(), SpanKey::Duration);
        assert_eq!(SpanKey::from_str("error").unwrap(), SpanKey::Error);
        assert_eq!(SpanKey::from_str("meta").unwrap(), SpanKey::Meta);
        assert_eq!(SpanKey::from_str("metrics").unwrap(), SpanKey::Metrics);
        assert_eq!(SpanKey::from_str("type").unwrap(), SpanKey::Type);
        assert_eq!(
            SpanKey::from_str("meta_struct").unwrap(),
            SpanKey::MetaStruct
        );
        assert_eq!(SpanKey::from_str("span_links").unwrap(), SpanKey::SpanLinks);
        assert_eq!(
            SpanKey::from_str("span_events").unwrap(),
            SpanKey::SpanEvents
        );

        let invalid_result = SpanKey::from_str("invalid_key");
        let msg = format!("SpanKeyParseError: Invalid span key: {}", "invalid_key");
        assert!(matches!(invalid_result, Err(SpanKeyParseError { .. })));
        assert_eq!(invalid_result.unwrap_err().to_string(), msg);
    }
}
