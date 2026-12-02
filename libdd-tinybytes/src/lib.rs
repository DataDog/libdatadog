// Copyright 2024-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#![cfg_attr(not(test), deny(clippy::panic))]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::expect_used))]
#![cfg_attr(not(test), deny(clippy::todo))]
#![cfg_attr(not(test), deny(clippy::unimplemented))]

#[cfg(feature = "serde")]
use serde::Serialize;
use std::{
    borrow, cmp, fmt, hash,
    ops::{self, RangeBounds},
    ptr::NonNull,
    sync::atomic::AtomicUsize,
};

/// Immutable bytes type with zero copy cloning and slicing.
#[derive(Clone)]
#[repr(C)] // fixed layout for ad-hoc conversion to slice
pub struct Bytes {
    data: NonNull<[u8]>,
    // The `bytes`` field is used to ensure that the underlying bytes are freed when there are no
    // more references to the `Bytes` object. For static buffers the field is `None`.
    bytes: Option<RefCountedCell>,
}

/// The underlying bytes that the `Bytes` object references.
pub trait UnderlyingBytes: AsRef<[u8]> + Send + Sync + 'static {}

/// Since the Bytes type is immutable, and UnderlyingBytes is `Send + Sync``, it is safe to share
/// `Bytes` across threads.
unsafe impl Send for Bytes {}
unsafe impl Sync for Bytes {}

impl Bytes {
    #[inline]
    /// Creates a new `Bytes` from the given slice data and the refcount
    ///
    /// # Safety
    ///
    /// * the pointer should be valid for the given length
    /// * the pointer should be valid for reads as long as the refcount or any of it's clone is not
    ///   dropped
    pub const unsafe fn from_raw_refcount(
        ptr: NonNull<u8>,
        len: usize,
        refcount: RefCountedCell,
    ) -> Self {
        unsafe { Self::from_raw(ptr, len, Some(refcount)) }
    }

    #[inline]
    /// Creates a new `Bytes` from the given slice data and the refcount. Can be used after calling
    /// into_raw().
    ///
    /// # Safety
    ///
    /// * the pointer should be valid for the given length
    /// * the pointer should be valid for reads as long as the refcount or any of it's clone is not
    ///   dropped
    pub const unsafe fn from_raw(
        ptr: NonNull<u8>,
        len: usize,
        bytes: Option<RefCountedCell>,
    ) -> Self {
        Self {
            data: NonNull::slice_from_raw_parts(ptr, len),
            bytes,
        }
    }

    /// Creates empty `Bytes`.
    #[inline]
    pub const fn empty() -> Self {
        Self::from_static(b"")
    }

    /// Creates `Bytes` from a static slice.
    #[inline]
    pub const fn from_static(value: &'static [u8]) -> Self {
        Self {
            data: NonNull::slice_from_raw_parts(
                // SAFETY: static slice always have a valid pointer and length
                unsafe { NonNull::new_unchecked(value.as_ptr().cast_mut()) },
                value.len(),
            ),
            bytes: None,
        }
    }

    /// Creates `Bytes` from a slice, by copying.
    pub fn copy_from_slice(data: &[u8]) -> Self {
        Self::from_underlying(data.to_vec())
    }

    /// Returns the length of the `Bytes`.
    #[inline]
    pub const fn len(&self) -> usize {
        self.data.len()
    }

    /// Returns `true` if the `Bytes` is empty.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.data.len() == 0
    }

    /// Returns a slice of self for the provided range.
    ///
    /// This will return a new `Bytes` handle set to the slice, and will not copy the underlying
    /// data.
    ///
    /// This operation is `O(1)`.
    ///
    /// # Panics
    ///
    /// Slicing will panic if the range does not conform to  `start <= end` and `end <= self.len()`.
    ///
    /// # Examples
    ///
    /// ```
    /// use libdd_tinybytes::Bytes;
    ///
    /// let bytes = Bytes::copy_from_slice(b"hello world");
    /// let slice = bytes.slice(0..5);
    /// assert_eq!(slice.as_ref(), b"hello");
    ///
    /// let slice = bytes.slice(6..11);
    /// assert_eq!(slice.as_ref(), b"world");
    /// ```
    pub fn slice(&self, range: impl RangeBounds<usize>) -> Self {
        use std::ops::Bound;

        let len = self.len();

        #[allow(clippy::expect_used)]
        let start = match range.start_bound() {
            Bound::Included(&n) => n,
            Bound::Excluded(&n) => n.checked_add(1).expect("range start overflow"),
            Bound::Unbounded => 0,
        };

        #[allow(clippy::expect_used)]
        let end = match range.end_bound() {
            Bound::Included(&n) => n.checked_add(1).expect("range end overflow"),
            Bound::Excluded(&n) => n,
            Bound::Unbounded => len,
        };

        assert!(
            start <= end,
            "range start must not be greater than end: {start:?} > {end:?}"
        );
        assert!(
            end <= len,
            "range end must not be greater than length: {end:?} > {len:?}"
        );

        if end == start {
            Bytes::empty()
        } else {
            self.safe_slice_ref(start, end)
        }
    }

    /// Returns a slice of self that is equivalent to the given `subset`, if it is a subset.
    ///
    /// When processing a `Bytes` buffer with other tools, one often gets a
    /// `&[u8]` which is in fact a slice of the `Bytes`, i.e. a subset of it.
    /// This function turns that `&[u8]` into another `Bytes`, as if one had
    /// called `self.slice()` with the range that corresponds to `subset`.
    ///
    /// This operation is `O(1)`.
    ///
    /// # Examples
    ///
    /// ```
    /// use libdd_tinybytes::Bytes;
    ///
    /// let bytes = Bytes::copy_from_slice(b"hello world");
    /// let subset = &bytes.as_ref()[0..5];
    /// let slice = bytes.slice_ref(subset).unwrap();
    /// assert_eq!(slice.as_ref(), b"hello");
    ///
    /// let subset = &bytes.as_ref()[6..11];
    /// let slice = bytes.slice_ref(subset).unwrap();
    /// assert_eq!(slice.as_ref(), b"world");
    ///
    /// let invalid_subset = b"invalid";
    /// assert!(bytes.slice_ref(invalid_subset).is_none());
    /// ```
    pub fn slice_ref(&self, subset: &[u8]) -> Option<Bytes> {
        // An empty slice can be a subset of any slice.
        if subset.is_empty() {
            return Some(Bytes::empty());
        }

        let subset_start = subset.as_ptr() as usize;
        let subset_end = subset_start + subset.len();
        let self_start = self.data.addr().get();
        let self_end = self_start + self.data.len();
        if subset_start >= self_start && subset_end <= self_end {
            Some(self.safe_slice_ref(subset_start - self_start, subset_end - self_start))
        } else {
            None
        }
    }

    pub fn from_underlying<T: UnderlyingBytes>(value: T) -> Self {
        unsafe {
            let refcounted = make_refcounted(value);
            let a = refcounted.data.cast::<CustomArc<T>>().as_ptr();

            // SAFETY:
            // * the pointer associated with a slice is non null and valid for the length of the
            //   slice
            // * it stays valid as long as value is not dropped
            let data: &T = &(*a).data;
            let (ptr, len) = {
                let s = data.as_ref();
                (NonNull::new_unchecked(s.as_ptr().cast_mut()), s.len())
            };
            Self::from_raw_refcount(ptr, len, refcounted)
        }
    }

    #[inline]
    fn ptr(&self) -> NonNull<u8> {
        self.data.cast::<u8>()
    }

    #[inline]
    fn safe_slice_ref(&self, start: usize, end: usize) -> Self {
        if !(start <= end && end <= self.len()) {
            #[allow(clippy::panic)]
            {
                panic!("Out of bound slicing of Bytes instance")
            }
        }
        // SAFETY:
        // * start is less than len, so the resulting pointer is
        // going either inside the allocation or one past
        // * we have 0 <= start <= end <= len so 0 <= end - start <= len - start. Since the new ptr
        // points to ptr + start, then memory span is between ptr + start and (ptr + start) + (len -
        // start) = ptr + len
        Self {
            data: NonNull::slice_from_raw_parts(unsafe { self.ptr().add(start) }, end - start),
            // ptr: unsafe { self.ptr.add(start) },
            // len: end - start,
            bytes: self.bytes.clone(),
        }
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        // SAFETY: ptr is valid for the associated length
        unsafe { std::slice::from_raw_parts(self.ptr().as_ptr().cast_const(), self.len()) }
    }

    #[inline]
    pub fn into_raw(self) -> (NonNull<u8>, usize, Option<RefCountedCell>) {
        (self.ptr(), self.len(), self.bytes)
    }
}

#[cfg(any(kani, test))]
impl Bytes {
    /// The `CustomArc` that owns the bytes, or `None` for static bytes.
    ///
    /// # Safety
    ///
    /// `self` must come from `from_static` or `from_underlying::<T>`, possibly through clones and
    /// slices, so that its owner, if any, is a live `CustomArc<T>`.
    unsafe fn owner<T>(&self) -> Option<&CustomArc<T>> {
        // SAFETY: forwarded to the caller.
        let owner = |cell: &RefCountedCell| unsafe { cell.data.cast::<CustomArc<T>>().as_ref() };
        self.bytes.as_ref().map(owner)
    }

    /// The representation invariant, checked by the Kani proofs and the tests. Not compiled into
    /// normal builds. Static bytes have nothing to check: `from_static` took a `&'static [u8]`.
    ///
    /// # Safety
    ///
    /// Same as `owner`.
    pub(crate) unsafe fn is_valid<T: UnderlyingBytes>(&self) -> bool {
        // SAFETY: forwarded to the caller.
        let Some(owner) = (unsafe { self.owner::<T>() }) else {
            return true;
        };
        let owned = owner.data.as_ref();
        let owned_start = owned.as_ptr().addr();
        let view_start = self.ptr().addr().get();
        // The owner is alive while this handle exists...
        owner.rc.load(std::sync::atomic::Ordering::Relaxed) >= 1
            // ...and the view lies inside the bytes it owns.
            && owned_start <= view_start
            && view_start
                .checked_add(self.len())
                .is_some_and(|view_end| view_end <= owned_start + owned.len())
    }
}

// Implementations of `UnderlyingBytes` for common types.
impl UnderlyingBytes for Vec<u8> {}
impl UnderlyingBytes for Box<[u8]> {}
impl UnderlyingBytes for String {}

// Implementations of common traits for `Bytes`.
impl Default for Bytes {
    fn default() -> Self {
        Self::empty()
    }
}

impl<T: UnderlyingBytes> From<T> for Bytes {
    fn from(value: T) -> Self {
        Self::from_underlying(value)
    }
}

impl AsRef<[u8]> for Bytes {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl borrow::Borrow<[u8]> for Bytes {
    #[inline]
    fn borrow(&self) -> &[u8] {
        self.as_slice()
    }
}

impl ops::Deref for Bytes {
    type Target = [u8];
    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl<T: AsRef<[u8]>> PartialEq<T> for Bytes {
    #[inline]
    fn eq(&self, other: &T) -> bool {
        self.as_slice() == other.as_ref()
    }
}

impl Eq for Bytes {}

impl<T: AsRef<[u8]>> PartialOrd<T> for Bytes {
    fn partial_cmp(&self, other: &T) -> Option<cmp::Ordering> {
        self.as_slice().partial_cmp(other.as_ref())
    }
}

impl Ord for Bytes {
    fn cmp(&self, other: &Bytes) -> cmp::Ordering {
        self.as_slice().cmp(other.as_slice())
    }
}

impl hash::Hash for Bytes {
    // TODO should we cache the hash since we know the bytes are immutable?
    #[inline]
    fn hash<H: hash::Hasher>(&self, state: &mut H) {
        self.as_slice().hash(state);
    }
}

impl fmt::Debug for Bytes {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt::Debug::fmt(self.as_slice(), f)
    }
}

#[cfg(feature = "serde")]
impl Serialize for Bytes {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_bytes(self.as_slice())
    }
}

pub struct RefCountedCell {
    data: NonNull<()>,
    vtable: &'static RefCountedCellVTable,
}

unsafe impl Send for RefCountedCell {}
unsafe impl Sync for RefCountedCell {}

impl RefCountedCell {
    #[inline]
    /// Creates a new `RefCountedCell` from the given data and vtable.
    ///
    /// The data pointer can be used to store arbitrary data, that won't be dropped until the last
    /// clone to the `RefCountedCell` is dropped.
    /// The vtable customizes the behavior of a Waker which gets created from a RawWaker. For each
    /// operation on the Waker, the associated function in the vtable of the underlying RawWaker
    /// will be called.
    ///
    /// # Safety
    ///
    /// * The value pointed to by `data` must be 'static + Send + Sync
    pub const unsafe fn from_raw(data: NonNull<()>, vtable: &'static RefCountedCellVTable) -> Self {
        RefCountedCell { data, vtable }
    }
}

impl Clone for RefCountedCell {
    fn clone(&self) -> Self {
        unsafe { (self.vtable.clone)(self.data) }
    }
}

impl Drop for RefCountedCell {
    fn drop(&mut self) {
        unsafe { (self.vtable.drop)(self.data) }
    }
}

pub struct RefCountedCellVTable {
    pub clone: unsafe fn(NonNull<()>) -> RefCountedCell,
    pub drop: unsafe fn(NonNull<()>),
}

/// A custom Arc implementation that contains only the strong count
///
/// This struct is not exposed to the outside of this functions and is
/// only interacted with through the `RefCountedCell` API.
struct CustomArc<T> {
    rc: AtomicUsize,
    #[allow(unused)]
    data: T,
}

/// Creates a refcounted cell.
///
/// The data passed to this cell will only be dopped when the last
/// clone of the cell is dropped.
fn make_refcounted<T: Send + Sync + 'static>(data: T) -> RefCountedCell {
    unsafe fn custom_arc_clone<T>(data: NonNull<()>) -> RefCountedCell {
        unsafe {
            let custom_arc = data.cast::<CustomArc<T>>().as_ref();
            custom_arc
                .rc
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            RefCountedCell::from_raw(
                data,
                &RefCountedCellVTable {
                    clone: custom_arc_clone::<T>,
                    drop: custom_arc_drop::<T>,
                },
            )
        }
    }

    unsafe fn custom_arc_drop<T>(data: NonNull<()>) {
        unsafe {
            let custom_arc = data.cast::<CustomArc<T>>().as_ref();
            if custom_arc
                .rc
                .fetch_sub(1, std::sync::atomic::Ordering::Release)
                != 1
            {
                return;
            }

            // Run drop + free memory on the data manually rather than casting back to a box
            // because otherwise miri complains

            // See standard library documentation for std::sync::Arc to see why this is needed.
            // https://github.com/rust-lang/rust/blob/2a5da7acd4c3eae638aa1c46f3a537940e60a0e4/library/alloc/src/sync.rs#L2647-L2675
            std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
            {
                let custom_arc = data.cast::<CustomArc<T>>().as_mut();
                std::ptr::drop_in_place(custom_arc);
            }

            std::alloc::dealloc(
                data.as_ptr() as *mut u8,
                std::alloc::Layout::new::<CustomArc<T>>(),
            );
        }
    }

    let rc = Box::leak(Box::new(CustomArc {
        rc: AtomicUsize::new(1),
        data,
    })) as *mut _ as *const ();
    RefCountedCell {
        data: unsafe { NonNull::new_unchecked(rc as *mut ()) },
        vtable: &RefCountedCellVTable {
            clone: custom_arc_clone::<T>,
            drop: custom_arc_drop::<T>,
        },
    }
}

#[cfg(feature = "bytes_string")]
mod bytes_string;
#[cfg(feature = "bytes_string")]
pub use bytes_string::BytesString;

#[cfg(test)]
mod test;

#[cfg(kani)]
mod kani_proofs {
    //! Kani proofs for `Bytes`:
    //! 1. The constructors produce valid bytes (`is_valid()`), and `slice`, `slice_ref` and `clone`
    //!    keep them valid.
    //! 2. `slice` returns exactly `std`'s `get(range)`, without copying, and panics whenever `get`
    //!    returns `None`.
    //! 3. `slice_ref` returns `Some` exactly for an empty subset or a subset of the view.
    //! 4. For any sequence of clones, slices and drops, the owner is dropped exactly once, when its
    //!    last handle goes, and its reference count always equals the number of handles.
    //!
    //! Kani runs a single thread, so these proofs check the reference counting logic, not the
    //! atomic orderings that make it thread-safe.

    use super::*;
    use std::ops::{Bound, Range};
    use std::sync::atomic::Ordering;

    /// Capacity of the input buffers in the proofs below; each picks a symbolic length up to
    /// this. Four bytes give a view room for bytes before, inside and after it. Only the index
    /// arithmetic depends on it; the byte values are symbolic.
    const SLICE_BUFFER_CAPACITY: usize = 4;
    // The slicing proofs' `#[kani::unwind(5)]` must exceed the capacity.
    const _: () = if SLICE_BUFFER_CAPACITY >= 5 {
        panic!("raise the unwind bound of the slicing proofs")
    };

    /// How many `Owner`s were dropped.
    static OWNER_DROPS: AtomicUsize = AtomicUsize::new(0);

    /// Underlying bytes, `buf[..len]`, that count their drops. Generic over the buffer capacity,
    /// so that each proof module can pick its own.
    pub(crate) struct Owner<const N: usize> {
        buf: [u8; N],
        len: usize,
    }

    impl<const N: usize> AsRef<[u8]> for Owner<N> {
        fn as_ref(&self) -> &[u8] {
            &self.buf[..self.len]
        }
    }

    impl<const N: usize> Drop for Owner<N> {
        fn drop(&mut self) {
            OWNER_DROPS.fetch_add(1, Ordering::Relaxed);
        }
    }

    impl<const N: usize> UnderlyingBytes for Owner<N> {}

    /// Kani reports reaching this as a failure that is not a panic. So a `should_panic` proof
    /// that calls it after the code under test passes only if *every* path panics before.
    pub(crate) fn unreachable_unless_panicked() -> ! {
        // SAFETY: not safe on purpose, see above. Only reached if a proof fails.
        unsafe { std::hint::unreachable_unchecked() }
    }

    /// `is_valid()` for bytes made by `any_view_of` from a buffer of capacity `N`.
    pub(crate) fn is_valid_with<const N: usize>(bytes: &Bytes) -> bool {
        // SAFETY: all owners made from capacity-`N` buffers are `Owner<N>`s.
        unsafe { bytes.is_valid::<Owner<N>>() }
    }

    fn is_valid(bytes: &Bytes) -> bool {
        is_valid_with::<SLICE_BUFFER_CAPACITY>(bytes)
    }

    /// The reference count of the owner of `bytes`, or `None` for static bytes.
    fn ref_count(bytes: &Bytes) -> Option<usize> {
        // SAFETY: all owners in these proofs are `Owner<SLICE_BUFFER_CAPACITY>`s.
        let owner = unsafe { bytes.owner::<Owner<SLICE_BUFFER_CAPACITY>>() };
        owner.map(|owner| owner.rc.load(Ordering::Relaxed))
    }

    /// The owner of `bytes`, to check that handles share it.
    fn owner_ptr(bytes: &Bytes) -> Option<NonNull<()>> {
        bytes.bytes.as_ref().map(|cell| cell.data)
    }

    /// The bytes `buf[..len]`, static or owned, and a view of them at any offset and of any
    /// length: `(whole, range of the view in whole, view)`.
    pub(crate) fn any_view_of<const N: usize>(
        buf: [u8; N],
        len: usize,
    ) -> (Bytes, Range<usize>, Bytes) {
        let whole = if kani::any() {
            Bytes::from_static(&Box::leak(Box::new(buf))[..len])
        } else {
            Bytes::from_underlying(Owner { buf, len })
        };
        assert!(is_valid_with::<N>(&whole));
        kani::cover!(whole.bytes.is_some(), "owned");
        kani::cover!(whole.bytes.is_none(), "static");

        let start = kani::any_where(|start: &usize| *start <= len);
        let end = kani::any_where(|end: &usize| start <= *end && *end <= len);
        let mut view = whole.clone();
        // SAFETY: `start <= len`, so this is inside the buffer or one past its end.
        let view_ptr = unsafe { whole.ptr().add(start) };
        view.data = NonNull::slice_from_raw_parts(view_ptr, end - start);
        (whole, start..end, view)
    }

    /// A view of any bytes, see `any_view_of`.
    fn any_view() -> (Bytes, Range<usize>, Bytes) {
        let len = kani::any_where(|len: &usize| *len <= SLICE_BUFFER_CAPACITY);
        any_view_of::<SLICE_BUFFER_CAPACITY>(kani::any(), len)
    }

    fn any_bound() -> Bound<usize> {
        match kani::any_where(|variant: &u8| *variant < 3) {
            0 => Bound::Included(kani::any()),
            1 => Bound::Excluded(kani::any()),
            _ => Bound::Unbounded,
        }
    }

    /// For any range that `std` can index (`get` returns `Some`), `slice` returns a valid handle
    /// on exactly those bytes, without copying. A non-empty slice shares the owner.
    #[kani::proof]
    #[kani::unwind(5)]
    fn bytes_slice_matches_std_get() {
        let (_, _, view) = any_view();
        let range = (any_bound(), any_bound());
        if let Some(expected) = view.as_ref().get(range) {
            let rc_before = ref_count(&view);
            let sliced = view.slice(range);
            assert!(is_valid(&sliced));
            assert_eq!(sliced.as_ref(), expected);
            if expected.is_empty() {
                assert!(sliced.bytes.is_none());
                kani::cover!(view.len() > 0, "empty slice of non-empty bytes");
            } else {
                assert_eq!(sliced.as_ptr(), expected.as_ptr());
                assert_eq!(owner_ptr(&sliced), owner_ptr(&view));
                assert_eq!(ref_count(&view), rc_before.map(|rc| rc + 1));
                kani::cover!(rc_before.is_some(), "slice shares the owner");
                kani::cover!(sliced.len() < view.len(), "proper slice");
            }
            kani::cover!(matches!(range.0, Bound::Excluded(_)), "excluded start");
            kani::cover!(matches!(range.1, Bound::Included(_)), "included end");
            kani::cover!(
                matches!(range, (Bound::Unbounded, Bound::Unbounded)),
                "full range"
            );
        }
    }

    /// For any range that `std` can't index (`get` returns `None`), `slice` panics.
    #[kani::proof]
    #[kani::should_panic]
    fn bytes_slice_panics_outside_bounds() {
        let (_, _, view) = any_view();
        let range = (any_bound(), any_bound());
        kani::assume(view.as_ref().get(range).is_none());
        kani::cover!(range.0 == Bound::Excluded(usize::MAX), "start overflows");
        kani::cover!(range.1 == Bound::Included(usize::MAX), "end overflows");
        kani::cover!(
            range.1 == Bound::Excluded(view.len() + 1),
            "end past the length"
        );
        kani::cover!(
            range == (Bound::Included(1), Bound::Excluded(0)),
            "start after end"
        );
        let _ = view.slice(range);
        unreachable_unless_panicked();
    }

    /// `slice_ref` returns `Some` exactly when `subset` is empty or lies in the view, and then a
    /// valid handle on exactly `subset`, without copying. `subset` is any part of the buffer
    /// around the view or of a foreign buffer.
    #[kani::proof]
    #[kani::unwind(5)]
    fn bytes_slice_ref_finds_subsets() {
        let (whole, view_range, view) = any_view();
        let foreign: [u8; SLICE_BUFFER_CAPACITY] = kani::any();
        let same_buffer: bool = kani::any();
        let haystack: &[u8] = if same_buffer { &whole } else { &foreign };
        let start = kani::any_where(|start: &usize| *start <= haystack.len());
        let end = kani::any_where(|end: &usize| start <= *end && *end <= haystack.len());
        let subset = &haystack[start..end];

        let inside = same_buffer && view_range.start <= start && end <= view_range.end;
        match view.slice_ref(subset) {
            Some(found) => {
                assert!(subset.is_empty() || inside);
                assert!(is_valid(&found));
                assert_eq!(found.as_ref(), subset);
                if subset.is_empty() {
                    assert!(found.bytes.is_none());
                } else {
                    assert_eq!(found.as_ptr(), subset.as_ptr());
                    assert_eq!(owner_ptr(&found), owner_ptr(&view));
                }
                kani::cover!(
                    !subset.is_empty() && subset.len() < view.len(),
                    "proper subset"
                );
            }
            None => {
                assert!(!subset.is_empty() && !inside);
                kani::cover!(
                    same_buffer && start < view_range.start,
                    "starts before the view"
                );
                kani::cover!(same_buffer && end > view_range.end, "ends after the view");
                kani::cover!(!same_buffer, "foreign");
            }
        }
    }

    /// Handle slots in `bytes_refcount_drops_owner_once`.
    const HANDLES: usize = 3;
    /// Operations in `bytes_refcount_drops_owner_once`; each one replaces any slot, so three
    /// reach every count of handles from 0 to `HANDLES`.
    const STEPS: usize = 3;
    // `#[kani::unwind(4)]` must exceed both loop bounds.
    const _: () = if HANDLES >= 4 || STEPS >= 4 {
        panic!("raise the unwind bound")
    };

    /// For any sequence of clones, slices and drops, the reference count equals the number of
    /// handles on the owner, every handle stays valid, and the owner is dropped exactly once,
    /// when its last handle goes.
    #[kani::proof]
    #[kani::unwind(4)]
    #[kani::solver(minisat)]
    fn bytes_refcount_drops_owner_once() {
        let buf: [u8; SLICE_BUFFER_CAPACITY] = kani::any();
        let len = kani::any_where(|len: &usize| *len <= SLICE_BUFFER_CAPACITY);
        let mut handles: [Option<Bytes>; HANDLES] = Default::default();
        handles[0] = Some(Bytes::from_underlying(Owner { buf, len }));
        // Which handles hold the owner: all but empty slices, which are static.
        let mut holds = [false; HANDLES];
        holds[0] = true;

        for _ in 0..STEPS {
            let from = kani::any_where(|from: &usize| *from < HANDLES);
            let to = kani::any_where(|to: &usize| *to < HANDLES);
            let op = kani::any_where(|op: &u8| *op < 3);
            // Replace any slot by a clone or any slice of any handle, or drop it.
            let (handle, holder) = match (op, handles[from].as_ref()) {
                (0, Some(bytes)) => (Some(Bytes::clone(bytes)), holds[from]),
                (1, Some(bytes)) => {
                    let start = kani::any_where(|start: &usize| *start <= bytes.len());
                    let end = kani::any_where(|end: &usize| start <= *end && *end <= bytes.len());
                    (Some(bytes.slice(start..end)), holds[from] && start < end)
                }
                _ => (None, false),
            };
            handles[to] = handle; // Drops the old handle.
            holds[to] = holder;

            // The other handles are unchanged, and the reference count check below shows that
            // their owner is still alive.
            assert!(handles[to].iter().all(is_valid));
            for (handle, holds) in handles.iter().zip(holds) {
                assert_eq!(handle.as_ref().is_some_and(|b| b.bytes.is_some()), holds);
            }
            let holders = holds.iter().filter(|holds| **holds).count();
            match handles.iter().flatten().find(|bytes| bytes.bytes.is_some()) {
                Some(bytes) => {
                    assert_eq!(ref_count(bytes), Some(holders));
                    assert_eq!(OWNER_DROPS.load(Ordering::Relaxed), 0);
                    kani::cover!(holders == HANDLES, "every slot holds the owner");
                }
                None => {
                    assert_eq!(OWNER_DROPS.load(Ordering::Relaxed), 1);
                    kani::cover!(
                        handles.iter().any(Option::is_some),
                        "only empty slices left"
                    );
                }
            }
        }
        drop(handles);
        assert_eq!(OWNER_DROPS.load(Ordering::Relaxed), 1);
    }
}
