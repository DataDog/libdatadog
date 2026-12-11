// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::{Value, WireType};
use std::io::{self, Write};

/// Encodes a [`varint`] into a stack buffer and returns the number of bytes
/// written (1..=10).
///
/// [`varint`]: https://protobuf.dev/programming-guides/encoding/#varints
#[inline]
pub(crate) fn encode_to_slice(mut value: u64, buf: &mut [u8; 10]) -> usize {
    let mut i = 0;
    while value >= 0x80 {
        buf[i] = ((value & 0x7F) | 0x80) as u8;
        value >>= 7;
        i += 1;
    }
    buf[i] = value as u8;
    i + 1
}

/// Encodes a `u32` [`varint`] into a stack buffer and returns the number of
/// bytes written (1..=5).
///
/// [`varint`]: https://protobuf.dev/programming-guides/encoding/#varints
#[inline]
pub(crate) fn encode_u32_to_slice(mut value: u32, buf: &mut [u8; 5]) -> usize {
    let mut i = 0;
    while value >= 0x80 {
        buf[i] = ((value & 0x7F) | 0x80) as u8;
        value >>= 7;
        i += 1;
    }
    buf[i] = value as u8;
    i + 1
}

/// Encodes a [`varint`] according to protobuf semantics in a single `write_all` call.
///
/// [`varint`]: https://protobuf.dev/programming-guides/encoding/#varints
#[inline]
pub(crate) fn encode(value: u64, writer: &mut impl Write) -> io::Result<()> {
    let mut buf = [0u8; 10];
    let len = encode_to_slice(value, &mut buf);
    writer.write_all(&buf[..len])
}

/// Returns the number of bytes it takes to varint encode the number, between
/// 1 and 10 bytes (inclusive).
#[inline]
pub(crate) fn proto_len(val: u64) -> u64 {
    // https://github.com/google/protobuf/blob/3.3.x/src/google/protobuf/io/coded_stream.h#L1301-L1309
    ((((val | 1).leading_zeros() ^ 63) * 9 + 73) / 64) as u64
}

/// # Safety
/// The Default implementation will return all zero-representations.
unsafe impl Value for u64 {
    const WIRE_TYPE: WireType = WireType::Varint;

    #[inline]
    fn proto_len(&self) -> u64 {
        proto_len(*self)
    }

    #[inline]
    fn encode<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        encode(*self, writer)
    }
}

unsafe impl Value for i64 {
    const WIRE_TYPE: WireType = WireType::Varint;

    fn proto_len(&self) -> u64 {
        proto_len(*self as u64)
    }

    fn encode<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        encode(*self as u64, writer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg_attr(miri, ignore = "no unsafe in path; pure varint length arithmetic")]
    #[test]
    fn test_varint_range() {
        assert_eq!(0u64.proto_len(), 1);
        assert_eq!(0x80u64.proto_len(), 2);
        assert_eq!(u64::MAX.proto_len(), 10);

        let mut buf = [0u8; 10];
        for bits in 0..=63 {
            let v = 1u64 << bits;
            for candidate in [v.saturating_sub(1), v] {
                let len = encode_to_slice(candidate, &mut buf);
                assert_eq!(len as u64, proto_len(candidate));
            }
        }
        assert_eq!(
            encode_to_slice(u64::MAX, &mut buf) as u64,
            proto_len(u64::MAX)
        );

        let mut buf32 = [0u8; 5];
        for bits in 0..=31 {
            let v = 1u32 << bits;
            for candidate in [v.saturating_sub(1), v] {
                let len = encode_u32_to_slice(candidate, &mut buf32);
                assert_eq!(len as u64, proto_len(u64::from(candidate)));
                let len64 = encode_to_slice(u64::from(candidate), &mut buf);
                assert_eq!(&buf32[..len], &buf[..len64]);
            }
        }
        let len = encode_u32_to_slice(u32::MAX, &mut buf32);
        let len64 = encode_to_slice(u64::from(u32::MAX), &mut buf);
        assert_eq!(&buf32[..len], &buf[..len64]);
    }
}
