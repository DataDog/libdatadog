// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! What the C functions need of a table, whatever its record and its kind.
//!
//! Each kind of table is its own type with its own implementation; the C
//! handle holds a boxed trait object, so no function matches on a kind.

use crate::args::try_box;
use crate::status::ddog_prof_Status;
use alloc::boxed::Box;
#[cfg(unix)]
use libdd_profiling_ng::tables::MapSharedTable;
use libdd_profiling_ng::tables::{
    Intern, LocalStackTable, LocalStringTable, LocalTable, LocationIndex, Record, ThreadTable,
};

/// A table of `R`, of any kind.
///
/// `Send` is required because a profile moves between threads, and so does
/// every table it owns. `Sync` is not: a local table has none.
pub trait TableOps<R: Record + ?Sized + 'static>: Intern<R> + Send {
    /// Another handle to the same table, or [`ddog_prof_Status::Unsupported`]
    /// when the table has nothing to count (a local table).
    fn try_clone(&self) -> Result<Box<dyn TableOps<R>>, ddog_prof_Status>;

    /// Takes the table's thread lock for a `fork`. Kinds with no lock to
    /// hold do nothing.
    fn prepare_fork(&self) {}

    /// Releases what [`Self::prepare_fork`] took, in the parent and in the
    /// child. Preparing twice takes the lock once, and only the first finish
    /// after a prepare releases it, so neither can deadlock or double-release.
    fn finish_fork(&self) {}
}

/// Fork and thread safe.
#[cfg(unix)]
impl<R: Record + ?Sized + 'static> TableOps<R> for MapSharedTable<R> {
    fn try_clone(&self) -> Result<Box<dyn TableOps<R>>, ddog_prof_Status> {
        let clone = Self::try_clone(self).map_err(ddog_prof_Status::from)?;
        let boxed: Box<dyn TableOps<R>> =
            try_box(clone).map_err(|_| ddog_prof_Status::OutOfMemory)?;
        Ok(boxed)
    }

    fn prepare_fork(&self) {
        self.prepare_fork_unguarded();
    }

    fn finish_fork(&self) {
        Self::finish_fork(self);
    }
}

/// Thread safe only. A forked child gets a copy, so the thread lock must be
/// held across `fork` like the fork-safe kind's.
impl<R: Record + ?Sized + 'static> TableOps<R> for ThreadTable<R> {
    fn try_clone(&self) -> Result<Box<dyn TableOps<R>>, ddog_prof_Status> {
        let clone = Self::try_clone(self).map_err(ddog_prof_Status::from)?;
        let boxed: Box<dyn TableOps<R>> =
            try_box(clone).map_err(|_| ddog_prof_Status::OutOfMemory)?;
        Ok(boxed)
    }

    #[cfg(unix)]
    fn prepare_fork(&self) {
        self.prepare_fork_unguarded();
    }

    #[cfg(unix)]
    fn finish_fork(&self) {
        Self::finish_fork(self);
    }
}

/// Local: one owner, no thread safety, no refcount.
impl TableOps<str> for LocalStringTable {
    fn try_clone(&self) -> Result<Box<dyn TableOps<str>>, ddog_prof_Status> {
        Err(ddog_prof_Status::Unsupported)
    }
}

/// Local: one owner, no thread safety, no refcount.
impl TableOps<[LocationIndex]> for LocalStackTable {
    fn try_clone(&self) -> Result<Box<dyn TableOps<[LocationIndex]>>, ddog_prof_Status> {
        Err(ddog_prof_Status::Unsupported)
    }
}

/// Local: one owner, no thread safety, no refcount.
impl<R: Record + Copy + Eq + core::hash::Hash + Send + 'static> TableOps<R> for LocalTable<R>
where
    Self: Intern<R>,
{
    fn try_clone(&self) -> Result<Box<dyn TableOps<R>>, ddog_prof_Status> {
        Err(ddog_prof_Status::Unsupported)
    }
}

/// Boxes a table as the trait object a handle holds. Both allocations are
/// fallible.
pub fn boxed<R, T>(table: T) -> Result<Box<dyn TableOps<R>>, ddog_prof_Status>
where
    R: Record + ?Sized + 'static,
    T: TableOps<R> + 'static,
{
    let table: Box<dyn TableOps<R>> = try_box(table).map_err(|_| ddog_prof_Status::OutOfMemory)?;
    Ok(table)
}
