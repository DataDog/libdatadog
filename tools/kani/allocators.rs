// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Test allocators shared by the Kani proofs of several crates.
//!
//! This file is not a crate: the crates whose proofs use it are published, and a published crate
//! can't depend on an unpublished one, even as a dev-dependency that only Kani uses. Each crate
//! includes it at its root instead, only under Kani:
//!
//! ```ignore
//! #[cfg(kani)]
//! #[path = "../../tools/kani/allocators.rs"]
//! mod kani_allocators;
//! ```
//!
//! Normal builds skip the module, so the file isn't needed outside this repository: `cargo package`
//! leaves it out and the packaged crate still builds. It uses only `core`, `allocator_api2` and
//! `kani`, so `no_std` crates can include it.

use allocator_api2::alloc::{AllocError, Allocator};
use core::alloc::Layout;
use core::cell::{Cell, UnsafeCell};
use core::ptr::NonNull;

/// Underlying allocator for proofs: hands out at most one block at a time, from a `CAPACITY`-byte
/// buffer it owns. The block starts at a symbolic offset of up to `MAX_OFFSET` bytes into the
/// buffer, and is over-allocated by a symbolic `extra` of up to `MAX_EXTRA` bytes (both fixed for
/// the stub's lifetime). `allocate` may fail on any call, and fails while a block is live, for
/// requests larger than `MAX_REQUEST`, and for alignments the block's start doesn't have.
///
/// `deallocate` asserts what the [`Allocator`] contract requires of the caller: the pointer is the
/// live block, and the layout fits it (the alignment requested, and a size between the size
/// requested and the length returned, inclusive). The block is then no longer live, so freeing it
/// twice fails.
pub(crate) struct OneBlockStub<
    const CAPACITY: usize,
    const MAX_OFFSET: usize,
    const MAX_EXTRA: usize,
> {
    buffer: UnsafeCell<[u8; CAPACITY]>,
    offset: usize,
    extra: usize,
    /// The live block and the layout it was requested with.
    live: Cell<Option<(NonNull<[u8]>, Layout)>>,
}

impl<const CAPACITY: usize, const MAX_OFFSET: usize, const MAX_EXTRA: usize>
    OneBlockStub<CAPACITY, MAX_OFFSET, MAX_EXTRA>
{
    /// The largest request served: the room left in the buffer at the largest offset and with the
    /// largest over-allocation. Doesn't compile if the bounds exceed the capacity.
    pub(crate) const MAX_REQUEST: usize = CAPACITY - MAX_OFFSET - MAX_EXTRA;

    pub(crate) fn new() -> Self {
        Self {
            buffer: UnsafeCell::new([0; CAPACITY]),
            // A constant, not a symbolic value assumed to be 0, when there's no choice: CBMC
            // doesn't propagate assumptions, and a symbolic offset slows down every access to the
            // block.
            offset: if MAX_OFFSET == 0 {
                0
            } else {
                kani::any_where(|offset| *offset <= MAX_OFFSET)
            },
            extra: kani::any_where(|extra| *extra <= MAX_EXTRA),
            live: Cell::new(None),
        }
    }

    /// Whether a block was allocated and not deallocated.
    pub(crate) fn is_live(&self) -> bool {
        self.live.get().is_some()
    }
}

// SAFETY: the block is in `buffer`, which lives as long as the stub, and only one block is live.
unsafe impl<const CAPACITY: usize, const MAX_OFFSET: usize, const MAX_EXTRA: usize> Allocator
    for OneBlockStub<CAPACITY, MAX_OFFSET, MAX_EXTRA>
{
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        // SAFETY: `offset <= MAX_OFFSET <= CAPACITY`, so this is inside `buffer` or one past its
        // end.
        let start = unsafe { self.buffer.get().cast::<u8>().add(self.offset) };
        let fails = kani::any::<bool>()
            || self.is_live()
            || layout.size() > Self::MAX_REQUEST
            || !(start as usize).is_multiple_of(layout.align());
        if fails {
            return Err(AllocError);
        }
        // At most `MAX_REQUEST + MAX_EXTRA` bytes from `offset <= MAX_OFFSET`: inside `buffer`.
        let block =
            NonNull::slice_from_raw_parts(NonNull::new(start).unwrap(), layout.size() + self.extra);
        self.live.set(Some((block, layout)));
        Ok(block)
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        let (block, requested) = self.live.take().expect("deallocated without a live block");
        assert_eq!(ptr, block.cast::<u8>(), "deallocated another pointer");
        assert_eq!(
            layout.align(),
            requested.align(),
            "deallocated with another alignment"
        );
        assert!(
            requested.size() <= layout.size() && layout.size() <= block.len(),
            "deallocated with a size that doesn't fit the block"
        );
    }
}
