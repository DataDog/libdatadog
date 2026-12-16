// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! [`ThreadTable`]: the table that is safe from several threads of one
//! process, on every platform.

use super::{
    Config, Error, Function, FunctionIndex, Handle, Index, Location, LocationIndex, Mapping,
    ProcessLock, Record, StringIndex,
};
use core::fmt;
use core::ptr::NonNull;

/// An append-only table that interns values of `R` and hands out dense indices,
/// shared between the threads of **one process**. See the [module
/// documentation](super).
///
/// The mapping is private and there is no process lock or lock file, so it
/// is available on every platform. A writer that unwinds mid-insert is still
/// recovered from.
///
/// Handles are counted per process: [`Self::try_clone`] makes another, the
/// last one dropped unmaps this process's view, and [`Self::into_raw`] and
/// [`Self::from_raw`] carry one through FFI.
#[cfg_attr(
    unix,
    doc = "\nA forked child gets a copy, not a view of the parent's table; take the thread lock around `fork` with [`Self::prepare_fork`] so no writer is mid-insert."
)]
#[repr(transparent)]
pub struct ThreadTable<R: Record + ?Sized>(Handle<R>);

impl<R: Record + ?Sized> ThreadTable<R> {
    /// Reserves and creates a table holding only the zero value, at index 0.
    ///
    /// # Errors
    ///
    /// See [`Error`].
    pub fn new(config: Config) -> Result<Self, Error> {
        Handle::new(config, ProcessLock::none(), false).map(Self)
    }

    table_methods!();
}

impl<R: Record + ?Sized> fmt::Debug for ThreadTable<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Interned UTF-8 strings of one process's threads, stored in an arena.
pub type ThreadStringTable = ThreadTable<str>;
/// Interned functions of one process's threads, stored inline in the slot table.
pub type ThreadFunctionTable = ThreadTable<Function>;
/// Memory mappings of one process's threads, stored inline in the slot table.
pub type ThreadMappingTable = ThreadTable<Mapping>;
/// Locations of one process's threads, stored inline in the slot table.
pub type ThreadLocationTable = ThreadTable<Location>;
/// Stacks of one process's threads, as lists of locations in an arena.
pub type ThreadStackTable = ThreadTable<[LocationIndex]>;

impl ThreadTable<str> {
    /// A new string table that also holds `reserved`, such as placeholders a
    /// runtime uses when interning fails later: `indices[i]` gets
    /// `reserved[i]`'s index. They are interned while the table is private,
    /// so this cannot be busy.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidInput`] if `reserved` and `indices` differ in length or
    /// a string exceeds 65,535 bytes. [`Error::Full`] if the table runs out of
    /// indices or arena space. Otherwise as for [`Self::new`]. On error,
    /// `indices` is all zeros.
    pub fn with_reserved<S: AsRef<str>>(
        config: Config,
        reserved: &[S],
        indices: &mut [StringIndex],
    ) -> Result<Self, Error> {
        Handle::with_reserved_by(config, ProcessLock::none(), false, reserved, indices, |s| {
            s.as_ref()
        })
        .map(Self)
    }
}

impl ThreadTable<Function> {
    /// A new function table that also holds `reserved`: `indices[i]` gets
    /// `reserved[i]`'s index, as for
    /// [`ThreadTable::<str>::with_reserved`](ThreadTable::with_reserved).
    ///
    /// # Errors
    ///
    /// [`Error::InvalidInput`] if `reserved` and `indices` differ in length.
    /// [`Error::Full`] if the table runs out of indices. Otherwise as for
    /// [`Self::new`]. On error, `indices` is all zeros.
    pub fn with_reserved(
        config: Config,
        reserved: &[Function],
        indices: &mut [FunctionIndex],
    ) -> Result<Self, Error> {
        Handle::with_reserved_by(
            config,
            ProcessLock::none(),
            false,
            reserved,
            indices,
            |&f| f,
        )
        .map(Self)
    }
}
