// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#![cfg_attr(not(test), deny(clippy::panic))]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::expect_used))]
#![cfg_attr(not(test), deny(clippy::unimplemented))]

//! This crate implements Protobuf encoders for [`profiles`] which write to a
//! [`Write`]. It has encoders for:
//!
//! - [Function]
//! - [Label]
//! - [Location] and [Line]
//! - [Mapping]
//! - [Sample]
//! - [ValueType]
//!
//! There is no encoder for a Profile message. It would require borrowing a
//! lot of data, which becomes unwieldy. It also isn't very compatible with
//! writing a streaming serializer to lower peak memory usage.
//!
//! Encoding often happens one byte at a time, so a buffered writer should
//! probably be used.
//!
//! Indices into the string table are represented by [StringOffset], which uses
//! a 32-bit number. ID fields are still 64-bit, so the user can control their
//! values, potentially using a 64-bit address for its value.
//!
//! The types are generally `#[repr(C)]` so they can be used in FFI one day.
//!
//! Here is a condensed reference for the parts of protobuf used by profiles:
//!
//! ```reference
//! message    := (tag value)*
//! tag        := (field << 3) bit-or wire_type;
//!                 encoded as uint32 varint
//! value      := varint      for wire_type == VARINT,
//!               len-prefix  for wire_type == LEN,
//! varint     := int64 | uint64
//! len-prefix := size (message | string | packed);
//!                 size encoded as int32 varint
//! string     := valid UTF-8 string;
//!                 max 2GB of bytes
//! packed     := varint*
//!                 consecutive values of the type specified in `.proto`
//! ```
//!
//! A [`Record`] represents a [`Tag`] and [`Value`] pair, where the
//! [`WireType`] comes from [`Value::WIRE_TYPE`].
//!
//! Protos must be smaller than 2 GiB when encoded. Many proto implementations
//! will refuse to encode or decode messages that exceed this limit.
//!
//! [`profiles`]: https://github.com/google/pprof/blob/main/proto/profile.proto

mod function;
mod label;
mod location;
mod mapping;
mod sample;
mod string;
mod value_type;
mod varint;

#[cfg(feature = "prost_impls")]
pub mod prost_impls;

pub use function::*;
pub use label::*;
pub use location::*;
pub use mapping::*;
pub use sample::*;
pub use string::*;
pub use value_type::*;

use std::fmt::{Debug, Formatter};
use std::io::{self, Write};

/// A record is responsible for encoding the field number, wire type and
/// payload. The wire type tells the parser how big the payload after it is.
/// For more details, refer to the [Condensed Reference Card].
///
/// The `P` is the payload, the `F` is the field number, and `O` is whether to
/// apply the zero-sized optimization or not. Most of the time, it shouldn't
/// matter if the optimization is applied. However, if something is part of
/// a repeated field, then applying the optimization would change the number
/// of elements in the array.
///
/// [Condensed Reference Card]: https://protobuf.dev/programming-guides/encoding/#cheat-sheet
#[derive(Copy, Clone, Default, Eq, PartialEq, Hash)]
#[repr(transparent)]
#[cfg_attr(feature = "bolero", derive(bolero::generator::TypeGenerator))]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub struct Record<P: Value, const F: u32, const O: bool> {
    /// The value of the record. This is pub because of a quirk in Rust's
    /// orphan rules which prevent implementing `From<Record<P,...> for P`.
    pub value: P,
}

/// Represents the wire type for the in-wire protobuf encoding. There are more
/// types than are represented here; these are just the ones used in profiles.
/// See [Message Structure] for more documentation.
///
/// [Message Structure]: https://protobuf.dev/programming-guides/encoding/#structure
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub enum WireType {
    Varint = 0,
    LengthDelimited = 2,
}

/// A value (or payload) is stored differently depending on the wire_type. In
/// profiles, there two types of payloads: varints and len-prefixed types.
///
/// # Safety
///
/// The [`Default`] implementation _must_ provide all zero values.
pub unsafe trait Value: Default + Eq {
    /// The wire type this value uses.
    const WIRE_TYPE: WireType;

    /// The number of bytes it takes to encode this value. Do not include the
    /// number of bytes it takes to encode the length-prefix as a varint. For
    /// example, using this snippet of the reference:
    ///
    /// ```reference
    /// len-prefix := size (message | string | packed);
    ///                size encoded as int32 varint
    /// ```
    ///
    /// Calculate the number of bytes for `(message | string | packed)` only.
    ///
    /// For a varint, returns between 1 and 10 bytes for the number of bytes
    /// used to encode the varint.
    ///
    /// Returns u64 rather than u31 to avoid a lot of overflow checking.
    fn proto_len(&self) -> u64;

    /// Encode the value to the in-wire protobuf format. For length-delimited
    /// types, do not include the length-prefix; see [`Value::proto_len`] for
    /// more details.
    ///
    /// Encoding often happens one byte at a time, so a buffered writer should
    /// probably be used.
    fn encode<W: Write>(&self, writer: &mut W) -> io::Result<()>;
}

/// Intended to be provided to a [`Record`] to mean that it _should_ optimize
/// for a value of zero. See also [`NO_OPT_ZERO`].
pub const OPT_ZERO: bool = true;

/// Intended to be provided to a [`Record`] to mean that it shouldn't optimize
/// for a value of zero. Should be used on fields that should not be zero, such
/// as `Mapping.id` and for Records which hold arrays, since that would cause
/// the length of the decoded array to change, which is unexpected. Things
/// like sample types shouldn't get optimized away, since they get used
/// element-wise and this would screw up the pairing.
pub const NO_OPT_ZERO: bool = false;

impl<P: Value, const F: u32, const O: bool> From<P> for Record<P, F, O> {
    fn from(value: P) -> Self {
        Record { value }
    }
}

/// # Safety
/// The Default implementation will return all zero-representations.
unsafe impl<P: Value, const F: u32, const O: bool> Value for Record<P, F, O> {
    const WIRE_TYPE: WireType = P::WIRE_TYPE;

    fn proto_len(&self) -> u64 {
        if O && self.value == P::default() {
            return 0;
        }
        let proto_len = self.value.proto_len();
        let len = if P::WIRE_TYPE == WireType::LengthDelimited {
            proto_len.proto_len()
        } else {
            0
        };
        let tag = Tag::new(F, P::WIRE_TYPE).proto_len();
        tag + len + proto_len
    }

    fn encode<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        if O && self.value == P::default() {
            return Ok(());
        }
        Tag::new(F, P::WIRE_TYPE).encode(writer)?;
        if P::WIRE_TYPE == WireType::LengthDelimited {
            varint::encode(self.value.proto_len(), writer)?;
        }
        self.value.encode(writer)
    }
}

impl<P: Debug + Value, const F: u32, const O: bool> Debug for Record<P, F, O> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Record")
            .field("value", &self.value)
            .field("number", &F)
            .field("optimize_for_zero", &O)
            .finish()
    }
}

/// The smallest possible protobuf field number.
const MIN_FIELD: u32 = 1;

/// The largest possible protobuf field number.
const MAX_FIELD: u32 = (1 << 29) - 1;

/// A tag is a combination of a wire_type, stored in the least significant
/// three bits, and the field number that is defined in the .proto file.
#[derive(Copy, Clone)]
pub struct Tag(u32);

impl Tag {
    #[cfg_attr(debug_assertions, track_caller)]
    #[inline]
    pub const fn new(field: u32, wire_type: WireType) -> Self {
        debug_assert!(field >= MIN_FIELD && field <= MAX_FIELD);
        Self((field << 3) | wire_type as u32)
    }

    #[inline]
    pub fn proto_len(self) -> u64 {
        varint::proto_len(self.0 as u64)
    }

    #[inline]
    pub fn encode<W: Write>(self, writer: &mut W) -> io::Result<()> {
        varint::encode(self.0 as u64, writer)
    }
}

/// # Safety
/// The Default implementation will return all zero-representations.
unsafe impl<T: Value> Value for &'_ [T] {
    const WIRE_TYPE: WireType = WireType::LengthDelimited;

    fn proto_len(&self) -> u64 {
        self.iter().map(Value::proto_len).sum()
    }

    fn encode<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        for value in self.iter() {
            value.encode(writer)?;
        }
        Ok(())
    }
}

#[cfg(kani)]
mod kani_proofs {
    //! Kani proofs for varints, tags, records and the scalar, string and slice `Value` impls
    //! (`varint.rs`, `string.rs` and this file), plus helpers shared with the message proofs in
    //! the other modules.
    //!
    //! Every proof that encodes a varint needs `#[kani::unwind(11)]`: `varint::encode` loops at
    //! most `MAX_VARINT_LEN` (10) times, plus one to check that the loop has exited.

    use super::*;

    /// Longest varint protobuf allows: 64 bits at 7 bits per byte. The `as` is lossless: the
    /// value is 10.
    const MAX_VARINT_LEN: usize = u64::BITS.div_ceil(7) as usize;

    /// Longest slice. A few elements cover the empty, single and multi-element cases.
    const MAX_SLICE_LEN: usize = 3;

    /// A writer that counts the bytes written to it. Any write may fail (writing nothing), each
    /// independently, like a writer with transient errors; `failed` records whether one did.
    /// Writing again after a failed write is a proof failure: with a transient error, the stream
    /// would silently lose the bytes of the failed write.
    ///
    /// The writers here override `write_all`, which is what the encoders call, because the default
    /// `write_all` loops over partial writes, and unwinding that loop around every byte of every
    /// varint made the proofs several times slower.
    #[derive(Default)]
    struct CountingWriter {
        count: u64,
        failed: bool,
    }

    impl Write for CountingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.write_all(buf)?;
            Ok(buf.len())
        }

        fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
            assert!(!self.failed, "encoder kept writing after a failed write");
            if kani::any() {
                self.failed = true;
                return Err(io::ErrorKind::Other.into());
            }
            // usize is at most 64 bits on the targets libdatadog supports.
            self.count += buf.len() as u64;
            Ok(())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A writer with room for `N` bytes, which fails when it is full.
    struct ArrayWriter<const N: usize> {
        bytes: [u8; N],
        len: usize,
    }

    impl<const N: usize> Default for ArrayWriter<N> {
        fn default() -> Self {
            Self {
                bytes: [0; N],
                len: 0,
            }
        }
    }

    /// A writer with room for exactly one varint.
    type VarintWriter = ArrayWriter<MAX_VARINT_LEN>;

    impl<const N: usize> ArrayWriter<N> {
        fn written(&self) -> &[u8] {
            &self.bytes[..self.len]
        }
    }

    impl<const N: usize> Write for ArrayWriter<N> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.write_all(buf)?;
            Ok(buf.len())
        }

        fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
            let end = self.len + buf.len();
            let Some(dst) = self.bytes.get_mut(self.len..end) else {
                return Err(io::ErrorKind::WriteZero.into());
            };
            dst.copy_from_slice(buf);
            self.len = end;
            Ok(())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Longest tag: field numbers have at most 29 bits, plus 3 for the wire type.
    const MAX_TAG_LEN: usize = 5;

    /// A writer that never fails and asserts that the first bytes written to it are `tag`.
    /// It stores nothing: writes into an array at a symbolic offset made the proofs several times
    /// slower.
    struct TagCheckingWriter<'a> {
        tag: &'a [u8],
        count: usize,
    }

    impl Write for TagCheckingWriter<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.write_all(buf)?;
            Ok(buf.len())
        }

        fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
            if let Some(tag) = self.tag.get(self.count..) {
                let len = tag.len().min(buf.len());
                assert_eq!(buf[..len], tag[..len], "wrong record tag");
            }
            self.count += buf.len();
            Ok(())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Reference varint decoder, written from the protobuf spec: 7 bits per byte, least
    /// significant group first, continuation bit set on every byte but the last. Returns `None`
    /// unless `bytes` is exactly one varint of at most `MAX_VARINT_LEN` bytes that fits in a
    /// `u64`.
    fn decode_varint(bytes: &[u8]) -> Option<u64> {
        let (last, init) = bytes.split_last()?;
        if bytes.len() > MAX_VARINT_LEN || last & 0x80 != 0 || init.iter().any(|b| b & 0x80 == 0) {
            return None;
        }
        let mut value: u128 = 0;
        for (i, byte) in bytes.iter().enumerate() {
            value |= u128::from(byte & 0x7F) << (7 * i);
        }
        u64::try_from(value).ok()
    }

    /// Longest symbolic string: one past the longest length (127) whose varint prefix fits in one
    /// byte, so the prefix takes one or two bytes.
    const MAX_STR_LEN: usize = 0x80;

    /// `MAX_STR_LEN` bytes of ASCII text, built at compile time.
    const TEXT: &str = match std::str::from_utf8(&[b'a'; MAX_STR_LEN]) {
        Ok(text) => text,
        Err(_) => panic!("ASCII is valid UTF-8"),
    };

    /// Any string of at most `MAX_STR_LEN` bytes. A `&str` reaches `Value` only through its
    /// length and its bytes, which are written verbatim, so only the length is symbolic. Symbolic
    /// bytes would add UTF-8 validation, which made the proof over 10 times slower.
    fn any_str() -> &'static str {
        let len = kani::any_where(|len: &usize| *len <= MAX_STR_LEN);
        &TEXT[..len]
    }

    /// `value.proto_len()` is exactly the number of bytes `value.encode` writes. Length prefixes
    /// come from `proto_len`, so a mismatch would corrupt the enclosing message. And `encode`
    /// reports a writer error exactly when a write failed, and stops at the first failed write:
    /// it never swallows an error, even if later writes would succeed.
    pub(crate) fn check_len_matches_encode<T: Value>(value: &T) {
        let mut writer = CountingWriter::default();
        let result = value.encode(&mut writer);
        assert_eq!(result.is_err(), writer.failed);
        if result.is_ok() {
            assert_eq!(value.proto_len(), writer.count);
        }
        // `count > 0` so that an empty encoding, which makes no write, doesn't satisfy it.
        kani::cover!(result.is_ok() && writer.count > 0, "every write succeeded");
        kani::cover!(result.is_err(), "writer failed");
    }

    /// A `NO_OPT_ZERO` record of a varint payload starts with its tag, `F << 3 | P::WIRE_TYPE`.
    /// The expected tag is built with `varint::encode`, which `varint_encode_roundtrips` proves.
    /// `OPT_ZERO` records share the code after the zero check, and checking them too made the
    /// proofs slower. Length-delimited payloads aren't checked: checking their length prefix the
    /// same way made the `&str` and slice proofs time out.
    fn check_record_tag<P: Value, const F: u32>(record: &Record<P, F, NO_OPT_ZERO>) {
        assert!(P::WIRE_TYPE == WireType::Varint);
        let mut expected = ArrayWriter::<MAX_TAG_LEN>::default();
        // `WireType` is `repr(u8)`, so the `as` gives its discriminant.
        let tag = (u64::from(F) << 3) | u64::from(P::WIRE_TYPE as u8);
        assert!(varint::encode(tag, &mut expected).is_ok());
        let mut writer = TagCheckingWriter {
            tag: expected.written(),
            count: 0,
        };
        assert!(record.encode(&mut writer).is_ok());
        assert!(writer.count >= expected.len, "record tag cut short");
    }

    /// Checks `value` as the payload of a record with and without the zero optimization: lengths
    /// match the encoding, the `NO_OPT_ZERO` record starts with the right tag (if `check_tag`),
    /// `OPT_ZERO` writes nothing exactly when the value is the default, and `NO_OPT_ZERO` always
    /// writes something (at least the tag), and writes as many bytes as `OPT_ZERO` when the
    /// value isn't the default.
    fn check_record<P: Value + Copy, const F: u32>(value: P, check_tag: bool) {
        let opt_zero = Record::<P, F, OPT_ZERO>::from(value);
        let no_opt_zero = Record::<P, F, NO_OPT_ZERO>::from(value);
        check_len_matches_encode(&opt_zero);
        check_len_matches_encode(&no_opt_zero);
        if check_tag {
            check_record_tag(&no_opt_zero);
        }

        let is_default = value == P::default();
        assert_eq!(opt_zero.proto_len() == 0, is_default);
        assert!(no_opt_zero.proto_len() > 0);
        if !is_default {
            assert_eq!(opt_zero.proto_len(), no_opt_zero.proto_len());
        }
        kani::cover!(is_default);
        kani::cover!(!is_default);
    }

    /// `value` itself, and its records with the smallest and largest field numbers (a 1-byte and
    /// a 5-byte tag).
    fn check_value_and_records<P: Value + Copy>(value: P, check_tag: bool) {
        check_len_matches_encode(&value);
        check_record::<P, MIN_FIELD>(value, check_tag);
        check_record::<P, MAX_FIELD>(value, check_tag);
    }

    /// For every `u64`, `varint::encode` writes `varint::proto_len` bytes, between 1 and
    /// `MAX_VARINT_LEN`, with no redundant trailing zero group, and they decode back to the value.
    #[kani::proof]
    #[kani::unwind(11)]
    fn varint_encode_roundtrips() {
        let value: u64 = kani::any();
        let mut writer = VarintWriter::default();
        assert!(varint::encode(value, &mut writer).is_ok());
        let bytes = writer.written();

        assert_eq!(usize::try_from(varint::proto_len(value)), Ok(bytes.len()));
        assert!((1..=MAX_VARINT_LEN).contains(&bytes.len()));
        assert!(bytes.len() == 1 || bytes.last() != Some(&0));
        assert_eq!(decode_varint(bytes), Some(value));
        kani::cover!(bytes.len() == 1);
        kani::cover!(bytes.len() == 2);
        kani::cover!(bytes.len() == MAX_VARINT_LEN);
    }

    /// For every valid field number and wire type, a tag writes `Tag::proto_len` bytes, which
    /// decode to the field number in the high bits and the wire type in the low three bits.
    #[kani::proof]
    #[kani::unwind(11)]
    fn tag_encodes_field_and_wire_type() {
        let field = kani::any_where(|field: &u32| (MIN_FIELD..=MAX_FIELD).contains(field));
        let wire_type: WireType = kani::any();
        let tag = Tag::new(field, wire_type);
        let mut writer = VarintWriter::default();
        assert!(tag.encode(&mut writer).is_ok());

        assert_eq!(usize::try_from(tag.proto_len()), Ok(writer.written().len()));
        let decoded = decode_varint(writer.written());
        assert_eq!(decoded.map(|tag| tag >> 3), Some(u64::from(field)));
        // `WireType` is `repr(u8)`, so the `as` gives its discriminant.
        assert_eq!(
            decoded.map(|tag| tag & 0b111),
            Some(u64::from(wire_type as u8))
        );
        kani::cover!(field == MIN_FIELD);
        kani::cover!(field == MAX_FIELD);
        kani::cover!(wire_type == WireType::Varint);
        kani::cover!(wire_type == WireType::LengthDelimited);
    }

    /// `i64` is protobuf `int64`: for every value, the bytes written are the varint of its two's
    /// complement, sign-extended to 64 bits.
    #[kani::proof]
    #[kani::unwind(11)]
    fn i64_encodes_as_twos_complement() {
        let value: i64 = kani::any();
        let mut writer = VarintWriter::default();
        assert!(value.encode(&mut writer).is_ok());
        // The `as` reinterprets the bits as two's complement, which is the property.
        assert_eq!(decode_varint(writer.written()), Some(value as u64));
        kani::cover!(value < 0);
    }

    /// For every `StringOffset`, the bytes written are the varint of its `u32` offset.
    #[kani::proof]
    #[kani::unwind(11)]
    fn string_offset_encodes_as_u32() {
        let offset: StringOffset = kani::any();
        let mut writer = VarintWriter::default();
        assert!(offset.encode(&mut writer).is_ok());
        assert_eq!(decode_varint(writer.written()), Some(u64::from(offset)));
    }

    /// `u64` and its records, with the smallest and largest field numbers.
    #[kani::proof]
    #[kani::unwind(11)]
    fn record_u64_len_matches_encode() {
        check_value_and_records::<u64>(kani::any(), true);
    }

    /// `i64` and its records, with the smallest and largest field numbers. Negative values, and
    /// only those, take the full `MAX_VARINT_LEN` bytes.
    #[kani::proof]
    #[kani::unwind(11)]
    fn record_i64_len_matches_encode() {
        let value: i64 = kani::any();
        check_value_and_records(value, true);
        assert_eq!(
            value < 0,
            usize::try_from(value.proto_len()) == Ok(MAX_VARINT_LEN)
        );
        kani::cover!(value < 0);
    }

    /// `StringOffset` and its records, with the smallest and largest field numbers.
    #[kani::proof]
    #[kani::unwind(11)]
    fn record_string_offset_len_matches_encode() {
        check_value_and_records::<StringOffset>(kani::any(), true);
    }

    /// `&str` and its length-prefixed records, for any string up to `MAX_STR_LEN` bytes, with the
    /// smallest and largest field numbers (a 1-byte and a 5-byte tag before the length prefix).
    /// Without the tag check, which only takes varint payloads.
    #[kani::proof]
    #[kani::unwind(11)]
    fn record_str_len_matches_encode() {
        let value = any_str();
        check_value_and_records(value, false);
        kani::cover!(value.len() == MAX_STR_LEN);
    }

    /// `&[T]` (packed) and its length-prefixed records with field number `F`, for symbolic slices
    /// of every length up to `MAX_SLICE_LEN`. Each length is concrete: slicing to a symbolic
    /// length unrolls every slice loop to the unwind bound, which was several times slower.
    /// Without the tag check, which only takes varint payloads.
    fn check_slice_records<T: Value + kani::Arbitrary, const F: u32>() {
        let array: [T; MAX_SLICE_LEN] = kani::any();
        for len in 0..=MAX_SLICE_LEN {
            let slice = &array[..len];
            check_len_matches_encode(&slice);
            check_record::<&[T], F>(slice, false);
        }
    }

    /// `check_slice_records` for `&[u64]` with the smallest field number (a 1-byte tag).
    #[kani::proof]
    #[kani::unwind(11)]
    fn record_u64_slice_min_field_len_matches_encode() {
        check_slice_records::<u64, MIN_FIELD>();
    }

    /// `check_slice_records` for `&[u64]` with the largest field number (a 5-byte tag before the
    /// length prefix). A separate proof from the one above so the two can run in parallel.
    #[kani::proof]
    #[kani::unwind(11)]
    fn record_u64_slice_max_field_len_matches_encode() {
        check_slice_records::<u64, MAX_FIELD>();
    }

    /// `check_slice_records` for `&[i64]` (`Sample::values`), with the smallest field number only:
    /// the tag doesn't depend on the element type, and the proofs above cover both tag sizes.
    #[kani::proof]
    #[kani::unwind(11)]
    fn record_i64_slice_min_field_len_matches_encode() {
        check_slice_records::<i64, MIN_FIELD>();
    }

    /// Returns whether `T::default()` equals the all-zero bit pattern.
    ///
    /// # Safety
    ///
    /// All zero bits must be a valid `T`, so `T` must not hold references.
    unsafe fn default_is_zeroed<T: Value>() -> bool {
        // SAFETY: the caller guarantees that all zero bits are a valid `T`.
        T::default() == unsafe { std::mem::zeroed() }
    }

    /// The `Value` safety contract: `Default` gives all zero values. Types whose all-zero bit
    /// pattern is valid must default to exactly it; types holding references default to empty.
    #[kani::proof]
    fn default_is_zero() {
        // SAFETY: these types hold only integers, so all zero bits are valid.
        unsafe {
            assert!(default_is_zeroed::<u64>());
            assert!(default_is_zeroed::<i64>());
            assert!(default_is_zeroed::<StringOffset>());
            assert!(default_is_zeroed::<Record<u64, MIN_FIELD, OPT_ZERO>>());
            assert!(default_is_zeroed::<Function>());
            assert!(default_is_zeroed::<Label>());
            assert!(default_is_zeroed::<Line>());
            assert!(default_is_zeroed::<Location>());
            assert!(default_is_zeroed::<Mapping>());
            assert!(default_is_zeroed::<ValueType>());
        }
        assert!(<&str>::default().is_empty());
        assert!(<&[u64]>::default().is_empty());
        let sample = Sample::default();
        assert!(sample.location_ids.value.is_empty());
        assert!(sample.values.value.is_empty());
        assert!(sample.labels.is_empty());
    }
}
