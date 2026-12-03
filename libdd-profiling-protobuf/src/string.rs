// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::{Value, WireType, varint};
use std::fmt;
use std::io::{self, Write};

unsafe impl Value for &str {
    const WIRE_TYPE: WireType = WireType::LengthDelimited;

    fn proto_len(&self) -> u64 {
        self.len() as u64
    }

    fn encode<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        writer.write_all(self.as_bytes())
    }
}

// todo: for OTEL, needs to be i32::MAX rather than u32::MAX.
/// Represents an offset into the Profile's string table. Note that it cannot
/// exceed u32 because an entire protobuf message must not be larger than or
/// equal to 2 GiB. By the time you encode the tag and length prefix for each
/// string, there's no way to get this many unique-ish strings without first
/// exceeding the protobuf 2 GiB limit.
///
/// A value of 0 means "no string" or "empty string" (they are synonymous).
/// cbindgen:field-names=[offset]
// The cbindgen annotation above is not an intra-doc link.
#[allow(rustdoc::broken_intra_doc_links)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[cfg_attr(feature = "bolero", derive(bolero::generator::TypeGenerator))]
pub struct StringOffset(u32);

impl fmt::Display for StringOffset {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// # Safety
/// The Default implementation will return all zero-representations.
unsafe impl Value for StringOffset {
    const WIRE_TYPE: WireType = WireType::Varint;

    fn proto_len(&self) -> u64 {
        varint::proto_len(u64::from(self))
    }

    fn encode<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        varint::encode(u64::from(self), writer)
    }
}

impl TryFrom<usize> for StringOffset {
    type Error = <u32 as TryFrom<usize>>::Error;

    fn try_from(value: usize) -> Result<Self, Self::Error> {
        Ok(StringOffset(u32::try_from(value)?))
    }
}

impl TryFrom<&usize> for StringOffset {
    type Error = <u32 as TryFrom<usize>>::Error;

    fn try_from(value: &usize) -> Result<Self, Self::Error> {
        StringOffset::try_from(*value)
    }
}

impl From<StringOffset> for usize {
    fn from(s: StringOffset) -> Self {
        s.0 as usize
    }
}

impl From<&StringOffset> for usize {
    fn from(s: &StringOffset) -> Self {
        s.0 as usize
    }
}

impl From<u8> for StringOffset {
    fn from(value: u8) -> Self {
        StringOffset(value as u32)
    }
}

impl From<u16> for StringOffset {
    fn from(value: u16) -> Self {
        StringOffset(value as u32)
    }
}

impl From<u32> for StringOffset {
    fn from(value: u32) -> Self {
        StringOffset(value)
    }
}

impl From<&u32> for StringOffset {
    fn from(value: &u32) -> Self {
        StringOffset(*value)
    }
}

impl From<StringOffset> for u32 {
    fn from(s: StringOffset) -> Self {
        s.0
    }
}

impl From<&StringOffset> for u32 {
    fn from(s: &StringOffset) -> Self {
        s.0
    }
}

impl From<StringOffset> for u64 {
    fn from(s: StringOffset) -> Self {
        s.0 as u64
    }
}

impl From<&StringOffset> for u64 {
    fn from(s: &StringOffset) -> Self {
        s.0 as u64
    }
}

impl TryFrom<u64> for StringOffset {
    type Error = <u32 as TryFrom<u64>>::Error;

    fn try_from(value: u64) -> Result<Self, Self::Error> {
        Ok(StringOffset(u32::try_from(value)?))
    }
}

impl TryFrom<&u64> for StringOffset {
    type Error = <u32 as TryFrom<u64>>::Error;

    fn try_from(value: &u64) -> Result<Self, Self::Error> {
        StringOffset::try_from(*value)
    }
}

impl From<StringOffset> for i64 {
    fn from(s: StringOffset) -> Self {
        s.0 as i64
    }
}

impl From<&StringOffset> for i64 {
    fn from(s: &StringOffset) -> Self {
        s.0 as i64
    }
}

impl TryFrom<i64> for StringOffset {
    type Error = <u32 as TryFrom<i64>>::Error;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        Ok(StringOffset(u32::try_from(value)?))
    }
}

impl TryFrom<&i64> for StringOffset {
    type Error = <u32 as TryFrom<i64>>::Error;

    fn try_from(value: &i64) -> Result<Self, Self::Error> {
        StringOffset::try_from(*value)
    }
}

impl StringOffset {
    pub const ZERO: Self = Self(0);

    #[inline]
    pub const fn new(offset: u32) -> Self {
        Self(offset)
    }

    #[inline]
    pub const fn is_zero(&self) -> bool {
        self.0 == 0
    }
}

/// Encodes a string table entry (`Record<&str, 6, NO_OPT_ZERO>`) in a single pass.
///
/// Produces byte-for-byte identical wire output to
/// `Record::<&str, 6, NO_OPT_ZERO>::encode`.
#[inline]
pub fn encode_string_table_entry<W: Write>(s: &str, writer: &mut W) -> io::Result<()> {
    const STRING_TAG: u8 = ((6u32 << 3) | (WireType::LengthDelimited as u32)) as u8;
    let bytes = s.as_bytes();
    // 1 tag + 1 length byte (<= 62 < 0x80) + up to 62 payload bytes <= 64.
    if bytes.len() <= 62 {
        let mut buf = [0u8; 64];
        buf[0] = STRING_TAG;
        buf[1] = bytes.len() as u8;
        buf[2..2 + bytes.len()].copy_from_slice(bytes);
        writer.write_all(&buf[..2 + bytes.len()])
    } else {
        let mut vbuf = [0u8; 10];
        let len_bytes = varint::encode_to_slice(bytes.len() as u64, &mut vbuf);
        let mut hdr = [0u8; 11];
        hdr[0] = STRING_TAG;
        hdr[1..1 + len_bytes].copy_from_slice(&vbuf[..len_bytes]);
        writer.write_all(&hdr[..1 + len_bytes])?;
        writer.write_all(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NO_OPT_ZERO, Record};

    #[test]
    fn encode_string_table_entry_matches_record_encode() {
        let s62 = "x".repeat(62);
        let s63 = "x".repeat(63);
        let s64 = "x".repeat(64);
        let s127 = "x".repeat(127);
        let s128 = "x".repeat(128);
        let s200 = "y".repeat(200);
        for s in [
            "",
            "a",
            "worker-12345",
            "héllo-🦀-世界",
            s62.as_str(),
            s63.as_str(),
            s64.as_str(),
            s127.as_str(),
            s128.as_str(),
            s200.as_str(),
        ] {
            let mut expected = Vec::new();
            Record::<_, 6, NO_OPT_ZERO>::from(s)
                .encode(&mut expected)
                .unwrap();

            let mut actual = Vec::new();
            encode_string_table_entry(s, &mut actual).unwrap();

            assert_eq!(expected, actual);
        }
    }
}
