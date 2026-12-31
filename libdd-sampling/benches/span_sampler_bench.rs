// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use std::alloc::System;
use std::borrow::Cow;
use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use libdd_sampling::{ParsedSpanSamplingRules, SpanSampler};
use libdd_trace_utils::span::{SliceData, v04::Span};
use tools::bench_utils::{
    AllocatedBytesMeasurement, ReportingAllocator, memory_allocated_criterion,
};

#[global_allocator]
static GLOBAL: ReportingAllocator<System> = ReportingAllocator::new(System);

struct BenchConfig {
    name: &'static str,
    sampler: SpanSampler,
    span: Span<SliceData<'static>>,
}

fn make_sampler(rules: &str) -> SpanSampler {
    SpanSampler::new(&rules.parse::<ParsedSpanSamplingRules>().unwrap())
}

/// A span with the `env` and `http.status_code` tags read by the v04 span properties.
fn make_span(name: &'static str, service: &'static str) -> Span<SliceData<'static>> {
    let mut span = Span {
        name: Cow::Borrowed(name),
        service: Cow::Borrowed(service),
        resource: Cow::Borrowed("GET /api/v1/users"),
        trace_id: 0x1234_5678_9012_3456_7890_1234_5678_9012_u128,
        span_id: 0x1234_5678_9012_3456,
        ..Default::default()
    };
    span.meta
        .insert(Cow::Borrowed("env"), Cow::Borrowed("production"));
    span.metrics
        .insert(Cow::Borrowed("http.status_code"), 200.0);
    span
}

fn make_configs() -> Vec<BenchConfig> {
    vec![
        // No rule: no span is ever kept
        BenchConfig {
            name: "no_rules",
            sampler: make_sampler("[]"),
            span: make_span("http.request", "my-service"),
        },
        // `*` patterns skip the glob matching
        BenchConfig {
            name: "star_rule_matching",
            sampler: make_sampler(r#"[{"service": "*", "name": "*"}]"#),
            span: make_span("http.request", "my-service"),
        },
        // Exact patterns: case-insensitive byte comparison, no cache
        BenchConfig {
            name: "exact_rule_matching",
            sampler: make_sampler(r#"[{"service": "my-service", "name": "http.request"}]"#),
            span: make_span("http.request", "my-service"),
        },
        BenchConfig {
            name: "exact_rule_not_matching",
            sampler: make_sampler(r#"[{"service": "other-service", "name": "http.request"}]"#),
            span: make_span("http.request", "my-service"),
        },
        // Wildcard patterns: lookup in the matcher's shared cache
        BenchConfig {
            name: "wildcard_rule_matching",
            sampler: make_sampler(r#"[{"service": "my-*", "name": "http.*"}]"#),
            span: make_span("http.request", "my-service"),
        },
        BenchConfig {
            name: "wildcard_rule_not_matching",
            sampler: make_sampler(r#"[{"service": "my-*", "name": "grpc.*"}]"#),
            span: make_span("http.request", "my-service"),
        },
        // Every rule is evaluated before the last one matches
        BenchConfig {
            name: "multiple_rules_last_match",
            sampler: make_sampler(
                r#"[
                    {"service": "api-*", "name": "http.*"},
                    {"service": "web-service", "name": "grpc.request"},
                    {"name": "db.*"},
                    {"service": "my-*", "name": "http.*"}
                ]"#,
            ),
            span: make_span("http.request", "my-service"),
        },
        // The limit is reached after the first iterations: measures the rate limiter of a
        // matching rule, and a span rejected by it
        BenchConfig {
            name: "rate_limited_rule",
            sampler: make_sampler(r#"[{"service": "my-service", "max_per_second": 1}]"#),
            span: make_span("http.request", "my-service"),
        },
        // Non-ASCII subject: lowercased by the glob matcher
        BenchConfig {
            name: "unicode_service_rule",
            sampler: make_sampler("[{\"service\": \"caf\u{00e9}-*\"}]"),
            span: make_span("http.request", "CAF\u{00c9}-PAYMENT"),
        },
    ]
}

/// What an exporter does for each span of a dropped chunk: sampling it, and getting the metrics
/// to set on it if it's kept.
fn sample_span(config: &BenchConfig) {
    if let Some(decision) = config.sampler.sample(black_box(&config.span)) {
        for metric in decision.metrics() {
            black_box(metric);
        }
    }
}

pub fn criterion_benchmark(c: &mut Criterion) {
    for config in &make_configs() {
        c.bench_function(
            &format!("span_sampler_sample/{}/wall_time", config.name),
            |b| b.iter(|| sample_span(config)),
        );
    }
}

fn criterion_benchmark_allocs(c: &mut Criterion<AllocatedBytesMeasurement<System>>) {
    // Only scenarios that allocate in steady state (Unicode lowercasing) are benchmarked here;
    // zero-allocation ASCII paths are verified in `tests/no_alloc.rs`.
    for config in make_configs()
        .iter()
        .filter(|config| config.name == "unicode_service_rule")
    {
        c.bench_function(
            &format!("span_sampler_sample/{}/allocated_bytes", config.name),
            |b| b.iter(|| sample_span(config)),
        );
    }
}

criterion_group!(benches, criterion_benchmark);

// Not `criterion_group!`: its `config =` would be overridden by the command-line flags.
fn alloc_benches() {
    criterion_benchmark_allocs(&mut memory_allocated_criterion(&GLOBAL));
}

criterion_main!(alloc_benches, benches);
