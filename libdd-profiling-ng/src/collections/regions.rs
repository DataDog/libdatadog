// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Sizes of the hash regions of an interning table.
//!
//! An interning table grows by adding regions, each a [`HashTable`] that
//! fills its bytes, instead of resizing one table. Region 0 and region 1 are
//! one [`BLOCK_BYTES`] block each, and every later region doubles:
//!
//! ```text
//! blocks:  1, 1, 2, 4, 8, …   (region k > 0 is 2^(k-1) blocks)
//! ```
//!
//! So each region is as large as all earlier regions combined, and the total
//! doubles with every region. A block is one 16 KiB page or four 4 KiB pages,
//! and the group count is chosen to fill each region, so a region wastes less
//! than one group to padding on either page size.
//!
//! Ids are below 2^[`ID_BITS`]. [`max_regions`] is the most regions whose
//! capacities sum to at most [`MAX_IDS`], so a table limited to that many
//! regions can compute every id, and the count of ids, with plain `u32`
//! arithmetic and never check for overflow.
//!
//! 28 bits is a multiple of 7, the payload of a protobuf varint byte, so every
//! id encodes in at most 4 bytes. The top 4 bits of a `u32` id are reserved.
//!
//! [`HashTable`]: super::hash_table::HashTable

use super::hash_table::{Bucket, capacity_for_groups, groups_for_bytes};

/// The size unit of regions: one 16 KiB page, or four 4 KiB pages.
pub const BLOCK_BYTES: usize = 16 * 1024;

/// Bits in an id. Ids are stored as `u32`; the bits above these are reserved.
pub const ID_BITS: u32 = 28;

/// The most ids a table holds: ids are `0..MAX_IDS`, so every id is below
/// 2^[`ID_BITS`] and the count of ids fits in a `u32`.
pub const MAX_IDS: usize = 1 << ID_BITS;

/// Blocks in region `k`: 1 for regions 0 and 1, then doubling.
#[inline]
#[must_use]
pub const fn region_blocks(k: usize) -> Option<usize> {
    // Region 0 is one block; region k > 0 is 2^(k-1) blocks.
    let mut blocks = 1_usize;
    let mut j = 1;
    while j < k {
        let Some(doubled) = blocks.checked_mul(2) else {
            return None;
        };
        blocks = doubled;
        j += 1;
    }
    Some(blocks)
}

/// Bytes in region `k`, or `None` if that does not fit in a `usize`.
#[inline]
#[must_use]
pub const fn region_bytes(k: usize) -> Option<usize> {
    match region_blocks(k) {
        Some(blocks) => blocks.checked_mul(BLOCK_BYTES),
        None => None,
    }
}

/// Groups in region `k` for buckets of type `B`.
#[inline]
#[must_use]
pub const fn region_groups<B: Bucket>(k: usize) -> Option<usize> {
    match region_bytes(k) {
        Some(bytes) => Some(groups_for_bytes::<B>(bytes)),
        None => None,
    }
}

/// Entries region `k` holds for buckets of type `B`.
#[inline]
#[must_use]
pub const fn region_capacity<B: Bucket>(k: usize) -> Option<usize> {
    match region_groups::<B>(k) {
        Some(groups) => Some(capacity_for_groups(groups)),
        None => None,
    }
}

/// Entries the first `regions` regions hold together for buckets of type
/// `B`, or `None` past `usize`.
#[must_use]
pub const fn total_capacity<B: Bucket>(regions: usize) -> Option<usize> {
    let mut total = 0_usize;
    let mut k = 0;
    while k < regions {
        let Some(capacity) = region_capacity::<B>(k) else {
            return None;
        };
        let Some(sum) = total.checked_add(capacity) else {
            return None;
        };
        total = sum;
        k += 1;
    }
    Some(total)
}

/// The most regions whose capacities sum to at most [`MAX_IDS`] for buckets
/// of type `B`. Every id in a table with this many regions or fewer is below
/// 2^[`ID_BITS`].
#[must_use]
pub const fn max_regions<B: Bucket>() -> usize {
    let mut total = 0_usize;
    let mut k = 0;
    loop {
        let Some(capacity) = region_capacity::<B>(k) else {
            return k;
        };
        // total <= MAX_IDS, so the subtraction cannot wrap.
        if capacity > MAX_IDS - total {
            return k;
        }
        total += capacity;
        k += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::super::hash_table::bytes_per_group;
    use super::*;

    /// String tables: an arena offset and an id per bucket.
    type StrBucket = [u32; 2];
    /// Fixed-size tables, such as functions: an id per bucket.
    type IdBucket = u32;

    #[test]
    fn regions_double_after_repeating_the_first() {
        let blocks: [_; 6] = core::array::from_fn(|k| region_blocks(k).unwrap());
        assert_eq!(blocks, [1, 1, 2, 4, 8, 16]);
        assert_eq!(region_bytes(0), Some(BLOCK_BYTES));
        assert_eq!(region_bytes(3), Some(4 * BLOCK_BYTES));
        // Each region is as large as all earlier ones combined.
        for k in 1..20 {
            let earlier: usize = (0..k).map(|j| region_blocks(j).unwrap()).sum();
            assert_eq!(region_blocks(k).unwrap(), earlier.max(1));
        }
    }

    #[test]
    fn string_regions_fill_their_blocks() {
        let groups: [_; 5] = core::array::from_fn(|k| region_groups::<StrBucket>(k).unwrap());
        assert_eq!(groups, [113, 113, 227, 455, 910]);
        assert_eq!(region_capacity::<StrBucket>(0), Some(1_582));
        assert_eq!(region_capacity::<StrBucket>(2), Some(3_178));
    }

    #[test]
    fn id_regions_fill_their_blocks() {
        let groups: [_; 5] = core::array::from_fn(|k| region_groups::<IdBucket>(k).unwrap());
        assert_eq!(groups, [204, 204, 409, 819, 1_638]);
        assert_eq!(region_capacity::<IdBucket>(0), Some(2_856));
    }

    #[test]
    fn padding_is_less_than_one_group() {
        // Beyond the id limit too: the geometry holds for every region size.
        for k in 0..24 {
            for (per_group, groups) in [
                (
                    bytes_per_group::<StrBucket>(),
                    region_groups::<StrBucket>(k),
                ),
                (bytes_per_group::<IdBucket>(), region_groups::<IdBucket>(k)),
            ] {
                let padding = region_bytes(k).unwrap() - groups.unwrap() * per_group;
                assert!(padding < per_group, "region {k}: {padding} bytes");
            }
        }
    }

    #[test]
    fn max_regions_is_the_most_that_fit_28_bit_ids() {
        assert_eq!(MAX_IDS, 268_435_456);
        assert_eq!(max_regions::<StrBucket>(), 18);
        assert_eq!(total_capacity::<StrBucket>(18), Some(208_783_008));
        assert!(total_capacity::<StrBucket>(19).unwrap() > MAX_IDS);
        assert_eq!(max_regions::<IdBucket>(), 17);
        assert_eq!(total_capacity::<IdBucket>(17), Some(187_904_696));
        assert!(total_capacity::<IdBucket>(18).unwrap() > MAX_IDS);
        // The largest id and the count both fit in a u32.
        assert!(u32::try_from(MAX_IDS).is_ok());
    }

    #[test]
    fn oversized_regions_are_none() {
        assert_eq!(region_blocks(65), None);
        assert_eq!(region_bytes(64), None);
        assert_eq!(region_capacity::<IdBucket>(200), None);
        assert_eq!(total_capacity::<IdBucket>(100), None);
    }
}
