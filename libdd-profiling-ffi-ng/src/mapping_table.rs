// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Mapping tables behind one set of C functions: `_new_forkable` (fork and thread safe, Unix only),
//! `_new_threaded` (thread safe only), `_new_local` (one owner, not thread safe).
//!
//! Every other function works on any kind.

use crate::args::{handle, into_handle, write_out};
use crate::status::ddog_prof_Status;
use crate::table::{TableOps, boxed};
use crate::types::{ddog_prof_Mapping, ddog_prof_MappingIndex};
use alloc::boxed::Box;
#[cfg(unix)]
use core::ffi::{CStr, c_char};

#[cfg(unix)]
use libdd_profiling_ng::tables::MapSharedMappingTable;
use libdd_profiling_ng::tables::{
    Config, Index, Intern, LocalMappingTable, Mapping, ThreadMappingTable,
};

/// Opaque: a table of mappings of any kind.
pub struct ddog_prof_MappingTable {
    pub(crate) table: Box<dyn TableOps<Mapping>>,
}

fn new_handle<T: TableOps<Mapping> + 'static>(
    table: T,
    out: *mut *mut ddog_prof_MappingTable,
) -> ddog_prof_Status {
    let table = match boxed(table) {
        Ok(table) => table,
        Err(e) => return e,
    };
    let Some(handle) = into_handle(ddog_prof_MappingTable { table }) else {
        return ddog_prof_Status::OutOfMemory;
    };
    // SAFETY: the callers checked that `out` is writable.
    unsafe { out.write(handle) };
    ddog_prof_Status::Ok
}

/// Creates a mapping table that is safe from several threads **and** across
/// `fork`.
///
/// Children forked later see every later insert, and indices agree across the
/// process tree. `lock_dir` is a NUL-terminated directory for the process lock
/// file. Call the `prepare_fork` and `after_fork_*` functions around `fork`.
/// `*out` is set to null on failure.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[cfg(unix)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_MappingTable_new_forkable(
    regions: u8,
    lock_dir: *const c_char,
    out: *mut *mut ddog_prof_MappingTable,
) -> ddog_prof_Status {
    // SAFETY: the caller's contract.
    if !unsafe { write_out(out, core::ptr::null_mut()) } || lock_dir.is_null() {
        return ddog_prof_Status::InvalidInput;
    }
    // SAFETY: non-null, and the caller promises it is NUL-terminated.
    let dir = unsafe { CStr::from_ptr(lock_dir) };
    match MapSharedMappingTable::new(
        Config {
            regions,
            arena_bytes: 0,
        },
        dir,
    ) {
        Ok(table) => new_handle(table, out),
        Err(e) => e.into(),
    }
}

/// Creates a mapping table that is safe from several threads of **one
/// process**.
///
/// A forked child gets a copy; call the `prepare_fork` and `after_fork_*`
/// functions around `fork`, so no writer is mid-insert. `*out` is set to null
/// on failure.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_MappingTable_new_threaded(
    regions: u8,
    out: *mut *mut ddog_prof_MappingTable,
) -> ddog_prof_Status {
    // SAFETY: the caller's contract.
    if !unsafe { write_out(out, core::ptr::null_mut()) } {
        return ddog_prof_Status::InvalidInput;
    }
    match ThreadMappingTable::new(Config {
        regions,
        arena_bytes: 0,
    }) {
        Ok(table) => new_handle(table, out),
        Err(e) => e.into(),
    }
}

/// Creates a mapping table for one owner: **not thread safe**.
///
/// The caller serializes every call on this handle, and it cannot be cloned
/// (`ddog_prof_MappingTable_clone` returns `Unsupported`). `*out` is set to null on
/// failure.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_MappingTable_new_local(
    out: *mut *mut ddog_prof_MappingTable,
) -> ddog_prof_Status {
    // SAFETY: the caller's contract.
    if !unsafe { write_out(out, core::ptr::null_mut()) } {
        return ddog_prof_Status::InvalidInput;
    }
    match LocalMappingTable::new() {
        Ok(table) => new_handle(table, out),
        Err(e) => e.into(),
    }
}

/// Another handle to the same table. Fails with `Unsupported` for a local
/// table. `*out` is set to null on failure.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_MappingTable_clone(
    table: *const ddog_prof_MappingTable,
    out: *mut *mut ddog_prof_MappingTable,
) -> ddog_prof_Status {
    // SAFETY: the caller's contract.
    if !unsafe { write_out(out, core::ptr::null_mut()) } {
        return ddog_prof_Status::InvalidInput;
    }
    let table = check!(unsafe { handle(table) });
    match table.table.try_clone() {
        Ok(clone) => {
            let Some(handle) = into_handle(ddog_prof_MappingTable { table: clone }) else {
                return ddog_prof_Status::OutOfMemory;
            };
            // SAFETY: `out` was checked writable above.
            unsafe { out.write(handle) };
            ddog_prof_Status::Ok
        }
        Err(e) => e,
    }
}

/// Interns a mapping. Thread safety depends on the kind.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_MappingTable_intern(
    table: *const ddog_prof_MappingTable,
    mapping: *const ddog_prof_Mapping,
    out: *mut ddog_prof_MappingIndex,
) -> ddog_prof_Status {
    clear_out!(out, ddog_prof_MappingIndex(0));
    let table = check!(unsafe { handle(table) });
    let m = check!(unsafe { handle(mapping) });
    let mapping = Mapping {
        memory_start: m.memory_start,
        memory_limit: m.memory_limit,
        file_offset: m.file_offset,
        filename: Index::from_index(m.filename.0),
        build_id: Index::from_index(m.build_id.0),
    };
    match Intern::<Mapping>::intern(&*table.table, mapping) {
        Ok(index) => {
            // SAFETY: `out` was checked writable above.
            unsafe { out.write(ddog_prof_MappingIndex(index.index())) };
            ddog_prof_Status::Ok
        }
        Err(e) => e.into(),
    }
}

/// Waits for the table's thread lock before `fork`. No-op for local tables.
///
/// From the thread that forks, prepare each distinct table only once, including
/// through aliases. If preparing several tables, use a consistent order.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_MappingTable_prepare_fork(
    table: *const ddog_prof_MappingTable,
) -> ddog_prof_Status {
    let table = check!(unsafe { handle(table) });
    table.table.prepare_fork();
    ddog_prof_Status::Ok
}

/// Releases the lock from `prepare_fork`, in the parent (even if `fork` failed).
/// Call exactly once on the forking thread for the matching preparation.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_MappingTable_after_fork_parent(
    table: *const ddog_prof_MappingTable,
) -> ddog_prof_Status {
    let table = check!(unsafe { handle(table) });
    // SAFETY: the caller owns the matching parent preparation.
    unsafe { table.table.finish_fork() };
    ddog_prof_Status::Ok
}

/// Releases the lock from `prepare_fork`, in the child. Call exactly once for
/// the matching preparation inherited from the forking thread.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_MappingTable_after_fork_child(
    table: *const ddog_prof_MappingTable,
) -> ddog_prof_Status {
    let table = check!(unsafe { handle(table) });
    // SAFETY: the caller inherited the matching child preparation.
    unsafe { table.table.finish_fork() };
    ddog_prof_Status::Ok
}

/// Releases a handle. Null is ignored. Nothing can usefully fail here.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_MappingTable_drop(table: *mut ddog_prof_MappingTable) {
    if !table.is_null() {
        // SAFETY: a live handle from this library, dropped once.
        drop(unsafe { Box::from_raw(table) });
    }
}
