// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The one error type of this crate's public API, shaped like
//! [`std::io::ErrorKind`](https://doc.rust-lang.org/std/io/enum.ErrorKind.html).
//!
//! It names what went wrong in terms a caller can act on, not which part of
//! the crate noticed. The same values cross the C API unchanged (see
//! `libdd-profiling-ffi-ng`), so each has a fixed number: 0 is left for "no
//! error".
//!
//! Building blocks below the public API, such as the hash table's layout
//! errors and the allocator's `AllocError`, keep their own small types.

use core::fmt;

/// What went wrong.
#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Error {
    /// An input the call cannot accept: a null or misaligned pointer, a bad
    /// length, invalid UTF-8, a slice or string longer than the call allows,
    /// or a value out of range.
    InvalidInput = 1,
    /// Allocating, committing, or preparing memory for use failed.
    OutOfMemory = 2,
    /// Something the call needs is in use right now, such as a lock held by
    /// another thread or process. Try again; nothing changed.
    Busy = 3,
    /// A container reached its maximum size.
    Full = 4,
    /// What the call asked for does not exist.
    NotFound = 5,
    /// The operation does not apply to this object, such as cloning a handle
    /// that has no reference count.
    Unsupported = 6,
    /// Data the call relies on is malformed or in an unknown state, such as
    /// shared memory that breaks an invariant.
    InvalidData = 7,
    /// The process lacks permission, such as to write the lock directory.
    PermissionDenied = 8,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidInput => "invalid input",
            Self::OutOfMemory => "out of memory",
            Self::Busy => "resource busy",
            Self::Full => "container full",
            Self::NotFound => "not found",
            Self::Unsupported => "unsupported",
            Self::InvalidData => "invalid data",
            Self::PermissionDenied => "permission denied",
        })
    }
}

impl core::error::Error for Error {}
