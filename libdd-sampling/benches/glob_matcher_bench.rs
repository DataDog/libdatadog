// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Microbenchmarks for `GlobMatcher` covering the `*` short-circuit, ASCII fast path (with and
//! without wildcards, including backtracking), and Unicode fallback path.

use std::alloc::System;
use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use libdd_sampling::glob_matcher::GlobMatcher;
use tools::bench_utils::{
    AllocatedBytesMeasurement, ReportingAllocator, memory_allocated_criterion,
};

#[global_allocator]
static GLOBAL: ReportingAllocator<System> = ReportingAllocator::new(System);

struct BenchCase {
    name: &'static str,
    pattern: &'static str,
    subject: &'static str,
    /// Only cases that actually allocate on the steady-state path are benchmarked under
    /// `allocated_bytes`; zero-allocation ASCII paths are checked in `tests/no_alloc.rs`.
    allocates: bool,
}

fn cases() -> Vec<BenchCase> {
    vec![
        BenchCase {
            name: "star_short_circuit",
            pattern: "*",
            subject: "anything-goes-here",
            allocates: false,
        },
        BenchCase {
            name: "ascii_exact_match",
            pattern: "my-service",
            subject: "my-service",
            allocates: false,
        },
        BenchCase {
            name: "ascii_exact_miss",
            pattern: "my-service",
            subject: "other-service",
            allocates: false,
        },
        BenchCase {
            name: "ascii_case_insensitive_match",
            pattern: "my-service",
            subject: "MY-SERVICE",
            allocates: false,
        },
        BenchCase {
            name: "ascii_wildcard_star_match",
            pattern: "svc-*",
            subject: "svc-web",
            allocates: false,
        },
        BenchCase {
            name: "ascii_wildcard_question_match",
            pattern: "svc-???",
            subject: "svc-web",
            allocates: false,
        },
        BenchCase {
            name: "ascii_wildcard_backtrack_match",
            pattern: "*-controller",
            subject: "users-controller",
            allocates: false,
        },
        // Worst-case shape for the two-pointer backtracking algorithm.
        BenchCase {
            name: "ascii_wildcard_heavy_backtrack",
            pattern: "a*a*a*a*b",
            subject: "aaaaaaaaaaaaaaaaaaaab",
            allocates: false,
        },
        BenchCase {
            name: "unicode_pattern_wildcard_match",
            pattern: "caf\u{00e9}-*",
            subject: "CAF\u{00c9}-PAYMENT",
            allocates: true,
        },
        BenchCase {
            name: "unicode_pattern_ascii_subject",
            pattern: "caf\u{00e9}-*",
            subject: "CAFE-PAYMENT",
            allocates: true,
        },
        BenchCase {
            name: "ascii_pattern_unicode_subject",
            pattern: "caf*",
            subject: "caf\u{00e9}-controller",
            allocates: true,
        },
        BenchCase {
            name: "unicode_exact_match",
            pattern: "caf\u{00e9}",
            subject: "CAF\u{00c9}",
            allocates: true,
        },
    ]
}

fn bench_wall_time(c: &mut Criterion) {
    for case in cases() {
        let matcher = GlobMatcher::new(case.pattern);
        c.bench_function(&format!("glob_matcher/{}/wall_time", case.name), |b| {
            b.iter(|| black_box(matcher.matches(black_box(case.subject))))
        });
    }
}

fn bench_allocs(c: &mut Criterion<AllocatedBytesMeasurement<System>>) {
    for case in cases().into_iter().filter(|case| case.allocates) {
        let matcher = GlobMatcher::new(case.pattern);
        c.bench_function(
            &format!("glob_matcher/{}/allocated_bytes", case.name),
            |b| b.iter(|| black_box(matcher.matches(black_box(case.subject)))),
        );
    }
}

criterion_group!(benches, bench_wall_time);

// Not `criterion_group!`: its `config =` would be overridden by the command-line flags.
fn alloc_benches() {
    bench_allocs(&mut memory_allocated_criterion(&GLOBAL));
}

criterion_main!(alloc_benches, benches);
