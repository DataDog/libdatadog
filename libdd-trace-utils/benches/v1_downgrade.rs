// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Benchmarks for the V1 → v0.4 downgrade encoders:
//! - `msgpack_encoder::v04::{write_to_slice_from_v1, to_vec_with_capacity_from_v1}`
//! - `json_log_encoder::encode_traces_v1`
//! - `agentless_encoder::encode_payload_from_v1`
//!
//! Exercises two realistic payload shapes (50 chunks × 10 spans = 500 spans):
//! - `scalar_only`: the common case (~12 scalar string/bool/int/float attributes per span,
//!   chunk-level attributes, payload-level metadata).
//! - `with_nested`: spans carrying nested `Array` and `KeyValueList` attributes (including a
//!   `meta_struct` root with a meta subtree split and span events) to exercise flattening and
//!   post-flatten deduplication.

use std::alloc::System;

use criterion::measurement::Measurement;
use criterion::{BenchmarkId, Criterion, Throughput, black_box};
use libdd_common::mutable_metadata::MutableMetadataHandle;
use libdd_tinybytes::{Bytes, BytesString};
use libdd_trace_utils::agentless_encoder;
use libdd_trace_utils::json_log_encoder;
use libdd_trace_utils::msgpack_encoder;
use libdd_trace_utils::span::v1::{
    AttributeValue, AttributeValueBytes, SpanBytes, SpanEventBytes, SpanKind, TraceChunkBytes,
    TracerPayloadBytes,
};
use libdd_trace_utils::span::vec_map::VecMap;
use libdd_trace_utils::tracer_metadata::TracerMetadata;
use thin_vec::ThinVec;
use tools::bench_utils::{MeasurementName, ReportingAllocator, memory_allocated_criterion};

#[global_allocator]
pub static GLOBAL: ReportingAllocator<System> = ReportingAllocator::new(System);

const NUM_CHUNKS: usize = 50;
const SPANS_PER_CHUNK: usize = 10;

fn bs(s: &'static str) -> BytesString {
    BytesString::from_static(s)
}

fn build_metadata() -> TracerMetadata {
    let mutable_metadata = MutableMetadataHandle::default();
    mutable_metadata.set_runtime_id("f0e1d2c3-b4a5-6789-0abc-def012345678".into());
    TracerMetadata {
        hostname: "benchmark-host".to_string(),
        env: "production".to_string(),
        app_version: "1.2.3".to_string(),
        mutable_metadata,
        tracer_version: "1.2.3".to_string(),
        language: "nodejs".to_string(),
        language_version: "24.7.0".to_string(),
        ..Default::default()
    }
}

fn build_span(span_id: u64, parent_id: u64, with_nested: bool) -> SpanBytes {
    let mut attributes: VecMap<BytesString, AttributeValueBytes> = VecMap::with_capacity(20);
    // 10 string/bool attributes
    attributes.insert(bs("http.method"), AttributeValue::String(bs("GET")));
    attributes.insert(
        bs("http.url"),
        AttributeValue::String(bs("https://api.example.com/v1/users/42")),
    );
    attributes.insert(
        bs("http.route"),
        AttributeValue::String(bs("/v1/users/:id")),
    );
    attributes.insert(
        bs("http.host"),
        AttributeValue::String(bs("api.example.com")),
    );
    attributes.insert(
        bs("http.useragent"),
        AttributeValue::String(bs("datadog-bench/1.0")),
    );
    attributes.insert(
        bs("peer.hostname"),
        AttributeValue::String(bs("db-primary.internal")),
    );
    attributes.insert(bs("db.system"), AttributeValue::String(bs("postgresql")));
    attributes.insert(bs("db.name"), AttributeValue::String(bs("orders")));
    attributes.insert(bs("language"), AttributeValue::String(bs("nodejs")));
    attributes.insert(bs("http.tls"), AttributeValue::Bool(true));

    // 4 numeric attributes
    attributes.insert(bs("http.status_code"), AttributeValue::Int(200));
    attributes.insert(bs("process_id"), AttributeValue::Int(12345));
    attributes.insert(bs("_dd.measured"), AttributeValue::Float(1.0));
    attributes.insert(bs("_dd.top_level"), AttributeValue::Float(1.0));

    let mut span_events = ThinVec::new();

    if with_nested {
        // Array of strings -> flattens to `http.request.headers.0`, `.1`, `.2`
        attributes.insert(
            bs("http.request.headers"),
            AttributeValue::Array(vec![
                AttributeValue::String(bs("application/json")),
                AttributeValue::String(bs("gzip")),
                AttributeValue::String(bs("keep-alive")),
            ]),
        );

        // Nested KeyValueList -> flattens to `user.id`, `user.tier`, `user.flags.0`, `user.flags.1`
        let mut user_kv = VecMap::with_capacity(3);
        user_kv.insert(bs("id"), AttributeValue::String(bs("usr_98765")));
        user_kv.insert(bs("tier"), AttributeValue::String(bs("enterprise")));
        user_kv.insert(
            bs("flags"),
            AttributeValue::Array(vec![AttributeValue::Bool(true), AttributeValue::Int(7)]),
        );
        user_kv.dedup();
        attributes.insert(bs("user"), AttributeValue::KeyValueList(user_kv));

        // meta_struct root (`appsec`) with a meta subtree (`events`) split
        let mut appsec_kv = VecMap::with_capacity(2);
        appsec_kv.insert(bs("blocked"), AttributeValue::Bool(false));
        appsec_kv.insert(
            bs("events"),
            AttributeValue::Array(vec![AttributeValue::String(bs("waf.rule.1"))]),
        );
        appsec_kv.dedup();
        attributes.insert(bs("appsec"), AttributeValue::KeyValueList(appsec_kv));

        // Top-level Bytes -> goes directly to meta_struct
        attributes.insert(
            bs("_dd.stack"),
            AttributeValue::Bytes(Bytes::from_static(b"\x81\xa3foo\xa3bar")),
        );

        let mut ev_attrs = VecMap::with_capacity(3);
        ev_attrs.insert(
            bs("exception.type"),
            AttributeValue::String(bs("TimeoutError")),
        );
        ev_attrs.insert(bs("retry.attempt"), AttributeValue::Int(2));
        let mut ev_nested = VecMap::with_capacity(1);
        ev_nested.insert(bs("code"), AttributeValue::Int(504));
        ev_nested.dedup();
        ev_attrs.insert(bs("detail"), AttributeValue::KeyValueList(ev_nested));
        ev_attrs.dedup();
        span_events.push(SpanEventBytes {
            time_unix_nano: 1_700_000_000_000_500_000,
            name: bs("exception"),
            attributes: ev_attrs,
        });
    }

    attributes.dedup();

    SpanBytes {
        service: bs("checkout-api"),
        name: bs("http.request"),
        resource: bs("GET /v1/users/:id"),
        r#type: bs("web"),
        span_id,
        parent_id,
        start: 1_700_000_000_000_000_000,
        duration: 123_456,
        error: false,
        span_kind: SpanKind::Server,
        env: bs("production"),
        version: bs("1.2.3"),
        component: bs("http"),
        attributes,
        span_links: ThinVec::new(),
        span_events,
    }
}

fn build_payload(with_nested: bool) -> TracerPayloadBytes {
    let mut chunks = Vec::with_capacity(NUM_CHUNKS);
    for chunk_idx in 0..NUM_CHUNKS {
        let trace_id_u128 = ((chunk_idx as u128 + 1) << 64) | (100_000_000_000 + chunk_idx as u128);
        let root_span_id = 100_000_000_000 + (chunk_idx as u64) * 100;
        let mut spans = Vec::with_capacity(SPANS_PER_CHUNK);
        for span_idx in 0..SPANS_PER_CHUNK {
            let span_id = root_span_id + span_idx as u64;
            let parent_id = if span_idx == 0 { 0 } else { root_span_id };
            spans.push(build_span(span_id, parent_id, with_nested));
        }

        let mut chunk_attrs = VecMap::with_capacity(2);
        chunk_attrs.insert(bs("team"), AttributeValue::String(bs("core")));
        chunk_attrs.insert(
            bs("_dd.p.upstream_services"),
            AttributeValue::String(bs("gw")),
        );
        chunk_attrs.dedup();

        chunks.push(TraceChunkBytes {
            priority: Some(1),
            origin: bs("lambda"),
            attributes: chunk_attrs,
            spans,
            dropped_trace: false,
            trace_id: trace_id_u128.to_be_bytes(),
            sampling_mechanism: Some(4),
        });
    }

    let mut payload_attrs = VecMap::with_capacity(2);
    payload_attrs.insert(
        bs("_dd.sdk.otlp_export"),
        AttributeValue::String(bs("false")),
    );
    payload_attrs.insert(
        bs("_dd.git.commit.sha"),
        AttributeValue::String(bs("0123456789abcdef0123456789abcdef01234567")),
    );
    payload_attrs.dedup();

    TracerPayloadBytes {
        container_id: bs("ctr-123456"),
        language_name: bs("nodejs"),
        language_version: bs("24.7.0"),
        tracer_version: bs("1.2.3"),
        runtime_id: bs("f0e1d2c3-b4a5-6789-0abc-def012345678"),
        chunks,
        attributes: payload_attrs,
        env: bs("production"),
        hostname: bs("benchmark-host"),
        app_version: bs("1.2.3"),
    }
}

fn bench_v1_downgrade<M: Measurement + MeasurementName + 'static>(c: &mut Criterion<M>) {
    let mut group = c.benchmark_group(format!("v1_downgrade/{}", M::name()));
    if M::name() == "wall_time" {
        group.sample_size(50);
    }
    let total_spans = (NUM_CHUNKS * SPANS_PER_CHUNK) as u64;
    group.throughput(Throughput::Elements(total_spans));

    let metadata = build_metadata();

    for (label, with_nested) in [("scalar_only", false), ("with_nested", true)] {
        let payload = build_payload(with_nested);

        // 1. Msgpack v0.4 downgrade into a pre-allocated slice (isolates scratch allocs).
        let encoded_len = msgpack_encoder::v04::to_encoded_byte_len_from_v1(&payload) as usize;
        let mut out_slice = vec![0u8; encoded_len];
        group.bench_function(BenchmarkId::new("msgpack_v04/write_to_slice", label), |b| {
            b.iter(|| {
                let mut cursor = out_slice.as_mut_slice();
                msgpack_encoder::v04::write_to_slice_from_v1(&mut cursor, black_box(&payload))
                    .expect("msgpack v04 downgrade write_to_slice failed");
                black_box(cursor.len())
            });
        });

        // 2. Msgpack v0.4 downgrade allocating the output Vec with exact capacity hint.
        group.bench_function(BenchmarkId::new("msgpack_v04/to_vec", label), |b| {
            b.iter(|| {
                black_box(msgpack_encoder::v04::to_vec_with_capacity_from_v1(
                    black_box(&payload),
                    encoded_len as u32,
                ))
            });
        });

        // 3. JSON log v1 downgrade into a reusable output Vec (clears without realloc).
        let mut log_out = Vec::with_capacity(512 * 1024);
        group.bench_function(BenchmarkId::new("json_log_v1", label), |b| {
            b.iter(|| {
                log_out.clear();
                let stats = json_log_encoder::encode_traces_v1(
                    black_box(&payload),
                    &mut log_out,
                    256 * 1024,
                )
                .expect("json_log_encoder encode_traces_v1 failed");
                black_box((stats.spans_written, log_out.len()))
            });
        });

        // 4. Agentless JSON v1 downgrade.
        group.bench_function(BenchmarkId::new("agentless_v1", label), |b| {
            b.iter(|| {
                black_box(
                    agentless_encoder::encode_payload_from_v1(
                        black_box(&payload.chunks),
                        black_box(&metadata),
                        false,
                    )
                    .expect("agentless encode_payload_from_v1 failed"),
                )
            });
        });
    }

    group.finish();
}

// Not a `criterion_group!`: the allocation runner builds its own allocator-reporting
// `Criterion`; the wall-clock `Criterion` passed by `bench_main_skip_ci!` is ignored.
fn v1_downgrade_alloc_benches(_wall_time: &mut Criterion) {
    let mut criterion = memory_allocated_criterion(&GLOBAL);
    bench_v1_downgrade(&mut criterion);
}

// Allocation results are only meaningful on a developer machine: CI runners would report
// noise, and the bench is too expensive to run twice per pipeline. Skip both runners in CI.
tools::bench_main_skip_ci!(
    bench_v1_downgrade,
    v1_downgrade_alloc_benches,
    ;
    skip = all
);
