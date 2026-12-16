// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The writer lock between processes: an `fcntl` record lock on a private,
//! unlinked file.
//!
//! The kernel releases a process's record locks when it exits, however it
//! exits. That is what lets the next writer notice an interrupted insert (the
//! header's dirty marker) and recover, where an atomic in shared memory would
//! stay held forever.
//!
//! Record locks belong to processes, not threads or descriptors, so threads
//! of one process do not exclude each other: the table's thread lock does
//! that. Closing *any* descriptor for the file drops the process's locks, so
//! the descriptor is never duplicated or handed out.
//!
//! Windows tables are not shared between processes, and Miri cannot model
//! record locks, so both get a lock that always succeeds.

#[cfg(all(unix, not(miri)))]
pub use native::ProcessLock;
#[cfg(any(windows, miri))]
pub use stub::ProcessLock;

/// Why the process lock could not be taken.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(
    any(windows, miri),
    allow(dead_code, reason = "the stand-in lock never fails")
)]
pub enum LockError {
    /// Another process holds it.
    Busy,
    /// The lock file failed in a way retrying will not fix.
    Failed,
}

#[cfg(all(unix, not(miri)))]
mod native {
    use super::LockError;
    use crate::tables::Error;
    use crate::tables::os::errno;
    use core::ffi::CStr;
    use core::sync::atomic::{AtomicU64, Ordering};

    /// Makes lock file names unique within a process. A plain atomic, so no
    /// destructor runs at exit.
    static NEXT_FILE: AtomicU64 = AtomicU64::new(0);

    /// The longest lock path, including the terminating NUL.
    const PATH_BYTES: usize = 1024;
    const FILENAME_PREFIX: &[u8] = b"ddprof-intern-";

    pub struct ProcessLock {
        /// The lock file's descriptor, or -1 for a table that is not shared
        /// with other processes and has nothing to lock.
        fd: libc::c_int,
    }

    impl ProcessLock {
        /// A lock for a table no other process uses: it always succeeds.
        pub const fn none() -> Self {
            Self { fd: -1 }
        }

        /// Creates and unlinks `<dir>/ddprof-intern-<pid>-<serial>`, keeping
        /// only its descriptor.
        pub fn new(dir: &CStr) -> Result<Self, Error> {
            // SAFETY: getpid has no arguments and cannot fail.
            let pid = u64::from(unsafe { libc::getpid() }.cast_unsigned());
            let (mut path, serial_at) = lock_path(dir, pid)?;

            // O_EXCL makes the name unique (and refuses an existing symlink).
            // Retry collisions and signal interruptions with a fresh serial.
            for _ in 0..32 {
                let serial = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
                put(&mut path, serial_at, &hex::<16>(serial));
                // SAFETY: `lock_path` leaves a NUL byte after the serial.
                // The mode lets only the owner in.
                let fd = unsafe {
                    libc::open(
                        path.as_ptr().cast(),
                        libc::O_CREAT | libc::O_EXCL | libc::O_RDWR | libc::O_CLOEXEC,
                        libc::c_uint::from(0o600_u16),
                    )
                };
                if fd >= 0 {
                    let lock = Self { fd };
                    // SAFETY: as above. The descriptor keeps the file alive.
                    if unsafe { libc::unlink(path.as_ptr().cast()) } != 0 {
                        return Err(Error::InvalidData);
                    }
                    return Ok(lock);
                }
                match errno() {
                    libc::EEXIST | libc::EINTR => {}
                    // The directory cannot be written, or is on a read-only
                    // filesystem, which says the same thing to this caller.
                    libc::EACCES | libc::EPERM | libc::EROFS => {
                        return Err(Error::PermissionDenied);
                    }
                    libc::ENOENT => return Err(Error::NotFound),
                    // Out of space, quota, or file descriptors.
                    libc::ENOSPC | libc::EDQUOT | libc::EMFILE | libc::ENFILE => {
                        return Err(Error::Full);
                    }
                    libc::ENOMEM => return Err(Error::OutOfMemory),
                    // A path that is not a directory, loops, or is otherwise
                    // unusable.
                    _ => return Err(Error::InvalidInput),
                }
            }
            // Collisions or interruptions exhausted the retry budget.
            Err(Error::Busy)
        }

        pub fn try_acquire(&self) -> Result<(), LockError> {
            if self.fd < 0 {
                return Ok(());
            }
            match self.set(libc::F_WRLCK) {
                Ok(()) => Ok(()),
                Err(libc::EACCES | libc::EAGAIN | libc::EINTR) => Err(LockError::Busy),
                Err(_) => Err(LockError::Failed),
            }
        }

        pub fn release(&self) -> Result<(), LockError> {
            if self.fd < 0 {
                return Ok(());
            }
            // Retry signal interruptions before treating the lock state as unknown.
            for _ in 0..8 {
                match self.set(libc::F_UNLCK) {
                    Ok(()) => return Ok(()),
                    Err(libc::EINTR) => {}
                    Err(_) => return Err(LockError::Failed),
                }
            }
            Err(LockError::Failed)
        }

        /// Sets the lock on byte 0. `kind`'s type differs between platforms
        /// (`c_short` on macOS, `c_int` on Linux), as does `flock`'s field.
        fn set(&self, kind: impl TryInto<libc::c_short>) -> Result<(), libc::c_int> {
            // SAFETY: `flock` is plain integers, for which zero is valid.
            let mut range: libc::flock = unsafe { core::mem::zeroed() };
            let (Ok(kind), Ok(whence)) = (kind.try_into(), libc::c_short::try_from(libc::SEEK_SET))
            else {
                return Err(libc::EINVAL);
            };
            range.l_type = kind;
            range.l_whence = whence;
            range.l_len = 1;
            // SAFETY: the descriptor is open and `range` is initialized.
            // F_SETLK never waits. F_OFD_SETLK would be wrong: a child
            // inheriting the descriptor would share the parent's lock.
            if unsafe { libc::fcntl(self.fd, libc::F_SETLK, &raw const range) } == 0 {
                Ok(())
            } else {
                Err(errno())
            }
        }
    }

    impl Drop for ProcessLock {
        fn drop(&mut self) {
            if self.fd >= 0 {
                // SAFETY: this lock owns the descriptor in this process.
                unsafe { libc::close(self.fd) };
            }
        }
    }

    /// Builds a lock path with space for the serial and trailing NUL. Returns
    /// the path buffer and the offset where the serial must be written.
    fn lock_path(dir: &CStr, pid: u64) -> Result<([u8; PATH_BYTES], usize), Error> {
        let dir = dir.to_bytes();
        if dir.is_empty() {
            return Err(Error::InvalidInput);
        }
        let separator: &[u8] = if dir.ends_with(b"/") { b"" } else { b"/" };
        let filename_at = dir.len().saturating_add(separator.len());
        let pid_at = filename_at.saturating_add(FILENAME_PREFIX.len());
        let serial_at = pid_at.saturating_add(8 + 1);
        let end = serial_at.saturating_add(16);
        if end >= PATH_BYTES {
            return Err(Error::InvalidInput);
        }
        let mut path = [0_u8; PATH_BYTES];
        put(&mut path, 0, dir);
        put(&mut path, dir.len(), separator);
        put(&mut path, filename_at, FILENAME_PREFIX);
        put(&mut path, pid_at, &hex::<8>(pid));
        put(&mut path, pid_at + 8, b"-");
        Ok((path, serial_at))
    }

    #[cfg(test)]
    #[test]
    fn lock_path_preserves_directory_separators() {
        for (dir, expected) in [
            (c"/", c"/ddprof-intern-00000001-0000000000000002"),
            (c"tmp", c"tmp/ddprof-intern-00000001-0000000000000002"),
            (c"/tmp/", c"/tmp/ddprof-intern-00000001-0000000000000002"),
            (c"/tmp//", c"/tmp//ddprof-intern-00000001-0000000000000002"),
        ] {
            let (mut path, serial_at) = lock_path(dir, 1).unwrap();
            put(&mut path, serial_at, &hex::<16>(2));
            assert_eq!(CStr::from_bytes_until_nul(&path).unwrap(), expected);
        }
    }

    /// Copies `bytes` into `path` at `at`, if they fit.
    fn put(path: &mut [u8], at: usize, bytes: &[u8]) {
        if let Some(dst) = at
            .checked_add(bytes.len())
            .and_then(|end| path.get_mut(at..end))
        {
            dst.copy_from_slice(bytes);
        }
    }

    /// `value`'s low `N` hex digits, most significant first.
    fn hex<const N: usize>(mut value: u64) -> [u8; N] {
        let mut out = [0; N];
        for byte in out.iter_mut().rev() {
            let [digit, ..] = (value & 0xf).to_le_bytes();
            *byte = if digit < 10 {
                b'0' + digit
            } else {
                b'a' + digit - 10
            };
            value >>= 4;
        }
        out
    }
}

#[cfg(any(windows, miri))]
mod stub {
    use super::LockError;
    #[cfg(unix)]
    use crate::tables::Error;

    pub struct ProcessLock;

    impl ProcessLock {
        /// A lock for a table no other process uses: it always succeeds.
        pub const fn none() -> Self {
            Self
        }

        /// Miri runs the Unix code, which takes a directory, but cannot model
        /// record locks. Windows has no table that needs one.
        #[cfg(unix)]
        #[allow(
            clippy::unnecessary_wraps,
            reason = "the same signature as the Unix lock"
        )]
        pub const fn new(_dir: &core::ffi::CStr) -> Result<Self, Error> {
            Ok(Self)
        }

        #[allow(
            clippy::unused_self,
            clippy::unnecessary_wraps,
            reason = "the same signature as the Unix lock"
        )]
        pub const fn try_acquire(&self) -> Result<(), LockError> {
            Ok(())
        }

        #[allow(
            clippy::unused_self,
            clippy::unnecessary_wraps,
            reason = "the same signature as the Unix lock"
        )]
        pub const fn release(&self) -> Result<(), LockError> {
            Ok(())
        }
    }
}
