// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! A profile built against real tables, lowered to pprof, and
//! decoded again with `prost` structs written from the `.proto` files: an
//! independent decoder, not golden bytes.

#![allow(
    clippy::too_many_lines,
    clippy::similar_names,
    clippy::struct_field_names,
    reason = "test fixtures mirror the protos field for field"
)]
#![cfg(feature = "pprof")]

use crate::encode::{EncodeOptions, Period, Resource, pprof};
use crate::error::Error;
use crate::link::Link;
use crate::profile::{
    Label, LabelValue, Profile, Sample, SampleType, SampleTypeIndex, SampleValue,
};
use crate::request;
use crate::tables::{
    Config, Function, FunctionIndex, Location, LocationIndex, Mapping, StackIndex, StringIndex,
    ThreadFunctionTable, ThreadLocationTable, ThreadMappingTable, ThreadStackTable,
    ThreadStringTable,
};
use prost::Message;
use rust_alloc::string::{String, ToString};
use rust_alloc::vec::Vec;

// pprof, from perftools.profiles.

#[derive(Clone, PartialEq, Message)]
struct PProfile {
    #[prost(message, repeated, tag = "1")]
    sample_type: Vec<PValueType>,
    #[prost(message, repeated, tag = "2")]
    sample: Vec<PSample>,
    #[prost(message, repeated, tag = "3")]
    mapping: Vec<PMapping>,
    #[prost(message, repeated, tag = "4")]
    location: Vec<PLocation>,
    #[prost(message, repeated, tag = "5")]
    function: Vec<PFunction>,
    #[prost(string, repeated, tag = "6")]
    string_table: Vec<String>,
    #[prost(int64, tag = "9")]
    time_nanos: i64,
    #[prost(int64, tag = "10")]
    duration_nanos: i64,
    #[prost(message, optional, tag = "11")]
    period_type: Option<PValueType>,
    #[prost(int64, tag = "12")]
    period: i64,
}

#[derive(Clone, PartialEq, Message)]
struct PValueType {
    #[prost(int64, tag = "1")]
    r#type: i64,
    #[prost(int64, tag = "2")]
    unit: i64,
}

#[derive(Clone, PartialEq, Message)]
struct PSample {
    #[prost(uint64, repeated, tag = "1")]
    location_id: Vec<u64>,
    #[prost(int64, repeated, tag = "2")]
    value: Vec<i64>,
    #[prost(message, repeated, tag = "3")]
    label: Vec<PLabel>,
}

#[derive(Clone, PartialEq, Message)]
struct PLabel {
    #[prost(int64, tag = "1")]
    key: i64,
    #[prost(int64, tag = "2")]
    str: i64,
    #[prost(int64, tag = "3")]
    num: i64,
    #[prost(int64, tag = "4")]
    num_unit: i64,
}

#[derive(Clone, PartialEq, Message)]
struct PMapping {
    #[prost(uint64, tag = "1")]
    id: u64,
    #[prost(uint64, tag = "2")]
    memory_start: u64,
    #[prost(uint64, tag = "3")]
    memory_limit: u64,
    #[prost(uint64, tag = "4")]
    file_offset: u64,
    #[prost(int64, tag = "5")]
    filename: i64,
    #[prost(int64, tag = "6")]
    build_id: i64,
}

#[derive(Clone, PartialEq, Message)]
struct PLocation {
    #[prost(uint64, tag = "1")]
    id: u64,
    #[prost(uint64, tag = "2")]
    mapping_id: u64,
    #[prost(uint64, tag = "3")]
    address: u64,
    #[prost(message, repeated, tag = "4")]
    line: Vec<PLine>,
}

#[derive(Clone, PartialEq, Message)]
struct PLine {
    #[prost(uint64, tag = "1")]
    function_id: u64,
    #[prost(int64, tag = "2")]
    line: i64,
    #[prost(int64, tag = "3")]
    column: i64,
}

#[derive(Clone, PartialEq, Message)]
struct PFunction {
    #[prost(uint64, tag = "1")]
    id: u64,
    #[prost(int64, tag = "2")]
    name: i64,
    #[prost(int64, tag = "3")]
    system_name: i64,
    #[prost(int64, tag = "4")]
    filename: i64,
}

/// A profile's five tables, all of the thread-safe kind, so the test can
/// keep interning while a profile reads them.
struct Tables {
    strings: ThreadStringTable,
    functions: ThreadFunctionTable,
    mappings: ThreadMappingTable,
    locations: ThreadLocationTable,
    stacks: ThreadStackTable,
}

type TestProfile<'t> = Profile<
    &'t ThreadStringTable,
    &'t ThreadFunctionTable,
    &'t ThreadMappingTable,
    &'t ThreadLocationTable,
    &'t ThreadStackTable,
>;

impl Tables {
    fn new() -> Self {
        let config = |arena_bytes| Config {
            regions: 1,
            arena_bytes,
        };
        Self {
            strings: ThreadStringTable::new(config(1 << 16)).unwrap(),
            functions: ThreadFunctionTable::new(config(0)).unwrap(),
            mappings: ThreadMappingTable::new(config(0)).unwrap(),
            locations: ThreadLocationTable::new(config(0)).unwrap(),
            stacks: ThreadStackTable::new(config(1 << 16)).unwrap(),
        }
    }

    fn s(&self, text: &str) -> StringIndex {
        self.strings.intern(text).unwrap()
    }

    fn function(&self, name: &str) -> FunctionIndex {
        self.functions
            .intern(Function {
                name: self.s(name),
                system_name: self.s(name),
                filename: self.s("app.py"),
            })
            .unwrap()
    }

    fn location(&self, function: FunctionIndex, line: u32) -> LocationIndex {
        self.locations
            .intern(Location {
                function,
                line,
                ..Location::default()
            })
            .unwrap()
    }

    fn stack(&self, locations: &[LocationIndex]) -> StackIndex {
        self.stacks.intern(locations).unwrap()
    }

    fn profile(&self, types: &[SampleType]) -> TestProfile<'_> {
        Profile::try_new(
            &self.strings,
            &self.functions,
            &self.mappings,
            &self.locations,
            &self.stacks,
            types,
            START,
        )
        .unwrap()
    }
}

const START: i64 = 1_700_000_000_000_000_000;
const END: i64 = START + 60_000_000_000;
const TIMESTAMP: i64 = START + 1_000;
const TRACE_ID: [u8; 16] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
const SPAN_ID: [u8; 8] = [0, 0, 0, 0, 0, 0, 0x12, 0x34];

/// A value for the sample type at `index`.
const fn v(index: u32, value: i64) -> SampleValue {
    SampleValue {
        sample_type: SampleTypeIndex::from_index(index),
        value,
    }
}

const PERIOD: Option<Period<'static>> = Some(Period {
    name: "cpu-time",
    unit: "nanoseconds",
    value: 10_000_000,
});

/// cpu-time, cpu-samples (CPU), wall-time (wall), alloc-space (memory), with
/// a sample in a span added twice, a memory sample in a native mapping, and a
/// timed sample. The tables also hold entries no sample uses.
fn build(t: &Tables) -> TestProfile<'_> {
    let sample_type = |name, unit| SampleType {
        name: t.s(name),
        unit: t.s(unit),
    };
    let types = [
        sample_type("cpu-time", "nanoseconds"),
        sample_type("cpu-samples", "count"),
        sample_type("wall-time", "nanoseconds"),
        sample_type("alloc-space", "bytes"),
    ];
    let main = t.function("main");
    let foo = t.function("foo");
    // Entries nothing in the profile uses: they must not reach the output.
    let unused = t.function("unused_function");
    t.location(unused, 99);
    t.mappings
        .intern(Mapping {
            filename: t.s("unused.so"),
            ..Mapping::default()
        })
        .unwrap();

    let libc = t
        .mappings
        .intern(Mapping {
            memory_start: 0x7000,
            memory_limit: 0x9000,
            file_offset: 0x100,
            filename: t.s("libc.so.6"),
            build_id: t.s("abcdef"),
        })
        .unwrap();
    let native = t
        .locations
        .intern(Location {
            mapping: libc,
            function: t.function("malloc"),
            address: 0x7abc,
            line: 0,
            column: 0,
        })
        .unwrap();

    let foo3 = t.location(foo, 3);
    let main10 = t.location(main, 10);
    let mut profile = t.profile(&types);
    let labels = [
        Label {
            key: t.s("thread name"),
            value: LabelValue::Str("MainThread"),
        },
        Label {
            key: t.s("task name"),
            value: LabelValue::Str("task-1234"),
        },
        // Already a semantic-convention name.
        Label {
            key: t.s("thread.id"),
            value: LabelValue::Num {
                value: 7,
                unit: StringIndex::ZERO,
            },
        },
    ];
    let in_span = Sample {
        stack: t.stack(&[foo3, main10]),
        values: &[v(0, 10), v(1, 1), v(2, 20)],
        labels: &labels,
        link: Link {
            trace_id: TRACE_ID,
            span_id: SPAN_ID,
        },
        local_root_span_id: 42,
        timestamp_ns: 0,
    };
    profile.add_sample(in_span).unwrap();
    profile.add_sample(in_span).unwrap();
    profile
        .add_sample(Sample {
            stack: t.stack(&[native, main10]),
            values: &[v(3, 512)],
            labels: &[],
            link: Link::default(),
            local_root_span_id: 0,
            timestamp_ns: 0,
        })
        .unwrap();
    profile
        .add_sample(Sample {
            stack: t.stack(&[foo3]),
            values: &[v(0, 5), v(1, 1), v(2, 5)],
            labels: &[],
            link: Link::default(),
            local_root_span_id: 0,
            timestamp_ns: TIMESTAMP,
        })
        .unwrap();
    profile.set_endpoint(42, "GET /users").unwrap();
    profile.add_endpoint_count("GET /users", 3).unwrap();
    profile
}

const RESOURCE: Resource<'static> = Resource {
    service: "svc",
    env: "prod",
    version: "1.2.3",
    host_name: "host-1",
    runtime_id: "rid",
    language: "python",
    runtime_name: "CPython",
    runtime_version: "3.13.1",
    profiler_version: "4.0.0",
    container_id: "",
    process_id: 77,
    tags: &[
        ("team", "profiling"),
        ("env", "staging"),
        ("runtime-id", "other"),
        ("process_id", "78"),
        ("git.commit.sha", "abc123"),
        ("git.repository_url", "https://github.com/org/repo"),
        ("kube_namespace", "default"),
        ("pod_name", "web-1"),
    ],
};

#[cfg_attr(
    miri,
    ignore = "safe encoding; the unsafe it reaches (tables, collections, proto::Writer) has its own Miri-run tests"
)]
#[test]
fn pprof_has_every_sample_type_and_span_labels() {
    let t = Tables::new();
    let profile = build(&t);
    let bytes = pprof::encode(&profile, END, PERIOD, EncodeOptions::default()).unwrap();
    let decoded = PProfile::decode(bytes.as_slice()).unwrap();
    let st = &decoded.string_table;
    let s = |i: i64| st[usize::try_from(i).unwrap()].as_str();

    assert_eq!(s(0), "");
    let types: Vec<_> = decoded.sample_type.iter().map(|t| s(t.r#type)).collect();
    assert_eq!(
        types,
        ["cpu-time", "cpu-samples", "wall-time", "alloc-space"]
    );
    assert_eq!(decoded.time_nanos, START);
    assert_eq!(decoded.duration_nanos, END - START);
    assert_eq!(s(decoded.period_type.as_ref().unwrap().r#type), "cpu-time");
    assert_eq!(decoded.period, 10_000_000);
    assert_eq!(decoded.sample.len(), 3, "the two equal samples are one");

    let location = |location_id: u64| {
        let location = &decoded.location[usize::try_from(location_id - 1).unwrap()];
        assert_eq!(location.id, location_id);
        location
    };
    let function_name = |location_id: u64| {
        let line = &location(location_id).line[0];
        let function = &decoded.function[usize::try_from(line.function_id - 1).unwrap()];
        assert_eq!(function.id, line.function_id);
        (s(function.name).to_string(), line.line)
    };
    let labels = |sample: &PSample| -> Vec<(String, String, i64)> {
        sample
            .label
            .iter()
            .map(|l| (s(l.key).to_string(), s(l.str).to_string(), l.num))
            .collect()
    };

    let in_span = &decoded.sample[0];
    assert_eq!(in_span.value, [20, 2, 40, 0], "summed over both samples");
    let names: Vec<_> = in_span
        .location_id
        .iter()
        .map(|&id| function_name(id))
        .collect();
    assert_eq!(names, [("foo".into(), 3), ("main".into(), 10)]);
    let in_span_labels = labels(in_span);
    assert!(in_span_labels.contains(&("thread name".into(), "MainThread".into(), 0)));
    assert!(in_span_labels.contains(&("task name".into(), "task-1234".into(), 0)));
    assert!(in_span_labels.contains(&("thread.id".into(), String::new(), 7)));
    assert!(in_span_labels.contains(&("span id".into(), String::new(), 0x1234)));
    assert!(in_span_labels.contains(&("local root span id".into(), String::new(), 42)));
    assert!(in_span_labels.contains(&("trace endpoint".into(), "GET /users".into(), 0)));
    // pprof has no trace id.
    assert!(!st.iter().any(|s| s.contains("trace id")));

    // The memory sample's leaf is native code in a mapping.
    let memory = &decoded.sample[1];
    assert_eq!(memory.value, [0, 0, 0, 512]);
    assert_eq!(labels(memory), []);
    let leaf = location(memory.location_id[0]);
    assert_eq!(leaf.address, 0x7abc);
    let mapping = &decoded.mapping[usize::try_from(leaf.mapping_id - 1).unwrap()];
    assert_eq!(mapping.id, leaf.mapping_id);
    assert_eq!(
        (
            mapping.memory_start,
            mapping.memory_limit,
            mapping.file_offset
        ),
        (0x7000, 0x9000, 0x100)
    );
    assert_eq!(
        (s(mapping.filename), s(mapping.build_id)),
        ("libc.so.6", "abcdef")
    );
    assert_eq!(location(memory.location_id[1]).mapping_id, 0, "no mapping");

    let timed = &decoded.sample[2];
    assert_eq!(
        labels(timed),
        [("end_timestamp_ns".into(), String::new(), TIMESTAMP)]
    );

    // Only what the samples use, numbered densely.
    assert_eq!(decoded.mapping.len(), 1);
    assert_eq!(decoded.location.len(), 3);
    assert_eq!(decoded.function.len(), 3);
    for unused in ["unused_function", "unused.so"] {
        assert!(!st.iter().any(|s| s == unused), "{unused} was written");
    }
}

#[cfg_attr(
    miri,
    ignore = "safe encoding; the unsafe it reaches (tables, collections, proto::Writer) has its own Miri-run tests"
)]
#[cfg_attr(
    miri,
    ignore = "safe encoding; the unsafe it reaches (tables, collections, proto::Writer) has its own Miri-run tests"
)]
#[cfg_attr(
    miri,
    ignore = "safe encoding; the unsafe it reaches (tables, collections, proto::Writer) has its own Miri-run tests"
)]
#[test]
fn the_size_limit_applies() {
    let t = Tables::new();
    let profile = build(&t);
    let tiny = EncodeOptions { max_bytes: 64 };
    assert_eq!(
        pprof::encode(&profile, END, PERIOD, tiny).unwrap_err(),
        Error::Full
    );
}

#[cfg_attr(
    miri,
    ignore = "safe encoding; the unsafe it reaches (tables, collections, proto::Writer) has its own Miri-run tests"
)]
#[test]
fn reset_and_invalid_samples() {
    fn bad(values: &[SampleValue]) -> Sample<'_> {
        Sample {
            stack: StackIndex::ZERO,
            values,
            labels: &[],
            link: Link::default(),
            local_root_span_id: 0,
            timestamp_ns: 0,
        }
    }
    let t = Tables::new();
    let mut profile = build(&t);
    let before = profile.samples().count();
    let unknown = [v(4, 1)];
    let repeated = [v(0, 1), v(0, 2)];
    assert_eq!(
        profile.add_sample(bad(&unknown)).unwrap_err(),
        Error::InvalidInput,
        "an unknown sample type"
    );
    // Repeated types are caught only with debug assertions.
    if cfg!(debug_assertions) {
        assert_eq!(
            profile.add_sample(bad(&repeated)).unwrap_err(),
            Error::InvalidInput,
            "a repeated sample type"
        );
    }
    assert_eq!(profile.samples().count(), before);
    profile.reset(END).unwrap();
    assert_eq!(profile.samples().count(), 0);
    assert_eq!(profile.start_ns(), END);
    let decoded = PProfile::decode(
        pprof::encode(&profile, END + 1, PERIOD, EncodeOptions::default())
            .unwrap()
            .as_slice(),
    )
    .unwrap();
    assert!(decoded.sample.is_empty() && decoded.location.is_empty());
    assert_eq!(decoded.sample_type.len(), 4);
}

/// The value of header `name`.
fn header<'r>(request: &'r request::Request, name: &str) -> &'r str {
    let header = request.headers.iter().find(|h| h.name == name).unwrap();
    core::str::from_utf8(&header.value).unwrap()
}

#[cfg_attr(
    miri,
    ignore = "safe encoding; the unsafe it reaches (tables, collections, proto::Writer) has its own Miri-run tests"
)]
#[test]
fn datadog_request_is_a_multipart_form_with_event_json() {
    let t = Tables::new();
    let profile = build(&t);
    let options = request::DatadogOptions {
        library_name: "dd-trace-py",
        library_version: "4.0.0",
        family: "python",
        internal_json: r#"{"no_signals_workaround_enabled": "false"}"#,
        info_json: r#"{"profiler": {"version": "4.0.0"}}"#,
        process_tags: "entrypoint.name:app",
        period: PERIOD,
        attachments: &[("code-provenance.json", br#"{"v1":[]}"#)],
    };
    let req = request::datadog(
        &profile,
        END,
        &RESOURCE,
        &options,
        EncodeOptions::default(),
        request::Compression::None,
    )
    .unwrap();
    assert_eq!((req.method, req.path), ("POST", "/profiling/v1/input"));
    assert_eq!(header(&req, "DD-EVP-ORIGIN"), "dd-trace-py");
    assert_eq!(header(&req, "DD-EVP-ORIGIN-VERSION"), "4.0.0");
    let content_type = header(&req, "Content-Type");
    let boundary = content_type
        .strip_prefix("multipart/form-data; boundary=")
        .unwrap();

    // Split the body into parts: (headers, content).
    let body = req.body.as_slice();
    let delimiter = [b"--", boundary.as_bytes()].concat();
    let mut parts = Vec::new();
    let mut rest = body;
    while let Some(at) = rest.windows(delimiter.len()).position(|w| w == delimiter) {
        let after = &rest[at + delimiter.len()..];
        if after.starts_with(b"--") {
            break;
        }
        let next = after
            .windows(delimiter.len())
            .position(|w| w == delimiter)
            .unwrap();
        let part = &after[2..next - 2]; // drop the CRLFs around the part
        let split = part.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        parts.push((
            String::from_utf8(part[..split].to_vec()).unwrap(),
            part[split + 4..].to_vec(),
        ));
        rest = &after[next..];
    }
    assert_eq!(parts.len(), 3);
    assert!(
        parts[0]
            .0
            .contains("name=\"event\"; filename=\"event.json\"")
    );
    assert!(parts[0].0.contains("Content-Type: application/json"));
    assert!(parts[1].0.contains("name=\"code-provenance.json\""));
    assert!(parts[2].0.contains("name=\"profile.pprof\""));
    let pprof = PProfile::decode(parts[2].1.as_slice()).unwrap();
    assert_eq!(pprof.sample.len(), 3);

    let event: serde_json::Value = serde_json::from_slice(&parts[0].1).unwrap();
    assert_eq!(
        event["attachments"],
        serde_json::json!(["code-provenance.json", "profile.pprof"])
    );
    assert_eq!(event["family"], "python");
    assert_eq!(event["version"], "4");
    assert_eq!(event["start"], "2023-11-14T22:13:20.000000000Z");
    assert_eq!(event["end"], "2023-11-14T22:14:20.000000000Z");
    assert_eq!(
        event["endpoint_counts"],
        serde_json::json!({"GET /users": 3})
    );
    assert_eq!(event["process_tags"], "entrypoint.name:app");
    assert_eq!(event["internal"]["no_signals_workaround_enabled"], "false");
    assert_eq!(
        event["internal"]["libdatadog_version"],
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(event["info"]["profiler"]["version"], "4.0.0");
    let tags = event["tags_profiler"].as_str().unwrap();
    for tag in [
        "service:svc",
        "env:prod",
        "version:1.2.3",
        "runtime-id:rid",
        "language:python",
        "process_id:77",
        "team:profiling",
    ] {
        assert!(tags.split(',').any(|t| t == tag), "{tag} in {tags}");
    }
}

/// Without zstd, Auto falls back to gzip.
#[cfg(all(feature = "gzip", not(feature = "zstd")))]
#[cfg_attr(
    miri,
    ignore = "safe encoding; the unsafe it reaches (tables, collections, proto::Writer) has its own Miri-run tests"
)]
#[test]
fn datadog_auto_compression_is_gzip_without_zstd() {
    let t = Tables::new();
    let profile = build(&t);
    let plain = pprof::encode(&profile, END, PERIOD, EncodeOptions::default()).unwrap();
    let options = request::DatadogOptions {
        family: "python",
        period: PERIOD,
        attachments: &[("code-provenance.json", br#"{"v1":[]}"#)],
        ..Default::default()
    };
    let req = request::datadog(
        &profile,
        END,
        &RESOURCE,
        &options,
        EncodeOptions::default(),
        request::Compression::Auto,
    )
    .unwrap();
    let body = req.body.as_slice();
    // Each part's content starts after its headers' blank line: event.json
    // plain, then the attachment and the profile as gzip members.
    let contents: Vec<&[u8]> = body
        .windows(4)
        .enumerate()
        .filter(|(_, w)| *w == b"\r\n\r\n")
        .map(|(i, _)| &body[i + 4..])
        .collect();
    assert_eq!(contents.len(), 3, "event.json, the attachment, the profile");
    assert!(contents[0].starts_with(br#"{"attachments":["#));
    for part in &contents[1..] {
        assert!(part.starts_with(&[0x1f, 0x8b, 8]), "a gzip member");
    }
    let mut decoded = Vec::new();
    std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(contents[2]), &mut decoded)
        .unwrap();
    assert_eq!(decoded, plain.as_slice());
}

#[cfg(feature = "zstd")]
#[cfg_attr(
    miri,
    ignore = "safe encoding; the unsafe it reaches (tables, collections, proto::Writer) has its own Miri-run tests"
)]
#[test]
fn datadog_auto_compression_is_zstd_for_the_profile_and_attachments() {
    let t = Tables::new();
    let profile = build(&t);
    let plain = pprof::encode(&profile, END, PERIOD, EncodeOptions::default()).unwrap();
    let options = request::DatadogOptions {
        family: "python",
        period: PERIOD,
        attachments: &[("code-provenance.json", br#"{"v1":[]}"#)],
        ..Default::default()
    };
    let req = request::datadog(
        &profile,
        END,
        &RESOURCE,
        &options,
        EncodeOptions::default(),
        request::Compression::Auto,
    )
    .unwrap();
    let body = req.body.as_slice();
    // Each compressed part starts a zstd frame: the attachment, then the profile.
    let zstd_magic = [0x28, 0xb5, 0x2f, 0xfd];
    let frames: Vec<usize> = body
        .windows(4)
        .enumerate()
        .filter(|(_, w)| *w == zstd_magic)
        .map(|(i, _)| i)
        .collect();
    assert_eq!(
        frames.len(),
        2,
        "the attachment and the profile, not event.json"
    );
    let mut decoded = Vec::new();
    std::io::Read::read_to_end(
        &mut zstd::stream::read::Decoder::new(&body[frames[1]..])
            .unwrap()
            .single_frame(),
        &mut decoded,
    )
    .unwrap();
    assert_eq!(decoded, plain.as_slice());
    assert!(
        body.windows(16)
            .any(|w| w == br#"{"attachments":["#.as_slice()),
        "event.json stays plain JSON"
    );
}

#[cfg_attr(
    miri,
    ignore = "safe encoding; the unsafe it reaches (tables, collections, proto::Writer) has its own Miri-run tests"
)]
#[cfg(all(feature = "gzip", feature = "zstd"))]
#[cfg_attr(
    miri,
    ignore = "safe encoding; the unsafe it reaches (tables, collections, proto::Writer) has its own Miri-run tests"
)]
#[cfg_attr(
    miri,
    ignore = "safe encoding; the unsafe it reaches (tables, collections, proto::Writer) has its own Miri-run tests"
)]
#[test]
fn untimed_samples_are_summed_and_timed_ones_kept() {
    let t = Tables::new();
    let types = [
        SampleType {
            name: t.s("cpu-time"),
            unit: t.s("nanoseconds"),
        },
        SampleType {
            name: t.s("alloc-space"),
            unit: t.s("bytes"),
        },
    ];
    let main = t.function("main");
    let stack = t.stack(&[t.location(main, 10)]);
    let mut profile = t.profile(&types);
    let thread = |name| Label {
        key: t.s("thread name"),
        value: LabelValue::Str(name),
    };
    let task = |name| Label {
        key: t.s("task name"),
        value: LabelValue::Str(name),
    };
    let mut add = |labels: &[Label<'_>], local_root_span_id, timestamp_ns, dense: &[i64]| {
        let values: Vec<SampleValue> = (0..)
            .zip(dense)
            .filter(|&(_, &value)| value != 0)
            .map(|(index, &value)| v(index, value))
            .collect();
        profile
            .add_sample(Sample {
                stack,
                values: &values,
                labels,
                link: Link::default(),
                local_root_span_id,
                timestamp_ns,
            })
            .unwrap();
    };
    add(&[thread("T1"), task("a")], 1, START + 10, &[5, 0]);
    add(&[thread("T1"), task("b")], 2, START + 20, &[7, 0]);
    add(&[thread("T2")], 0, START + 30, &[9, 0]);
    add(&[thread("T1")], 0, START + 40, &[0, 3]); // not a CPU sample
    add(&[thread("T1"), task("a")], 1, START + 50, &[11, 0]);
    // Untimed samples that combine are summed.
    add(&[thread("T1"), task("a")], 0, 0, &[2, 0]);
    add(&[thread("T1"), task("b")], 0, 0, &[3, 0]);
    add(&[thread("T1"), task("a")], 0, 0, &[4, 0]);

    // The untimed samples group by labels (a: 2 + 4, b: 3), and each of the 5
    // timed samples is its own.
    let pprof = PProfile::decode(
        pprof::encode(&profile, END, PERIOD, EncodeOptions::default())
            .unwrap()
            .as_slice(),
    )
    .unwrap();
    assert_eq!(pprof.sample.len(), 7);
    let untimed: Vec<i64> = pprof
        .sample
        .iter()
        .filter(|s| {
            !s.label
                .iter()
                .any(|l| pprof.string_table[usize::try_from(l.key).unwrap()] == "end_timestamp_ns")
        })
        .map(|s| s.value[0])
        .collect();
    assert_eq!(untimed, [6, 3]);
}

/// Label order is part of a sample's identity, so pprof does not merge
/// samples whose labels differ only in order.
#[cfg_attr(
    miri,
    ignore = "safe encoding; the unsafe it reaches (tables, collections, proto::Writer) has its own Miri-run tests"
)]
#[test]
fn label_order_splits_samples() {
    let t = Tables::new();
    let types = [SampleType {
        name: t.s("wall-time"),
        unit: t.s("nanoseconds"),
    }];
    let stack = t.stack(&[t.location(t.function("main"), 1)]);
    let mut profile = t.profile(&types);
    let a = Label {
        key: t.s("a"),
        value: LabelValue::Str("1"),
    };
    let b = Label {
        key: t.s("b"),
        value: LabelValue::Str("2"),
    };
    for labels in [[a, b], [b, a], [a, b]] {
        profile
            .add_sample(Sample {
                stack,
                values: &[v(0, 1)],
                labels: &labels,
                link: Link::default(),
                local_root_span_id: 0,
                timestamp_ns: 0,
            })
            .unwrap();
    }
    let pprof = PProfile::decode(
        pprof::encode(&profile, END, None, EncodeOptions::default())
            .unwrap()
            .as_slice(),
    )
    .unwrap();
    let values: Vec<i64> = pprof.sample.iter().map(|s| s.value[0]).collect();
    assert_eq!(values, [2, 1]);
}
