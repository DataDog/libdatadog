// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Append-only, deduplicating tables that hand out dense `u32` indices. The
//! profiles dictionary's strings and functions are stored in these.
//!
//! A table maps each distinct value of a [`Record`] type to an
//! [`Index<R>`], and resolves indices back to values. Equal values always get
//! the same index, and index 0 is always the record's zero value (`""` for
//! strings): the empty state, matching OTLP's index-0 convention. Nothing is
//! ever removed.
//!
//! # The table type
//!
//! A [`ThreadTable`] is safe from any number of threads of one process, on
//! every platform. It reports every failure, creating or using a table, as
//! one [`Error`], and implements the [`Intern`] and [`Resolve`] traits a
//! profile reads its tables through.
//!
//! The record type chooses how its values are stored, through its
//! [`Storage`]:
//!
//! | Storage | Used by | Hash bucket | Slot | Extra memory |
//! |---|---|---|---|---|
//! | [`Inline<T>`] | [`Function`] | index | the record itself | none |
//! | [`Arena`] | `str` | index | arena offset / 2 | byte arena |
//!
//! Everything else (probing, growth, locking, publication and recovery) is
//! written once, in this module.
//!
//! # Memory
//!
//! A [`ThreadTable`] owns one virtual-memory reservation. It is not an
//! [`Allocator`](crate::collections::alloc::Allocator) user: it relies on
//! reserving address space without backing it, and on committing parts of it
//! later.
//!
//! It is a handle to a small private page holding the process-local state: a
//! count of this process's handles, the thread lock and the preparation marks.
//! The last handle dropped in a process unmaps that process's view and page.
//!
//! ```text
//! [ header page ][ region 0 ][ region 1 ] … [ region R-1 ][ slot table ][ arena ]
//! ```
//!
//! - The **header** holds the published index count, the number of sealed regions, the dirty marker
//!   and the arena cursor.
//! - **Region** `k` is a [`HashTable`] filling the blocks [`regions`] gives it: one [`BLOCK_BYTES`]
//!   block for regions 0 and 1, then doubling. Regions fill in order; the insert that fills one
//!   seals it, and it is never written again. So region `k` holds a contiguous run of indices.
//! - The **slot table** has one slot per possible index, so it is indexed by it.
//! - The **arena** exists only for [`Arena`] storage.
//!
//! A fresh reservation is all zeros, which is an empty hash table, so no
//! region is ever zeroed except by recovery. Memory is soft-populated before
//! it is written:
//!
//! - **Regions:** region 0 when the table is created, and region `k + 1` by the insert that fills
//!   region `k`. The whole region is prepared at once.
//! - **Slot table and arena:** prepared when an insert crosses into a new page, so most inserts
//!   make no system call.
//!
//! Soft population happens outside the writer locks. It commits pages on
//! Windows, attempts to fault them in on Linux with `MADV_POPULATE_WRITE`
//! where supported, and advises macOS that pages will be needed. Other
//! platforms do nothing. It does not pin pages or guarantee that later
//! accesses cannot fault or fail under memory pressure.
//!
//! # Concurrency
//!
//! Every method of a [`ThreadTable`] takes `&self`, and the table is `Sync`.
//!
//! - [`ThreadTable::resolve`] is lock-free. It acquire-loads the published count and reads the slot
//!   (and arena record) of a smaller index. That memory is written before the count is released,
//!   and never again.
//! - [`ThreadTable::intern`] first searches the sealed regions without a lock. Sealed regions never
//!   change. It then takes the writer lock and searches or inserts in the current region.
//!
//!   An insert writes the arena record and the slot, then
//!   release-stores the count; that store is the commit point. Only then are
//!   the hash bucket and the arena cursor written, and the region sealed if
//!   it is now full.
//! - Writers take the table's **thread lock**, a bounded spin, without waiting: it being held gives
//!   [`Error::Busy`].
//!
//! # Fork and recovery
//!
//! A [`ThreadTable`]'s mapping is private, so a forked child gets a copy, not
//! a view of the parent's table, with every index interned before the fork.
//! Its thread lock must be taken around `fork` (see below), or a child can
//! inherit it held by a thread that does not exist there.
//!
//! A writer marks the header dirty before changing anything and clears the
//! mark when done. If a writer is interrupted mid-insert (a thread unwound),
//! the next writer finds the mark set. It rebuilds the current region's hash
//! table from the published indices, restores the arena cursor from the last
//! published record, and seals the region if it is full. Published indices
//! are never rolled back, and readers keep working throughout.
#![cfg_attr(
    unix,
    doc = "\nThe library registers no fork handlers. Hold [`ThreadTable::prepare_fork`] across `fork` and finish it in both processes."
)]

use crate::collections::hash_table::{Bucket, Entry, HashTable, HashTableRef};
use crate::collections::regions;
use crate::error::Error;
use crate::usize_from;
use core::fmt;
use core::hash::{BuildHasher, Hash, Hasher};
use core::marker::PhantomData;
use core::ptr::{self, NonNull};
use core::sync::atomic::{self as atomic, AtomicBool, AtomicU32, AtomicUsize, Ordering};
use foldhash::fast::FixedState;
use process_lock::{LockError, ProcessLock};
use spin_lock::{SpinLock, SpinLockGuard};
use storage::{ArenaMem, Mem};

/// The methods both public table types have, forwarding to [`Handle`].
macro_rules! table_methods {
    () => {
        /// Another handle to the same table.
        ///
        /// # Errors
        ///
        /// [`Error`] if the process already holds `isize::MAX` handles.
        pub fn try_clone(&self) -> Result<Self, Error> {
            self.0.try_clone().map(Self)
        }

        /// Unmaps this process's view now, whatever the handle count.
        ///
        /// # Safety
        ///
        /// No other operation on this table may be in progress in this process.
        /// Afterwards, do not use or drop any other handle to this table, or
        /// use any reference or pointer into its memory, including borrows
        /// returned by [`Self::resolve`].
        pub unsafe fn destroy(self) {
            // SAFETY: the caller's contract.
            unsafe { self.0.destroy() }
        }

        /// Gives up the handle without dropping it, for FFI. Rebuild it with
        /// [`Self::from_raw`].
        #[must_use]
        pub fn into_raw(self) -> NonNull<core::ffi::c_void> {
            self.0.into_raw()
        }

        /// Takes back a handle given up by [`Self::into_raw`].
        ///
        /// # Safety
        ///
        /// `raw` came from `into_raw` on a table of this type and the same
        /// `R`, in this process, and each `into_raw` is matched by at most one
        /// `from_raw`.
        #[must_use]
        pub const unsafe fn from_raw(raw: NonNull<core::ffi::c_void>) -> Self {
            // SAFETY: the caller's contract.
            Self(unsafe { Handle::from_raw(raw) })
        }

        /// Returns the index of `key`, adding it if it is new.
        ///
        /// A key found in a sealed region needs no lock. Otherwise this takes
        /// the writer locks, so even a key that is present can get
        /// [`Error::Busy`].
        ///
        /// # Errors
        ///
        /// See [`Error`]. An error leaves the table unchanged, except
        /// [`Error::InvalidData`] after a lock could not be released: the
        /// value may then have been added, and this process stops writing.
        pub fn intern(&self, key: R::Key<'_>) -> Result<Index<R>, Error> {
            self.0.intern(key)
        }

        /// Interns `keys` in order, writing each one's index to the same
        /// position of `out`.
        ///
        /// Keys found in sealed regions need no lock, as for
        /// [`Self::intern`]. Otherwise the writer locks are retained between
        /// keys, except when they must be released to prepare more memory.
        ///
        /// # Errors
        ///
        /// [`Error::InvalidInput`] if the slices differ in length; otherwise
        /// as for [`Self::intern`]. On an error the keys before the failing
        /// one may have been added, and `out` holds no meaningful indices.
        pub fn intern_slice(&self, keys: &[R::Key<'_>], out: &mut [Index<R>]) -> Result<(), Error> {
            self.0.intern_slice(keys, out)
        }

        /// The value with index `index`, or `None` if no such index has been
        /// published.
        #[must_use]
        pub fn resolve(&self, index: Index<R>) -> Option<R::Key<'_>> {
            self.0.resolve(index)
        }

        /// The number of published indices, including the zero value's.
        #[must_use]
        pub fn len(&self) -> usize {
            self.0.len()
        }

        /// Always false: every table holds the zero value.
        #[must_use]
        pub fn is_empty(&self) -> bool {
            self.0.is_empty()
        }

        /// The most indices the table can hold.
        #[must_use]
        pub const fn capacity(&self) -> usize {
            self.0.capacity()
        }

        /// The size of the reservation, in bytes of address space.
        #[must_use]
        pub const fn reserved_bytes(&self) -> usize {
            self.0.reserved_bytes()
        }

        /// Takes this process's thread lock before a `fork`, waiting for it.
        /// Hold the guard across `fork`, then finish it in both the parent and
        /// the child before using the table; finish it in the parent even if
        /// `fork` fails.
        ///
        /// Without this, a child forked while another thread holds the thread
        /// lock would inherit it held, with no thread to release it. A process
        /// lock needs no such care: a child does not inherit record locks.
        ///
        /// With several tables, prepare them in a consistent order. Do not
        /// call this from a thread that is inside an operation on the same
        /// table.
        #[cfg(unix)]
        pub fn prepare_fork(&self) -> $crate::tables::ForkGuard<'_> {
            self.0.prepare_fork()
        }

        /// [`Self::prepare_fork`] for callers without a guard (FFI): takes
        /// this process's thread lock and keeps it held until
        /// [`Self::finish_fork`].
        ///
        /// Preparing again before finishing does nothing, so reaching one
        /// table through several handles is safe. Do not mix it with
        /// [`Self::prepare_fork`] on the same table: that one waits for the
        /// lock.
        #[cfg(unix)]
        pub fn prepare_fork_unguarded(&self) {
            self.0.prepare_fork_unguarded();
        }

        /// Releases the thread lock taken by [`Self::prepare_fork_unguarded`]:
        /// call it in the parent and in the child after `fork`. Only the first
        /// call after a prepare does anything.
        #[cfg(unix)]
        pub fn finish_fork(&self) {
            self.0.finish_fork();
        }

        #[cfg(test)]
        pub(super) const fn local(&self) -> &$crate::tables::Local<R> {
            self.0.local()
        }
    };
}

mod os;
mod process_lock;
#[cfg(test)]
mod record_tests;
mod records;
mod spin_lock;
mod storage;
mod thread;
#[cfg(test)]
mod thread_tests;
mod traits;

pub use crate::collections::regions::{BLOCK_BYTES, INDEX_BITS, MAX_INDICES};
pub use records::{Function, Location, Mapping};
pub use storage::{Arena, Inline, Plain, Slices, Storage};
pub use thread::{
    ThreadFunctionTable, ThreadLocationTable, ThreadMappingTable, ThreadStackTable,
    ThreadStringTable, ThreadTable,
};
pub use traits::{Intern, Resolve};

/// An index into a string table of any kind.
pub type StringIndex = Index<str>;

/// An index into a function table of any kind.
pub type FunctionIndex = Index<Function>;

/// An index into a mapping table of any kind. Index 0 is the empty mapping.
pub type MappingIndex = Index<Mapping>;

/// An index into a location table of any kind. Index 0 is the empty location.
pub type LocationIndex = Index<Location>;

/// An index into a stack table of any kind: a list of locations, leaf first.
/// Index 0 is the empty stack.
pub type StackIndex = Index<[LocationIndex]>;

/// Holds a table's thread lock across a `fork`. See
/// [`ThreadTable::prepare_fork`].
#[cfg(unix)]
#[must_use = "hold this across fork, then finish it in both processes"]
pub struct ForkGuard<'t> {
    _thread_lock: SpinLockGuard<'t>,
    _not_send: PhantomData<*mut ()>,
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

/// The most regions any table can have.
///
/// It's the larger of the string and function tables' limits
/// ([`regions::max_regions`]), which keep every index below [`MAX_INDICES`]. A
/// table's own limit depends on its record's bucket.
pub const MAX_REGIONS: usize = {
    let strings = regions::max_regions::<<Arena as Storage>::Bucket>();
    let inline = regions::max_regions::<u32>();
    if strings > inline { strings } else { inline }
};

/// Whether the most regions a table of `B` buckets may have hold at most
/// [`MAX_INDICES`] indices together, so no index reaches 2^[`INDEX_BITS`].
const fn indices_fit_28_bits<B: Bucket>() -> bool {
    match regions::total_capacity::<B>(regions::max_regions::<B>()) {
        Some(total) => total <= MAX_INDICES,
        None => false,
    }
}

// Every table's indices are below 2^28 whichever storage it uses: the most
// regions it can be configured with, added up, never reach `MAX_INDICES`.
const _: () = {
    assert!(indices_fit_28_bits::<<Arena as Storage>::Bucket>());
    assert!(indices_fit_28_bits::<<Inline<Function> as Storage>::Bucket>());
};

/// Largest arena: offsets are stored halved in a `u32`.
pub const MAX_ARENA_BYTES: usize = 1 << 33;

/// A type of value that a table stores.
pub trait Record {
    /// The value as callers pass and receive it.
    type Key<'a>: Copy + Hash;
    /// How values are laid out in the table's memory.
    type Storage: Storage;
    /// The value with index 0.
    const ZERO: Self::Key<'static>;
    /// Value `i` of those a new table interns right after [`Self::ZERO`],
    /// so it has index `i + 1` in every table; `None` past the last.
    #[must_use]
    fn reserved(index: usize) -> Option<Self::Key<'static>> {
        let _ = index;
        None
    }

    /// Converts a value to its stored form. Equal stored forms must mean
    /// equal values, and equal values must hash equally.
    fn encode(key: Self::Key<'_>) -> <Self::Storage as Storage>::Item<'_>;

    /// Converts a stored form back to a value.
    ///
    /// # Safety
    ///
    /// `item` must have been produced by [`Self::encode`].
    unsafe fn decode(item: <Self::Storage as Storage>::Item<'_>) -> Self::Key<'_>;
}

/// A dense index into a table of `R` values. The type parameter keeps indices
/// of different tables apart; at runtime it is a `u32`.
#[repr(transparent)]
pub struct Index<R: ?Sized>(u32, PhantomData<fn(&R)>);

impl<R: ?Sized> Index<R> {
    /// The index of the zero value, present in every table.
    pub const ZERO: Self = Self::new(0);

    const fn new(index: u32) -> Self {
        Self(index, PhantomData)
    }

    /// An index from its raw `u32` value, such as one passed through FFI. Any
    /// index is safe: resolving one the table never handed out finds
    /// nothing.
    #[must_use]
    pub const fn from_index(index: u32) -> Self {
        Self::new(index)
    }

    /// The raw `u32` value of the index, starting at 0.
    #[must_use]
    pub const fn index(self) -> u32 {
        self.0
    }
}

impl<R: ?Sized> Clone for Index<R> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<R: ?Sized> Copy for Index<R> {}

impl<R: ?Sized> PartialEq for Index<R> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<R: ?Sized> Eq for Index<R> {}

impl<R: ?Sized> PartialOrd for Index<R> {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl<R: ?Sized> Ord for Index<R> {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        self.0.cmp(&other.0)
    }
}

impl<R: ?Sized> Hash for Index<R> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl<R: ?Sized> Default for Index<R> {
    fn default() -> Self {
        Self::ZERO
    }
}

impl<R: ?Sized> fmt::Debug for Index<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Index").field(&self.0).finish()
    }
}

/// The size of a table's reservation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Config {
    /// Number of hash regions, from 1 to [`regions::max_regions`] for the
    /// record's bucket (17, for strings and functions alike). This fixes the
    /// maximum number of indices, which stays below [`MAX_INDICES`].
    pub regions: u8,
    /// Arena bytes, for [`Arena`] storage only: from 2 to [`MAX_ARENA_BYTES`].
    /// Must be 0 for [`Inline`] storage.
    pub arena_bytes: usize,
}

/// Makes a table, then interns `reserved` into it in order, writing value
/// `i`'s index to `indices[i]`. Every kind of table builds its `with_reserved`
/// constructor on this, so they agree on what fails and how it is reported.
///
/// # Errors
///
/// [`Error::InvalidInput`] if the slices differ in length. Errors from `make`
/// and `intern` are returned unchanged, including [`Error::Full`] if the table
/// runs out of capacity. On error, `indices` is all zeros.
fn with_reserved_in<R: Record + ?Sized, T, V>(
    make: impl FnOnce() -> Result<T, Error>,
    intern: impl Fn(&T, R::Key<'_>) -> Result<Index<R>, Error>,
    reserved: &[V],
    indices: &mut [Index<R>],
    key: impl Fn(&V) -> R::Key<'_>,
) -> Result<T, Error> {
    for index in indices.iter_mut() {
        *index = Index::ZERO;
    }
    if reserved.len() != indices.len() {
        return Err(Error::InvalidInput);
    }
    let table = make()?;
    for (index, value) in indices.iter_mut().zip(reserved) {
        match intern(&table, key(value)) {
            Ok(interned) => *index = interned,
            Err(error) => {
                for index in indices.iter_mut() {
                    *index = Index::ZERO;
                }
                return Err(error);
            }
        }
    }
    Ok(table)
}

/// A value on its own 128-byte line, so readers polling one field do not
/// share a cache line with writers updating another.
#[repr(C, align(128))]
struct CacheLine<T>(T);

/// What readers load: the published index count and the sealed region count.
#[repr(C, align(128))]
struct Publication {
    count: AtomicU32,
    sealed: AtomicU32,
}

/// The shared state at the start of the reservation.
#[repr(C)]
struct Header {
    publication: Publication,
    /// 1 from the start of a write until it completes; still 1 afterwards
    /// means a writer died mid-operation.
    dirty: CacheLine<AtomicU32>,
    /// Arena bytes in use. Only writers use it.
    arena_used: CacheLine<AtomicUsize>,
}

#[derive(Clone, Copy, Debug, Default)]
struct Region {
    /// Byte offset from the reservation's start; a multiple of the page size.
    offset: usize,
    /// Byte length; a whole number of [`BLOCK_BYTES`] blocks.
    len: usize,
    groups: usize,
    /// Indices before this region; it holds indices from here on.
    first_index: u32,
    /// Indices it holds when full.
    capacity: u32,
}

impl Region {
    const fn end_index(&self) -> u32 {
        self.first_index.saturating_add(self.capacity)
    }
}

/// Where each part of a table lives in its reservation.
struct Plan {
    regions: [Region; MAX_REGIONS],
    region_count: usize,
    slots_offset: usize,
    max_indices: u32,
    arena_offset: usize,
    arena_len: usize,
    total: usize,
}

impl Plan {
    fn new<S: Storage>(config: Config, page: usize) -> Result<Self, Error> {
        if !page.is_power_of_two()
            || page < size_of::<Header>()
            || !BLOCK_BYTES.is_multiple_of(page)
        {
            return Err(Error::Unsupported);
        }
        Self::regions::<S>(config, page).ok_or(Error::InvalidInput)
    }

    fn regions<S: Storage>(config: Config, page: usize) -> Option<Self> {
        let region_count = usize::from(config.regions);
        if region_count == 0 || region_count > regions::max_regions::<S::Bucket>() {
            return None;
        }
        let arena_ok = if S::ARENA {
            // Index 0's record needs 2 bytes.
            (2..=MAX_ARENA_BYTES).contains(&config.arena_bytes)
        } else {
            config.arena_bytes == 0
        };
        if !arena_ok {
            return None;
        }

        let mut table_regions = [Region::default(); MAX_REGIONS];
        // The header has the first page to itself.
        let mut offset = page;
        let mut first_index = 0_u32;
        for (k, region) in table_regions.iter_mut().take(region_count).enumerate() {
            let len = regions::region_bytes(k)?;
            let groups = regions::region_groups::<S::Bucket>(k)?;
            let capacity = u32::try_from(regions::region_capacity::<S::Bucket>(k)?).ok()?;
            *region = Region {
                offset,
                len,
                groups,
                first_index,
                capacity,
            };
            offset = offset.checked_add(len)?;
            // The regions so far hold at most MAX_INDICES indices, so every
            // index is below 2^INDEX_BITS. `max_regions` already guarantees
            // it, and the assertion below checks that; this is the last line
            // of defense.
            first_index = first_index
                .checked_add(capacity)
                .filter(|&indices| usize_from(indices) <= MAX_INDICES)?;
        }

        let slots_offset = offset;
        let slots_len = usize_from(first_index).checked_mul(size_of::<S::Slot>())?;
        let arena_offset = slots_offset
            .checked_add(slots_len)?
            .checked_next_multiple_of(page)?;
        let total = arena_offset
            .checked_add(config.arena_bytes)?
            .checked_next_multiple_of(page)?;
        if isize::try_from(total).is_err() {
            return None;
        }
        Some(Self {
            regions: table_regions,
            region_count,
            slots_offset,
            max_indices: first_index,
            arena_offset,
            arena_len: config.arena_bytes,
            total,
        })
    }
}

/// Memory that must be prepared before an insertion or recovery can proceed.
#[derive(Clone, Copy, Debug)]
enum Preparation {
    Region(usize),
    Slots(usize),
    Arena(usize),
}

/// Either a completed insertion or a range to prepare outside the locks.
enum InsertResult<R: Record + ?Sized> {
    Index(Index<R>),
    Prepare(Preparation),
}

// Region preparation is tracked in a bitset.
const _: () = assert!(MAX_REGIONS <= usize_from(u32::BITS));

/// A table's process-local state, on its own private page: the handle count,
/// the thread lock, the process lock's descriptor and the preparation marks. A
/// forked child gets a copy-on-write copy, over the same shared reservation.
struct Local<R: Record + ?Sized> {
    /// Thread lock; first, for its alignment.
    thread_lock: SpinLock,
    /// Live handles in this process; the last one dropped unmaps.
    handles: AtomicUsize,
    /// Size of this page's mapping.
    page_len: usize,
    base: NonNull<u8>,
    total: usize,
    page: usize,
    regions: [Region; MAX_REGIONS],
    region_count: usize,
    slots_offset: usize,
    arena_offset: usize,
    arena_len: usize,
    mem: Mem<R::Storage>,
    /// Set when releasing the process lock failed: this process no longer
    /// knows whether it holds it, so it refuses to write.
    broken: AtomicBool,
    /// Set while [`Handle::prepare_fork_unguarded`] holds the thread lock, so
    /// a second prepare does not wait for itself and a finish without a
    /// prepare does nothing. A forked child inherits it with the lock.
    #[cfg(unix)]
    fork_prepared: AtomicBool,
    process_lock: ProcessLock,
    /// Regions prepared in this process. Concurrent preparations may overlap.
    regions_prepared: AtomicU32,
    /// Reservation offsets up to which the slot table and arena have been
    /// prepared in this process. A forked child inherits a copy; soft
    /// population does not pin pages in either process.
    slots_prepared: AtomicUsize,
    arena_prepared: AtomicUsize,
    _record: PhantomData<fn() -> R>,
}

// SAFETY: the sealed Storage implementations require Send for values copied
// between threads and Sync for items shared by reference. Writers publish
// immutable records using the protocol in the module documentation. The
// table owns the reservation, which has no thread affinity.
unsafe impl<R: Record + ?Sized> Send for Local<R> {}
// SAFETY: as above.
unsafe impl<R: Record + ?Sized> Sync for Local<R> {}

impl<R: Record + ?Sized> Local<R> {
    /// Reserves the table's memory and writes its header. The result is not
    /// usable until it is on its page and [`Self::initialize`] has run.
    fn create(
        config: Config,
        process_lock: ProcessLock,
        shared: bool,
        page: usize,
    ) -> Result<Self, Error> {
        let plan = Plan::new::<R::Storage>(config, page)?;
        let base = os::reserve(plan.total, shared).ok_or(Error::OutOfMemory)?;
        let Plan {
            regions,
            region_count,
            slots_offset,
            max_indices,
            arena_offset,
            arena_len,
            total,
        } = plan;
        // SAFETY: the first page is the header's, and the reservation is new.
        if !unsafe { os::soft_populate(base, page, page) } {
            // SAFETY: nothing uses the new reservation.
            unsafe { os::release(base, total) };
            return Err(Error::OutOfMemory);
        }
        // SAFETY: the header page is committed, aligned and unused, and the
        // other offsets lie within the reservation (`Plan`).
        let (slots, arena) = unsafe {
            base.cast::<Header>().write(Header {
                publication: Publication {
                    count: AtomicU32::new(0),
                    sealed: AtomicU32::new(0),
                },
                dirty: CacheLine(AtomicU32::new(0)),
                arena_used: CacheLine(AtomicUsize::new(0)),
            });
            (
                base.add(slots_offset).cast(),
                ArenaMem {
                    base: base.add(arena_offset),
                    len: arena_len,
                },
            )
        };
        Ok(Self {
            thread_lock: SpinLock::new(),
            handles: AtomicUsize::new(1),
            page_len: size_of::<Self>().next_multiple_of(page),
            base,
            total,
            page,
            regions,
            region_count,
            slots_offset,
            arena_offset,
            arena_len,
            mem: Mem {
                slots,
                max_indices,
                extra: R::Storage::extra(arena),
            },
            broken: AtomicBool::new(false),
            #[cfg(unix)]
            fork_prepared: AtomicBool::new(false),
            process_lock,
            regions_prepared: AtomicU32::new(0),
            slots_prepared: AtomicUsize::new(slots_offset),
            arena_prepared: AtomicUsize::new(arena_offset),
            _record: PhantomData,
        })
    }

    /// Makes region 0 usable and adds the zero value, then the reserved
    /// values.
    fn initialize(&self) -> Result<(), Error> {
        self.soft_populate_region(0)
            .map_err(|_| Error::OutOfMemory)?;
        let reserved = (0..).map_while(R::reserved);
        for (index, value) in (0_u32..).zip(core::iter::once(R::ZERO).chain(reserved)) {
            match self.intern(value) {
                Ok(interned) if interned.index() == index => {}
                Ok(_) => return Err(Error::InvalidInput),
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Unmaps the reservation and this page, after closing the lock file.
    ///
    /// # Safety
    ///
    /// `local` is a live page, and nothing in this process uses it again.
    unsafe fn unmap(local: NonNull<Self>) {
        // SAFETY: the caller hands over the page; it holds a valid `Local`.
        unsafe {
            let (base, total, len) = {
                let this = local.as_ref();
                (this.base, this.total, this.page_len)
            };
            ptr::drop_in_place(local.as_ptr());
            os::release(base, total);
            os::release(local.cast(), len);
        }
    }

    /// See [`ThreadTable::intern`].
    fn intern(&self, key: R::Key<'_>) -> Result<Index<R>, Error> {
        let hash = FixedState::default().hash_one(key);
        let item = R::encode(key);
        let observed = self.header().publication.sealed.load(Ordering::Acquire);
        if let Some(index) = self.search_sealed(0, observed, hash, item) {
            return Ok(Index::new(index));
        }
        if usize_from(observed) >= self.region_count {
            return Err(Error::Full);
        }
        loop {
            let mut writer = self.writer()?;
            let result = self.insert(&mut writer, observed, hash, item);
            writer.finish()?;
            match result? {
                InsertResult::Index(index) => return Ok(index),
                InsertResult::Prepare(preparation) => self.prepare(preparation)?,
            }
        }
    }

    /// See [`ThreadTable::intern_slice`].
    fn intern_slice(&self, keys: &[R::Key<'_>], out: &mut [Index<R>]) -> Result<(), Error> {
        if keys.len() != out.len() {
            return Err(Error::InvalidInput);
        }
        // Retain the writer between keys, except while preparing memory.
        let mut writer: Option<Writer<'_, R>> = None;
        let mut result = Ok(());
        'keys: for (&key, slot) in keys.iter().zip(out.iter_mut()) {
            let hash = FixedState::default().hash_one(key);
            let item = R::encode(key);
            let observed = self.header().publication.sealed.load(Ordering::Acquire);
            if let Some(index) = self.search_sealed(0, observed, hash, item) {
                *slot = Index::new(index);
                continue;
            }
            if usize_from(observed) >= self.region_count {
                result = Err(Error::Full);
                break;
            }
            loop {
                let held = match writer.as_mut() {
                    Some(held) => held,
                    None => match self.writer() {
                        Ok(taken) => writer.insert(taken),
                        Err(error) => {
                            result = Err(error);
                            break 'keys;
                        }
                    },
                };
                match self.insert(held, observed, hash, item) {
                    Ok(InsertResult::Index(index)) => {
                        *slot = index;
                        break;
                    }
                    Ok(InsertResult::Prepare(preparation)) => {
                        if let Some(held) = writer.take()
                            && let Err(error) = held.finish()
                        {
                            result = Err(error);
                            break 'keys;
                        }
                        if let Err(error) = self.prepare(preparation) {
                            result = Err(error);
                            break 'keys;
                        }
                    }
                    Err(error) => {
                        result = Err(error);
                        break 'keys;
                    }
                }
            }
        }
        match writer {
            Some(writer) => writer.finish().and(result),
            None => result,
        }
    }

    /// See [`ThreadTable::resolve`].
    fn resolve(&self, index: Index<R>) -> Option<R::Key<'_>> {
        if index.0 >= self.header().publication.count.load(Ordering::Acquire) {
            return None;
        }
        // SAFETY: the slot of a published index was written before the count
        // was released and is never written again. So is its arena record.
        // The table wrote the item from `R::encode`.
        unsafe {
            let slot = self.mem.read_slot(index.0)?;
            Some(R::decode(R::Storage::load(&self.mem, slot)))
        }
    }

    fn len(&self) -> usize {
        usize_from(self.header().publication.count.load(Ordering::Acquire))
    }

    const fn header(&self) -> &Header {
        // SAFETY: `new` wrote the header at `base`, in committed memory. It
        // holds only atomics, so shared references are fine across threads.
        unsafe { self.base.cast::<Header>().as_ref() }
    }

    /// Takes both writer locks, and recovers if the last writer died.
    fn writer(&self) -> Result<Writer<'_, R>, Error> {
        loop {
            let thread_lock = self.thread_lock.try_lock().ok_or(Error::Busy)?;
            if self.broken.load(Ordering::Acquire) {
                return Err(Error::InvalidData);
            }
            self.process_lock
                .try_acquire()
                .map_err(|error| match error {
                    LockError::Busy => Error::Busy,
                    LockError::Failed => Error::InvalidData,
                })?;
            let mut writer = Writer {
                table: self,
                thread_lock: Some(thread_lock),
                clean: false,
            };
            // Acquire what the last writer published, and order every write
            // below after the mark.
            match self.header().dirty.0.swap(1, Ordering::AcqRel) {
                0 => {}
                // A failed or deferred recovery leaves the mark set.
                1 => {
                    if let Some(preparation) = self.recover()? {
                        writer.finish()?;
                        self.prepare(preparation)?;
                        continue;
                    }
                }
                _ => return Err(Error::InvalidData),
            }
            writer.clean = true;
            return Ok(writer);
        }
    }

    /// Searches regions `from..to` (sealed region indices) for `item`.
    fn search_sealed(
        &self,
        from: u32,
        to: u32,
        hash: u64,
        item: <R::Storage as Storage>::Item<'_>,
    ) -> Option<u32> {
        let regions = self
            .regions
            .get(usize_from(from)..usize_from(to).min(self.region_count))?;
        regions.iter().find_map(|region| {
            // SAFETY: the region is sealed, so its bytes no longer change.
            let bytes = unsafe { self.bytes(region) };
            let view = HashTableRef::new(bytes, region.groups).ok()?;
            // SAFETY: sealed buckets name published records.
            let bucket = view.find(hash, |b| unsafe { R::Storage::matches(&self.mem, b, item) })?;
            Some(R::Storage::index(bucket))
        })
    }

    /// Finds or inserts `item` with the writer locks held.
    fn insert(
        &self,
        writer: &mut Writer<'_, R>,
        observed: u32,
        hash: u64,
        item: <R::Storage as Storage>::Item<'_>,
    ) -> Result<InsertResult<R>, Error> {
        let header = self.header();
        let publication = &header.publication;
        let sealed = publication.sealed.load(Ordering::Acquire);
        // Regions sealed while this writer waited may hold the key.
        if let Some(index) = self.search_sealed(observed, sealed, hash, item) {
            return Ok(InsertResult::Index(Index::new(index)));
        }
        let index = usize_from(sealed);
        let region = self.region(index).ok_or(Error::Full)?;
        let count = publication.count.load(Ordering::Relaxed);
        if !(region.first_index..region.end_index()).contains(&count) {
            return Err(Error::InvalidData);
        }
        // SAFETY: the locks are held and the region is current, so no one
        // else reads or writes its bytes.
        let bytes = unsafe { self.region_mut(index) };
        let len = usize_from(count - region.first_index);
        let mut index_table =
            HashTable::reopen(bytes, region.groups, len).map_err(|_| Error::InvalidData)?;
        // SAFETY: the current region's buckets name published records.
        let vacant =
            match index_table.entry(hash, |b| unsafe { R::Storage::matches(&self.mem, b, item) }) {
                Entry::Occupied(bucket) => {
                    return Ok(InsertResult::Index(Index::new(R::Storage::index(bucket))));
                }
                Entry::Vacant(vacant) => vacant,
                // The insert that fills a region seals it.
                Entry::Full => return Err(Error::InvalidData),
            };

        // Prepare everything first, so a failure publishes no new record.
        let record_size = R::Storage::record_size(item)?;
        let arena_start = header.arena_used.0.load(Ordering::Relaxed);
        let arena_end = arena_start
            .checked_add(record_size)
            .filter(|&end| end <= self.arena_len)
            .ok_or(Error::Full)?;
        let fills_region = count + 1 == region.end_index();
        if fills_region && index + 1 < self.region_count && !self.region_prepared(index + 1) {
            return Ok(InsertResult::Prepare(Preparation::Region(index + 1)));
        }
        let slot_end = usize_from(count + 1)
            .checked_mul(size_of::<<R::Storage as Storage>::Slot>())
            .and_then(|len| self.slots_offset.checked_add(len))
            .ok_or(Error::InvalidData)?;
        if slot_end > self.slots_prepared.load(Ordering::Acquire) {
            return Ok(InsertResult::Prepare(Preparation::Slots(slot_end)));
        }
        if record_size > 0 {
            let end = self.arena_offset + arena_end;
            if end > self.arena_prepared.load(Ordering::Acquire) {
                return Ok(InsertResult::Prepare(Preparation::Arena(end)));
            }
        }

        writer.clean = false;
        // SAFETY: the locks are held, and the record's arena bytes are
        // committed and past the cursor, so no one reads them.
        let slot = unsafe { R::Storage::store(&self.mem, item, arena_start)? };
        // SAFETY: the slot's page is committed, and `count` is not yet
        // published, so no one reads it.
        unsafe { self.mem.write_slot(count, slot) };
        // The commit point: from here on the index is visible to readers.
        publication.count.store(count + 1, Ordering::Release);
        vacant.insert(R::Storage::bucket(slot, count));
        header.arena_used.0.store(arena_end, Ordering::Relaxed);
        if fills_region {
            // Readers search the region without locks once this is visible.
            publication.sealed.store(sealed + 1, Ordering::Release);
        }
        writer.clean = true;
        Ok(InsertResult::Index(Index::new(count)))
    }

    /// Rebuilds after a writer died: the current region's hash table from
    /// the published indices, the arena cursor from the last published record,
    /// and the seal of a full region.
    fn recover(&self) -> Result<Option<Preparation>, Error> {
        let header = self.header();
        let publication = &header.publication;
        // Read-modify-writes observe the latest values, so nothing a reader
        // may have seen is rolled back.
        let sealed = publication.sealed.fetch_add(0, Ordering::Acquire);
        let count = publication.count.fetch_add(0, Ordering::Acquire);
        let index = usize_from(sealed);
        let current = if let Some(region) = self.region(index) {
            if !(region.first_index..=region.end_index()).contains(&count) {
                return Err(Error::InvalidData);
            }
            Some(region)
        } else if index == self.region_count && count == self.mem.max_indices {
            None
        } else {
            return Err(Error::InvalidData);
        };

        if let Some(region) = current
            && count == region.end_index()
            && index + 1 < self.region_count
            && !self.region_prepared(index + 1)
        {
            return Ok(Some(Preparation::Region(index + 1)));
        }

        if let Some(region) = current {
            // SAFETY: the locks are held and the region is not sealed, so no
            // one else reads or writes its bytes.
            let bytes = unsafe { self.region_mut(index) };
            let mut table =
                HashTable::<<R::Storage as Storage>::Bucket>::reopen(bytes, region.groups, 0)
                    .map_err(|_| Error::InvalidData)?;
            table.clear();
            for index in region.first_index..count {
                // SAFETY: `index` is published, so its slot and record are
                // written and never change; the table wrote the item.
                let (slot, key) = unsafe {
                    let slot = self.mem.read_slot(index).ok_or(Error::InvalidData)?;
                    (slot, R::decode(R::Storage::load(&self.mem, slot)))
                };
                let hash = FixedState::default().hash_one(key);
                table
                    .insert_unique(hash, R::Storage::bucket(slot, index))
                    .map_err(|_| Error::InvalidData)?;
            }
        }

        let arena_used = match count.checked_sub(1) {
            None => 0,
            // SAFETY: the last index is published.
            Some(last) => unsafe {
                let slot = self.mem.read_slot(last).ok_or(Error::InvalidData)?;
                R::Storage::record_end(&self.mem, slot).ok_or(Error::InvalidData)?
            },
        };
        header.arena_used.0.store(arena_used, Ordering::Relaxed);

        if let Some(region) = current
            && count == region.end_index()
        {
            publication.sealed.store(sealed + 1, Ordering::Release);
        }
        Ok(None)
    }

    fn region(&self, index: usize) -> Option<Region> {
        self.regions
            .get(index)
            .copied()
            .filter(|_| index < self.region_count)
    }

    fn region_prepared(&self, index: usize) -> bool {
        self.regions_prepared.load(Ordering::Acquire) & (1_u32 << index) != 0
    }

    /// Soft-populates a whole region without changing its contents.
    fn soft_populate_region(&self, index: usize) -> Result<(), Error> {
        let region = self.region(index).ok_or(Error::InvalidData)?;
        if self.region_prepared(index) {
            return Ok(());
        }
        // SAFETY: the page-aligned region lies within the live reservation.
        let start = unsafe { self.base.add(region.offset) };
        // SAFETY: as above; the reservation remains live throughout this call.
        if !unsafe { os::soft_populate(start, region.len, self.page) } {
            return Err(Error::OutOfMemory);
        }
        self.regions_prepared
            .fetch_or(1_u32 << index, Ordering::Release);
        Ok(())
    }

    /// Prepares the requested range without holding either writer lock.
    fn prepare(&self, preparation: Preparation) -> Result<(), Error> {
        match preparation {
            Preparation::Region(index) => self.soft_populate_region(index),
            Preparation::Slots(end) => self.prepare_to(&self.slots_prepared, end),
            Preparation::Arena(end) => self.prepare_to(&self.arena_prepared, end),
        }
    }

    /// Soft-populates through reservation offset `end`, if needed.
    fn prepare_to(&self, mark: &AtomicUsize, end: usize) -> Result<(), Error> {
        let prepared = mark.load(Ordering::Acquire);
        if end <= prepared {
            return Ok(());
        }
        let new_mark = end
            .checked_next_multiple_of(self.page)
            .map_or(self.total, |mark| mark.min(self.total));
        // SAFETY: `prepared..new_mark` is page-aligned and within the live reservation.
        let ok =
            unsafe { os::soft_populate(self.base.add(prepared), new_mark - prepared, self.page) };
        if !ok {
            return Err(Error::OutOfMemory);
        }
        // Another thread may have prepared a longer range concurrently.
        mark.fetch_max(new_mark, Ordering::Release);
        Ok(())
    }

    /// The bytes of a region.
    ///
    /// # Safety
    ///
    /// No one writes the region while the slice lives.
    const unsafe fn bytes(&self, region: &Region) -> &[u8] {
        // SAFETY: the region lies within the reservation (`Plan`); the caller
        // rules out writers.
        unsafe { core::slice::from_raw_parts(self.base.add(region.offset).as_ptr(), region.len) }
    }

    /// The bytes of region `index`, for writing.
    ///
    /// # Safety
    ///
    /// `index` is below `region_count`, and no one else reads or writes the
    /// region while the slice lives.
    #[expect(clippy::mut_from_ref, reason = "exclusivity comes from the locks")]
    unsafe fn region_mut(&self, index: usize) -> &mut [u8] {
        let region = self.region(index).unwrap_or_default();
        // SAFETY: the region lies within the reservation (`Plan`); the caller
        // guarantees exclusive access.
        unsafe {
            core::slice::from_raw_parts_mut(self.base.add(region.offset).as_ptr(), region.len)
        }
    }
}

/// The building block under the public table types: a handle, counted per
/// process, to a table's private page. What differs between the types is
/// decided when it is created: whether the reservation is shared with forked
/// children, and whether there is a process lock.
#[repr(transparent)]
struct Handle<R: Record + ?Sized>(NonNull<Local<R>>);

// SAFETY: the handle points to `Local`, which is `Send` and `Sync`, and the
// handle count is atomic.
unsafe impl<R: Record + ?Sized> Send for Handle<R> {}
// SAFETY: as above.
unsafe impl<R: Record + ?Sized> Sync for Handle<R> {}

/// The most handles a process can hold to one table.
const MAX_HANDLES: usize = isize::MAX.cast_unsigned();

impl<R: Record + ?Sized> Handle<R> {
    /// Reserves and creates a table holding only the zero value, at index 0.
    fn new(config: Config, process_lock: ProcessLock, shared: bool) -> Result<Self, Error> {
        let page = os::page_size().ok_or(Error::Unsupported)?;
        let local = Local::<R>::create(config, process_lock, shared, page)?;
        let Some(at) = os::map_private(local.page_len) else {
            // SAFETY: nothing uses the new reservation.
            unsafe { os::release(local.base, local.total) };
            return Err(Error::OutOfMemory);
        };
        let at = at.cast::<Local<R>>();
        // SAFETY: the page is new, committed, page-aligned and large enough.
        unsafe { at.write(local) };
        let table = Self(at);
        if let Err(error) = table.local().initialize() {
            // SAFETY: this is the only handle.
            unsafe { table.destroy() };
            return Err(error);
        }
        Ok(table)
    }

    /// [`Self::new`], then interns `reserved` in order, writing value `i`'s
    /// index to `indices[i]`. The table is still private to this call, so
    /// nothing can hold its locks: interning cannot be busy. See
    /// [`with_reserved_in`].
    fn with_reserved_by<T>(
        config: Config,
        process_lock: ProcessLock,
        shared: bool,
        reserved: &[T],
        indices: &mut [Index<R>],
        key: impl Fn(&T) -> R::Key<'_>,
    ) -> Result<Self, Error> {
        with_reserved_in(
            || Self::new(config, process_lock, shared),
            |table, k| table.intern(k),
            reserved,
            indices,
            key,
        )
    }

    fn try_clone(&self) -> Result<Self, Error> {
        let handles = &self.local().handles;
        // Relaxed, as for `Arc`: a new handle is made from an existing one,
        // which already keeps the table alive.
        if handles.fetch_add(1, Ordering::Relaxed) >= MAX_HANDLES {
            handles.fetch_sub(1, Ordering::Relaxed);
            return Err(Error::Full);
        }
        Ok(Self(self.0))
    }

    /// Unmaps this process's view now, whatever the handle count.
    ///
    /// # Safety
    ///
    /// No other operation on this table may be in progress in this process.
    /// Afterwards, do not use or drop any other handle to this table, or
    /// use any reference or pointer into its memory, including borrows
    /// returned by [`Self::resolve`].
    pub unsafe fn destroy(self) {
        let local = core::mem::ManuallyDrop::new(self).0;
        // SAFETY: the caller rules out every other use.
        unsafe { Local::unmap(local) };
    }

    /// Gives up the handle without dropping it, for FFI. Rebuild it with
    /// [`Self::from_raw`].
    #[must_use]
    pub fn into_raw(self) -> NonNull<core::ffi::c_void> {
        core::mem::ManuallyDrop::new(self).0.cast()
    }

    /// Takes back a handle given up by [`Self::into_raw`].
    ///
    /// # Safety
    ///
    /// `raw` came from `into_raw` on a table of the same type and `R`, in
    /// this process, and each `into_raw` is matched by at most one
    /// `from_raw`.
    #[must_use]
    pub const unsafe fn from_raw(raw: NonNull<core::ffi::c_void>) -> Self {
        Self(raw.cast())
    }

    /// Returns the index of `key`, adding it if it is new.
    ///
    /// A key found in a sealed region needs no lock. Otherwise this takes the
    /// writer locks, so even a key that is present can get
    /// [`Error::Busy`].
    ///
    /// # Errors
    ///
    /// See [`Error`]. An error leaves the table unchanged, except
    /// [`Error::InvalidData`] after a lock could not be released: the value
    /// may then have been added, and this process stops writing.
    pub fn intern(&self, key: R::Key<'_>) -> Result<Index<R>, Error> {
        self.local().intern(key)
    }

    /// See [`ThreadTable::intern_slice`].
    pub fn intern_slice(&self, keys: &[R::Key<'_>], out: &mut [Index<R>]) -> Result<(), Error> {
        self.local().intern_slice(keys, out)
    }

    /// The value with index `index`, or `None` if no such index has been
    /// published.
    #[must_use]
    pub fn resolve(&self, index: Index<R>) -> Option<R::Key<'_>> {
        self.local().resolve(index)
    }

    /// The number of published indices, including the zero value's.
    #[must_use]
    pub fn len(&self) -> usize {
        self.local().len()
    }

    /// Always false: every table holds the zero value.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The most indices the table can hold.
    #[must_use]
    pub const fn capacity(&self) -> usize {
        usize_from(self.local().mem.max_indices)
    }

    /// The size of the reservation, in bytes of address space.
    #[must_use]
    pub const fn reserved_bytes(&self) -> usize {
        self.local().total
    }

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
    #[cfg(unix)]
    pub fn prepare_fork(&self) -> ForkGuard<'_> {
        ForkGuard {
            _thread_lock: self.local().thread_lock.lock(),
            _not_send: PhantomData,
        }
    }

    /// [`Self::prepare_fork`] for callers without a guard (FFI): takes this
    /// process's thread lock and keeps it held until
    /// [`Self::finish_fork`].
    ///
    /// Preparing again before finishing does nothing, so a caller that
    /// reaches one table through several handles (a profile's and its own
    /// clone) does not wait on itself. Prepare from the thread that forks.
    #[cfg(unix)]
    pub fn prepare_fork_unguarded(&self) {
        let local = self.local();
        if local.fork_prepared.load(Ordering::Acquire) {
            return;
        }
        core::mem::forget(local.thread_lock.lock());
        local.fork_prepared.store(true, Ordering::Release);
    }

    /// Releases the thread lock taken by [`Self::prepare_fork_unguarded`]:
    /// call it in the parent and in the child after `fork`. The first call
    /// after a prepare releases the lock; any other does nothing.
    #[cfg(unix)]
    pub fn finish_fork(&self) {
        let local = self.local();
        if local.fork_prepared.swap(false, Ordering::AcqRel) {
            // SAFETY: the flag was set, so `prepare_fork_unguarded` holds the
            // lock (in a child, inherited across `fork`), and only the one
            // call that cleared the flag releases it.
            unsafe { local.thread_lock.force_unlock() };
        }
    }

    const fn local(&self) -> &Local<R> {
        // SAFETY: a live handle keeps the page mapped.
        unsafe { self.0.as_ref() }
    }
}

impl<R: Record + ?Sized> Drop for Handle<R> {
    fn drop(&mut self) {
        // Release, so this handle's uses happen before the unmap; the last
        // handle's acquire fence pairs with it.
        if self.local().handles.fetch_sub(1, Ordering::Release) != 1 {
            return;
        }
        atomic::fence(Ordering::Acquire);
        // SAFETY: this was the last handle in this process.
        unsafe { Local::unmap(self.0) };
    }
}

impl<R: Record + ?Sized> fmt::Debug for Handle<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let local = self.local();
        f.debug_struct("Table")
            .field("len", &local.len())
            .field("capacity", &self.capacity())
            .field("regions", &local.region_count)
            .field("reserved_bytes", &local.total)
            .finish_non_exhaustive()
    }
}

/// Both writer locks. Releasing clears the dirty marker unless a mutation
/// was left unfinished.
struct Writer<'t, R: Record + ?Sized> {
    table: &'t Local<R>,
    thread_lock: Option<SpinLockGuard<'t>>,
    clean: bool,
}

impl<R: Record + ?Sized> Writer<'_, R> {
    fn finish(mut self) -> Result<(), Error> {
        self.release()
    }

    fn release(&mut self) -> Result<(), Error> {
        let Some(thread_lock) = self.thread_lock.take() else {
            return Ok(());
        };
        if self.clean {
            self.table.header().dirty.0.store(0, Ordering::Release);
        }
        let released = self.table.process_lock.release();
        if released.is_err() {
            // Fail closed: no thread of this process may write while its
            // process lock state is unknown.
            self.table.broken.store(true, Ordering::Release);
        }
        // Only now can another thread of this process take the thread lock.
        drop(thread_lock);
        released.map_err(|_| Error::InvalidData)
    }
}

impl<R: Record + ?Sized> Drop for Writer<'_, R> {
    fn drop(&mut self) {
        // Early returns release here; `finish` reports release errors.
        let _ = self.release();
    }
}
