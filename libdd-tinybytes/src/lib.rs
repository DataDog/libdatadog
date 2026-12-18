// Copyright 2024-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Immutable, reference-counted byte buffers with zero-copy cloning and slicing.
//!
//! [`Bytes`] is a lightweight alternative to `bytes::Bytes` that implements `AsRef<[u8]>`. It can
//! wrap static data, take ownership of any [`UnderlyingBytes`] value (such as `Vec<u8>` or
//! `String`), or point into memory kept alive by a custom [`RefCountedCell`].
//!
//! With the `bytes_string` feature, `BytesString` adds a UTF-8 validated string on top of
//! [`Bytes`]. With the `serialization` feature, both types implement `serde::Serialize`.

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
    /// Creates a new `Bytes` from the given slice data and the refcount.
    ///
    /// # Safety
    ///
    /// * `ptr` must be valid for reads of `len` bytes, and those bytes must be initialized.
    /// * The memory must stay valid for reads as long as `refcount` or any of its clones is alive.
    ///   Every clone and non-empty slice of the returned `Bytes` holds a clone of `refcount`.
    /// * The memory must not be mutated while the returned `Bytes`, or any clone or slice of it,
    ///   exists. `Bytes` is immutable, and types such as `BytesString` rely on validated contents
    ///   staying unchanged.
    /// * `refcount` must uphold the contract documented on [`RefCountedCell::from_raw`].
    pub const unsafe fn from_raw_refcount(
        ptr: NonNull<u8>,
        len: usize,
        refcount: RefCountedCell,
    ) -> Self {
        unsafe { Self::from_raw(ptr, len, Some(refcount)) }
    }

    #[inline]
    /// Creates a new `Bytes` from the given slice data and an optional refcount. Can be used to
    /// rebuild a `Bytes` from the parts returned by [`Bytes::into_raw`].
    ///
    /// # Safety
    ///
    /// * `ptr` must be valid for reads of `len` bytes, and those bytes must be initialized.
    /// * If `bytes` is `Some`, the memory must stay valid for reads as long as the refcount or any
    ///   of its clones is alive. Every clone and non-empty slice of the returned `Bytes` holds a
    ///   clone of the refcount.
    /// * If `bytes` is `None`, nothing owns the memory. It must stay valid for reads as long as the
    ///   returned `Bytes`, or any clone or slice of it, exists. In practice, the memory must be
    ///   `'static`.
    /// * The memory must not be mutated while the returned `Bytes`, or any clone or slice of it,
    ///   exists. `Bytes` is immutable, and types such as `BytesString` rely on validated contents
    ///   staying unchanged.
    /// * If `bytes` is `Some`, it must uphold the contract documented on
    ///   [`RefCountedCell::from_raw`].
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
    #[inline]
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

    /// Creates `Bytes` that takes ownership of `value` and refers to its bytes without copying
    /// them.
    ///
    /// `value` is moved into a reference-counted allocation and dropped when the last `Bytes`
    /// that refers to it is dropped.
    ///
    /// # Examples
    ///
    /// ```
    /// use libdd_tinybytes::Bytes;
    ///
    /// let bytes = Bytes::from_underlying(b"hello".to_vec());
    /// assert_eq!(bytes.as_ref(), b"hello");
    /// ```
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

    /// Splits the `Bytes` into its data pointer, its length, and the refcount that keeps the data
    /// alive (`None` when nothing owns the data, as for static data).
    ///
    /// This doesn't change the reference count: the returned [`RefCountedCell`] owns the
    /// reference that the `Bytes` held. Rebuild the `Bytes` with [`Bytes::from_raw`], or drop the
    /// refcount, to release it.
    #[inline]
    pub fn into_raw(self) -> (NonNull<u8>, usize, Option<RefCountedCell>) {
        (self.ptr(), self.len(), self.bytes)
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

/// A type-erased reference to reference-counted data, which keeps the memory behind a [`Bytes`]
/// alive.
///
/// Cloning a cell acquires a new reference and dropping it releases one, through the functions
/// of its [`RefCountedCellVTable`]. [`Bytes::from_underlying`] creates one for you. Use
/// [`RefCountedCell::from_raw`] to plug in a reference count managed elsewhere, such as by a host
/// runtime.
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
    /// The data pointer can point to arbitrary data that must not be freed until the last clone of
    /// the `RefCountedCell` is dropped. The returned cell owns one reference to that data.
    ///
    /// Cloning the cell calls `vtable.clone(data)`, and dropping it calls `vtable.drop(data)`.
    ///
    /// # Safety
    ///
    /// * The value pointed to by `data` must be `'static + Send + Sync`.
    /// * The caller transfers ownership of one reference to `data` to the returned cell. That
    ///   reference is released when the cell is dropped.
    /// * `vtable.clone` must return a `RefCountedCell` that keeps the same data alive, typically by
    ///   incrementing the reference count and returning a cell with the same `data` and `vtable`.
    /// * `vtable.clone` must not let the reference count overflow. Safe code can leak clones
    ///   without limit (for example with [`std::mem::forget`]), and a count that wraps around frees
    ///   the data while it is still in use. Abort the process instead, as [`std::sync::Arc`] does
    ///   when the count would exceed `isize::MAX`.
    /// * `vtable.drop` must release exactly one reference, and free the data only when the last
    ///   reference is released.
    /// * `RefCountedCell` and `Bytes` are `Send + Sync`, so `vtable.clone` and `vtable.drop` can be
    ///   called concurrently from any thread. They must be thread-safe. For example, use an atomic
    ///   reference count, decrement it with `Release` ordering, and use an `Acquire` fence before
    ///   freeing the data, as [`std::sync::Arc`] does.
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

/// The functions that manage the reference count of a [`RefCountedCell`].
///
/// Both functions receive the `data` pointer passed to [`RefCountedCell::from_raw`]. See that
/// function for the contract they must uphold, including thread safety.
pub struct RefCountedCellVTable {
    /// Acquires a new reference to the data and returns a `RefCountedCell` that owns it.
    pub clone: unsafe fn(NonNull<()>) -> RefCountedCell,
    /// Releases one reference to the data, and frees it when the last reference is released.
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

/// Soft limit on the reference count of a [`CustomArc`], mirroring std::sync::Arc.
///
/// `unsigned_abs` is the lossless conversion of `isize::MAX` to `usize`.
const MAX_REFCOUNT: usize = isize::MAX.unsigned_abs();

/// Aborts the process when a [`CustomArc`] reference count overflows.
///
/// Aborting rather than panicking matches std::sync::Arc: the count has already been
/// incremented when the overflow is detected, so a caught panic would let the caller keep
/// cloning until the count wraps.
#[cold]
#[inline(never)]
fn refcount_overflow() -> ! {
    std::process::abort()
}

/// Creates a refcounted cell.
///
/// The data passed to this cell will only be dopped when the last
/// clone of the cell is dropped.
fn make_refcounted<T: Send + Sync + 'static>(data: T) -> RefCountedCell {
    unsafe fn custom_arc_clone<T>(data: NonNull<()>) -> RefCountedCell {
        unsafe {
            let custom_arc = data.cast::<CustomArc<T>>().as_ref();
            // Relaxed is enough for the increment, see std::sync::Arc::clone.
            let old = custom_arc
                .rc
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // Abort before the count can wrap to 0 (e.g. by `mem::forget`-ing clones in a loop):
            // a wrapped count frees the data while references are still alive. This is the
            // check std::sync::Arc::clone does; with the limit at isize::MAX, wrapping would need
            // about isize::MAX threads to all increment before any of them aborts.
            if old > MAX_REFCOUNT {
                refcount_overflow();
            }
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
