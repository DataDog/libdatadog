// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::{NO_OPT_ZERO, OPT_ZERO, Record, Value, WireType, varint};
use std::io::{self, Write};

/// Describes function and line table debug information. This only supports a
/// single Line, whereas protobuf supports zero or more. The `is_folding`
/// field is not omitted for size/CPU reasons.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[cfg_attr(feature = "bolero", derive(bolero::generator::TypeGenerator))]
pub struct Location {
    /// Unique nonzero id for the location. A profile could use instruction
    /// addresses or any integer sequence as ids.
    pub id: Record<u64, 1, NO_OPT_ZERO>,
    /// The id of the corresponding profile.Mapping for this location.
    /// It can be unset if the mapping is unknown or not applicable for
    /// this profile type.
    pub mapping_id: Record<u64, 2, OPT_ZERO>,
    /// The instruction address for this location, if available. It should be
    /// within `Mapping.memory_start..Mapping.memory_limit` for the
    /// corresponding mapping. A non-leaf address may be in the middle of a
    /// call instruction. It is up to display tools to find the beginning of
    /// the instruction if necessary.
    pub address: Record<u64, 3, OPT_ZERO>,
    pub line: Record<Line, 4, OPT_ZERO>,
}

/// Represents function and line number information. Omits column.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[cfg_attr(feature = "bolero", derive(bolero::generator::TypeGenerator))]
pub struct Line {
    /// The id of the corresponding profile.Function for this line.
    pub function_id: Record<u64, 1, OPT_ZERO>,
    /// Line number in source code.
    pub lineno: Record<i64, 2, OPT_ZERO>,
}

/// # Safety
/// The Default implementation will return all zero-representations.
unsafe impl Value for Line {
    const WIRE_TYPE: WireType = WireType::LengthDelimited;

    fn proto_len(&self) -> u64 {
        self.function_id.proto_len() + self.lineno.proto_len()
    }

    fn encode<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        self.function_id.encode(writer)?;
        self.lineno.encode(writer)
    }
}

#[cfg(feature = "prost_impls")]
impl From<Line> for crate::prost_impls::Line {
    fn from(line: Line) -> Self {
        // If the prost file is regenerated, this may pick up new members,
        // such as column.
        #[allow(clippy::needless_update)]
        Self {
            function_id: line.function_id.value,
            line: line.lineno.value,
            ..Self::default()
        }
    }
}

/// # Safety
/// The Default implementation will return all zero-representations.
unsafe impl Value for Location {
    const WIRE_TYPE: WireType = WireType::LengthDelimited;

    fn proto_len(&self) -> u64 {
        self.id.proto_len()
            + self.mapping_id.proto_len()
            + self.address.proto_len()
            + self.line.proto_len()
    }

    fn encode<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        self.id.encode(writer)?;
        self.mapping_id.encode(writer)?;
        self.address.encode(writer)?;
        self.line.encode(writer)
    }
}

#[cfg(feature = "prost_impls")]
impl From<&Location> for crate::prost_impls::Location {
    fn from(location: &Location) -> Self {
        Self {
            id: location.id.value,
            mapping_id: location.mapping_id.value,
            address: location.address.value,
            lines: if location.line == Default::default() {
                Vec::new()
            } else {
                vec![crate::prost_impls::Line::from(location.line.value)]
            },
            is_folded: false,
        }
    }
}

impl Location {
    /// Encodes `Record<Location, 4, NO_OPT_ZERO>` in a single pass via a stack buffer.
    ///
    /// Produces byte-for-byte identical wire output to
    /// `Record::<Location, 4, NO_OPT_ZERO>::encode`.
    pub fn encode_record<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        const LOC_TAG: u8 = ((4u32 << 3) | (WireType::LengthDelimited as u32)) as u8;
        const ID_TAG: u8 = ((1u32 << 3) | (WireType::Varint as u32)) as u8;
        const MAPPING_TAG: u8 = ((2u32 << 3) | (WireType::Varint as u32)) as u8;
        const ADDR_TAG: u8 = ((3u32 << 3) | (WireType::Varint as u32)) as u8;
        const LINE_TAG: u8 = ((4u32 << 3) | (WireType::LengthDelimited as u32)) as u8;
        const FUNC_TAG: u8 = ((1u32 << 3) | (WireType::Varint as u32)) as u8;
        const LINENO_TAG: u8 = ((2u32 << 3) | (WireType::Varint as u32)) as u8;

        // Max body: 3 * (1 + 10) + (2 + 2 * (1 + 10)) = 57 bytes (< 128, 1-byte length prefix).
        let mut buf = [0u8; 64];
        buf[0] = LOC_TAG;
        let mut pos = 2usize;

        let mut vbuf = [0u8; 10];
        // id (NO_OPT_ZERO)
        buf[pos] = ID_TAG;
        pos += 1;
        let n = varint::encode_to_slice(self.id.value, &mut vbuf);
        buf[pos..pos + n].copy_from_slice(&vbuf[..n]);
        pos += n;

        if self.mapping_id.value != 0 {
            buf[pos] = MAPPING_TAG;
            pos += 1;
            let n = varint::encode_to_slice(self.mapping_id.value, &mut vbuf);
            buf[pos..pos + n].copy_from_slice(&vbuf[..n]);
            pos += n;
        }
        if self.address.value != 0 {
            buf[pos] = ADDR_TAG;
            pos += 1;
            let n = varint::encode_to_slice(self.address.value, &mut vbuf);
            buf[pos..pos + n].copy_from_slice(&vbuf[..n]);
            pos += n;
        }
        let line = self.line.value;
        if line != Line::default() {
            buf[pos] = LINE_TAG;
            let line_len_pos = pos + 1;
            pos += 2;
            let line_start = pos;
            if line.function_id.value != 0 {
                buf[pos] = FUNC_TAG;
                pos += 1;
                let n = varint::encode_to_slice(line.function_id.value, &mut vbuf);
                buf[pos..pos + n].copy_from_slice(&vbuf[..n]);
                pos += n;
            }
            if line.lineno.value != 0 {
                buf[pos] = LINENO_TAG;
                pos += 1;
                let n = varint::encode_to_slice(line.lineno.value.cast_unsigned(), &mut vbuf);
                buf[pos..pos + n].copy_from_slice(&vbuf[..n]);
                pos += n;
            }
            buf[line_len_pos] = (pos - line_start) as u8;
        }
        buf[1] = (pos - 2) as u8;
        writer.write_all(&buf[..pos])
    }
}

#[cfg(feature = "prost_impls")]
impl From<Location> for crate::prost_impls::Location {
    fn from(location: Location) -> Self {
        Self::from(&location)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prost_impls;
    use prost::Message;

    #[track_caller]
    fn test(location: &Location) {
        let mut buffer = Vec::new();
        let prost_location = prost_impls::Location::from(location);

        location.encode(&mut buffer).unwrap();
        let roundtrip = prost_impls::Location::decode(buffer.as_slice()).unwrap();
        assert_eq!(prost_location, roundtrip);

        // This doesn't need to strictly be true, but it currently it is
        // true and makes testing easier.
        let mut buffer2 = Vec::new();
        prost_location.encode(&mut buffer2).unwrap();
        let roundtrip2 = prost_impls::Location::decode(buffer2.as_slice()).unwrap();
        assert_eq!(roundtrip, roundtrip2);
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; safe-code encode plus prost decode")]
    #[test]
    fn basic() {
        let location = Location {
            id: Record::default(),
            mapping_id: Record::default(),
            address: Record::default(),
            line: Record::from(Line {
                function_id: Record::from(1),
                lineno: Record::default(),
            }),
        };
        test(&location);
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; safe-code encode plus prost decode")]
    #[test]
    fn roundtrip() {
        bolero::check!().with_type::<Location>().for_each(test);
    }

    #[test]
    fn encode_record_matches_record_encode_byte_for_byte() {
        bolero::check!()
            .with_type::<Location>()
            .for_each(|location| {
                let mut expected = Vec::new();
                Record::<_, 4, NO_OPT_ZERO>::from(*location)
                    .encode(&mut expected)
                    .unwrap();

                let mut actual = Vec::new();
                location.encode_record(&mut actual).unwrap();

                assert_eq!(expected, actual);
            });

        // Deterministic worst-case 59-byte buffer watermark (all fields max-width varints).
        let max_loc = Location {
            id: Record::from(u64::MAX),
            mapping_id: Record::from(u64::MAX),
            address: Record::from(u64::MAX),
            line: Record::from(Line {
                function_id: Record::from(u64::MAX),
                lineno: Record::from(-1),
            }),
        };
        let mut expected = Vec::new();
        Record::<_, 4, NO_OPT_ZERO>::from(max_loc)
            .encode(&mut expected)
            .unwrap();
        let mut actual = Vec::new();
        max_loc.encode_record(&mut actual).unwrap();
        assert_eq!(expected, actual);
        assert_eq!(actual.len(), 59);
    }
}
