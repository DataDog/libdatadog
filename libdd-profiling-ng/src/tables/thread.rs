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
/// It is built from the same pieces as `MapSharedTable`, without what exists
/// for other processes: the mapping is private, and there is no process lock
/// or lock file. A writer that unwinds mid-insert is still recovered from. A
/// table that is still in use when the process forks is unsupported: the
/// child gets a copy, not a view of the parent's table. It is available on
/// every platform.
///
/// Handles, [`Self::try_clone`], [`Self::into_raw`] and dropping work as for
/// `MapSharedTable`.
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
    /// A new string table that also holds `reserved`. See
    /// `MapSharedStringTable::with_reserved`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidInput`] if `reserved` and `indices` differ in length or
    /// the table cannot hold `reserved`; otherwise as for [`Self::new`]. On
    /// error `indices` is all zeros.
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
    /// A new function table that also holds `reserved`. See
    /// `MapSharedStringTable::with_reserved`.
    ///
    /// # Errors
    ///
    /// As for [`ThreadTable::<str>::with_reserved`](ThreadTable::with_reserved).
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
