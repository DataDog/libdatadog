// Copyright 2024-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::msgpack_decoder::decode::buffer::Buffer;
use crate::msgpack_decoder::decode::error::DecodeError;
use crate::msgpack_decoder::decode::map::{read_capped_map_vec, read_map_len};
use crate::msgpack_decoder::decode::number::read_number;
use crate::msgpack_decoder::decode::string::handle_null_marker;
use crate::span::DeserializableTraceData;
use crate::span::vec_map::VecMap;

#[inline]
pub fn read_metric_pair<T: DeserializableTraceData>(
    buf: &mut Buffer<T>,
) -> Result<(T::Text, f64), DecodeError> {
    let key = buf.read_string()?;
    let v = read_number(buf)?;

    Ok((key, v))
}
#[inline]
pub fn read_metrics<T: DeserializableTraceData>(
    buf: &mut Buffer<T>,
) -> Result<VecMap<T::Text, f64>, DecodeError> {
    if handle_null_marker(buf) {
        return Ok(VecMap::new());
    }

    let len = read_map_len(buf)?;

    read_capped_map_vec(len, buf, read_metric_pair)
}
