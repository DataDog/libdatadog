// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! A minimal protobuf writer: forward-only, into one fallible buffer.
//!
//! A nested message is written in place: its body first, then the body is
//! moved up to make room for its length prefix. That costs a `memmove` of the
//! body, and needs no temporary buffer and no second pass over the input.

#![cfg_attr(
    not(feature = "otel"),
    allow(dead_code, reason = "some field kinds only OTLP writes")
)]

use crate::collections::alloc::Global;
use crate::collections::vec::TryVec;
use crate::encode::oom;
use crate::error::Error;

const VARINT: u32 = 0;
const FIXED64: u32 = 1;
const LEN: u32 = 2;

// Lengths are written as `u64` varints; widening a `usize` must not truncate.
const _: () = assert!(usize::BITS <= u64::BITS);

/// Widens a length to `u64`. Lossless: the assertion above rules out targets
/// where `usize` is wider than `u64`.
#[inline]
const fn len64(len: usize) -> u64 {
    len as u64
}

/// Writes protobuf fields into a byte buffer of at most `limit` bytes.
pub struct Writer {
    buf: TryVec<u8, Global>,
    limit: usize,
}

impl Writer {
    pub const fn new(limit: usize) -> Self {
        Self {
            buf: TryVec::new_in(Global),
            limit,
        }
    }

    pub fn finish(self) -> TryVec<u8, Global> {
        self.buf
    }

    fn reserve(&mut self, additional: usize) -> Result<(), Error> {
        let needed = self.buf.len().checked_add(additional).ok_or(Error::Full)?;
        if needed > self.limit {
            return Err(Error::Full);
        }
        self.buf.try_reserve(additional).map_err(oom)
    }

    /// Appends raw bytes.
    pub fn raw(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.reserve(bytes.len())?;
        self.buf.try_extend_from_slice(bytes).map_err(oom)
    }

    fn varint(&mut self, value: u64) -> Result<(), Error> {
        let (bytes, len) = varint_bytes(value);
        self.raw(bytes.get(..len).unwrap_or(&[]))
    }

    fn tag(&mut self, field: u32, wire: u32) -> Result<(), Error> {
        self.varint(u64::from(field << 3 | wire))
    }

    /// A `uint64`/`uint32`/`int32` (non-negative) field; zero is omitted.
    pub fn uint64(&mut self, field: u32, value: u64) -> Result<(), Error> {
        if value == 0 {
            return Ok(());
        }
        self.tag(field, VARINT)?;
        self.varint(value)
    }

    /// An `int64` field (two's complement varint); zero is omitted.
    pub fn int64(&mut self, field: u32, value: i64) -> Result<(), Error> {
        self.uint64(field, value.cast_unsigned())
    }

    /// A `fixed64` field; zero is omitted.
    pub fn fixed64(&mut self, field: u32, value: u64) -> Result<(), Error> {
        if value == 0 {
            return Ok(());
        }
        self.tag(field, FIXED64)?;
        self.raw(&value.to_le_bytes())
    }

    /// A `bytes` or `string` field, written even when empty (repeated
    /// string tables need their empty entries).
    pub fn bytes(&mut self, field: u32, value: &[u8]) -> Result<(), Error> {
        self.tag(field, LEN)?;
        self.varint(len64(value.len()))?;
        self.raw(value)
    }

    /// A `string` field; empty is omitted.
    pub fn string(&mut self, field: u32, value: &str) -> Result<(), Error> {
        if value.is_empty() {
            return Ok(());
        }
        self.bytes(field, value.as_bytes())
    }

    /// A packed repeated varint field from `values`; empty is omitted.
    pub fn packed_varints(
        &mut self,
        field: u32,
        values: impl Iterator<Item = u64> + Clone,
    ) -> Result<(), Error> {
        let len = values
            .clone()
            .try_fold(0_usize, |len, v| len.checked_add(varint_bytes(v).1))
            .ok_or(Error::Full)?;
        if len == 0 {
            return Ok(());
        }
        self.tag(field, LEN)?;
        self.varint(len64(len))?;
        self.reserve(len)?;
        for value in values {
            self.varint(value)?;
        }
        Ok(())
    }

    /// A packed repeated `fixed64` field; empty is omitted.
    pub fn packed_fixed64(&mut self, field: u32, values: &[u64]) -> Result<(), Error> {
        if values.is_empty() {
            return Ok(());
        }
        let len = values.len().checked_mul(8).ok_or(Error::Full)?;
        self.tag(field, LEN)?;
        self.varint(len64(len))?;
        self.reserve(len)?;
        for value in values {
            self.raw(&value.to_le_bytes())?;
        }
        Ok(())
    }

    /// A nested message field, whose body `body` writes. Written even when
    /// empty, since repeated messages and zero table entries need it.
    pub fn message(
        &mut self,
        field: u32,
        body: impl FnOnce(&mut Self) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.tag(field, LEN)?;
        let start = self.buf.len();
        body(self)?;
        let body_len = self.buf.len().saturating_sub(start);
        let (prefix, prefix_len) = varint_bytes(len64(body_len));
        let prefix = prefix.get(..prefix_len).unwrap_or(&[]);
        // Append room for the prefix, move the body up by its length, and
        // write the prefix where the body began.
        self.raw(prefix)?;
        let fits = start
            .checked_add(prefix_len)
            .and_then(|at| at.checked_add(body_len))
            == Some(self.buf.len());
        if !fits {
            return Err(Error::InvalidData);
        }
        let base = self.buf.as_mut_slice().as_mut_ptr();
        // SAFETY: `start + prefix_len + body_len` is the buffer's length (checked
        // above), so both ranges lie within it; `ptr::copy` allows overlap, and
        // the prefix then fits in the `prefix_len` bytes the body vacated.
        unsafe {
            let body = base.add(start);
            core::ptr::copy(body, body.add(prefix_len), body_len);
            core::ptr::copy_nonoverlapping(prefix.as_ptr(), body, prefix_len);
        }
        Ok(())
    }
}

/// `value` as a varint: the bytes and how many of them are used.
const fn varint_bytes(mut value: u64) -> ([u8; 10], usize) {
    let mut bytes = [0_u8; 10];
    let mut len = 0;
    while len < 10 {
        let [low, ..] = value.to_le_bytes();
        value >>= 7;
        if value == 0 {
            bytes[len] = low & 0x7f;
            len += 1;
            break;
        }
        bytes[len] = low | 0x80;
        len += 1;
    }
    (bytes, len)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg_attr(
        miri,
        ignore = "pure varint and length arithmetic; the nested-message tests cover the unsafe move"
    )]
    #[test]
    fn varints_match_the_reference_encoding() {
        for (value, expected) in [
            (0_u64, &[0_u8][..]),
            (1, &[1]),
            (127, &[0x7f]),
            (128, &[0x80, 1]),
            (300, &[0xac, 2]),
            (
                u64::MAX,
                &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1],
            ),
        ] {
            let (bytes, len) = varint_bytes(value);
            assert_eq!(&bytes[..len], expected, "{value}");
        }
    }

    #[test]
    fn nested_messages_get_length_prefixes() {
        let mut w = Writer::new(1 << 20);
        w.message(1, |w| {
            w.uint64(1, 150)?;
            w.message(2, |w| w.string(1, "hi"))
        })
        .unwrap();
        // field 1 len, { field1 varint 150, field 2 len { field 1 "hi" } }
        assert_eq!(
            w.finish().as_slice(),
            &[
                0x0a, 0x09, 0x08, 0x96, 0x01, 0x12, 0x04, 0x0a, 0x02, b'h', b'i'
            ]
        );
    }

    #[test]
    fn a_long_body_gets_a_two_byte_prefix() {
        let mut w = Writer::new(1 << 20);
        let long = [b'x'; 200];
        w.message(3, |w| w.bytes(1, &long)).unwrap();
        let out = w.finish();
        assert_eq!(&out[..3], &[0x1a, 0xcb, 0x01]); // 203 = 0xcb 0x01
        assert_eq!(&out[3..6], &[0x0a, 0xc8, 0x01]); // field 1, 200 bytes
        assert_eq!(out.len(), 3 + 3 + 200);
    }

    #[cfg_attr(
        miri,
        ignore = "pure varint and length arithmetic; the nested-message tests cover the unsafe move"
    )]
    #[test]
    fn the_limit_is_enforced() {
        let mut w = Writer::new(4);
        assert_eq!(w.bytes(1, b"12345"), Err(Error::Full));
    }
}
