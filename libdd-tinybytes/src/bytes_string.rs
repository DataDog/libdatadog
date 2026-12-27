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
    ///
    /// # Panics
    ///
    /// Panics if `slice` is non-empty and does not point into `bytes`. Use
    /// [`BytesString::try_from_bytes_slice`] for a non-panicking version.
    #[inline]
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
        // Formats like `Display` (no quotes), as before. Doesn't need serde's `Serializer` impl
        // for `Formatter`, so it builds without the `serialization` feature.
        std::fmt::Display::fmt(self.as_str(), f)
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

    #[cfg_attr(miri, ignore = "error path only; validation fails before any unsafe")]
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

    #[test]
    fn test_debug_formats_like_display() {
        let bytes_string = BytesString::from_static("hello");
        assert_eq!(format!("{bytes_string:?}"), "hello");
        assert_eq!(format!("{bytes_string:>7?}"), "  hello");
    }
}

#[cfg(kani)]
mod kani_proofs {
    //! Kani proofs for `BytesString`, for text of up to two chars:
    //! 1. `from_bytes` accepts exactly the views of UTF-8 text that start and end on char
    //!    boundaries. The text is always valid UTF-8, so these proofs check where the view cuts it;
    //!    UTF-8 validation itself is `std::str::from_utf8`.
    //! 2. `try_from_bytes_slice` and `from_bytes_slice` accept exactly the `str`s inside the bytes.
    //! 3. The other safe constructors also keep the text, without copying except for `from_slice`.
    //! 4. `==` and `hash` agree with `str`'s, as `Borrow<str>` requires.

    use super::*;
    use crate::kani_helpers::{HashRecorder, any_utf8, unreachable_unless_panicked};
    use crate::kani_proofs::{
        RECORDER_CAPACITY, StaticBuffer, any_range, any_view_of, is_valid_with,
    };
    use std::ops::Range;

    /// Capacity of the UTF-8 input buffers: room for any two chars of up to 4 bytes each, so that
    /// a view can start or end on a char boundary or inside a char of every width.
    const UTF8_BUFFER_CAPACITY: usize = 2 * 4;
    // The unwind bounds below, 9 or more, must exceed the capacity.
    const _: () = if UTF8_BUFFER_CAPACITY >= 9 {
        panic!("raise the unwind bound of the UTF-8 proofs")
    };

    /// `is_valid_with` at this module's capacity.
    fn is_valid(bytes: &Bytes) -> bool {
        is_valid_with::<UTF8_BUFFER_CAPACITY>(bytes)
    }

    /// The text made by `any_utf8`.
    fn text((buf, len): &([u8; UTF8_BUFFER_CAPACITY], usize)) -> &str {
        // SAFETY: `any_utf8` returns UTF-8.
        unsafe { std::str::from_utf8_unchecked(&buf[..*len]) }
    }

    /// `from_bytes` accepts a view of UTF-8 text exactly when it is empty or starts and ends on
    /// char boundaries, and then keeps the bytes without copying.
    #[kani::proof]
    #[kani::unwind(9)]
    fn bytes_string_from_bytes_checks_utf8() {
        let utf8 = any_utf8::<UTF8_BUFFER_CAPACITY>();
        let (_static_buffer, _whole, view_range, view) = any_view_of(utf8.0, utf8.1);
        // An empty view is UTF-8 even inside a char.
        let utf8 = view.is_empty() || text(&utf8).get(view_range).is_some();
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

    /// A `str` in the UTF-8 bytes `whole` or in `foreign`, see `any_subset`.
    struct Subset<'a> {
        text: &'a str,
        same_buffer: bool,
        /// Whether `text` lies in the view.
        inside: bool,
    }

    /// Any part of the UTF-8 bytes `whole` around the view, or of the foreign text, as a `str`.
    fn any_subset<'a>(
        whole: &'a Bytes,
        view_range: &Range<usize>,
        foreign: &'a ([u8; UTF8_BUFFER_CAPACITY], usize),
    ) -> Subset<'a> {
        let same_buffer: bool = kani::any();
        // SAFETY: `whole` comes from `any_utf8`.
        let whole = unsafe { std::str::from_utf8_unchecked(whole) };
        let haystack = if same_buffer { whole } else { text(foreign) };
        let range = any_range(haystack.len());
        let text = haystack.get(range.clone());
        kani::assume(text.is_some()); // A `str` starts and ends on char boundaries.
        let inside = same_buffer && view_range.start <= range.start && range.end <= view_range.end;
        Subset {
            text: text.unwrap_or_default(),
            same_buffer,
            inside,
        }
    }

    /// `try_from_bytes_slice` returns `Some` exactly when `subset` is empty or lies in the bytes,
    /// and then a valid string equal to `subset`, without copying. `from_bytes_slice` agrees.
    #[kani::proof]
    #[kani::unwind(9)]
    fn bytes_string_try_from_bytes_slice_finds_subsets() {
        let utf8 = any_utf8::<UTF8_BUFFER_CAPACITY>();
        let (_static_buffer, whole, view_range, view) = any_view_of(utf8.0, utf8.1);
        let foreign = any_utf8::<UTF8_BUFFER_CAPACITY>();
        let subset = any_subset(&whole, &view_range, &foreign);
        match BytesString::try_from_bytes_slice(&view, subset.text) {
            Some(found) => {
                assert!(subset.text.is_empty() || subset.inside);
                assert!(is_valid(&found.bytes));
                assert_eq!(found.as_str(), subset.text);
                if !subset.text.is_empty() {
                    assert_eq!(found.as_str().as_ptr(), subset.text.as_ptr());
                }
                assert_eq!(
                    BytesString::from_bytes_slice(&view, subset.text).as_str(),
                    subset.text
                );
                kani::cover!(
                    subset.text.len() > 1 && subset.text.as_bytes()[0] >= 0x80,
                    "multi-byte char"
                );
            }
            None => {
                assert!(!subset.text.is_empty() && !subset.inside);
                kani::cover!(subset.same_buffer, "in the buffer but outside the view");
                kani::cover!(!subset.same_buffer, "foreign");
            }
        }
    }

    /// `from_bytes_slice` panics for any non-empty `subset` outside the bytes.
    #[kani::proof]
    #[kani::unwind(9)]
    #[kani::should_panic]
    fn bytes_string_from_bytes_slice_panics_outside() {
        let utf8 = any_utf8::<UTF8_BUFFER_CAPACITY>();
        let (_static_buffer, whole, view_range, view) = any_view_of(utf8.0, utf8.1);
        let foreign = any_utf8::<UTF8_BUFFER_CAPACITY>();
        let subset = any_subset(&whole, &view_range, &foreign);
        kani::assume(!subset.text.is_empty() && !subset.inside);
        kani::cover!(subset.same_buffer, "in the buffer but outside the view");
        kani::cover!(!subset.same_buffer, "foreign");
        let _ = BytesString::from_bytes_slice(&view, subset.text);
        unreachable_unless_panicked();
    }

    /// The other safe constructors keep any UTF-8 text: `from_static`, `from_string`, `from_cow`
    /// and the `From` impls without copying, `from_slice` by copying. `from_slice` accepts a part
    /// of the text exactly when it starts and ends on char boundaries. `copy_to_string` returns
    /// the text, and `default()` is empty.
    #[kani::proof]
    #[kani::unwind(9)]
    fn bytes_string_constructors_keep_utf8() {
        let utf8 = any_utf8::<UTF8_BUFFER_CAPACITY>();
        let text = text(&utf8);

        let (_static_buffer, static_bytes) = StaticBuffer::new(utf8.0);
        // SAFETY: the same bytes as `text`.
        let static_text = unsafe { std::str::from_utf8_unchecked(&static_bytes[..utf8.1]) };
        let from_static = match kani::any_where(|constructor: &u8| *constructor < 3) {
            0 => BytesString::from_static(static_text),
            1 => BytesString::from(static_text),
            _ => BytesString::from_cow(Cow::Borrowed(static_text)),
        };
        assert!(from_static.bytes.bytes.is_none());
        assert_eq!(from_static.as_str().as_ptr(), static_text.as_ptr());
        assert_eq!(from_static.as_str(), text);

        let string = String::from(text);
        let string_ptr = string.as_ptr();
        let from_string = match kani::any_where(|constructor: &u8| *constructor < 3) {
            0 => BytesString::from_string(string),
            1 => BytesString::from(string),
            _ => BytesString::from_cow(Cow::Owned(string)),
        };
        // SAFETY: these constructors own a `String`.
        assert!(unsafe { from_string.bytes.is_valid::<String>() });
        assert_eq!(from_string.as_str().as_ptr(), string_ptr);
        assert_eq!(from_string.as_str(), text);
        assert_eq!(from_string.copy_to_string(), text);

        let range = any_range(utf8.1);
        let part = &utf8.0[range.clone()];
        let part_is_text = part.is_empty() || text.get(range).is_some();
        match BytesString::from_slice(part) {
            Ok(copy) => {
                assert!(part_is_text);
                // SAFETY: `from_slice` owns a `Vec<u8>`.
                assert!(unsafe { copy.bytes.is_valid::<Vec<u8>>() });
                assert_eq!(copy.as_str().as_bytes(), part);
                assert!(part.is_empty() || copy.as_str().as_ptr() != part.as_ptr());
                kani::cover!(part.len() > 1 && part[0] >= 0x80, "multi-byte char");
            }
            Err(_) => {
                assert!(!part_is_text);
                kani::cover!(true, "part splits a char");
            }
        }

        assert!(BytesString::default().is_empty());
        kani::cover!(text.len() == UTF8_BUFFER_CAPACITY, "two 4-byte chars");
    }

    /// A string on any view of UTF-8 text that starts and ends on char boundaries.
    fn any_bytes_string() -> (StaticBuffer, BytesString) {
        let utf8 = any_utf8::<UTF8_BUFFER_CAPACITY>();
        let (static_buffer, _whole, view_range, view) = any_view_of(utf8.0, utf8.1);
        kani::assume(text(&utf8).get(view_range).is_some());
        // SAFETY: the view starts and ends on char boundaries of UTF-8 text.
        (static_buffer, unsafe {
            BytesString::from_bytes_unchecked(view)
        })
    }

    /// `==` and `hash` agree with `str`'s for any two strings, so that `BytesString` and `str`
    /// keys behave the same in maps (the `Borrow<str>` contract), whatever buffers the strings
    /// come from.
    #[kani::proof]
    // Above the 9 bytes of the hash input: up to 8 bytes and a 0xFF.
    #[kani::unwind(10)]
    fn bytes_string_eq_hash_agree_with_str() {
        let (_a_static_buffer, a) = any_bytes_string();
        let (_b_static_buffer, b) = any_bytes_string();
        assert_eq!(a == b, a.as_str() == b.as_str());
        assert_eq!(a == b.as_str(), a.as_str() == b.as_str());
        assert_eq!(
            HashRecorder::<RECORDER_CAPACITY>::hash_of(&a),
            HashRecorder::hash_of(a.as_str())
        );
        kani::cover!(
            a == b && !a.is_empty() && a.as_str().as_ptr() != b.as_str().as_ptr(),
            "equal, different buffers"
        );
        kani::cover!(
            a != b && a.as_str().len() == b.as_str().len(),
            "different, same length"
        );
    }
}
