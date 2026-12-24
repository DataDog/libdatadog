// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0
// This is heavily inspired by the standard library's `Arc` implementation,
// which is dual-licensed as Apache-2.0 or MIT.

use allocator_api2::alloc::{AllocError, Allocator, Global};
use allocator_api2::boxed::Box;
use core::sync::atomic::{AtomicUsize, Ordering, fence};
use core::{alloc::Layout, fmt, mem::ManuallyDrop, ptr};
use core::{marker::PhantomData, ops::Deref, ptr::NonNull};
use crossbeam_utils::CachePadded;

/// A thread-safe reference-counting pointer with only strong references.
///
/// This type is similar to `std::sync::Arc` but intentionally omits APIs that
/// can panic or abort the process. In particular:
/// - There are no weak references.
/// - Cloning uses [`Arc::try_clone`], which returns an error on reference-count overflow instead of
///   aborting the process.
/// - Construction uses fallible allocation via [`Arc::try_new`].
///
/// Deref gives shared access to the inner value; mutation should use interior
/// mutability primitives as with `std::sync::Arc`.
#[repr(C)]
#[derive(Debug)]
pub struct Arc<T, A: Allocator = Global> {
    ptr: NonNull<ArcInner<T>>,
    alloc: A,
    phantom: PhantomData<ArcInner<T>>,
}

// repr(C) prevents field reordering that could affect raw-pointer helpers.
#[repr(C)]
struct ArcInner<T> {
    refcount: CachePadded<AtomicUsize>,
    data: CachePadded<T>,
}

impl<T> ArcInner<T> {
    fn from_ptr<'a>(ptr: *const T) -> &'a Self {
        let data = ptr.cast::<u8>();
        let data_offset = Arc::<T>::data_offset();
        let bytes_ptr = unsafe { data.sub(data_offset) };
        let arc_ptr = bytes_ptr as *mut ArcInner<T>;
        unsafe { &*arc_ptr }
    }

    fn try_clone(&self) -> Result<(), ArcOverflow> {
        if self.refcount.fetch_add(1, Ordering::Relaxed) > MAX_REFCOUNT {
            self.refcount.fetch_sub(1, Ordering::Relaxed);
            return Err(ArcOverflow);
        }
        Ok(())
    }
}

impl<T> Arc<T> {
    pub fn try_new(data: T) -> Result<Arc<T, Global>, AllocError> {
        Self::try_new_in(data, Global)
    }

    /// Tries to increment the reference count using only a pointer to the
    /// inner `T`. This does not create an `Arc<T>` instance.
    ///
    /// # Safety
    /// - `ptr` must be a valid pointer to the `T` inside an `Arc<T>` allocation produced by this
    ///   module. Passing any other pointer is undefined behavior.
    /// - There must be at least one existing reference alive when called.
    pub unsafe fn try_increment_count(ptr: *const T) -> Result<(), ArcOverflow> {
        let inner = ArcInner::from_ptr(ptr);
        inner.try_clone()
    }
}

impl<T, A: Allocator> Arc<T, A> {
    /// Constructs a new `Arc<T, A>` in the provided allocator, returning an
    /// error if allocation fails.
    pub fn try_new_in(data: T, alloc: A) -> Result<Arc<T, A>, AllocError> {
        let inner = ArcInner {
            refcount: CachePadded::new(AtomicUsize::new(1)),
            data: CachePadded::new(data),
        };
        let boxed = Box::try_new_in(inner, alloc)?;
        let (ptr, alloc) = Box::into_non_null(boxed);
        Ok(Arc {
            ptr,
            alloc,
            phantom: PhantomData,
        })
    }

    /// Returns the inner value, if the `Arc` has exactly one reference.
    ///
    /// Otherwise, an [`Err`] is returned with the same `Arc` that was passed
    /// in.
    ///
    /// It is strongly recommended to use [`Arc::into_inner`] instead if you
    /// don't keep the `Arc` in the [`Err`] case.
    pub fn try_unwrap(this: Self) -> Result<T, Self> {
        // Attempt to take unique ownership by transitioning strong: 1 -> 0
        let inner_ref = unsafe { this.ptr.as_ref() };
        if inner_ref
            .refcount
            .compare_exchange(1, 0, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            // We have unique ownership; move out T and deallocate without dropping T.
            let this = ManuallyDrop::new(this);
            let ptr = this.ptr.as_ptr();
            let alloc: A = unsafe { ptr::read(&this.alloc) };
            // Reconstruct a Box to ArcInner and convert into inner to avoid double-drop of T
            let boxed: Box<ArcInner<T>, A> = unsafe { Box::from_raw_in(ptr, alloc) };
            let ArcInner { refcount: _, data } = Box::into_inner(boxed);
            // We moved out `data` above, so do not use `data` here; free already done via
            // into_inner
            Ok(CachePadded::into_inner(data))
        } else {
            Err(this)
        }
    }

    pub fn into_inner(this: Self) -> Option<T> {
        // Prevent running Drop; manage the refcount and allocation manually.
        let mut this = ManuallyDrop::new(this);
        let inner = unsafe { this.ptr.as_ref() };
        if inner.refcount.fetch_sub(1, Ordering::Release) != 1 {
            // SAFETY: refcount already decremented, only drop allocator.
            unsafe { ptr::drop_in_place(&mut this.alloc) };
            return None;
        }
        fence(Ordering::Acquire);

        // We are the last strong reference. Move out T and free the allocation
        // without dropping T.
        let ptr = this.ptr.as_ptr();
        let alloc: A = unsafe { ptr::read(&this.alloc) };
        let boxed: Box<ArcInner<T>, A> = unsafe { Box::from_raw_in(ptr, alloc) };
        let ArcInner { refcount: _, data } = Box::into_inner(boxed);
        Some(CachePadded::into_inner(data))
    }

    /// Returns a raw non-null pointer to the inner value. The pointer is valid
    /// as long as there is at least one strong reference alive.
    #[inline]
    pub fn as_ptr(&self) -> NonNull<T> {
        let ptr = NonNull::as_ptr(self.ptr);
        // SAFETY: `ptr` points to a valid `ArcInner<T>` allocation. Taking the
        // address of the `data` field preserves provenance unlike going
        // through Deref.
        let data = unsafe { ptr::addr_of_mut!((*ptr).data) };
        // SAFETY: data field address is derived from a valid NonNull.
        unsafe { NonNull::new_unchecked(data as *mut T) }
    }

    /// Converts the Arc into a non-null pointer to the inner value, without
    /// decreasing the reference count.
    ///
    /// The caller must later call `Arc::from_raw` with the same pointer exactly
    /// once to avoid leaking the allocation.
    #[inline]
    #[must_use = "losing the pointer will leak memory"]
    pub fn into_raw(this: Self) -> NonNull<T> {
        let this = ManuallyDrop::new(this);
        // Reuse as_ptr logic without dropping `this`.
        Arc::as_ptr(&this)
    }
}

// SAFETY: as in `std`, both impls require `T: Send + Sync`. Moving the Arc
// requires `A: Send`, while sharing it requires `A: Sync`.
unsafe impl<T: Send + Sync, A: Allocator + Send> Send for Arc<T, A> {}
unsafe impl<T: Send + Sync, A: Allocator + Send + Sync> Sync for Arc<T, A> {}

impl<T, A: Allocator> Arc<T, A> {
    #[inline]
    fn inner(&self) -> &ArcInner<T> {
        // SAFETY: `ptr` is a valid, live allocation managed by this Arc
        unsafe { self.ptr.as_ref() }
    }
}

/// Error returned when the reference count would overflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArcOverflow;

impl fmt::Display for ArcOverflow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("arc: reference count overflow")
    }
}

impl core::error::Error for ArcOverflow {}

/// A limit on the amount of references that may be made to an `Arc`.
const MAX_REFCOUNT: usize = isize::MAX as usize;

impl<T, A: Allocator + Clone> Arc<T, A> {
    /// Fallible clone that increments the strong reference count.
    ///
    /// Returns an error if the reference count would exceed `isize::MAX`.
    pub fn try_clone(&self) -> Result<Self, ArcOverflow> {
        let inner = self.inner();
        inner.try_clone()?;
        Ok(Arc {
            ptr: self.ptr,
            alloc: self.alloc.clone(),
            phantom: PhantomData,
        })
    }
}

impl<T, A: Allocator> Drop for Arc<T, A> {
    fn drop(&mut self) {
        let inner = self.inner();
        if inner.refcount.fetch_sub(1, Ordering::Release) == 1 {
            // Synchronize with other threads that might have modified the data
            // before dropping the last strong reference.
            // Raymond Chen wrote a little blog article about it:
            // https://devblogs.microsoft.com/oldnewthing/20251015-00/?p=111686
            fence(Ordering::Acquire);
            // SAFETY: this was the last strong reference. Borrow the allocator
            // to reclaim the allocation; the Arc's field is dropped afterwards.
            let ptr = self.ptr.as_ptr();
            unsafe { drop(Box::<ArcInner<T>, &A>::from_raw_in(ptr, &self.alloc)) };
        }
    }
}

impl<T, A: Allocator> Deref for Arc<T, A> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        // SAFETY: The allocation outlives `self` while any strong refs exist.
        unsafe { &self.ptr.as_ref().data }
    }
}

impl<T, A: Allocator> Arc<T, A> {
    #[inline]
    fn data_offset() -> usize {
        // Layout of ArcInner<T> is repr(C): [CachePadded<AtomicUsize>, CachePadded<T>]
        let header = Layout::new::<CachePadded<AtomicUsize>>();
        match header.extend(Layout::new::<CachePadded<T>>()) {
            Ok((_layout, offset)) => offset,
            Err(_) => {
                // Fallback: compute padding manually to avoid unwrap. This should
                // not fail in practice for valid types.
                let align = Layout::new::<CachePadded<T>>().align();
                let size = header.size();
                let padding = (align - (size % align)) % align;
                size + padding
            }
        }
    }

    /// Recreates an `Arc<T, A>` from a raw pointer produced by `Arc::into_raw`.
    ///
    /// # Safety
    /// - `ptr` must have been returned by a previous call to `Arc::<T, A>::into_raw`.
    /// - if `ptr` has been cast, it needs to be to a compatible repr.
    /// - It must not be used to create multiple owning `Arc`s without corresponding `into_raw`
    ///   calls; otherwise the refcount will be decremented multiple times.
    #[inline]
    pub unsafe fn from_raw_in(ptr: NonNull<T>, alloc: A) -> Self {
        unsafe {
            let data = ptr.as_ptr() as *const u8;
            let arc_ptr_u8 = data.sub(Self::data_offset());
            let arc_ptr = arc_ptr_u8 as *mut ArcInner<T>;
            Arc {
                ptr: NonNull::new_unchecked(arc_ptr),
                alloc,
                phantom: PhantomData,
            }
        }
    }
}

impl<T> Arc<T> {
    /// Recreates an `Arc<T>` in the `Global` allocator from a raw pointer
    /// produced by `Arc::into_raw`.
    ///
    /// # Safety
    /// See [`Arc::from_raw_in`] for requirements.
    #[inline]
    pub unsafe fn from_raw(ptr: NonNull<T>) -> Self {
        unsafe { Arc::from_raw_in(ptr, Global) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone)]
    struct CountingAllocator<'a>(&'a AtomicUsize);

    impl Drop for CountingAllocator<'_> {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    // SAFETY: All allocations and deallocations are delegated to Global.
    unsafe impl Allocator for CountingAllocator<'_> {
        fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
            Global.allocate(layout)
        }

        unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
            unsafe { Global.deallocate(ptr, layout) }
        }
    }

    #[test]
    fn allocator_is_dropped_once() {
        let drops = AtomicUsize::new(0);
        let arc = Arc::try_new_in(42_u32, CountingAllocator(&drops)).unwrap();

        drop(arc);

        assert_eq!(drops.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn cloned_allocators_are_each_dropped_once() {
        let drops = AtomicUsize::new(0);
        let arc = Arc::try_new_in(42_u32, CountingAllocator(&drops)).unwrap();
        let clone = arc.try_clone().unwrap();

        drop(arc);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        drop(clone);
        assert_eq!(drops.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn into_inner_drops_each_allocator() {
        let drops = AtomicUsize::new(0);
        let arc = Arc::try_new_in(42_u32, CountingAllocator(&drops)).unwrap();
        let clone = arc.try_clone().unwrap();

        assert_eq!(Arc::into_inner(arc), None);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        assert_eq!(Arc::into_inner(clone), Some(42));
        assert_eq!(drops.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn try_new_and_unwrap_unique() {
        let arc = Arc::try_new(123u32).unwrap();
        let v = Arc::try_unwrap(arc).ok().unwrap();
        assert_eq!(v, 123);
    }

    #[test]
    fn try_unwrap_fails_when_shared() {
        let arc = Arc::try_new(5usize).unwrap();
        let arc2 = arc.try_clone().unwrap();
        assert!(Arc::try_unwrap(arc).is_err());
        assert_eq!(*arc2, 5);
    }

    #[test]
    fn deref_access() {
        let arc = Arc::try_new("abc").unwrap();
        assert_eq!(arc.len(), 3);
        assert_eq!(*arc, "abc");
    }
}

#[cfg(kani)]
mod kani_proofs {
    //! Kani proofs for `Arc`:
    //! 1. For any sequence of `STEPS` operations among `try_clone`, drops, `try_unwrap`,
    //!    `into_inner` and `into_raw` + `from_raw_in` on `HANDLES` handle slots, after a
    //!    `try_new_in` that may fail, and with any number of other references held elsewhere: the
    //!    reference count equals the number of references, every handle points to the value (and
    //!    `as_ptr` to the same place as `Deref`), the value is dropped or returned exactly once,
    //!    after its last reference goes, the allocation is freed exactly once with its original
    //!    layout, and every handle's allocator is dropped, except those that `into_raw` forgets.
    //! 2. `try_clone` and `try_increment_count` fail with `ArcOverflow` exactly when the count
    //!    exceeds `MAX_REFCOUNT`, and then leave it unchanged.
    //!
    //! Run with `--cbmc-args --memory-leak-check`, so that "freed" is checked for the proof that
    //! uses `Global` directly too.
    //!
    //! Kani runs a single thread, so these proofs check the reference counting logic, not the
    //! atomic orderings that make it thread-safe.

    use super::*;
    use core::sync::atomic::Ordering::Relaxed;

    /// How many `Payload`s were dropped.
    static PAYLOAD_DROPS: AtomicUsize = AtomicUsize::new(0);

    /// The value in the `Arc`s below; it counts its drops.
    struct Payload(u8);

    impl Drop for Payload {
        fn drop(&mut self) {
            PAYLOAD_DROPS.fetch_add(1, Relaxed);
        }
    }

    /// Bookkeeping of `Stub`.
    struct StubState {
        /// Address of the live block, or 0 if there is none.
        block: AtomicUsize,
        /// Size of the live block.
        size: AtomicUsize,
        /// Alignment of the live block.
        align: AtomicUsize,
        /// Number of live `Stub` instances.
        instances: AtomicUsize,
    }

    static STUB: StubState = StubState {
        block: AtomicUsize::new(0),
        size: AtomicUsize::new(0),
        align: AtomicUsize::new(0),
        instances: AtomicUsize::new(0),
    };

    /// Allocator that hands out at most one block, from `Global`, and may fail. `deallocate`
    /// asserts that it gets back exactly that block, with its layout. Its instances count
    /// themselves, to check that each one is dropped.
    struct Stub(());

    impl Stub {
        fn new() -> Self {
            STUB.instances.fetch_add(1, Relaxed);
            Self(())
        }
    }

    impl Clone for Stub {
        fn clone(&self) -> Self {
            Self::new()
        }
    }

    impl Drop for Stub {
        fn drop(&mut self) {
            assert!(STUB.instances.fetch_sub(1, Relaxed) > 0);
        }
    }

    // SAFETY: blocks come from `Global` and go back to it.
    unsafe impl Allocator for Stub {
        fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
            assert_eq!(STUB.block.load(Relaxed), 0, "one block at a time");
            if kani::any() {
                return Err(AllocError);
            }
            let block = Global.allocate(layout)?;
            let addr = block.cast::<u8>().as_ptr().addr();
            STUB.block.store(addr, Relaxed);
            STUB.size.store(layout.size(), Relaxed);
            STUB.align.store(layout.align(), Relaxed);
            Ok(block)
        }

        unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
            assert_eq!(ptr.as_ptr().addr(), STUB.block.swap(0, Relaxed));
            assert_eq!(layout.size(), STUB.size.load(Relaxed));
            assert_eq!(layout.align(), STUB.align.load(Relaxed));
            // SAFETY: `Global` allocated this block with this layout.
            unsafe { Global.deallocate(ptr, layout) }
        }
    }

    /// Handle slots in `arc_refcount_frees_once`.
    const HANDLES: usize = 3;
    /// Operations in `arc_refcount_frees_once`. Three reach every count of handles from 0 to
    /// `HANDLES`, and a failed `try_unwrap` or `into_inner` after a clone.
    const STEPS: usize = 3;
    // `#[kani::unwind(4)]` must exceed both loop bounds.
    const _: () = if HANDLES >= 4 || STEPS >= 4 {
        panic!("raise the unwind bound")
    };

    /// Checks a value that `try_unwrap` or `into_inner` returned: it is the original one, it
    /// wasn't dropped, and its allocation is already freed.
    fn check_returned(payload: Payload, value: u8) {
        assert_eq!(payload.0, value);
        assert_eq!(PAYLOAD_DROPS.load(Relaxed), 0);
        assert_eq!(STUB.block.load(Relaxed), 0);
    }

    /// For any sequence of operations on any handles, the reference count equals the number of
    /// references, and the value and the allocation outlive them and are released exactly once.
    #[kani::proof]
    #[kani::unwind(4)]
    fn arc_refcount_frees_once() {
        let value: u8 = kani::any();
        let mut handles: [Option<Arc<Payload, Stub>>; HANDLES] = Default::default();
        // References held outside `handles`, e.g. raw pointers the FFI keeps: any number of them,
        // as long as the count fits in a `usize`.
        let others = kani::any_where(|others: &usize| *others < usize::MAX);
        // `into_raw` doesn't drop the handle's allocator: it has nowhere to return it.
        let mut forgotten_allocators = 0;
        'run: {
            let arc = match Arc::try_new_in(Payload(value), Stub::new()) {
                Ok(arc) => arc,
                Err(AllocError) => {
                    kani::cover!(true, "allocation fails");
                    break 'run;
                }
            };
            let inner = arc.ptr;
            let data = arc.as_ptr();
            arc.inner().refcount.store(1 + others, Relaxed);
            handles[0] = Some(arc);

            for _ in 0..STEPS {
                let holders = handles.iter().flatten().count();
                let from = kani::any_where(|from: &usize| *from < HANDLES);
                let to = kani::any_where(|to: &usize| *to < HANDLES);
                // Replace any slot by a clone of any handle, or drop it, or try to take the
                // value out of any handle, or round-trip any handle through a raw pointer.
                match kani::any_where(|op: &u8| *op < 5) {
                    0 => match handles[from].as_ref().map(Arc::try_clone) {
                        Some(Ok(clone)) => handles[to] = Some(clone),
                        Some(Err(ArcOverflow)) => {
                            assert!(holders + others > MAX_REFCOUNT);
                            kani::cover!(true, "try_clone overflows");
                        }
                        None => {}
                    },
                    1 => handles[to] = None,
                    2 => {
                        if let Some(arc) = handles[from].take() {
                            match Arc::try_unwrap(arc) {
                                Ok(payload) => {
                                    assert_eq!(holders + others, 1);
                                    check_returned(payload, value);
                                    kani::cover!(true, "try_unwrap returns the value");
                                }
                                Err(arc) => {
                                    assert!(holders + others > 1);
                                    // The invariant below checks it is the same handle.
                                    handles[from] = Some(arc);
                                    kani::cover!(holders == 1, "try_unwrap fails: held elsewhere");
                                    kani::cover!(holders > 1, "try_unwrap fails: other handles");
                                }
                            }
                        }
                    }
                    3 => {
                        if let Some(arc) = handles[from].take() {
                            match Arc::into_inner(arc) {
                                Some(payload) => {
                                    assert_eq!(holders + others, 1);
                                    check_returned(payload, value);
                                    kani::cover!(true, "into_inner returns the value");
                                }
                                None => {
                                    assert!(holders + others > 1);
                                    kani::cover!(true, "into_inner drops a shared handle");
                                }
                            }
                        }
                    }
                    _ => {
                        if let Some(arc) = handles[from].take() {
                            let raw = Arc::into_raw(arc);
                            assert_eq!(raw, data);
                            forgotten_allocators += 1;
                            // SAFETY: `raw` comes from `into_raw` and is used once.
                            handles[to] = Some(unsafe { Arc::from_raw_in(raw, Stub::new()) });
                            kani::cover!(true, "raw round trip");
                        }
                    }
                }

                let holders = handles.iter().flatten().count();
                assert_eq!(STUB.instances.load(Relaxed), holders + forgotten_allocators);
                if holders + others > 0 {
                    for arc in handles.iter().flatten() {
                        assert_eq!(arc.ptr, inner);
                        assert_eq!(arc.as_ptr(), data);
                        assert_eq!(ptr::from_ref::<Payload>(arc), data.as_ptr().cast_const());
                        assert_eq!(arc.0, value);
                    }
                    // SAFETY: a reference is left, so the allocation is live.
                    let count = unsafe { inner.as_ref() }.refcount.load(Relaxed);
                    assert_eq!(count, holders + others);
                    assert_eq!(PAYLOAD_DROPS.load(Relaxed), 0);
                    assert_eq!(STUB.block.load(Relaxed), inner.as_ptr().addr());
                    kani::cover!(holders == HANDLES, "every slot holds a handle");
                    kani::cover!(holders == 0, "only references held elsewhere");
                } else {
                    assert_eq!(PAYLOAD_DROPS.load(Relaxed), 1);
                    assert_eq!(STUB.block.load(Relaxed), 0);
                    kani::cover!(true, "every reference is gone");
                }
            }

            drop(handles);
            if others > 0 {
                assert_eq!(PAYLOAD_DROPS.load(Relaxed), 0);
                // The references held elsewhere go too: one handle stands for all of them.
                // SAFETY: they keep the allocation live.
                unsafe { inner.as_ref() }.refcount.store(1, Relaxed);
                // SAFETY: `data` comes from `as_ptr`, and the count accounts for this handle.
                drop(unsafe { Arc::from_raw_in(data, Stub::new()) });
            }
        }
        assert_eq!(PAYLOAD_DROPS.load(Relaxed), 1);
        assert_eq!(STUB.block.load(Relaxed), 0);
        assert_eq!(STUB.instances.load(Relaxed), forgotten_allocators);
    }

    /// For any count, incrementing it through `try_clone` or a raw pointer (as the FFI does)
    /// succeeds exactly when it is at most `MAX_REFCOUNT`, and otherwise leaves it unchanged.
    #[kani::proof]
    fn arc_try_clone_fails_exactly_on_overflow() {
        let arc = Arc::try_new(Payload(kani::any())).expect("Kani's allocator doesn't fail");
        let count = kani::any_where(|count: &usize| *count >= 1);
        arc.inner().refcount.store(count, Relaxed);

        let (arc, result) = if kani::any() {
            let clone = arc.try_clone();
            (arc, clone.map(Some))
        } else {
            let raw = Arc::into_raw(arc);
            // SAFETY: `raw` points into a live `Arc<Payload>`.
            let result = unsafe { Arc::try_increment_count(raw.as_ptr()) };
            // SAFETY: `raw` comes from `into_raw` and is used once.
            (unsafe { Arc::from_raw(raw) }, result.map(|()| None))
        };
        let after = arc.inner().refcount.load(Relaxed);
        match &result {
            Ok(clone) => {
                assert!(count <= MAX_REFCOUNT);
                assert_eq!(after, count + 1);
                assert!(clone.as_ref().is_none_or(|clone| clone.ptr == arc.ptr));
                kani::cover!(count == MAX_REFCOUNT, "last increment");
            }
            Err(ArcOverflow) => {
                assert!(count > MAX_REFCOUNT);
                assert_eq!(after, count);
                kani::cover!(count == MAX_REFCOUNT + 1, "first overflow");
                kani::cover!(count == usize::MAX, "the increment wraps");
            }
        }

        // Back to one count per handle, which then frees the value exactly once.
        let clone = result.ok().flatten();
        arc.inner()
            .refcount
            .store(1 + usize::from(clone.is_some()), Relaxed);
        drop(clone);
        assert_eq!(PAYLOAD_DROPS.load(Relaxed), 0);
        drop(arc);
        assert_eq!(PAYLOAD_DROPS.load(Relaxed), 1);
    }
}
