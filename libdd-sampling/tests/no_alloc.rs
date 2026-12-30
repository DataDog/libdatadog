// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Checks that steady-state ASCII paths in `GlobMatcher`, `DatadogSampler`, and `SpanSampler`
//! do not allocate on the heap.
//!
//! These cases were previously Criterion `allocated_bytes` benchmarks that returned 0 bytes on
//! every iteration. Checking them as deterministic unit tests catches allocation regressions in
//! `cargo test` without triggering Criterion's near-zero epsilon noise.

use std::alloc::{GlobalAlloc, Layout, System};
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::HashMap;
use std::hint::black_box;

#[cfg(feature = "bench-internals")]
use libdd_sampling::glob_matcher::GlobMatcher;
use libdd_sampling::v04_span::V04SamplingData;
use libdd_sampling::{DatadogSampler, ParsedSpanSamplingRules, SamplingRule, SpanSampler};
use libdd_trace_utils::span::{SliceData, v04::Span};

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

#[cfg(feature = "bench-internals")]
#[test]
#[cfg_attr(miri, ignore)]
fn glob_matcher_ascii_paths_do_not_allocate() {
    let non_wildcard_cases = [
        ("star_short_circuit", "*", "anything-goes-here"),
        ("ascii_exact_match", "my-service", "my-service"),
        ("ascii_exact_miss", "my-service", "other-service"),
        ("ascii_case_insensitive_match", "my-service", "MY-SERVICE"),
    ];

    for (name, pattern, subject) in non_wildcard_cases {
        let matcher = GlobMatcher::new(pattern);
        let n = allocations(|| {
            black_box(matcher.matches(black_box(subject)));
        });
        assert_eq!(n, 0, "glob_matcher/{name} allocated {n} times");
    }

    let wildcard_cases = [
        ("ascii_wildcard_star_match", "svc-*", "svc-web"),
        ("ascii_wildcard_question_match", "svc-???", "svc-web"),
        (
            "ascii_wildcard_backtrack_match",
            "*-controller",
            "users-controller",
        ),
        (
            "ascii_wildcard_heavy_backtrack",
            "a*a*a*a*b",
            "aaaaaaaaaaaaaaaaaaaab",
        ),
    ];

    for (name, pattern, subject) in wildcard_cases {
        let matcher = GlobMatcher::new(pattern);
        // The first call populates the shared LRU cache; steady-state lookups must not allocate.
        black_box(matcher.matches(black_box(subject)));
        let n = allocations(|| {
            black_box(matcher.matches(black_box(subject)));
        });
        assert_eq!(n, 0, "glob_matcher/{name} allocated {n} times after warmup");
    }
}

fn make_v04_span(
    name: &'static str,
    service: &'static str,
    resource: &'static str,
) -> Span<SliceData<'static>> {
    Span {
        name: Cow::Borrowed(name),
        service: Cow::Borrowed(service),
        resource: Cow::Borrowed(resource),
        trace_id: 0x1234_5678_9012_3456_7890_1234_5678_9012_u128,
        span_id: 0x1234_5678_9012_3456,
        ..Default::default()
    }
}

#[test]
#[cfg_attr(miri, ignore)]
fn datadog_sampler_ascii_paths_do_not_allocate() {
    struct Case {
        name: &'static str,
        sampler: DatadogSampler,
        is_parent_sampled: Option<bool>,
        span: Span<SliceData<'static>>,
    }

    const MANY_ATTR_PAIRS: &[(&str, &str)] = &[
        ("key0", "value0"),
        ("key1", "value1"),
        ("key2", "value2"),
        ("key3", "value3"),
        ("key4", "value4"),
        ("key5", "value5"),
        ("key6", "value6"),
        ("key7", "value7"),
        ("key8", "value8"),
        ("key9", "value9"),
        ("key10", "value10"),
        ("key11", "value11"),
        ("key12", "value12"),
        ("key13", "value13"),
        ("key14", "value14"),
        ("key15", "value15"),
        ("key16", "value16"),
        ("key17", "value17"),
        ("key18", "value18"),
        ("key19", "value19"),
    ];

    let cases = vec![
        Case {
            name: "root_span_no_rules",
            sampler: DatadogSampler::new(vec![], 100),
            is_parent_sampled: None,
            span: make_v04_span("http.request", "my-service", "GET /api/v1/users"),
        },
        Case {
            name: "parent_sampled_short_circuit",
            sampler: DatadogSampler::new(
                vec![SamplingRule::new(
                    1.0,
                    Some("my-service".into()),
                    Some("http.*".into()),
                    None,
                    None,
                    None,
                )],
                100,
            ),
            is_parent_sampled: Some(true),
            span: make_v04_span("http.request", "my-service", "GET /api/v1/users"),
        },
        Case {
            name: "service_rule_matching",
            sampler: DatadogSampler::new(
                vec![SamplingRule::new(
                    1.0,
                    Some("my-service".into()),
                    None,
                    None,
                    None,
                    None,
                )],
                100,
            ),
            is_parent_sampled: None,
            span: make_v04_span("http.request", "my-service", "GET /api/v1/users"),
        },
        Case {
            name: "service_rule_not_matching",
            sampler: DatadogSampler::new(
                vec![SamplingRule::new(
                    1.0,
                    Some("other-service".into()),
                    None,
                    None,
                    None,
                    None,
                )],
                100,
            ),
            is_parent_sampled: None,
            span: make_v04_span("http.request", "my-service", "GET /api/v1/users"),
        },
        Case {
            name: "name_pattern_rule_matching",
            sampler: DatadogSampler::new(
                vec![SamplingRule::new(
                    1.0,
                    None,
                    Some("http.*".into()),
                    None,
                    None,
                    None,
                )],
                100,
            ),
            is_parent_sampled: None,
            span: make_v04_span("http.request", "my-service", "GET /api/v1/users"),
        },
        Case {
            name: "name_pattern_rule_not_matching",
            sampler: DatadogSampler::new(
                vec![SamplingRule::new(
                    1.0,
                    None,
                    Some("http.*".into()),
                    None,
                    None,
                    None,
                )],
                100,
            ),
            is_parent_sampled: None,
            span: make_v04_span("grpc.request", "my-service", "GetUser"),
        },
        Case {
            name: "resource_pattern_rule_matching",
            sampler: DatadogSampler::new(
                vec![SamplingRule::new(
                    1.0,
                    None,
                    None,
                    Some("/api/*".into()),
                    None,
                    None,
                )],
                100,
            ),
            is_parent_sampled: None,
            span: make_v04_span("http.request", "my-service", "/api/users"),
        },
        Case {
            name: "resource_pattern_rule_not_matching",
            sampler: DatadogSampler::new(
                vec![SamplingRule::new(
                    1.0,
                    None,
                    None,
                    Some("/api/*".into()),
                    None,
                    None,
                )],
                100,
            ),
            is_parent_sampled: None,
            span: make_v04_span("http.request", "my-service", "/health"),
        },
        {
            let mut span = make_v04_span("test-operation", "my-service", "test");
            span.meta
                .insert(Cow::Borrowed("environment"), Cow::Borrowed("production"));
            Case {
                name: "tag_rule_matching",
                sampler: DatadogSampler::new(
                    vec![SamplingRule::new(
                        1.0,
                        None,
                        None,
                        None,
                        Some(HashMap::from([(
                            "environment".to_string(),
                            "production".to_string(),
                        )])),
                        None,
                    )],
                    100,
                ),
                is_parent_sampled: None,
                span,
            }
        },
        {
            let mut span = make_v04_span("test-operation", "my-service", "test");
            span.meta
                .insert(Cow::Borrowed("environment"), Cow::Borrowed("staging"));
            Case {
                name: "tag_rule_not_matching",
                sampler: DatadogSampler::new(
                    vec![SamplingRule::new(
                        1.0,
                        None,
                        None,
                        None,
                        Some(HashMap::from([(
                            "environment".to_string(),
                            "production".to_string(),
                        )])),
                        None,
                    )],
                    100,
                ),
                is_parent_sampled: None,
                span,
            }
        },
        {
            let mut span = make_v04_span("http.request", "api-service", "/api/v1/users");
            span.meta
                .insert(Cow::Borrowed("environment"), Cow::Borrowed("production"));
            span.meta
                .insert(Cow::Borrowed("http.method"), Cow::Borrowed("POST"));
            span.meta
                .insert(Cow::Borrowed("http.route"), Cow::Borrowed("/api/v1/users"));
            Case {
                name: "complex_rule_matching",
                sampler: DatadogSampler::new(
                    vec![SamplingRule::new(
                        0.5,
                        Some("api-service".into()),
                        Some("http.*".into()),
                        Some("/api/v1/*".into()),
                        Some(HashMap::from([(
                            "environment".to_string(),
                            "production".to_string(),
                        )])),
                        None,
                    )],
                    100,
                ),
                is_parent_sampled: None,
                span,
            }
        },
        {
            let mut span = make_v04_span("http.request", "api-service", "/health");
            span.meta
                .insert(Cow::Borrowed("environment"), Cow::Borrowed("staging"));
            span.meta
                .insert(Cow::Borrowed("http.method"), Cow::Borrowed("POST"));
            span.meta
                .insert(Cow::Borrowed("http.route"), Cow::Borrowed("/health"));
            Case {
                name: "complex_rule_partial_match",
                sampler: DatadogSampler::new(
                    vec![SamplingRule::new(
                        0.5,
                        Some("api-service".into()),
                        Some("http.*".into()),
                        Some("/api/v1/*".into()),
                        Some(HashMap::from([(
                            "environment".to_string(),
                            "production".to_string(),
                        )])),
                        None,
                    )],
                    100,
                ),
                is_parent_sampled: None,
                span,
            }
        },
        Case {
            name: "multiple_rules_first_match",
            sampler: DatadogSampler::new(
                vec![
                    SamplingRule::new(0.1, Some("api-service".into()), None, None, None, None),
                    SamplingRule::new(0.5, Some("web-service".into()), None, None, None, None),
                    SamplingRule::new(1.0, None, None, None, None, None),
                ],
                100,
            ),
            is_parent_sampled: None,
            span: make_v04_span("test-operation", "api-service", "test"),
        },
        Case {
            name: "multiple_rules_last_match",
            sampler: DatadogSampler::new(
                vec![
                    SamplingRule::new(0.1, Some("api-service".into()), None, None, None, None),
                    SamplingRule::new(0.5, Some("web-service".into()), None, None, None, None),
                    SamplingRule::new(1.0, None, None, None, None, None),
                ],
                100,
            ),
            is_parent_sampled: None,
            span: make_v04_span("grpc.request", "other-service", "GetUser"),
        },
        {
            let mut span = make_v04_span("test-operation", "my-service", "test");
            for &(k, v) in MANY_ATTR_PAIRS {
                span.meta.insert(Cow::Borrowed(k), Cow::Borrowed(v));
            }
            Case {
                name: "many_attributes_tag_rule",
                sampler: DatadogSampler::new(
                    vec![SamplingRule::new(
                        1.0,
                        None,
                        None,
                        None,
                        Some(HashMap::from([(
                            "key10".to_string(),
                            "value10".to_string(),
                        )])),
                        None,
                    )],
                    100,
                ),
                is_parent_sampled: None,
                span,
            }
        },
        Case {
            name: "parent_not_sampled_short_circuit",
            sampler: DatadogSampler::new(
                vec![SamplingRule::new(
                    1.0,
                    Some("my-service".into()),
                    Some("http.*".into()),
                    None,
                    None,
                    None,
                )],
                100,
            ),
            is_parent_sampled: Some(false),
            span: make_v04_span("http.request", "my-service", "GET /api/v1/users"),
        },
    ];

    for case in &cases {
        let data = V04SamplingData {
            is_parent_sampled: case.is_parent_sampled,
            span: &case.span,
        };
        // Warm up once so wildcard matcher caches are populated before asserting zero allocs.
        black_box(case.sampler.sample(black_box(&data)));
        let n = allocations(|| {
            black_box(case.sampler.sample(black_box(&data)));
        });
        assert_eq!(
            n, 0,
            "datadog_sample_span/{} allocated {n} times after warmup",
            case.name
        );
    }
}

#[test]
#[cfg_attr(miri, ignore)]
fn span_sampler_ascii_paths_do_not_allocate() {
    fn make_sampler(rules: &str) -> SpanSampler {
        SpanSampler::new(&rules.parse::<ParsedSpanSamplingRules>().unwrap())
    }

    fn make_span(name: &'static str, service: &'static str) -> Span<SliceData<'static>> {
        let mut span = make_v04_span(name, service, "GET /api/v1/users");
        span.meta
            .insert(Cow::Borrowed("env"), Cow::Borrowed("production"));
        span.metrics
            .insert(Cow::Borrowed("http.status_code"), 200.0);
        span
    }

    let cases = [
        (
            "no_rules",
            make_sampler("[]"),
            make_span("http.request", "my-service"),
        ),
        (
            "star_rule_matching",
            make_sampler(r#"[{"service": "*", "name": "*"}]"#),
            make_span("http.request", "my-service"),
        ),
        (
            "exact_rule_matching",
            make_sampler(r#"[{"service": "my-service", "name": "http.request"}]"#),
            make_span("http.request", "my-service"),
        ),
        (
            "exact_rule_not_matching",
            make_sampler(r#"[{"service": "other-service", "name": "http.request"}]"#),
            make_span("http.request", "my-service"),
        ),
        (
            "wildcard_rule_matching",
            make_sampler(r#"[{"service": "my-*", "name": "http.*"}]"#),
            make_span("http.request", "my-service"),
        ),
        (
            "wildcard_rule_not_matching",
            make_sampler(r#"[{"service": "my-*", "name": "grpc.*"}]"#),
            make_span("http.request", "my-service"),
        ),
        (
            "multiple_rules_last_match",
            make_sampler(
                r#"[
                    {"service": "api-*", "name": "http.*"},
                    {"service": "web-service", "name": "grpc.request"},
                    {"name": "db.*"},
                    {"service": "my-*", "name": "http.*"}
                ]"#,
            ),
            make_span("http.request", "my-service"),
        ),
        (
            "rate_limited_rule",
            make_sampler(r#"[{"service": "my-service", "max_per_second": 1}]"#),
            make_span("http.request", "my-service"),
        ),
    ];

    for (name, sampler, span) in &cases {
        // Warm up twice so wildcard caches are populated and `rate_limited_rule` reaches its limit.
        for _ in 0..2 {
            if let Some(decision) = sampler.sample(black_box(span)) {
                for metric in decision.metrics() {
                    black_box(metric);
                }
            }
        }
        let n = allocations(|| {
            if let Some(decision) = sampler.sample(black_box(span)) {
                for metric in decision.metrics() {
                    black_box(metric);
                }
            }
        });
        assert_eq!(
            n, 0,
            "span_sampler_sample/{name} allocated {n} times after warmup"
        );
    }
}
