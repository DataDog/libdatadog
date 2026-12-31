// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use super::*;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicU32, Ordering};

#[cfg(all(not(miri), any(target_os = "linux", target_os = "macos")))]
#[test]
fn interrupted_advice_retries_until_success_or_another_error() {
    let invalid = if cfg!(target_os = "macos") {
        Err(Error::OutOfMemory)
    } else {
        Ok(())
    };
    for (last, expected) in [
        (Ok(()), Ok(())),
        (Err(libc::ENOMEM), Err(Error::OutOfMemory)),
        (Err(libc::EINVAL), invalid),
    ] {
        let mut results = [Err(libc::EINTR), Err(libc::EINTR), last].into_iter();
        assert_eq!(imp::retry_madvise(|| results.next().unwrap()), expected);
        assert_eq!(results.len(), 0);
    }
}

#[test]
fn repeated_and_concurrent_preparation_preserves_contents() {
    let page = page_size().unwrap();
    let base = reserve(page, false).unwrap();
    // SAFETY: the range is the whole live, page-aligned reservation.
    unsafe { soft_populate(base, page, page) }.unwrap();
    // SAFETY: the writable mapping is page-aligned and holds a new atomic.
    let value = unsafe {
        base.cast::<AtomicU32>().as_ptr().write(AtomicU32::new(123));
        &*base.cast::<AtomicU32>().as_ptr()
    };
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..16 {
                    // SAFETY: the whole reservation remains live until the threads join.
                    unsafe { soft_populate(NonNull::from(value).cast(), page, page) }.unwrap();
                    value.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
    });
    assert_eq!(value.load(Ordering::Relaxed), 123 + 4 * 16);
    // SAFETY: all accesses have stopped and this is the whole reservation.
    unsafe { release(base, page) };
}

#[test]
fn empty_range_succeeds() {
    let page = page_size().unwrap();
    let base = reserve(page, false).unwrap();
    // SAFETY: the empty range begins at the live, page-aligned reservation.
    unsafe { soft_populate(base, 0, page) }.unwrap();
    // SAFETY: no accesses remain and this is the whole reservation.
    unsafe { release(base, page) };
}

#[cfg(all(unix, not(miri)))]
#[test]
fn shared_mapping_can_be_prepared_concurrently_across_processes() {
    let page = page_size().unwrap();
    let base = reserve(page, true).unwrap();
    // SAFETY: the range is the whole live, page-aligned reservation.
    unsafe { soft_populate(base, page, page) }.unwrap();
    // SAFETY: the writable mapping is page-aligned and holds a new atomic.
    let value = unsafe {
        base.cast::<AtomicU32>().as_ptr().write(AtomicU32::new(1));
        &*base.cast::<AtomicU32>().as_ptr()
    };
    // SAFETY: the child uses only the inherited mapping and system calls,
    // then exits without running the parent's cleanup.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork failed");
    if pid == 0 {
        let mut ok = true;
        for _ in 0..64 {
            // SAFETY: the shared reservation remains live in this process.
            ok &= unsafe { soft_populate(base, page, page) }.is_ok();
            value.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: exit immediately without running the parent's cleanup.
        unsafe { libc::_exit(i32::from(!ok)) };
    }
    let mut ok = true;
    for _ in 0..64 {
        // SAFETY: the shared reservation remains live in this process.
        ok &= unsafe { soft_populate(base, page, page) }.is_ok();
        value.fetch_add(1, Ordering::Relaxed);
    }
    let mut status = 0;
    // SAFETY: waits for the child just forked.
    assert_eq!(unsafe { libc::waitpid(pid, &raw mut status, 0) }, pid);
    assert!(ok);
    assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);
    assert_eq!(value.load(Ordering::Relaxed), 129);
    // SAFETY: neither process uses the mapping anymore.
    unsafe { release(base, page) };
}
