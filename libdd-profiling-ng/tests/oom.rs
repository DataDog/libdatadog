// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Allocation failure, injected: a whole profiling cycle (tables, samples,
//! encoding, compression, requests) is run once per allocation it makes, with
//! that one allocation failing. Every run must end in `Error::OutOfMemory` or
//! success, never in a panic or an abort.
//!
//! It is its own test binary because it replaces the global allocator.

#![cfg(all(feature = "pprof", feature = "otel"))]

use core::alloc::{GlobalAlloc, Layout};
use core::cell::Cell;
use libdd_profiling_ng::encode::otlp::{OtlpSampleType, ProfileSpec, Scope};
use libdd_profiling_ng::encode::{EncodeOptions, Period, Resource};
use libdd_profiling_ng::error::Error;
use libdd_profiling_ng::link::Link;
use libdd_profiling_ng::profile::{
    Label, LabelValue, Profile, Sample, SampleType, SampleTypeIndex, SampleValue,
};
use libdd_profiling_ng::request::{self, Compression, DatadogOptions};
use libdd_profiling_ng::tables::{
    Function, LocalFunctionTable, LocalLocationTable, LocalMappingTable, LocalStackTable,
    LocalStringTable, Location, LocationIndex, Mapping, MappingIndex, StringIndex,
};
use std::alloc::System;

/// Fails the allocation the countdown reaches, on the thread that armed it.
struct Failing;

thread_local! {
    /// Allocations left before the one that fails; `None` when disarmed.
    static COUNTDOWN: Cell<Option<u64>> = const { Cell::new(None) };
    /// Whether the armed failure happened.
    static FAILED: Cell<bool> = const { Cell::new(false) };
}

/// Whether this allocation should fail, counting it down.
fn should_fail() -> bool {
    COUNTDOWN.with(|countdown| match countdown.get() {
        Some(0) => {
            countdown.set(None);
            FAILED.with(|failed| failed.set(true));
            true
        }
        Some(n) => {
            countdown.set(Some(n - 1));
            false
        }
        None => false,
    })
}

// SAFETY: forwards to the system allocator, or returns null, which
// `GlobalAlloc` allows for any allocation.
unsafe impl GlobalAlloc for Failing {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if should_fail() {
            return core::ptr::null_mut();
        }
        // SAFETY: the caller's contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if should_fail() {
            return core::ptr::null_mut();
        }
        // SAFETY: the caller's contract.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if should_fail() {
            return core::ptr::null_mut();
        }
        // SAFETY: the caller's contract.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller's contract.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Failing = Failing;

const START: i64 = 1_700_000_000_000_000_000;
const END: i64 = START + 60_000_000_000;

/// One profiling cycle. It allocates only through the library, so the
/// injected failure always lands in library code.
#[allow(clippy::too_many_lines, reason = "one cycle, in order")]
fn cycle() -> Result<(), Error> {
    let strings = LocalStringTable::new()?;
    let functions = LocalFunctionTable::new()?;
    let mappings = LocalMappingTable::new()?;
    let locations = LocalLocationTable::new()?;
    let stacks = LocalStackTable::new()?;

    let types = [
        SampleType {
            name: strings.intern("cpu-time")?,
            unit: strings.intern("nanoseconds")?,
        },
        SampleType {
            name: strings.intern("alloc-space")?,
            unit: strings.intern("bytes")?,
        },
    ];
    let thread = strings.intern("thread name")?;
    let task = strings.intern("task name")?;
    let libc = mappings.intern(Mapping {
        memory_start: 0x1000,
        memory_limit: 0x9000,
        file_offset: 0,
        filename: strings.intern("libc.so.6")?,
        build_id: strings.intern("abc")?,
    })?;
    let mut leaf_locations = [LocationIndex::ZERO; 8];
    for (i, slot) in (0_u32..).zip(leaf_locations.iter_mut()) {
        let function = functions.intern(Function {
            name: strings.intern(["a", "b", "c", "d", "e", "f", "g", "h"][i as usize])?,
            system_name: strings.intern("")?,
            filename: strings.intern("app.py")?,
        })?;
        *slot = locations.intern(Location {
            mapping: if i % 3 == 0 { libc } else { MappingIndex::ZERO },
            function,
            address: u64::from(i) * 16,
            line: i + 1,
            column: 0,
        })?;
    }

    let mut profile = Profile::try_new(
        strings, functions, mappings, locations, stacks, &types, START,
    )?;
    let names = ["MainThread", "worker-1", "worker-2"];
    for i in 0..40_u32 {
        let depth = 1 + (i as usize % leaf_locations.len());
        let stack = profile.stacks().intern(&leaf_locations[..depth])?;
        let labels = [
            Label {
                key: thread,
                value: LabelValue::Str(names[i as usize % names.len()]),
            },
            Label {
                key: task,
                value: LabelValue::Num {
                    value: i64::from(i % 5),
                    unit: StringIndex::ZERO,
                },
            },
        ];
        let values = [
            SampleValue {
                sample_type: SampleTypeIndex::from_index(0),
                value: 10,
            },
            SampleValue {
                sample_type: SampleTypeIndex::from_index(1),
                value: i64::from(i),
            },
        ];
        profile.add_sample(Sample {
            stack,
            values: &values,
            labels: &labels,
            link: Link::from_parts(0, u64::from(i % 4), u64::from(i % 7)),
            local_root_span_id: u64::from(i % 3),
            timestamp_ns: if i % 4 == 0 { START + i64::from(i) } else { 0 },
        })?;
    }
    profile.set_endpoint(1, "GET /users")?;
    profile.add_endpoint_count("GET /users", 3)?;

    let resource = Resource {
        service: "svc",
        tags: &[("team", "profiling")],
        ..Resource::default()
    };
    let period = Some(Period {
        name: "cpu-time",
        unit: "nanoseconds",
        value: 10,
    });
    let options = DatadogOptions {
        family: "test",
        period,
        attachments: &[("code-provenance.json", b"{}")],
        ..DatadogOptions::default()
    };
    let compressions = [Compression::None, Compression::Gzip, Compression::Zstd];
    for compression in compressions.into_iter().filter(|c| c.is_available()) {
        drop(request::datadog(
            &profile,
            END,
            &resource,
            &options,
            EncodeOptions::default(),
            compression,
        )?);
        let specs = [
            ProfileSpec {
                source: SampleTypeIndex::from_index(0),
                sample_type: OtlpSampleType::CpuTime,
                period,
            },
            ProfileSpec {
                source: SampleTypeIndex::from_index(1),
                sample_type: OtlpSampleType::AllocSize,
                period: None,
            },
        ];
        let scope = Scope {
            name: "profiler",
            version: "1",
            attributes: &[],
        };
        drop(request::otlp(
            &profile,
            END,
            &resource,
            &scope,
            &specs,
            EncodeOptions::default(),
            compression,
        )?);
    }
    profile.reset(END)?;
    Ok(())
}

#[test]
fn every_allocation_failure_is_reported_as_out_of_memory() {
    // Without failures, the cycle succeeds.
    assert_eq!(cycle(), Ok(()));
    // Under Miri, every 50th failure point: each cycle is slow interpreted,
    // and the error paths still run through the unsafe code they clean up.
    let stride = if cfg!(miri) { 50 } else { 1 };
    let mut failures = 0_u64;
    for n in (0..).step_by(stride) {
        FAILED.with(|failed| failed.set(false));
        COUNTDOWN.with(|countdown| countdown.set(Some(n)));
        let result = cycle();
        COUNTDOWN.with(|countdown| countdown.set(None));
        if !FAILED.with(Cell::get) {
            // Allocation `n` was past the last one: every failure point is covered.
            assert_eq!(result, Ok(()), "a cycle with no failure succeeds");
            break;
        }
        failures += 1;
        // A failure some code can recover from (a cache, say) may still
        // succeed; any other outcome is out of memory.
        if let Err(error) = result {
            assert_eq!(error, Error::OutOfMemory, "allocation {n} failed");
        }
    }
    let expected = if cfg!(miri) { 5 } else { 100 };
    assert!(
        failures > expected,
        "only {failures} allocations were tested"
    );
    println!("injected {failures} allocation failures");
}
