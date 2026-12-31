// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::error::Error;
use crate::tables::{
    Config, FunctionIndex, Index, LocalStackTable, LocalStringTable, Record, ThreadFunctionTable,
    ThreadLocationTable, ThreadMappingTable, ThreadStackTable, ThreadStringTable,
};
use rust_alloc::boxed::Box;
use rust_alloc::vec;
use rust_alloc::vec::Vec;

extern crate std;

/// The single profile type a caller without generics, such as an FFI, would
/// use: every table behind it is chosen at runtime.
type DynProfile<'t> = Profile<
    &'t dyn Resolve<str>,
    &'t dyn Resolve<Function>,
    &'t dyn Resolve<Mapping>,
    &'t dyn Resolve<Location>,
    &'t dyn Resolve<[LocationIndex]>,
>;

/// Compiles only if every interning trait is dyn-compatible.
#[allow(dead_code)]
fn intern_traits_are_dyn_compatible(
    _: &dyn Resolve<str>,
    _: &dyn Intern<str>,
    _: &dyn Intern<Function>,
    _: &dyn Intern<Mapping>,
    _: &dyn Intern<Location>,
    _: &dyn Intern<[LocationIndex]>,
    _: Box<dyn Intern<[LocationIndex]>>,
) {
}

fn config(arena_bytes: usize) -> Config {
    Config {
        regions: 1,
        arena_bytes,
    }
}

/// A profile's tables, all of the thread-only kind.
struct Tables {
    strings: ThreadStringTable,
    functions: ThreadFunctionTable,
    mappings: ThreadMappingTable,
    locations: ThreadLocationTable,
    stacks: ThreadStackTable,
}

impl Tables {
    fn new() -> Self {
        Self {
            strings: ThreadStringTable::new(config(1 << 16)).unwrap(),
            functions: ThreadFunctionTable::new(config(0)).unwrap(),
            mappings: ThreadMappingTable::new(config(0)).unwrap(),
            locations: ThreadLocationTable::new(config(0)).unwrap(),
            stacks: ThreadStackTable::new(config(1 << 16)).unwrap(),
        }
    }
}

/// Interns a profile's sample types, a mapping, two locations (one of them
/// inlined code) and a stack through them, then adds samples and checks them,
/// all through trait objects.
#[allow(
    clippy::too_many_lines,
    reason = "one scenario, in order, through trait objects"
)]
fn exercise(
    strings: &dyn Intern<str>,
    functions: &dyn Intern<Function>,
    mappings: &dyn Intern<Mapping>,
    locations: &dyn Intern<Location>,
    stacks: &dyn Intern<[LocationIndex]>,
) {
    let cpu = SampleType {
        name: strings.intern("cpu-time").unwrap(),
        unit: strings.intern("nanoseconds").unwrap(),
    };
    let samples = SampleType {
        name: strings.intern("cpu-samples").unwrap(),
        unit: strings.intern("count").unwrap(),
    };
    let main = Function {
        name: strings.intern("main").unwrap(),
        system_name: StringIndex::ZERO,
        filename: strings.intern("main.py").unwrap(),
    };
    let work = Function {
        name: strings.intern("work").unwrap(),
        ..main
    };
    let helper = Function {
        name: strings.intern("helper").unwrap(),
        ..main
    };
    let (main, work, helper) = (
        functions.intern(main).unwrap(),
        functions.intern(work).unwrap(),
        functions.intern(helper).unwrap(),
    );
    // Interning again gives the same index.
    assert_eq!(
        functions.intern(Function::ZERO).unwrap(),
        FunctionIndex::ZERO
    );

    let python = mappings
        .intern(Mapping {
            memory_start: 0x1000,
            memory_limit: 0x9000,
            filename: strings.intern("python").unwrap(),
            ..Mapping::default()
        })
        .unwrap();
    // `helper` was inlined into `work`: each is its own location, leaf first.
    let at = |address, function, line| Location {
        mapping: python,
        address,
        function,
        line,
        column: 0,
    };
    let leaf = locations.intern(at(0x1234, helper, 11)).unwrap();
    let inliner = locations.intern(at(0x1234, work, 10)).unwrap();
    let root = locations.intern(at(0x1100, main, 3)).unwrap();
    let stack = stacks.intern(&[leaf, inliner, root]).unwrap();
    assert_eq!(stacks.intern(&[leaf, inliner, root]).unwrap(), stack);

    // `&dyn Intern` upcasts to `&dyn Resolve`, the profile's view.
    let mut profile: DynProfile<'_> = Profile::try_new(
        strings as &dyn Resolve<str>,
        functions as &dyn Resolve<Function>,
        mappings as &dyn Resolve<Mapping>,
        locations as &dyn Resolve<Location>,
        stacks as &dyn Resolve<[LocationIndex]>,
        &[cpu, samples],
        1_000,
    )
    .unwrap();

    let sample = |stack, values, timestamp_ns| Sample {
        stack,
        values,
        labels: &[],
        link: Link::default(),
        local_root_span_id: 0,
        timestamp_ns,
    };
    let cpu_type = profile.sample_type_index(0).unwrap();
    let count_type = profile.sample_type_index(1).unwrap();
    let both = [
        SampleValue {
            sample_type: cpu_type,
            value: 100,
        },
        SampleValue {
            sample_type: count_type,
            value: 1,
        },
    ];
    // Samples are appended in order, equal or not; the empty stack is a stack
    // too.
    profile.add_sample(sample(stack, &both, 0)).unwrap();
    profile.add_sample(sample(stack, &both, 0)).unwrap();
    profile
        .add_sample(sample(stack, &both[..1], 5_000))
        .unwrap();
    profile
        .add_sample(sample(StackIndex::ZERO, &both[..1], 0))
        .unwrap();

    let rows: Vec<(Vec<i64>, i64)> = profile
        .samples()
        .map(|row| (row.values.to_vec(), row.timestamp_ns))
        .collect();
    assert_eq!(
        rows,
        [
            (vec![100, 1], 0),
            (vec![100, 1], 0),
            (vec![100, 0], 5_000),
            (vec![100, 0], 0),
        ]
    );

    // A stack resolves through the profile's own tables: stack, location,
    // function, name.
    let key = profile.samples().next().unwrap().key;
    let stored = profile.stacks().resolve(key.stack).unwrap();
    assert_eq!(stored, &[leaf, inliner, root][..]);
    let location = profile.locations().resolve(stored[1]).unwrap();
    assert_eq!(location.address, 0x1234);
    assert_eq!(location.line, 10);
    let function = profile.functions().resolve(location.function).unwrap();
    assert_eq!(profile.strings().resolve(function.name), Some("work"));
    let mapping = profile.mappings().resolve(location.mapping).unwrap();
    assert_eq!(profile.strings().resolve(mapping.filename), Some("python"));

    // A value for a sample type the profile doesn't have is rejected, and so
    // is a stack index the table never handed out; neither adds a row.
    let bad = [SampleValue {
        sample_type: SampleTypeIndex::from_index(2),
        value: 1,
    }];
    assert_eq!(
        profile.add_sample(sample(stack, &bad, 0)),
        Err(Error::InvalidInput)
    );
    assert_eq!(
        profile.add_sample(sample(StackIndex::from_index(99), &both, 0)),
        Err(Error::NotFound)
    );
    assert_eq!(profile.samples().len(), 4);

    let link = Link::from_parts(1, 2, 3);
    profile
        .add_sample(Sample {
            link,
            ..sample(stack, &both, 0)
        })
        .unwrap();
    assert_eq!(profile.link_at(1), link);
    let link_capacity = profile.log.links.capacity();

    // Reset keeps the supplied tables and only the empty link.
    profile.reset(2_000).unwrap();
    assert_eq!(profile.samples().count(), 0);
    assert_eq!(profile.start_ns(), 2_000);
    assert_eq!(profile.log.links.capacity(), link_capacity);
    assert_eq!(profile.log.links.get_index(0), Some(&Link::default()));
    assert_eq!(profile.log.links.len(), 1);
    profile.add_sample(sample(stack, &both, 0)).unwrap();
    assert_eq!(profile.samples().next().unwrap().key.link, 0);
}

#[cfg_attr(
    miri,
    ignore = "safe profile logic; dyn_profile_with_local_tables covers the tables it reaches"
)]
#[test]
fn dyn_profile_with_shared_tables() {
    let t = Tables::new();
    exercise(
        &t.strings,
        &t.functions,
        &t.mappings,
        &t.locations,
        &t.stacks,
    );
}

#[test]
fn dyn_profile_with_local_tables() {
    // The same profile type, with non-locking tables for the strings and the
    // stacks chosen at runtime instead of the shared ones.
    let t = Tables::new();
    let strings = LocalStringTable::new().unwrap();
    let stacks = LocalStackTable::new().unwrap();
    exercise(&strings, &t.functions, &t.mappings, &t.locations, &stacks);
}

#[cfg_attr(
    miri,
    ignore = "safe profile logic; dyn_profile_with_local_tables covers the tables it reaches"
)]
#[test]
fn boxed_dyn_tables_work_too() {
    let strings: Box<dyn Intern<str>> = Box::new(LocalStringTable::new().unwrap());
    let index = strings.intern("boxed").unwrap();
    assert_eq!(strings.resolve(index), Some("boxed"));
    assert_eq!(<str as Record>::ZERO, strings.resolve(Index::ZERO).unwrap());
    let stacks: Box<dyn Intern<[LocationIndex]>> = Box::new(LocalStackTable::new().unwrap());
    let stack = [LocationIndex::from_index(1)];
    let index = stacks.intern(&stack).unwrap();
    assert_eq!(stacks.resolve(index), Some(&stack[..]));
}

/// A runtime interns a stack once and keeps its index, and its stack table
/// outlives a profile: a second profile reuses both.
#[cfg_attr(
    miri,
    ignore = "safe profile logic; dyn_profile_with_local_tables covers the tables it reaches"
)]
#[test]
fn a_stack_table_outlives_profiles_and_its_indices_are_reused() {
    let t = Tables::new();
    let sample_type = SampleType {
        name: t.strings.intern("alloc-space").unwrap(),
        unit: t.strings.intern("bytes").unwrap(),
    };
    let stack = t
        .stacks
        .intern(&[LocationIndex::from_index(1), LocationIndex::from_index(2)])
        .unwrap();
    let make = || -> DynProfile<'_> {
        Profile::try_new(
            &t.strings as &dyn Resolve<str>,
            &t.functions as &dyn Resolve<Function>,
            &t.mappings as &dyn Resolve<Mapping>,
            &t.locations as &dyn Resolve<Location>,
            &t.stacks as &dyn Resolve<[LocationIndex]>,
            &[sample_type],
            0,
        )
        .unwrap()
    };
    for _ in 0..2 {
        let mut profile = make();
        let value = [SampleValue {
            sample_type: profile.sample_type_index(0).unwrap(),
            value: 64,
        }];
        let sample = Sample {
            stack,
            values: &value,
            labels: &[],
            link: Link::default(),
            local_root_span_id: 0,
            timestamp_ns: 0,
        };
        profile.add_sample(sample).unwrap();
        profile.add_sample(sample).unwrap();
        let rows: Vec<_> = profile
            .samples()
            .map(|row| (row.key.stack, row.values.to_vec()))
            .collect();
        assert_eq!(rows, [(stack, vec![64]), (stack, vec![64])]);
    }
}

/// Label string values are passed as strings: equal values are stored once
/// whatever buffer they came from, read back as strings, and are gone after a
/// reset.
#[cfg_attr(
    miri,
    ignore = "safe profile logic; dyn_profile_with_local_tables covers the tables it reaches"
)]
#[test]
fn label_strings_are_kept_by_the_profile() {
    let t = Tables::new();
    let sample_type = SampleType {
        name: t.strings.intern("wall-time").unwrap(),
        unit: t.strings.intern("nanoseconds").unwrap(),
    };
    let key = t.strings.intern("thread name").unwrap();
    let strings_before = t.strings.len();
    let mut profile: DynProfile<'_> = Profile::try_new(
        &t.strings as &dyn Resolve<str>,
        &t.functions as &dyn Resolve<Function>,
        &t.mappings as &dyn Resolve<Mapping>,
        &t.locations as &dyn Resolve<Location>,
        &t.stacks as &dyn Resolve<[LocationIndex]>,
        &[sample_type],
        0,
    )
    .unwrap();
    let value = [SampleValue {
        sample_type: profile.sample_type_index(0).unwrap(),
        value: 1,
    }];
    let add = |profile: &mut DynProfile<'_>, name: &str| {
        let labels = [
            Label {
                key,
                value: LabelValue::Str(name),
            },
            Label {
                key,
                value: LabelValue::Num {
                    value: 7,
                    unit: StringIndex::ZERO,
                },
            },
        ];
        profile
            .add_sample(Sample {
                stack: StackIndex::ZERO,
                values: &value,
                labels: &labels,
                link: Link::default(),
                local_root_span_id: 0,
                timestamp_ns: 0,
            })
            .unwrap();
    };
    let first = rust_alloc::string::String::from("worker-1");
    let second = rust_alloc::string::String::from("worker-1");
    add(&mut profile, &first);
    add(&mut profile, &second);
    add(&mut profile, "worker-2");

    let rows: Vec<_> = profile
        .samples()
        .map(|row| (row.labels.collect::<Vec<_>>(), row.values[0]))
        .collect();
    let thread = |name| {
        [
            Label {
                key,
                value: LabelValue::Str(name),
            },
            Label {
                key,
                value: LabelValue::Num {
                    value: 7,
                    unit: StringIndex::ZERO,
                },
            },
        ]
        .to_vec()
    };
    assert_eq!(
        rows,
        [
            (thread("worker-1"), 1),
            (thread("worker-1"), 1),
            (thread("worker-2"), 1)
        ]
    );
    // The two `worker-1` rows share their label entries: three pairs in all.
    assert_eq!(profile.log.labels.len(), 3);
    // The string table never saw the values.
    assert_eq!(t.strings.len(), strings_before);

    profile.reset(1).unwrap();
    assert_eq!(profile.samples().count(), 0);
    assert_eq!(profile.log.labels.len(), 0, "reset drops the label table");
}

/// Labels are interned one (key, value) pair at a time: a high-cardinality
/// value adds one entry, not a copy of its sample's other labels. Order is part
/// of a sample's identity, and timed samples keep their labels.
#[cfg_attr(
    miri,
    ignore = "safe profile logic; dyn_profile_with_local_tables covers the tables it reaches"
)]
#[test]
fn labels_are_interned_as_pairs() {
    let t = Tables::new();
    let sample_type = SampleType {
        name: t.strings.intern("wall-time").unwrap(),
        unit: t.strings.intern("nanoseconds").unwrap(),
    };
    let thread = t.strings.intern("thread name").unwrap();
    let task = t.strings.intern("task").unwrap();
    let mut profile: DynProfile<'_> = Profile::try_new(
        &t.strings as &dyn Resolve<str>,
        &t.functions as &dyn Resolve<Function>,
        &t.mappings as &dyn Resolve<Mapping>,
        &t.locations as &dyn Resolve<Location>,
        &t.stacks as &dyn Resolve<[LocationIndex]>,
        &[sample_type],
        0,
    )
    .unwrap();
    let value = [SampleValue {
        sample_type: profile.sample_type_index(0).unwrap(),
        value: 1,
    }];
    let label = |key, s| Label {
        key,
        value: LabelValue::Str(s),
    };
    let mut add = |labels: &[Label<'_>], timestamp_ns| {
        profile
            .add_sample(Sample {
                stack: StackIndex::ZERO,
                values: &value,
                labels,
                link: Link::default(),
                local_root_span_id: 0,
                timestamp_ns,
            })
            .unwrap();
    };
    // 100 distinct tasks on one thread: 101 distinct pairs, not 100 copies of
    // the thread label.
    let names: Vec<_> = (0..100).map(|i| rust_alloc::format!("task-{i}")).collect();
    for name in &names {
        add(&[label(thread, "main"), label(task, name)], 0);
    }
    // The other order is a different sample, but reuses both pairs.
    add(&[label(task, "task-0"), label(thread, "main")], 0);
    // A timed sample keeps its labels.
    add(&[label(thread, "worker")], 9);

    assert_eq!(profile.log.labels.len(), 102);
    let rows: Vec<_> = profile.samples().collect();
    assert_eq!(rows.len(), 102);
    assert_eq!(
        rows[0].labels.clone().collect::<Vec<_>>(),
        [label(thread, "main"), label(task, "task-0")]
    );
    assert_eq!(
        rows[100].labels.clone().collect::<Vec<_>>(),
        [label(task, "task-0"), label(thread, "main")]
    );
    let timed = &rows[101];
    assert_eq!(timed.timestamp_ns, 9);
    assert_eq!(
        timed.labels.clone().collect::<Vec<_>>(),
        [label(thread, "worker")]
    );
}

/// Labels converted as they are added behave as labels passed in a slice, and
/// a conversion error leaves the log unchanged.
#[cfg_attr(
    miri,
    ignore = "safe profile logic; dyn_profile_with_local_tables covers the tables it reaches"
)]
#[test]
fn labels_can_be_converted_as_they_are_added() {
    let t = Tables::new();
    let sample_type = SampleType {
        name: t.strings.intern("wall-time").unwrap(),
        unit: t.strings.intern("nanoseconds").unwrap(),
    };
    let thread = t.strings.intern("thread name").unwrap();
    let mut profile: DynProfile<'_> = Profile::try_new(
        &t.strings as &dyn Resolve<str>,
        &t.functions as &dyn Resolve<Function>,
        &t.mappings as &dyn Resolve<Mapping>,
        &t.locations as &dyn Resolve<Location>,
        &t.stacks as &dyn Resolve<[LocationIndex]>,
        &[sample_type],
        0,
    )
    .unwrap();
    let value = [SampleValue {
        sample_type: profile.sample_type_index(0).unwrap(),
        value: 1,
    }];
    let sample = |labels| Sample {
        stack: StackIndex::ZERO,
        values: &value,
        labels,
        link: Link::default(),
        local_root_span_id: 0,
        timestamp_ns: 0,
    };
    // Raw labels, as a C caller holds them: a key and a string.
    let raw = [(thread, "main"), (thread, "worker")];
    let convert = |&(key, s): &(StringIndex, &'static str)| {
        Ok(Label {
            key,
            value: LabelValue::Str(s),
        })
    };
    profile
        .add_sample_with_labels(sample(&[]), raw.iter().map(convert))
        .unwrap();
    let expected = raw.map(|r| convert(&r).unwrap());
    profile.add_sample(sample(&expected)).unwrap();
    let rows: Vec<_> = profile.samples().collect();
    assert_eq!(rows.len(), 2);
    for row in &rows {
        assert_eq!(row.labels.clone().collect::<Vec<_>>(), expected);
    }

    // A label that cannot be converted fails the sample, after one that could.
    let failing = [Ok(expected[0]), Err(Error::InvalidInput)];
    assert_eq!(
        profile.add_sample_with_labels(sample(&[]), failing),
        Err(Error::InvalidInput)
    );
    // Labels come from one place only.
    assert_eq!(
        profile.add_sample_with_labels(sample(&expected), raw.iter().map(convert)),
        Err(Error::InvalidInput)
    );
    assert_eq!(profile.samples().len(), 2);
    assert_eq!(
        profile.log.row_labels.len(),
        4,
        "the failed samples left no labels"
    );
}

/// Endpoints and endpoint hit counts live in the profile (not the string
/// table), saturate on overflow, and are cleared by reset.
#[cfg_attr(
    miri,
    ignore = "safe profile logic; dyn_profile_with_local_tables covers the tables it reaches"
)]
#[test]
fn endpoints_and_counts_are_kept_until_reset() {
    let t = Tables::new();
    let sample_type = SampleType {
        name: t.strings.intern("wall-time").unwrap(),
        unit: t.strings.intern("nanoseconds").unwrap(),
    };
    let strings_before = t.strings.len();
    let mut profile: DynProfile<'_> = Profile::try_new(
        &t.strings as &dyn Resolve<str>,
        &t.functions as &dyn Resolve<Function>,
        &t.mappings as &dyn Resolve<Mapping>,
        &t.locations as &dyn Resolve<Location>,
        &t.stacks as &dyn Resolve<[LocationIndex]>,
        &[sample_type],
        0,
    )
    .unwrap();

    // Span id 0 means "no span": rejected without allocating.
    // (Falls Option B / No-Op gewählt wird: `Ok(())` statt `Err(Error::InvalidInput)`.)
    assert_eq!(
        profile.set_endpoint(0, "GET /ignored"),
        Err(Error::InvalidInput)
    );
    assert_eq!(profile.endpoint(0), None);
    assert!(profile.log.own_strings.is_empty());

    // Span endpoints can be set and overwritten; unknown ids return None.
    profile.set_endpoint(42, "GET /old").unwrap();
    profile.set_endpoint(42, "GET /users").unwrap();
    assert_eq!(profile.endpoint(42), Some("GET /users"));
    assert_eq!(profile.endpoint(99), None);

    // Hit counts sum in insertion order, share `own_strings` with endpoints,
    // and saturate instead of wrapping.
    profile.add_endpoint_count("GET /users", 2).unwrap();
    profile.add_endpoint_count("GET /users", 3).unwrap();
    profile
        .add_endpoint_count("POST /checkout", i64::MAX - 1)
        .unwrap();
    profile.add_endpoint_count("POST /checkout", 10).unwrap();

    let counts: Vec<_> = profile.endpoint_counts().collect();
    assert_eq!(
        counts,
        [("GET /users", 5), ("POST /checkout", i64::MAX)]
    );
    // "GET /old", "GET /users", "POST /checkout" -> 3 strings in profile, 0 in shared table.
    assert_eq!(profile.log.own_strings.len(), 3);
    assert_eq!(t.strings.len(), strings_before);

    // Reset clears both maps and profile-owned strings.
    profile.reset(1_000).unwrap();
    assert_eq!(profile.endpoint(42), None);
    assert_eq!(profile.endpoint_counts().count(), 0);
    assert!(profile.log.own_strings.is_empty());
}
