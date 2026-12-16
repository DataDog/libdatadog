// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Stack tables behind one set of C functions: `_new_forkable` (fork and thread safe, Unix only),
//! `_new_threaded` (thread safe only), `_new_local` (one owner, not thread safe).
//!
//! Every other function works on any kind.

use crate::args::{handle, into_handle, slice_arg, write_out};
use crate::function_table::ddog_prof_FunctionTable;
use crate::location_table::{below, ddog_prof_LocationTable};
use crate::status::ddog_prof_Status;
use crate::table::{TableOps, boxed};
use crate::types::{ddog_prof_Line, ddog_prof_LocationIndex, ddog_prof_StackIndex};
use alloc::boxed::Box;
#[cfg(unix)]
use core::ffi::{CStr, c_char};
use core::slice;
use libdd_profiling_ng::collections::alloc::Global;
use libdd_profiling_ng::collections::vec::TryVec;
#[cfg(unix)]
use libdd_profiling_ng::tables::MapSharedStackTable;
use libdd_profiling_ng::tables::{
    Config, Function, Index, Intern, LocalStackTable, Location, LocationIndex, Resolve,
    ThreadStackTable,
};

/// Opaque: a table of stacks of any kind.
pub struct ddog_prof_StackTable {
    pub(crate) table: Box<dyn TableOps<[LocationIndex]>>,
}

fn new_handle<T: TableOps<[LocationIndex]> + 'static>(
    table: T,
    out: *mut *mut ddog_prof_StackTable,
) -> ddog_prof_Status {
    let table = match boxed(table) {
        Ok(table) => table,
        Err(e) => return e,
    };
    let Some(handle) = into_handle(ddog_prof_StackTable { table }) else {
        return ddog_prof_Status::OutOfMemory;
    };
    // SAFETY: the callers checked that `out` is writable.
    unsafe { out.write(handle) };
    ddog_prof_Status::Ok
}

/// Creates a stack table that is safe from several threads **and** across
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
pub unsafe extern "C" fn ddog_prof_StackTable_new_forkable(
    regions: u8,
    arena_bytes: usize,
    lock_dir: *const c_char,
    out: *mut *mut ddog_prof_StackTable,
) -> ddog_prof_Status {
    // SAFETY: the caller's contract.
    if !unsafe { write_out(out, core::ptr::null_mut()) } || lock_dir.is_null() {
        return ddog_prof_Status::InvalidInput;
    }
    // SAFETY: non-null, and the caller promises it is NUL-terminated.
    let dir = unsafe { CStr::from_ptr(lock_dir) };
    match MapSharedStackTable::new(
        Config {
            regions,
            arena_bytes,
        },
        dir,
    ) {
        Ok(table) => new_handle(table, out),
        Err(e) => e.into(),
    }
}

/// Creates a stack table that is safe from several threads of **one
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
pub unsafe extern "C" fn ddog_prof_StackTable_new_threaded(
    regions: u8,
    arena_bytes: usize,
    out: *mut *mut ddog_prof_StackTable,
) -> ddog_prof_Status {
    // SAFETY: the caller's contract.
    if !unsafe { write_out(out, core::ptr::null_mut()) } {
        return ddog_prof_Status::InvalidInput;
    }
    match ThreadStackTable::new(Config {
        regions,
        arena_bytes,
    }) {
        Ok(table) => new_handle(table, out),
        Err(e) => e.into(),
    }
}

/// Creates a stack table for one owner: **not thread safe**.
///
/// The caller serializes every call on this handle, and it cannot be cloned
/// (`ddog_prof_StackTable_clone` returns `Unsupported`). `*out` is set to null on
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
pub unsafe extern "C" fn ddog_prof_StackTable_new_local(
    out: *mut *mut ddog_prof_StackTable,
) -> ddog_prof_Status {
    // SAFETY: the caller's contract.
    if !unsafe { write_out(out, core::ptr::null_mut()) } {
        return ddog_prof_Status::InvalidInput;
    }
    match LocalStackTable::new() {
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
pub unsafe extern "C" fn ddog_prof_StackTable_clone(
    table: *const ddog_prof_StackTable,
    out: *mut *mut ddog_prof_StackTable,
) -> ddog_prof_Status {
    // SAFETY: the caller's contract.
    if !unsafe { write_out(out, core::ptr::null_mut()) } {
        return ddog_prof_Status::InvalidInput;
    }
    let table = check!(unsafe { handle(table) });
    match table.table.try_clone() {
        Ok(clone) => {
            let Some(handle) = into_handle(ddog_prof_StackTable { table: clone }) else {
                return ddog_prof_Status::OutOfMemory;
            };
            // SAFETY: `out` was checked writable above.
            unsafe { out.write(handle) };
            ddog_prof_Status::Ok
        }
        Err(e) => e,
    }
}

/// Interns a stack: a list of indices into `locations`, leaf first. Thread
/// safety depends on the kind.
///
/// Fails with `NotFound`, and interns nothing, if an index is not one that
/// `locations` handed out.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_StackTable_intern(
    stacks: *const ddog_prof_StackTable,
    locations: *const ddog_prof_LocationTable,
    indices: *const ddog_prof_LocationIndex,
    len: usize,
    out: *mut ddog_prof_StackIndex,
) -> ddog_prof_Status {
    clear_out!(out, ddog_prof_StackIndex(0));
    let stacks = check!(unsafe { handle(stacks) });
    let locations = check!(unsafe { handle(locations) });
    let indices = check!(unsafe { location_indices(indices, len) });
    // SAFETY: the caller's contract.
    unsafe { intern_checked(&*stacks.table, &*locations.table, indices, out) }
}

/// A C array of location indices as the core's type.
///
/// # Safety
///
/// As [`slice_arg`].
pub(crate) unsafe fn location_indices<'a>(
    ptr: *const ddog_prof_LocationIndex,
    len: usize,
) -> Option<&'a [LocationIndex]> {
    let indices = unsafe { slice_arg(ptr, len) }?;
    // SAFETY: the layouts are asserted equal, and every bit pattern is a valid index.
    Some(unsafe { slice::from_raw_parts(indices.as_ptr().cast::<LocationIndex>(), indices.len()) })
}

/// Interns `indices` into `stacks` after checking each is an index `locations`
/// handed out, and writes the stack's index to `out`.
///
/// # Safety
///
/// `out` is valid for a write.
pub(crate) unsafe fn intern_checked(
    stacks: &dyn Intern<[LocationIndex]>,
    locations: &dyn Resolve<Location>,
    indices: &[LocationIndex],
    out: *mut ddog_prof_StackIndex,
) -> ddog_prof_Status {
    // The count never shrinks, so one load covers every index.
    let count = locations.len();
    if !indices.iter().all(|i| below(i.index(), count)) {
        return ddog_prof_Status::NotFound;
    }
    match stacks.intern(indices) {
        Ok(index) => {
            // SAFETY: the caller's contract.
            unsafe { out.write(ddog_prof_StackIndex(index.index())) };
            ddog_prof_Status::Ok
        }
        Err(e) => e.into(),
    }
}

/// Interns a stack given as `(function, line)` pairs, leaf first.
///
/// Each pair becomes a location with no mapping
/// and no address, interned into `locations`, and then the stack of
/// those is interned into `stacks`. Equal stacks get the same index however
/// they were passed.
///
/// Fails with `NotFound`, and interns nothing, if a function is not one
/// `functions` handed out. On other errors, including `Busy`, some or all
/// locations may remain interned, but no stack index is returned.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_StackTable_intern_function_lines(
    stacks: *const ddog_prof_StackTable,
    locations: *const ddog_prof_LocationTable,
    functions: *const ddog_prof_FunctionTable,
    pairs: *const ddog_prof_Line,
    len: usize,
    out: *mut ddog_prof_StackIndex,
) -> ddog_prof_Status {
    clear_out!(out, ddog_prof_StackIndex(0));
    let stacks = check!(unsafe { handle(stacks) });
    let locations = check!(unsafe { handle(locations) });
    let functions = check!(unsafe { handle(functions) });
    let pairs = check!(unsafe { slice_arg(pairs, len) });
    // SAFETY: `out` was checked writable above.
    unsafe {
        intern_function_lines(
            &*stacks.table,
            &*locations.table,
            &*functions.table,
            pairs,
            out,
        )
    }
}

/// Interns each `(function, line)` pair as a location into `locations`, then
/// the stack of them into `stacks`, and writes the stack's index to `out`.
/// Every function must be one `functions` handed out.
///
/// # Safety
///
/// `out` is valid for a write.
pub(crate) unsafe fn intern_function_lines(
    stacks: &dyn Intern<[LocationIndex]>,
    locations: &dyn Intern<Location>,
    functions: &dyn Resolve<Function>,
    pairs: &[ddog_prof_Line],
    out: *mut ddog_prof_StackIndex,
) -> ddog_prof_Status {
    // The count never shrinks, so one load covers every function.
    let count = functions.len();
    if !pairs.iter().all(|pair| below(pair.function.0, count)) {
        return ddog_prof_Status::NotFound;
    }
    // Every location first, then the locations in one call, so a table that
    // locks takes its locks once for the stack rather than once per frame.
    let Ok(mut keys) = TryVec::<Location, Global>::try_with_capacity_in(pairs.len(), Global) else {
        return ddog_prof_Status::OutOfMemory;
    };
    for pair in pairs {
        // Capacity for every pair was reserved above.
        let _ = keys.push_within_capacity(Location {
            mapping: Index::ZERO,
            address: 0,
            function: Index::from_index(pair.function.0),
            line: pair.line,
            column: 0,
        });
    }
    let mut indices = TryVec::<LocationIndex, Global>::new_in(Global);
    if indices
        .try_resize(pairs.len(), &LocationIndex::ZERO)
        .is_err()
    {
        return ddog_prof_Status::OutOfMemory;
    }
    if let Err(e) = locations.intern_slice(&keys, &mut indices) {
        return e.into();
    }
    match stacks.intern(indices.as_slice()) {
        Ok(index) => {
            // SAFETY: the caller's contract.
            unsafe { out.write(ddog_prof_StackIndex(index.index())) };
            ddog_prof_Status::Ok
        }
        Err(e) => e.into(),
    }
}

/// The location indices of a stack. The array stays valid until the table is
/// destroyed (every kind is append-only).
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_StackTable_resolve(
    table: *const ddog_prof_StackTable,
    index: ddog_prof_StackIndex,
    out_ptr: *mut *const ddog_prof_LocationIndex,
    out_len: *mut usize,
) -> ddog_prof_Status {
    clear_out!(out_ptr, core::ptr::null());
    clear_out!(out_len, 0);
    let table = check!(unsafe { handle(table) });
    let Some(stack) =
        Resolve::<[LocationIndex]>::resolve(&*table.table, Index::from_index(index.0))
    else {
        return ddog_prof_Status::NotFound;
    };
    // SAFETY: both out-parameters were checked writable above.
    unsafe {
        out_ptr.write(stack.as_ptr().cast());
        out_len.write(stack.len());
    }
    ddog_prof_Status::Ok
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
pub unsafe extern "C" fn ddog_prof_StackTable_prepare_fork(
    table: *const ddog_prof_StackTable,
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
pub unsafe extern "C" fn ddog_prof_StackTable_after_fork_parent(
    table: *const ddog_prof_StackTable,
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
pub unsafe extern "C" fn ddog_prof_StackTable_after_fork_child(
    table: *const ddog_prof_StackTable,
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
pub unsafe extern "C" fn ddog_prof_StackTable_drop(table: *mut ddog_prof_StackTable) {
    if !table.is_null() {
        // SAFETY: a live handle from this library, dropped once.
        drop(unsafe { Box::from_raw(table) });
    }
}
