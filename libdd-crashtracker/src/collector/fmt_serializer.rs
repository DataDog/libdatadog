// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Allocation-free JSON serializer targeting [`core::fmt::Write`].
//!
//! This module implements [`serde::Serializer`] on top of `core::fmt::Write`,
//! allowing JSON output to be streamed directly to a [`CrashWriter`] (or any
//! `core::fmt::Write` implementor) without heap allocation and without
//! depending on `std::io::Write`.
//!
//! The serializer produces compact (no whitespace) JSON identical to
//! `serde_json`'s compact format.

use core::fmt::{self, Write};
use serde::ser::{self, Serialize};

/// Error type for the fmt-based JSON serializer.
///
/// Wraps `core::fmt::Error` since that is the only error `core::fmt::Write`
/// can produce. Carries no additional context — in a signal handler there is
/// nothing useful to do with a detailed error anyway.
#[derive(Debug)]
pub(crate) struct FmtSerError(fmt::Error);

impl fmt::Display for FmtSerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON serialization write error")
    }
}

impl ser::Error for FmtSerError {
    fn custom<T: fmt::Display>(_msg: T) -> Self {
        FmtSerError(fmt::Error)
    }
}

impl core::error::Error for FmtSerError {}

impl From<fmt::Error> for FmtSerError {
    fn from(e: fmt::Error) -> Self {
        FmtSerError(e)
    }
}

/// Write a finite f64 to the writer, ensuring a decimal point is always present.
///
/// Rust's `Display` for `f64` omits the `.0` for whole numbers (e.g. `0` instead
/// of `0.0`), but JSON requires the decimal to distinguish floats from integers.
/// This matches serde_json's output format.
fn write_finite_float(w: &mut (impl Write + ?Sized), v: f64) -> Result<(), FmtSerError> {
    // Write the float directly, then append ".0" if the output looks like
    // an integer (no '.' or 'e'). We use a small wrapper to track whether
    // a decimal point was written, streaming directly to the output writer
    // to avoid needing a sized stack buffer.
    struct DecimalTracker<'a, W: Write + ?Sized> {
        inner: &'a mut W,
        has_dot_or_e: bool,
    }

    impl<W: Write + ?Sized> Write for DecimalTracker<'_, W> {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            if !self.has_dot_or_e {
                self.has_dot_or_e = s.contains('.') || s.contains('e') || s.contains('E');
            }
            self.inner.write_str(s)
        }
    }

    let mut tracker = DecimalTracker {
        inner: w,
        has_dot_or_e: false,
    };
    write!(tracker, "{v}")?;
    if !tracker.has_dot_or_e {
        tracker.inner.write_str(".0")?;
    }
    Ok(())
}

/// Write a JSON-escaped string (with surrounding quotes) to the writer.
fn write_json_string(w: &mut (impl Write + ?Sized), s: &str) -> fmt::Result {
    w.write_char('"')?;
    for ch in s.chars() {
        match ch {
            '"' => w.write_str("\\\"")?,
            '\\' => w.write_str("\\\\")?,
            '\x08' => w.write_str("\\b")?,
            '\x0C' => w.write_str("\\f")?,
            '\n' => w.write_str("\\n")?,
            '\r' => w.write_str("\\r")?,
            '\t' => w.write_str("\\t")?,
            c if c < '\x20' => write!(w, "\\u{:04x}", c as u32)?,
            c => w.write_char(c)?,
        }
    }
    w.write_char('"')
}

// ---------------------------------------------------------------------------
// Nesting stack (fixed-size, no allocation)
// ---------------------------------------------------------------------------

const MAX_NESTING: usize = 32;

/// Tracks comma state for nested compound types (arrays, maps, structs).
struct NestingStack {
    firsts: [bool; MAX_NESTING],
    depth: usize,
}

impl NestingStack {
    const fn new() -> Self {
        Self {
            firsts: [true; MAX_NESTING],
            depth: 0,
        }
    }

    fn push(&mut self) {
        if self.depth < MAX_NESTING {
            self.firsts[self.depth] = true;
            self.depth += 1;
        }
    }

    fn pop(&mut self) {
        if self.depth > 0 {
            self.depth -= 1;
        }
    }

    /// Returns true if a comma should be emitted before the next element.
    fn comma_needed(&mut self) -> bool {
        if self.depth == 0 {
            return false;
        }
        let idx = self.depth - 1;
        if self.firsts[idx] {
            self.firsts[idx] = false;
            false
        } else {
            true
        }
    }
}

// ---------------------------------------------------------------------------
// FmtJsonSerializer
// ---------------------------------------------------------------------------

/// A JSON serializer that writes to any `core::fmt::Write` implementor.
///
/// No heap allocation. Uses a fixed-size stack (32 levels deep) for nesting.
pub(crate) struct FmtJsonSerializer<'a, W: Write + ?Sized> {
    writer: &'a mut W,
    nesting: NestingStack,
}

impl<'a, W: Write + ?Sized> FmtJsonSerializer<'a, W> {
    pub fn new(writer: &'a mut W) -> Self {
        Self {
            writer,
            nesting: NestingStack::new(),
        }
    }

    fn write_comma_if_needed(&mut self) -> Result<(), FmtSerError> {
        if self.nesting.comma_needed() {
            self.writer.write_char(',')?;
        }
        Ok(())
    }
}

impl<W: Write + ?Sized> ser::Serializer for &mut FmtJsonSerializer<'_, W> {
    type Ok = ();
    type Error = FmtSerError;

    type SerializeSeq = Self;
    type SerializeTuple = Self;
    type SerializeTupleStruct = Self;
    type SerializeTupleVariant = Self;
    type SerializeMap = Self;
    type SerializeStruct = Self;
    type SerializeStructVariant = Self;

    fn serialize_bool(self, v: bool) -> Result<(), Self::Error> {
        self.writer
            .write_str(if v { "true" } else { "false" })
            .map_err(Into::into)
    }

    fn serialize_i8(self, v: i8) -> Result<(), Self::Error> {
        write!(self.writer, "{v}").map_err(Into::into)
    }
    fn serialize_i16(self, v: i16) -> Result<(), Self::Error> {
        write!(self.writer, "{v}").map_err(Into::into)
    }
    fn serialize_i32(self, v: i32) -> Result<(), Self::Error> {
        write!(self.writer, "{v}").map_err(Into::into)
    }
    fn serialize_i64(self, v: i64) -> Result<(), Self::Error> {
        write!(self.writer, "{v}").map_err(Into::into)
    }
    fn serialize_i128(self, v: i128) -> Result<(), Self::Error> {
        write!(self.writer, "{v}").map_err(Into::into)
    }
    fn serialize_u8(self, v: u8) -> Result<(), Self::Error> {
        write!(self.writer, "{v}").map_err(Into::into)
    }
    fn serialize_u16(self, v: u16) -> Result<(), Self::Error> {
        write!(self.writer, "{v}").map_err(Into::into)
    }
    fn serialize_u32(self, v: u32) -> Result<(), Self::Error> {
        write!(self.writer, "{v}").map_err(Into::into)
    }
    fn serialize_u64(self, v: u64) -> Result<(), Self::Error> {
        write!(self.writer, "{v}").map_err(Into::into)
    }
    fn serialize_u128(self, v: u128) -> Result<(), Self::Error> {
        write!(self.writer, "{v}").map_err(Into::into)
    }

    fn serialize_f32(self, v: f32) -> Result<(), Self::Error> {
        if v.is_finite() {
            write_finite_float(self.writer, v as f64)
        } else {
            self.serialize_none()
        }
    }
    fn serialize_f64(self, v: f64) -> Result<(), Self::Error> {
        if v.is_finite() {
            write_finite_float(self.writer, v)
        } else {
            self.serialize_none()
        }
    }

    fn serialize_char(self, v: char) -> Result<(), Self::Error> {
        let mut buf = [0u8; 4];
        let s = v.encode_utf8(&mut buf);
        write_json_string(self.writer, s).map_err(Into::into)
    }
    fn serialize_str(self, v: &str) -> Result<(), Self::Error> {
        write_json_string(self.writer, v).map_err(Into::into)
    }

    fn serialize_bytes(self, v: &[u8]) -> Result<(), Self::Error> {
        use ser::SerializeSeq;
        let mut seq = self.serialize_seq(Some(v.len()))?;
        for b in v {
            seq.serialize_element(b)?;
        }
        seq.end()
    }

    fn serialize_none(self) -> Result<(), Self::Error> {
        self.writer.write_str("null").map_err(Into::into)
    }
    fn serialize_some<T: ?Sized + Serialize>(self, value: &T) -> Result<(), Self::Error> {
        value.serialize(self)
    }
    fn serialize_unit(self) -> Result<(), Self::Error> {
        self.serialize_none()
    }
    fn serialize_unit_struct(self, _name: &'static str) -> Result<(), Self::Error> {
        self.serialize_none()
    }

    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
    ) -> Result<(), Self::Error> {
        self.serialize_str(variant)
    }

    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<(), Self::Error> {
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<(), Self::Error> {
        self.writer.write_char('{')?;
        write_json_string(self.writer, variant)?;
        self.writer.write_char(':')?;
        value.serialize(&mut *self)?;
        self.writer.write_char('}').map_err(Into::into)
    }

    fn serialize_seq(self, _len: Option<usize>) -> Result<Self::SerializeSeq, Self::Error> {
        self.writer.write_char('[')?;
        self.nesting.push();
        Ok(self)
    }
    fn serialize_tuple(self, len: usize) -> Result<Self::SerializeTuple, Self::Error> {
        self.serialize_seq(Some(len))
    }
    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleStruct, Self::Error> {
        self.serialize_seq(Some(len))
    }

    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleVariant, Self::Error> {
        self.writer.write_char('{')?;
        write_json_string(self.writer, variant)?;
        self.writer.write_str(":[")?;
        self.nesting.push();
        Ok(self)
    }

    fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, Self::Error> {
        self.writer.write_char('{')?;
        self.nesting.push();
        Ok(self)
    }
    fn serialize_struct(
        self,
        _name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeStruct, Self::Error> {
        self.serialize_map(Some(len))
    }

    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant, Self::Error> {
        self.writer.write_char('{')?;
        write_json_string(self.writer, variant)?;
        self.writer.write_str(":{")?;
        self.nesting.push();
        Ok(self)
    }
}

// ---------------------------------------------------------------------------
// Compound impls (SerializeSeq, SerializeMap, etc.)
// ---------------------------------------------------------------------------

impl<W: Write + ?Sized> ser::SerializeSeq for &mut FmtJsonSerializer<'_, W> {
    type Ok = ();
    type Error = FmtSerError;

    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Self::Error> {
        self.write_comma_if_needed()?;
        value.serialize(&mut **self)
    }

    fn end(self) -> Result<(), Self::Error> {
        self.nesting.pop();
        self.writer.write_char(']').map_err(Into::into)
    }
}

impl<W: Write + ?Sized> ser::SerializeTuple for &mut FmtJsonSerializer<'_, W> {
    type Ok = ();
    type Error = FmtSerError;

    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Self::Error> {
        ser::SerializeSeq::serialize_element(self, value)
    }
    fn end(self) -> Result<(), Self::Error> {
        ser::SerializeSeq::end(self)
    }
}

impl<W: Write + ?Sized> ser::SerializeTupleStruct for &mut FmtJsonSerializer<'_, W> {
    type Ok = ();
    type Error = FmtSerError;

    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Self::Error> {
        ser::SerializeSeq::serialize_element(self, value)
    }
    fn end(self) -> Result<(), Self::Error> {
        ser::SerializeSeq::end(self)
    }
}

impl<W: Write + ?Sized> ser::SerializeTupleVariant for &mut FmtJsonSerializer<'_, W> {
    type Ok = ();
    type Error = FmtSerError;

    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Self::Error> {
        ser::SerializeSeq::serialize_element(self, value)
    }
    fn end(self) -> Result<(), Self::Error> {
        self.nesting.pop();
        self.writer.write_str("]}").map_err(Into::into)
    }
}

impl<W: Write + ?Sized> ser::SerializeMap for &mut FmtJsonSerializer<'_, W> {
    type Ok = ();
    type Error = FmtSerError;

    fn serialize_key<T: ?Sized + Serialize>(&mut self, key: &T) -> Result<(), Self::Error> {
        self.write_comma_if_needed()?;
        key.serialize(&mut **self)
    }
    fn serialize_value<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Self::Error> {
        self.writer.write_char(':')?;
        value.serialize(&mut **self)
    }
    fn end(self) -> Result<(), Self::Error> {
        self.nesting.pop();
        self.writer.write_char('}').map_err(Into::into)
    }
}

impl<W: Write + ?Sized> ser::SerializeStruct for &mut FmtJsonSerializer<'_, W> {
    type Ok = ();
    type Error = FmtSerError;

    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), Self::Error> {
        ser::SerializeMap::serialize_key(self, key)?;
        ser::SerializeMap::serialize_value(self, value)
    }
    fn skip_field(&mut self, _key: &'static str) -> Result<(), Self::Error> {
        Ok(())
    }
    fn end(self) -> Result<(), Self::Error> {
        ser::SerializeMap::end(self)
    }
}

impl<W: Write + ?Sized> ser::SerializeStructVariant for &mut FmtJsonSerializer<'_, W> {
    type Ok = ();
    type Error = FmtSerError;

    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), Self::Error> {
        ser::SerializeMap::serialize_key(self, key)?;
        ser::SerializeMap::serialize_value(self, value)
    }
    fn skip_field(&mut self, _key: &'static str) -> Result<(), Self::Error> {
        Ok(())
    }
    fn end(self) -> Result<(), Self::Error> {
        self.nesting.pop();
        self.writer.write_str("}}").map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::String;
    use serde::Serialize;

    fn to_json(value: &impl Serialize) -> String {
        let mut buf = String::new();
        let mut ser = FmtJsonSerializer::new(&mut buf);
        value.serialize(&mut ser).unwrap();
        buf
    }

    // Primitives

    #[test]
    fn test_bool() {
        assert_eq!(to_json(&true), "true");
        assert_eq!(to_json(&false), "false");
    }

    #[test]
    fn test_integers() {
        assert_eq!(to_json(&0i32), "0");
        assert_eq!(to_json(&42u64), "42");
        assert_eq!(to_json(&-1i64), "-1");
        assert_eq!(to_json(&i64::MAX), "9223372036854775807");
    }

    #[test]
    fn test_float() {
        assert_eq!(to_json(&1.5f64), "1.5");
        assert_eq!(to_json(&f64::NAN), "null");
        assert_eq!(to_json(&f64::INFINITY), "null");
    }

    #[test]
    fn test_null_and_unit() {
        assert_eq!(to_json(&()), "null");
        let none: Option<i32> = None;
        assert_eq!(to_json(&none), "null");
    }

    #[test]
    fn test_some() {
        assert_eq!(to_json(&Some(42)), "42");
    }

    // Strings

    #[test]
    fn test_string_simple() {
        assert_eq!(to_json(&"hello"), "\"hello\"");
    }

    #[test]
    fn test_string_escaping() {
        assert_eq!(to_json(&"a\"b"), "\"a\\\"b\"");
        assert_eq!(to_json(&"a\\b"), "\"a\\\\b\"");
        assert_eq!(to_json(&"a\nb"), "\"a\\nb\"");
        assert_eq!(to_json(&"a\tb"), "\"a\\tb\"");
        assert_eq!(to_json(&"a\rb"), "\"a\\rb\"");
    }

    #[test]
    fn test_string_control_chars() {
        assert_eq!(to_json(&"\x00"), "\"\\u0000\"");
        assert_eq!(to_json(&"\x1f"), "\"\\u001f\"");
    }

    #[test]
    fn test_string_unicode() {
        assert_eq!(to_json(&"日本語"), "\"日本語\"");
        assert_eq!(to_json(&"🦀"), "\"🦀\"");
    }

    // Sequences

    #[test]
    fn test_empty_vec() {
        let v: alloc::vec::Vec<i32> = alloc::vec![];
        assert_eq!(to_json(&v), "[]");
    }

    #[test]
    fn test_vec() {
        assert_eq!(to_json(&alloc::vec![1, 2, 3]), "[1,2,3]");
    }

    #[test]
    fn test_nested_vec() {
        let v = alloc::vec![alloc::vec![1, 2], alloc::vec![3]];
        assert_eq!(to_json(&v), "[[1,2],[3]]");
    }

    // Maps / structs

    #[test]
    fn test_struct() {
        #[derive(Serialize)]
        struct Point {
            x: i32,
            y: i32,
        }
        let p = Point { x: 1, y: 2 };
        let json = to_json(&p);
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["x"], 1);
        assert_eq!(parsed["y"], 2);
    }

    #[test]
    fn test_nested_struct() {
        #[derive(Serialize)]
        struct Inner {
            val: i32,
        }
        #[derive(Serialize)]
        struct Outer {
            name: String,
            inner: Inner,
            tags: alloc::vec::Vec<String>,
        }
        let o = Outer {
            name: "test".into(),
            inner: Inner { val: 42 },
            tags: alloc::vec!["a".into(), "b".into()],
        };
        let json = to_json(&o);
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["name"], "test");
        assert_eq!(parsed["inner"]["val"], 42);
        assert_eq!(parsed["tags"][0], "a");
        assert_eq!(parsed["tags"][1], "b");
    }

    #[test]
    fn test_optional_fields() {
        #[derive(Serialize)]
        struct Config {
            name: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            value: Option<i32>,
        }
        let with = Config {
            name: "a".into(),
            value: Some(1),
        };
        let without = Config {
            name: "b".into(),
            value: None,
        };

        let j1: serde_json::Value = serde_json::from_str(&to_json(&with)).unwrap();
        assert_eq!(j1["value"], 1);

        let j2: serde_json::Value = serde_json::from_str(&to_json(&without)).unwrap();
        assert!(j2.get("value").is_none());
    }

    // Enums

    #[test]
    fn test_unit_variant() {
        #[derive(Serialize)]
        enum Color {
            Red,
            Blue,
        }
        assert_eq!(to_json(&Color::Red), "\"Red\"");
        assert_eq!(to_json(&Color::Blue), "\"Blue\"");
    }

    #[test]
    fn test_newtype_variant() {
        #[derive(Serialize)]
        enum Wrapper {
            Int(i32),
        }
        let json = to_json(&Wrapper::Int(42));
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["Int"], 42);
    }

    // Cross-validation with serde_json

    #[test]
    fn test_matches_serde_json_output() {
        #[derive(Serialize)]
        struct CrashInfo {
            pid: u32,
            tid: u32,
            signal: String,
            frames: alloc::vec::Vec<Frame>,
        }
        #[derive(Serialize)]
        struct Frame {
            ip: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            function: Option<String>,
        }

        let info = CrashInfo {
            pid: 1234,
            tid: 5678,
            signal: "SIGSEGV".into(),
            frames: alloc::vec![
                Frame {
                    ip: "0x7fff1234".into(),
                    function: Some("main".into()),
                },
                Frame {
                    ip: "0x7fff5678".into(),
                    function: None,
                },
            ],
        };

        let ours = to_json(&info);
        let theirs = serde_json::to_string(&info).unwrap();
        assert_eq!(ours, theirs);
    }

    #[test]
    fn test_deeply_nested() {
        let mut v: serde_json::Value = serde_json::json!(42);
        for _ in 0..20 {
            v = serde_json::json!([v]);
        }
        let ours = to_json(&v);
        let theirs = serde_json::to_string(&v).unwrap();
        assert_eq!(ours, theirs);
    }

    #[test]
    fn test_char() {
        assert_eq!(to_json(&'a'), "\"a\"");
        assert_eq!(to_json(&'"'), "\"\\\"\"");
        assert_eq!(to_json(&'🦀'), "\"🦀\"");
    }

    #[test]
    fn test_empty_string() {
        assert_eq!(to_json(&""), "\"\"");
    }

    #[test]
    fn test_empty_struct() {
        #[derive(Serialize)]
        struct Empty {}
        assert_eq!(to_json(&Empty {}), "{}");
    }

    // -----------------------------------------------------------------------
    // Cross-validation helper: assert ours == serde_json for any Serialize
    // -----------------------------------------------------------------------

    fn assert_matches_serde_json(value: &impl Serialize) {
        let ours = to_json(value);
        let theirs = serde_json::to_string(value).unwrap();
        assert_eq!(
            ours, theirs,
            "Output mismatch:\n  ours:   {ours}\n  theirs: {theirs}"
        );
    }

    // -----------------------------------------------------------------------
    // Real crashtracker types (the actual consumers of this serializer)
    // -----------------------------------------------------------------------

    #[test]
    fn test_error_kind_variants() {
        use crate::crash_info::ErrorKind;
        assert_matches_serde_json(&ErrorKind::UnixSignal);
        assert_matches_serde_json(&ErrorKind::UnhandledException);
        assert_matches_serde_json(&ErrorKind::Panic);
    }

    #[test]
    fn test_stack_frame_empty() {
        use crate::StackFrame;
        // Default StackFrame has all None/empty fields — skip_serializing_if
        // should omit them all
        let frame = StackFrame::new();
        assert_matches_serde_json(&frame);
    }

    #[test]
    fn test_stack_frame_with_fields() {
        use crate::StackFrame;
        let mut frame = StackFrame::new();
        frame.ip = Some("0x7fff12345678".into());
        frame.function = Some("_ZN4main4mainE".into());
        frame.file = Some("/src/main.rs".into());
        frame.line = Some(42);
        frame.column = Some(5);
        frame.module_base_address = Some("0x7fff00000000".into());
        frame.symbol_address = Some("0x7fff12345000".into());
        frame.sp = Some("0x7fffffffe000".into());
        frame.path = Some("/usr/lib/libfoo.so".into());
        frame.relative_address = Some("0x0000000012345678".into());
        frame.comments = alloc::vec!["inlined".into(), "optimized".into()];
        assert_matches_serde_json(&frame);
    }

    #[test]
    fn test_stack_frame_partial_fields() {
        use crate::StackFrame;
        // Only some fields set — tests skip_serializing_if on mixed Some/None
        let mut frame = StackFrame::new();
        frame.ip = Some("0x1234".into());
        frame.function = Some("main".into());
        // All other fields are None/empty
        assert_matches_serde_json(&frame);
    }

    #[test]
    fn test_stacktrace_empty() {
        use crate::StackTrace;
        let st = StackTrace::empty();
        assert_matches_serde_json(&st);
    }

    #[test]
    fn test_stacktrace_incomplete() {
        use crate::StackTrace;
        let st = StackTrace::new_incomplete();
        assert_matches_serde_json(&st);
        // incomplete should be true
        let parsed: serde_json::Value = serde_json::from_str(&to_json(&st)).unwrap();
        assert_eq!(parsed["incomplete"], true);
    }

    #[test]
    fn test_stacktrace_with_frames() {
        use crate::{StackFrame, StackTrace};
        let mut f1 = StackFrame::new();
        f1.ip = Some("0xdead".into());
        f1.function = Some("crash_here".into());

        let mut f2 = StackFrame::new();
        f2.ip = Some("0xbeef".into());
        f2.function = Some("main".into());
        f2.line = Some(10);

        let st = StackTrace::from_frames(alloc::vec![f1, f2], false);
        assert_matches_serde_json(&st);
    }

    #[test]
    fn test_thread_data() {
        use crate::crash_info::ThreadData;
        use crate::{StackFrame, StackTrace};

        let mut frame = StackFrame::new();
        frame.ip = Some("0x1234".into());
        frame.function = Some("worker_thread".into());

        let td = ThreadData {
            crashed: true,
            name: "main-thread".into(),
            stack: StackTrace::from_frames(alloc::vec![frame], false),
            state: Some("running".into()),
        };
        assert_matches_serde_json(&td);
    }

    #[test]
    fn test_thread_data_no_state() {
        use crate::StackTrace;
        use crate::crash_info::ThreadData;

        let td = ThreadData {
            crashed: false,
            name: "bg-worker".into(),
            stack: StackTrace::empty(),
            state: None,
        };
        assert_matches_serde_json(&td);
        // state should be omitted entirely (skip_serializing_if)
        let parsed: serde_json::Value = serde_json::from_str(&to_json(&td)).unwrap();
        assert!(parsed.get("state").is_none());
    }

    // -----------------------------------------------------------------------
    // Serde attribute coverage
    // -----------------------------------------------------------------------

    #[test]
    fn test_serde_rename() {
        #[derive(Serialize)]
        struct Renamed {
            #[serde(rename = "type")]
            kind: String,
        }
        let r = Renamed {
            kind: "crash".into(),
        };
        assert_matches_serde_json(&r);
        let parsed: serde_json::Value = serde_json::from_str(&to_json(&r)).unwrap();
        assert_eq!(parsed["type"], "crash");
    }

    #[test]
    fn test_serde_skip_serializing_if_vec_empty() {
        #[derive(Serialize)]
        struct WithVec {
            name: String,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            items: alloc::vec::Vec<String>,
        }
        let empty = WithVec {
            name: "a".into(),
            items: alloc::vec![],
        };
        let nonempty = WithVec {
            name: "b".into(),
            items: alloc::vec!["x".into()],
        };
        assert_matches_serde_json(&empty);
        assert_matches_serde_json(&nonempty);
        // empty vec should be omitted
        let parsed: serde_json::Value = serde_json::from_str(&to_json(&empty)).unwrap();
        assert!(parsed.get("items").is_none());
    }

    #[test]
    fn test_serde_flatten() {
        #[derive(Serialize)]
        struct Base {
            id: u32,
        }
        #[derive(Serialize)]
        struct Extended {
            #[serde(flatten)]
            base: Base,
            extra: String,
        }
        let e = Extended {
            base: Base { id: 1 },
            extra: "hello".into(),
        };
        assert_matches_serde_json(&e);
    }

    #[test]
    fn test_tuple_variant() {
        #[derive(Serialize)]
        enum Multi {
            Pair(i32, i32),
        }
        assert_matches_serde_json(&Multi::Pair(1, 2));
    }

    #[test]
    fn test_struct_variant() {
        #[derive(Serialize)]
        enum Shape {
            Circle { radius: f64 },
            Rect { w: f64, h: f64 },
        }
        assert_matches_serde_json(&Shape::Circle { radius: 1.5 });
        assert_matches_serde_json(&Shape::Rect { w: 3.0, h: 4.0 });
    }

    // -----------------------------------------------------------------------
    // Edge cases and stress tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_string_with_all_escape_types() {
        let s = "tab\there\nnewline\rcarriage\x00null\\backslash\"quote";
        assert_matches_serde_json(&s);
    }

    #[test]
    fn test_all_control_characters() {
        for c in 0u8..0x20 {
            let s = alloc::string::String::from(c as char);
            assert_matches_serde_json(&s);
        }
    }

    #[test]
    fn test_large_integers() {
        assert_matches_serde_json(&i8::MIN);
        assert_matches_serde_json(&i8::MAX);
        assert_matches_serde_json(&i16::MIN);
        assert_matches_serde_json(&i16::MAX);
        assert_matches_serde_json(&i32::MIN);
        assert_matches_serde_json(&i32::MAX);
        assert_matches_serde_json(&i64::MIN);
        assert_matches_serde_json(&i64::MAX);
        assert_matches_serde_json(&u8::MAX);
        assert_matches_serde_json(&u16::MAX);
        assert_matches_serde_json(&u32::MAX);
        assert_matches_serde_json(&u64::MAX);
    }

    #[test]
    fn test_float_common_values() {
        // Values that appear in crash data (timestamps, coordinates, etc.)
        // must exactly match serde_json
        assert_matches_serde_json(&0.0f64);
        assert_matches_serde_json(&-0.0f64);
        assert_matches_serde_json(&1.5f64);
        assert_matches_serde_json(&-1.5f64);
        assert_matches_serde_json(&0.1f64);
        assert_matches_serde_json(&42.0f64);
        assert_matches_serde_json(&1.23456f64);
        assert_matches_serde_json(&1.0f32);
        assert_matches_serde_json(&0.0f32);
    }

    #[test]
    fn test_float_non_finite() {
        // NaN and Infinity serialize as null (matches serde_json)
        assert_matches_serde_json(&f64::NAN);
        assert_matches_serde_json(&f64::INFINITY);
        assert_matches_serde_json(&f64::NEG_INFINITY);
        assert_matches_serde_json(&f32::NAN);
        assert_matches_serde_json(&f32::INFINITY);
    }

    #[test]
    fn test_float_always_has_decimal_point() {
        // Ensure whole-number floats get ".0" appended
        let json = to_json(&42.0f64);
        assert!(
            json.contains('.'),
            "float output must contain decimal point: {json}"
        );
        let json = to_json(&0.0f64);
        assert!(
            json.contains('.'),
            "float output must contain decimal point: {json}"
        );
    }

    #[test]
    fn test_map_with_string_keys() {
        use alloc::collections::BTreeMap;
        let mut m = BTreeMap::new();
        m.insert("key1".to_string(), 1);
        m.insert("key2".to_string(), 2);
        assert_matches_serde_json(&m);
    }

    #[test]
    fn test_map_with_special_key_chars() {
        use alloc::collections::BTreeMap;
        let mut m = BTreeMap::new();
        m.insert("key with spaces".to_string(), 1);
        m.insert("key\"with\"quotes".to_string(), 2);
        m.insert("key\nwith\nnewlines".to_string(), 3);
        assert_matches_serde_json(&m);
    }

    #[test]
    fn test_vec_of_mixed_optionals() {
        let v: alloc::vec::Vec<Option<i32>> = alloc::vec![Some(1), None, Some(3), None, Some(5)];
        assert_matches_serde_json(&v);
    }

    #[test]
    fn test_tuple() {
        assert_matches_serde_json(&(1, "two", 3.0, true));
    }

    #[test]
    fn test_newtype_struct() {
        #[derive(Serialize)]
        struct Wrapper(i32);
        assert_matches_serde_json(&Wrapper(42));
    }

    #[test]
    fn test_unit_struct() {
        #[derive(Serialize)]
        struct Marker;
        assert_matches_serde_json(&Marker);
    }

    #[test]
    fn test_bytes() {
        let v: alloc::vec::Vec<u8> = alloc::vec![0, 1, 255, 128];
        assert_matches_serde_json(&v);
    }

    #[test]
    fn test_many_fields_struct() {
        // Mirrors StackFrame's shape: many optional fields
        #[derive(Serialize)]
        struct BigStruct {
            always: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            a: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            b: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            c: Option<u32>,
            #[serde(skip_serializing_if = "Option::is_none")]
            d: Option<u32>,
            #[serde(skip_serializing_if = "Option::is_none")]
            e: Option<bool>,
            #[serde(skip_serializing_if = "Vec::is_empty")]
            tags: alloc::vec::Vec<String>,
        }

        // All set
        let full = BigStruct {
            always: "val".into(),
            a: Some("a".into()),
            b: Some("b".into()),
            c: Some(1),
            d: Some(2),
            e: Some(true),
            tags: alloc::vec!["t1".into(), "t2".into()],
        };
        assert_matches_serde_json(&full);

        // All empty
        let minimal = BigStruct {
            always: "val".into(),
            a: None,
            b: None,
            c: None,
            d: None,
            e: None,
            tags: alloc::vec![],
        };
        assert_matches_serde_json(&minimal);

        // Sparse
        let sparse = BigStruct {
            always: "val".into(),
            a: None,
            b: Some("only-b".into()),
            c: None,
            d: Some(99),
            e: None,
            tags: alloc::vec![],
        };
        assert_matches_serde_json(&sparse);
    }

    #[test]
    fn test_nesting_at_max_depth() {
        // Build nesting close to MAX_NESTING (32)
        let mut v: serde_json::Value = serde_json::json!(42);
        for _ in 0..30 {
            v = serde_json::json!([v]);
        }
        assert_matches_serde_json(&v);
    }

    #[test]
    fn test_mixed_nesting_array_and_object() {
        let v = serde_json::json!({
            "a": [1, {"b": [2, 3]}, [4, 5]],
            "c": {"d": {"e": [6]}}
        });
        assert_matches_serde_json(&v);
    }

    #[test]
    fn test_empty_containers() {
        let empty_vec: alloc::vec::Vec<i32> = alloc::vec![];
        let empty_map: alloc::collections::BTreeMap<String, i32> =
            alloc::collections::BTreeMap::new();
        assert_matches_serde_json(&empty_vec);
        assert_matches_serde_json(&empty_map);
        assert_matches_serde_json(&serde_json::json!({}));
        assert_matches_serde_json(&serde_json::json!([]));
    }

    #[test]
    fn test_long_string() {
        let long = "x".repeat(10000);
        assert_matches_serde_json(&long);
    }

    #[test]
    fn test_string_with_unicode_escapes() {
        // Characters that serde_json does NOT escape (non-ASCII printable)
        // but that could trip up a custom serializer
        assert_matches_serde_json(&"café");
        assert_matches_serde_json(&"naïve");
        assert_matches_serde_json(&"日本語テスト");
        assert_matches_serde_json(&"emoji: 🎉🔥💯");
    }

    #[test]
    fn test_bool_in_struct() {
        #[derive(Serialize)]
        struct Flags {
            crashed: bool,
            incomplete: bool,
        }
        assert_matches_serde_json(&Flags {
            crashed: true,
            incomplete: false,
        });
    }
}
