// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::{Label, NO_OPT_ZERO, Record, Value, WireType, varint};

#[cfg(feature = "prost_impls")]
use crate::prost_impls;

use std::collections::TryReserveError;
use std::io::{self, Write};

/// Each Sample records values encountered in some program context. The
/// program context is typically a stack trace, perhaps augmented with
/// auxiliary information like the thread-id, some indicator of a higher level
/// request being handled, etc.
///
/// It borrows its data but requires it to be a slice. An iterator wouldn't
/// work well because we have to walk over the fields twice: one to calculate
/// the length, and one to encode it.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct Sample<'a> {
    /// The ids recorded here correspond to a Profile.location.id.
    /// The leaf is at location_id\[0\].
    pub location_ids: Record<&'a [u64], 1, NO_OPT_ZERO>,
    /// The type and unit of each value is defined by the corresponding entry
    /// in Profile.sample_type. All samples must have the same number of
    /// values, the same as the length of Profile.sample_type. When
    /// aggregating multiple samples into a single sample, the result has a
    /// list of values that is the element-wise sum of the original lists.
    pub values: Record<&'a [i64], 2, NO_OPT_ZERO>,
    /// NOTE: While possible, having multiple values for the same label key is
    /// strongly discouraged and should never be used. Most tools (e.g. pprof)
    /// do not have good (or any) support for multi-value labels. And an even
    /// more discouraged case is having a string label and a numeric label of
    /// the same name on a sample. Again, possible to express, but should not
    /// be used.
    pub labels: &'a [Record<Label, 3, NO_OPT_ZERO>],
}

/// # Safety
/// The Default implementation will return all zero-representations.
unsafe impl Value for Sample<'_> {
    const WIRE_TYPE: WireType = WireType::LengthDelimited;

    fn proto_len(&self) -> u64 {
        self.location_ids.proto_len()
            + self.values.proto_len()
            + self.labels.iter().map(Record::proto_len).sum::<u64>()
    }

    fn encode<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        self.location_ids.encode(writer)?;
        self.values.encode(writer)?;
        for label in self.labels {
            label.encode(writer)?;
        }
        Ok(())
    }
}

/// Clears `out` and encodes `ids` as packed protobuf varints into it.
///
/// Uses fallible capacity reservation so OOM returns a [`TryReserveError`].
pub fn encode_packed_u32(
    ids: impl IntoIterator<Item = u32>,
    out: &mut Vec<u8>,
) -> Result<(), TryReserveError> {
    out.clear();
    let iter = ids.into_iter();
    // Reserve at least 2 bytes per id (typical for location IDs) up front.
    let hint = iter.size_hint().0.saturating_mul(2);
    out.try_reserve(hint)?;
    let mut buf = [0u8; 5];
    for id in iter {
        let len = varint::encode_u32_to_slice(id, &mut buf);
        out.try_reserve(len)?;
        out.extend_from_slice(&buf[..len]);
    }
    Ok(())
}

/// Reusable single-pass encoder for `Profile.sample` (`Record<Sample, 2, NO_OPT_ZERO>`).
///
/// Encodes fields 2 (`values`) and 3 (`labels`) into an internal buffer, then writes the
/// outer header + `location_ids` header, streams `packed_location_ids` directly without
/// copying, and writes the encoded tail buffer.
#[derive(Debug, Default)]
pub struct SampleEncoder {
    tail_buf: Vec<u8>,
    values_buf: Vec<u8>,
}

#[inline]
fn push_varint_inline(mut value: u64, out: &mut Vec<u8>) {
    while value >= 0x80 {
        out.push(((value & 0x7F) | 0x80) as u8);
        value >>= 7;
    }
    out.push(value as u8);
}

impl SampleEncoder {
    /// Creates a new `SampleEncoder` with empty reusable scratch buffers.
    pub fn new() -> Self {
        Self::default()
    }

    /// Encodes a `Sample` as field 2 (`NO_OPT_ZERO`) using pre-encoded packed `location_ids`
    /// produced by [`encode_packed_u32`].
    ///
    /// Produces byte-for-byte identical wire output to
    /// `Record::<Sample, 2, NO_OPT_ZERO>::encode` when `packed_location_ids` contains valid
    /// packed protobuf varints.
    pub fn encode_sample_record<W: Write>(
        &mut self,
        packed_location_ids: &[u8],
        values: &[i64],
        labels: impl IntoIterator<Item = Label>,
        writer: &mut W,
    ) -> io::Result<()> {
        const SAMPLE_TAG: u8 = ((2u32 << 3) | (WireType::LengthDelimited as u32)) as u8;
        const LOCATION_IDS_TAG: u8 = ((1u32 << 3) | (WireType::LengthDelimited as u32)) as u8;
        const VALUES_TAG: u8 = ((2u32 << 3) | (WireType::LengthDelimited as u32)) as u8;
        const LABEL_TAG: u8 = ((3u32 << 3) | (WireType::LengthDelimited as u32)) as u8;
        const LABEL_KEY_TAG: u8 = ((1u32 << 3) | (WireType::Varint as u32)) as u8;
        const LABEL_STR_TAG: u8 = ((2u32 << 3) | (WireType::Varint as u32)) as u8;
        const LABEL_NUM_TAG: u8 = ((3u32 << 3) | (WireType::Varint as u32)) as u8;
        const LABEL_NUM_UNIT_TAG: u8 = ((4u32 << 3) | (WireType::Varint as u32)) as u8;

        self.tail_buf.clear();

        // Field 2: packed values (NO_OPT_ZERO).
        // When values.len() <= 12, max encoded byte length is 120 < 128, so the length
        // prefix is guaranteed to fit in 1 byte and can be backpatched in place.
        if values.len() <= 12 {
            self.tail_buf
                .try_reserve(2 + values.len() * 10)
                .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
            self.tail_buf.push(VALUES_TAG);
            let len_pos = self.tail_buf.len();
            self.tail_buf.push(0);
            let start = self.tail_buf.len();
            for &v in values {
                push_varint_inline(v.cast_unsigned(), &mut self.tail_buf);
            }
            self.tail_buf[len_pos] = (self.tail_buf.len() - start) as u8;
        } else {
            self.values_buf.clear();
            let values_hint = values.len().saturating_mul(10);
            self.values_buf
                .try_reserve(values_hint)
                .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
            for &v in values {
                push_varint_inline(v.cast_unsigned(), &mut self.values_buf);
            }
            self.tail_buf
                .try_reserve(
                    1usize
                        .saturating_add(10)
                        .saturating_add(self.values_buf.len()),
                )
                .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
            self.tail_buf.push(VALUES_TAG);
            push_varint_inline(self.values_buf.len() as u64, &mut self.tail_buf);
            self.tail_buf.extend_from_slice(&self.values_buf);
        }

        // Field 3: repeated Label (NO_OPT_ZERO per entry, OPT_ZERO per Label field).
        // Max Label payload is <= 29 bytes (< 128), so its length prefix always fits in 1 byte
        // and is backpatched in place.
        for label in labels {
            self.tail_buf
                .try_reserve(2 + 29)
                .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
            self.tail_buf.push(LABEL_TAG);
            let len_pos = self.tail_buf.len();
            self.tail_buf.push(0);
            let start = self.tail_buf.len();

            let key = u64::from(label.key.value);
            if key != 0 {
                self.tail_buf.push(LABEL_KEY_TAG);
                push_varint_inline(key, &mut self.tail_buf);
            }
            let str_val = u64::from(label.str.value);
            if str_val != 0 {
                self.tail_buf.push(LABEL_STR_TAG);
                push_varint_inline(str_val, &mut self.tail_buf);
            }
            let num = label.num.value;
            if num != 0 {
                self.tail_buf.push(LABEL_NUM_TAG);
                push_varint_inline(num.cast_unsigned(), &mut self.tail_buf);
            }
            let num_unit = u64::from(label.num_unit.value);
            if num_unit != 0 {
                self.tail_buf.push(LABEL_NUM_UNIT_TAG);
                push_varint_inline(num_unit, &mut self.tail_buf);
            }
            self.tail_buf[len_pos] = (self.tail_buf.len() - start) as u8;
        }

        // Write [SAMPLE_TAG, sample_len, LOCATION_IDS_TAG, loc_len] in one small stack buffer,
        // then stream packed_location_ids directly (zero-copy) and tail_buf.
        let mut loc_len_buf = [0u8; 10];
        let loc_len_bytes =
            varint::encode_to_slice(packed_location_ids.len() as u64, &mut loc_len_buf);

        let sample_len = (1u64)
            .saturating_add(loc_len_bytes as u64)
            .saturating_add(packed_location_ids.len() as u64)
            .saturating_add(self.tail_buf.len() as u64);

        let mut hdr = [0u8; 22];
        hdr[0] = SAMPLE_TAG;
        let mut sample_len_buf = [0u8; 10];
        let sample_len_bytes = varint::encode_to_slice(sample_len, &mut sample_len_buf);
        hdr[1..1 + sample_len_bytes].copy_from_slice(&sample_len_buf[..sample_len_bytes]);
        let mut pos = 1 + sample_len_bytes;
        hdr[pos] = LOCATION_IDS_TAG;
        pos += 1;
        hdr[pos..pos + loc_len_bytes].copy_from_slice(&loc_len_buf[..loc_len_bytes]);
        pos += loc_len_bytes;

        writer.write_all(&hdr[..pos])?;
        if !packed_location_ids.is_empty() {
            writer.write_all(packed_location_ids)?;
        }
        writer.write_all(&self.tail_buf)
    }
}

#[cfg(feature = "prost_impls")]
impl From<Sample<'_>> for prost_impls::Sample {
    fn from(sample: Sample) -> Self {
        // If the prost file is regenerated, this may pick up new members.
        #[allow(clippy::needless_update)]
        Self {
            location_ids: Vec::from_iter(sample.location_ids.value.iter().copied()),
            values: Vec::from_iter(sample.values.value.iter().copied()),
            labels: sample
                .labels
                .iter()
                .map(|field| field.value)
                .map(prost_impls::Label::from)
                .collect(),
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bolero::generator::TypeGenerator;
    use prost::Message;

    #[cfg_attr(miri, ignore = "no unsafe in path; safe-code encode plus prost decode")]
    #[test]
    fn empty() {
        let sample = Sample {
            location_ids: [].as_slice().into(),
            values: [].as_slice().into(),
            labels: &[],
        };
        let prost_sample = prost_impls::Sample {
            location_ids: vec![],
            values: vec![],
            labels: vec![],
        };

        use prost::Message;
        let len = sample.proto_len() as usize;
        let mut buffer = Vec::with_capacity(len);
        sample.encode(&mut buffer).unwrap();
        let roundtrip = prost_impls::Sample::decode(buffer.as_slice()).unwrap();
        assert_eq!(prost_sample, roundtrip);
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; safe-code encode plus prost decode")]
    #[test]
    fn roundtrip() {
        let locations = Vec::<u64>::produce();
        let values = Vec::<i64>::produce();
        let labels = Vec::<Label>::produce();

        bolero::check!()
            .with_generator((locations, values, labels))
            .for_each(|(location_ids, values, labels)| {
                let labels = labels
                    .iter()
                    .map(|l| Record::<_, 3, NO_OPT_ZERO>::from(*l))
                    .collect::<Vec<_>>();
                let sample = Sample {
                    location_ids: Record::from(location_ids.as_slice()),
                    values: Record::from(values.as_slice()),
                    labels: labels.as_slice(),
                };

                let prost_sample = prost_impls::Sample::from(sample);

                let mut buffer = Vec::with_capacity(sample.proto_len() as usize);
                sample.encode(&mut buffer).unwrap();
                let roundtrip = prost_impls::Sample::decode(buffer.as_slice()).unwrap();
                assert_eq!(prost_sample, roundtrip);

                let mut buffer2 = Vec::with_capacity(sample.proto_len() as usize);
                prost_sample.encode(&mut buffer2).unwrap();
                let roundtrip2 = prost_impls::Sample::decode(buffer2.as_slice()).unwrap();
                assert_eq!(roundtrip, roundtrip2);
            });
    }

    #[test]
    fn sample_encoder_matches_record_encode_byte_for_byte() {
        let locations = Vec::<u32>::produce();
        let values = Vec::<i64>::produce();
        let labels = Vec::<Label>::produce();
        let mut encoder = SampleEncoder::new();
        let mut packed_locations = Vec::new();

        bolero::check!()
            .with_generator((locations, values, labels))
            .for_each(|(location_ids, values, labels)| {
                let location_ids_u64: Vec<u64> =
                    location_ids.iter().copied().map(u64::from).collect();
                let record_labels = labels
                    .iter()
                    .map(|l| Record::<_, 3, NO_OPT_ZERO>::from(*l))
                    .collect::<Vec<_>>();
                let sample = Sample {
                    location_ids: Record::from(location_ids_u64.as_slice()),
                    values: Record::from(values.as_slice()),
                    labels: record_labels.as_slice(),
                };

                let mut expected = Vec::new();
                Record::<_, 2, NO_OPT_ZERO>::from(sample)
                    .encode(&mut expected)
                    .unwrap();

                encode_packed_u32(location_ids.iter().copied(), &mut packed_locations).unwrap();
                let mut actual = Vec::new();
                encoder
                    .encode_sample_record(
                        &packed_locations,
                        values.as_slice(),
                        labels.iter().copied(),
                        &mut actual,
                    )
                    .unwrap();

                assert_eq!(expected, actual);
            });
    }

    #[test]
    fn sample_encoder_large_sample_matches_record_encode() {
        // Exercises >12 values (values_buf fallback) and >= 16,384-byte payload (3-byte outer len).
        let location_ids: Vec<u32> = (1..=6_000).map(|i| i * 100).collect();
        let location_ids_u64: Vec<u64> = location_ids.iter().copied().map(u64::from).collect();
        let values: Vec<i64> = (-20..20).collect();
        let labels = vec![Label::default()];
        let record_labels = vec![Record::<_, 3, NO_OPT_ZERO>::from(Label::default())];
        let sample = Sample {
            location_ids: Record::from(location_ids_u64.as_slice()),
            values: Record::from(values.as_slice()),
            labels: record_labels.as_slice(),
        };

        let mut expected = Vec::new();
        Record::<_, 2, NO_OPT_ZERO>::from(sample)
            .encode(&mut expected)
            .unwrap();
        assert!(expected.len() >= 16_384);

        let mut packed_locations = Vec::new();
        encode_packed_u32(location_ids, &mut packed_locations).unwrap();
        let mut encoder = SampleEncoder::new();
        let mut actual = Vec::new();
        encoder
            .encode_sample_record(&packed_locations, &values, labels, &mut actual)
            .unwrap();

        assert_eq!(expected, actual);
    }
}
