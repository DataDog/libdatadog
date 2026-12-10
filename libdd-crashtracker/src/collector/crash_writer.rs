// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Abstraction for writing crash report protocol sections.
//!
//! The collector emits a text-based protocol (JSON + sentinel-delimited sections)
//! over a Unix socket to the receiver. This module provides a [`CrashWriter`]
//! trait that decouples the emitters from `std::io::Write`, allowing the same
//! code to target a raw file descriptor (production) or a `String` buffer
//! (tests) without depending on `std::io`.
//!
//! [`CrashWriter`] is a supertrait of [`core::fmt::Write`], so the standard
//! `write!` / `writeln!` macros work on any implementor.

/// Trait for writing crash report data.
///
/// Extends [`core::fmt::Write`] (for `write!`/`writeln!` support) with
/// byte-oriented writing and flushing.
pub(crate) trait CrashWriter: core::fmt::Write {
    /// Write raw bytes to the output.
    ///
    /// This is the byte-level counterpart of [`core::fmt::Write::write_str`].
    /// Used for emitting file contents (e.g. `/proc/self/maps`) and raw C
    /// strings from runtime callbacks.
    fn write_bytes(&mut self, buf: &[u8]) -> core::fmt::Result;

    /// Flush any buffered output.
    ///
    /// For raw fd writers this is a no-op (Unix socket writes are unbuffered at
    /// the Rust level). Provided for interface compatibility with code that
    /// previously called `std::io::Write::flush`.
    fn flush(&mut self) -> core::fmt::Result;
}

/// A writer that emits bytes directly to a file descriptor via `libc::write`.
///
/// This is the production writer used in the collector child process. It makes
/// no allocations and uses only async-signal-safe syscalls.
pub(crate) struct FdWriter {
    fd: i32,
}

impl FdWriter {
    pub(crate) fn new(fd: i32) -> Self {
        Self { fd }
    }

    /// Shut down the write half of the underlying socket.
    ///
    /// This gives the receiver EOF so it knows the collector is done writing.
    pub(crate) fn shutdown_write(&self) {
        // SAFETY: shutdown is async-signal-safe. The fd is valid for the
        // lifetime of the collector child.
        unsafe {
            libc::shutdown(self.fd, libc::SHUT_WR);
        }
    }
}

impl core::fmt::Write for FdWriter {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.write_bytes(s.as_bytes())
    }
}

impl CrashWriter for FdWriter {
    fn write_bytes(&mut self, buf: &[u8]) -> core::fmt::Result {
        let mut remaining = buf;
        while !remaining.is_empty() {
            // SAFETY: write(2) is async-signal-safe. `remaining` points to
            // valid memory for `remaining.len()` bytes.
            let n = unsafe {
                libc::write(
                    self.fd,
                    remaining.as_ptr().cast::<libc::c_void>(),
                    remaining.len(),
                )
            };
            if n <= 0 {
                return Err(core::fmt::Error);
            }
            remaining = &remaining[n as usize..];
        }
        Ok(())
    }

    fn flush(&mut self) -> core::fmt::Result {
        // Unix socket writes are unbuffered at the Rust level; nothing to flush.
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Allocation-free JSON serialization to CrashWriter
// ---------------------------------------------------------------------------

/// Serialize a value as JSON directly to a [`CrashWriter`] without heap
/// allocation and without depending on `std::io::Write`.
///
/// This is the single entry point that all emitters should use for JSON
/// serialization. It uses [`FmtJsonSerializer`], a custom `serde::Serializer`
/// that writes directly to `core::fmt::Write` — no `std::io`, no allocation.
///
/// The output is compact JSON (no whitespace), identical to
/// `serde_json::to_string` for all types used by the crash protocol.
pub(crate) fn write_json<W: CrashWriter + ?Sized>(
    w: &mut W,
    value: &impl serde::Serialize,
) -> Result<(), super::fmt_serializer::FmtSerError> {
    let mut ser = super::fmt_serializer::FmtJsonSerializer::new(w);
    serde::Serialize::serialize(value, &mut ser)
}

// ---------------------------------------------------------------------------
// Test support
// ---------------------------------------------------------------------------

/// Allow `String` to be used as a `CrashWriter` in tests.
///
/// `core::fmt::Write for String` is provided by the standard library, so
/// `write!`/`writeln!` already work. We just add `write_bytes` (via UTF-8
/// conversion, safe because all protocol output is text) and a no-op `flush`.
#[cfg(test)]
impl CrashWriter for alloc::string::String {
    fn write_bytes(&mut self, buf: &[u8]) -> core::fmt::Result {
        let s = core::str::from_utf8(buf).map_err(|_| core::fmt::Error)?;
        self.push_str(s);
        Ok(())
    }

    fn flush(&mut self) -> core::fmt::Result {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::fmt::Write;

    // -----------------------------------------------------------------------
    // FdWriter
    // -----------------------------------------------------------------------

    #[cfg_attr(miri, ignore = "libc::pipe/write/read not supported under miri")]
    #[test]
    fn fd_writer_write_str() {
        let (read_fd, write_fd) = pipe_pair();
        let mut w = FdWriter::new(write_fd);

        w.write_str("hello").unwrap();
        // Close write end so read gets EOF
        unsafe { libc::close(write_fd) };

        let got = read_all(read_fd);
        unsafe { libc::close(read_fd) };
        assert_eq!(got, "hello");
    }

    #[cfg_attr(miri, ignore = "libc::pipe/write/read not supported under miri")]
    #[test]
    fn fd_writer_write_bytes() {
        let (read_fd, write_fd) = pipe_pair();
        let mut w = FdWriter::new(write_fd);

        w.write_bytes(b"raw bytes").unwrap();
        unsafe { libc::close(write_fd) };

        let got = read_all(read_fd);
        unsafe { libc::close(read_fd) };
        assert_eq!(got, "raw bytes");
    }

    #[cfg_attr(miri, ignore = "libc::pipe/write/read not supported under miri")]
    #[test]
    fn fd_writer_write_fmt_macro() {
        let (read_fd, write_fd) = pipe_pair();
        let mut w = FdWriter::new(write_fd);

        write!(w, "num={}", 42).unwrap();
        writeln!(w, " done").unwrap();
        unsafe { libc::close(write_fd) };

        let got = read_all(read_fd);
        unsafe { libc::close(read_fd) };
        assert_eq!(got, "num=42 done\n");
    }

    #[cfg_attr(miri, ignore = "libc::pipe/write/read not supported under miri")]
    #[test]
    fn fd_writer_empty_write() {
        let (read_fd, write_fd) = pipe_pair();
        let mut w = FdWriter::new(write_fd);

        // Empty writes should succeed without writing anything
        w.write_str("").unwrap();
        w.write_bytes(b"").unwrap();
        w.write_str("ok").unwrap();
        unsafe { libc::close(write_fd) };

        let got = read_all(read_fd);
        unsafe { libc::close(read_fd) };
        assert_eq!(got, "ok");
    }

    #[cfg_attr(miri, ignore = "libc::pipe/write/read not supported under miri")]
    #[test]
    fn fd_writer_flush_is_noop() {
        let (read_fd, write_fd) = pipe_pair();
        let mut w = FdWriter::new(write_fd);

        w.write_str("before").unwrap();
        w.flush().unwrap(); // should not panic or error
        w.write_str("after").unwrap();
        unsafe { libc::close(write_fd) };

        let got = read_all(read_fd);
        unsafe { libc::close(read_fd) };
        assert_eq!(got, "beforeafter");
    }

    #[cfg_attr(miri, ignore = "libc::pipe/write/read not supported under miri")]
    #[test]
    fn fd_writer_bad_fd_returns_error() {
        let mut w = FdWriter::new(-1);
        assert!(w.write_str("fail").is_err());
        assert!(w.write_bytes(b"fail").is_err());
    }

    #[cfg_attr(miri, ignore = "libc syscalls not supported under miri")]
    #[test]
    fn fd_writer_shutdown_write() {
        // shutdown(SHUT_WR) only works on sockets, not pipes
        let (left, right) = socketpair();
        let w = FdWriter::new(left);

        w.shutdown_write();
        // After shutdown, the peer should get EOF
        let got = read_all(right);
        unsafe {
            libc::close(left);
            libc::close(right);
        }
        assert!(got.is_empty());
    }

    #[cfg_attr(miri, ignore = "libc::pipe/write/read not supported under miri")]
    #[test]
    fn fd_writer_large_write() {
        let (read_fd, write_fd) = pipe_pair();
        let mut w = FdWriter::new(write_fd);

        // Write more than a typical pipe buffer chunk to exercise the retry loop
        let data = "x".repeat(8192);
        w.write_str(&data).unwrap();
        unsafe { libc::close(write_fd) };

        let got = read_all(read_fd);
        unsafe { libc::close(read_fd) };
        assert_eq!(got.len(), 8192);
    }

    // -----------------------------------------------------------------------
    // write_json (allocation-free JSON serialization)
    // -----------------------------------------------------------------------

    #[test]
    fn write_json_simple_object() {
        let mut buf = alloc::string::String::new();
        let value = serde_json::json!({"key": "value", "num": 42});
        write_json(&mut buf, &value).unwrap();

        let parsed: serde_json::Value = serde_json::from_str(&buf).unwrap();
        assert_eq!(parsed["key"], "value");
        assert_eq!(parsed["num"], 42);
    }

    #[test]
    fn write_json_array() {
        let mut buf = alloc::string::String::new();
        let value = serde_json::json!([1, 2, 3]);
        write_json(&mut buf, &value).unwrap();
        assert_eq!(buf, "[1,2,3]");
    }

    #[test]
    fn write_json_string_escaping() {
        let mut buf = alloc::string::String::new();
        let value = serde_json::json!("hello \"world\"\nnewline");
        write_json(&mut buf, &value).unwrap();

        let parsed: alloc::string::String = serde_json::from_str(&buf).unwrap();
        assert_eq!(parsed, "hello \"world\"\nnewline");
    }

    #[test]
    fn write_json_null() {
        let mut buf = alloc::string::String::new();
        write_json(&mut buf, &serde_json::Value::Null).unwrap();
        assert_eq!(buf, "null");
    }

    #[test]
    fn write_json_nested() {
        let mut buf = alloc::string::String::new();
        let value = serde_json::json!({"a": {"b": [1, {"c": true}]}});
        write_json(&mut buf, &value).unwrap();

        let parsed: serde_json::Value = serde_json::from_str(&buf).unwrap();
        assert_eq!(parsed["a"]["b"][1]["c"], true);
    }

    #[cfg_attr(miri, ignore = "libc::pipe/write/read not supported under miri")]
    #[test]
    fn write_json_to_fd_writer() {
        // Verify write_json works with the production FdWriter, not just String
        let (read_fd, write_fd) = pipe_pair();
        let mut w = FdWriter::new(write_fd);

        let value = serde_json::json!({"pid": 1234});
        write_json(&mut w, &value).unwrap();
        unsafe { libc::close(write_fd) };

        let got = read_all(read_fd);
        unsafe { libc::close(read_fd) };

        let parsed: serde_json::Value = serde_json::from_str(&got).unwrap();
        assert_eq!(parsed["pid"], 1234);
    }

    // -----------------------------------------------------------------------
    // String CrashWriter impl
    // -----------------------------------------------------------------------

    #[test]
    fn string_crash_writer_write_str() {
        let mut s = alloc::string::String::new();
        s.write_str("hello").unwrap();
        assert_eq!(s, "hello");
    }

    #[test]
    fn string_crash_writer_write_bytes_valid_utf8() {
        let mut s = alloc::string::String::new();
        s.write_bytes(b"valid utf8").unwrap();
        assert_eq!(s, "valid utf8");
    }

    #[test]
    fn string_crash_writer_write_bytes_invalid_utf8() {
        let mut s = alloc::string::String::new();
        let result = s.write_bytes(&[0xFF, 0xFE]);
        assert!(result.is_err());
        assert!(s.is_empty()); // nothing should have been written
    }

    #[test]
    fn string_crash_writer_flush_is_noop() {
        let mut s = alloc::string::String::from("data");
        s.flush().unwrap();
        assert_eq!(s, "data");
    }

    #[test]
    fn string_crash_writer_write_fmt() {
        let mut s = alloc::string::String::new();
        write!(s, "x={}", 10).unwrap();
        writeln!(s, " y={}", 20).unwrap();
        assert_eq!(s, "x=10 y=20\n");
    }

    // -----------------------------------------------------------------------
    // Test helpers
    // -----------------------------------------------------------------------

    /// Create a Unix socketpair. Returns (fd_a, fd_b).
    fn socketpair() -> (i32, i32) {
        let mut fds = [0i32; 2];
        let ret =
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
        assert_eq!(ret, 0, "socketpair() failed");
        (fds[0], fds[1])
    }

    /// Create a pipe pair. Returns (read_fd, write_fd).
    fn pipe_pair() -> (i32, i32) {
        let mut fds = [0i32; 2];
        let ret = unsafe { libc::pipe(fds.as_mut_ptr()) };
        assert_eq!(ret, 0, "pipe() failed");
        (fds[0], fds[1])
    }

    /// Read all data from a file descriptor into a String.
    fn read_all(fd: i32) -> alloc::string::String {
        let mut result = alloc::vec::Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
            result.extend_from_slice(&buf[..n as usize]);
        }
        alloc::string::String::from_utf8(result).unwrap()
    }
}
