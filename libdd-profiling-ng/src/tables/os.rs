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

#[cfg(test)]
mod tests;

pub use imp::{map_private, page_size, release, reserve};

/// Prepares a range without changing its contents. On Windows this commits
/// the pages; on Linux and Android it attempts to fault them in for writing;
/// on macOS it advises that they will be needed. If the Linux advice is
/// unavailable, or on other Unix systems, this is a no-op. Returns `true` if
/// preparation succeeds or is a no-op, and `false` if the OS reports failure.
/// A successful call does not pin pages or guarantee that later accesses will
/// not fault or fail under memory pressure. Failure may leave part of the range
/// prepared.
///
/// Calls may overlap each other and ordinary accesses, including through a
/// shared mapping in another process; no table lock is required. Preparing a
/// private mapping in one process does not prepare another process's mapping.
/// The caller must separately synchronize access to the range's contents.
///
/// # Safety
///
/// `page` is the OS page size. `start` and `len` are multiples of `page`, and
/// the entire range lies within a live writable reservation that cannot be
/// unmapped, decommitted or have its protection changed during this call.
pub unsafe fn soft_populate(start: core::ptr::NonNull<u8>, len: usize, page: usize) -> bool {
    debug_assert!(page.is_power_of_two());
    debug_assert!(start.as_ptr().addr().is_multiple_of(page));
    debug_assert!(len.is_multiple_of(page));
    // SAFETY: forwarded; an empty range needs no system call.
    len == 0 || unsafe { imp::soft_populate(start, len) }
}

#[cfg(unix)]
mod imp {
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
        #[cfg(all(not(miri), any(target_os = "linux", target_os = "android")))]
        let flags = share | libc::MAP_ANON | libc::MAP_NORESERVE;
        #[cfg(not(all(not(miri), any(target_os = "linux", target_os = "android"))))]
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

    #[cfg(all(not(miri), any(target_os = "linux", target_os = "android")))]
    pub unsafe fn soft_populate(start: NonNull<u8>, len: usize) -> bool {
        // SAFETY: the range is page-aligned and within a live reservation.
        let result =
            unsafe { libc::madvise(start.as_ptr().cast(), len, libc::MADV_POPULATE_WRITE) };
        if result == 0 {
            return true;
        }
        // EINVAL includes kernels before 5.14, which do not know the advice.
        // SAFETY: libc returns this thread's errno pointer.
        unsafe { *libc::__errno_location() == libc::EINVAL }
    }

    #[cfg(all(not(miri), target_os = "macos"))]
    pub unsafe fn soft_populate(start: NonNull<u8>, len: usize) -> bool {
        // SAFETY: the range is page-aligned and within a live reservation.
        unsafe { libc::madvise(start.as_ptr().cast(), len, libc::MADV_WILLNEED) == 0 }
    }

    #[cfg(any(
        miri,
        not(any(target_os = "linux", target_os = "android", target_os = "macos"))
    ))]
    pub const unsafe fn soft_populate(_: NonNull<u8>, _: usize) -> bool {
        true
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
    use core::ffi::c_void;
    use core::ptr::{self, NonNull};

    const MEM_COMMIT: u32 = 0x1000;
    const MEM_RESERVE: u32 = 0x2000;
    const MEM_RELEASE: u32 = 0x8000;
    const PAGE_READWRITE: u32 = 0x04;

    #[repr(C)]
    struct SystemInfo {
        architecture: u32,
        page_size: u32,
        minimum_address: *mut c_void,
        maximum_address: *mut c_void,
        processor_mask: usize,
        processors: u32,
        processor_type: u32,
        allocation_granularity: u32,
        processor_level: u16,
        processor_revision: u16,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetSystemInfo(info: *mut SystemInfo);
        fn VirtualAlloc(address: *mut c_void, size: usize, kind: u32, protect: u32) -> *mut c_void;
        fn VirtualFree(address: *mut c_void, size: usize, kind: u32) -> i32;
    }

    pub fn page_size() -> Option<usize> {
        let mut info = core::mem::MaybeUninit::<SystemInfo>::uninit();
        // SAFETY: GetSystemInfo fills in the whole structure.
        let info = unsafe {
            GetSystemInfo(info.as_mut_ptr());
            info.assume_init()
        };
        usize::try_from(info.page_size)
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

    pub unsafe fn soft_populate(start: NonNull<u8>, len: usize) -> bool {
        // SAFETY: the range is within the reservation; recommitting is allowed.
        !unsafe { VirtualAlloc(start.as_ptr().cast(), len, MEM_COMMIT, PAGE_READWRITE) }.is_null()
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
