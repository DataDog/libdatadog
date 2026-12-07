// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Bump allocators over stack-resident or heap-allocated slabs, implementing the `allocator_api2`
//! [`Allocator`] trait.
//!
//! Callers choose between two owned entry points backed by the same slab allocation logic:
//! - [`StackBump`]: inline stack-resident buffer of `N` bytes, freely movable when unborrowed.
//! - [`ScratchBump`]: reusable heap-allocated slab that can be reused between scopes via
//!   [`ScratchBump::reset`].
//!
//! Requests that the backing slab cannot serve transparently fall back to [`Global`] and are freed
//! on deallocation. An under-sized slab therefore degrades performance, never correctness.

use allocator_api2::alloc::{AllocError, Allocator, Global};
use core::alloc::Layout;
use core::cell::{Cell, UnsafeCell};
use core::mem::MaybeUninit;
use core::ptr::NonNull;
use std::borrow::Cow;

/// Alignment of [`AlignedStorage`] and [`ScratchBump`]'s heap slab so pointer-sized requests don't
/// waste alignment padding at the start of the buffer.
const SLAB_ALIGN: usize = 8;

/// Inline storage. The buffer is minimally 8-aligned so we don't lose capacity when allocating
/// pointers from an initially unaligned address.
#[repr(align(8))]
struct AlignedStorage<const N: usize>([MaybeUninit<u8>; N]);

/// Borrowed view over a caller-managed `(base, cap)` slab and its relative byte `cursor`.
///
/// Storing the cursor as an offset rather than a pointer allows [`StackBump`] to remain freely
/// movable while sharing the exact same implementation with [`ScratchBump`]. Both types construct a
/// `SlabView` on demand. The [SlabView] machinery is mostly inlined in practice.
#[derive(Clone, Copy)]
struct SlabView<'a> {
    base: NonNull<u8>,
    cap: usize,
    cursor: &'a Cell<usize>,
}

impl<'a> SlabView<'a> {
    /// Constructs a [`SlabView`] over `[base, base + cap)` with relative byte offset `cursor`.
    ///
    /// # Safety
    ///
    /// `base` must point to a valid, uniquely-owned allocation of at least `cap` bytes (with
    /// `cap <= isize::MAX`) that remains live, unmoved, and unreset for `'a`, and
    /// `cursor.get() <= cap`.
    #[inline]
    unsafe fn new(base: NonNull<u8>, cap: usize, cursor: &'a Cell<usize>) -> Self {
        debug_assert!(cap <= isize::MAX as usize);
        debug_assert!(cursor.get() <= cap);
        Self { base, cap, cursor }
    }

    /// Whether `ptr` points inside the backing slab `[base, base + cap]`, i.e. the block was
    /// granted from it.
    ///
    /// Returns `false` when `cap == 0` (empty slab delegates all requests to [`Global`]). For
    /// non-empty slabs, checks the block's extent (`off + size <= cap`) rather than its start
    /// address alone, so zero-sized blocks granted at the boundary address `base + cap` — one past
    /// the end, a valid zero-sized block — are recognized too. `layout` must match the one the
    /// block was allocated with, as the [`Allocator`] contract guarantees for `deallocate`.
    #[inline]
    fn is_in_slab(self, ptr: NonNull<u8>, layout: Layout) -> bool {
        if self.cap == 0 {
            return false;
        }

        let Some(off) = ptr.addr().get().checked_sub(self.base.addr().get()) else {
            return false;
        };

        off <= self.cap && layout.size() <= self.cap - off
    }

    /// Bump-allocate `layout` out of the backing slab, or `None` if it doesn't fit.
    fn allocate_in_slab(self, layout: Layout) -> Option<NonNull<[u8]>> {
        if self.cap == 0 {
            return None;
        }

        let cur = self.cursor.get();
        // SAFETY: `cur <= self.cap` within the single allocation rooted at `self.base`.
        let cur_ptr = unsafe { self.base.add(cur) };
        let pad = cur_ptr.align_offset(layout.align());
        let start = cur.checked_add(pad)?;
        let new_cur = start.checked_add(layout.size())?;

        if new_cur > self.cap {
            return None;
        }

        self.cursor.set(new_cur);
        // SAFETY: `start + layout.size() == new_cur <= self.cap`, so `ptr` stays within
        // `[self.base, self.base + self.cap]` and preserves `self.base`'s provenance.
        // `start == self.cap` only happens for zero-sized requests at an exhausted non-empty slab,
        // where `self.base + self.cap` is a valid one-past-the-end address.
        let ptr = unsafe { self.base.add(start) };
        Some(NonNull::slice_from_raw_parts(ptr, layout.size()))
    }

    /// Allocates `layout` from the slab, falling back to [`Global`] if it doesn't fit.
    #[inline]
    fn allocate(self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        match self.allocate_in_slab(layout) {
            Some(block) => Ok(block),
            None => Global.allocate(layout),
        }
    }

    /// Deallocates `ptr` (no-op for in-slab blocks; forwards to [`Global`] otherwise).
    ///
    /// # Safety
    ///
    /// Same contract as [`Allocator::deallocate`] for blocks previously allocated via this slab.
    #[inline]
    unsafe fn deallocate(self, ptr: NonNull<u8>, layout: Layout) {
        if self.is_in_slab(ptr, layout) {
            return;
        }

        // SAFETY: `ptr` lies outside the slab so it came from `Global::allocate` with `layout`.
        unsafe { Global.deallocate(ptr, layout) }
    }

    /// Grows `ptr` from `old_layout` to `new_layout`, growing in-place when `ptr` is the last
    /// in-slab allocation and enough space remains.
    ///
    /// # Safety
    ///
    /// Same contract as [`Allocator::grow`] for blocks previously allocated via this slab.
    #[inline]
    unsafe fn grow(
        self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        debug_assert!(
            new_layout.size() >= old_layout.size(),
            "`new_layout.size()` must be greater than or equal to `old_layout.size()`",
        );

        if !self.is_in_slab(ptr, old_layout) {
            // SAFETY: `ptr` lies outside the slab so it came from `Global` with `old_layout`.
            return unsafe { Global.grow(ptr, old_layout, new_layout) };
        }

        let cur = self.cursor.get();
        let ptr_off = ptr.addr().get() - self.base.addr().get();
        let is_last = ptr_off + old_layout.size() == cur;
        let aligned = ptr.addr().get() & (new_layout.align() - 1) == 0;

        // If the allocation is the last, and there's enough space, we can grow in place.
        if is_last && aligned {
            let extra = new_layout.size() - old_layout.size();
            if extra <= self.cap - cur {
                self.cursor.set(cur + extra);
                // SAFETY: `ptr_off + new_layout.size() == cur + extra <= self.cap`, so `start`
                // stays within `[self.base, self.base + self.cap]` and carries `self.base`'s full
                // slab provenance.
                let start = unsafe { self.base.add(ptr_off) };
                return Ok(NonNull::slice_from_raw_parts(start, new_layout.size()));
            }
        }

        // Otherwise, we duplicate the implementation of `std` default implementation for `grow`:
        // allocate a fresh chunk and copy.

        let new_ptr = self.allocate(new_layout)?;
        // SAFETY: `ptr` is valid for `old_layout.size()` bytes, `new_ptr` is valid for
        // `new_layout.size() >= old_layout.size()` bytes, and the two blocks do not overlap.
        //
        // `ptr` is in-slab so deallocating it is a no-op.
        unsafe {
            core::ptr::copy_nonoverlapping(
                ptr.as_ptr(),
                new_ptr.as_ptr().cast::<u8>(),
                old_layout.size(),
            );
        }
        Ok(new_ptr)
    }

    /// Shrinks `ptr` from `old_layout` to `new_layout`, rewinding `cursor` when `ptr` is the last
    /// in-slab allocation and alignment is satisfied.
    ///
    /// # Safety
    ///
    /// Same contract as [`Allocator::shrink`] for blocks previously allocated via this slab.
    #[inline]
    unsafe fn shrink(
        self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        debug_assert!(
            new_layout.size() <= old_layout.size(),
            "`new_layout.size()` must be smaller than or equal to `old_layout.size()`",
        );

        if !self.is_in_slab(ptr, old_layout) {
            // SAFETY: `ptr` lies outside the slab so it came from `Global` with `old_layout`.
            return unsafe { Global.shrink(ptr, old_layout, new_layout) };
        }

        let aligned = ptr.addr().get() & (new_layout.align() - 1) == 0;

        if aligned {
            let cur = self.cursor.get();
            let ptr_off = ptr.addr().get() - self.base.addr().get();

            // As for grow, if `ptr` is the last allocation, we shrink it in place and reclaim the
            // bytes for the allocator.
            if ptr_off + old_layout.size() == cur {
                self.cursor.set(ptr_off + new_layout.size());
                // SAFETY: `ptr_off + new_layout.size() <= cur <= self.cap`, so `start` stays
                // within `[self.base, self.base + self.cap]` with full slab provenance.
                let start = unsafe { self.base.add(ptr_off) };
                return Ok(NonNull::slice_from_raw_parts(start, new_layout.size()));
            }

            // Otherwise, we can't really deallocate in the middle of the slab, so we do nothing and
            // return a shrunk view.
            return Ok(NonNull::slice_from_raw_parts(ptr, new_layout.size()));
        }

        // Same as `std` default impl: if the requested alignment is different, we have to
        // re-allocate and copy over.

        let new_ptr = self.allocate(new_layout)?;
        // SAFETY: `ptr` is valid for `old_layout.size() >= new_layout.size()` bytes, `new_ptr` is
        // valid for `new_layout.size()` bytes, and the two blocks do not overlap.
        //
        // `ptr` is in-slab so deallocating it is a no-op.
        unsafe {
            core::ptr::copy_nonoverlapping(
                ptr.as_ptr(),
                new_ptr.as_ptr().cast::<u8>(),
                new_layout.size(),
            );
        }
        Ok(new_ptr)
    }

    /// Copies `s` into the backing slab, returning a borrowed `&str` if it fits, or `None` if the
    /// remaining slab capacity is insufficient (never falling back to [`Global`], so nothing can
    /// leak on reset or drop).
    #[inline]
    fn alloc_str_in_slab(self, s: &str) -> Option<&'a str> {
        if s.is_empty() {
            return Some("");
        }

        let layout = Layout::from_size_align(s.len(), 1).ok()?;
        let block = self.allocate_in_slab(layout)?;
        let ptr = block.cast::<u8>().as_ptr();

        // SAFETY: `allocate_in_slab` returned a unique, valid, writable slice of `s.len()` bytes
        // inside the slab, valid for `'a`.
        //
        // The bytes of `s` are valid UTF-8 since it's a `&str`.
        unsafe {
            core::ptr::copy_nonoverlapping(s.as_ptr(), ptr, s.len());
            let bytes = core::slice::from_raw_parts(ptr, s.len());
            Some(core::str::from_utf8_unchecked(bytes))
        }
    }

    /// Copies `s` into the backing slab when space allows (`Cow::Borrowed`), or falls back to an
    /// owned `String` (`Cow::Owned`) on overflow so it is freed normally on drop.
    #[allow(dead_code)]
    #[inline]
    fn alloc_cow_str(self, s: &str) -> Cow<'a, str> {
        match self.alloc_str_in_slab(s) {
            Some(slab_str) => Cow::Borrowed(slab_str),
            None => Cow::Owned(s.to_owned()),
        }
    }
}

/// A bump allocator handing out sub-ranges of an inline `N`-byte stack-resident buffer.
///
/// Intended usage: declare a [`StackBump`] as a local (so the buffer lives on the stack), then
/// pass `&bump` to allocator-aware collections.
///
/// # Semantics
///
/// - Allocation is a pointer bump: bytes are handed out sequentially and never reused until
///   [`Self::reset`] or drop. This is only suitable for build-then-drop scratch usage, not for
///   collections that repeatedly allocate and deallocate.
/// - Individual deallocation of inline blocks is a no-op: the whole buffer is reclaimed at once
///   when the [`StackBump`] value goes out of scope.
/// - Once the inline buffer is exhausted (or when `N == 0`), allocations transparently fall back to
///   [`Global`] and are freed on deallocation.
pub(crate) struct StackBump<const N: usize> {
    /// Inline storage. `UnsafeCell` provides the interior mutability required to hand out mutable
    /// raw views of sub-ranges of the buffer through `&self`.
    storage: UnsafeCell<AlignedStorage<N>>,
    /// Number of bytes handed out so far. Invariant: `cursor <= N`.
    cursor: Cell<usize>,
}

impl<const N: usize> StackBump<N> {
    pub(crate) const fn new() -> Self {
        Self {
            storage: UnsafeCell::new(AlignedStorage([MaybeUninit::uninit(); N])),
            cursor: Cell::new(0),
        }
    }

    /// Rewinds the bump cursor to the start of the buffer so it can be reused for the next scope.
    ///
    /// Taking `&mut self` guarantees no `&self`-backed collections or borrowed slices remain live.
    #[allow(dead_code)]
    #[inline]
    pub(crate) fn reset(&mut self) {
        self.cursor.set(0);
    }

    #[inline]
    fn base(&self) -> NonNull<u8> {
        // SAFETY: `self.storage.get()` points to a live `AlignedStorage<N>`, so it is non-null.
        unsafe { NonNull::new_unchecked(self.storage.get().cast::<u8>()) }
    }

    #[inline]
    fn view(&self) -> SlabView<'_> {
        // SAFETY: `self.base()` is valid and unmoved for `N` bytes while `&self` is borrowed,
        // `reset` requires `&mut self`, and `self.cursor.get() <= N`.
        unsafe { SlabView::new(self.base(), N, &self.cursor) }
    }

    /// Copies `s` into the inline buffer when space allows (`Cow::Borrowed`), or falls back to an
    /// owned `String` (`Cow::Owned`) on overflow so it is freed normally on drop.
    #[allow(dead_code)]
    #[inline]
    pub(crate) fn alloc_cow_str(&self, s: &str) -> Cow<'_, str> {
        self.view().alloc_cow_str(s)
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn capacity(&self) -> usize {
        N
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn used_bytes(&self) -> usize {
        self.cursor.get()
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn remaining_bytes(&self) -> usize {
        N - self.cursor.get()
    }

    #[cfg(test)]
    #[inline]
    fn is_in_slab(&self, ptr: NonNull<u8>, layout: Layout) -> bool {
        self.view().is_in_slab(ptr, layout)
    }

    #[cfg(test)]
    #[inline]
    fn allocate_in_slab(&self, layout: Layout) -> Option<NonNull<[u8]>> {
        self.view().allocate_in_slab(layout)
    }
}

// SAFETY: `allocate` hands out non-overlapping blocks from `self.storage` (advancing `cursor`),
// and `deallocate` never recycles inline memory while `&self` is borrowed (reclamation happens
// only in `reset(&mut self)` or on drop). Fallback blocks are forwarded verbatim to `Global`.
unsafe impl<const N: usize> Allocator for &StackBump<N> {
    #[inline]
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        self.view().allocate(layout)
    }

    #[inline]
    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        // SAFETY: caller upholds `Allocator::deallocate` contract for blocks allocated via `self`.
        unsafe { self.view().deallocate(ptr, layout) }
    }

    #[inline]
    unsafe fn grow(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        // SAFETY: caller upholds `Allocator::grow` contract for blocks allocated via `self`.
        unsafe { self.view().grow(ptr, old_layout, new_layout) }
    }

    #[inline]
    unsafe fn shrink(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        // SAFETY: caller upholds `Allocator::shrink` contract for blocks allocated via `self`.
        unsafe { self.view().shrink(ptr, old_layout, new_layout) }
    }
}

/// A resettable bump allocator owning a single heap-allocated slab.
///
/// Allocated once per payload and reused across scopes via [`Self::reset`]. Requests that don't
/// fit in the remaining slab transparently fall back to [`Global`] and are freed on deallocation.
#[allow(dead_code)]
pub(crate) struct ScratchBump {
    /// Start of the heap slab, or `NonNull::dangling()` when `cap == 0`.
    base: NonNull<u8>,
    /// Capacity of the heap slab in bytes (`0` when empty).
    cap: usize,
    /// Number of bytes handed out so far. Invariant: `cursor <= cap`.
    cursor: Cell<usize>,
}

#[allow(dead_code)]
impl ScratchBump {
    /// Allocates a single `cap`-byte heap slab. If `cap == 0` or allocation fails, creates an
    /// empty slab that delegates all requests to [`Global`].
    pub(crate) fn with_capacity(cap: usize) -> Self {
        let empty = Self {
            base: NonNull::dangling(),
            cap: 0,
            cursor: Cell::new(0),
        };

        if cap == 0 {
            return empty;
        }

        let Ok(layout) = Layout::from_size_align(cap, SLAB_ALIGN) else {
            return empty;
        };

        match Global.allocate(layout) {
            Ok(block) => Self {
                base: block.cast::<u8>(),
                cap,
                cursor: Cell::new(0),
            },
            Err(_) => empty,
        }
    }

    /// Rewinds the bump cursor to the start of the slab so it can be reused for the next scope
    /// (e.g. next span).
    ///
    /// Taking `&mut self` guarantees no `&self`-backed collections or borrowed slices remain live.
    #[inline]
    pub(crate) fn reset(&mut self) {
        self.cursor.set(0);
    }

    #[inline]
    fn view(&self) -> SlabView<'_> {
        // SAFETY: `self.base` is valid and unmoved for `self.cap` bytes while `&self` is borrowed,
        // `reset` requires `&mut self`, and `self.cursor.get() <= self.cap`.
        unsafe { SlabView::new(self.base, self.cap, &self.cursor) }
    }

    /// Copies `s` into the backing slab when space allows (`Cow::Borrowed`), or falls back to an
    /// owned `String` (`Cow::Owned`) on overflow so it is freed normally on drop.
    #[inline]
    pub(crate) fn alloc_cow_str(&self, s: &str) -> Cow<'_, str> {
        self.view().alloc_cow_str(s)
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn capacity(&self) -> usize {
        self.cap
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn used_bytes(&self) -> usize {
        self.cursor.get()
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn remaining_bytes(&self) -> usize {
        self.cap - self.cursor.get()
    }

    #[cfg(test)]
    #[inline]
    fn is_in_slab(&self, ptr: NonNull<u8>, layout: Layout) -> bool {
        self.view().is_in_slab(ptr, layout)
    }

    #[cfg(test)]
    #[inline]
    fn allocate_in_slab(&self, layout: Layout) -> Option<NonNull<[u8]>> {
        self.view().allocate_in_slab(layout)
    }
}

impl Drop for ScratchBump {
    fn drop(&mut self) {
        if self.cap > 0
            && let Ok(layout) = Layout::from_size_align(self.cap, SLAB_ALIGN)
        {
            // SAFETY: `self.base` was allocated from `Global` with this exact `layout` in
            // `with_capacity`, and no `&self` borrows can survive past `Drop`.
            unsafe { Global.deallocate(self.base, layout) };
        }
    }
}

// SAFETY: `allocate` hands out non-overlapping blocks from `self.base` (advancing `cursor`), and
// `deallocate` never recycles slab memory while `&self` is borrowed (reclamation happens only in
// `reset(&mut self)` or on drop). Fallback blocks are forwarded verbatim to `Global`.
unsafe impl Allocator for &ScratchBump {
    #[inline]
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        self.view().allocate(layout)
    }

    #[inline]
    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        // SAFETY: caller upholds `Allocator::deallocate` contract for blocks allocated via `self`.
        unsafe { self.view().deallocate(ptr, layout) }
    }

    #[inline]
    unsafe fn grow(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        // SAFETY: caller upholds `Allocator::grow` contract for blocks allocated via `self`.
        unsafe { self.view().grow(ptr, old_layout, new_layout) }
    }

    #[inline]
    unsafe fn shrink(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        // SAFETY: caller upholds `Allocator::shrink` contract for blocks allocated via `self`.
        unsafe { self.view().shrink(ptr, old_layout, new_layout) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use allocator_api2::vec::Vec as AllocVec;

    #[test]
    fn allocates_distinct_non_overlapping_aligned_blocks() {
        let bump = StackBump::<128>::new();
        let a = bump
            .allocate_in_slab(Layout::from_size_align(8, 8).unwrap())
            .unwrap();
        let b = bump
            .allocate_in_slab(Layout::from_size_align(16, 16).unwrap())
            .unwrap();

        let a_addr = a.cast::<u8>().addr().get();
        let b_addr = b.cast::<u8>().addr().get();
        assert_eq!(a.len(), 8);
        assert_eq!(b.len(), 16);
        assert_eq!(a_addr % 8, 0);
        assert_eq!(b_addr % 16, 0);
        // Distinct, non-overlapping ranges.
        assert!(a_addr + 8 <= b_addr);
        assert_eq!(bump.used_bytes(), b_addr + 16 - bump.base().addr().get());
        assert_eq!(bump.remaining_bytes(), 128 - bump.used_bytes());
    }

    #[test]
    fn alignment_beyond_storage_align_served_inline() {
        let bump = StackBump::<128>::new();
        let layout = Layout::from_size_align(32, 32).unwrap();

        let ptr = <&StackBump<128> as Allocator>::allocate(&&bump, layout).unwrap();
        assert_eq!(ptr.cast::<u8>().addr().get() % 32, 0);
        // The block is served inline even though 32 exceeds the buffer's own 8-byte
        // alignment: the bump rounds the absolute address up to the requested
        // alignment, consuming the block plus any alignment padding.
        assert!(bump.is_in_slab(ptr.cast(), layout));
        assert!(bump.used_bytes() >= 32);

        // Inline deallocation is a no-op.
        // SAFETY: the block was granted by a previous `allocate` call on this
        // allocator with this exact layout.
        unsafe { <&StackBump<128> as Allocator>::deallocate(&&bump, ptr.cast(), layout) };
    }

    #[test]
    fn alignment_padding_causes_fallback() {
        let bump = StackBump::<64>::new();
        // Consume an odd number of bytes with single-byte, align-1 requests, so the
        // cursor is not 8-aligned. The buffer being 8-aligned (`repr(align(8))`), any
        // subsequent align-32 request is then guaranteed a nonzero pad, whatever the
        // buffer's runtime address: `pad = -(base + cursor) & 31` is always in
        // `7..=31`, never 0.
        for _ in 0..57 {
            bump.allocate_in_slab(Layout::from_size_align(1, 1).unwrap())
                .unwrap();
        }
        assert_eq!(bump.used_bytes(), 57);

        // The 7 remaining bytes fit the block on size alone, but the alignment
        // padding doesn't: the request must be served by the global fallback, without
        // disturbing the bump cursor.
        let layout = Layout::from_size_align(7, 32).unwrap();
        let ptr = <&StackBump<64> as Allocator>::allocate(&&bump, layout).unwrap();
        assert!(!bump.is_in_slab(ptr.cast(), layout));
        assert_eq!(ptr.cast::<u8>().addr().get() % 32, 0);
        assert_eq!(bump.used_bytes(), 57);
        // SAFETY: the block was granted by a previous `allocate` call on this
        // allocator with this exact layout; it came from `Global`, which frees it.
        unsafe { <&StackBump<64> as Allocator>::deallocate(&&bump, ptr.cast(), layout) };
    }

    #[test]
    fn exhaustion_falls_back_to_global() {
        let bump = StackBump::<64>::new();
        let inline = <&StackBump<64> as Allocator>::allocate(
            &&bump,
            Layout::from_size_align(64, 1).unwrap(),
        )
        .unwrap();
        assert_eq!(inline.len(), 64);
        assert_eq!(bump.used_bytes(), 64);

        // The buffer is exhausted: the next request is served by the global fallback,
        // without disturbing the bump cursor.
        let heap = <&StackBump<64> as Allocator>::allocate(
            &&bump,
            Layout::from_size_align(16, 1).unwrap(),
        )
        .unwrap();
        assert_eq!(heap.len(), 16);
        assert_eq!(bump.used_bytes(), 64);

        // SAFETY: 16 bytes granted by the allocator, written before any other use.
        unsafe { std::ptr::write_bytes(heap.cast::<u8>().as_ptr(), 0xAB, 16) };
        // SAFETY: the block came from `Global` with this exact layout.
        unsafe {
            <&StackBump<64> as Allocator>::deallocate(
                &&bump,
                heap.cast(),
                Layout::from_size_align(16, 1).unwrap(),
            )
        };
    }

    #[test]
    fn zero_sized_layout_is_inline() {
        let bump = StackBump::<8>::new();
        let zst = <&StackBump<8> as Allocator>::allocate(&&bump, Layout::new::<()>()).unwrap();
        assert_eq!(zst.len(), 0);
        // Doesn't consume any inline space.
        assert_eq!(bump.used_bytes(), 0);
        // SAFETY: ZST deallocation is a no-op for any allocator.
        unsafe {
            <&StackBump<8> as Allocator>::deallocate(&&bump, zst.cast(), Layout::new::<()>())
        };
    }

    #[test]
    fn zst_at_exhausted_boundary_is_served_inline() {
        let bump = StackBump::<64>::new();
        // Exhaust the inline buffer.
        let inline = <&StackBump<64> as Allocator>::allocate(
            &&bump,
            Layout::from_size_align(64, 1).unwrap(),
        )
        .unwrap();
        assert_eq!(inline.len(), 64);
        assert_eq!(bump.used_bytes(), 64);

        // A zero-sized request lands exactly one past the end of the buffer. That is a
        // valid address to hand out for a zero-sized block, so it stays inline, at
        // `base + N`, without disturbing the bump cursor.
        let zst_layout = Layout::new::<()>();
        let zst = <&StackBump<64> as Allocator>::allocate(&&bump, zst_layout).unwrap();
        assert_eq!(zst.len(), 0);
        assert_eq!(zst.cast::<u8>().addr().get(), bump.base().addr().get() + 64);
        assert_eq!(bump.used_bytes(), 64);
        // `is_in_slab` recognizes every in-slab block, including the boundary ZST, so
        // deallocation no-ops instead of forwarding to the global allocator.
        assert!(bump.is_in_slab(zst.cast(), zst_layout));
        // SAFETY: the block was granted by a previous `allocate` call on this
        // allocator with this exact layout.
        unsafe {
            <&StackBump<64> as Allocator>::deallocate(&&bump, zst.cast(), Layout::new::<()>())
        };

        // A subsequent non-zero request can neither reuse the boundary address nor
        // fit past it: it is served by the global fallback, without disturbing the
        // bump cursor, and its deallocation routes to `Global` through `is_in_slab`.
        let after_layout = Layout::from_size_align(1, 1).unwrap();
        let after = <&StackBump<64> as Allocator>::allocate(&&bump, after_layout).unwrap();
        assert!(!bump.is_in_slab(after.cast(), after_layout));
        assert_eq!(bump.used_bytes(), 64);
        // SAFETY: the block was granted by a previous `allocate` call on this
        // allocator with this exact layout; it came from `Global`, which frees it.
        unsafe { <&StackBump<64> as Allocator>::deallocate(&&bump, after.cast(), after_layout) };
    }

    #[test]
    fn vec_backed_by_stack() {
        let bump = StackBump::<1024>::new();
        let mut v: AllocVec<u64, &StackBump<1024>> = AllocVec::with_capacity_in(16, &bump);
        for i in 0..16u64 {
            v.push(i * 7);
        }
        assert_eq!(
            v.as_slice(),
            &(0..16u64).map(|i| i * 7).collect::<Vec<_>>()[..]
        );
        // 16 u64 = 128 bytes, all served inline: the bump cursor moved.
        assert!(bump.used_bytes() >= 128);
    }

    #[test]
    fn vec_spilling_to_heap_stays_correct() {
        let bump = StackBump::<64>::new();
        // The first 64 bytes are served inline, growth beyond that transparently
        // falls back to the heap.
        let mut v: AllocVec<u64, &StackBump<64>> = AllocVec::with_capacity_in(8, &bump);
        for i in 0..64u64 {
            v.push(i);
        }
        assert_eq!(v.as_slice(), &(0..64u64).collect::<Vec<_>>()[..]);
    }

    #[test]
    fn hashbrown_set_backed_by_stack() {
        let bump = StackBump::<1024>::new();
        let mut set = hashbrown::HashSet::new_in(&bump);
        assert!(set.try_reserve(16).is_ok());
        for i in 0..16 {
            assert!(set.insert(i));
        }
        assert_eq!(set.len(), 16);
        assert!(!set.insert(3));
        assert_eq!(set.len(), 16);
        // 16 entries of 4-byte keys + ctrl bytes: entirely inline.
        assert!(bump.used_bytes() > 0);

        // A set too big for the buffer transparently falls back to the heap.
        let small_bump = StackBump::<64>::new();
        let mut big =
            hashbrown::HashSet::<u64, hashbrown::DefaultHashBuilder, &StackBump<64>>::new_in(
                &small_bump,
            );
        for i in 0..1024u64 {
            assert!(big.insert(i));
        }
        assert_eq!(big.len(), 1024);
    }

    #[test]
    fn scratch_bump_reuses_slab_across_resets_and_spills_safely() {
        let mut scratch = ScratchBump::with_capacity(64);
        assert_eq!(scratch.used_bytes(), 0);

        {
            let empty = scratch.alloc_cow_str("");
            assert!(matches!(empty, Cow::Borrowed("")));
            assert_eq!(scratch.used_bytes(), 0);

            let mut v: AllocVec<u64, &ScratchBump> = AllocVec::with_capacity_in(4, &scratch);
            v.extend([1, 2, 3, 4]);
            let s = scratch.alloc_cow_str("a.b.c");
            assert!(matches!(s, Cow::Borrowed("a.b.c")));
            let utf8 = scratch.alloc_cow_str("caf\u{00e9}");
            assert!(matches!(utf8, Cow::Borrowed("caf\u{00e9}")));
            assert!(scratch.used_bytes() >= 42);

            // Exceeding remaining slab capacity falls back to Global without corrupting earlier
            // allocations.
            let spilled = scratch.alloc_cow_str(&"x".repeat(40));
            assert!(matches!(spilled, Cow::Owned(_)));
            let mut big: AllocVec<u64, &ScratchBump> = AllocVec::with_capacity_in(32, &scratch);
            big.extend(0..32u64);
            assert_eq!(big.len(), 32);
            assert_eq!(v.as_slice(), &[1, 2, 3, 4]);
            assert_eq!(s.as_ref(), "a.b.c");
            assert_eq!(utf8.as_ref(), "caf\u{00e9}");
        }

        // Rewind and reuse the exact same slab for a second scope.
        scratch.reset();
        assert_eq!(scratch.used_bytes(), 0);
        {
            let s = scratch.alloc_cow_str("reused");
            assert!(matches!(s, Cow::Borrowed("reused")));
            assert_eq!(scratch.used_bytes(), 6);
        }

        // Zero-capacity slab delegates cleanly to Global.
        let empty = ScratchBump::with_capacity(0);
        let mut v: AllocVec<u32, &ScratchBump> = AllocVec::with_capacity_in(8, &empty);
        v.extend(0..8);
        assert_eq!(v.len(), 8);
        let owned = empty.alloc_cow_str("heap");
        assert!(matches!(owned, Cow::Owned(ref s) if s == "heap"));
    }

    #[test]
    fn grow_in_place_and_fallbacks() {
        {
            let bump = StackBump::<64>::new();
            let l16 = Layout::from_size_align(16, 8).unwrap();
            let l48 = Layout::from_size_align(48, 8).unwrap();
            let l96 = Layout::from_size_align(96, 8).unwrap();

            let block = <&StackBump<64> as Allocator>::allocate(&&bump, l16).unwrap();
            let orig_addr = block.cast::<u8>().addr().get();
            assert_eq!(bump.used_bytes(), 16);
            // SAFETY: 16 bytes granted by `allocate`.
            unsafe { core::ptr::write_bytes(block.cast::<u8>().as_ptr(), 0xAA, 16) };

            // Growing the last allocation in-place reuses the same address and bumps cursor.
            // SAFETY: `block` was allocated by `bump` with `l16`, and `l48.size() >= l16.size()`.
            let grown =
                unsafe { <&StackBump<64> as Allocator>::grow(&&bump, block.cast(), l16, l48) }
                    .unwrap();
            assert_eq!(grown.cast::<u8>().addr().get(), orig_addr);
            assert_eq!(grown.len(), 48);
            assert_eq!(bump.used_bytes(), 48);
            // SAFETY: first 16 bytes were initialized above.
            let prefix = unsafe { core::slice::from_raw_parts(grown.cast::<u8>().as_ptr(), 16) };
            assert_eq!(prefix, &[0xAA; 16]);

            // Growing past slab capacity spills to Global and preserves contents.
            // SAFETY: `grown` was allocated by `bump` with `l48`, and `l96.size() >= l48.size()`.
            let spilled =
                unsafe { <&StackBump<64> as Allocator>::grow(&&bump, grown.cast(), l48, l96) }
                    .unwrap();
            assert!(!bump.is_in_slab(spilled.cast(), l96));
            assert_eq!(spilled.len(), 96);
            assert_eq!(bump.used_bytes(), 48);
            // SAFETY: first 16 bytes were copied from `grown`.
            let prefix = unsafe { core::slice::from_raw_parts(spilled.cast::<u8>().as_ptr(), 16) };
            assert_eq!(prefix, &[0xAA; 16]);

            // Growing an already-spilled (Global) block forwards to Global.
            let l128 = Layout::from_size_align(128, 8).unwrap();
            // SAFETY: `spilled` came from `bump` (via Global) with `l96`.
            let spilled2 =
                unsafe { <&StackBump<64> as Allocator>::grow(&&bump, spilled.cast(), l96, l128) }
                    .unwrap();
            assert!(!bump.is_in_slab(spilled2.cast(), l128));
            // SAFETY: first 16 bytes were preserved by `Global::grow`.
            let prefix = unsafe { core::slice::from_raw_parts(spilled2.cast::<u8>().as_ptr(), 16) };
            assert_eq!(prefix, &[0xAA; 16]);
            // SAFETY: `spilled2` came from `Global` with `l128`.
            unsafe { <&StackBump<64> as Allocator>::deallocate(&&bump, spilled2.cast(), l128) };
        }

        {
            let bump = StackBump::<64>::new();
            let l8 = Layout::from_size_align(8, 8).unwrap();
            let l16 = Layout::from_size_align(16, 8).unwrap();

            let first = <&StackBump<64> as Allocator>::allocate(&&bump, l8).unwrap();
            // SAFETY: 8 bytes granted by `allocate`.
            unsafe { core::ptr::write_bytes(first.cast::<u8>().as_ptr(), 0x55, 8) };
            let _second = <&StackBump<64> as Allocator>::allocate(&&bump, l8).unwrap();
            assert_eq!(bump.used_bytes(), 16);

            // `first` is no longer the last allocation, so `grow` allocates a new 16-byte block.
            // SAFETY: `first` was allocated by `bump` with `l8`.
            let grown =
                unsafe { <&StackBump<64> as Allocator>::grow(&&bump, first.cast(), l8, l16) }
                    .unwrap();
            assert_ne!(grown.cast::<u8>().addr(), first.cast::<u8>().addr());
            assert!(bump.is_in_slab(grown.cast(), l16));
            assert_eq!(bump.used_bytes(), 32);
            // SAFETY: first 8 bytes were copied from `first`.
            let prefix = unsafe { core::slice::from_raw_parts(grown.cast::<u8>().as_ptr(), 8) };
            assert_eq!(prefix, &[0x55; 8]);
        }
    }

    #[test]
    fn shrink_rewinds_last_allocation_and_handles_non_last_and_heap() {
        let bump = StackBump::<64>::new();
        let l48 = Layout::from_size_align(48, 8).unwrap();
        let l16 = Layout::from_size_align(16, 8).unwrap();

        let block = <&StackBump<64> as Allocator>::allocate(&&bump, l48).unwrap();
        let orig_addr = block.cast::<u8>().addr().get();
        assert_eq!(bump.used_bytes(), 48);
        // SAFETY: 48 bytes granted by `allocate`.
        unsafe { core::ptr::write_bytes(block.cast::<u8>().as_ptr(), 0xCC, 16) };

        // Shrinking the last allocation rewinds the cursor and keeps the same address.
        // SAFETY: `block` was allocated by `bump` with `l48`, and `l16.size() <= l48.size()`.
        let shrunk =
            unsafe { <&StackBump<64> as Allocator>::shrink(&&bump, block.cast(), l48, l16) }
                .unwrap();
        assert_eq!(shrunk.cast::<u8>().addr().get(), orig_addr);
        assert_eq!(shrunk.len(), 16);
        assert_eq!(bump.used_bytes(), 16);
        // SAFETY: first 16 bytes were initialized above.
        let prefix = unsafe { core::slice::from_raw_parts(shrunk.cast::<u8>().as_ptr(), 16) };
        assert_eq!(prefix, &[0xCC; 16]);

        // The reclaimed 32 bytes are immediately reusable in-slab.
        let next = <&StackBump<64> as Allocator>::allocate(&&bump, l48).unwrap();
        assert!(bump.is_in_slab(next.cast(), l48));
        assert_eq!(bump.used_bytes(), 64);

        // Shrinking a non-last allocation leaves the cursor intact without allocating more.
        let l8 = Layout::from_size_align(8, 8).unwrap();
        // SAFETY: `shrunk` was allocated by `bump` with `l16`.
        let shrunk2 =
            unsafe { <&StackBump<64> as Allocator>::shrink(&&bump, shrunk.cast(), l16, l8) }
                .unwrap();
        assert_eq!(shrunk2.cast::<u8>().addr().get(), orig_addr);
        assert_eq!(bump.used_bytes(), 64);

        // Shrinking a Global (spilled) allocation forwards to Global.
        let l96 = Layout::from_size_align(96, 8).unwrap();
        let heap = <&StackBump<64> as Allocator>::allocate(&&bump, l96).unwrap();
        assert!(!bump.is_in_slab(heap.cast(), l96));
        // SAFETY: `heap` came from `Global` with `l96`.
        let heap_shrunk =
            unsafe { <&StackBump<64> as Allocator>::shrink(&&bump, heap.cast(), l96, l16) }
                .unwrap();
        assert!(!bump.is_in_slab(heap_shrunk.cast(), l16));
        // SAFETY: `heap_shrunk` came from `Global` with `l16`.
        unsafe { <&StackBump<64> as Allocator>::deallocate(&&bump, heap_shrunk.cast(), l16) };
    }

    #[test]
    fn vec_grows_in_place_inside_scratch_bump() {
        let scratch = ScratchBump::with_capacity(64);
        let mut v: AllocVec<u64, &ScratchBump> = AllocVec::with_capacity_in(2, &scratch);
        // Push 8 u64s (64 bytes total): growing in-place fits the entire 64-byte slab without
        // spilling to Global (which would have happened if each doubling left behind old buffers).
        for i in 0..8u64 {
            v.push(i);
        }
        assert_eq!(v.as_slice(), &[0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(scratch.used_bytes(), 64);
    }

    #[test]
    fn zero_capacity_bump_always_delegates_to_global() {
        let stack = StackBump::<0>::new();
        assert_eq!(stack.capacity(), 0);
        assert_eq!(stack.used_bytes(), 0);
        assert_eq!(stack.remaining_bytes(), 0);

        let zst_layout = Layout::new::<()>();
        let l16 = Layout::from_size_align(16, 8).unwrap();
        let l8 = Layout::from_size_align(8, 8).unwrap();

        assert!(stack.allocate_in_slab(zst_layout).is_none());
        let zst = <&StackBump<0> as Allocator>::allocate(&&stack, zst_layout).unwrap();
        assert!(!stack.is_in_slab(zst.cast(), zst_layout));
        // SAFETY: `zst` was allocated with `zst_layout`.
        let grown =
            unsafe { <&StackBump<0> as Allocator>::grow(&&stack, zst.cast(), zst_layout, l16) }
                .unwrap();
        assert!(!stack.is_in_slab(grown.cast(), l16));
        // SAFETY: `grown` was allocated with `l16`.
        let shrunk =
            unsafe { <&StackBump<0> as Allocator>::shrink(&&stack, grown.cast(), l16, l8) }
                .unwrap();
        assert!(!stack.is_in_slab(shrunk.cast(), l8));
        // SAFETY: `shrunk` was allocated with `l8`.
        unsafe { <&StackBump<0> as Allocator>::deallocate(&&stack, shrunk.cast(), l8) };

        let scratch = ScratchBump::with_capacity(0);
        assert_eq!(scratch.capacity(), 0);
        assert_eq!(scratch.used_bytes(), 0);
        assert_eq!(scratch.remaining_bytes(), 0);
        assert!(scratch.allocate_in_slab(zst_layout).is_none());
        let zst = <&ScratchBump as Allocator>::allocate(&&scratch, zst_layout).unwrap();
        assert!(!scratch.is_in_slab(zst.cast(), zst_layout));
        // SAFETY: `zst` was allocated with `zst_layout`.
        let grown =
            unsafe { <&ScratchBump as Allocator>::grow(&&scratch, zst.cast(), zst_layout, l16) }
                .unwrap();
        assert!(!scratch.is_in_slab(grown.cast(), l16));
        // SAFETY: `grown` was allocated with `l16`.
        let shrunk =
            unsafe { <&ScratchBump as Allocator>::shrink(&&scratch, grown.cast(), l16, l8) }
                .unwrap();
        assert!(!scratch.is_in_slab(shrunk.cast(), l8));
        // SAFETY: `shrunk` was allocated with `l8`.
        unsafe { <&ScratchBump as Allocator>::deallocate(&&scratch, shrunk.cast(), l8) };
    }
}
