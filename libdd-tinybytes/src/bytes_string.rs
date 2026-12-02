// Copyright 2024-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::Bytes;
#[cfg(feature = "serde")]
use serde::ser::{Serialize, Serializer};
use std::borrow::Cow;
use std::fmt::{Debug, Formatter};
use std::{borrow::Borrow, hash, str::Utf8Error};

#[derive(Clone, Default, Eq, PartialEq)]
pub struct BytesString {
    bytes: Bytes,
}

#[cfg(feature = "serde")]
impl Serialize for BytesString {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl BytesString {
    /// Creates a `BytesString` from a slice of bytes.
    ///
    /// This function validates that the provided slice is valid UTF-8. If the slice is not valid
    /// UTF-8, an error is returned.
    ///
    /// # Arguments
    ///
    /// * `slice` - A byte slice that will be converted into a `BytesString`.
    ///
    /// # Returns
    ///
    /// A `Result` containing the `BytesString` if the slice is valid UTF-8, or a `Utf8Error` if
    /// the slice is not valid UTF-8.
    ///
    /// # Errors
    ///
    /// Returns a `Utf8Error` if the bytes are not valid UTF-8.
    pub fn from_slice(slice: &[u8]) -> Result<Self, Utf8Error> {
        std::str::from_utf8(slice)?;
        Ok(Self {
            bytes: Bytes::copy_from_slice(slice),
        })
    }

    #[inline]
    pub const fn from_static(value: &'static str) -> Self {
        // SAFETY: This is safe as a str is always a valid UTF-8 slice.
        unsafe { Self::from_bytes_unchecked(Bytes::from_static(value.as_bytes())) }
    }

    pub fn from_string(value: String) -> Self {
        // SAFETY: This is safe as a String is always a valid UTF-8 slice.
        unsafe { Self::from_bytes_unchecked(Bytes::from_underlying(value)) }
    }

    #[inline]
    pub fn from_cow(cow: Cow<'static, str>) -> Self {
        match cow {
            Cow::Borrowed(s) => Self::from_static(s),
            Cow::Owned(s) => Self::from_string(s),
        }
    }

    /// Creates a `BytesString` from a `tinybytes::Bytes` instance.
    ///
    /// This function validates that the provided `Bytes` instance contains valid UTF-8 data. If the
    /// data is not valid UTF-8, an error is returned.
    ///
    /// # Arguments
    ///
    /// * `bytes` - A `tinybytes::Bytes` instance that will be converted into a `BytesString`.
    ///
    /// # Returns
    ///
    /// A `Result` containing the `BytesString` if the bytes are valid UTF-8, or a `Utf8Error` if
    /// the bytes are not valid UTF-8.
    ///
    /// # Errors
    ///
    /// Returns a `Utf8Error` if the bytes are not valid UTF-8.
    pub fn from_bytes(bytes: Bytes) -> Result<Self, Utf8Error> {
        std::str::from_utf8(&bytes)?;
        Ok(Self { bytes })
    }

    /// Creates a `BytesString` from a string slice within the given buffer.
    ///
    /// # Arguments
    ///
    /// * `bytes` - A `tinybytes::Bytes` instance that will be converted into a `BytesString`.
    /// * `slice` - The string slice pointing into the given bytes that will form the `BytesString`.
    pub fn from_bytes_slice(bytes: &Bytes, slice: &str) -> Self {
        // SAFETY: This is safe as a str slice is definitely a valid UTF-8 slice.
        #[allow(clippy::expect_used)]
        unsafe {
            Self::from_bytes_unchecked(bytes.slice_ref(slice.as_bytes()).expect("Invalid slice"))
        }
    }

    /// Creates a `Option<BytesString>` from a string slice within the given buffer.
    ///
    /// # Arguments
    ///
    /// * `bytes` - A `tinybytes::Bytes` instance that will be converted into a `BytesString`.
    /// * `slice` - The string slice pointing into the given bytes that will form the `BytesString`.
    ///
    /// # Return
    ///
    /// Returns `None` if `slice` is not pointing into `bytes`.
    pub fn try_from_bytes_slice(bytes: &Bytes, slice: &str) -> Option<Self> {
        // SAFETY: This is safe as a str slice is definitely a valid UTF-8 slice.
        unsafe {
            Some(Self::from_bytes_unchecked(
                bytes.slice_ref(slice.as_bytes())?,
            ))
        }
    }

    /// Creates a `BytesString` from a `tinybytes::Bytes` instance without validating the bytes.
    ///
    /// This function does not perform any validation on the provided bytes, and assumes that the
    /// bytes are valid UTF-8. If the bytes are not valid UTF-8, the behavior is undefined.
    ///
    /// # Arguments
    ///
    /// * `bytes` - A `tinybytes::Bytes` instance that will be converted into a `BytesString`.
    ///
    /// # Safety
    ///
    /// This function is unsafe because it assumes the bytes are valid UTF-8. If the bytes are not
    /// valid UTF-8, the behavior is undefined.
    pub const unsafe fn from_bytes_unchecked(bytes: Bytes) -> Self {
        Self { bytes }
    }

    /// Returns the string slice representation of the `BytesString` (without validating the bytes).
    /// Typically, you should use `from_slice` or `from_bytes` when creating a BytesString to
    /// ensure the bytes are valid UTF-8 (if the bytes haven't already been validated by other
    /// means) so further validation may be unnecessary.
    pub fn as_str(&self) -> &str {
        // SAFETY: We assume all BytesStrings are valid UTF-8.
        unsafe { std::str::from_utf8_unchecked(&self.bytes) }
    }

    /// Returns a `String` with a copy of the `BytesString`.
    /// This is typically useful when you need to hold the content of a slice for a long time and
    /// don't want to prevent the buffer from being dropped earlier.
    pub fn copy_to_string(&self) -> String {
        self.as_str().to_string()
    }

    /// Returns `true` if the underlying bytes are empty.
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

impl Borrow<str> for BytesString {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for BytesString {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl From<String> for BytesString {
    fn from(value: String) -> Self {
        Self::from_string(value)
    }
}

impl From<&'static str> for BytesString {
    fn from(value: &'static str) -> Self {
        Self::from_static(value)
    }
}

impl From<Cow<'static, str>> for BytesString {
    fn from(value: Cow<'static, str>) -> Self {
        Self::from_cow(value)
    }
}

// We can't derive Hash from Bytes as [u8] and str do not provide the same hash
impl hash::Hash for BytesString {
    #[inline]
    fn hash<H: hash::Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl PartialEq<&str> for BytesString {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl Debug for BytesString {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.serialize_str(self.as_str())
    }
}

#[cfg(feature = "trace-model")]
impl libdd_trace_model::TraceText for BytesString {
    fn from_static(s: &'static str) -> Self {
        Self::from_static(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::hash::{DefaultHasher, Hash, Hasher};

    #[test]
    fn test_from_slice() {
        let slice = b"hello";
        let bytes_string = BytesString::from_slice(slice).unwrap();
        assert_eq!(bytes_string.as_str(), "hello");
    }

    #[test]
    fn test_from_slice_invalid_utf8() {
        let invalid_utf8_slice = &[0, 159, 146, 150];
        let result = BytesString::from_slice(invalid_utf8_slice);
        assert!(result.is_err());
    }

    #[test]
    fn test_from_bytes() {
        let bytes = Bytes::copy_from_slice(b"world");
        let bytes_string = BytesString::from_bytes(bytes).unwrap();
        assert_eq!(bytes_string.as_str(), "world");
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_from_bytes_invalid_utf8() {
        let invalid_utf8_bytes = Bytes::copy_from_slice(&[0, 159, 146, 150]);
        let result = BytesString::from_bytes(invalid_utf8_bytes);
        assert!(result.is_err());
    }

    #[test]
    fn test_from_bytes_unchecked() {
        let bytes = Bytes::copy_from_slice(b"unchecked");
        let bytes_string = unsafe { BytesString::from_bytes_unchecked(bytes) };
        assert_eq!(bytes_string.as_str(), "unchecked");
    }

    #[test]
    fn test_as_str() {
        let bytes_string = BytesString::from_slice(b"test").unwrap();
        assert_eq!(bytes_string.as_str(), "test");
    }

    #[test]
    fn test_serialize() {
        let bytes_string = BytesString::from_slice(b"serialize");
        let serialized = serde_json::to_string(&bytes_string.unwrap()).unwrap();
        assert_eq!(serialized, "\"serialize\"");
    }

    #[test]
    fn test_default() {
        let bytes_string: BytesString = Default::default();
        assert_eq!(bytes_string.as_str(), "");
    }

    #[test]
    fn test_borrow() {
        let bytes_string = BytesString::from_slice(b"borrow").unwrap();
        let borrowed: &str = bytes_string.borrow();
        assert_eq!(borrowed, "borrow");
    }

    #[test]
    fn test_from_string() {
        let string = String::from("hello");
        let bytes_string = BytesString::from(string);
        assert_eq!(bytes_string.as_str(), "hello")
    }

    #[test]
    fn test_from_static_str() {
        let static_str = "hello";
        let bytes_string = BytesString::from_static(static_str);
        assert_eq!(bytes_string.as_str(), "hello")
    }

    #[test]
    fn test_from_static_str_impl() {
        let static_str = "hello";
        let bytes_string = BytesString::from(static_str);
        assert_eq!(bytes_string.as_str(), "hello")
    }

    fn calculate_hash<T: Hash>(t: &T) -> u64 {
        let mut s = DefaultHasher::new();
        t.hash(&mut s);
        s.finish()
    }

    #[test]
    fn test_hash() {
        let bytes_string = BytesString::from_slice(b"test hash").unwrap();
        assert_eq!(calculate_hash(&bytes_string), calculate_hash(&"test hash"));
    }

    #[test]
    fn test_copy_to_string() {
        let bytes_string = BytesString::from("hello");
        assert_eq!(bytes_string.copy_to_string(), "hello")
    }
}

#[cfg(kani)]
mod kani_proofs {
    //! Kani proofs that `from_bytes` accepts exactly UTF-8 bytes, and that `try_from_bytes_slice`
    //! and `from_bytes_slice` accept exactly the `str`s inside the bytes.

    use super::*;
    use crate::kani_proofs::{any_view_of, is_valid_with, unreachable_unless_panicked};
    use std::ops::Range;

    /// Capacity of the UTF-8 input buffers: room for any two chars of up to 4 bytes each, so that
    /// a view can start or end on a char boundary or inside a char of every width.
    const UTF8_BUFFER_CAPACITY: usize = 2 * 4;
    // The `#[kani::unwind(9)]` below must exceed the capacity.
    const _: () = if UTF8_BUFFER_CAPACITY >= 9 {
        panic!("raise the unwind bound of the UTF-8 proofs")
    };

    fn is_valid(bytes: &Bytes) -> bool {
        is_valid_with::<UTF8_BUFFER_CAPACITY>(bytes)
    }

    /// Any two chars, encoded. Building UTF-8 from chars is much faster for CBMC than assuming
    /// `from_utf8` on symbolic bytes.
    fn any_utf8() -> ([u8; UTF8_BUFFER_CAPACITY], usize) {
        let (first, second): (char, char) = (kani::any(), kani::any());
        let len = first.len_utf8() + second.len_utf8();
        let mut buf = [0; UTF8_BUFFER_CAPACITY];
        let first_len = first.encode_utf8(&mut buf).len();
        second.encode_utf8(&mut buf[first_len..]);
        (buf, len)
    }

    /// `from_bytes` accepts a view of a UTF-8 buffer exactly when it is empty or starts and ends
    /// on char boundaries, and then keeps the bytes without copying.
    #[kani::proof]
    #[kani::unwind(9)]
    fn bytes_string_from_bytes_checks_utf8() {
        let (buf, len) = any_utf8();
        let (_, view_range, view) = any_view_of(buf, len);
        // SAFETY: `any_utf8` returns UTF-8.
        let text = unsafe { std::str::from_utf8_unchecked(&buf[..len]) };
        // An empty view is UTF-8 even inside a char.
        let utf8 = view.is_empty() || text.get(view_range).is_some();
        match BytesString::from_bytes(view.clone()) {
            Ok(string) => {
                assert!(utf8);
                assert!(is_valid(&string.bytes));
                assert_eq!(string.as_str().as_ptr(), view.as_ptr());
                assert_eq!(string.as_str().len(), view.len());
                kani::cover!(view.len() > 1 && view[0] >= 0x80, "multi-byte char");
                kani::cover!(view.len() == 4 && view[0] >= 0xF0, "4-byte char");
            }
            Err(_) => {
                assert!(!utf8);
                kani::cover!(true, "view splits a char");
            }
        }
    }

    /// Any part of the UTF-8 buffer around the view, or of a foreign UTF-8 buffer, as a `str`,
    /// and whether it lies in the view. `None` if it doesn't start and end on char boundaries.
    fn any_subset<'a>(
        whole: &'a Bytes,
        view_range: &Range<usize>,
        foreign: &'a str,
    ) -> Option<(&'a str, bool)> {
        let same_buffer: bool = kani::any();
        // SAFETY: `whole` comes from `any_utf8`.
        let whole = unsafe { std::str::from_utf8_unchecked(whole) };
        let haystack = if same_buffer { whole } else { foreign };
        let start = kani::any_where(|start: &usize| *start <= haystack.len());
        let end = kani::any_where(|end: &usize| start <= *end && *end <= haystack.len());
        let inside = same_buffer && view_range.start <= start && end <= view_range.end;
        Some((haystack.get(start..end)?, inside))
    }

    /// `try_from_bytes_slice` returns `Some` exactly when `subset` is empty or lies in the bytes,
    /// and then a valid string equal to `subset`, without copying. `from_bytes_slice` agrees.
    #[kani::proof]
    #[kani::unwind(9)]
    fn bytes_string_try_from_bytes_slice_finds_subsets() {
        let (buf, len) = any_utf8();
        let (whole, view_range, view) = any_view_of(buf, len);
        let (foreign, foreign_len) = any_utf8();
        // SAFETY: `any_utf8` returns UTF-8.
        let foreign = unsafe { std::str::from_utf8_unchecked(&foreign[..foreign_len]) };
        if let Some((subset, inside)) = any_subset(&whole, &view_range, foreign) {
            match BytesString::try_from_bytes_slice(&view, subset) {
                Some(found) => {
                    assert!(subset.is_empty() || inside);
                    assert!(is_valid(&found.bytes));
                    assert_eq!(found.as_str(), subset);
                    if !subset.is_empty() {
                        assert_eq!(found.as_str().as_ptr(), subset.as_ptr());
                    }
                    assert_eq!(
                        BytesString::from_bytes_slice(&view, subset).as_str(),
                        subset
                    );
                    kani::cover!(
                        subset.len() > 1 && subset.as_bytes()[0] >= 0x80,
                        "multi-byte char"
                    );
                }
                None => {
                    assert!(!subset.is_empty() && !inside);
                    let buffer = whole.as_ptr().addr()..whole.as_ptr().addr() + whole.len();
                    let in_buffer = buffer.contains(&subset.as_ptr().addr());
                    kani::cover!(in_buffer, "in the buffer but outside the view");
                }
            }
        }
    }

    /// `from_bytes_slice` panics for any non-empty `subset` outside the bytes.
    #[kani::proof]
    #[kani::should_panic]
    fn bytes_string_from_bytes_slice_panics_outside() {
        let (buf, len) = any_utf8();
        let (whole, view_range, view) = any_view_of(buf, len);
        let (foreign, foreign_len) = any_utf8();
        // SAFETY: `any_utf8` returns UTF-8.
        let foreign = unsafe { std::str::from_utf8_unchecked(&foreign[..foreign_len]) };
        if let Some((subset, inside)) = any_subset(&whole, &view_range, foreign) {
            kani::assume(!subset.is_empty() && !inside);
            let _ = BytesString::from_bytes_slice(&view, subset);
            unreachable_unless_panicked();
        }
    }
}
