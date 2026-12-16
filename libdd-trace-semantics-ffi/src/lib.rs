// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#![cfg_attr(not(test), deny(clippy::panic))]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::expect_used))]
#![cfg_attr(not(test), deny(clippy::todo))]
#![cfg_attr(not(test), deny(clippy::unimplemented))]

//! C bindings for [`libdd_trace_semantics`]: read-only access to the trace semantics registry.
//!
//! Every string and slice returned here is borrowed from static data. Callers must not free
//! them, and strings are not NUL-terminated.

use core::ptr::NonNull;
use std::sync::OnceLock;

use libdd_trace_semantics::{Condition, Entry, Predicate, Provider, ValueType};
use libdd_types_ffi::slice::AsBytes;
use libdd_types_ffi::{CharSlice, Slice};

#[cfg(all(feature = "catch_panic", panic = "unwind"))]
macro_rules! catch_panic {
    ($f:expr, $err:expr) => {
        match std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| $f)) {
            Ok(ret) => ret,
            Err(info) => {
                if let Some(s) = info.downcast_ref::<String>() {
                    tracing::error!(panic = %s, "panic in libdd-trace-semantics-ffi");
                } else if let Some(s) = info.downcast_ref::<&str>() {
                    tracing::error!(panic = %s, "panic in libdd-trace-semantics-ffi");
                } else {
                    tracing::error!(
                        "panic in libdd-trace-semantics-ffi: unable to retrieve panic context"
                    );
                }
                $err
            }
        }
    };
}

#[cfg(any(not(feature = "catch_panic"), panic = "abort"))]
macro_rules! catch_panic {
    ($f:expr, $err:expr) => {
        $f
    };
}

/// Who defines an attribute name.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TraceSemanticsProvider {
    Datadog,
    /// OpenTelemetry semantic conventions
    Otel,
    /// A provider this version of the bindings does not know about
    Unknown,
}

/// The type an attribute is expected to hold.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TraceSemanticsValueType {
    String,
    Int64,
    Float64,
    /// A value type this version of the bindings does not know about
    Unknown,
}

/// What a [`TraceSemanticsCondition`] requires of its attribute. Conditions read the string value
/// of the attribute and treat an empty string as absent.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TraceSemanticsPredicate {
    /// The attribute is set to a non-empty string
    Present,
    /// The attribute is missing or empty
    Absent,
    /// The attribute equals the given string
    Equals(CharSlice<'static>),
    /// A predicate this version of the bindings does not know about. Callers must treat it as
    /// never matching, so the entry is skipped.
    Unknown,
}

/// A check on another attribute that must pass for a [`TraceSemanticsEntry`] to be used.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TraceSemanticsCondition {
    /// The attribute the condition reads, by its exact name
    pub attribute: CharSlice<'static>,
    pub predicate: TraceSemanticsPredicate,
}

/// An attribute that can hold a concept.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TraceSemanticsEntry {
    /// The attribute name, e.g. `http.request.method`
    pub name: CharSlice<'static>,
    pub provider: TraceSemanticsProvider,
    /// The semantic convention version that introduced the name. Empty (`len == 0`) when there is
    /// none: the registry never declares an empty version.
    pub version: CharSlice<'static>,
    pub value_type: TraceSemanticsValueType,
    /// Conditions that must all hold for this entry to be used
    pub when: Slice<'static, TraceSemanticsCondition>,
}

/// The registry converted to C types, built once and never modified.
struct Table {
    /// Canonical concept names, in [`libdd_trace_semantics::concepts`] order
    concepts: Box<[CharSlice<'static>]>,
    /// Entries of each concept, in the same order as `concepts`
    entries: Box<[Box<[TraceSemanticsEntry]>]>,
}

// SAFETY: `Table` is immutable once built, and its pointers only target `'static` data: the
// registry's strings and the leaked `when` slices.
#[allow(clippy::non_send_fields_in_send_ty)]
unsafe impl Send for Table {}
// SAFETY: see `Send` above.
unsafe impl Sync for Table {}

static TABLE: OnceLock<Table> = OnceLock::new();

fn table() -> &'static Table {
    TABLE.get_or_init(Table::build)
}

impl Table {
    fn build() -> Self {
        let concepts = libdd_trace_semantics::concepts();
        Self {
            concepts: concepts
                .iter()
                .map(|concept| CharSlice::from(concept.name()))
                .collect(),
            entries: concepts
                .iter()
                .map(|concept| concept.entries().iter().map(convert_entry).collect())
                .collect(),
        }
    }
}

/// Only called from [`Table::build`], which runs once: the leaked `when` slices back the static
/// `TABLE` and are never freed.
fn convert_entry(entry: &Entry) -> TraceSemanticsEntry {
    let when: &'static [TraceSemanticsCondition] = if entry.when.is_empty() {
        &[]
    } else {
        Box::leak(entry.when.iter().map(convert_condition).collect())
    };
    TraceSemanticsEntry {
        name: CharSlice::from(entry.name),
        provider: match entry.provider {
            Provider::Datadog => TraceSemanticsProvider::Datadog,
            Provider::Otel => TraceSemanticsProvider::Otel,
            _ => TraceSemanticsProvider::Unknown,
        },
        version: entry.version.map_or_else(CharSlice::empty, CharSlice::from),
        value_type: match entry.value_type {
            ValueType::String => TraceSemanticsValueType::String,
            ValueType::Int64 => TraceSemanticsValueType::Int64,
            ValueType::Float64 => TraceSemanticsValueType::Float64,
            _ => TraceSemanticsValueType::Unknown,
        },
        when: Slice::from(when),
    }
}

fn convert_condition(condition: &Condition) -> TraceSemanticsCondition {
    TraceSemanticsCondition {
        attribute: CharSlice::from(condition.attribute),
        predicate: match condition.predicate {
            Predicate::Present => TraceSemanticsPredicate::Present,
            Predicate::Absent => TraceSemanticsPredicate::Absent,
            Predicate::Equals(value) => TraceSemanticsPredicate::Equals(CharSlice::from(value)),
            _ => TraceSemanticsPredicate::Unknown,
        },
    }
}

/// The entries of the concept named `name`, or `None` if it is not valid UTF-8 or not a
/// canonical concept name.
fn concept_entries(name: CharSlice<'_>) -> Option<&'static [TraceSemanticsEntry]> {
    let name = core::str::from_utf8(name.try_as_bytes().ok()?).ok()?;
    let concept = libdd_trace_semantics::concept(name)?;
    let index = libdd_trace_semantics::concepts()
        .iter()
        .position(|c| *c == concept)?;
    table().entries.get(index).map(|entries| &**entries)
}

/// The registry version, as published by Semantic Core.
#[must_use]
#[unsafe(no_mangle)]
pub extern "C" fn ddog_trace_semantics_version() -> CharSlice<'static> {
    catch_panic!(
        CharSlice::from(libdd_trace_semantics::version()),
        CharSlice::empty()
    )
}

/// The registry content hash, as published by Semantic Core.
#[must_use]
#[unsafe(no_mangle)]
pub extern "C" fn ddog_trace_semantics_content_hash() -> CharSlice<'static> {
    catch_panic!(
        CharSlice::from(libdd_trace_semantics::content_hash()),
        CharSlice::empty()
    )
}

/// The canonical name of every concept in the registry, e.g. `http.method`.
#[must_use]
#[unsafe(no_mangle)]
pub extern "C" fn ddog_trace_semantics_concepts() -> Slice<'static, CharSlice<'static>> {
    catch_panic!(Slice::from(&*table().concepts), Slice::empty())
}

/// Writes to `out` the attributes that can hold the concept called `name`, in the order to read
/// them.
///
/// Returns true on success. Returns false, leaving `out` untouched, if `out` is null or `name`
/// is not the canonical name of a concept: attribute names that are not a canonical name, like
/// `http.request.method`, return false.
///
/// # Safety
///
/// If `name.ptr` is non-null, it must point to `name.len` readable bytes. A null `name.ptr` is
/// rejected without being read, returning false whatever `name.len` is. `out` must be null or
/// valid for writes. It does not need to be initialized.
#[must_use]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_trace_semantics_entries(
    name: CharSlice<'_>,
    out: Option<NonNull<Slice<'static, TraceSemanticsEntry>>>,
) -> bool {
    catch_panic!(
        match (out, concept_entries(name)) {
            (Some(out), Some(entries)) => {
                // SAFETY: the caller guarantees `out` is valid for writes.
                unsafe { out.as_ptr().write(Slice::from(entries)) };
                true
            }
            _ => false,
        },
        false
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::MaybeUninit;

    fn str_of(slice: CharSlice<'_>) -> &str {
        slice.try_to_utf8().unwrap()
    }

    fn entries_of(name: CharSlice<'_>) -> Option<Slice<'static, TraceSemanticsEntry>> {
        let mut out = MaybeUninit::uninit();
        // SAFETY: `name` is a valid slice and `out` is valid for writes.
        let found = unsafe { ddog_trace_semantics_entries(name, NonNull::new(out.as_mut_ptr())) };
        // SAFETY: `out` was written when `found` is true.
        found.then(|| unsafe { out.assume_init() })
    }

    #[test]
    fn version_and_content_hash_match_the_registry() {
        assert_eq!(
            str_of(ddog_trace_semantics_version()),
            libdd_trace_semantics::version()
        );
        assert_eq!(
            str_of(ddog_trace_semantics_content_hash()),
            libdd_trace_semantics::content_hash()
        );
    }

    #[test]
    fn concepts_match_the_registry() {
        let names: Vec<&str> = ddog_trace_semantics_concepts()
            .iter()
            .map(|name| str_of(*name))
            .collect();
        let expected: Vec<&str> = libdd_trace_semantics::concepts()
            .iter()
            .map(|concept| concept.name())
            .collect();
        assert!(names.contains(&"http.method"));
        assert_eq!(names, expected);
    }

    #[test]
    fn entries_match_the_registry() {
        for concept in libdd_trace_semantics::concepts() {
            let entries = entries_of(CharSlice::from(concept.name())).unwrap();
            assert_eq!(entries.len(), concept.entries().len(), "{concept:?}");
            for (ffi, entry) in entries.iter().zip(concept.entries()) {
                assert_eq!(str_of(ffi.name), entry.name);
                assert_eq!(
                    ffi.provider,
                    match entry.provider {
                        Provider::Datadog => TraceSemanticsProvider::Datadog,
                        Provider::Otel => TraceSemanticsProvider::Otel,
                        _ => panic!("unmapped provider for {}", entry.name),
                    }
                );
                assert_eq!(
                    ffi.value_type,
                    match entry.value_type {
                        ValueType::String => TraceSemanticsValueType::String,
                        ValueType::Int64 => TraceSemanticsValueType::Int64,
                        ValueType::Float64 => TraceSemanticsValueType::Float64,
                        _ => panic!("unmapped value type for {}", entry.name),
                    }
                );
                assert_eq!(str_of(ffi.version), entry.version.unwrap_or(""));
                assert_eq!(ffi.when.len(), entry.when.len());
                for (ffi, condition) in ffi.when.iter().zip(entry.when) {
                    assert_eq!(str_of(ffi.attribute), condition.attribute);
                    match (ffi.predicate, condition.predicate) {
                        (TraceSemanticsPredicate::Present, Predicate::Present)
                        | (TraceSemanticsPredicate::Absent, Predicate::Absent) => {}
                        (TraceSemanticsPredicate::Equals(value), Predicate::Equals(expected)) => {
                            assert_eq!(str_of(value), expected);
                        }
                        other => panic!("mismatched predicate {other:?}"),
                    }
                }
            }
        }
    }

    #[test]
    fn no_entry_maps_to_unknown() {
        for entries in &*table().entries {
            for entry in &**entries {
                assert_ne!(entry.provider, TraceSemanticsProvider::Unknown);
                assert_ne!(entry.value_type, TraceSemanticsValueType::Unknown);
                for condition in entry.when.iter() {
                    assert_ne!(condition.predicate, TraceSemanticsPredicate::Unknown);
                }
            }
        }
    }

    #[test]
    fn http_method_entries() {
        let entries = entries_of(CharSlice::from("http.method")).unwrap();
        let first = entries[0];
        assert_eq!(str_of(first.name), "http.request.method");
        assert_eq!(first.provider, TraceSemanticsProvider::Otel);
        assert_eq!(str_of(first.version), "1.21.0");
        assert_eq!(first.value_type, TraceSemanticsValueType::String);
        assert!(first.when.is_empty());
    }

    #[test]
    fn grpc_status_code_has_an_equals_condition() {
        let entries = entries_of(CharSlice::from("rpc.grpc.status_code")).unwrap();
        let conditions = entries.iter().flat_map(|entry| entry.when.iter());
        assert!(conditions.into_iter().any(|condition| matches!(
            condition.predicate,
            TraceSemanticsPredicate::Equals(value) if !value.is_empty()
        )));
    }

    #[test]
    fn rejects_names_that_are_not_canonical_concepts() {
        for name in ["not.a.concept", "http.request.method", ""] {
            assert!(entries_of(CharSlice::from(name)).is_none(), "{name}");
        }
        assert!(entries_of(CharSlice::empty()).is_none());
    }

    #[test]
    fn rejects_invalid_utf8() {
        assert!(entries_of(CharSlice::from_bytes(b"http.method\xff")).is_none());
    }

    #[test]
    fn rejects_a_null_name_with_a_length() {
        // SAFETY: `ddog_trace_semantics_entries` checks the slice before reading it.
        let malformed = unsafe { CharSlice::from_raw_parts(core::ptr::null(), 1) };
        assert!(entries_of(malformed).is_none());
    }

    #[test]
    fn rejects_a_null_name_without_a_length() {
        // SAFETY: a null pointer with a zero length is a valid empty slice.
        let null = unsafe { CharSlice::from_raw_parts(core::ptr::null(), 0) };
        assert!(entries_of(null).is_none());
    }

    #[test]
    fn null_out_returns_false() {
        // SAFETY: `name` is a valid slice and `out` is null.
        let found = unsafe { ddog_trace_semantics_entries(CharSlice::from("http.method"), None) };
        assert!(!found);
    }

    #[test]
    fn failure_leaves_out_untouched() {
        let sentinel = Slice::new(&table().entries[0]);
        let mut out = sentinel;
        // SAFETY: `name` is a valid slice and `out` is valid for writes.
        let found = unsafe {
            ddog_trace_semantics_entries(
                CharSlice::from("not.a.concept"),
                Some(NonNull::from(&mut out)),
            )
        };
        assert!(!found);
        assert_eq!(out.as_raw_parts(), sentinel.as_raw_parts());
    }

    #[cfg(all(feature = "catch_panic", panic = "unwind"))]
    #[test]
    fn catch_panic_returns_the_fallback() {
        fn boom() -> bool {
            panic!("boom")
        }
        let ret: bool = catch_panic!(boom(), false);
        assert!(!ret);
    }
}
