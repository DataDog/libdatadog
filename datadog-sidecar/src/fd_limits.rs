// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The open files limit of the sidecar, and what fills it.

use std::fmt;
#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::sync::OnceLock;
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};
use tracing::error;
#[cfg(target_os = "linux")]
use tracing::{info, warn};

/// Below this soft limit a sidecar shared by a few hundred workers can run out of descriptors:
/// 1024 did, with 160 PHP-FPM workers and a slow agent.
#[cfg(target_os = "linux")]
const LOW_SOFT_LIMIT: libc::rlim_t = 4096;

/// The highest soft limit raised to: headroom, so that a descriptor leak still hits the limit and
/// hands the clients over to a fresh sidecar.
#[cfg(target_os = "linux")]
const SOFT_LIMIT_CAP: libc::rlim_t = 100_000;

// Otherwise every capped sidecar would warn of a low limit.
#[cfg(target_os = "linux")]
const _: () = assert!(LOW_SOFT_LIMIT <= SOFT_LIMIT_CAP);

/// The limits before the raise: a PHP-spawned sidecar logs nothing at startup, so the exhaustion
/// reports repeat them.
#[cfg(unix)]
static STARTUP_LIMITS: OnceLock<(libc::rlim_t, libc::rlim_t)> = OnceLock::new();

#[cfg(unix)]
fn open_files_limit() -> io::Result<libc::rlimit> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit only writes `limit`.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } == 0 {
        Ok(limit)
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(unix)]
fn display(limit: libc::rlim_t) -> String {
    if limit == libc::RLIM_INFINITY {
        "unlimited".to_owned()
    } else {
        limit.to_string()
    }
}

/// The current limits, and the startup ones if they differ, as logged.
#[cfg(unix)]
pub(crate) fn describe_limits() -> String {
    match open_files_limit() {
        Ok(limit) => {
            let startup = match STARTUP_LIMITS.get() {
                Some(&(soft, hard)) if (soft, hard) != (limit.rlim_cur, limit.rlim_max) => {
                    format!(
                        " (soft={} hard={} at startup)",
                        display(soft),
                        display(hard)
                    )
                }
                _ => String::new(),
            };
            format!(
                "RLIMIT_NOFILE soft={} hard={}{startup}",
                display(limit.rlim_cur),
                display(limit.rlim_max)
            )
        }
        Err(e) => format!("RLIMIT_NOFILE unavailable ({e})"),
    }
}

#[cfg(not(unix))]
fn describe_limits() -> String {
    "RLIMIT_NOFILE unavailable".to_owned()
}

/// The soft limit to raise to, if any: the hard limit, at most [`SOFT_LIMIT_CAP`], and never a
/// lower one. An unlimited hard limit is above the cap.
#[cfg(target_os = "linux")]
fn raised_soft_limit(limit: &libc::rlimit) -> Option<libc::rlim_t> {
    let target = limit.rlim_max.min(SOFT_LIMIT_CAP);
    (limit.rlim_cur < target).then_some(target)
}

/// The sidecar serves every client, yet inherits the soft limit of the one that spawned it,
/// often 1024: raised as far as [`raised_soft_limit`] allows.
#[cfg(target_os = "linux")]
pub(crate) fn raise_open_files_limit() {
    let mut limit = match open_files_limit() {
        Ok(limit) => limit,
        Err(e) => {
            warn!("Could not read RLIMIT_NOFILE: {e}");
            return;
        }
    };
    _ = STARTUP_LIMITS.set((limit.rlim_cur, limit.rlim_max));
    info!("At startup, {}", describe_limits());
    if let Some(target) = raised_soft_limit(&limit) {
        let soft = limit.rlim_cur;
        limit.rlim_cur = target;
        // SAFETY: setrlimit only reads `limit`.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } == 0 {
            info!(
                "Raised the RLIMIT_NOFILE soft limit from {soft} to {target}, capped at \
                 {SOFT_LIMIT_CAP}"
            );
        } else {
            warn!(
                "Could not raise the RLIMIT_NOFILE soft limit from {soft} to {target}: {}",
                io::Error::last_os_error()
            );
            limit.rlim_cur = soft;
        }
    } else {
        info!(
            "Left the RLIMIT_NOFILE soft limit at {}: already the hard limit, or at least \
             {SOFT_LIMIT_CAP}",
            display(limit.rlim_cur)
        );
    }
    if limit.rlim_cur < LOW_SOFT_LIMIT {
        warn!(
            "The RLIMIT_NOFILE soft limit is {}, below {LOW_SOFT_LIMIT}: the sidecar may run out \
             of descriptors with many clients. Raise the hard limit of the service that starts \
             PHP, e.g. systemd LimitNOFILE",
            display(limit.rlim_cur)
        );
    }
}

/// Logs `cause` at error level, with the limits and what fills the descriptor table.
pub(crate) fn report_exhaustion(cause: fmt::Arguments) {
    error!("{cause}; {}; {}", describe_descriptors(), describe_limits());
}

/// A stream listing /proc/self/fd, closed when dropped: never kept, as a thread-mode host would
/// pass it on to every worker it forks.
#[cfg(target_os = "linux")]
struct FdDirectory {
    dir: std::ptr::NonNull<libc::DIR>,
}

#[cfg(target_os = "linux")]
impl FdDirectory {
    fn open() -> Option<Self> {
        // SAFETY: the path is a valid, NUL-terminated string.
        let dir = unsafe { libc::opendir(c"/proc/self/fd".as_ptr()) };
        std::ptr::NonNull::new(dir).map(|dir| FdDirectory { dir })
    }

    /// Counts the descriptors listed, but its own, unless it takes longer than `SCAN_BUDGET`.
    fn scan(&mut self, started: Instant, counts: &mut DescriptorCounts) -> bool {
        let dir = self.dir.as_ptr();
        // SAFETY: the stream is live and exclusively borrowed for the whole iteration.
        let own = unsafe { libc::dirfd(dir) };
        loop {
            if started.elapsed() >= SCAN_BUDGET {
                return false;
            }
            // SAFETY: as above; the entry is used before the next readdir.
            let entry = unsafe { libc::readdir(dir) };
            if entry.is_null() {
                return true;
            }
            // SAFETY: readdir returned a valid entry.
            let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) };
            if let Some(fd) = name
                .to_str()
                .ok()
                .and_then(|name| name.parse::<libc::c_int>().ok())
                && fd != own
            {
                counts.count(fd);
            }
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for FdDirectory {
    fn drop(&mut self) {
        // SAFETY: the stream is live and owned by this value.
        unsafe { libc::closedir(self.dir.as_ptr()) };
    }
}

/// One readlink per descriptor: the table can hold [`SOFT_LIMIT_CAP`] of them, more if the
/// inherited limit was higher.
#[cfg(target_os = "linux")]
const SCAN_BUDGET: Duration = Duration::from_millis(100);

/// Open descriptors by kind.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct DescriptorCounts {
    memfd: u32,
    socket: u32,
    pipe: u32,
    anon_inode: u32,
    other: u32,
}

#[cfg(target_os = "linux")]
impl DescriptorCounts {
    fn count(&mut self, fd: libc::c_int) {
        // readlink needs no descriptor, even with none left.
        let target = std::fs::read_link(format!("/proc/self/fd/{fd}")).unwrap_or_default();
        match target.as_os_str().as_encoded_bytes() {
            t if t.starts_with(b"/memfd:") => self.memfd += 1,
            t if t.starts_with(b"socket:") => self.socket += 1,
            t if t.starts_with(b"pipe:") => self.pipe += 1,
            t if t.starts_with(b"anon_inode:") => self.anon_inode += 1,
            _ => self.other += 1,
        }
    }
}

/// Counts the open descriptors below the soft limit, at least the first 1024 should the limit
/// have been lowered below some, probing each number: there is no slot to list them with.
#[cfg(target_os = "linux")]
fn probe_descriptors(started: Instant, counts: &mut DescriptorCounts) -> bool {
    let soft = open_files_limit()
        .map_or(0, |limit| limit.rlim_cur)
        .max(1024);
    for fd in 0..libc::c_int::try_from(soft).unwrap_or(libc::c_int::MAX) {
        if started.elapsed() >= SCAN_BUDGET {
            return false;
        }
        // SAFETY: F_GETFD only probes the descriptor number.
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } != -1 {
            counts.count(fd);
        }
    }
    true
}

/// Open descriptors by kind, without keeping any open: listed if a slot is free, else probed.
#[cfg(target_os = "linux")]
fn describe_descriptors() -> String {
    let started = Instant::now();
    let mut counts = DescriptorCounts::default();
    let complete = match FdDirectory::open() {
        Some(mut directory) => directory.scan(started, &mut counts),
        None => probe_descriptors(started, &mut counts),
    };
    let DescriptorCounts {
        memfd,
        socket,
        pipe,
        anon_inode,
        other,
    } = counts;
    let total = memfd + socket + pipe + anon_inode + other;
    let (at_least, cut) = if complete {
        ("", "")
    } else {
        (">", ", scan cut short")
    };
    format!(
        "open_fds{at_least}={total} (memfd={memfd} socket={socket} pipe={pipe} \
         anon_inode={anon_inode} other={other}{cut})"
    )
}

#[cfg(not(target_os = "linux"))]
fn describe_descriptors() -> String {
    "open_fds=unavailable".to_owned()
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn the_soft_limit_is_raised_up_to_the_hard_limit_and_the_cap_never_lowered() {
        let raised = |soft, hard| {
            raised_soft_limit(&libc::rlimit {
                rlim_cur: soft,
                rlim_max: hard,
            })
        };
        assert_eq!(raised(256, 1_048_576), Some(100_000));
        assert_eq!(raised(256, 4096), Some(4096));
        assert_eq!(raised(200_000, 1_048_576), None);
        // Not settable for RLIMIT_NOFILE on Linux, which caps it at fs.nr_open.
        assert_eq!(raised(256, libc::RLIM_INFINITY), Some(100_000));
        assert_eq!(raised(4096, 4096), None);
        assert_eq!(raised(libc::RLIM_INFINITY, libc::RLIM_INFINITY), None);
    }
}
