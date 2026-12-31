// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Location tables behind one set of C functions: `_new_forkable` (fork and thread safe, Unix
//! only), `_new_threaded` (thread safe only), `_new_local` (one owner, not thread safe).
//!
//! Every other function works on any kind.

use crate::args::{handle, into_handle, write_out};
use crate::function_table::ddog_prof_FunctionTable;
use crate::mapping_table::ddog_prof_MappingTable;
use crate::status::ddog_prof_Status;
use crate::table::{TableOps, boxed};
use crate::types::{ddog_prof_Location, ddog_prof_LocationIndex};
use alloc::boxed::Box;
#[cfg(unix)]
use core::ffi::{CStr, c_char};
#[cfg(unix)]
use libdd_profiling_ng::tables::MapSharedLocationTable;
use libdd_profiling_ng::tables::{
    Config, Function, Index, Intern, LocalLocationTable, Location, Mapping, Resolve,
    ThreadLocationTable,
};

/// Opaque: a table of locations of any kind.
pub struct ddog_prof_LocationTable {
    pub(crate) table: Box<dyn TableOps<Location>>,
}

fn new_handle<T: TableOps<Location> + 'static>(
    table: T,
    out: *mut *mut ddog_prof_LocationTable,
) -> ddog_prof_Status {
    let table = match boxed(table) {
        Ok(table) => table,
        Err(e) => return e,
    };
    let Some(handle) = into_handle(ddog_prof_LocationTable { table }) else {
        return ddog_prof_Status::OutOfMemory;
    };
    // SAFETY: the callers checked that `out` is writable.
    unsafe { out.write(handle) };
    ddog_prof_Status::Ok
}

/// Creates a location table that is safe from several threads **and** across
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
pub unsafe extern "C" fn ddog_prof_LocationTable_new_forkable(
    regions: u8,
    lock_dir: *const c_char,
    out: *mut *mut ddog_prof_LocationTable,
) -> ddog_prof_Status {
    // SAFETY: the caller's contract.
    if !unsafe { write_out(out, core::ptr::null_mut()) } || lock_dir.is_null() {
        return ddog_prof_Status::InvalidInput;
    }
    // SAFETY: non-null, and the caller promises it is NUL-terminated.
    let dir = unsafe { CStr::from_ptr(lock_dir) };
    match MapSharedLocationTable::new(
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

/// Creates a location table that is safe from several threads of **one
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
pub unsafe extern "C" fn ddog_prof_LocationTable_new_threaded(
    regions: u8,
    out: *mut *mut ddog_prof_LocationTable,
) -> ddog_prof_Status {
    // SAFETY: the caller's contract.
    if !unsafe { write_out(out, core::ptr::null_mut()) } {
        return ddog_prof_Status::InvalidInput;
    }
    match ThreadLocationTable::new(Config {
        regions,
        arena_bytes: 0,
    }) {
        Ok(table) => new_handle(table, out),
        Err(e) => e.into(),
    }
}

/// Creates a location table for one owner: **not thread safe**.
///
/// The caller serializes every call on this handle, and it cannot be cloned
/// (`ddog_prof_LocationTable_clone` returns `Unsupported`). `*out` is set to null on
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
pub unsafe extern "C" fn ddog_prof_LocationTable_new_local(
    out: *mut *mut ddog_prof_LocationTable,
) -> ddog_prof_Status {
    // SAFETY: the caller's contract.
    if !unsafe { write_out(out, core::ptr::null_mut()) } {
        return ddog_prof_Status::InvalidInput;
    }
    match LocalLocationTable::new() {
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
pub unsafe extern "C" fn ddog_prof_LocationTable_clone(
    table: *const ddog_prof_LocationTable,
    out: *mut *mut ddog_prof_LocationTable,
) -> ddog_prof_Status {
    // SAFETY: the caller's contract.
    if !unsafe { write_out(out, core::ptr::null_mut()) } {
        return ddog_prof_Status::InvalidInput;
    }
    let table = check!(unsafe { handle(table) });
    match table.table.try_clone() {
        Ok(clone) => {
            let Some(handle) = into_handle(ddog_prof_LocationTable { table: clone }) else {
                return ddog_prof_Status::OutOfMemory;
            };
            // SAFETY: `out` was checked writable above.
            unsafe { out.write(handle) };
            ddog_prof_Status::Ok
        }
        Err(e) => e,
    }
}

/// Interns a location. Thread safety depends on the kind.
///
/// Fails with `NotFound`, and interns nothing, if its function is not one
/// `functions` handed out or its mapping not one `mappings` handed out.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_LocationTable_intern(
    table: *const ddog_prof_LocationTable,
    functions: *const ddog_prof_FunctionTable,
    mappings: *const ddog_prof_MappingTable,
    location: *const ddog_prof_Location,
    out: *mut ddog_prof_LocationIndex,
) -> ddog_prof_Status {
    clear_out!(out, ddog_prof_LocationIndex(0));
    let table = check!(unsafe { handle(table) });
    let functions = check!(unsafe { handle(functions) });
    let mappings = check!(unsafe { handle(mappings) });
    let location = check!(unsafe { handle(location) });
    // SAFETY: `out` was checked writable above.
    unsafe {
        intern_location(
            &*table.table,
            &*functions.table,
            &*mappings.table,
            location,
            out,
        )
    }
}

/// Interns `location` into `table`, after checking its function and mapping
/// indices against their tables, and writes its index to `out`.
///
/// # Safety
///
/// `out` is valid for a write.
pub(crate) unsafe fn intern_location(
    table: &dyn Intern<Location>,
    functions: &dyn Resolve<Function>,
    mappings: &dyn Resolve<Mapping>,
    location: &ddog_prof_Location,
    out: *mut ddog_prof_LocationIndex,
) -> ddog_prof_Status {
    if !below(location.function.0, functions.len()) || !below(location.mapping.0, mappings.len()) {
        return ddog_prof_Status::NotFound;
    }
    let key = Location {
        mapping: Index::from_index(location.mapping.0),
        address: location.address,
        function: Index::from_index(location.function.0),
        line: location.line,
        column: location.column,
    };
    match table.intern(key) {
        Ok(index) => {
            // SAFETY: the caller's contract.
            unsafe { out.write(ddog_prof_LocationIndex(index.index())) };
            ddog_prof_Status::Ok
        }
        Err(e) => e.into(),
    }
}

/// Whether `index` is below a table's `len`: one the table handed out.
pub(crate) fn below(index: u32, len: usize) -> bool {
    usize::try_from(index).is_ok_and(|i| i < len)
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
pub unsafe extern "C" fn ddog_prof_LocationTable_prepare_fork(
    table: *const ddog_prof_LocationTable,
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
pub unsafe extern "C" fn ddog_prof_LocationTable_after_fork_parent(
    table: *const ddog_prof_LocationTable,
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
pub unsafe extern "C" fn ddog_prof_LocationTable_after_fork_child(
    table: *const ddog_prof_LocationTable,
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
pub unsafe extern "C" fn ddog_prof_LocationTable_drop(table: *mut ddog_prof_LocationTable) {
    if !table.is_null() {
        // SAFETY: a live handle from this library, dropped once.
        drop(unsafe { Box::from_raw(table) });
    }
}
