// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Helpers every C function uses: fallible allocation and checked pointers.

use alloc::alloc::Layout;
use alloc::boxed::Box;
use core::mem::size_of;
use core::slice;

/// `Box::new` without the abort on allocation failure.
pub fn try_box<T>(value: T) -> Result<Box<T>, T> {
    let layout = Layout::new::<T>();
    if layout.size() == 0 {
        return Ok(Box::new(value));
    }
    // SAFETY: the layout has a nonzero size.
    let ptr = unsafe { alloc::alloc::alloc(layout) }.cast::<T>();
    if ptr.is_null() {
        return Err(value);
    }
    // SAFETY: `ptr` is a fresh allocation for one `T` made with `T`'s layout.
    unsafe {
        ptr.write(value);
        Ok(Box::from_raw(ptr))
    }
}

pub fn into_handle<T>(value: T) -> Option<*mut T> {
    try_box(value).ok().map(Box::into_raw)
}

/// A slice from C. `ptr` may be null only when `len` is 0.
pub unsafe fn slice_arg<'a, T>(ptr: *const T, len: usize) -> Option<&'a [T]> {
    if len == 0 {
        return Some(&[]);
    }
    if ptr.is_null() || !ptr.is_aligned() {
        return None;
    }
    // `isize::MAX` is positive, so the cast is exact.
    if len.checked_mul(size_of::<T>())? > isize::MAX as usize {
        return None;
    }
    // SAFETY: non-null, aligned, and the byte length fits an isize; the
    // caller promises the memory is valid for reads.
    Some(unsafe { slice::from_raw_parts(ptr, len) })
}

pub unsafe fn str_arg<'a>(ptr: *const u8, len: usize) -> Option<&'a str> {
    core::str::from_utf8(unsafe { slice_arg(ptr, len) }?).ok()
}

pub unsafe fn handle<'a, T>(ptr: *const T) -> Option<&'a T> {
    if ptr.is_null() || !ptr.is_aligned() {
        None
    } else {
        // SAFETY: non-null and aligned; the caller promises it is a live handle.
        Some(unsafe { &*ptr })
    }
}

pub unsafe fn handle_mut<'a, T>(ptr: *mut T) -> Option<&'a mut T> {
    if ptr.is_null() || !ptr.is_aligned() {
        None
    } else {
        // SAFETY: as `handle`, and the caller promises exclusive access.
        Some(unsafe { &mut *ptr })
    }
}

/// Writes `value` to an out-parameter; false if the pointer is unusable.
pub unsafe fn write_out<T>(out: *mut T, value: T) -> bool {
    if out.is_null() || !out.is_aligned() {
        return false;
    }
    // SAFETY: non-null and aligned; the caller promises it is writable.
    unsafe { out.write(value) };
    true
}

macro_rules! check {
    ($e:expr) => {
        match $e {
            Some(v) => v,
            None => return ddog_prof_Status::InvalidInput,
        }
    };
}

/// Writes the empty value to an out-parameter before anything else, so it
/// holds that value whenever the call fails; returns `InvalidInput` from the
/// caller if the pointer is unusable.
macro_rules! clear_out {
    ($out:expr, $empty:expr) => {
        // SAFETY: the caller's contract: the pointer is null or writable.
        if !unsafe { crate::args::write_out($out, $empty) } {
            return ddog_prof_Status::InvalidInput;
        }
    };
}
