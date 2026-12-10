// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The `repr(C)` types the C functions take and return.

use core::mem::{align_of, offset_of, size_of};
use libdd_profiling_ng::link::Link;
use libdd_profiling_ng::profile::{SampleType, SampleValue};
use libdd_profiling_ng::tables::{LocationIndex, Mapping};

/// An index into a string table. Index 0 is the empty string.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ddog_prof_StringIndex(pub u32);

/// An index into a function table. Index 0 is the empty function.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ddog_prof_FunctionIndex(pub u32);

/// A function, as in OTLP: names are string indices.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ddog_prof_Function {
    /// The function's name, as shown to people.
    pub name: ddog_prof_StringIndex,
    /// The name the system knows it by, such as a mangled name.
    pub system_name: ddog_prof_StringIndex,
    /// The file it is defined in.
    pub filename: ddog_prof_StringIndex,
}

/// An index into a mapping table. Index 0 is the empty mapping.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ddog_prof_MappingIndex(pub u32);

/// An index into a location table. Index 0 is the empty location.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ddog_prof_LocationIndex(pub u32);

/// An index into a stack table: a list of locations, leaf first. Index 0 is the
/// empty stack.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ddog_prof_StackIndex(pub u32);

/// A memory mapping: a range of an executable or library, and where in the
/// file it came from. All zeros is the empty mapping.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ddog_prof_Mapping {
    /// The first address of the mapping in the process.
    pub memory_start: u64,
    /// The address just past the mapping.
    pub memory_limit: u64,
    /// The offset in the file that `memory_start` corresponds to.
    pub file_offset: u64,
    /// The file's name.
    pub filename: ddog_prof_StringIndex,
    /// The file's build id; index 0 for none.
    pub build_id: ddog_prof_StringIndex,
}

/// A function and a line in it: one frame of what
/// `ddog_prof_StackTable_intern_function_lines` takes.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ddog_prof_Line {
    /// The function.
    pub function: ddog_prof_FunctionIndex,
    /// The line number in the function, or 0 if unknown.
    pub line: u32,
}

/// A place in the code a stack frame is at: one function and line, and the
/// address and mapping it came from, when known.
///
/// Inlined code is one location per inlined call.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ddog_prof_Location {
    /// The mapping the address is in; index 0 for none.
    pub mapping: ddog_prof_MappingIndex,
    /// The function; index 0 for none.
    pub function: ddog_prof_FunctionIndex,
    /// The instruction address, or 0 if unknown.
    pub address: u64,
    /// The line number in the function, or 0 if unknown.
    pub line: u32,
    /// The column in the line, or 0 if unknown (rarely known).
    pub column: u32,
}

/// A value for one sample type, by its position in the profile's types.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ddog_prof_SampleValue {
    /// The position of the sample type, among those the profile was created with.
    pub sample_type: u32,
    /// The value measured.
    pub value: i64,
}

/// One of a profile's value columns, such as `cpu-time` in `nanoseconds`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ddog_prof_SampleType {
    /// The column's name.
    pub name: ddog_prof_StringIndex,
    /// The column's unit.
    pub unit: ddog_prof_StringIndex,
}

/// `ddog_prof_Label::kind`: the value is the UTF-8 string `string`, `string_len`
/// bytes long. The profile keeps its own copy until the next reset.
pub const DDOG_PROF_LABEL_STR: u32 = 0;
/// `ddog_prof_Label::kind`: `num` is a number with unit string index `unit`
/// (0 for none).
pub const DDOG_PROF_LABEL_NUM: u32 = 1;

/// A label. `kind` is one of the `DDOG_PROF_LABEL_*` constants; the fields a
/// kind does not use are ignored.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ddog_prof_Label {
    /// The label's key.
    pub key: ddog_prof_StringIndex,
    /// Which of the `DDOG_PROF_LABEL_*` constants this label is.
    pub kind: u32,
    /// The string, for a string label: UTF-8, not NUL-terminated. May be null
    /// when `string_len` is 0.
    pub string: *const u8,
    /// How many bytes `string` points to.
    pub string_len: usize,
    /// The number, for a numeric label.
    pub num: i64,
    /// The number's unit, for a numeric label; index 0 for none.
    pub unit: ddog_prof_StringIndex,
}

/// A sample to add: its stack (as an index), values, labels and link.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ddog_prof_Sample {
    /// The stack, leaf first: an index into the profile's stack table.
    pub stack: ddog_prof_StackIndex,
    /// The values measured, each sample type at most once.
    pub values: *const ddog_prof_SampleValue,
    /// How many values `values` points to.
    pub values_len: usize,
    /// The labels, in order: order is part of a sample's identity.
    pub labels: *const ddog_prof_Label,
    /// How many labels `labels` points to.
    pub labels_len: usize,
    /// The span the sample was taken in; all zeros for none.
    pub link: Link,
    /// 0 means none.
    pub local_root_span_id: u64,
    /// Unix nanoseconds; 0 for none.
    pub timestamp_ns: i64,
}

// The C mirrors that the hot path reinterprets must match the core exactly.
const _: () = {
    assert!(size_of::<ddog_prof_LocationIndex>() == size_of::<LocationIndex>());
    assert!(align_of::<ddog_prof_LocationIndex>() == align_of::<LocationIndex>());
    assert!(size_of::<ddog_prof_Mapping>() == size_of::<Mapping>());
    assert!(align_of::<ddog_prof_Mapping>() == align_of::<Mapping>());
    assert!(offset_of!(ddog_prof_Mapping, memory_start) == offset_of!(Mapping, memory_start));
    assert!(offset_of!(ddog_prof_Mapping, memory_limit) == offset_of!(Mapping, memory_limit));
    assert!(offset_of!(ddog_prof_Mapping, file_offset) == offset_of!(Mapping, file_offset));
    assert!(offset_of!(ddog_prof_Mapping, filename) == offset_of!(Mapping, filename));
    assert!(offset_of!(ddog_prof_Mapping, build_id) == offset_of!(Mapping, build_id));
    assert!(size_of::<ddog_prof_SampleValue>() == size_of::<SampleValue>());
    assert!(align_of::<ddog_prof_SampleValue>() == align_of::<SampleValue>());
    assert!(offset_of!(ddog_prof_SampleValue, sample_type) == offset_of!(SampleValue, sample_type));
    assert!(offset_of!(ddog_prof_SampleValue, value) == offset_of!(SampleValue, value));
    assert!(size_of::<ddog_prof_SampleType>() == size_of::<SampleType>());
    assert!(align_of::<ddog_prof_SampleType>() == align_of::<SampleType>());
    assert!(offset_of!(ddog_prof_SampleType, name) == offset_of!(SampleType, name));
    assert!(offset_of!(ddog_prof_SampleType, unit) == offset_of!(SampleType, unit));
};
