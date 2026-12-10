// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! [`MapSharedTable`]: the table that is safe from several threads and shared
//! with forked children.

use super::{
    Config, Error, Function, FunctionIndex, Handle, Index, Location, LocationIndex, Mapping,
    ProcessLock, Record, SpinLockGuard, StringIndex,
};
use core::ffi::CStr;
use core::fmt;
use core::marker::PhantomData;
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
    /// the table cannot hold `reserved`; otherwise as for [`Self::new`]. On
    /// error `indices` is all zeros.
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
    /// As for [`MapSharedStringTable::with_reserved`].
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
    /// `lock_dir` is where the process lock file is created and immediately
    /// unlinked. The table never looks at environment variables such as
    /// `TMPDIR`; the caller decides.
    ///
    /// # Errors
    ///
    /// See [`Error`].
    pub fn new(config: Config, lock_dir: &CStr) -> Result<Self, Error> {
        Handle::new(config, ProcessLock::new(lock_dir)?, true).map(Self)
    }

    table_methods!();

    /// Takes this process's thread lock before a `fork`, waiting for it.
    /// Hold the guard across `fork`, then finish it in both the parent and
    /// the child before using the table; finish it in the parent even if
    /// `fork` fails.
    ///
    /// Without this, a child forked while another thread holds the thread
    /// lock would inherit it held, with no thread to release it. The process
    /// lock needs no such care: a child does not inherit record locks.
    ///
    /// With several tables, prepare them in a consistent order. Do not call
    /// this from a thread that is inside an operation on the same table.
    pub fn prepare_fork(&self) -> ForkGuard<'_> {
        self.0.prepare_fork()
    }

    /// [`Self::prepare_fork`] for callers without a guard (FFI): takes this
    /// process's thread lock and keeps it held until [`Self::finish_fork`].
    ///
    /// Preparing again before finishing does nothing, so reaching one table
    /// through several handles is safe. Do not mix it with
    /// [`Self::prepare_fork`] on the same table: that one waits for the lock.
    pub fn prepare_fork_unguarded(&self) {
        self.0.prepare_fork_unguarded();
    }

    /// Releases the thread lock taken by [`Self::prepare_fork_unguarded`]:
    /// call it in the parent and in the child after `fork`. Only the first
    /// call after a prepare does anything.
    pub fn finish_fork(&self) {
        self.0.finish_fork();
    }
}

#[cfg(unix)]
impl<R: Record + ?Sized> fmt::Debug for MapSharedTable<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Holds a table's thread lock across a `fork`. See
/// [`MapSharedTable::prepare_fork`].
#[cfg(unix)]
#[must_use = "hold this across fork, then finish it in both processes"]
pub struct ForkGuard<'t> {
    pub(super) _thread_lock: SpinLockGuard<'t>,
    pub(super) _not_send: PhantomData<*mut ()>,
}

#[cfg(unix)]
impl ForkGuard<'_> {
    /// Releases this process's thread lock.
    pub fn finish(self) {}
}

#[cfg(unix)]
impl fmt::Debug for ForkGuard<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ForkGuard")
    }
}
