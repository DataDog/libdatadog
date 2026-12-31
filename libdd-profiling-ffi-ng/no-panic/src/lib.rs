// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! libdd-profiling-ffi-ng as a C library.
//!
//! The panic handler and the allocator are here because a `no_std` library
//! cannot supply them. With the `no-panic-check` feature the panic handler
//! calls a symbol that does not exist, so a build links only if no panic path
//! survives optimization.

#![no_std]

extern crate alloc;

use core::alloc::{GlobalAlloc, Layout};

// Keep every exported function in the final library.
pub use libdd_profiling_ffi_ng::*;

#[cfg(feature = "no-panic-check")]
unsafe extern "C" {
    fn __ddog_prof_panic_is_reachable() -> !;
}

#[cfg(feature = "no-panic-check")]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    // SAFETY: the symbol is never defined; a call that survives optimization
    // fails the link, which is the point.
    unsafe { __ddog_prof_panic_is_reachable() }
}

#[cfg(not(feature = "no-panic-check"))]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    // SAFETY: abort never returns.
    unsafe { libc::abort() }
}

/// The C library's allocator.
struct Malloc;

// SAFETY: malloc and posix_memalign return blocks of at least the requested
// size and alignment, or null; free releases them.
unsafe impl GlobalAlloc for Malloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.align() <= 16 {
            // SAFETY: any size is valid for malloc.
            unsafe { libc::malloc(layout.size()).cast() }
        } else {
            let mut p = core::ptr::null_mut();
            // SAFETY: the alignment is a power of two and a multiple of the
            // pointer size, as Layout guarantees for alignments above 16.
            let ok = unsafe { libc::posix_memalign(&mut p, layout.align(), layout.size()) };
            if ok == 0 {
                p.cast()
            } else {
                core::ptr::null_mut()
            }
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, _: Layout) {
        // SAFETY: `ptr` came from `alloc`.
        unsafe { libc::free(ptr.cast()) }
    }
}

#[global_allocator]
static ALLOC: Malloc = Malloc;

/// The canary: a panic path the optimizer cannot remove. The check must fail
/// to link with it.
// allow(ffi-panic-boundary): the panic is the point; this is check.sh's negative control, built
// only with the canary feature.
#[cfg(feature = "canary")]
#[unsafe(no_mangle)]
pub extern "C" fn ddog_prof_canary(k: usize) -> usize {
    libdd_profiling_ng::collections::regions::region_bytes(k).unwrap()
}
