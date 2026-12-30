// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Checks that `obfuscate_span` with the credit-card scan and the replace rules both off
//! does not allocate on the heap.
//!
//! This case was previously a Criterion `allocated_bytes` benchmark that returned 0 bytes
//! on every iteration. Checking it as a deterministic integration test catches allocation
//! regressions in `cargo test` without triggering Criterion's near-zero epsilon noise.

use core::alloc::{GlobalAlloc, Layout};
use core::cell::Cell;
use core::hint::black_box;
use std::alloc::System;

use libdd_tinybytes::BytesString;
use libdd_trace_obfuscation::obfuscate::obfuscate_span;
use libdd_trace_obfuscation::obfuscation_config::{CreditCardConfig, ObfuscationConfig};
use libdd_trace_utils::span::v1::{AttributeValue, SpanBytes, SpanEventBytes};

thread_local! {
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

/// Counts the allocations of the current thread.
struct CountingAllocator;

// SAFETY: it forwards every call to `System`.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.with(|n| n.set(n.get() + 1));
        // SAFETY: the caller upholds the contract of `GlobalAlloc::alloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller upholds the contract of `GlobalAlloc::dealloc`.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.with(|n| n.set(n.get() + 1));
        // SAFETY: the caller upholds the contract of `GlobalAlloc::realloc`.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn allocations(f: impl FnOnce()) -> usize {
    let before = ALLOCATIONS.with(Cell::get);
    f();
    ALLOCATIONS.with(Cell::get) - before
}

fn bs(s: &str) -> BytesString {
    BytesString::from_string(s.to_string())
}

/// The same web span as `benches/benchmarks/obfuscate_span_bench.rs`: 13 string and 10
/// numeric attributes (split between `Int` and `Float`, as the v1 model has no
/// meta/metrics split), one nested map, and two span events.
fn web_span() -> SpanBytes {
    let mut span = SpanBytes {
        service: bs("bench-service"),
        name: bs("web.request"),
        resource: bs("GET /api/v1/users/12345/profile"),
        r#type: bs("web"),
        span_id: 424_242,
        parent_id: 111_111,
        start: 1_735_689_600_000_000_000,
        duration: 42_000_000,
        ..SpanBytes::default()
    };

    let strings: &[(&str, &str)] = &[
        ("http.url", "http://foo.com/id/123/page/q?search=bar&page=2"),
        ("http.method", "GET"),
        ("http.useragent", "Mozilla/5.0 token/abcdef (bench)"),
        ("http.status_code", "200"),
        ("operation.name", "users.show"),
        ("peer.hostname", "foo.com"),
        ("peer.ipv4", "10.0.0.12"),
        ("language", "go"),
        ("component", "http"),
        ("enduser.id", "user-42"),
        ("order.number", "4111111111111111"),
        ("runtime-id", "token/0123456789abcdef"),
        ("_dd.p.tid", "16a1c5a100000000"),
    ];
    let ints: &[(&str, i64)] = &[
        ("_dd.top_level", 1),
        ("_dd.measured", 1),
        ("system.pid", 12345),
        ("http.response.content_length", 2048),
        ("network.destination.port", 443),
        ("_dd.agent.psml", 1),
    ];
    let floats: &[(&str, f64)] = &[
        ("_dd.trace_span_attribute_schema", 0.1),
        ("_sampling_priority_v1", 1.0),
        ("_dd.span_sampling.rule_rate", 1.0),
        ("_dd.rule_prio", 1.0),
    ];

    for (key, value) in strings {
        span.attributes
            .insert(bs(key), AttributeValue::String(bs(value)));
    }
    for (key, value) in ints {
        span.attributes.insert(bs(key), AttributeValue::Int(*value));
    }
    for (key, value) in floats {
        span.attributes
            .insert(bs(key), AttributeValue::Float(*value));
    }

    span.attributes.insert(
        bs("payment"),
        AttributeValue::KeyValueList(
            vec![
                (bs("number"), AttributeValue::String(bs("4111111111111111"))),
                (bs("retries"), AttributeValue::Int(3)),
                (bs("verified"), AttributeValue::Bool(true)),
            ]
            .into(),
        ),
    );

    for (i, name) in ["event.one", "event.two"].into_iter().enumerate() {
        let mut event = SpanEventBytes {
            name: bs(name),
            ..SpanEventBytes::default()
        };
        event.attributes.insert(
            bs("message"),
            AttributeValue::String(bs(&format!("event {i}"))),
        );
        span.span_events.push(event);
    }

    span
}

#[test]
#[cfg_attr(miri, ignore)]
fn obfuscate_span_scan_and_rules_off_does_not_allocate() {
    let config = ObfuscationConfig {
        credit_cards: CreditCardConfig {
            enabled: false,
            ..CreditCardConfig::default()
        },
        tag_replace_rules: Vec::new(),
        ..ObfuscationConfig::default()
    };

    // Warm up once so one-time lazy state (compiled regex caches and the like) is
    // populated before counting.
    obfuscate_span(black_box(&mut web_span()), black_box(&config));

    let mut span = web_span();
    let n = allocations(|| {
        obfuscate_span(black_box(&mut span), black_box(&config));
    });
    assert_eq!(
        n, 0,
        "obfuscate_span/cc=false rules=false allocated {n} times after warmup"
    );
}
