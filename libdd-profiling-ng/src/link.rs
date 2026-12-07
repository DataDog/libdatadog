// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The link from a sample to the span it was taken in.

/// Represents an OpenTelemetry link to the span a sample was taken in.
///
/// All zeros means no span (e.g. it's empty).
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Link {
    /// The trace ID in big-enddian format.
    pub trace_id: [u8; 16],
    /// The span ID in big-enddian format.
    pub span_id: [u8; 8],
}

impl Link {
    /// Creates an empty link (all bytes are zero).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            trace_id: [0u8; 16],
            span_id: [0u8; 8],
        }
    }

    /// Create a link from u64 parts.
    ///
    /// Tracers usually hold trace ID as two u64 pairs and a u64 span id. This
    /// constructor creates a Link from that format.
    ///
    /// It uses two parameters for high and low parts of the trace ID to name
    /// the high/low parts, which a tuple (u64, u64) wouldn't.
    #[must_use]
    pub const fn from_parts(trace_id_high: u64, trace_id_low: u64, span_id: u64) -> Self {
        let high = trace_id_high.to_be_bytes();
        let low = trace_id_low.to_be_bytes();
        let mut trace_id = [0; 16];
        let mut i = 0;
        while i < 8 {
            trace_id[i] = high[i];
            trace_id[i + 8] = low[i];
            i += 1;
        }
        Self {
            trace_id,
            span_id: span_id.to_be_bytes(),
        }
    }

    /// Whether this is the empty link: every byte is 0.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        // `==` isn't usable in a `const fn`, so check the bytes one by one.
        let mut i = 0;
        while i < self.trace_id.len() {
            if self.trace_id[i] != 0 {
                return false;
            }
            i += 1;
        }
        let mut i = 0;
        while i < self.span_id.len() {
            if self.span_id[i] != 0 {
                return false;
            }
            i += 1;
        }
        true
    }

    /// The trace id as its high and low 64 bits, the inverse of
    /// [`Link::from_parts`].
    #[must_use]
    pub const fn trace_id_parts(&self) -> (u64, u64) {
        let mut high = [0; 8];
        let mut low = [0; 8];
        let mut i = 0;
        while i < 8 {
            high[i] = self.trace_id[i];
            low[i] = self.trace_id[i + 8];
            i += 1;
        }
        (u64::from_be_bytes(high), u64::from_be_bytes(low))
    }

    /// The span id as a `u64`, the form Datadog uses.
    #[must_use]
    pub const fn span_id_u64(&self) -> u64 {
        u64::from_be_bytes(self.span_id)
    }
}

impl Default for Link {
    /// The empty link, the same as [`Link::new`].
    fn default() -> Self {
        Self::new()
    }
}

const _: () = assert!(size_of::<Link>() == 24 && align_of::<Link>() == 1);

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg_attr(miri, ignore = "pure link bit packing; no unsafe in path")]
    #[test]
    fn default_is_empty() {
        assert!(Link::new().is_empty());
        assert!(Link::default().is_empty());
        assert!(Link::from_parts(0, 0, 0).is_empty());
    }

    #[cfg_attr(miri, ignore = "pure link bit packing; no unsafe in path")]
    #[test]
    fn any_nonzero_part_makes_it_non_empty() {
        assert!(!Link::from_parts(1, 0, 0).is_empty());
        assert!(!Link::from_parts(0, 1, 0).is_empty());
        assert!(!Link::from_parts(0, 0, 1).is_empty());
    }

    #[cfg_attr(miri, ignore = "pure link bit packing; no unsafe in path")]
    #[test]
    fn parts_round_trip() {
        for (high, low, span) in [
            (0, 0, 0),
            (0, u64::MAX, 7),
            (u64::MAX, 0, 0),
            (u64::MAX, u64::MAX, u64::MAX),
            (0x1234_5678_9ABC_DEF0, 0x0FED_CBA9_8765_4321, 42),
        ] {
            let link = Link::from_parts(high, low, span);
            assert_eq!(link.trace_id_parts(), (high, low));
            assert_eq!(link.span_id_u64(), span);
        }
    }

    #[cfg_attr(miri, ignore = "pure link bit packing; no unsafe in path")]
    #[test]
    fn ids_are_big_endian() {
        // Every byte differs and the top bit is set in each half, so a byte
        // dropped, duplicated, swapped or sign-extended would show.
        let high = 0xF1E2_D3C4_B5A6_9788_u64;
        let low = 0x8877_6655_4433_22F1_u64;
        let span = 0xFEDC_BA98_7654_3210_u64;
        let link = Link::from_parts(high, low, span);
        assert_eq!(
            link.trace_id,
            [
                0xF1, 0xE2, 0xD3, 0xC4, 0xB5, 0xA6, 0x97, 0x88, // high
                0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0xF1, // low
            ]
        );
        assert_eq!(
            link.span_id,
            [0xFE, 0xDC, 0xBA, 0x98, 0x76, 0x54, 0x32, 0x10]
        );
        assert_eq!(link.trace_id_parts(), (high, low));
        assert_eq!(link.span_id_u64(), span);
    }

    #[cfg_attr(miri, ignore = "pure link bit packing; no unsafe in path")]
    #[test]
    fn a_span_without_a_trace_id_is_a_link() {
        // A runtime that tracks only span ids still links its samples.
        let link = Link::from_parts(0, 0, 9);
        assert!(!link.is_empty());
        assert_eq!(link.trace_id_parts(), (0, 0));
    }
}
