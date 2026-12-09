// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Interning as traits, so a profile can use any table: an [`MapSharedTable`]
//! shared between threads and processes, or a runtime's own table that skips
//! the locking it already does elsewhere.
//!
//! Both traits are dyn-compatible. A caller that can't use generics, such as
//! an FFI, picks one concrete type, `&dyn Intern<str>` or
//! `Box<dyn Intern<str>>`, and the table behind it is chosen at runtime.

#[cfg(unix)]
use super::MapSharedTable;
use super::{Error, Index, Record, ThreadTable};

/// Read access to interned values of `R`.
pub trait Resolve<R: Record + ?Sized> {
    /// The value with index `index`, if there is one.
    fn resolve(&self, index: Index<R>) -> Option<R::Key<'_>>;

    /// The number of indices handed out, including index 0. Every index below
    /// it resolves. It may grow, even between two calls on one thread when the
    /// table is shared, but never shrinks.
    fn len(&self) -> usize;

    /// Always false: every table holds its record's empty value at index 0.
    fn is_empty(&self) -> bool {
        false
    }
}

/// Interning values of `R`: equal values get the same index, and resolving the
/// index gives the value back.
///
/// It takes `&self`, like [`MapSharedTable`], so a table can be shared while
/// profiles hold it; a table that isn't `Sync` simply isn't shared between
/// threads.
pub trait Intern<R: Record + ?Sized>: Resolve<R> {
    /// The index of `key`, adding it if it's new.
    ///
    /// # Errors
    ///
    /// See [`Error`]. A failure leaves the table unchanged.
    fn intern(&self, key: R::Key<'_>) -> Result<Index<R>, Error>;

    /// Interns `keys` in order, writing each one's index to the same position
    /// of `out`. A table that locks may take its locks once for the whole
    /// slice; by default, each key is interned on its own.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidInput`] if the slices differ in length; otherwise as
    /// for [`Self::intern`]. On an error the keys before the failing one may
    /// have been added, and `out` holds no meaningful indices.
    fn intern_slice(&self, keys: &[R::Key<'_>], out: &mut [Index<R>]) -> Result<(), Error> {
        if keys.len() != out.len() {
            return Err(Error::InvalidInput);
        }
        for (&key, slot) in keys.iter().zip(out.iter_mut()) {
            *slot = self.intern(key)?;
        }
        Ok(())
    }
}

#[cfg(unix)]
impl<R: Record + ?Sized> Resolve<R> for MapSharedTable<R> {
    fn resolve(&self, index: Index<R>) -> Option<R::Key<'_>> {
        Self::resolve(self, index)
    }

    fn len(&self) -> usize {
        Self::len(self)
    }
}

#[cfg(unix)]
impl<R: Record + ?Sized> Intern<R> for MapSharedTable<R> {
    fn intern(&self, key: R::Key<'_>) -> Result<Index<R>, Error> {
        Self::intern(self, key)
    }

    fn intern_slice(&self, keys: &[R::Key<'_>], out: &mut [Index<R>]) -> Result<(), Error> {
        Self::intern_slice(self, keys, out)
    }
}

impl<R: Record + ?Sized> Resolve<R> for ThreadTable<R> {
    fn resolve(&self, index: Index<R>) -> Option<R::Key<'_>> {
        Self::resolve(self, index)
    }

    fn len(&self) -> usize {
        Self::len(self)
    }
}

impl<R: Record + ?Sized> Intern<R> for ThreadTable<R> {
    fn intern(&self, key: R::Key<'_>) -> Result<Index<R>, Error> {
        Self::intern(self, key)
    }

    fn intern_slice(&self, keys: &[R::Key<'_>], out: &mut [Index<R>]) -> Result<(), Error> {
        Self::intern_slice(self, keys, out)
    }
}

impl<R: Record + ?Sized, T: Resolve<R> + ?Sized> Resolve<R> for &T {
    fn resolve(&self, index: Index<R>) -> Option<R::Key<'_>> {
        T::resolve(self, index)
    }

    fn len(&self) -> usize {
        T::len(self)
    }
}

impl<R: Record + ?Sized, T: Intern<R> + ?Sized> Intern<R> for &T {
    fn intern(&self, key: R::Key<'_>) -> Result<Index<R>, Error> {
        T::intern(self, key)
    }

    fn intern_slice(&self, keys: &[R::Key<'_>], out: &mut [Index<R>]) -> Result<(), Error> {
        T::intern_slice(self, keys, out)
    }
}

#[cfg(any(test, feature = "alloc"))]
impl<R: Record + ?Sized, T: Resolve<R> + ?Sized> Resolve<R> for rust_alloc::boxed::Box<T> {
    fn resolve(&self, index: Index<R>) -> Option<R::Key<'_>> {
        T::resolve(self, index)
    }

    fn len(&self) -> usize {
        T::len(self)
    }
}

#[cfg(any(test, feature = "alloc"))]
impl<R: Record + ?Sized, T: Intern<R> + ?Sized> Intern<R> for rust_alloc::boxed::Box<T> {
    fn intern(&self, key: R::Key<'_>) -> Result<Index<R>, Error> {
        T::intern(self, key)
    }

    fn intern_slice(&self, keys: &[R::Key<'_>], out: &mut [Index<R>]) -> Result<(), Error> {
        T::intern_slice(self, keys, out)
    }
}
