// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The open files limit of the sidecar, and what fills it.

use std::fmt;
#[cfg(unix)]
use std::io;
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};
use tracing::error;
#[cfg(unix)]
use tracing::{info, warn};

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

/// The current limits, as logged.
#[cfg(unix)]
pub(crate) fn describe_limits() -> String {
    match open_files_limit() {
        Ok(limit) => format!(
            "RLIMIT_NOFILE soft={} hard={}",
            display(limit.rlim_cur),
            display(limit.rlim_max)
        ),
        Err(e) => format!("RLIMIT_NOFILE unavailable ({e})"),
    }
}

/// `startup`, the limits at startup, if the current ones differ: the sidecar may have logged
/// nothing then, below its log level, so its reports of exhaustion repeat them.
#[cfg(unix)]
pub(crate) fn startup_limits_if_changed(startup: Option<libc::rlimit>) -> String {
    match (startup, open_files_limit()) {
        (Some(startup), Ok(now))
            if (startup.rlim_cur, startup.rlim_max) != (now.rlim_cur, now.rlim_max) =>
        {
            format!(
                "; RLIMIT_NOFILE soft={} hard={} at startup",
                display(startup.rlim_cur),
                display(startup.rlim_max)
            )
        }
        _ => String::new(),
    }
}

#[cfg(not(unix))]
fn describe_limits() -> String {
    "RLIMIT_NOFILE unavailable".to_owned()
}

/// Logs the inherited limits, left as they are, and returns them: the soft one is only raised as
/// the sidecar runs out of descriptors, see [`raise_soft_limit`], so that a leak shows in its log.
#[cfg(unix)]
pub(crate) fn log_startup_limits() -> Option<libc::rlimit> {
    match open_files_limit() {
        Ok(limit) => {
            info!("At startup, {}", describe_limits());
            Some(limit)
        }
        Err(e) => {
            warn!("Could not read RLIMIT_NOFILE: {e}");
            None
        }
    }
}

/// The soft limit to raise to once out of descriptors, if any: twice the current one, at most the
/// hard limit and `cap`, and never a lower one.
#[cfg(unix)]
fn raised_soft_limit(limit: &libc::rlimit, cap: libc::rlim_t) -> Option<libc::rlim_t> {
    let target = limit
        .rlim_cur
        .saturating_mul(2)
        .max(1)
        .min(limit.rlim_max)
        .min(cap);
    (target > limit.rlim_cur).then_some(target)
}

/// What the soft limit may reach besides the hard limit: macOS refuses a soft limit above
/// OPEN_MAX, from <sys/syslimits.h>, and its kernel caps it at kern.maxfilesperproc.
#[cfg(target_os = "macos")]
fn platform_cap() -> libc::rlim_t {
    const OPEN_MAX: libc::rlim_t = 10240;
    let mut per_process: libc::c_int = 0;
    let mut len = size_of::<libc::c_int>();
    // SAFETY: the name is NUL-terminated, and the value is an int, written to one of its size.
    let read = unsafe {
        libc::sysctlbyname(
            c"kern.maxfilesperproc".as_ptr(),
            (&raw mut per_process).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } == 0;
    match libc::rlim_t::try_from(per_process) {
        Ok(per_process) if read => per_process.min(OPEN_MAX),
        _ => OPEN_MAX,
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn platform_cap() -> libc::rlim_t {
    libc::RLIM_INFINITY
}

/// Raises the soft limit of a sidecar out of descriptors as [`raised_soft_limit`] says, returning
/// it before and after, or `None` if it already is as high as it goes.
#[cfg(unix)]
pub(crate) fn raise_soft_limit() -> io::Result<Option<(libc::rlim_t, libc::rlim_t)>> {
    let mut limit = open_files_limit()?;
    let soft = limit.rlim_cur;
    let Some(target) = raised_soft_limit(&limit, platform_cap()) else {
        return Ok(None);
    };
    limit.rlim_cur = target;
    // SAFETY: setrlimit only reads `limit`.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
        let e = io::Error::last_os_error();
        return Err(io::Error::new(
            e.kind(),
            format!("from {soft} to {target}: {e}"),
        ));
    }
    Ok(Some((soft, target)))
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

/// One readlink per descriptor: the table holds as many as the soft limit allows, which may have
/// been raised far.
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
    fn the_soft_limit_is_doubled_up_to_the_hard_limit_and_never_lowered() {
        let raised = |soft, hard, cap| {
            raised_soft_limit(
                &libc::rlimit {
                    rlim_cur: soft,
                    rlim_max: hard,
                },
                cap,
            )
        };
        let unlimited = libc::RLIM_INFINITY;
        assert_eq!(raised(1024, 1_048_576, unlimited), Some(2048));
        assert_eq!(raised(3000, 4096, unlimited), Some(4096));
        assert_eq!(raised(4096, 4096, unlimited), None);
        assert_eq!(raised(0, 10, unlimited), Some(1));
        assert_eq!(raised(0, 0, unlimited), None);
        assert_eq!(raised(8000, 1_048_576, 10_240), Some(10_240));
        // Above the cap already, as a soft limit inherited may be.
        assert_eq!(raised(20_000, 1_048_576, 10_240), None);
        assert_eq!(raised(unlimited, unlimited, unlimited), None);
    }

    /// Probing goes through every number below the soft limit, which may have been raised far: it
    /// stops at its time budget all the same.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn probing_the_descriptors_stays_within_its_budget_at_a_high_limit() {
        const TEST: &str =
            "fd_limits::tests::probing_the_descriptors_stays_within_its_budget_at_a_high_limit";
        if crate::test_util::is_rerun(TEST) {
            let hard = open_files_limit().unwrap().rlim_max;
            crate::test_util::set_soft_nofile(hard);
            let started = Instant::now();
            let complete = probe_descriptors(started, &mut DescriptorCounts::default());
            let elapsed = started.elapsed();
            let report = format!("soft={hard} complete={complete} elapsed={elapsed:?}\n");
            // SAFETY: writes a live buffer, then leaves with the verdict.
            unsafe {
                libc::write(1, report.as_ptr().cast(), report.len());
                libc::_exit(i32::from(
                    elapsed >= SCAN_BUDGET + Duration::from_millis(50),
                ))
            }
        }
        let output = crate::test_util::rerun(TEST)
            .stdout(std::process::Stdio::piped())
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(0),
            "the probe overran its budget: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}
