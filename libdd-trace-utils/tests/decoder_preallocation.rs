// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Checks that a nested msgpack length prefix can't make the v0.4/v0.5 decoders pre-allocate
//! more than the payload could hold.
//!
//! Runs in its own test binary because it installs a global allocator that records the largest
//! single allocation request of the current thread.

use libdd_trace_utils::msgpack_decoder::{v04, v05};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static LARGEST_ALLOCATION: Cell<usize> = const { Cell::new(0) };
}

/// Records the largest allocation requested by the current thread.
struct MaxSizeAllocator;

fn record(size: usize) {
    LARGEST_ALLOCATION.with(|max| max.set(max.get().max(size)));
}

// SAFETY: it forwards every call to `System`.
unsafe impl GlobalAlloc for MaxSizeAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        // SAFETY: the caller upholds the contract of `GlobalAlloc::alloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        // SAFETY: the caller upholds the contract of `GlobalAlloc::alloc_zeroed`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller upholds the contract of `GlobalAlloc::dealloc`.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record(new_size);
        // SAFETY: the caller upholds the contract of `GlobalAlloc::realloc`.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: MaxSizeAllocator = MaxSizeAllocator;

/// Largest single allocation made while running `f`.
fn largest_allocation<R>(f: impl FnOnce() -> R) -> (R, usize) {
    LARGEST_ALLOCATION.with(|max| max.set(0));
    let result = f();
    (result, LARGEST_ALLOCATION.with(Cell::get))
}

/// A msgpack `map32` header declaring `u32::MAX` entries.
const MAP32_MAX: [u8; 5] = [0xdf, 0xff, 0xff, 0xff, 0xff];
/// A msgpack `array32` header declaring `u32::MAX` elements.
const ARR32_MAX: [u8; 5] = [0xdd, 0xff, 0xff, 0xff, 0xff];

/// Appends a msgpack fixstr.
fn fixstr(buf: &mut Vec<u8>, s: &str) {
    let len = u8::try_from(s.len()).unwrap();
    assert!(len < 32);
    buf.push(0xa0 | len);
    buf.extend_from_slice(s.as_bytes());
}

/// `[[{<field>: <rest>}]]`, truncated after `rest`.
fn v04_span_field(field: &str, rest: &[u8]) -> Vec<u8> {
    let mut buf = vec![0x91, 0x91, 0x81];
    fixstr(&mut buf, field);
    buf.extend_from_slice(rest);
    buf
}

/// Decodes each truncated payload and returns a description of every one that wasn't rejected,
/// or that made the decoder request more than a few KiB at once, however many entries its last
/// length prefix declares.
fn huge_preallocations(cases: &[(&str, Vec<u8>)], is_err: impl Fn(&[u8]) -> bool) -> Vec<String> {
    let mut failures = Vec::new();
    for (label, bytes) in cases {
        let (is_err, largest) = largest_allocation(|| is_err(bytes));
        if !is_err {
            failures.push(format!("{label}: the truncated payload was accepted"));
        }
        if largest >= 64 * 1024 {
            failures.push(format!(
                "{label}: a {}-byte payload made the decoder request {largest} bytes in one \
                 allocation",
                bytes.len()
            ));
        }
    }
    failures
}

#[test]
#[cfg_attr(
    miri,
    ignore = "allocation-size check through a custom global allocator; no unsafe in the decoder path"
)]
fn v04_nested_length_prefix_does_not_drive_preallocation() {
    let mut cases = vec![
        ("meta", v04_span_field("meta", &MAP32_MAX)),
        ("metrics", v04_span_field("metrics", &MAP32_MAX)),
        ("meta_struct", v04_span_field("meta_struct", &MAP32_MAX)),
        ("span_links", v04_span_field("span_links", &ARR32_MAX)),
        ("span_events", v04_span_field("span_events", &ARR32_MAX)),
    ];

    // span_links: [{"attributes": <map32 MAX>}]
    let mut rest = vec![0x91, 0x81];
    fixstr(&mut rest, "attributes");
    rest.extend_from_slice(&MAP32_MAX);
    cases.push((
        "span_links[0].attributes",
        v04_span_field("span_links", &rest),
    ));

    // span_events: [{"attributes": <map32 MAX>}]
    cases.push((
        "span_events[0].attributes",
        v04_span_field("span_events", &rest),
    ));

    // span_events: [{"attributes": {"k": {"array_value": {"values": <array32 MAX>}, ...}}}]
    let mut rest = vec![0x91, 0x81];
    fixstr(&mut rest, "attributes");
    rest.push(0x81);
    fixstr(&mut rest, "k");
    rest.push(0x82);
    fixstr(&mut rest, "array_value");
    rest.push(0x81);
    fixstr(&mut rest, "values");
    rest.extend_from_slice(&ARR32_MAX);
    cases.push((
        "span_events[0].attributes.k.array_value.values",
        v04_span_field("span_events", &rest),
    ));

    let failures = huge_preallocations(&cases, |b| v04::from_slice(b).is_err());
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
#[cfg_attr(
    miri,
    ignore = "allocation-size check through a custom global allocator; no unsafe in the decoder path"
)]
fn v05_nested_length_prefix_does_not_drive_preallocation() {
    // A v0.5 span is a 12-element array; `prefix` holds service, name, resource (dictionary
    // indexes) then trace_id, span_id, parent_id, start, duration and error.
    let span_prefix = [0x9c, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06];
    // `[[""], [[<span>]]]`, truncated after `rest`.
    let with_span = |rest: &[u8]| {
        let mut buf = vec![0x92, 0x91, 0xa0, 0x91, 0x91];
        buf.extend_from_slice(&span_prefix);
        buf.extend_from_slice(rest);
        buf
    };
    let mut metrics = vec![0x80];
    metrics.extend_from_slice(&MAP32_MAX);

    let cases = [
        ("dictionary", [&[0x92][..], &ARR32_MAX].concat()),
        ("traces", [&[0x92, 0x90][..], &ARR32_MAX].concat()),
        ("spans", [&[0x92, 0x90, 0x91][..], &ARR32_MAX].concat()),
        ("meta", with_span(&MAP32_MAX)),
        ("metrics", with_span(&metrics)),
    ];

    let failures = huge_preallocations(&cases, |b| v05::from_slice(b).is_err());
    assert!(failures.is_empty(), "{failures:#?}");
}
