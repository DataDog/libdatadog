// Copyright 2024-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0
#![cfg(feature = "std")]

use core::ptr::null_mut;

use anyhow::Context;

/// Represents an object that should only be referred to by its handle.
/// Do not access its member for any reason, only use the C API functions on this struct.
#[repr(C)]
pub struct Handle<T> {
    // This may be null, but if not it will point to a valid <T>.
    inner: *mut T,
}

impl<T> Handle<T> {
    pub fn empty() -> Self {
        Self { inner: null_mut() }
    }
}

pub trait ToInner<T> {
    /// # Safety
    /// The Handle must hold a valid `inner` which has been allocated and not freed.
    unsafe fn to_inner_mut(&mut self) -> anyhow::Result<&mut T>;
    /// # Safety
    /// The Handle must hold a valid `inner` [return OK(inner)], or null [returns Error].
    unsafe fn take(&mut self) -> anyhow::Result<Box<T>>;
    /// Takes the inner value if present without constructing an `anyhow::Error` when null.
    ///
    /// # Safety
    /// The Handle must hold a valid `inner` which has been allocated and not freed, or null.
    unsafe fn try_take(&mut self) -> Option<Box<T>>;
}

impl<T> ToInner<T> for *mut Handle<T> {
    unsafe fn to_inner_mut(&mut self) -> anyhow::Result<&mut T> {
        unsafe { self.as_mut().context("Null pointer")?.to_inner_mut() }
    }

    unsafe fn take(&mut self) -> anyhow::Result<Box<T>> {
        unsafe { self.as_mut().context("Null pointer")?.take() }
    }

    unsafe fn try_take(&mut self) -> Option<Box<T>> {
        unsafe { self.as_mut()?.try_take() }
    }
}

impl<T> ToInner<T> for Handle<T> {
    unsafe fn to_inner_mut(&mut self) -> anyhow::Result<&mut T> {
        unsafe {
            self.inner
                .as_mut()
                .context("inner pointer was null, indicates use after free")
        }
    }

    unsafe fn take(&mut self) -> anyhow::Result<Box<T>> {
        unsafe {
            self.try_take()
                .context("inner pointer was null, indicates use after free")
        }
    }

    unsafe fn try_take(&mut self) -> Option<Box<T>> {
        unsafe {
            // Leaving a null will help with double-free issues that can arise in C.
            // Of course, it's best to never get there in the first place!
            let raw = core::mem::replace(&mut self.inner, core::ptr::null_mut());
            if raw.is_null() {
                None
            } else {
                Some(Box::from_raw(raw))
            }
        }
    }
}

impl<T> From<T> for Handle<T> {
    fn from(value: T) -> Self {
        Self {
            inner: Box::into_raw(Box::new(value)),
        }
    }
}

impl<T> Drop for Handle<T> {
    fn drop(&mut self) {
        drop(unsafe { self.try_take() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn try_take_returns_value_once_then_none() {
        let mut handle = Handle::from(42u32);
        unsafe {
            assert_eq!(handle.try_take().map(|b| *b), Some(42));
            assert!(handle.try_take().is_none());
        }
    }

    #[test]
    fn try_take_on_null_handle_pointer_returns_none() {
        let mut ptr: *mut Handle<u32> = null_mut();
        unsafe {
            assert!(ptr.try_take().is_none());
        }
    }

    #[test]
    fn take_after_try_take_returns_error() {
        let mut handle = Handle::from(7u32);
        unsafe {
            assert_eq!(handle.try_take().map(|b| *b), Some(7));
            assert!(handle.take().is_err());
        }
    }
}
