// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The mapping, location and stack records, in the thread-only table (which
//! runs everywhere) and, on Unix, the fork-safe one.

use super::*;
use rust_alloc::vec::Vec;

extern crate std;

fn config(arena_bytes: usize) -> Config {
    Config {
        regions: 2,
        arena_bytes,
    }
}

fn location(mapping: u32, address: u64, function: u32, line: u32) -> Location {
    Location {
        mapping: MappingIndex::new(mapping),
        address,
        function: FunctionIndex::new(function),
        line,
        column: 0,
    }
}

#[test]
fn index_zero_is_the_empty_value_of_each_record() {
    let mappings = ThreadMappingTable::new(config(0)).unwrap();
    assert_eq!(
        mappings.resolve(MappingIndex::ZERO),
        Some(Mapping::default())
    );
    assert_eq!(mappings.intern(Mapping::default()), Ok(MappingIndex::ZERO));

    let locations = ThreadLocationTable::new(config(0)).unwrap();
    let empty = Location::default();
    assert_eq!(locations.resolve(LocationIndex::ZERO), Some(empty));
    assert_eq!(locations.intern(empty), Ok(LocationIndex::ZERO));

    let stacks = ThreadStackTable::new(config(1 << 16)).unwrap();
    assert_eq!(stacks.resolve(StackIndex::ZERO), Some(&[][..]));
    assert_eq!(stacks.intern(&[]), Ok(StackIndex::ZERO));
}

#[test]
fn mappings_intern_inline_records() {
    let table = ThreadMappingTable::new(config(0)).unwrap();
    let libc = Mapping {
        memory_start: 0x7000_0000,
        memory_limit: 0x7010_0000,
        file_offset: 0x1000,
        filename: StringIndex::new(4),
        build_id: StringIndex::new(5),
    };
    let index = table.intern(libc).unwrap();
    assert_eq!(index.index(), 1);
    assert_eq!(table.intern(libc), Ok(index));
    assert_eq!(table.resolve(index), Some(libc));
    let moved = Mapping {
        memory_start: 0x8000_0000,
        ..libc
    };
    assert_eq!(table.intern(moved).map(Index::index), Ok(2));
}

#[test]
fn locations_intern_inline_records() {
    let table = ThreadLocationTable::new(config(0)).unwrap();
    let key = location(2, 0xdead_beef_cafe, 3, 10);
    let index = table.intern(key).unwrap();
    assert_eq!(index.index(), 1);
    assert_eq!(table.intern(key), Ok(index));
    assert_eq!(table.resolve(index), Some(key));

    // Any field that differs is a different location.
    let keys = [
        Location { address: 1, ..key },
        Location {
            mapping: MappingIndex::new(3),
            ..key
        },
        Location {
            function: FunctionIndex::new(4),
            ..key
        },
        Location { line: 11, ..key },
        Location { column: 5, ..key },
    ];
    let mut seen = Vec::from([index]);
    for key in keys {
        let got = table.intern(key).unwrap();
        assert!(!seen.contains(&got), "{key:?}");
        assert_eq!(table.resolve(got), Some(key));
        seen.push(got);
    }
}

#[test]
fn stacks_are_ordered_lists_of_locations() {
    let table = ThreadStackTable::new(config(1 << 16)).unwrap();
    let ids = |v: &[u32]| v.iter().map(|&i| LocationIndex::new(i)).collect::<Vec<_>>();
    let ab = ids(&[1, 2]);
    let ba = ids(&[2, 1]);
    let a = table.intern(&ab).unwrap();
    let b = table.intern(&ba).unwrap();
    assert_eq!((a.index(), b.index()), (1, 2));
    assert_eq!(table.intern(&ab), Ok(a));
    assert_eq!(table.resolve(a), Some(&ab[..]));
    assert_eq!(table.resolve(b), Some(&ba[..]));
    assert_eq!(table.resolve(StackIndex::new(3)), None);

    // A deep stack, such as a recursive program's.
    let deep: Vec<LocationIndex> = (0..5_000).map(LocationIndex::new).collect();
    let index = table.intern(&deep).unwrap();
    assert_eq!(table.resolve(index), Some(&deep[..]));
    assert_eq!(table.intern(&deep), Ok(index));
}

#[test]
fn a_full_arena_leaves_the_table_unchanged() {
    let table = ThreadStackTable::new(config(64)).unwrap();
    let big: Vec<LocationIndex> = (0..64).map(LocationIndex::new).collect();
    let before = table.len();
    assert_eq!(table.intern(&big), Err(Error::Full));
    assert_eq!(table.len(), before);
    // What fits still goes in.
    let small = [LocationIndex::new(1)];
    assert!(table.intern(&small).is_ok());
}

#[test]
fn records_survive_recovery() {
    let table = ThreadStackTable::new(config(1 << 12)).unwrap();
    let first = table.intern(&[LocationIndex::new(1)]).unwrap();
    let second = table
        .intern(&[LocationIndex::new(2), LocationIndex::new(3)])
        .unwrap();
    table.local().header().dirty.0.store(1, Ordering::Release);
    // The next writer recovers: it rebuilds the buckets and the arena cursor.
    assert_eq!(table.intern(&[LocationIndex::new(1)]), Ok(first));
    let third = table.intern(&[LocationIndex::new(9)]).unwrap();
    assert_eq!(third.index(), second.index() + 1);
    assert_eq!(
        table.resolve(second),
        Some(&[LocationIndex::new(2), LocationIndex::new(3)][..])
    );
    assert_eq!(table.resolve(third), Some(&[LocationIndex::new(9)][..]));
}

#[cfg(all(unix, not(miri)))]
#[test]
fn the_fork_safe_table_stores_the_same_records() {
    let dir =
        rust_alloc::ffi::CString::new(std::env::temp_dir().into_os_string().as_encoded_bytes())
            .unwrap();
    let stacks = MapSharedStackTable::new(config(1 << 16), &dir).unwrap();
    let stack = [LocationIndex::new(4), LocationIndex::new(5)];
    let index = stacks.intern(&stack).unwrap();
    assert_eq!(stacks.resolve(index), Some(&stack[..]));
    let locations = MapSharedLocationTable::new(config(0), &dir).unwrap();
    let key = location(1, 7, 1, 2);
    let location = locations.intern(key).unwrap();
    assert_eq!(locations.resolve(location), Some(key));
}
