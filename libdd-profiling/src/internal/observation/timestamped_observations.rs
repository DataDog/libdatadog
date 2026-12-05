// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Used to store timestamped observations in a compressed buffer. Assumption is that we don't need
//! this data until
// serialization, so it's better to pack it in while we're holding it.

use super::super::LabelSetId;
use super::super::Sample;
use super::super::StackTraceId;
use crate::collections::identifiable::Id;
use crate::internal::Timestamp;
use crate::profiles::{DefaultObservationCodec as DefaultCodec, ObservationCodec};
use byteorder::{NativeEndian, ReadBytesExt};
use std::io::{self, BufReader, BufWriter, Read, Write};

pub type TimestampedObservations = TimestampedObservationsImpl<DefaultCodec>;

pub struct TimestampedObservationsImpl<C: ObservationCodec> {
    compressed_timestamped_data: BufWriter<C::Encoder>,
    sample_types_len: usize,
}

pub struct TimestampedObservationsIterImpl<C: ObservationCodec> {
    decoder: BufReader<C::Decoder>,
    sample_types_len: usize,
}

/// Maximum number of `i64` sample values packed into a single stack record buffer
/// during read/write. Larger value counts fall back to per-value I/O.
const INLINE_MAX_VALUES: usize = 8;

/// Buffer size for `BufReader` wrapping the observation decoder during serialization,
/// avoiding one `ZSTD_decompressStream` call per sample.
const DECODER_BUF_SIZE: usize = 32 * 1024;

impl<C: ObservationCodec> TimestampedObservationsImpl<C> {
    // As documented in the internal Datadog doc "Ruby timeline memory fragmentation impact
    // investigation", allowing the timeline storage vec to slowly expand creates A LOT of
    // memory fragmentation for apps that employ multiple threads.
    // To avoid this, we've picked a default buffer size of 1MB that very rarely needs to grow, and
    // when it does, is expected to grow in larger steps.
    const DEFAULT_BUFFER_SIZE: usize = 1024 * 1024;

    // Protobufs can't exceed 2 GiB, if our observations grow this large, then
    // the profile as a whole would defintely exceed this.
    const MAX_CAPACITY: usize = i32::MAX as usize;

    pub fn try_new(sample_types_len: usize) -> io::Result<Self> {
        Ok(Self {
            compressed_timestamped_data: BufWriter::with_capacity(
                C::recommended_input_buf_size(),
                C::new_encoder(Self::DEFAULT_BUFFER_SIZE, Self::MAX_CAPACITY)?,
            ),
            sample_types_len,
        })
    }

    pub fn add(&mut self, sample: Sample, ts: Timestamp, values: &[i64]) -> anyhow::Result<()> {
        anyhow::ensure!(
            values.len() == self.sample_types_len,
            "expected {} sample values, got {}",
            self.sample_types_len,
            values.len()
        );
        // We explicitly turn the data into a stream of bytes, feeding it to the compressor.
        // @ivoanjo: I played with introducing a structure to serialize it all-at-once, but it seems
        // to be a lot of boilerplate (of which cost I'm not sure) to basically do the same
        // as these few lines so in the end I came back to this.

        let stack_trace_id: u32 = sample.stacktrace.into();
        let labels_id: u32 = sample.labels.into();
        let timestamp = i64::from(ts);

        if values.len() <= INLINE_MAX_VALUES {
            let mut rec = [0u8; 16 + INLINE_MAX_VALUES * 8];
            rec[0..4].copy_from_slice(&stack_trace_id.to_ne_bytes());
            rec[4..8].copy_from_slice(&labels_id.to_ne_bytes());
            rec[8..16].copy_from_slice(&timestamp.to_ne_bytes());
            for (i, v) in values.iter().enumerate() {
                let off = 16 + i * 8;
                rec[off..off + 8].copy_from_slice(&v.to_ne_bytes());
            }
            self.compressed_timestamped_data
                .write_all(&rec[..16 + values.len() * 8])?;
        } else {
            self.compressed_timestamped_data
                .write_all(&stack_trace_id.to_ne_bytes())?;
            self.compressed_timestamped_data
                .write_all(&labels_id.to_ne_bytes())?;
            self.compressed_timestamped_data
                .write_all(&timestamp.to_ne_bytes())?;
            for v in values {
                self.compressed_timestamped_data
                    .write_all(&v.to_ne_bytes())?;
            }
        }

        Ok(())
    }

    pub fn try_into_iter(self) -> io::Result<TimestampedObservationsIterImpl<C>> {
        let encoder = self
            .compressed_timestamped_data
            .into_inner()
            .map_err(|e| e.into_error())?;
        Ok(TimestampedObservationsIterImpl {
            decoder: BufReader::with_capacity(DECODER_BUF_SIZE, C::encoder_into_decoder(encoder)?),
            sample_types_len: self.sample_types_len,
        })
    }
}

impl<C: ObservationCodec> TimestampedObservationsIterImpl<C> {
    /// Decodes the next observation into `values`, reusing its existing allocation.
    pub fn next_into(&mut self, values: &mut Vec<i64>) -> Option<(Sample, Timestamp)> {
        let (stacktrace, labels, ts) = if self.sample_types_len <= INLINE_MAX_VALUES {
            let rec_len = 16 + self.sample_types_len * 8;
            let mut rec = [0u8; 16 + INLINE_MAX_VALUES * 8];
            self.decoder.read_exact(&mut rec[..rec_len]).ok()?;
            let stacktrace = u32::from_ne_bytes([rec[0], rec[1], rec[2], rec[3]]);
            let labels = u32::from_ne_bytes([rec[4], rec[5], rec[6], rec[7]]);
            let ts = i64::from_ne_bytes([
                rec[8], rec[9], rec[10], rec[11], rec[12], rec[13], rec[14], rec[15],
            ]);
            values.clear();
            for i in 0..self.sample_types_len {
                let off = 16 + i * 8;
                values.push(i64::from_ne_bytes([
                    rec[off],
                    rec[off + 1],
                    rec[off + 2],
                    rec[off + 3],
                    rec[off + 4],
                    rec[off + 5],
                    rec[off + 6],
                    rec[off + 7],
                ]));
            }
            (stacktrace, labels, ts)
        } else {
            let mut header = [0u8; 16];
            self.decoder.read_exact(&mut header).ok()?;
            let stacktrace = u32::from_ne_bytes([header[0], header[1], header[2], header[3]]);
            let labels = u32::from_ne_bytes([header[4], header[5], header[6], header[7]]);
            let ts = i64::from_ne_bytes([
                header[8], header[9], header[10], header[11], header[12], header[13], header[14],
                header[15],
            ]);
            values.clear();
            for _ in 0..self.sample_types_len {
                values.push(self.decoder.read_i64::<NativeEndian>().ok()?);
            }
            (stacktrace, labels, ts)
        };
        Some((
            Sample {
                stacktrace: StackTraceId::from_offset(stacktrace as usize),
                labels: LabelSetId::from_offset(labels as usize),
            },
            std::num::NonZeroI64::new(ts)?,
        ))
    }
}

impl<C: ObservationCodec> Iterator for TimestampedObservationsIterImpl<C> {
    type Item = (Sample, Timestamp, Vec<i64>);

    fn next(&mut self) -> Option<Self::Item> {
        let mut values = Vec::with_capacity(self.sample_types_len);
        let (sample, ts) = self.next_into(&mut values)?;
        Some((sample, ts, values))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_boundary_value_counts_and_bufreader_refill() {
        for num_values in [0usize, 8, 9] {
            let mut obs = TimestampedObservations::try_new(num_values).unwrap();
            let bad = vec![0i64; num_values + 1];
            let s0 = Sample {
                stacktrace: StackTraceId::from_offset(0),
                labels: LabelSetId::from_offset(0),
            };
            assert!(obs.add(s0, Timestamp::new(1).unwrap(), &bad).is_err());

            // Emit enough records to exceed DECODER_BUF_SIZE (32 KiB) and straddle refill boundaries.
            let record_bytes = 16 + num_values * 8;
            let count = (DECODER_BUF_SIZE / record_bytes) + 25;
            for i in 0..count {
                let sample = Sample {
                    stacktrace: StackTraceId::from_offset(i),
                    labels: LabelSetId::from_offset(i + 1),
                };
                let ts = Timestamp::new((i as i64) + 1).unwrap();
                let vals: Vec<i64> = (0..num_values)
                    .map(|j| (i as i64) * 100 + (j as i64) - 50)
                    .collect();
                obs.add(sample, ts, &vals).unwrap();
            }

            let mut iter = obs.try_into_iter().unwrap();
            let mut buf = Vec::with_capacity(num_values);
            let mut seen = 0usize;
            while let Some((sample, ts)) = iter.next_into(&mut buf) {
                assert_eq!(sample.stacktrace, StackTraceId::from_offset(seen));
                assert_eq!(sample.labels, LabelSetId::from_offset(seen + 1));
                assert_eq!(ts, Timestamp::new((seen as i64) + 1).unwrap());
                let expected: Vec<i64> = (0..num_values)
                    .map(|j| (seen as i64) * 100 + (j as i64) - 50)
                    .collect();
                assert_eq!(buf, expected);
                seen += 1;
            }
            assert_eq!(seen, count);
        }
    }
}
