// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The C API, called as C would: through the exported functions, with raw
//! pointers, for every kind of string table.

use crate::function_table::*;
use crate::location_table::*;
use crate::mapping_table::*;
use crate::profile::*;
use crate::stack_table::*;
use crate::status::ddog_prof_Status as Status;
use crate::string_table::*;
use crate::types::*;
#[cfg(unix)]
use alloc::ffi::CString;
use alloc::vec;
use alloc::vec::Vec;
use core::ptr::{null, null_mut};
use libdd_profiling_ng::link::Link;

#[derive(Clone, Copy, Debug)]
enum Kind {
    #[cfg(unix)]
    Forkable,
    Threaded,
    Local,
}

#[cfg(unix)]
const KINDS: [Kind; 3] = [Kind::Forkable, Kind::Threaded, Kind::Local];
#[cfg(not(unix))]
const KINDS: [Kind; 2] = [Kind::Threaded, Kind::Local];

fn is_local(kind: Kind) -> bool {
    matches!(kind, Kind::Local)
}

/// A pointer that may cross threads: the tests uphold each kind's contract.
struct Send_<T>(*const T);
// SAFETY: the tests only share handles of kinds that are thread safe.
unsafe impl<T> Send for Send_<T> {}

#[cfg(unix)]
fn lock_dir() -> CString {
    CString::new(std::env::temp_dir().into_os_string().as_encoded_bytes()).unwrap()
}

fn make(kind: Kind) -> *mut ddog_prof_StringTable {
    let mut out = null_mut();
    // SAFETY: `out` is writable, and any directory is NUL-terminated.
    let status = unsafe {
        match kind {
            #[cfg(unix)]
            Kind::Forkable => {
                let dir = lock_dir();
                ddog_prof_StringTable_new_forkable(2, 1 << 20, dir.as_ptr(), &raw mut out)
            }
            Kind::Threaded => ddog_prof_StringTable_new_threaded(2, 1 << 20, &raw mut out),
            Kind::Local => ddog_prof_StringTable_new_local(&raw mut out),
        }
    };
    assert_eq!(status, Status::Ok, "{kind:?}");
    out
}

fn make_functions(kind: Kind) -> *mut ddog_prof_FunctionTable {
    let mut out = null_mut();
    // SAFETY: `out` is writable (and the directory is NUL-terminated).
    let status = unsafe {
        match kind {
            #[cfg(unix)]
            Kind::Forkable => {
                let dir = lock_dir();
                ddog_prof_FunctionTable_new_forkable(2, dir.as_ptr(), &raw mut out)
            }
            Kind::Threaded => ddog_prof_FunctionTable_new_threaded(2, &raw mut out),
            Kind::Local => ddog_prof_FunctionTable_new_local(&raw mut out),
        }
    };
    assert_eq!(status, Status::Ok, "{kind:?}");
    out
}

fn make_mappings(kind: Kind) -> *mut ddog_prof_MappingTable {
    let mut out = null_mut();
    // SAFETY: `out` is writable (and the directory is NUL-terminated).
    let status = unsafe {
        match kind {
            #[cfg(unix)]
            Kind::Forkable => {
                let dir = lock_dir();
                ddog_prof_MappingTable_new_forkable(2, dir.as_ptr(), &raw mut out)
            }
            Kind::Threaded => ddog_prof_MappingTable_new_threaded(2, &raw mut out),
            Kind::Local => ddog_prof_MappingTable_new_local(&raw mut out),
        }
    };
    assert_eq!(status, Status::Ok, "{kind:?}");
    out
}

fn make_locations(kind: Kind) -> *mut ddog_prof_LocationTable {
    let mut out = null_mut();
    // SAFETY: `out` is writable (and the directory is NUL-terminated).
    let status = unsafe {
        match kind {
            #[cfg(unix)]
            Kind::Forkable => {
                let dir = lock_dir();
                ddog_prof_LocationTable_new_forkable(2, dir.as_ptr(), &raw mut out)
            }
            Kind::Threaded => ddog_prof_LocationTable_new_threaded(2, &raw mut out),
            Kind::Local => ddog_prof_LocationTable_new_local(&raw mut out),
        }
    };
    assert_eq!(status, Status::Ok, "{kind:?}");
    out
}

fn make_stacks(kind: Kind) -> *mut ddog_prof_StackTable {
    let mut out = null_mut();
    // SAFETY: `out` is writable (and the directory is NUL-terminated).
    let status = unsafe {
        match kind {
            #[cfg(unix)]
            Kind::Forkable => {
                let dir = lock_dir();
                ddog_prof_StackTable_new_forkable(2, 1 << 20, dir.as_ptr(), &raw mut out)
            }
            Kind::Threaded => ddog_prof_StackTable_new_threaded(2, 1 << 20, &raw mut out),
            Kind::Local => ddog_prof_StackTable_new_local(&raw mut out),
        }
    };
    assert_eq!(status, Status::Ok, "{kind:?}");
    out
}

/// Interns a location, returning the status and what `*out` holds after.
fn try_intern_location(
    locations: *const ddog_prof_LocationTable,
    functions: *const ddog_prof_FunctionTable,
    mappings: *const ddog_prof_MappingTable,
    mapping: ddog_prof_MappingIndex,
    address: u64,
    line: ddog_prof_Line,
) -> (Status, ddog_prof_LocationIndex) {
    let location = ddog_prof_Location {
        mapping,
        address,
        function: line.function,
        line: line.line,
        column: 0,
    };
    let mut index = ddog_prof_LocationIndex(u32::MAX);
    // SAFETY: live handles, a valid location, and a writable out-parameter.
    let status = unsafe {
        ddog_prof_LocationTable_intern(
            locations,
            functions,
            mappings,
            &raw const location,
            &raw mut index,
        )
    };
    (status, index)
}

fn intern_location(
    locations: *const ddog_prof_LocationTable,
    functions: *const ddog_prof_FunctionTable,
    mappings: *const ddog_prof_MappingTable,
    mapping: ddog_prof_MappingIndex,
    address: u64,
    line: ddog_prof_Line,
) -> ddog_prof_LocationIndex {
    let (status, index) =
        try_intern_location(locations, functions, mappings, mapping, address, line);
    assert_eq!(status, Status::Ok);
    index
}

fn try_intern_stack(
    stacks: *const ddog_prof_StackTable,
    locations: *const ddog_prof_LocationTable,
    indices: &[ddog_prof_LocationIndex],
) -> Result<ddog_prof_StackIndex, Status> {
    let mut index = ddog_prof_StackIndex(u32::MAX);
    // SAFETY: live handles, a valid slice, and a writable out-parameter.
    let status = unsafe {
        ddog_prof_StackTable_intern(
            stacks,
            locations,
            indices.as_ptr(),
            indices.len(),
            &raw mut index,
        )
    };
    if status == Status::Ok {
        Ok(index)
    } else {
        Err(status)
    }
}

fn intern_stack(
    stacks: *const ddog_prof_StackTable,
    locations: *const ddog_prof_LocationTable,
    indices: &[ddog_prof_LocationIndex],
) -> ddog_prof_StackIndex {
    try_intern_stack(stacks, locations, indices).unwrap()
}

fn intern(table: *const ddog_prof_StringTable, s: &str) -> ddog_prof_StringIndex {
    let mut index = ddog_prof_StringIndex(u32::MAX);
    loop {
        // SAFETY: a live handle and a valid string; `index` is writable.
        match unsafe { ddog_prof_StringTable_intern(table, s.as_ptr(), s.len(), &raw mut index) } {
            // Busy is a retryable status, not an error.
            Status::Busy => std::thread::yield_now(),
            status => {
                assert_eq!(status, Status::Ok);
                return index;
            }
        }
    }
}

fn resolve(
    table: *const ddog_prof_StringTable,
    index: ddog_prof_StringIndex,
) -> Option<&'static str> {
    let (mut ptr, mut len) = (null(), 0);
    // SAFETY: a live handle; the out-parameters are writable.
    let status = unsafe { ddog_prof_StringTable_resolve(table, index, &raw mut ptr, &raw mut len) };
    if status != Status::Ok {
        assert_eq!(status, Status::NotFound);
        return None;
    }
    // SAFETY: the bytes are valid UTF-8 and outlive the table's handles in these tests.
    Some(unsafe { core::str::from_utf8(core::slice::from_raw_parts(ptr, len)).unwrap() })
}

#[test]
fn every_kind_of_table_behaves_the_same() {
    for kind in KINDS {
        let table = make(kind);
        let mut index = ddog_prof_StringIndex(0);

        // Argument checking changes nothing and cannot crash.
        // SAFETY: each call passes deliberately bad pointers, which the API rejects.
        unsafe {
            let bad = Status::InvalidInput;
            assert_eq!(
                ddog_prof_StringTable_intern(null(), b"x".as_ptr(), 1, &raw mut index),
                bad
            );
            assert_eq!(
                ddog_prof_StringTable_intern(table, null(), 3, &raw mut index),
                bad
            );
            assert_eq!(
                ddog_prof_StringTable_intern(table, [0xff, 0xfe].as_ptr(), 2, &raw mut index),
                bad
            );
            assert_eq!(
                ddog_prof_StringTable_intern(table, b"x".as_ptr(), 1, null_mut()),
                bad
            );
            let mut none = core::ptr::dangling_mut::<ddog_prof_StringTable>();
            assert_eq!(ddog_prof_StringTable_clone(null(), &raw mut none), bad);
            assert!(none.is_null());
            ddog_prof_StringTable_drop(null_mut());
        }

        // Index 0 is the empty string, interning dedups, and resolve round-trips.
        assert_eq!(intern(table, ""), ddog_prof_StringIndex(0));
        let wall = intern(table, "wall-time");
        assert_ne!(wall, intern(table, "nanoseconds"));
        assert_eq!(wall, intern(table, "wall-time"));
        let held = resolve(table, wall).unwrap();
        assert_eq!(held, "wall-time");
        assert_eq!(resolve(table, ddog_prof_StringIndex(123_456)), None);
        // A resolved string stays valid while the table grows.
        for i in 0..2000 {
            intern(table, &std::format!("grow-{i}"));
        }
        assert_eq!(held, "wall-time");

        // Shared kinds clone, and threads agree through their own handles; a
        // local table has no refcount, so cloning fails.
        let mut clone = core::ptr::dangling_mut::<ddog_prof_StringTable>();
        // SAFETY: a live handle; `clone` is writable.
        let status = unsafe { ddog_prof_StringTable_clone(table, &raw mut clone) };
        if is_local(kind) {
            assert_eq!(status, Status::Unsupported);
            assert!(clone.is_null());
        } else {
            assert_eq!(status, Status::Ok);
            assert_eq!(intern(clone, "wall-time"), wall);
            let results: Vec<Vec<u32>> = std::thread::scope(|scope| {
                #[allow(
                    clippy::needless_collect,
                    reason = "every thread must start before any is joined"
                )]
                let jobs: Vec<_> = (0..2)
                    .map(|_| {
                        let mut handle = null_mut();
                        // SAFETY: a live handle; `handle` is writable.
                        assert_eq!(
                            unsafe { ddog_prof_StringTable_clone(table, &raw mut handle) },
                            Status::Ok
                        );
                        let handle = Send_(handle.cast_const());
                        scope.spawn(move || {
                            let handle = handle;
                            let indices = (0..64)
                                .map(|i| intern(handle.0, &std::format!("shared-{i}")).0)
                                .collect();
                            // SAFETY: the clone was made for this thread and is dropped once.
                            unsafe { ddog_prof_StringTable_drop(handle.0.cast_mut()) };
                            indices
                        })
                    })
                    .collect();
                jobs.into_iter().map(|j| j.join().unwrap()).collect()
            });
            assert_eq!(results[0], results[1]);
            // SAFETY: `clone` is a live handle, dropped once.
            unsafe { ddog_prof_StringTable_drop(clone) };
        }
        // SAFETY: `table` is a live handle, dropped once.
        unsafe { ddog_prof_StringTable_drop(table) };
    }
}

#[test]
fn constructors_check_their_arguments() {
    let mut table = core::ptr::dangling_mut::<ddog_prof_StringTable>();
    // SAFETY: the pointers are valid or deliberately null.
    unsafe {
        let bad = Status::InvalidInput;
        assert_eq!(
            ddog_prof_StringTable_new_threaded(2, 1 << 20, null_mut()),
            bad
        );
        assert_eq!(
            ddog_prof_StringTable_new_threaded(0, 1 << 20, &raw mut table),
            bad
        );
        assert!(table.is_null());
        assert_eq!(
            ddog_prof_StringTable_new_threaded(2, 0, &raw mut table),
            bad
        );
        #[cfg(unix)]
        assert_eq!(
            ddog_prof_StringTable_new_forkable(2, 1 << 20, null(), &raw mut table),
            bad
        );
    }
}

/// A lock directory the process cannot write to is `PermissionDenied`. (Root
/// can write anywhere, so the check is skipped.)
#[cfg(all(unix, not(miri)))]
#[test]
fn an_unwritable_lock_directory_is_permission_denied() {
    use std::os::unix::fs::PermissionsExt;

    // SAFETY: geteuid has no arguments and cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let dir = std::env::temp_dir().join(std::format!("ddprof-ffi-readonly-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let path = CString::new(dir.as_os_str().as_encoded_bytes()).unwrap();
    let mut table = null_mut();
    // SAFETY: `path` is NUL-terminated and `table` is writable.
    let status =
        unsafe { ddog_prof_StringTable_new_forkable(2, 1 << 20, path.as_ptr(), &raw mut table) };
    assert_eq!(status, Status::PermissionDenied);
    assert!(table.is_null());
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::remove_dir(&dir).unwrap();
}

/// A forked child gets a view of a forkable table and a copy of a threaded one.
#[cfg(all(unix, not(miri)))]
#[test]
fn fork_shares_a_forkable_table_and_copies_a_threaded_one() {
    for kind in [Kind::Forkable, Kind::Threaded] {
        let table = make(kind);
        intern(table, "before-fork");
        let forkable = matches!(kind, Kind::Forkable);
        // SAFETY: a live handle; prepared once and finished in the parent and the child.
        unsafe {
            if forkable {
                assert_eq!(ddog_prof_StringTable_prepare_fork(table), Status::Ok);
            }
            let pid = libc::fork();
            assert!(pid >= 0);
            if forkable {
                if pid == 0 {
                    ddog_prof_StringTable_after_fork_child(table);
                } else {
                    assert_eq!(ddog_prof_StringTable_after_fork_parent(table), Status::Ok);
                }
            }
            if pid == 0 {
                // The child only interns and exits; it does not allocate.
                let (mut a, mut b) = (ddog_prof_StringIndex(0), ddog_prof_StringIndex(0));
                let ok = ddog_prof_StringTable_intern(table, b"child-a".as_ptr(), 7, &raw mut a)
                    == Status::Ok
                    && ddog_prof_StringTable_intern(table, b"child-b".as_ptr(), 7, &raw mut b)
                        == Status::Ok
                    && b.0 < 250;
                libc::_exit(if ok {
                    i32::try_from(b.0).unwrap_or(255)
                } else {
                    255
                });
            }
            let mut status = 0;
            assert_eq!(libc::waitpid(pid, &raw mut status, 0), pid);
            assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) != 255);
            let child_b = u32::try_from(libc::WEXITSTATUS(status)).unwrap();
            let parent_x = intern(table, "parent-x").0;
            if forkable {
                assert_eq!(parent_x, child_b + 1, "the child's inserts are visible");
                assert_eq!(
                    intern(table, "child-b").0,
                    child_b,
                    "and dedup across processes"
                );
            } else {
                assert_eq!(parent_x, child_b - 1, "the child worked on a copy");
            }
            ddog_prof_StringTable_drop(table);
        }
    }
}

fn resolve_stack(
    stacks: *const ddog_prof_StackTable,
    index: ddog_prof_StackIndex,
) -> Option<Vec<u32>> {
    let (mut ptr, mut len) = (null(), 0);
    // SAFETY: a live handle; the out-parameters are writable.
    let status = unsafe { ddog_prof_StackTable_resolve(stacks, index, &raw mut ptr, &raw mut len) };
    if status != Status::Ok {
        assert_eq!(status, Status::NotFound);
        return None;
    }
    // SAFETY: `len` indices at `ptr`, valid until the table is dropped.
    let locations = unsafe { core::slice::from_raw_parts(ptr, len) };
    Some(locations.iter().map(|l| l.0).collect())
}

#[allow(clippy::too_many_lines, reason = "one scenario per table, in order")]
#[test]
fn stack_location_and_mapping_tables_behave_the_same_in_every_kind() {
    let none = ddog_prof_MappingIndex(0);
    for kind in KINDS {
        // Mappings: index 0 is the empty mapping.
        let mappings = make_mappings(kind);
        let mut index = ddog_prof_MappingIndex(u32::MAX);
        let mut mapping = ddog_prof_Mapping {
            memory_start: 0,
            memory_limit: 0,
            file_offset: 0,
            filename: ddog_prof_StringIndex(0),
            build_id: ddog_prof_StringIndex(0),
        };
        // SAFETY: live handles, valid structs, writable out-parameters.
        unsafe {
            assert_eq!(
                ddog_prof_MappingTable_intern(mappings, &raw const mapping, &raw mut index),
                Status::Ok
            );
            assert_eq!(index, none, "{kind:?}: the empty mapping is index 0");
            mapping.memory_start = 0x1000;
            mapping.memory_limit = 0x2000;
            assert_eq!(
                ddog_prof_MappingTable_intern(mappings, &raw const mapping, &raw mut index),
                Status::Ok
            );
            assert_eq!(index, ddog_prof_MappingIndex(1));
            let mut again = ddog_prof_MappingIndex(u32::MAX);
            assert_eq!(
                ddog_prof_MappingTable_intern(mappings, &raw const mapping, &raw mut again),
                Status::Ok
            );
            assert_eq!(again, index);
            assert_eq!(
                ddog_prof_MappingTable_intern(null(), &raw const mapping, &raw mut again),
                Status::InvalidInput
            );
            assert_eq!(again, none, "a failed intern leaves index 0");
        }

        // Locations: index 0 is the empty location; every field is part of the identity.
        let functions = make_functions(kind);
        let function = ddog_prof_Function {
            name: ddog_prof_StringIndex(1),
            system_name: ddog_prof_StringIndex(0),
            filename: ddog_prof_StringIndex(0),
        };
        let mut f1 = ddog_prof_FunctionIndex(0);
        // SAFETY: live handles, a valid struct, a writable out-parameter.
        unsafe {
            assert_eq!(
                ddog_prof_FunctionTable_intern(functions, &raw const function, &raw mut f1),
                Status::Ok
            );
        }
        assert_eq!(f1, ddog_prof_FunctionIndex(1));
        let locations = make_locations(kind);
        let intern_location = |mapping, address, line| {
            intern_location(locations, functions, mappings, mapping, address, line)
        };
        let line = |function, line| ddog_prof_Line {
            function: ddog_prof_FunctionIndex(function),
            line,
        };
        assert_eq!(
            intern_location(none, 0, line(0, 0)),
            ddog_prof_LocationIndex(0),
            "{kind:?}"
        );
        let a = intern_location(ddog_prof_MappingIndex(1), 0xabc, line(1, 10));
        assert_eq!(a, ddog_prof_LocationIndex(1));
        assert_eq!(
            intern_location(ddog_prof_MappingIndex(1), 0xabc, line(1, 10)),
            a
        );
        let b = intern_location(ddog_prof_MappingIndex(1), 0xabc, line(1, 11));
        assert_ne!(a, b, "another line is a different location");
        // A function or mapping the tables never handed out is not found, and
        // nothing is interned.
        for (mapping, function) in [(2, 1), (1, 2), (u32::MAX, 0), (0, u32::MAX)] {
            assert_eq!(
                try_intern_location(
                    locations,
                    functions,
                    mappings,
                    ddog_prof_MappingIndex(mapping),
                    0xabc,
                    line(function, 10),
                ),
                (Status::NotFound, ddog_prof_LocationIndex(0)),
                "{kind:?}: mapping {mapping}, function {function}: not found, and index 0"
            );
        }
        // SAFETY: a null location or table pointer is rejected.
        unsafe {
            let mut out = ddog_prof_LocationIndex(7);
            assert_eq!(
                ddog_prof_LocationTable_intern(
                    locations,
                    functions,
                    mappings,
                    null(),
                    &raw mut out
                ),
                Status::InvalidInput
            );
            assert_eq!(out, ddog_prof_LocationIndex(0));
            let location = ddog_prof_Location {
                mapping: none,
                function: ddog_prof_FunctionIndex(0),
                address: 0,
                line: 0,
                column: 0,
            };
            assert_eq!(
                ddog_prof_LocationTable_intern(
                    locations,
                    null(),
                    mappings,
                    &raw const location,
                    &raw mut out
                ),
                Status::InvalidInput
            );
            assert_eq!(
                ddog_prof_LocationTable_intern(
                    locations,
                    functions,
                    null(),
                    &raw const location,
                    &raw mut out
                ),
                Status::InvalidInput
            );
            ddog_prof_FunctionTable_drop(functions);
            ddog_prof_MappingTable_drop(mappings);
        }

        // Stacks: ordered lists, with the empty stack at index 0.
        let stacks = make_stacks(kind);
        let l = |i| ddog_prof_LocationIndex(i);
        assert_eq!(
            intern_stack(stacks, locations, &[]),
            ddog_prof_StackIndex(0),
            "{kind:?}"
        );
        let ab = intern_stack(stacks, locations, &[l(1), l(2)]);
        let ba = intern_stack(stacks, locations, &[l(2), l(1)]);
        assert_eq!((ab, ba), (ddog_prof_StackIndex(1), ddog_prof_StackIndex(2)));
        assert_eq!(intern_stack(stacks, locations, &[l(1), l(2)]), ab);
        assert_eq!(resolve_stack(stacks, ab), Some(vec![1, 2]));
        assert_eq!(resolve_stack(stacks, ddog_prof_StackIndex(0)), Some(vec![]));
        assert_eq!(resolve_stack(stacks, ddog_prof_StackIndex(9)), None);
        // A deep stack, such as a recursive program's.
        let deep: Vec<_> = (0..3000).map(|i| l(i % 3)).collect();
        let deep_index = intern_stack(stacks, locations, &deep);
        assert_eq!(
            resolve_stack(stacks, deep_index).map(|v| v.len()),
            Some(3000)
        );
        // An index the location table never handed out is rejected, and
        // nothing is interned.
        assert_eq!(
            try_intern_stack(stacks, locations, &[l(1), l(9)]),
            Err(Status::NotFound)
        );
        assert_eq!(
            try_intern_stack(stacks, locations, &[l(u32::MAX)]),
            Err(Status::NotFound)
        );
        assert_eq!(resolve_stack(stacks, ddog_prof_StackIndex(4)), None);

        // Cloning works for the shared kinds and not for the local one.
        let mut clone = core::ptr::dangling_mut::<ddog_prof_StackTable>();
        // SAFETY: a live handle; `clone` is writable.
        let status = unsafe { ddog_prof_StackTable_clone(stacks, &raw mut clone) };
        if is_local(kind) {
            assert_eq!(status, Status::Unsupported);
            assert!(clone.is_null());
        } else {
            assert_eq!(status, Status::Ok);
            assert_eq!(
                intern_stack(clone, locations, &[l(1), l(2)]),
                ab,
                "a clone is the same table"
            );
            // SAFETY: a live clone, dropped once.
            unsafe { ddog_prof_StackTable_drop(clone) };
        }
        // SAFETY: live handles, dropped once; a null stack handle is rejected.
        unsafe {
            let mut out = ddog_prof_StackIndex(0);
            assert_eq!(
                ddog_prof_StackTable_intern(null(), locations, null(), 0, &raw mut out),
                Status::InvalidInput
            );
            ddog_prof_StackTable_drop(stacks);
            ddog_prof_LocationTable_drop(locations);
        }
    }
}

/// A stack reaches the table from whatever a runtime holds, and equal stacks
/// get the same index however they arrived.
#[allow(
    clippy::too_many_lines,
    reason = "one scenario, in order, through every entry point"
)]
#[test]
fn stacks_come_in_through_every_entry_point_and_agree() {
    for kind in KINDS {
        let functions = make_functions(kind);
        let locations = make_locations(kind);
        let stacks = make_stacks(kind);
        let mut f1 = ddog_prof_FunctionIndex(0);
        let mut f2 = ddog_prof_FunctionIndex(0);
        let function = ddog_prof_Function {
            name: ddog_prof_StringIndex(1),
            system_name: ddog_prof_StringIndex(0),
            filename: ddog_prof_StringIndex(2),
        };
        // SAFETY: live handles and writable out-parameters.
        unsafe {
            assert_eq!(
                ddog_prof_FunctionTable_intern(functions, &raw const function, &raw mut f1),
                Status::Ok
            );
            let other = ddog_prof_Function {
                name: ddog_prof_StringIndex(3),
                ..function
            };
            assert_eq!(
                ddog_prof_FunctionTable_intern(functions, &raw const other, &raw mut f2),
                Status::Ok
            );
        }
        let pairs = [
            ddog_prof_Line {
                function: f1,
                line: 10,
            },
            ddog_prof_Line {
                function: f2,
                line: 20,
            },
        ];

        // From (function, line) pairs, as PHP has them.
        let mut via_pairs = ddog_prof_StackIndex(u32::MAX);
        // SAFETY: live handles, a valid array, and a writable out-parameter.
        assert_eq!(
            unsafe {
                ddog_prof_StackTable_intern_function_lines(
                    stacks,
                    locations,
                    functions,
                    pairs.as_ptr(),
                    pairs.len(),
                    &raw mut via_pairs,
                )
            },
            Status::Ok
        );

        // A function the table never handed out is not found, and interns
        // nothing: not even the locations of the pairs before it.
        let unknown = [
            ddog_prof_Line {
                function: f1,
                line: 99,
            },
            ddog_prof_Line {
                function: ddog_prof_FunctionIndex(3),
                line: 1,
            },
        ];
        let mut rejected = ddog_prof_StackIndex(u32::MAX);
        // SAFETY: live handles, a valid array, and a writable out-parameter.
        assert_eq!(
            unsafe {
                ddog_prof_StackTable_intern_function_lines(
                    stacks,
                    locations,
                    functions,
                    unknown.as_ptr(),
                    unknown.len(),
                    &raw mut rejected,
                )
            },
            Status::NotFound
        );
        assert_eq!(rejected, ddog_prof_StackIndex(0));

        // From location indices, as dial9 has them: the one-line locations the
        // helper made are the same locations, so they give the same stack.
        let none = ddog_prof_MappingIndex(0);
        let mappings = make_mappings(kind);
        let l1 = intern_location(locations, functions, mappings, none, 0, pairs[0]);
        let l2 = intern_location(locations, functions, mappings, none, 0, pairs[1]);
        assert_eq!(
            intern_stack(stacks, locations, &[l1, l2]),
            via_pairs,
            "{kind:?}"
        );

        // A cached index, as Ruby keeps: nothing to call, and it resolves.
        assert_eq!(resolve_stack(stacks, via_pairs), Some(vec![l1.0, l2.0]));

        // The helper checks its arguments.
        let mut out = ddog_prof_StackIndex(0);
        // SAFETY: the bad pointers are what is being tested.
        unsafe {
            let bad = Status::InvalidInput;
            assert_eq!(
                ddog_prof_StackTable_intern_function_lines(
                    stacks,
                    locations,
                    functions,
                    null(),
                    2,
                    &raw mut out
                ),
                bad
            );
            assert_eq!(
                ddog_prof_StackTable_intern_function_lines(
                    null(),
                    locations,
                    functions,
                    pairs.as_ptr(),
                    2,
                    &raw mut out
                ),
                bad
            );
            assert_eq!(
                ddog_prof_StackTable_intern_function_lines(
                    stacks,
                    null(),
                    functions,
                    pairs.as_ptr(),
                    2,
                    &raw mut out
                ),
                bad
            );
            assert_eq!(
                ddog_prof_StackTable_intern_function_lines(
                    stacks,
                    locations,
                    null(),
                    pairs.as_ptr(),
                    2,
                    &raw mut out
                ),
                bad
            );
            ddog_prof_StackTable_drop(stacks);
            ddog_prof_LocationTable_drop(locations);
            ddog_prof_MappingTable_drop(mappings);
            ddog_prof_FunctionTable_drop(functions);
        }
    }
}

#[cfg(unix)]
#[test]
fn busy_stack_intern_keeps_locations_and_clears_output() {
    let stacks = make_stacks(Kind::Threaded);
    let locations = make_locations(Kind::Local);
    let functions = make_functions(Kind::Local);
    let pair = ddog_prof_Line {
        function: ddog_prof_FunctionIndex(0),
        line: 42,
    };
    let mut out = ddog_prof_StackIndex(u32::MAX);
    // SAFETY: the handles are live, and the same thread finishes the
    // preparation before dropping the stack table.
    unsafe {
        assert_eq!(ddog_prof_StackTable_prepare_fork(stacks), Status::Ok);
        let status = ddog_prof_StackTable_intern_function_lines(
            stacks,
            locations,
            functions,
            &raw const pair,
            1,
            &raw mut out,
        );
        assert_eq!(ddog_prof_StackTable_after_fork_parent(stacks), Status::Ok);
        assert_eq!(status, Status::Busy);
        assert_eq!(out, ddog_prof_StackIndex(0));
        assert_eq!((*locations).table.len(), 2, "location was interned");
        assert_eq!((*stacks).table.len(), 1, "only the empty stack remains");

        ddog_prof_FunctionTable_drop(functions);
        ddog_prof_LocationTable_drop(locations);
        ddog_prof_StackTable_drop(stacks);
    }
}

/// The five handles a profile is built from.
#[derive(Clone, Copy)]
struct Handles {
    strings: *mut ddog_prof_StringTable,
    functions: *mut ddog_prof_FunctionTable,
    mappings: *mut ddog_prof_MappingTable,
    locations: *mut ddog_prof_LocationTable,
    stacks: *mut ddog_prof_StackTable,
}

#[allow(
    clippy::too_many_lines,
    reason = "one scenario, in order, like the C test it ports"
)]
#[test]
fn a_profile_owns_its_five_tables_of_any_kind() {
    for kind in KINDS {
        let mut h = Handles {
            strings: make(kind),
            functions: make_functions(kind),
            mappings: make_mappings(kind),
            locations: make_locations(kind),
            stacks: make_stacks(kind),
        };
        let wall = intern(h.strings, "wall-time");
        let nanos = intern(h.strings, "nanoseconds");
        let thread_key = intern(h.strings, "thread name");
        let main = intern(h.strings, "main");

        // A stack through the tables: functions, a mapping, locations, a stack.
        let mut f1 = ddog_prof_FunctionIndex(0);
        let function = ddog_prof_Function {
            name: main,
            system_name: ddog_prof_StringIndex(0),
            filename: ddog_prof_StringIndex(0),
        };
        let mut python = ddog_prof_MappingIndex(0);
        let mapping = ddog_prof_Mapping {
            memory_start: 0x1000,
            memory_limit: 0x9000,
            file_offset: 0,
            filename: intern(h.strings, "python"),
            build_id: ddog_prof_StringIndex(0),
        };
        // SAFETY: live handles, valid structs, writable out-parameters.
        unsafe {
            assert_eq!(
                ddog_prof_FunctionTable_intern(h.functions, &raw const function, &raw mut f1),
                Status::Ok
            );
            assert_eq!(
                ddog_prof_MappingTable_intern(h.mappings, &raw const mapping, &raw mut python),
                Status::Ok
            );
        }
        let line = ddog_prof_Line {
            function: f1,
            line: 10,
        };
        let leaf = intern_location(h.locations, h.functions, h.mappings, python, 0x1234, line);
        let root = intern_location(h.locations, h.functions, h.mappings, python, 0x1100, line);
        let stack = intern_stack(h.stacks, h.locations, &[leaf, root]);

        // Bad arguments are rejected without consuming any handle.
        let types = [ddog_prof_SampleType {
            name: wall,
            unit: nanos,
        }];
        let mut profile = core::ptr::dangling_mut::<ddog_prof_Profile>();
        let mut null_handle = null_mut();
        // SAFETY: the pointers are live handles, or deliberately bad.
        unsafe {
            let bad = Status::InvalidInput;
            assert_eq!(
                ddog_prof_Profile_new(
                    &raw mut h.strings,
                    &raw mut h.functions,
                    &raw mut h.mappings,
                    &raw mut h.locations,
                    &raw mut h.stacks,
                    types.as_ptr(),
                    0,
                    1000,
                    &raw mut profile
                ),
                bad
            );
            assert!(profile.is_null());
            assert!(!h.strings.is_null() && !h.functions.is_null() && !h.mappings.is_null());
            assert!(!h.locations.is_null() && !h.stacks.is_null());
            assert_eq!(
                ddog_prof_Profile_new(
                    &raw mut null_handle,
                    &raw mut h.functions,
                    &raw mut h.mappings,
                    &raw mut h.locations,
                    &raw mut h.stacks,
                    types.as_ptr(),
                    1,
                    1000,
                    &raw mut profile
                ),
                bad
            );
            assert!(!h.functions.is_null());
        }

        // A shared table is cloned first, so the host keeps its handle (a
        // long-lived stack table, for Ruby); a local table cannot be.
        let mut given = h;
        let (kept_strings, kept_stacks) = if is_local(kind) {
            (null_mut(), null_mut())
        } else {
            // SAFETY: live handles; the clones are writable.
            unsafe {
                assert_eq!(
                    ddog_prof_StringTable_clone(h.strings, &raw mut given.strings),
                    Status::Ok
                );
                assert_eq!(
                    ddog_prof_StackTable_clone(h.stacks, &raw mut given.stacks),
                    Status::Ok
                );
            }
            (h.strings, h.stacks)
        };
        // SAFETY: live handles; the new profile takes ownership of all five.
        assert_eq!(
            unsafe {
                ddog_prof_Profile_new(
                    &raw mut given.strings,
                    &raw mut given.functions,
                    &raw mut given.mappings,
                    &raw mut given.locations,
                    &raw mut given.stacks,
                    types.as_ptr(),
                    1,
                    1000,
                    &raw mut profile,
                )
            },
            Status::Ok
        );
        assert!(given.strings.is_null() && given.functions.is_null() && given.mappings.is_null());
        assert!(
            given.locations.is_null() && given.stacks.is_null(),
            "consumed"
        );

        // The profile's tables are the same tables, with what was interned before.
        let mut index = ddog_prof_StringIndex(u32::MAX);
        let mut same_stack = ddog_prof_StackIndex(u32::MAX);
        // SAFETY: a live profile; the arrays are valid; out-parameters are writable.
        unsafe {
            assert_eq!(
                ddog_prof_Profile_intern_string(profile, b"wall-time".as_ptr(), 9, &raw mut index),
                Status::Ok
            );
            assert_eq!(index, wall);
            let locations = [leaf, root];
            assert_eq!(
                ddog_prof_Profile_intern_stack(profile, locations.as_ptr(), 2, &raw mut same_stack),
                Status::Ok
            );
            let unknown = [leaf, ddog_prof_LocationIndex(99)];
            let mut rejected = ddog_prof_StackIndex(u32::MAX);
            assert_eq!(
                ddog_prof_Profile_intern_stack(profile, unknown.as_ptr(), 2, &raw mut rejected),
                Status::NotFound
            );

            // Locations and function-line stacks through the profile land in
            // the same tables as through the handles.
            let at = |mapping, address| ddog_prof_Location {
                mapping,
                function: line.function,
                address,
                line: line.line,
                column: 0,
            };
            let mut location = ddog_prof_LocationIndex(u32::MAX);
            assert_eq!(
                ddog_prof_Profile_intern_location(profile, &at(python, 0x1234), &raw mut location),
                Status::Ok
            );
            assert_eq!(location, leaf);
            let mut via_pairs = ddog_prof_StackIndex(u32::MAX);
            assert_eq!(
                ddog_prof_Profile_intern_function_lines(
                    profile,
                    &raw const line,
                    1,
                    &raw mut via_pairs
                ),
                Status::Ok
            );
            let mut bare = ddog_prof_LocationIndex(u32::MAX);
            assert_eq!(
                ddog_prof_Profile_intern_location(
                    profile,
                    &at(ddog_prof_MappingIndex(0), 0),
                    &raw mut bare
                ),
                Status::Ok
            );
            let mut via_locations = ddog_prof_StackIndex(u32::MAX);
            assert_eq!(
                ddog_prof_Profile_intern_stack(profile, &raw const bare, 1, &raw mut via_locations),
                Status::Ok
            );
            assert_eq!(via_pairs, via_locations, "{kind:?}");
            assert_eq!(
                ddog_prof_Profile_intern_location(profile, null(), &raw mut bare),
                Status::InvalidInput
            );
            let unknown = ddog_prof_Location {
                function: ddog_prof_FunctionIndex(99),
                ..at(python, 0)
            };
            assert_eq!(
                ddog_prof_Profile_intern_location(profile, &raw const unknown, &raw mut bare),
                Status::NotFound
            );
            assert_eq!(bare, ddog_prof_LocationIndex(0));
        }
        assert_eq!(
            same_stack, stack,
            "the profile reaches the same stack table"
        );
        if !kept_stacks.is_null() {
            assert_eq!(
                resolve_stack(kept_stacks, stack),
                Some(vec![leaf.0, root.0])
            );
            assert_eq!(intern(kept_strings, "wall-time"), wall);
        }

        let no_unit = ddog_prof_StringIndex(0);
        let string_label = |s: &'static [u8]| ddog_prof_Label {
            key: thread_key,
            kind: DDOG_PROF_LABEL_STR,
            string: s.as_ptr(),
            string_len: s.len(),
            num: 0,
            unit: no_unit,
        };
        let labels = [
            string_label(b"main"),
            string_label(b"task-1234"),
            ddog_prof_Label {
                key: thread_key,
                kind: DDOG_PROF_LABEL_NUM,
                string: null(),
                string_len: 0,
                num: 99,
                unit: no_unit,
            },
        ];
        let values = [ddog_prof_SampleValue {
            sample_type: 0,
            value: 3,
        }];
        let sample = ddog_prof_Sample {
            stack,
            values: values.as_ptr(),
            values_len: 1,
            labels: labels.as_ptr(),
            labels_len: 3,
            link: Link::from_parts(1, 2, 3),
            local_root_span_id: 42,
            timestamp_ns: 0,
        };
        let count = |profile| {
            let mut count = 99;
            // SAFETY: a live profile; `count` is writable.
            assert_eq!(
                unsafe { ddog_prof_Profile_sample_count(profile, &raw mut count) },
                Status::Ok
            );
            count
        };
        // SAFETY: a live profile and a sample whose pointers are valid for the call.
        unsafe {
            assert_eq!(
                ddog_prof_Profile_add_sample(profile, &raw const sample),
                Status::Ok
            );
            assert_eq!(
                ddog_prof_Profile_add_sample(profile, &raw const sample),
                Status::Ok
            );
        }
        assert_eq!(count(profile), 2, "equal samples are not merged");
        // The empty stack is a stack too.
        let empty = ddog_prof_Sample {
            stack: ddog_prof_StackIndex(0),
            ..sample
        };
        // SAFETY: a live profile and a valid sample.
        assert_eq!(
            unsafe { ddog_prof_Profile_add_sample(profile, &raw const empty) },
            Status::Ok
        );
        assert_eq!(count(profile), 3);

        // Bad samples are rejected and change nothing.
        let wrong = [ddog_prof_SampleValue {
            sample_type: 5,
            value: 1,
        }];
        let unknown = [ddog_prof_Label {
            kind: 77,
            ..labels[2]
        }];
        let not_utf8 = [string_label(b"\xff\xfe")];
        let null_string = [ddog_prof_Label {
            string: null(),
            ..labels[1]
        }];
        // A bad label after good ones fails the whole sample.
        let late_bad = [labels[0], labels[1], unknown[0]];
        let bad_samples = [
            (
                ddog_prof_Sample {
                    values: wrong.as_ptr(),
                    ..sample
                },
                Status::InvalidInput,
            ),
            (
                ddog_prof_Sample {
                    labels: unknown.as_ptr(),
                    labels_len: 1,
                    ..sample
                },
                Status::InvalidInput,
            ),
            (
                ddog_prof_Sample {
                    labels: not_utf8.as_ptr(),
                    labels_len: 1,
                    ..sample
                },
                Status::InvalidInput,
            ),
            (
                ddog_prof_Sample {
                    labels: null_string.as_ptr(),
                    labels_len: 1,
                    ..sample
                },
                Status::InvalidInput,
            ),
            (
                ddog_prof_Sample {
                    labels: late_bad.as_ptr(),
                    labels_len: late_bad.len(),
                    ..sample
                },
                Status::InvalidInput,
            ),
            (
                ddog_prof_Sample {
                    stack: ddog_prof_StackIndex(99),
                    ..sample
                },
                Status::NotFound,
            ),
        ];
        for (bad, want) in &bad_samples {
            // SAFETY: a live profile; the bad values are what is being tested.
            assert_eq!(unsafe { ddog_prof_Profile_add_sample(profile, bad) }, *want);
        }
        // SAFETY: a null profile is rejected.
        assert_eq!(
            unsafe { ddog_prof_Profile_add_sample(null_mut(), &raw const sample) },
            Status::InvalidInput
        );
        assert_eq!(count(profile), 3);

        // The profile moves to another thread, and its tables with it.
        let moved = Send_(profile.cast_const());
        let timed = ddog_prof_Sample {
            timestamp_ns: 5000,
            ..sample
        };
        let timed = Send_(&raw const timed);
        std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    let (moved, timed) = (moved, timed);
                    // SAFETY: this thread has the profile to itself, and `timed` outlives the
                    // scope.
                    assert_eq!(
                        unsafe { ddog_prof_Profile_add_sample(moved.0.cast_mut(), timed.0) },
                        Status::Ok
                    );
                })
                .join()
                .unwrap();
        });
        assert_eq!(count(profile), 4, "a timestamped sample is a row too");

        // There is no cap on labels: a sample may carry as many as it needs.
        let many_labels = [labels[0]; 100];
        let many = ddog_prof_Sample {
            labels: many_labels.as_ptr(),
            labels_len: many_labels.len(),
            ..sample
        };
        // SAFETY: a live profile and a valid sample.
        assert_eq!(
            unsafe { ddog_prof_Profile_add_sample(profile, &raw const many) },
            Status::Ok
        );
        assert_eq!(count(profile), 5);

        // Dropping the host's handles leaves the profile working: it has its own.
        // SAFETY: a live profile; the kept handles are null or live, dropped once.
        unsafe {
            ddog_prof_StringTable_drop(kept_strings);
            ddog_prof_StackTable_drop(kept_stacks);
            assert_eq!(
                ddog_prof_Profile_add_sample(profile, &raw const sample),
                Status::Ok
            );
            assert_eq!(
                ddog_prof_Profile_set_endpoint(profile, 42, b"GET /users".as_ptr(), 10),
                Status::Ok
            );
            assert_eq!(
                ddog_prof_Profile_add_endpoint_count(profile, b"GET /users".as_ptr(), 10, 5),
                Status::Ok
            );
            assert_eq!(ddog_prof_Profile_reset(profile, 2000), Status::Ok);
        }
        assert_eq!(count(profile), 0);
        // The tables survive a reset: the same stack index is still good.
        // SAFETY: a live profile and a valid sample.
        unsafe {
            assert_eq!(
                ddog_prof_Profile_add_sample(profile, &raw const sample),
                Status::Ok
            );
            assert_eq!(ddog_prof_Profile_prepare_fork(profile), Status::Ok);
            assert_eq!(ddog_prof_Profile_after_fork_parent(profile), Status::Ok);
            ddog_prof_Profile_drop(profile);
            ddog_prof_Profile_drop(null_mut());
        }
    }
}

/// A profile through the C API, with one sample in a span, for the request
/// builders.
#[cfg(any(feature = "pprof", feature = "otel"))]
fn profile_with_a_sample() -> *mut ddog_prof_Profile {
    let mut h = Handles {
        strings: make(Kind::Threaded),
        functions: make_functions(Kind::Threaded),
        mappings: make_mappings(Kind::Threaded),
        locations: make_locations(Kind::Threaded),
        stacks: make_stacks(Kind::Threaded),
    };
    let types = [ddog_prof_SampleType {
        name: intern(h.strings, "cpu-time"),
        unit: intern(h.strings, "nanoseconds"),
    }];
    let function = ddog_prof_Function {
        name: intern(h.strings, "main"),
        system_name: ddog_prof_StringIndex(0),
        filename: intern(h.strings, "app.rb"),
    };
    let mut f = ddog_prof_FunctionIndex(0);
    let mut profile = null_mut();
    // SAFETY: live handles, valid structs and writable out-parameters.
    unsafe {
        assert_eq!(
            ddog_prof_FunctionTable_intern(h.functions, &raw const function, &raw mut f),
            Status::Ok
        );
        let line = ddog_prof_Line {
            function: f,
            line: 7,
        };
        let mut stack = ddog_prof_StackIndex(0);
        assert_eq!(
            ddog_prof_StackTable_intern_function_lines(
                h.stacks,
                h.locations,
                h.functions,
                &raw const line,
                1,
                &raw mut stack
            ),
            Status::Ok
        );
        assert_eq!(
            ddog_prof_Profile_new(
                &raw mut h.strings,
                &raw mut h.functions,
                &raw mut h.mappings,
                &raw mut h.locations,
                &raw mut h.stacks,
                types.as_ptr(),
                types.len(),
                1_000,
                &raw mut profile,
            ),
            Status::Ok
        );
        let value = ddog_prof_SampleValue {
            sample_type: 0,
            value: 42,
        };
        let sample = ddog_prof_Sample {
            stack,
            values: &raw const value,
            values_len: 1,
            labels: null(),
            labels_len: 0,
            link: Link::from_parts(0, 1, 2),
            local_root_span_id: 3,
            timestamp_ns: 0,
        };
        assert_eq!(
            ddog_prof_Profile_add_sample(profile, &raw const sample),
            Status::Ok
        );
    }
    profile
}

#[cfg(any(feature = "pprof", feature = "otel"))]
fn text(s: crate::request::ddog_prof_Str) -> &'static str {
    // SAFETY: the request outlives each use in these tests.
    core::str::from_utf8(unsafe { core::slice::from_raw_parts(s.ptr, s.len) }).unwrap()
}

#[cfg(any(feature = "pprof", feature = "otel"))]
fn s(text: &'static str) -> crate::request::ddog_prof_Str {
    crate::request::ddog_prof_Str {
        ptr: text.as_ptr(),
        len: text.len(),
    }
}

#[cfg(any(feature = "pprof", feature = "otel"))]
fn empty_resource() -> crate::request::ddog_prof_Resource {
    let e = s("");
    crate::request::ddog_prof_Resource {
        service: s("svc"),
        env: e,
        version: e,
        host_name: e,
        runtime_id: e,
        language: e,
        runtime_name: e,
        runtime_version: e,
        runtime_description: e,
        profiler_version: e,
        container_id: e,
        cgroup_inode: 0,
        process_id: 0,
        tags: null(),
        tags_len: 0,
    }
}

/// The request's headers, method, path and body, read through the C API.
#[cfg(any(feature = "pprof", feature = "otel"))]
fn read_request(
    request: *const crate::request::ddog_prof_Request,
) -> (
    Vec<(&'static str, &'static str)>,
    &'static str,
    &'static str,
    &'static [u8],
) {
    use crate::request::*;
    let mut count = 0;
    let mut method = s("x");
    let mut path = s("x");
    let mut body = ddog_prof_Bytes {
        ptr: null(),
        len: 0,
    };
    let mut headers = Vec::new();
    // SAFETY: a live request and writable out-parameters.
    unsafe {
        assert_eq!(
            ddog_prof_Request_header_count(request, &raw mut count),
            Status::Ok
        );
        for i in 0..count {
            let (mut name, mut value) = (s(""), s(""));
            assert_eq!(
                ddog_prof_Request_header(request, i, &raw mut name, &raw mut value),
                Status::Ok
            );
            headers.push((text(name), text(value)));
        }
        let (mut name, mut value) = (s("x"), s("x"));
        assert_eq!(
            ddog_prof_Request_header(request, count, &raw mut name, &raw mut value),
            Status::NotFound
        );
        assert_eq!(
            (name.len, value.len),
            (0, 0),
            "a failure leaves empty strings"
        );
        assert_eq!(
            ddog_prof_Request_method(request, &raw mut method),
            Status::Ok
        );
        assert_eq!(ddog_prof_Request_path(request, &raw mut path), Status::Ok);
        assert_eq!(ddog_prof_Request_body(request, &raw mut body), Status::Ok);
        (
            headers,
            text(method),
            text(path),
            core::slice::from_raw_parts(body.ptr, body.len),
        )
    }
}

#[cfg(feature = "pprof")]
#[test]
fn a_profile_becomes_a_datadog_request() {
    use crate::request::*;
    let profile = profile_with_a_sample();
    let resource = empty_resource();
    let e = s("");
    let options = ddog_prof_DatadogOptions {
        library_name: s("lib"),
        library_version: s("1.0"),
        family: s("ruby"),
        internal_json: e,
        info_json: e,
        process_tags: e,
        attachments: null(),
        attachments_len: 0,
        period: null(),
    };
    let none = ddog_prof_EncodeOptions {
        max_bytes: 0,
        compression: DDOG_PROF_COMPRESSION_NONE,
    };
    let mut request = null_mut();
    // SAFETY: live handles and valid arguments.
    unsafe {
        assert_eq!(
            ddog_prof_Profile_datadog_request(
                profile,
                2_000,
                &raw const resource,
                &raw const options,
                &raw const none,
                &raw mut request
            ),
            Status::Ok
        );
    }
    let (headers, method, path, body) = read_request(request);
    assert_eq!((method, path), ("POST", "/profiling/v1/input"));
    assert!(headers.contains(&("DD-EVP-ORIGIN", "lib")));
    assert!(
        headers
            .iter()
            .any(|&(n, v)| n == "Content-Type" && v.starts_with("multipart/form-data; boundary="))
    );
    assert!(body.windows(13).any(|w| w == b"profile.pprof"));
    // SAFETY: a live request, dropped once; then null is ignored.
    unsafe {
        ddog_prof_Request_drop(request);
        ddog_prof_Request_drop(null_mut());
    }

    // Bad arguments fail, leaving `*out` null.
    let unknown = ddog_prof_EncodeOptions {
        max_bytes: 0,
        compression: 99,
    };
    let tiny = ddog_prof_EncodeOptions {
        max_bytes: 8,
        compression: DDOG_PROF_COMPRESSION_NONE,
    };
    let bad_text = [0xff_u8];
    let bad_resource = ddog_prof_Resource {
        env: ddog_prof_Str {
            ptr: bad_text.as_ptr(),
            len: 1,
        },
        ..resource
    };
    for (resource, encode, want) in [
        (
            &raw const resource,
            &raw const unknown,
            Status::InvalidInput,
        ),
        (&raw const resource, &raw const tiny, Status::Full),
        (&raw const bad_resource, null(), Status::InvalidInput),
        (null(), null(), Status::InvalidInput),
    ] {
        let mut out = core::ptr::dangling_mut();
        // SAFETY: the bad arguments are what is being tested.
        let status = unsafe {
            ddog_prof_Profile_datadog_request(
                profile,
                2_000,
                resource,
                &raw const options,
                encode,
                &raw mut out,
            )
        };
        assert_eq!(status, want);
        assert!(out.is_null());
    }

    // pprof alone, for a file: no method, path or headers.
    let mut file = null_mut();
    // SAFETY: a live profile and valid arguments.
    unsafe {
        assert_eq!(
            ddog_prof_Profile_encode_pprof(profile, 2_000, null(), &raw const none, &raw mut file),
            Status::Ok
        );
    }
    let (headers, method, path, body) = read_request(file);
    assert!(headers.is_empty() && method.is_empty() && path.is_empty());
    assert_ne!(body.len(), 0);
    // SAFETY: live handles, dropped once.
    unsafe {
        ddog_prof_Request_drop(file);
        ddog_prof_Profile_drop(profile);
    }
}

#[cfg(feature = "otel")]
#[test]
fn a_profile_becomes_an_otlp_request() {
    use crate::request::*;
    let profile = profile_with_a_sample();
    let resource = empty_resource();
    let scope = ddog_prof_Scope {
        name: s("profiler"),
        version: s("1.0"),
        attributes: null(),
        attributes_len: 0,
    };
    let specs = [ddog_prof_OtlpProfile {
        source: 0,
        sample_type: DDOG_PROF_OTLP_CPU_TIME,
        period: null(),
    }];
    let mut request = null_mut();
    // SAFETY: live handles and valid arguments.
    unsafe {
        assert_eq!(
            ddog_prof_Profile_otlp_request(
                profile,
                2_000,
                &raw const resource,
                &raw const scope,
                specs.as_ptr(),
                specs.len(),
                null(),
                &raw mut request
            ),
            Status::Ok
        );
    }
    let (headers, method, path, body) = read_request(request);
    assert_eq!((method, path), ("POST", "/v1development/profiles"));
    assert!(headers.contains(&("Content-Type", "application/x-protobuf")));
    assert!(body.windows(4).any(|w| w == b"main"));
    // SAFETY: a live request, dropped once.
    unsafe { ddog_prof_Request_drop(request) };

    // An unknown sample type, no profiles, or a compressor not built in.
    let unknown = [ddog_prof_OtlpProfile {
        sample_type: 77,
        ..specs[0]
    }];
    let zstd = ddog_prof_EncodeOptions {
        max_bytes: 0,
        compression: DDOG_PROF_COMPRESSION_ZSTD,
    };
    let zstd_status = if cfg!(feature = "zstd") {
        Status::Ok
    } else {
        Status::Unsupported
    };
    for (specs, len, encode, want) in [
        (unknown.as_ptr(), 1, null(), Status::InvalidInput),
        (specs.as_ptr(), 0, null(), Status::InvalidInput),
        (specs.as_ptr(), 1, &raw const zstd, zstd_status),
    ] {
        let mut out = null_mut();
        // SAFETY: the bad arguments are what is being tested.
        let status = unsafe {
            ddog_prof_Profile_otlp_request(
                profile,
                2_000,
                &raw const resource,
                &raw const scope,
                specs,
                len,
                encode,
                &raw mut out,
            )
        };
        assert_eq!(status, want);
        // SAFETY: null or a live request, dropped once.
        unsafe { ddog_prof_Request_drop(out) };
    }
    // SAFETY: a live profile, dropped once.
    unsafe { ddog_prof_Profile_drop(profile) };
}

/// The C fork hooks take a threaded table's thread lock: interning a new
/// string is `Busy` between `prepare_fork` and `after_fork_parent`. (They
/// once did nothing for this kind, which let a child inherit a held lock.)
#[cfg(unix)]
#[test]
fn fork_hooks_lock_a_threaded_table() {
    let table = make(Kind::Threaded);
    // SAFETY: a live handle and valid arguments.
    unsafe {
        assert_eq!(ddog_prof_StringTable_prepare_fork(table), Status::Ok);
        let mut index = ddog_prof_StringIndex(u32::MAX);
        assert_eq!(
            ddog_prof_StringTable_intern(table, b"new".as_ptr(), 3, &raw mut index),
            Status::Busy
        );
        assert_eq!(ddog_prof_StringTable_after_fork_parent(table), Status::Ok);
        assert_eq!(
            ddog_prof_StringTable_intern(table, b"new".as_ptr(), 3, &raw mut index),
            Status::Ok
        );
        ddog_prof_StringTable_drop(table);
    }
}
