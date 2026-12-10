// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Virtual memory for intern tables: one reservation per table.
//!
//! | | Unix | Windows |
//! |---|---|---|
//! | reserve | `mmap(MAP_SHARED \| MAP_ANON)`, plus `MAP_NORESERVE` on Linux | `VirtualAlloc(MEM_RESERVE)` |
//! | soft populate | `MADV_POPULATE_WRITE` on Linux, `MADV_WILLNEED` on macOS, otherwise no-op | `VirtualAlloc(MEM_COMMIT)` |
//! | release | `munmap` | `VirtualFree(MEM_RELEASE)` |
//!
//! A table meant for forked children gets a shared Unix mapping, so children
//! forked after creation see later inserts; any other table gets a private
//! one. Miri cannot model shared mappings, so it always gets a private one.
//!
//! Each table also has one small private, committed mapping for its
//! process-local state ([`map_private`]); a forked child gets a copy-on-write
//! copy of it.

#[cfg(target_os = "android")]
compile_error!("libdd-profiling-ng is not supported on Android");

#[cfg(test)]
mod tests;

use crate::error::Error;
pub use imp::{map_private, page_size, release, reserve};

/// Prepares a range for use without changing its contents. On success the
/// caller may mark the range prepared. This does not pin pages or guarantee
/// that later accesses will not fault or fail under memory pressure.
///
/// Windows requires commitment before access. Linux attempts to prefault
/// writable pages; macOS is advised that the pages will be needed.
/// Interrupted advice is retried. An empty range, unavailable Linux advice
/// and platforms without a preparation step all succeed without further work.
///
/// Calls may overlap each other and ordinary accesses, including through a
/// shared mapping in another process; no table lock is required. Preparing a
/// private mapping in one process does not prepare another process's mapping.
/// The caller must separately synchronize access to the range's contents.
///
/// # Errors
///
/// [`Error::OutOfMemory`] if the OS fails to prepare the range. Some pages
/// may be ready, but the caller must not advance the preparation mark. It
/// is safe to retry the entire range.
///
/// # Safety
///
/// `page` is the OS page size. `start` and `len` are multiples of `page`, and
/// the entire range lies within a live reservation for writable memory that
/// cannot be unmapped, decommitted or have its protection changed during this call.
pub unsafe fn soft_populate(
    start: core::ptr::NonNull<u8>,
    len: usize,
    page: usize,
) -> Result<(), Error> {
    debug_assert!(page.is_power_of_two());
    debug_assert!(start.as_ptr().addr().is_multiple_of(page));
    debug_assert!(len.is_multiple_of(page));
    if len == 0 {
        return Ok(());
    }
    // SAFETY: forwarded from the caller.
    unsafe { imp::soft_populate(start, len) }
}

#[cfg(unix)]
pub fn errno() -> libc::c_int {
    // SAFETY: libc returns a valid pointer to this thread's errno.
    unsafe {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let errno = *libc::__errno_location();
        #[cfg(target_vendor = "apple")]
        let errno = *libc::__error();
        errno
    }
}

#[cfg(unix)]
mod imp {
    use super::Error;
    use core::ptr::{self, NonNull};

    pub fn page_size() -> Option<usize> {
        // SAFETY: sysconf has no pointer arguments.
        let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        usize::try_from(size).ok().filter(|&size| size > 0)
    }

    pub fn reserve(len: usize, shared: bool) -> Option<NonNull<u8>> {
        let share = if shared && !cfg!(miri) {
            libc::MAP_SHARED
        } else {
            libc::MAP_PRIVATE
        };
        // Linux would otherwise charge the whole reservation against the
        // commit limit up front; most of it is address space never touched.
        #[cfg(all(not(miri), target_os = "linux"))]
        let flags = share | libc::MAP_ANON | libc::MAP_NORESERVE;
        #[cfg(not(all(not(miri), target_os = "linux")))]
        let flags = share | libc::MAP_ANON;
        // SAFETY: a new anonymous mapping replaces nothing; the fd is ignored.
        let start = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                flags,
                -1,
                0,
            )
        };
        if start == libc::MAP_FAILED {
            return None;
        }
        NonNull::new(start.cast())
    }

    pub fn map_private(len: usize) -> Option<NonNull<u8>> {
        // SAFETY: a new anonymous mapping replaces nothing; the fd is ignored.
        let start = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if start == libc::MAP_FAILED {
            return None;
        }
        NonNull::new(start.cast())
    }

    #[cfg(all(not(miri), any(target_os = "linux", target_os = "macos")))]
    pub(super) fn retry_madvise(
        mut attempt: impl FnMut() -> Result<(), libc::c_int>,
    ) -> Result<(), Error> {
        loop {
            match attempt() {
                Ok(()) => return Ok(()),
                // Both kinds of advice preserve contents, even after partial progress.
                Err(libc::EINTR) => {}
                // Linux kernels before 5.14 do not recognize MADV_POPULATE_WRITE.
                #[cfg(target_os = "linux")]
                Err(libc::EINVAL) => return Ok(()),
                Err(_) => return Err(Error::OutOfMemory),
            }
        }
    }

    #[cfg(all(not(miri), any(target_os = "linux", target_os = "macos")))]
    pub unsafe fn soft_populate(start: NonNull<u8>, len: usize) -> Result<(), Error> {
        #[cfg(target_os = "linux")]
        let advice = libc::MADV_POPULATE_WRITE;
        #[cfg(target_os = "macos")]
        let advice = libc::MADV_WILLNEED;
        retry_madvise(|| {
            // SAFETY: the range remains page-aligned and live across retries.
            if unsafe { libc::madvise(start.as_ptr().cast(), len, advice) } == 0 {
                return Ok(());
            }
            // SAFETY: libc returns this thread's errno pointer on each platform.
            unsafe {
                #[cfg(target_os = "linux")]
                let errno = *libc::__errno_location();
                #[cfg(target_os = "macos")]
                let errno = *libc::__error();
                Err(errno)
            }
        })
    }

    #[cfg(any(miri, not(any(target_os = "linux", target_os = "macos"))))]
    pub const unsafe fn soft_populate(_: NonNull<u8>, _: usize) -> Result<(), Error> {
        Ok(())
    }

    /// # Safety
    ///
    /// The reservation is no longer used.
    pub unsafe fn release(start: NonNull<u8>, len: usize) {
        // SAFETY: the caller hands over the whole reservation. Failure leaves
        // address space mapped, which nothing can repair.
        unsafe { libc::munmap(start.as_ptr().cast(), len) };
    }
}

#[cfg(windows)]
mod imp {
    use super::Error;
    use core::ptr::{self, NonNull};
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    };
    use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};

    pub fn page_size() -> Option<usize> {
        let mut info = core::mem::MaybeUninit::<SYSTEM_INFO>::uninit();
        // SAFETY: GetSystemInfo fills in the whole structure.
        let info = unsafe {
            GetSystemInfo(info.as_mut_ptr());
            info.assume_init()
        };
        usize::try_from(info.dwPageSize)
            .ok()
            .filter(|&size| size > 0)
    }

    pub fn reserve(len: usize, _shared: bool) -> Option<NonNull<u8>> {
        // Windows tables are never shared with other processes.
        // SAFETY: reserves a new range; nothing is replaced.
        let start = unsafe { VirtualAlloc(ptr::null_mut(), len, MEM_RESERVE, PAGE_READWRITE) };
        NonNull::new(start.cast())
    }

    pub fn map_private(len: usize) -> Option<NonNull<u8>> {
        // SAFETY: reserves and commits a new range; nothing is replaced.
        let start = unsafe {
            VirtualAlloc(
                ptr::null_mut(),
                len,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            )
        };
        NonNull::new(start.cast())
    }

    pub unsafe fn soft_populate(start: NonNull<u8>, len: usize) -> Result<(), Error> {
        // SAFETY: the range is within the reservation; recommitting is allowed.
        let committed =
            unsafe { VirtualAlloc(start.as_ptr().cast(), len, MEM_COMMIT, PAGE_READWRITE) };
        if committed.is_null() {
            Err(Error::OutOfMemory)
        } else {
            Ok(())
        }
    }

    /// # Safety
    ///
    /// The reservation is no longer used.
    pub unsafe fn release(start: NonNull<u8>, _: usize) {
        // SAFETY: the caller hands over the whole reservation; MEM_RELEASE
        // takes size zero.
        unsafe { VirtualFree(start.as_ptr().cast(), 0, MEM_RELEASE) };
    }
}
