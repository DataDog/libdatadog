// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Sixteen control bytes scanned together, using SSE2 on `x86_64`, NEON on
//! aarch64, and a scalar loop elsewhere.
//!
//! A control byte of zero means empty, and an occupied control is
//! `0x80 | (hash & 0x7f)`. Zero-filled memory is therefore an empty table.

/// Number of buckets that share one group of control bytes.
pub const GROUP_WIDTH: usize = 16;

/// The control byte of an empty bucket.
pub const EMPTY: u8 = 0;

/// Sixteen control bytes, aligned for a single SIMD load.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Group(pub [u8; GROUP_WIDTH]);

impl Group {
    /// A group whose sixteen buckets are all empty.
    pub const EMPTY: Self = Self([EMPTY; GROUP_WIDTH]);

    /// Buckets whose control byte equals `tag`.
    #[inline]
    #[must_use]
    pub fn match_tag(&self, tag: u8) -> BitMask {
        Window::load(&self.0).match_tag(tag)
    }

    /// Buckets that are empty.
    #[inline]
    #[must_use]
    pub fn match_empty(&self) -> BitMask {
        Window::load(&self.0).match_empty()
    }

    /// Buckets that are occupied: any control byte with its high bit set.
    #[inline]
    #[must_use]
    pub fn match_full(&self) -> BitMask {
        Window::load(&self.0).match_full()
    }
}

/// A loaded SIMD window, not necessarily aligned to a logical group.
pub(super) struct Window(imp::Vector);

impl Window {
    #[inline]
    pub(super) fn load(bytes: &[u8; GROUP_WIDTH]) -> Self {
        Self(imp::load(bytes))
    }

    #[inline]
    pub(super) fn match_tag(&self, tag: u8) -> BitMask {
        imp::match_byte(&self.0, tag)
    }

    #[inline]
    pub(super) fn match_empty(&self) -> BitMask {
        self.match_tag(EMPTY)
    }

    #[inline]
    pub(super) fn match_full(&self) -> BitMask {
        imp::match_high_bit(&self.0)
    }
}

/// Storage for a [`BitMask`]. On aarch64 each bucket owns a 4-bit nibble, the
/// shape a NEON narrowing shift produces directly; elsewhere each bucket owns
/// one bit.
#[cfg(target_arch = "aarch64")]
type Bits = u64;
#[cfg(not(target_arch = "aarch64"))]
type Bits = u16;

/// Bits per bucket in a [`BitMask`].
#[cfg(target_arch = "aarch64")]
const STRIDE: u32 = 4;
#[cfg(not(target_arch = "aarch64"))]
const STRIDE: u32 = 1;

/// The buckets of a group that matched, as one marker bit per bucket: bucket
/// `i` is the top bit of its `STRIDE`-bit slot, and every other bit is clear.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BitMask(Bits);

impl BitMask {
    /// The mask whose buckets are the set bits of `lanes`: bit `i` is
    /// bucket `i`.
    #[inline]
    #[must_use]
    pub const fn from_lanes(lanes: u16) -> Self {
        let mut bits: Bits = 0;
        // One lane per bit of `lanes`: u16::BITS is GROUP_WIDTH.
        let mut lane = 0_u32;
        while lane < u16::BITS {
            if lanes & (1 << lane) != 0 {
                bits |= 1 << (lane * STRIDE + (STRIDE - 1));
            }
            lane += 1;
        }
        Self(bits)
    }

    /// The lowest set bucket, if any. The result is always below
    /// [`GROUP_WIDTH`].
    #[inline]
    #[must_use]
    pub const fn lowest(self) -> Option<usize> {
        lowest_bit(self.0)
    }
}

impl IntoIterator for BitMask {
    type Item = usize;
    type IntoIter = BitMaskIter;

    #[inline]
    fn into_iter(self) -> BitMaskIter {
        BitMaskIter(self.0)
    }
}

/// The set buckets of a [`BitMask`], lowest first. Each step clears the
/// marker bit it yields.
#[derive(Clone, Debug)]
pub struct BitMaskIter(Bits);

impl Iterator for BitMaskIter {
    type Item = usize;

    #[inline]
    fn next(&mut self) -> Option<usize> {
        let bit = lowest_bit(self.0)?;
        // Each bucket has one marker bit, so clearing the lowest set bit
        // clears the whole bucket.
        self.0 &= self.0 - 1;
        Some(bit)
    }
}

#[inline]
const fn lowest_bit(bits: Bits) -> Option<usize> {
    if bits == 0 {
        None
    } else {
        // A nonzero mask has a marker below bit 16 × STRIDE, so the quotient
        // is below 16; the mask documents it.
        Some((bits.trailing_zeros() / STRIDE) as usize & (GROUP_WIDTH - 1))
    }
}

#[cfg(target_arch = "x86_64")]
mod imp {
    use super::{BitMask, GROUP_WIDTH};
    use core::arch::x86_64::{
        __m128i, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_set1_epi8,
    };

    pub(super) type Vector = __m128i;

    /// SAFETY (every unsafe block in this module): SSE2 is part of the `x86_64`
    /// baseline. The load reads 16 initialized bytes and needs no alignment.
    #[inline]
    pub(super) fn load(bytes: &[u8; GROUP_WIDTH]) -> Vector {
        // SAFETY: see the module note above.
        unsafe { _mm_loadu_si128(bytes.as_ptr().cast()) }
    }

    /// `_mm_movemask_epi8` sets only the low 16 bits (one per lane).
    #[inline]
    #[allow(clippy::cast_possible_truncation, reason = "movemask fits in 16 bits")]
    const fn low16(mask: i32) -> BitMask {
        BitMask(mask.cast_unsigned() as u16)
    }

    #[inline]
    pub(super) fn match_byte(vector: &Vector, byte: u8) -> BitMask {
        // SAFETY: see the note on `load`.
        low16(unsafe {
            _mm_movemask_epi8(_mm_cmpeq_epi8(*vector, _mm_set1_epi8(byte.cast_signed())))
        })
    }

    #[inline]
    pub(super) fn match_high_bit(vector: &Vector) -> BitMask {
        // SAFETY: see the note on `load`.
        low16(unsafe { _mm_movemask_epi8(*vector) })
    }
}

#[cfg(target_arch = "aarch64")]
mod imp {
    use super::{BitMask, GROUP_WIDTH};
    use core::arch::aarch64::{
        uint8x16_t, vceqq_u8, vcltzq_s8, vdupq_n_u8, vget_lane_u64, vld1q_u8, vreinterpret_u64_u8,
        vreinterpretq_s8_u8, vreinterpretq_u16_u8, vshrn_n_u16,
    };

    pub(super) type Vector = uint8x16_t;

    /// SAFETY (every unsafe block in this module): NEON is part of the
    /// aarch64 baseline. The load reads 16 initialized, readable bytes.
    #[inline]
    pub(super) fn load(bytes: &[u8; GROUP_WIDTH]) -> Vector {
        // SAFETY: see the module note above.
        unsafe { vld1q_u8(bytes.as_ptr()) }
    }

    /// Packs lanes that are all-ones or all-zeros into a nibble per lane: a
    /// narrowing shift right by 4 keeps the middle byte of each 16-bit pair,
    /// so lane `i` becomes nibble `i` of the 64-bit result. Keeping the top
    /// bit of each nibble leaves one marker per lane. This replaces the
    /// horizontal adds a 16-bit mask would need, which measured slower.
    #[inline]
    fn pack(lanes: uint8x16_t) -> BitMask {
        // SAFETY: see the note on `load`.
        let nibbles = unsafe {
            vget_lane_u64::<0>(vreinterpret_u64_u8(vshrn_n_u16::<4>(vreinterpretq_u16_u8(
                lanes,
            ))))
        };
        BitMask(nibbles & 0x8888_8888_8888_8888)
    }

    #[inline]
    pub(super) fn match_byte(vector: &Vector, byte: u8) -> BitMask {
        // SAFETY: see the note on `load`.
        pack(unsafe { vceqq_u8(*vector, vdupq_n_u8(byte)) })
    }

    #[inline]
    pub(super) fn match_high_bit(vector: &Vector) -> BitMask {
        // SAFETY: see the note on `load`.
        pack(unsafe { vcltzq_s8(vreinterpretq_s8_u8(*vector)) })
    }
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
mod imp {
    use super::GROUP_WIDTH;
    pub(super) use super::scalar::{match_byte, match_high_bit};

    pub(super) type Vector = [u8; GROUP_WIDTH];

    #[inline]
    pub(super) const fn load(bytes: &[u8; GROUP_WIDTH]) -> Vector {
        *bytes
    }
}

/// Portable reference implementation. It is the fallback on other targets and
/// the oracle the SIMD paths are tested against.
#[cfg(any(test, not(any(target_arch = "x86_64", target_arch = "aarch64"))))]
pub mod scalar {
    use super::{BitMask, GROUP_WIDTH};

    #[inline]
    pub fn match_byte(bytes: &[u8; GROUP_WIDTH], byte: u8) -> BitMask {
        let mut lanes = 0_u16;
        for (lane, &control) in bytes.iter().enumerate() {
            lanes |= u16::from(control == byte) << lane;
        }
        BitMask::from_lanes(lanes)
    }

    #[inline]
    pub fn match_high_bit(bytes: &[u8; GROUP_WIDTH]) -> BitMask {
        let mut lanes = 0_u16;
        for (lane, &control) in bytes.iter().enumerate() {
            lanes |= u16::from(control >> 7) << lane;
        }
        BitMask::from_lanes(lanes)
    }
}
