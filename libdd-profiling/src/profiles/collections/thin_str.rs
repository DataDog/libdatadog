// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use libdd_alloc::{AllocError, Allocator};
use std::alloc::Layout;
use std::borrow::Borrow;
use std::ffi::c_void;
use std::marker::PhantomData;
use std::mem::{MaybeUninit, align_of};
use std::ops::Deref;
use std::ptr::NonNull;
use std::{fmt, hash, ptr};

const USIZE_WIDTH: usize = core::mem::size_of::<usize>();

/// A struct which acts like a thin slice reference. It does this by storing
/// the length of the slice just before the elements of the slice.
///
/// # Invariants
///
/// The allocation backing is `[u8]`-like, laid out directly after the 8-byte (native-endian) length
/// (see [`Self::layout_for`]). Consequently, `T` must have an alignment of 1 so that we can safely
/// create references. This is enforced at compile time in [`Self::layout_for`], which every safe
/// construction and deallocation path goes through.
#[derive(Copy, Clone)]
#[repr(C)]
pub struct ThinSlice<'a, T: Copy> {
    thin_ptr: ThinPtr<T>,

    /// Since [`ThinSlice`] doesn't hold a reference but acts like one,
    // indicate this to the compiler with phantom data.
    // This takes up no space.
    _marker: PhantomData<&'a [T]>,
}

impl<T: Copy + fmt::Debug> fmt::Debug for ThinSlice<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.deref().fmt(f)
    }
}

/// A struct which acts like a thin &str. It does this by storing the size
/// of the string just before the bytes of the string.
#[derive(Copy, Clone)]
#[repr(transparent)]
pub struct ThinStr<'a> {
    inner: ThinSlice<'a, u8>,
}

impl ThinStr<'_> {
    pub fn into_raw(self) -> NonNull<c_void> {
        self.inner.thin_ptr.size_ptr.cast()
    }

    /// Re-creates a [`ThinStr`] created by [`ThinStr::into_raw`].
    ///
    /// # Safety
    ///
    /// `this` needs to be created from [``ThinStr::into_raw`] and the storage
    /// it belongs to should still be alive.
    pub unsafe fn from_raw(this: NonNull<c_void>) -> Self {
        // SAFETY: `this` must have been produced by `ThinStr::into_raw` for
        // a compatible `ThinStr` allocation. After calling this function, the
        // original raw pointer must not be used again.
        let thin_ptr = ThinPtr {
            size_ptr: this.cast(),
            _marker: PhantomData,
        };
        Self {
            inner: ThinSlice {
                thin_ptr,
                _marker: PhantomData,
            },
        }
    }
}

impl fmt::Debug for ThinStr<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.deref().fmt(f)
    }
}

// SAFETY: a `ThinPtr<T>` is a non-owning, `Copy` view that is only used to read
// the `[T]` it points to (the backing storage, e.g. an arena, owns the data and
// must outlive the views). It thus behaves like a `&[T]`: sending or sharing a
// view lets several threads read the same `T`s concurrently, so both `Send` and
// `Sync` require `T: Sync`, exactly like `&[T]`.
//
// `ThinSlice` and `ThinStr` derive `Send`/`Sync` from this (and from
// `PhantomData<&'a [T]>`, which has the same bounds).
unsafe impl<T: Copy + Sync> Send for ThinPtr<T> {}
unsafe impl<T: Copy + Sync> Sync for ThinPtr<T> {}

impl ThinStr<'static> {
    pub const fn new() -> ThinStr<'static> {
        ThinStr {
            inner: ThinSlice {
                thin_ptr: EMPTY_INLINE_STRING.as_thin_ptr(),
                _marker: PhantomData,
            },
        }
    }

    pub const fn end_timestamp_ns() -> ThinStr<'static> {
        ThinStr {
            inner: ThinSlice {
                thin_ptr: END_TIMESTAMP_NS.as_thin_ptr(),
                _marker: PhantomData,
            },
        }
    }

    pub const fn local_root_span_id() -> ThinStr<'static> {
        ThinStr {
            inner: ThinSlice {
                thin_ptr: LOCAL_ROOT_SPAN_ID.as_thin_ptr(),
                _marker: PhantomData,
            },
        }
    }

    pub const fn trace_endpoint() -> ThinStr<'static> {
        ThinStr {
            inner: ThinSlice {
                thin_ptr: TRACE_ENDPOINT.as_thin_ptr(),
                _marker: PhantomData,
            },
        }
    }

    pub const fn span_id() -> ThinStr<'static> {
        ThinStr {
            inner: ThinSlice {
                thin_ptr: SPAN_ID.as_thin_ptr(),
                _marker: PhantomData,
            },
        }
    }

    pub const fn thread_id() -> ThinStr<'static> {
        ThinStr {
            inner: ThinSlice {
                thin_ptr: THREAD_ID.as_thin_ptr(),
                _marker: PhantomData,
            },
        }
    }

    pub const fn thread_name() -> ThinStr<'static> {
        ThinStr {
            inner: ThinSlice {
                thin_ptr: THREAD_NAME.as_thin_ptr(),
                _marker: PhantomData,
            },
        }
    }
}

impl Default for ThinStr<'static> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> Borrow<InlineString> for ConstString<N> {
    fn borrow(&self) -> &InlineString {
        let thin_ptr = ThinPtr {
            size_ptr: NonNull::from(self).cast::<u8>(),
            _marker: PhantomData,
        };
        // SAFETY: the object is layout compatible and lifetime is safe, and
        // inline strings are valid UTF-8.
        unsafe { &*thin_ptr.inline_string_ptr().as_ptr() }
    }
}

#[repr(transparent)]
#[derive(Clone, Copy)]
struct ThinPtr<T: Copy> {
    /// Points to the beginning of an inline slice of T.
    size_ptr: NonNull<u8>,
    _marker: PhantomData<T>,
}

#[repr(C)]
pub struct InlineSlice<T: Copy> {
    /// Stores the len of `data` in native endian.
    size: [u8; core::mem::size_of::<usize>()],
    data: [T],
}

impl<T: Copy> Deref for InlineSlice<T> {
    type Target = [T];
    fn deref(&self) -> &Self::Target {
        &self.data
    }
}

#[repr(C)]
pub struct InlineString {
    /// Stores the len of `data` in native endian.
    size: [u8; core::mem::size_of::<usize>()],
    data: str,
}

impl Deref for InlineString {
    type Target = str;
    fn deref(&self) -> &Self::Target {
        &self.data
    }
}

impl<T: Copy> ThinPtr<T> {
    /// Reads the size prefix to get the length of the slice.
    const fn len(self) -> usize {
        // SAFETY: ThinPtr points to the size prefix of the slice.
        let size = unsafe { self.size_ptr.cast::<[u8; USIZE_WIDTH]>().as_ptr().read() };
        usize::from_ne_bytes(size)
    }

    /// Returns a wide pointer to an inline slice. The pointer is mut but you
    /// most likely shouldn't modify it.
    const fn inline_slice_ptr(self) -> NonNull<InlineSlice<T>> {
        let len = self.len();
        let slice = ptr::slice_from_raw_parts_mut(self.size_ptr.as_ptr(), len);
        // SAFETY: derived from a non-null pointer self.size_ptr.
        unsafe { NonNull::new_unchecked(slice as *mut [()] as *mut InlineSlice<T>) }
    }
}

impl ThinPtr<u8> {
    /// Returns a wide pointer to an inline string. The pointer is mut but you
    /// most likely shouldn't modify it.
    ///
    /// # Safety
    /// The bytes must be valid UTF-8 and originate from a valid `InlineString`
    /// layout created by this module.
    const unsafe fn inline_string_ptr(self) -> NonNull<InlineString> {
        let len = self.len();
        let slice = ptr::slice_from_raw_parts_mut(self.size_ptr.as_ptr(), len);
        // SAFETY: derived from a non-null pointer self.size_ptr.
        unsafe { NonNull::new_unchecked(slice as *mut [()] as *mut InlineString) }
    }
}

// Generic ThinSlice implementation
impl<'a, T: Copy> ThinSlice<'a, T> {
    /// Returns the length of the slice.
    pub fn len(&self) -> usize {
        self.thin_ptr.len()
    }

    /// Returns true if the slice is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the slice as a `&[T]`.
    pub fn as_slice(&self) -> &[T] {
        // SAFETY: ThinSlice is layout compatible with InlineSlice, and the
        // lifetime is correct.
        let inline_slice = unsafe { self.thin_ptr.inline_slice_ptr().as_ref() };
        &inline_slice.data
    }

    /// Computes the layout for a slice of the given length.
    pub fn layout_for(slice: &[T]) -> Result<Layout, AllocError> {
        // The backing allocation is laid out with alignment 1 and the data starts right after the
        // 8-byte size prefix, so `T` with alignment > 1 would make the `&[T]` and `&InlineSlice<T>`
        // references produced by this type misaligned (undefined behavior).
        const {
            assert!(
                align_of::<T>() == 1,
                "ThinSlice<T> requires T to have alignment 1"
            )
        }

        let len = slice.len();
        let element_size = core::mem::size_of::<T>();
        let data_size = len.checked_mul(element_size).ok_or(AllocError)?;
        let total_size = USIZE_WIDTH.checked_add(data_size).ok_or(AllocError)?;
        Layout::from_size_align(total_size, 1).map_err(|_| AllocError)
    }

    /// Allocates memory for a slice and returns a pointer to uninitialized memory.
    pub fn try_allocate_for<A: Allocator>(
        slice: &[T],
        alloc: &A,
    ) -> Result<NonNull<[MaybeUninit<u8>]>, AllocError> {
        let layout = Self::layout_for(slice)?;
        let obj = alloc.allocate(layout)?;
        let ptr = obj.cast::<MaybeUninit<u8>>();
        Ok(NonNull::slice_from_raw_parts(ptr, obj.len()))
    }

    /// Tries to create a [`ThinSlice`] in the uninitialized space.
    ///
    /// # Errors
    ///
    /// Returns an error if the spare capacity is not large enough.
    pub fn try_from_slice_in(
        slice: &[T],
        spare_capacity: &'a mut [MaybeUninit<u8>],
    ) -> Result<Self, AllocError> {
        let layout = Self::layout_for(slice)?;
        if spare_capacity.len() < layout.size() {
            return Err(AllocError);
        }

        let allocation = spare_capacity.as_mut_ptr().cast::<u8>();

        // Write the size prefix
        let size_bytes = slice.len().to_ne_bytes();
        // SAFETY: we've verified the allocation is big enough and aligned.
        unsafe { core::ptr::copy_nonoverlapping(size_bytes.as_ptr(), allocation, USIZE_WIDTH) };

        // Write the data
        let data = unsafe { allocation.add(USIZE_WIDTH).cast::<T>() };
        // SAFETY: the allocation is big enough, locations are distinct, and
        // the memory is safe for writing.
        unsafe { core::ptr::copy_nonoverlapping(slice.as_ptr(), data, slice.len()) };

        let size_ptr = unsafe { NonNull::new_unchecked(allocation) };
        let thin_ptr = ThinPtr {
            size_ptr,
            _marker: PhantomData,
        };
        let _marker = PhantomData;
        Ok(ThinSlice { thin_ptr, _marker })
    }

    /// Creates a [`ThinSlice`] in the uninitialized space without checking capacity.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `spare_capacity` has enough space for the slice
    /// as determined by [`Self::layout_for`].
    ///
    /// Like every [`ThinSlice`], `T` must have alignment 1.
    pub unsafe fn from_slice_in_unchecked(
        slice: &[T],
        spare_capacity: &'a mut [MaybeUninit<u8>],
    ) -> Self {
        unsafe {
            let allocation = spare_capacity.as_mut_ptr().cast::<u8>();

            // Write the size prefix
            let size_bytes = slice.len().to_ne_bytes();
            core::ptr::copy_nonoverlapping(size_bytes.as_ptr(), allocation, USIZE_WIDTH);

            // Write the data
            let data = allocation.add(USIZE_WIDTH).cast::<T>();
            core::ptr::copy_nonoverlapping(slice.as_ptr(), data, slice.len());

            let size_ptr = NonNull::new_unchecked(allocation);
            let thin_ptr = ThinPtr {
                size_ptr,
                _marker: PhantomData,
            };
            let _marker = PhantomData;
            ThinSlice { thin_ptr, _marker }
        }
    }

    /// Returns the memory layout of this slice.
    pub fn layout(&self) -> Layout {
        // layout_for only fails on overflow or invalid align; for valid T and lengths
        // produced by this type, it should always succeed. In case of error, fall back to
        // a conservative layout that matches the actual allocation.
        Self::layout_for(self.as_slice()).unwrap_or_else(|_| unsafe {
            // Size = prefix + data length, with alignment of 1
            Layout::from_size_align_unchecked(USIZE_WIDTH + self.len(), 1)
        })
    }
}

impl<T: Copy> Deref for ThinSlice<'_, T> {
    type Target = [T];
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl<T: Copy> PartialEq for ThinSlice<'_, T>
where
    T: PartialEq,
{
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl<T: Copy> Eq for ThinSlice<'_, T> where T: Eq {}

impl<T: Copy> hash::Hash for ThinSlice<'_, T>
where
    T: hash::Hash,
{
    fn hash<H: hash::Hasher>(&self, state: &mut H) {
        self.as_slice().hash(state)
    }
}

impl<T: Copy> Borrow<[T]> for ThinSlice<'_, T> {
    fn borrow(&self) -> &[T] {
        self.as_slice()
    }
}

impl<T: Copy> Borrow<InlineSlice<T>> for ThinSlice<'_, T> {
    fn borrow(&self) -> &InlineSlice<T> {
        // SAFETY: ThinSlice is layout compatible with InlineSlice, and the
        // lifetime is correct.
        unsafe { self.thin_ptr.inline_slice_ptr().as_ref() }
    }
}

// String-specific ThinStr implementations that delegate to ThinSlice
impl<'a> ThinStr<'a> {
    // Note: len(), is_empty(), and as_bytes() are available through Deref<Target = str>

    /// Computes the layout for a string of the given length.
    pub fn layout_for(str: &str) -> Result<Layout, AllocError> {
        ThinSlice::layout_for(str.as_bytes())
    }

    /// Allocates memory for a string and returns a pointer to uninitialized memory.
    pub fn try_allocate_for<A: Allocator>(
        str: &str,
        alloc: &A,
    ) -> Result<NonNull<[MaybeUninit<u8>]>, AllocError> {
        ThinSlice::try_allocate_for(str.as_bytes(), alloc)
    }

    /// Tries to create a [`ThinStr`] in the uninitialized space.
    ///
    /// # Errors
    ///
    /// Returns an error if the spare capacity is not large enough.
    pub fn try_from_str_in(
        str: &str,
        spare_capacity: &'a mut [MaybeUninit<u8>],
    ) -> Result<Self, AllocError> {
        let inner = ThinSlice::try_from_slice_in(str.as_bytes(), spare_capacity)?;
        Ok(ThinStr { inner })
    }

    /// Creates a [`ThinStr`] in the uninitialized space without checking capacity.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `spare_capacity` has enough space for the string
    /// as determined by [`Self::layout_for`].
    pub unsafe fn from_str_in_unchecked(
        str: &str,
        spare_capacity: &'a mut [MaybeUninit<u8>],
    ) -> Self {
        unsafe {
            let inner = ThinSlice::from_slice_in_unchecked(str.as_bytes(), spare_capacity);
            ThinStr { inner }
        }
    }

    /// Returns the memory layout of this string.
    pub fn layout(&self) -> Layout {
        self.inner.layout()
    }
}

impl Deref for ThinStr<'_> {
    type Target = str;
    fn deref(&self) -> &Self::Target {
        let inline_string: &InlineString = self.borrow();
        &inline_string.data
    }
}

impl Borrow<str> for ThinStr<'_> {
    fn borrow(&self) -> &str {
        self.deref()
    }
}

impl Borrow<InlineString> for ThinStr<'_> {
    fn borrow(&self) -> &InlineString {
        // SAFETY: as long as the lifetime is correct, then this is also safe.
        // If the caller is lying about the lifetime (e.g. dynamic lifetimes)
        // then the caller needs to be cautious about borrowing this, and
        // ThinStr only stores valid UTF-8 strings.
        unsafe { self.inner.thin_ptr.inline_string_ptr().as_ref() }
    }
}

impl PartialEq for ThinStr<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.deref() == other.deref()
    }
}

impl Eq for ThinStr<'_> {}

impl hash::Hash for ThinStr<'_> {
    fn hash<H: hash::Hasher>(&self, state: &mut H) {
        // Hash as a string to maintain consistency with &str
        self.deref().hash(state)
    }
}

impl<'a> ThinStr<'a> {
    /// Creates a [`ThinStr`] from a [`ThinSlice`] of bytes without checking
    /// that the bytes are valid UTF-8.
    ///
    /// # Safety
    ///
    /// The bytes of `inner` must be valid UTF-8.
    pub unsafe fn from_utf8_unchecked(inner: ThinSlice<'a, u8>) -> Self {
        ThinStr { inner }
    }
}

impl<'a> From<ThinStr<'a>> for ThinSlice<'a, u8> {
    fn from(thin_str: ThinStr<'a>) -> Self {
        thin_str.inner
    }
}

#[cfg(any(kani, test))]
impl<T: Copy> ThinSlice<'_, T> {
    /// The representation invariant, checked by the Kani proofs and the tests. Not compiled into
    /// normal builds. The elements start right after the length prefix, and `layout()` is exactly
    /// the prefix and the elements, with alignment 1, so deallocating with it is correct. The bytes
    /// of a `ThinStr` are also UTF-8: the proofs read back the `str` they came from.
    pub(crate) fn is_valid(&self) -> bool {
        let elements = self.as_slice();
        let prefix_end = self.thin_ptr.size_ptr.as_ptr().wrapping_add(USIZE_WIDTH);
        let layout = self.layout();
        elements.as_ptr().cast::<u8>() == prefix_end.cast_const()
            && Self::layout_for(elements) == Ok(layout)
            && layout.size() == USIZE_WIDTH + core::mem::size_of_val(elements)
            && layout.align() == 1
    }
}

/// [`ConstString`] is used to create the storage needed for static strings
/// that back [`ThinStr`]s.
#[repr(C)]
pub struct ConstString<const N: usize> {
    /// Stores the len of `data`.
    size: [u8; core::mem::size_of::<usize>()],
    data: [u8; N],
}

impl<const N: usize> ConstString<N> {
    const fn new(str: &str) -> Self {
        // Meant for complile-time validation.
        #[allow(clippy::panic)]
        if str.len() != N {
            panic!("string length and storage mismatch for ConstString")
        }
        ConstString::<N> {
            size: N.to_ne_bytes(),
            data: {
                let src = str.as_bytes();
                let mut dst = [0u8; N];
                let mut i = 0usize;
                while i < N {
                    dst[i] = src[i];
                    i += 1;
                }
                dst
            },
        }
    }
    const fn as_thin_ptr(&self) -> ThinPtr<u8> {
        let ptr = core::ptr::addr_of!(self.size).cast::<u8>();
        // SAFETY: derived from static address, and ThinStr does not allow
        // modifications, so the mut-cast is also fine.
        let size_ptr = unsafe { NonNull::new_unchecked(ptr.cast_mut()) };
        ThinPtr {
            size_ptr,
            _marker: PhantomData,
        }
    }
}

static EMPTY_INLINE_STRING: ConstString<0> = ConstString::new("");
static END_TIMESTAMP_NS: ConstString<16> = ConstString::new("end_timestamp_ns");
static LOCAL_ROOT_SPAN_ID: ConstString<18> = ConstString::new("local root span id");
static TRACE_ENDPOINT: ConstString<14> = ConstString::new("trace endpoint");
static SPAN_ID: ConstString<7> = ConstString::new("span id");
static THREAD_ID: ConstString<9> = ConstString::new("thread id");
static THREAD_NAME: ConstString<11> = ConstString::new("thread name");

#[cfg(test)]
mod tests {
    use super::*;
    use libdd_alloc::Global;

    const TEST_STRINGS: [&str; 5] = [
        "datadog",
        "MyNamespace.MyClass.MyMethod(Int32 id, String name)",
        "/var/run/datadog/apm.socket",
        "[truncated]",
        "Sidekiq::❨╯°□°❩╯︵┻━┻",
    ];

    #[test]
    fn test_allocation_and_deallocation() {
        let alloc = &Global;

        let mut thin_strs: Vec<ThinStr> = TEST_STRINGS
            .iter()
            .copied()
            .map(|str| {
                let obj = ThinStr::try_allocate_for(str, alloc).unwrap();
                // SAFETY: just allocated the bytes, no other references exist,
                // so we can safely turn it into `&mut [MaybeUninit<u8>]`.
                let uninit = unsafe { &mut *obj.as_ptr() };
                let thin_str = ThinStr::try_from_str_in(str, uninit).unwrap();
                assert!(thin_str.inner.is_valid());
                let actual = thin_str.deref();
                assert_eq!(str, actual);
                thin_str
            })
            .collect();

        // This could detect out-of-bounds reads.
        for (thin_str, str) in thin_strs.iter().zip(TEST_STRINGS) {
            let actual = thin_str.deref();
            assert_eq!(str, actual);
        }

        for thin_str in thin_strs.drain(..) {
            unsafe { alloc.deallocate(thin_str.inner.thin_ptr.size_ptr, thin_str.layout()) };
        }
    }

    #[test]
    fn test_empty_string() {
        let alloc = &Global;

        let obj = ThinStr::try_allocate_for("", alloc).unwrap();
        let uninit = unsafe { &mut *obj.as_ptr() };
        let thin_str = ThinStr::try_from_str_in("", uninit).unwrap();
        assert!(thin_str.inner.is_valid());

        assert_eq!(thin_str.deref(), "");
        assert_eq!(thin_str.deref().len(), 0);

        unsafe { alloc.deallocate(thin_str.inner.thin_ptr.size_ptr, thin_str.layout()) };
    }

    #[test]
    fn test_single_byte_strings() {
        let alloc = &Global;
        let single_bytes = ["a", "z", "0", "9", "!", "~"];

        for &s in &single_bytes {
            let obj = ThinStr::try_allocate_for(s, alloc).unwrap();
            let uninit = unsafe { &mut *obj.as_ptr() };
            let thin_str = ThinStr::try_from_str_in(s, uninit).unwrap();
            assert!(thin_str.inner.is_valid());

            assert_eq!(thin_str.deref(), s);
            assert_eq!(thin_str.deref().len(), 1);

            unsafe { alloc.deallocate(thin_str.inner.thin_ptr.size_ptr, thin_str.layout()) };
        }
    }

    #[test]
    fn test_boundary_lengths() {
        let alloc = &Global;

        // Test strings around common boundary sizes
        let test_cases = [
            ("", 0),
            ("a", 1),
            ("ab", 2),
            ("abc", 3),
            ("abcd", 4),
            ("abcdefg", 7),
            ("abcdefgh", 8),
            ("abcdefghijklmno", 15),
            ("abcdefghijklmnop", 16),
            ("abcdefghijklmnopqrstuvwxyz123456", 32),
            ("abcdefghijklmnopqrstuvwxyz1234567", 33),
        ];

        for (s, expected_len) in test_cases {
            assert_eq!(s.len(), expected_len);

            let obj = ThinStr::try_allocate_for(s, alloc).unwrap();
            let uninit = unsafe { &mut *obj.as_ptr() };
            let thin_str = ThinStr::try_from_str_in(s, uninit).unwrap();
            assert!(thin_str.inner.is_valid());

            assert_eq!(thin_str.deref(), s);
            assert_eq!(thin_str.deref().len(), expected_len);

            unsafe { alloc.deallocate(thin_str.inner.thin_ptr.size_ptr, thin_str.layout()) };
        }
    }

    #[test]
    fn test_unicode_edge_cases() {
        let alloc = &Global;

        let unicode_cases = [
            "é",                  // 2-byte UTF-8
            "€",                  // 3-byte UTF-8
            "🦀",                 // 4-byte UTF-8
            "\u{0000}",           // Null character
            "\u{FFFD}",           // Replacement character
            "a\u{0000}b",         // Embedded null
            "\n\r\t",             // Control characters
            "\u{1F600}\u{1F601}", // Multiple emoji
        ];

        for s in unicode_cases {
            let obj = ThinStr::try_allocate_for(s, alloc).unwrap();
            let uninit = unsafe { &mut *obj.as_ptr() };
            let thin_str = ThinStr::try_from_str_in(s, uninit).unwrap();
            assert!(thin_str.inner.is_valid());

            assert_eq!(thin_str.deref(), s);
            assert_eq!(thin_str.deref().len(), s.len());

            unsafe { alloc.deallocate(thin_str.inner.thin_ptr.size_ptr, thin_str.layout()) };
        }
    }

    #[test]
    fn test_capacity() {
        // Test that try_from_str_in fails when there's not enough space
        let test_string = "hello world";
        let mut small_buffer = [std::mem::MaybeUninit::uninit(); 5]; // Too small

        let result = ThinStr::try_from_str_in(test_string, &mut small_buffer);
        assert!(result.is_err());

        // Test with exactly the right amount of space
        let required_size = test_string.len() + core::mem::size_of::<usize>();
        let mut buffer = vec![std::mem::MaybeUninit::uninit(); required_size];

        let thin_str = ThinStr::try_from_str_in(test_string, &mut buffer).unwrap();

        assert!(thin_str.inner.is_valid());
        assert_eq!(thin_str.deref(), test_string);
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig {
            // Reduce test cases under miri for faster execution
            cases: if cfg!(miri) { 16 } else { 256 },
            ..proptest::prelude::ProptestConfig::default()
        })]

        #[test]
        fn test_thin_str_properties(test_string in ".*") {
            use std::borrow::Borrow;
            use std::hash::{Hash, Hasher};
            use std::collections::hash_map::DefaultHasher;

            let alloc = &Global;

            // Test layout calculation property
            let layout = ThinStr::layout_for(&test_string).unwrap();
            let min_size = test_string.len() + core::mem::size_of::<usize>();
            assert!(layout.size() >= min_size);
            assert!(layout.align() >= 1);
            assert!(layout.align().is_power_of_two());

            // Create ThinStr
            let obj = ThinStr::try_allocate_for(&test_string, alloc).unwrap();
            let uninit = unsafe { &mut *obj.as_ptr() };
            let thin_str = ThinStr::try_from_str_in(&test_string, uninit).unwrap();
            assert!(thin_str.inner.is_valid());

            // Test borrowing properties
            let borrowed_str: &str = thin_str.borrow();
            assert_eq!(borrowed_str, test_string);

            let borrowed_inline: &InlineString = thin_str.borrow();
            assert_eq!(borrowed_inline.deref(), test_string);

            // Test deref consistency
            assert_eq!(thin_str.deref(), test_string);
            assert_eq!(thin_str.deref().len(), test_string.len());

            // Test hash consistency property
            let mut hasher1 = DefaultHasher::new();
            thin_str.hash(&mut hasher1);
            let hash1 = hasher1.finish();

            let mut hasher2 = DefaultHasher::new();
            test_string.hash(&mut hasher2);
            let hash2 = hasher2.finish();

            assert_eq!(hash1, hash2);

            // Test equality property - create another ThinStr with same content
            let obj2 = ThinStr::try_allocate_for(&test_string, alloc).unwrap();
            let uninit2 = unsafe { &mut *obj2.as_ptr() };
            let thin_str2 = ThinStr::try_from_str_in(&test_string, uninit2).unwrap();
            assert!(thin_str2.inner.is_valid());

            // Should be equal even though they're different allocations
            assert_eq!(thin_str, thin_str2);

            // Cleanup
            unsafe {
                alloc.deallocate(thin_str.inner.thin_ptr.size_ptr, thin_str.layout());
                alloc.deallocate(thin_str2.inner.thin_ptr.size_ptr, thin_str2.layout());
            }
        }
    }

    #[test]
    fn test_large_string() {
        let alloc = &Global;

        // Test a reasonably large string
        let large_string = "x".repeat(10000);
        let obj = ThinStr::try_allocate_for(&large_string, alloc).unwrap();
        let uninit = unsafe { &mut *obj.as_ptr() };
        let thin_str = ThinStr::try_from_str_in(&large_string, uninit).unwrap();
        assert!(thin_str.inner.is_valid());

        assert_eq!(thin_str.deref(), large_string);
        assert_eq!(thin_str.deref().len(), 10000);

        unsafe { alloc.deallocate(thin_str.inner.thin_ptr.size_ptr, thin_str.layout()) };
    }
}

#[cfg(kani)]
mod kani_proofs {
    //! Kani proofs for `ThinSlice` and `ThinStr`, for slices of up to `ELEMENTS_CAPACITY` elements
    //! and strings of up to two chars, with symbolic contents:
    //! 1. `try_from_slice_in` and `from_slice_in_unchecked` build a valid thin slice (`is_valid()`)
    //!    for any slice, in spare capacity at any offset of a buffer and of any length, that reads
    //!    back exactly the slice and writes nothing outside its `layout()`; `try_from_slice_in`
    //!    fails, writing nothing, exactly when the spare capacity is too small. The length prefix
    //!    round-trips for any length.
    //! 2. A `ThinStr` allocated for any string reads back exactly that string, survives the raw and
    //!    `ThinSlice` round trips, and deallocates exactly the block it was allocated in.
    //! 3. `==` and `Hash` agree with those of `[T]` and `str`, as `Borrow` requires. (`Debug`
    //!    delegates to them too, but isn't proven: `core::fmt` is too slow for CBMC.)
    //! 4. The static strings, and `ConstString::new` for any string of its length, are valid
    //!    `ThinStr`s; `ConstString::new` panics for any other string.
    //!
    //! All the elements have alignment 1, so the fixed addresses CBMC gives the buffers don't limit
    //! the cases: the offsets into them are symbolic, which also puts elements at odd addresses.

    use super::*;
    use core::cell::{Cell, UnsafeCell};
    use core::mem::size_of;

    /// Capacity of the input slices; each proof picks a symbolic length up to this, with symbolic
    /// elements. Only the size arithmetic and the copies depend on the length, and three elements
    /// put an element between the first and the last.
    const ELEMENTS_CAPACITY: usize = 3;
    /// The largest element type in the proofs, so that element and byte counts differ.
    type WideElement = [u8; 2];
    /// Room for the length prefix, the largest input, and one more byte, so that the spare capacity
    /// can be a view at any offset that is too small, exactly large enough, or larger than needed.
    const SPARE_CAPACITY: usize = USIZE_WIDTH + ELEMENTS_CAPACITY * size_of::<WideElement>() + 1;
    // The slice proofs' `#[kani::unwind(16)]` must exceed the capacity: CBMC unrolls the byte
    // comparisons.
    const _: () = if SPARE_CAPACITY >= 16 {
        panic!("raise the unwind bound of the slice proofs")
    };

    /// Capacity of the string buffers: room for two chars of up to 4 bytes each, so that strings
    /// mix chars of every width.
    const STR_CAPACITY: usize = 2 * 4;
    /// The stub allocator over-allocates by up to this many bytes.
    const MAX_EXTRA: usize = 2;
    const STUB_CAPACITY: usize = USIZE_WIDTH + STR_CAPACITY + MAX_EXTRA;
    // The string proofs' `#[kani::unwind(9)]` must exceed the string capacity, which is also the
    // longest `ConstString` in the proofs.
    const _: () = if STR_CAPACITY >= 9 {
        panic!("raise the unwind bound of the string proofs")
    };
    /// Room for what `Hash` writes for the inputs above. The longest is the hash of
    /// three `WideElement`s: a length prefix, then each element's own length prefix and its two
    /// bytes.
    const RECORDER_CAPACITY: usize = USIZE_WIDTH + ELEMENTS_CAPACITY * (USIZE_WIDTH + 2);
    // The `Recorder` proofs' `#[kani::unwind(39)]` must exceed its capacity: CBMC unrolls the byte
    // comparisons.
    const _: () = if RECORDER_CAPACITY >= 39 {
        panic!("raise the unwind bound of the `Recorder` proofs")
    };

    /// Ends a `#[kani::should_panic]` proof. On its own, `should_panic` passes as soon as *some*
    /// path panics: a path that returns normally is not a failure. Reaching this is a failure that
    /// is not a panic (undefined behavior), so the proof passes only if *every* path that is not
    /// excluded by a `kani::assume` panics before getting here.
    /// Checked with Kani 0.68.0: dropping the panicking call makes the proof fail with
    /// "encountered failures other than panics".
    fn unreachable_unless_panicked() -> ! {
        // SAFETY: deliberately unsound; only reached when the proof fails.
        unsafe { std::hint::unreachable_unchecked() }
    }

    /// `bytes` as spare capacity for the constructors.
    fn as_spare(bytes: &mut [u8]) -> &mut [MaybeUninit<u8>] {
        // SAFETY: `MaybeUninit<u8>` has the layout of `u8`, and the constructors only write
        // initialized bytes.
        unsafe { &mut *(ptr::from_mut(bytes) as *mut [MaybeUninit<u8>]) }
    }

    /// Any string of up to two chars, as `(buffer, len)`; the string is `buffer[..len]`. Building
    /// UTF-8 from symbolic chars is much faster for CBMC than validating symbolic bytes.
    fn any_str_bytes() -> ([u8; STR_CAPACITY], usize) {
        let mut buf = [0; STR_CAPACITY];
        let mut len = 0;
        let mut push = |c: Option<char>| {
            if let Some(c) = c {
                len += c.encode_utf8(&mut buf[len..]).len();
            }
        };
        push(kani::any());
        push(kani::any());
        (buf, len)
    }

    /// Both constructors, from any slice into a view of spare capacity at any offset and of any
    /// length; see the module docs.
    fn check_from_slice_in<T: Copy + PartialEq + kani::Arbitrary>() {
        let elements: [T; ELEMENTS_CAPACITY] = kani::any();
        let len = kani::any_where(|len: &usize| *len <= ELEMENTS_CAPACITY);
        let slice = &elements[..len];
        let layout = Layout::from_size_align(USIZE_WIDTH + size_of_val(slice), 1).unwrap();
        assert_eq!(ThinSlice::layout_for(slice), Ok(layout));

        let mut spare_bytes: [u8; SPARE_CAPACITY] = kani::any();
        let before = spare_bytes;
        let start = kani::any_where(|start: &usize| *start <= SPARE_CAPACITY);
        let end = kani::any_where(|end: &usize| start <= *end && *end <= SPARE_CAPACITY);
        let fits = end - start >= layout.size();
        let spare_start = spare_bytes.as_ptr().wrapping_add(start);
        let spare = as_spare(&mut spare_bytes[start..end]);
        let unchecked = fits && kani::any();
        let result = if unchecked {
            // SAFETY: the spare capacity fits the layout.
            Ok(unsafe { ThinSlice::from_slice_in_unchecked(slice, spare) })
        } else {
            ThinSlice::try_from_slice_in(slice, spare)
        };
        match result {
            Ok(thin) => {
                assert!(fits);
                assert!(thin.is_valid());
                assert_eq!(thin.thin_ptr.size_ptr.as_ptr().cast_const(), spare_start);
                assert_eq!(thin.len(), len);
                assert_eq!(thin.is_empty(), len == 0);
                assert!(*thin == *slice);
                assert!(<ThinSlice<T> as Borrow<[T]>>::borrow(&thin) == slice);
                let inline: &InlineSlice<T> = thin.borrow();
                assert!(**inline == *slice);
                assert_eq!(thin.layout(), layout);
                // Nothing was written outside the layout.
                let block_end = start + layout.size();
                assert!(spare_bytes[..start] == before[..start]);
                assert!(spare_bytes[block_end..] == before[block_end..]);
                kani::cover!(unchecked, "from_slice_in_unchecked");
                kani::cover!(!unchecked, "try_from_slice_in succeeds");
                kani::cover!(len == 0, "empty slice");
                kani::cover!(len == ELEMENTS_CAPACITY, "longest slice");
                kani::cover!(end - start == layout.size(), "exact spare capacity");
                kani::cover!(end > block_end, "spare capacity larger than needed");
                kani::cover!(spare_start.addr() % 2 == 1, "at an odd address");
            }
            Err(_) => {
                assert!(!fits);
                assert!(spare_bytes == before);
                kani::cover!(end - start == layout.size() - 1, "one byte too small");
                kani::cover!(end == start, "no spare capacity");
            }
        }
    }

    /// The constructors for slices of bytes; see the module docs.
    #[kani::proof]
    #[kani::unwind(16)]
    fn thin_slice_from_slice_in_round_trips_bytes() {
        check_from_slice_in::<u8>();
    }

    /// The constructors for slices of two-byte elements; see the module docs.
    #[kani::proof]
    #[kani::unwind(16)]
    fn thin_slice_from_slice_in_round_trips_wide_elements() {
        check_from_slice_in::<WideElement>();
    }

    /// The length prefix round-trips for any length, up to `usize::MAX`, and `layout_for` doesn't
    /// overflow: zero-sized elements make slices of any length that need only the prefix.
    #[kani::proof]
    fn thin_slice_from_slice_in_round_trips_any_zst_len() {
        let len: usize = kani::any();
        // SAFETY: any number of zero-sized elements fits at a dangling, aligned pointer.
        let slice = unsafe { std::slice::from_raw_parts(NonNull::<()>::dangling().as_ptr(), len) };
        let mut spare_bytes = [0; USIZE_WIDTH];
        let thin = ThinSlice::try_from_slice_in(slice, as_spare(&mut spare_bytes)).unwrap();
        assert!(thin.is_valid());
        assert_eq!(thin.len(), len);
        assert_eq!(thin.layout(), Layout::new::<[u8; USIZE_WIDTH]>());
        kani::cover!(len > isize::MAX as usize, "longer than any slice of bytes");
    }

    /// Underlying allocator: hands out at most one block, from a buffer it owns, with symbolic
    /// over-allocation. Any call may fail. `deallocate` asserts that it gets back exactly that
    /// block, with the layout it was allocated with.
    struct Stub {
        backing: UnsafeCell<[u8; STUB_CAPACITY]>,
        extra: usize,
        live: Cell<Option<(NonNull<u8>, Layout)>>,
    }

    impl Stub {
        fn new() -> Self {
            Self {
                backing: UnsafeCell::new([0; STUB_CAPACITY]),
                extra: kani::any_where(|extra| *extra <= MAX_EXTRA),
                live: Cell::new(None),
            }
        }
    }

    // SAFETY: blocks are in `backing`, which lives as long as the stub, and only one is live.
    unsafe impl Allocator for Stub {
        fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
            let len = layout.size() + self.extra;
            let fails = kani::any()
                || self.live.get().is_some()
                || len > STUB_CAPACITY
                || layout.align() > 1;
            if fails {
                return Err(AllocError);
            }
            let start = NonNull::new(self.backing.get().cast::<u8>()).unwrap();
            self.live.set(Some((start, layout)));
            Ok(NonNull::slice_from_raw_parts(start, len))
        }

        unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
            let (start, live_layout) = self.live.take().expect("no live block");
            assert_eq!(ptr, start);
            assert_eq!(layout, live_layout);
        }
    }

    /// A `ThinStr` allocated for any string with an allocator that may fail or over-allocate, and
    /// written with either constructor, is valid, reads back exactly the string, survives
    /// `into_raw`/`from_raw` and the round trip through `ThinSlice<u8>`, and its `layout()` is the
    /// one it was allocated with, so deallocating with it returns exactly the block.
    #[kani::proof]
    #[kani::unwind(9)]
    fn thin_str_allocate_round_trips() {
        let (buf, len) = any_str_bytes();
        // SAFETY: `any_str_bytes` returns UTF-8.
        let text = unsafe { std::str::from_utf8_unchecked(&buf[..len]) };
        let layout = ThinStr::layout_for(text).unwrap();
        let stub = Stub::new();
        'run: {
            let Ok(block) = ThinStr::try_allocate_for(text, &stub) else {
                kani::cover!(true, "allocation failed");
                break 'run;
            };
            assert!(block.len() >= layout.size());
            // SAFETY: the stub just handed out the block, and nothing else refers to it.
            let spare = unsafe { &mut *block.as_ptr() };
            let thin = if kani::any() {
                kani::cover!(true, "try_from_str_in");
                ThinStr::try_from_str_in(text, spare).unwrap()
            } else {
                kani::cover!(true, "from_str_in_unchecked");
                // SAFETY: the block fits the layout.
                unsafe { ThinStr::from_str_in_unchecked(text, spare) }
            };
            assert!(thin.inner.is_valid());
            assert_eq!(&*thin, text);
            assert_eq!(thin.layout(), layout);

            let raw = thin.into_raw();
            assert_eq!(raw.cast::<u8>(), block.cast::<u8>());
            // SAFETY: `raw` comes from `into_raw`, and the block is still live.
            let thin = unsafe { ThinStr::from_raw(raw) };
            let bytes = ThinSlice::from(thin);
            assert_eq!(bytes.as_slice(), text.as_bytes());
            // SAFETY: the bytes come from a `ThinStr`.
            let thin = unsafe { ThinStr::from_utf8_unchecked(bytes) };
            assert_eq!(<ThinStr as Borrow<str>>::borrow(&thin), text);
            let inline: &InlineString = thin.borrow();
            assert_eq!(&**inline, text);
            kani::cover!(len == STR_CAPACITY, "two 4-byte chars");
            kani::cover!(len == 0, "empty string");
            kani::cover!(block.len() > layout.size(), "over-allocated");

            // SAFETY: the block was allocated by the stub, and `thin` is its last use.
            unsafe { stub.deallocate(thin.into_raw().cast(), thin.layout()) };
        }
        assert!(stub.live.take().is_none(), "block leaked");
    }

    /// The static strings are valid `ThinStr`s that read back their text, borrowing their
    /// `ConstString` storage as an `InlineString` agrees, and `Default` is the empty string.
    // The unwind bound exceeds the longest static, "local root span id" (18 bytes): CBMC unrolls
    // the byte comparisons.
    #[kani::proof]
    #[kani::unwind(19)]
    fn thin_str_statics_are_valid() {
        let statics: [(ThinStr<'static>, &InlineString, &str); 7] = [
            (ThinStr::new(), EMPTY_INLINE_STRING.borrow(), ""),
            (
                ThinStr::end_timestamp_ns(),
                END_TIMESTAMP_NS.borrow(),
                "end_timestamp_ns",
            ),
            (
                ThinStr::local_root_span_id(),
                LOCAL_ROOT_SPAN_ID.borrow(),
                "local root span id",
            ),
            (
                ThinStr::trace_endpoint(),
                TRACE_ENDPOINT.borrow(),
                "trace endpoint",
            ),
            (ThinStr::span_id(), SPAN_ID.borrow(), "span id"),
            (ThinStr::thread_id(), THREAD_ID.borrow(), "thread id"),
            (ThinStr::thread_name(), THREAD_NAME.borrow(), "thread name"),
        ];
        for (thin, inline, text) in statics {
            assert!(thin.inner.is_valid());
            assert_eq!(&*thin, text);
            assert_eq!(&**inline, text);
        }
        assert_eq!(&*ThinStr::default(), "");
    }

    /// One of the `ConstString` lengths in the proofs: empty, one byte, 4 (a string of up to two
    /// chars can have it with chars of every width: 4, 1 + 3, 2 + 2, 3 + 1), and `STR_CAPACITY`
    /// (two 4-byte chars). `ConstString`'s length is a const generic, so it can't be symbolic.
    fn any_const_string_len() -> usize {
        match kani::any_where(|choice: &u8| *choice < 4) {
            0 => 0,
            1 => 1,
            2 => 4,
            _ => STR_CAPACITY,
        }
    }

    /// `ConstString::<len>::new(text)`, for a `len` from `any_const_string_len`; if it returns, the
    /// storage is a valid `ThinStr` that reads back `text`.
    fn check_const_string_new(len: usize, text: &str) {
        match len {
            0 => check_const_string_new_of::<0>(text),
            1 => check_const_string_new_of::<1>(text),
            4 => check_const_string_new_of::<4>(text),
            _ => check_const_string_new_of::<STR_CAPACITY>(text),
        }
    }

    fn check_const_string_new_of<const N: usize>(text: &str) {
        let storage = ConstString::<N>::new(text);
        let thin = ThinStr {
            inner: ThinSlice {
                thin_ptr: storage.as_thin_ptr(),
                _marker: PhantomData,
            },
        };
        assert!(thin.inner.is_valid());
        assert_eq!(&*thin, text);
        let inline: &InlineString = storage.borrow();
        assert_eq!(&**inline, text);
    }

    /// `ConstString::new` stores any string of its length as a valid `ThinStr`.
    #[kani::proof]
    #[kani::unwind(9)]
    fn const_string_new_round_trips() {
        let (buf, len) = any_str_bytes();
        let storage_len = any_const_string_len();
        kani::assume(len == storage_len);
        // SAFETY: `any_str_bytes` returns UTF-8.
        let text = unsafe { std::str::from_utf8_unchecked(&buf[..len]) };
        check_const_string_new(storage_len, text);
        kani::cover!(len == 0, "empty string");
        kani::cover!(
            len == 4 && buf[0] < 0x80 && buf[1] >= 0x80,
            "ASCII, then a 3-byte char"
        );
        kani::cover!(len == STR_CAPACITY, "two 4-byte chars");
    }

    /// `ConstString::new` panics for any string of another length.
    #[kani::proof]
    #[kani::should_panic]
    #[kani::unwind(9)]
    fn const_string_new_panics_on_other_lengths() {
        let (buf, len) = any_str_bytes();
        let storage_len = any_const_string_len();
        kani::assume(len != storage_len);
        // SAFETY: `any_str_bytes` returns UTF-8.
        let text = unsafe { std::str::from_utf8_unchecked(&buf[..len]) };
        kani::cover!(len < storage_len, "shorter than the storage");
        kani::cover!(len > storage_len, "longer than the storage");
        check_const_string_new(storage_len, text);
        unreachable_unless_panicked();
    }

    /// What was written to a `Hasher`, to compare hashes without computing them (SipHash on
    /// symbolic data would be slow).
    #[derive(PartialEq)]
    struct Recorder {
        bytes: [u8; RECORDER_CAPACITY],
        len: usize,
    }

    impl Recorder {
        fn hash_of<V: hash::Hash + ?Sized>(value: &V) -> Self {
            let mut recorder = Self::new();
            value.hash(&mut recorder);
            recorder
        }

        fn new() -> Self {
            Self {
                bytes: [0; RECORDER_CAPACITY],
                len: 0,
            }
        }
    }

    impl hash::Hasher for Recorder {
        fn write(&mut self, bytes: &[u8]) {
            self.bytes[self.len..self.len + bytes.len()].copy_from_slice(bytes);
            self.len += bytes.len();
        }

        fn finish(&self) -> u64 {
            0
        }
    }

    /// Two thin slices of any slices: `==` and `Hash` agree with those of `[T]`.
    fn check_eq_hash_agree<T>()
    where
        T: Copy + Eq + hash::Hash + kani::Arbitrary,
    {
        let any_slice = || {
            let elements: [T; ELEMENTS_CAPACITY] = kani::any();
            let len = kani::any_where(|len: &usize| *len <= ELEMENTS_CAPACITY);
            (elements, len)
        };
        let (a_elements, a_len) = any_slice();
        let (b_elements, b_len) = any_slice();
        let (a_slice, b_slice) = (&a_elements[..a_len], &b_elements[..b_len]);
        let mut a_bytes = [0; SPARE_CAPACITY];
        let mut b_bytes = [0; SPARE_CAPACITY];
        let a = ThinSlice::try_from_slice_in(a_slice, as_spare(&mut a_bytes)).unwrap();
        let b = ThinSlice::try_from_slice_in(b_slice, as_spare(&mut b_bytes)).unwrap();
        assert_eq!(a == b, a_slice == b_slice);
        assert!(Recorder::hash_of(&a) == Recorder::hash_of(a_slice));
        kani::cover!(a == b && a_len > 0, "equal and not empty");
        kani::cover!(a != b && a_len == b_len, "same length, different elements");
    }

    /// `==` and `Hash` of thin slices of bytes and of two-byte elements agree with those of `[T]`.
    #[kani::proof]
    #[kani::unwind(39)]
    fn thin_slice_eq_hash_agree_with_slices() {
        check_eq_hash_agree::<u8>();
        check_eq_hash_agree::<WideElement>();
    }

    /// `==` and `Hash` of `ThinStr`s of any strings agree with those of `str`.
    #[kani::proof]
    #[kani::unwind(39)]
    fn thin_str_eq_hash_agree_with_str() {
        let (a_buf, a_len) = any_str_bytes();
        let (b_buf, b_len) = any_str_bytes();
        // SAFETY: `any_str_bytes` returns UTF-8.
        let a_text = unsafe { std::str::from_utf8_unchecked(&a_buf[..a_len]) };
        // SAFETY: as above.
        let b_text = unsafe { std::str::from_utf8_unchecked(&b_buf[..b_len]) };
        let mut a_bytes = [0; USIZE_WIDTH + STR_CAPACITY];
        let mut b_bytes = [0; USIZE_WIDTH + STR_CAPACITY];
        let a = ThinStr::try_from_str_in(a_text, as_spare(&mut a_bytes)).unwrap();
        let b = ThinStr::try_from_str_in(b_text, as_spare(&mut b_bytes)).unwrap();
        assert_eq!(a == b, a_text == b_text);
        assert!(Recorder::hash_of(&a) == Recorder::hash_of(a_text));
        kani::cover!(a == b && a_len > 0, "equal and not empty");
        kani::cover!(a != b && a_len == b_len, "same length, different chars");
    }
}
