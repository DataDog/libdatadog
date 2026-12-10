// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The status every C function returns.

use libdd_profiling_ng::error::Error;

/// `Ok` is 0, and all other values are errors. More codes will be added, so
/// treat any nonzero value you do not know as an error.
///
/// Every value but `Ok` is a `libdd_profiling_ng::error::Error`, with the same
/// number. `NotFound` and `Unsupported` are also reported by this API itself,
/// such as for an index that does not exist or a handle that cannot be cloned.
#[repr(i32)]
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ddog_prof_Status {
    /// The call succeeded.
    Ok = 0,
    /// An input the call cannot accept: a null or misaligned pointer, a bad
    /// length, invalid UTF-8, a slice or string longer than the call allows,
    /// or a value out of range.
    InvalidInput = 1,
    /// An allocation or a commit of memory failed.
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

impl From<Error> for ddog_prof_Status {
    fn from(error: Error) -> Self {
        match error {
            Error::InvalidInput => Self::InvalidInput,
            Error::OutOfMemory => Self::OutOfMemory,
            Error::Busy => Self::Busy,
            Error::Full => Self::Full,
            Error::NotFound => Self::NotFound,
            Error::Unsupported => Self::Unsupported,
            Error::InvalidData => Self::InvalidData,
            Error::PermissionDenied => Self::PermissionDenied,
        }
    }
}

/// A short English description of `status`, NUL-terminated and static. A
/// status this library does not know gives "unknown status".
// allow(ffi-panic-boundary): a match over constants, with no fallible operation; the no-panic
// link check covers it.
#[unsafe(no_mangle)]
pub const extern "C" fn ddog_prof_Status_message(status: i32) -> *const core::ffi::c_char {
    let message: &'static core::ffi::CStr = match status {
        0 => c"ok",
        1 => c"invalid input",
        2 => c"out of memory",
        3 => c"resource busy",
        4 => c"container full",
        5 => c"not found",
        6 => c"unsupported",
        7 => c"invalid data",
        8 => c"permission denied",
        _ => c"unknown status",
    };
    message.as_ptr()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The status numbers are the error numbers, so C sees one set of values.
    #[cfg_attr(miri, ignore = "pure matching over constants; no unsafe in path")]
    #[test]
    fn statuses_have_the_numbers_of_the_errors() {
        for error in [
            Error::InvalidInput,
            Error::OutOfMemory,
            Error::Busy,
            Error::Full,
            Error::NotFound,
            Error::Unsupported,
            Error::InvalidData,
            Error::PermissionDenied,
        ] {
            assert_eq!(ddog_prof_Status::from(error) as i32, error as i32);
            // The message is the error's own description.
            // SAFETY: the message is a static NUL-terminated string.
            let message =
                unsafe { core::ffi::CStr::from_ptr(ddog_prof_Status_message(error as i32)) };
            assert_eq!(message.to_str(), Ok(alloc::format!("{error}").as_str()));
        }
        assert_eq!(ddog_prof_Status::Ok as i32, 0);
    }
}
