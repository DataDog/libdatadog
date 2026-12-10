// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Tables for one owner: no locks, no atomics, no reservation.
//!
//! [`LocalStringTable`], [`LocalStackTable`] and the [`LocalTable`]s of
//! functions, mappings and locations have the same indices and the same
//! behavior as the tables that share memory, so a profile can use any of
//! them. What they give up is sharing: they are `Send` but not `Sync`, they
//! cannot be cloned, and they need no `fork` care, since a child simply gets
//! its own copy.
//!
//! They are the tables a profile owns outright. When the profile is dropped,
//! its tables go with it.

use super::{
    Error, Function, FunctionIndex, Index, Intern, Location, LocationIndex, MAX_INDICES, Mapping,
    Record, Resolve, StackIndex, StringIndex, with_reserved_in,
};
use crate::collections::alloc::Global;
use crate::collections::index_set::IndexSet;
use crate::collections::vec::TryVec;
use core::cell::UnsafeCell;
use core::fmt;
use core::hash::Hash;

/// The longest string, as in the tables that store strings in an arena: one
/// record's length is 16 bits.
const MAX_LEN: usize = 65_535;

/// Lists of `T` for a single owner, in index order, with the empty list at
/// index 0. What both local tables are made of.
///
/// Every method takes `&self`, like the other tables, so one trait serves
/// them all. The single-owner contract is the caller's: a table is used by
/// one thread at a time (it is not `Sync`, so safe Rust enforces that), and
/// never re-entered. A re-entrant `intern` is reported as [`Error::Busy`] in
/// debug builds.
struct Slices<T: Copy + Eq + Hash + 'static> {
    /// Entries are never removed or changed, so the items a returned slice
    /// points at stay where they are while the table grows: only the entry
    /// list moves, not each entry's own allocation.
    entries: UnsafeCell<IndexSet<TryVec<T, Global>, Global>>,
    #[cfg(debug_assertions)]
    busy: core::cell::Cell<bool>,
}

impl<T: Copy + Eq + Hash + 'static> Slices<T> {
    /// A table holding only the empty list, at index 0.
    fn new() -> Result<Self, Error> {
        let table = Self {
            entries: UnsafeCell::new(IndexSet::new_in(Global)),
            #[cfg(debug_assertions)]
            busy: core::cell::Cell::new(false),
        };
        match table.intern(&[]) {
            Ok(0) => Ok(table),
            _ => Err(Error::OutOfMemory),
        }
    }

    /// The index of `items`, adding it if it is new.
    fn intern(&self, items: &[T]) -> Result<u32, Error> {
        #[cfg(debug_assertions)]
        let _busy = BusyGuard::enter(&self.busy)?;
        // SAFETY: the table is not `Sync`, so this thread is the only one in
        // it, and nothing re-enters (checked above in debug builds). No
        // reference into the set outlives this call: `resolve` hands out
        // items owned by an entry, not the set itself.
        let entries = unsafe { &mut *self.entries.get() };
        let index = if let Some(index) = entries.get_index_of(items) {
            index
        } else {
            if entries.len() >= MAX_INDICES {
                return Err(Error::Full);
            }
            let mut owned = TryVec::try_with_capacity_in(items.len(), Global)
                .map_err(|_| Error::OutOfMemory)?;
            owned
                .try_extend_from_slice(items)
                .map_err(|_| Error::OutOfMemory)?;
            entries.try_insert(owned).map_err(|_| Error::OutOfMemory)?.0
        };
        u32::try_from(index).map_err(|_| Error::Full)
    }

    /// The items at `index`, valid until the table is dropped, however many
    /// lists are added.
    fn resolve(&self, index: u32) -> Option<&[T]> {
        let index = usize::try_from(index).ok()?;
        // SAFETY: shared access to the set for this call only, by the one
        // thread in the table.
        let entries = unsafe { &*self.entries.get() };
        let items: &TryVec<T, Global> = entries.get_index(index)?;
        let slice: *const [T] = items.as_slice();
        // SAFETY: the entry owns these items and is never changed or removed,
        // so they outlive `&self` even if a later `intern` moves the entry
        // itself.
        Some(unsafe { &*slice })
    }

    fn len(&self) -> usize {
        // SAFETY: as for `resolve`.
        unsafe { &*self.entries.get() }.len()
    }
}

/// Interned UTF-8 strings for a single owner: no locks, `Send` but not `Sync`,
/// and never cloned, since a profile owns it outright.
pub struct LocalStringTable {
    slices: Slices<u8>,
}

impl LocalStringTable {
    /// A table holding only the empty string, at index 0.
    ///
    /// # Errors
    ///
    /// [`Error::OutOfMemory`] if the empty string's entry cannot be
    /// allocated.
    pub fn new() -> Result<Self, Error> {
        Ok(Self {
            slices: Slices::new()?,
        })
    }

    /// A new table that also holds `reserved`, such as placeholders a runtime
    /// uses when interning fails later: `indices[i]` gets `reserved[i]`'s
    /// index. Like the other tables' `with_reserved`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidInput`] if `reserved` and `indices` differ in length
    /// or a string is too long; otherwise as for [`Self::new`]. On error
    /// `indices` is all zeros.
    pub fn with_reserved<S: AsRef<str>>(
        reserved: &[S],
        indices: &mut [StringIndex],
    ) -> Result<Self, Error> {
        with_reserved_in(Self::new, Self::intern, reserved, indices, |s| s.as_ref())
    }

    /// Returns the index of `s`, adding it if it is new.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidInput`] for more than 65,535 bytes,
    /// [`Error::Full`] when the table holds as many strings as indices
    /// allow, and [`Error::OutOfMemory`]. The table is unchanged.
    pub fn intern(&self, s: &str) -> Result<StringIndex, Error> {
        if s.len() > MAX_LEN {
            return Err(Error::InvalidInput);
        }
        self.slices.intern(s.as_bytes()).map(Index::from_index)
    }

    /// The string with index `index`, or `None` if there is none. The bytes stay
    /// valid until the table is dropped, however many strings are added.
    #[must_use]
    pub fn resolve(&self, index: StringIndex) -> Option<&str> {
        // SAFETY: the entry came from a `&str`, so it is UTF-8.
        self.slices
            .resolve(index.index())
            .map(|bytes| unsafe { core::str::from_utf8_unchecked(bytes) })
    }

    /// The number of strings, including the empty one.
    #[must_use]
    pub fn len(&self) -> usize {
        self.slices.len()
    }

    /// Always false: every table holds the empty string.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl fmt::Debug for LocalStringTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalStringTable")
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

impl Resolve<str> for LocalStringTable {
    fn resolve(&self, index: Index<str>) -> Option<&str> {
        Self::resolve(self, index)
    }

    fn len(&self) -> usize {
        Self::len(self)
    }
}

impl Intern<str> for LocalStringTable {
    fn intern(&self, key: &str) -> Result<Index<str>, Error> {
        Self::intern(self, key)
    }
}

/// Interned stacks, lists of locations, for a single owner: no locks, `Send`
/// but not `Sync`, and never cloned, since a profile owns it outright.
pub struct LocalStackTable {
    slices: Slices<LocationIndex>,
}

impl LocalStackTable {
    /// A table holding only the empty stack, at index 0.
    ///
    /// # Errors
    ///
    /// [`Error::OutOfMemory`] if the empty stack's entry cannot be allocated.
    pub fn new() -> Result<Self, Error> {
        Ok(Self {
            slices: Slices::new()?,
        })
    }

    /// Returns the index of `stack`, adding it if it is new.
    ///
    /// # Errors
    ///
    /// [`Error::Full`] when the table holds as many stacks as indices allow,
    /// and [`Error::OutOfMemory`]. The table is unchanged.
    pub fn intern(&self, stack: &[LocationIndex]) -> Result<StackIndex, Error> {
        self.slices.intern(stack).map(Index::from_index)
    }

    /// The stack with index `index`, or `None` if there is none. The slice
    /// stays valid until the table is dropped, however many stacks are added.
    #[must_use]
    pub fn resolve(&self, index: StackIndex) -> Option<&[LocationIndex]> {
        self.slices.resolve(index.index())
    }

    /// The number of stacks, including the empty one.
    #[must_use]
    pub fn len(&self) -> usize {
        self.slices.len()
    }

    /// Always false: every table holds the empty stack.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl fmt::Debug for LocalStackTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalStackTable")
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

impl Resolve<[LocationIndex]> for LocalStackTable {
    fn resolve(&self, index: StackIndex) -> Option<&[LocationIndex]> {
        Self::resolve(self, index)
    }

    fn len(&self) -> usize {
        Self::len(self)
    }
}

impl Intern<[LocationIndex]> for LocalStackTable {
    fn intern(&self, key: &[LocationIndex]) -> Result<StackIndex, Error> {
        Self::intern(self, key)
    }
}

/// Interned fixed-size records (functions, mappings or locations) for a
/// single owner.
///
/// No locks, `Send` but not `Sync`, and never cloned, since a profile owns it
/// outright. Use it through [`LocalFunctionTable`], [`LocalMappingTable`] or
/// [`LocalLocationTable`].
pub struct LocalTable<T: Copy + Eq + Hash + 'static> {
    values: UnsafeCell<IndexSet<T, Global>>,
    #[cfg(debug_assertions)]
    busy: core::cell::Cell<bool>,
}

/// Interned functions for a single owner.
pub type LocalFunctionTable = LocalTable<Function>;
/// Memory mappings for a single owner.
pub type LocalMappingTable = LocalTable<Mapping>;
/// Locations for a single owner.
pub type LocalLocationTable = LocalTable<Location>;

impl<T: Copy + Eq + Hash + 'static> LocalTable<T> {
    /// A table holding only `zero`, at index 0.
    fn with_zero(zero: T) -> Result<Self, Error> {
        let table = Self {
            values: UnsafeCell::new(IndexSet::new_in(Global)),
            #[cfg(debug_assertions)]
            busy: core::cell::Cell::new(false),
        };
        match table.intern_value(zero) {
            Ok(0) => Ok(table),
            _ => Err(Error::OutOfMemory),
        }
    }

    fn intern_value(&self, value: T) -> Result<u32, Error> {
        #[cfg(debug_assertions)]
        let _busy = BusyGuard::enter(&self.busy)?;
        // SAFETY: the table is not `Sync`, so this thread is the only one in
        // it, and nothing re-enters (checked above in debug builds). No
        // reference into the set outlives this call.
        let values = unsafe { &mut *self.values.get() };
        let index = if let Some(index) = values.get_index_of(&value) {
            index
        } else {
            if values.len() >= MAX_INDICES {
                return Err(Error::Full);
            }
            values.try_insert(value).map_err(|_| Error::OutOfMemory)?.0
        };
        u32::try_from(index).map_err(|_| Error::Full)
    }

    fn resolve_value(&self, index: u32) -> Option<T> {
        let index = usize::try_from(index).ok()?;
        // SAFETY: shared access to the set for this call only, by the one
        // thread in the table; the value is copied out.
        unsafe { &*self.values.get() }.get_index(index).copied()
    }

    /// The number of values, including the empty one at index 0.
    #[must_use]
    pub fn len(&self) -> usize {
        // SAFETY: as for `resolve_value`.
        unsafe { &*self.values.get() }.len()
    }

    /// Always false: every table holds the empty value.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The constructor and trait implementations of a [`LocalTable`] of one
/// record type.
macro_rules! local_inline_table {
    ($record:ty) => {
        impl LocalTable<$record> {
            /// A table holding only the empty value, at index 0.
            ///
            /// # Errors
            ///
            /// [`Error::OutOfMemory`] if the empty value's entry cannot be
            /// allocated.
            pub fn new() -> Result<Self, Error> {
                Self::with_zero(<$record as Record>::ZERO)
            }

            /// Returns the index of `value`, adding it if it is new.
            ///
            /// # Errors
            ///
            /// [`Error::Full`] when the table holds as many values as indices
            /// allow, and [`Error::OutOfMemory`]. The table is unchanged.
            pub fn intern(&self, value: $record) -> Result<Index<$record>, Error> {
                self.intern_value(value).map(Index::from_index)
            }

            /// The value with index `index`, or `None` if there is none.
            #[must_use]
            pub fn resolve(&self, index: Index<$record>) -> Option<$record> {
                self.resolve_value(index.index())
            }
        }

        impl Resolve<$record> for LocalTable<$record> {
            fn resolve(&self, index: Index<$record>) -> Option<$record> {
                Self::resolve(self, index)
            }

            fn len(&self) -> usize {
                Self::len(self)
            }
        }

        impl Intern<$record> for LocalTable<$record> {
            fn intern(&self, key: $record) -> Result<Index<$record>, Error> {
                Self::intern(self, key)
            }
        }
    };
}

local_inline_table!(Function);
local_inline_table!(Mapping);
local_inline_table!(Location);

impl LocalTable<Function> {
    /// A new function table that also holds `reserved`: `indices[i]` gets
    /// `reserved[i]`'s index. Like the other tables' `with_reserved`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidInput`] if `reserved` and `indices` differ in length;
    /// otherwise as for [`Self::new`]. On error `indices` is all zeros.
    pub fn with_reserved(
        reserved: &[Function],
        indices: &mut [FunctionIndex],
    ) -> Result<Self, Error> {
        with_reserved_in(Self::new, Self::intern, reserved, indices, |&f| f)
    }
}

impl<T: Copy + Eq + Hash + 'static> fmt::Debug for LocalTable<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalTable")
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

/// Marks the table busy for the duration of one `intern`, in debug builds.
#[cfg(debug_assertions)]
struct BusyGuard<'a>(&'a core::cell::Cell<bool>);

#[cfg(debug_assertions)]
impl<'a> BusyGuard<'a> {
    const fn enter(flag: &'a core::cell::Cell<bool>) -> Result<Self, Error> {
        if flag.replace(true) {
            return Err(Error::Busy);
        }
        Ok(Self(flag))
    }
}

#[cfg(debug_assertions)]
impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_alloc::format;
    use rust_alloc::string::String;
    use rust_alloc::vec::Vec;

    #[test]
    fn id_zero_is_empty_and_ids_are_dense() {
        let table = LocalStringTable::new().unwrap();
        assert_eq!(table.len(), 1);
        assert_eq!(table.intern(""), Ok(Index::ZERO));
        assert_eq!(table.resolve(Index::ZERO), Some(""));
        let a = table.intern("service").unwrap();
        let b = table.intern("env").unwrap();
        assert_eq!((a.index(), b.index()), (1, 2));
        assert_eq!(table.intern("service"), Ok(a));
        assert_eq!(table.resolve(a), Some("service"));
        assert_eq!(table.resolve(b), Some("env"));
        assert_eq!(table.resolve(Index::from_index(3)), None);
        assert_eq!(table.len(), 3);
    }

    #[test]
    fn reserved_strings_get_the_first_indices() {
        let mut indices = [StringIndex::ZERO; 2];
        let table =
            LocalStringTable::with_reserved(&["<unknown>", "<truncated>"], &mut indices).unwrap();
        assert_eq!(indices.map(Index::index), [1, 2]);
        assert_eq!(table.resolve(indices[0]), Some("<unknown>"));
        assert_eq!(table.resolve(indices[1]), Some("<truncated>"));
        assert_eq!(table.intern("<unknown>"), Ok(indices[0]));
        assert_eq!(table.intern("next").map(Index::index), Ok(3));
    }

    #[test]
    fn reserved_errors_leave_zero_indices() {
        // The slices must match in length.
        let mut one = [StringIndex::ZERO; 1];
        assert_eq!(
            LocalStringTable::with_reserved(&["a", "b"], &mut one).unwrap_err(),
            Error::InvalidInput
        );
        // A string too long to store, after one that fit.
        let long = "x".repeat(MAX_LEN + 1);
        let mut indices = [StringIndex::ZERO; 2];
        assert_eq!(
            LocalStringTable::with_reserved(&["fits", long.as_str()], &mut indices).unwrap_err(),
            Error::InvalidInput
        );
        assert_eq!(indices.map(Index::index), [0, 0]);
    }

    #[test]
    fn too_long_leaves_the_table_unchanged() {
        let table = LocalStringTable::new().unwrap();
        let long = "x".repeat(MAX_LEN + 1);
        assert_eq!(table.intern(&long), Err(Error::InvalidInput));
        assert_eq!(table.len(), 1);
        let longest = "y".repeat(MAX_LEN);
        let index = table.intern(&longest).unwrap();
        assert_eq!(table.resolve(index).map(str::len), Some(MAX_LEN));
    }

    /// A resolved string stays valid while the table grows and moves its
    /// entries. Miri checks the aliasing.
    #[test]
    fn resolved_strings_survive_growth() {
        let table = LocalStringTable::new().unwrap();
        let first = table.intern("first").unwrap();
        let held = table.resolve(first).unwrap();
        let count = if cfg!(miri) { 200 } else { 20_000 };
        let keys: Vec<String> = (0..count).map(|i| format!("key-{i}")).collect();
        for key in &keys {
            table.intern(key).unwrap();
        }
        assert_eq!(held, "first");
        for (i, key) in keys.iter().enumerate() {
            let index = Index::from_index(u32::try_from(i + 2).unwrap());
            assert_eq!(table.resolve(index), Some(key.as_str()));
        }
        assert_eq!(table.len(), count + 2);
    }

    #[test]
    fn it_moves_between_threads_but_is_not_shared() {
        fn send<T: Send>() {}
        send::<LocalStringTable>();
        let table = LocalStringTable::new().unwrap();
        let index = table.intern("moved").unwrap();
        let table = std::thread::spawn(move || {
            assert_eq!(table.resolve(index), Some("moved"));
            table.intern("later").unwrap();
            table
        })
        .join()
        .unwrap();
        assert_eq!(table.len(), 3);
    }

    #[test]
    fn stacks_are_ordered_lists_with_the_empty_stack_at_zero() {
        let table = LocalStackTable::new().unwrap();
        let stack = |v: &[u32]| v.iter().map(|&i| LocationIndex::new(i)).collect::<Vec<_>>();
        assert_eq!(table.len(), 1);
        assert_eq!(table.intern(&[]), Ok(StackIndex::ZERO));
        assert_eq!(table.resolve(StackIndex::ZERO), Some(&[][..]));
        let ab = stack(&[1, 2]);
        let ba = stack(&[2, 1]);
        let a = table.intern(&ab).unwrap();
        let b = table.intern(&ba).unwrap();
        assert_eq!((a.index(), b.index()), (1, 2));
        assert_eq!(table.intern(&ab), Ok(a));
        assert_eq!(table.resolve(a), Some(&ab[..]));
        assert_eq!(table.resolve(b), Some(&ba[..]));
        assert_eq!(table.resolve(StackIndex::new(3)), None);
    }

    /// A resolved stack stays valid while the table grows and moves its entries.
    /// Miri checks the aliasing.
    #[test]
    fn resolved_stacks_survive_growth() {
        let table = LocalStackTable::new().unwrap();
        let first = [LocationIndex::new(7), LocationIndex::new(8)];
        let index = table.intern(&first).unwrap();
        let held = table.resolve(index).unwrap();
        let count = if cfg!(miri) { 200 } else { 20_000 };
        for i in 0..count {
            table.intern(&[LocationIndex::new(i)]).unwrap();
        }
        assert_eq!(held, &first[..]);
        assert_eq!(table.len(), usize::try_from(count).unwrap() + 2);
    }

    #[test]
    fn inline_tables_dedup_with_the_empty_value_at_zero() {
        let functions = LocalFunctionTable::new().unwrap();
        assert_eq!(functions.len(), 1);
        assert_eq!(functions.resolve(FunctionIndex::ZERO), Some(Function::ZERO));
        assert_eq!(functions.intern(Function::ZERO), Ok(FunctionIndex::ZERO));
        let f = Function {
            name: StringIndex::new(1),
            ..Function::ZERO
        };
        let a = functions.intern(f).unwrap();
        assert_eq!(a.index(), 1);
        assert_eq!(functions.intern(f), Ok(a));
        assert_eq!(functions.resolve(a), Some(f));
        assert_eq!(functions.resolve(FunctionIndex::new(2)), None);

        let mappings = LocalMappingTable::new().unwrap();
        let m = Mapping {
            memory_start: 0x1000,
            memory_limit: 0x2000,
            ..Mapping::ZERO
        };
        let mi = mappings.intern(m).unwrap();
        assert_eq!((mi.index(), mappings.resolve(mi)), (1, Some(m)));

        let locations = LocalLocationTable::new().unwrap();
        let l = Location {
            function: a,
            line: 7,
            ..Location::ZERO
        };
        let li = locations.intern(l).unwrap();
        assert_eq!(locations.intern(l), Ok(li));
        assert_eq!(locations.resolve(li), Some(l));
        assert_eq!(Resolve::len(&locations), 2);
    }

    #[test]
    fn reserved_functions_get_the_first_indices() {
        let reserved = [Function {
            name: StringIndex::new(3),
            ..Function::ZERO
        }];
        let mut indices = [FunctionIndex::ZERO; 1];
        let table = LocalFunctionTable::with_reserved(&reserved, &mut indices).unwrap();
        assert_eq!(indices[0].index(), 1);
        assert_eq!(table.intern(reserved[0]), Ok(indices[0]));
    }

    #[cfg(debug_assertions)]
    #[test]
    fn re_entry_is_reported_in_debug_builds() {
        let table = LocalStringTable::new().unwrap();
        let _held = BusyGuard::enter(&table.slices.busy).unwrap();
        assert_eq!(table.intern("x"), Err(Error::Busy));
    }
}
