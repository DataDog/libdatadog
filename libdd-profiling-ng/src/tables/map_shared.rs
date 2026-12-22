// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! [`MapSharedTable`]: the table that is safe from several threads and shared
//! with forked children.

use super::{
    Config, Error, Function, FunctionIndex, Handle, Index, Location, LocationIndex, Mapping,
    ProcessLock, Record, StringIndex,
};
use core::ffi::CStr;
use core::fmt;
use core::ptr::NonNull;

/// Interned UTF-8 strings, stored in an arena, shared with forked children.
#[cfg(unix)]
pub type MapSharedStringTable = MapSharedTable<str>;

#[cfg(unix)]
impl MapSharedTable<str> {
    /// A new string table that also holds `reserved`, such as placeholders a
    /// runtime uses when interning fails later: `indices[i]` gets `reserved[i]`'s
    /// index. They are interned while the table is private, so this cannot be
    /// busy.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidInput`] if `reserved` and `indices` differ in length or
    /// a string exceeds 65,535 bytes. [`Error::Full`] if the table runs out of
    /// indices or arena space. Otherwise as for [`Self::new`]. Ignore `indices`
    /// on error.
    pub fn with_reserved<S: AsRef<str>>(
        config: Config,
        lock_dir: &CStr,
        reserved: &[S],
        indices: &mut [StringIndex],
    ) -> Result<Self, Error> {
        Handle::with_reserved_by(
            config,
            ProcessLock::new(lock_dir)?,
            true,
            reserved,
            indices,
            |s| s.as_ref(),
        )
        .map(Self)
    }
}
/// Interned functions, stored inline in the slot table, shared with forked
/// children.
#[cfg(unix)]
pub type MapSharedFunctionTable = MapSharedTable<Function>;
/// Memory mappings, stored inline in the slot table, shared with forked children.
#[cfg(unix)]
pub type MapSharedMappingTable = MapSharedTable<Mapping>;
/// Locations, stored inline in the slot table, shared with forked children.
#[cfg(unix)]
pub type MapSharedLocationTable = MapSharedTable<Location>;
/// Stacks, as lists of locations in an arena, shared with forked children.
#[cfg(unix)]
pub type MapSharedStackTable = MapSharedTable<[LocationIndex]>;

#[cfg(unix)]
impl MapSharedTable<Function> {
    /// A new function table that also holds `reserved`: `indices[i]` gets
    /// `reserved[i]`'s index. See [`MapSharedStringTable::with_reserved`].
    ///
    /// # Errors
    ///
    /// [`Error::InvalidInput`] if `reserved` and `indices` differ in length.
    /// [`Error::Full`] if the table runs out of indices. Otherwise as for
    /// [`Self::new`]. Ignore `indices` on error.
    pub fn with_reserved(
        config: Config,
        lock_dir: &CStr,
        reserved: &[Function],
        indices: &mut [FunctionIndex],
    ) -> Result<Self, Error> {
        Handle::with_reserved_by(
            config,
            ProcessLock::new(lock_dir)?,
            true,
            reserved,
            indices,
            |&f| f,
        )
        .map(Self)
    }
}

/// An append-only table that interns values of `R` and hands out dense indices,
/// shared between threads **and between forked processes**. See the [module
/// documentation](super).
///
/// Children forked after the table is created see every later insert, and
/// indices agree across the whole process tree. Writers take a thread lock and a
/// process lock, and a process that dies mid-insert is recovered from. Hold
/// [`Self::prepare_fork`] across `fork`. Use [`ThreadTable`](super::ThreadTable) when nothing
/// forks.
///
/// This is a handle, counted per process: [`Self::try_clone`] adds one, and
/// dropping a handle removes it. The last handle in a process unmaps that
/// process's view; other processes keep theirs.
///
/// Dropping unmaps memory, so this type must not live in a `static` or a
/// thread-local of this crate's own. C callers hold the raw pointer from
/// [`Self::into_raw`] instead, which has no destructor.
#[cfg(unix)]
#[repr(transparent)]
pub struct MapSharedTable<R: Record + ?Sized>(Handle<R>);

#[cfg(unix)]
impl<R: Record + ?Sized> MapSharedTable<R> {
    /// Reserves and creates a table holding only the zero value, at index 0.
    ///
    /// `lock_dir` is a nonempty path to the directory where the process lock
    /// file is created and immediately unlinked. The table never looks at
    /// environment variables such as `TMPDIR`; the caller decides.
    ///
    /// # Errors
    ///
    /// See [`Error`].
    pub fn new(config: Config, lock_dir: &CStr) -> Result<Self, Error> {
        Handle::new(config, ProcessLock::new(lock_dir)?, true).map(Self)
    }

    table_methods!();
}

#[cfg(unix)]
impl<R: Record + ?Sized> fmt::Debug for MapSharedTable<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
