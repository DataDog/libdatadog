// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The record types: strings, functions, mappings, locations, and stacks.

use super::{
    Arena, FunctionIndex, Inline, LocationIndex, MappingIndex, Record, Slices, Storage, StringIndex,
};
use crate::collections::hash_table::Bucket;

/// UTF-8 strings, stored in an arena. Index 0 is the empty string.
impl Record for str {
    type Key<'a> = &'a Self;
    type Storage = Arena;
    const ZERO: &'static Self = "";

    fn encode(key: Self::Key<'_>) -> <Arena as Storage>::Item<'_> {
        key.as_bytes()
    }

    unsafe fn decode(item: <Arena as Storage>::Item<'_>) -> Self::Key<'_> {
        // SAFETY: the bytes came from `encode`, which takes a `&str`.
        unsafe { core::str::from_utf8_unchecked(item) }
    }
}

/// A function, as in OTLP's `Function` message. Index 0 is all zeros.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct Function {
    /// The function's name, as shown to people.
    pub name: StringIndex,
    /// The name the system knows it by, such as a mangled name.
    pub system_name: StringIndex,
    /// The file it is defined in.
    pub filename: StringIndex,
}

// SAFETY: three `u32`s (`Index` is a transparent `u32`): every bit pattern is a
// valid value, there is no padding, and the alignment is 4.
unsafe impl Bucket for Function {}

impl Record for Function {
    type Key<'a> = Self;
    type Storage = Inline<Self>;
    const ZERO: Self = Self {
        name: StringIndex::ZERO,
        system_name: StringIndex::ZERO,
        filename: StringIndex::ZERO,
    };

    fn encode(key: Self::Key<'_>) -> <Inline<Self> as Storage>::Item<'_> {
        key
    }

    unsafe fn decode(item: <Inline<Self> as Storage>::Item<'_>) -> Self::Key<'_> {
        item
    }
}

/// A memory mapping, as in pprof: a range of an executable or library, and
/// where in the file it came from. Index 0 is all zeros: no mapping.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct Mapping {
    /// The first address of the mapping in the process.
    pub memory_start: u64,
    /// The address just past the mapping.
    pub memory_limit: u64,
    /// The offset in the file that `memory_start` corresponds to.
    pub file_offset: u64,
    /// The file's name.
    pub filename: StringIndex,
    /// The file's build id, if it has one.
    pub build_id: StringIndex,
}

// SAFETY: three `u64`s and two `u32`s, which add up to 32 bytes with no padding:
// every bit pattern is a valid value, and the alignment is 8.
unsafe impl Bucket for Mapping {}

impl Record for Mapping {
    type Key<'a> = Self;
    type Storage = Inline<Self>;
    const ZERO: Self = Self {
        memory_start: 0,
        memory_limit: 0,
        file_offset: 0,
        filename: StringIndex::ZERO,
        build_id: StringIndex::ZERO,
    };

    fn encode(key: Self::Key<'_>) -> <Inline<Self> as Storage>::Item<'_> {
        key
    }

    unsafe fn decode(item: <Inline<Self> as Storage>::Item<'_>) -> Self::Key<'_> {
        item
    }
}

/// A place in the code a stack frame is at: one function and line, and the
/// address and mapping it came from, when known.
///
/// Inlined code is not folded into one location: each inlined call is its own
/// location in the stack. Index 0 is the empty location, all zeros.
//
// TODO: locations may need more index bits than functions. Every table is
// capped at 2^28 indices (`MAX_INDICES`), but a function has a location per
// sampled line, and address-based locations add one per return address, so a
// long-lived process can have far more locations than functions. 2^28
// locations is roughly 7.5 GiB of tables: large for telemetry, but within
// reach of large machines. A per-record cap (e.g. `Record::INDEX_BITS`) would
// let locations, and possibly stacks, go to 32 bits.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct Location {
    /// The mapping the address is in; index 0 for none.
    pub mapping: MappingIndex,
    /// The function; index 0 for none.
    pub function: FunctionIndex,
    /// The instruction address, or 0 if unknown.
    pub address: u64,
    /// The line number in the function, or 0 if unknown.
    pub line: u32,
    /// The column in the line, or 0 if unknown. pprof and OTLP both have it,
    /// though profilers rarely know it; it mostly fills what would otherwise be
    /// padding (an inline record must have no uninitialized bytes).
    pub column: u32,
}

// SAFETY: four `u32`s and a `u64`, 24 bytes with no padding: every bit pattern
// is a valid value, and the alignment is 8.
unsafe impl Bucket for Location {}

impl Record for Location {
    type Key<'a> = Self;
    type Storage = Inline<Self>;
    const ZERO: Self = Self {
        mapping: MappingIndex::ZERO,
        function: FunctionIndex::ZERO,
        address: 0,
        line: 0,
        column: 0,
    };

    fn encode(key: Self::Key<'_>) -> <Inline<Self> as Storage>::Item<'_> {
        key
    }

    unsafe fn decode(item: <Inline<Self> as Storage>::Item<'_>) -> Self::Key<'_> {
        item
    }
}

/// A stack is a list of locations, leaf first. Index 0 is the empty stack.
impl Record for [LocationIndex] {
    type Key<'a> = &'a Self;
    type Storage = Slices<(), LocationIndex>;
    const ZERO: &'static Self = &[];

    fn encode(key: Self::Key<'_>) -> <Self::Storage as Storage>::Item<'_> {
        ((), key)
    }

    unsafe fn decode(item: <Self::Storage as Storage>::Item<'_>) -> Self::Key<'_> {
        item.1
    }
}
