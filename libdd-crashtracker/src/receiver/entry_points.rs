// SPDX-License-Identifier: Apache-2.0
// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/

use super::receive_report::{ReceiverFileAccess, receive_report_from_stream};
use super::spans_to_close;
use crate::CrashtrackerConfiguration;
#[cfg(target_os = "linux")]
use crate::StacktraceCollection;
use crate::crash_info::CrashInfo;
use anyhow::Context;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::UnixListener,
};

/// Wraps stdin as a pollable async reader.
///
/// When stdin is a socket or pipe, this struct dups the fd, sets it nonblocking,
/// and wraps it in the appropriate tokio type. On drop (or with `restore()`),
/// the original fd's nonblocking state is restored.
///
/// `dup()` creates a new fd pointing to the same open file description.
/// `O_NONBLOCK` is a property of the open file description (not the fd), so
/// setting it on the dup'd fd also affects the original.
#[cfg(unix)]
struct PollableStdin {
    original_fd: std::os::unix::io::RawFd,
    /// Whether stdin was already nonblocking before we touched it.
    was_nonblocking: bool,
    /// Whether we changed flags and need to restore on drop.
    needs_restore: bool,
}

#[cfg(unix)]
impl PollableStdin {
    fn new() -> Self {
        let flags = unsafe { libc::fcntl(0, libc::F_GETFL) };
        Self {
            original_fd: 0,
            was_nonblocking: flags >= 0 && (flags & libc::O_NONBLOCK) != 0,
            needs_restore: false,
        }
    }

    /// Tokio stdin fallback
    fn fallback() -> BufReader<Box<dyn tokio::io::AsyncRead + Unpin>> {
        BufReader::new(Box::new(tokio::io::stdin()) as Box<dyn tokio::io::AsyncRead + Unpin>)
    }

    /// Dup the fd and set `O_NONBLOCK`. Returns the dup'd fd or logs and
    /// returns `None` on failure.
    fn dup_nonblocking(fd: std::os::unix::io::RawFd) -> Option<std::os::unix::io::RawFd> {
        let dup_fd = unsafe { libc::dup(fd) };
        if dup_fd < 0 {
            eprintln!(
                "crashtracker receiver: dup(stdin) failed: {}",
                std::io::Error::last_os_error()
            );
            return None;
        }
        let flags = unsafe { libc::fcntl(dup_fd, libc::F_GETFL) };
        if flags < 0 {
            eprintln!(
                "crashtracker receiver: fcntl(F_GETFL) on dup'd stdin failed: {}",
                std::io::Error::last_os_error()
            );
            unsafe { libc::close(dup_fd) };
            return None;
        }
        if unsafe { libc::fcntl(dup_fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            eprintln!(
                "crashtracker receiver: fcntl(F_SETFL, O_NONBLOCK) failed: {}",
                std::io::Error::last_os_error()
            );
            unsafe { libc::close(dup_fd) };
            return None;
        }
        Some(dup_fd)
    }

    /// Try to wrap stdin as a pollable tokio reader. Falls back to
    /// `tokio::io::stdin()` if stdin is not a socket or pipe, or if any
    /// syscall fails.
    fn into_reader(
        mut self,
    ) -> anyhow::Result<(Self, BufReader<Box<dyn tokio::io::AsyncRead + Unpin>>)> {
        use std::os::unix::io::FromRawFd;

        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(self.original_fd, &mut stat) } != 0 {
            eprintln!(
                "crashtracker receiver: fstat(stdin) failed: {}",
                std::io::Error::last_os_error()
            );
            return Ok((self, Self::fallback()));
        }

        let mode = stat.st_mode & libc::S_IFMT;

        if mode == libc::S_IFSOCK
            && let Some(dup_fd) = Self::dup_nonblocking(self.original_fd)
        {
            // dup_nonblocking set O_NONBLOCK on the shared file description;
            // mark for restore even if the tokio conversion fails below.
            self.needs_restore = true;
            let std_stream = unsafe { std::os::unix::net::UnixStream::from_raw_fd(dup_fd) };
            match tokio::net::UnixStream::from_std(std_stream) {
                Ok(stream) => {
                    let reader: Box<dyn tokio::io::AsyncRead + Unpin> = Box::new(stream);
                    return Ok((self, BufReader::new(reader)));
                }
                Err(e) => {
                    eprintln!("crashtracker receiver: UnixStream::from_std failed: {e}");
                }
            }
        } else if mode == libc::S_IFIFO
            && let Some(dup_fd) = Self::dup_nonblocking(self.original_fd)
        {
            self.needs_restore = true;
            let owned_fd = unsafe { std::os::unix::io::OwnedFd::from_raw_fd(dup_fd) };
            match tokio::net::unix::pipe::Receiver::from_owned_fd(owned_fd) {
                Ok(receiver) => {
                    let reader: Box<dyn tokio::io::AsyncRead + Unpin> = Box::new(receiver);
                    return Ok((self, BufReader::new(reader)));
                }
                Err(e) => {
                    eprintln!("crashtracker receiver: pipe::Receiver::from_owned_fd failed: {e}");
                }
            }
        }

        Ok((self, Self::fallback()))
    }

    fn restore(&mut self) {
        if !self.needs_restore {
            return;
        }
        self.needs_restore = false;
        // Restore the original nonblocking state. Because dup'd fds share the
        // open file description, our O_NONBLOCK change affected the original fd
        // too, so we need to restore
        let flags = unsafe { libc::fcntl(self.original_fd, libc::F_GETFL) };
        if flags < 0 {
            return;
        }
        let new_flags = if self.was_nonblocking {
            flags | libc::O_NONBLOCK
        } else {
            flags & !libc::O_NONBLOCK
        };
        if new_flags != flags {
            unsafe { libc::fcntl(self.original_fd, libc::F_SETFL, new_flags) };
        }
    }
}

#[cfg(unix)]
impl Drop for PollableStdin {
    fn drop(&mut self) {
        self.restore();
    }
}

/*-----------------------------------------
|                Public API               |
------------------------------------------*/

pub fn receiver_entry_point_stdin() -> anyhow::Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    // Try to make stdin pollable (socket/pipe), falling back to tokio::io::stdin.
    // into_reader() must be called inside block_on because tokio::net types
    // require a runtime context.
    #[cfg(unix)]
    {
        let result = rt.block_on(async {
            let pollable = PollableStdin::new();
            let (mut pollable, stream) = pollable.into_reader()?;
            let result =
                receiver_entry_point(receiver_timeout(), stream, ReceiverFileAccess::Trusted).await;
            pollable.restore();
            result
        });
        result?;
    }
    #[cfg(not(unix))]
    {
        let stream = BufReader::new(tokio::io::stdin());
        rt.block_on(receiver_entry_point(
            receiver_timeout(),
            stream,
            ReceiverFileAccess::Trusted,
        ))?;
    }
    Ok(())
}

pub async fn async_receiver_entry_point_unix_listener(
    listener: &UnixListener,
) -> anyhow::Result<()> {
    let (unix_stream, _) = listener.accept().await?;
    #[cfg(target_os = "linux")]
    ensure_same_user(&unix_stream)?;
    let stream = BufReader::new(unix_stream);
    // This standalone receiver trusts its collector.
    receiver_entry_point(receiver_timeout(), stream, ReceiverFileAccess::Trusted).await
}

/// Receive a crash report from an established stream. The sidecar passes
/// [`ReceiverFileAccess::Restricted`] for workers with fewer privileges than its host.
pub async fn async_receiver_entry_point_stream(
    stream: impl AsyncBufReadExt + std::marker::Unpin,
    access: ReceiverFileAccess,
) -> anyhow::Result<()> {
    receiver_entry_point(receiver_timeout(), stream, access).await
}

#[cfg(target_os = "linux")]
fn ensure_same_user(unix_stream: &tokio::net::UnixStream) -> anyhow::Result<()> {
    let mut ucred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut ucred_len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let getsockopt_res = unsafe {
        libc::getsockopt(
            unix_stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut ucred as *mut libc::ucred as *mut libc::c_void,
            &mut ucred_len,
        )
    };

    anyhow::ensure!(getsockopt_res == 0, "Failed to get unix peer credentials");
    anyhow::ensure!(
        ucred.uid == unsafe { libc::geteuid() },
        "Refusing crash report from another user"
    );
    Ok(())
}

pub async fn async_receiver_entry_point_unix_socket(
    socket_path: impl AsRef<str>,
    one_shot: bool,
) -> anyhow::Result<()> {
    let listener = get_receiver_unix_socket(socket_path)?;
    loop {
        let res = async_receiver_entry_point_unix_listener(&listener).await;
        // TODO, should we log failures somewhere?
        if one_shot {
            return res;
        }
    }
}

pub fn receiver_entry_point_unix_socket(socket_path: impl AsRef<str>) -> anyhow::Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async_receiver_entry_point_unix_socket(socket_path, true))?;
    Ok(())
    // Dropping the stream closes it, allowing the collector to exit if it was waiting.
}

pub fn get_receiver_unix_socket(socket_path: impl AsRef<str>) -> anyhow::Result<UnixListener> {
    fn path_bind(socket_path: impl AsRef<str>) -> anyhow::Result<UnixListener> {
        let socket_path = socket_path.as_ref();
        if std::fs::metadata(socket_path).is_ok() {
            std::fs::remove_file(socket_path)
                .with_context(|| format!("could not delete previous socket at {socket_path:?}"))?;
        }
        Ok(UnixListener::bind(socket_path)?)
    }

    #[cfg(target_os = "linux")]
    let unix_listener = if socket_path.as_ref().starts_with(['.', '/']) {
        path_bind(socket_path)
    } else {
        use std::os::linux::net::SocketAddrExt;
        std::os::unix::net::SocketAddr::from_abstract_name(socket_path.as_ref())
            .and_then(|addr| {
                std::os::unix::net::UnixListener::bind_addr(&addr)
                    .and_then(|listener| {
                        listener.set_nonblocking(true)?;
                        Ok(listener)
                    })
                    .and_then(UnixListener::from_std)
            })
            .map_err(anyhow::Error::msg)
    };
    #[cfg(not(target_os = "linux"))]
    let unix_listener = path_bind(socket_path);
    unix_listener.context("Could not create the unix socket")
}

/// Receive a crash report from a stream and resolve frames.
///
/// Returns `None` if no crash report was received. The stream is kept alive so
/// the crashing process can be inspected; the caller should drop it before uploading.
async fn receive_and_resolve(
    timeout: Duration,
    stream: &mut (impl AsyncBufReadExt + std::marker::Unpin),
    access: ReceiverFileAccess,
) -> anyhow::Result<Option<(CrashtrackerConfiguration, CrashInfo)>> {
    let Some((config, mut crash_info)) =
        receive_report_from_stream(timeout, stream, access).await?
    else {
        return Ok(None);
    };

    // The symbolizer opens ELF, perf-map and debug paths without our path checks. Restricted
    // reports keep the symbols supplied by the worker instead of resolving them here.
    if !access.is_restricted()
        && let Err(e) = resolve_frames(&config, &mut crash_info)
    {
        crash_info
            .log_messages
            .push(format!("Error resolving frames: {e}"));
    }

    if config.demangle_names()
        && let Err(e) = crash_info.demangle_names()
    {
        crash_info
            .log_messages
            .push(format!("Error demangling names: {e}"));
    }

    Ok(Some((config, crash_info)))
}

/// Upload a crash report and finish any open spans.
async fn upload_report(
    config: &CrashtrackerConfiguration,
    crash_info: &mut CrashInfo,
) -> anyhow::Result<()> {
    // Finish the spans the crash ended. Prepared first, so the report
    // notes any that could not be finished, then sent alongside the report
    // so neither waits on, or is lost with, the other. Blocks without an
    // agent URL go to the agent the report is sent to.
    let endpoint = config
        .endpoint()
        .clone()
        .unwrap_or_else(crate::crash_info::default_agent_endpoint);
    let traces = spans_to_close::prepare_all(crash_info, &endpoint);
    let (upload, ()) = tokio::join!(
        crash_info.async_upload_to_endpoint(&endpoint),
        spans_to_close::submit_all(traces)
    );
    upload
}

/// Receives data from a crash collector via a stream, formats it into
/// `CrashInfo` json, and emits it to the endpoint/file defined in `config`.
///
/// At a high-level, this exists because doing anything in a
/// signal handler is dangerous, so we fork a sidecar to do the stuff we aren't
/// allowed to do in the handler.
///
/// See comments in [libdd-crashtracker/lib.rs] for a full architecture
/// description.
pub(crate) async fn receiver_entry_point(
    timeout: Duration,
    mut stream: impl AsyncBufReadExt + std::marker::Unpin,
    access: ReceiverFileAccess,
) -> anyhow::Result<()> {
    if let Some((config, mut crash_info)) =
        receive_and_resolve(timeout, &mut stream, access).await?
    {
        // The crashing process waits for POLLHUP. Keep it alive for inspection, then release it
        // before uploading so a slow endpoint does not prolong the crash pause.
        drop(stream);

        upload_report(&config, &mut crash_info).await?;
    }
    Ok(())
}

fn receiver_timeout() -> Duration {
    // https://github.com/DataDog/libdatadog/issues/717
    if let Ok(s) = std::env::var("DD_CRASHTRACKER_RECEIVER_TIMEOUT_MS")
        && let Ok(v) = s.parse()
    {
        return Duration::from_millis(v);
    }
    // Default value
    Duration::from_millis(4000)
}

fn resolve_frames(
    config: &CrashtrackerConfiguration,
    crash_info: &mut CrashInfo,
) -> anyhow::Result<()> {
    // enrich_callstacks uses blazesym's normalize_user_addrs (reads /proc/<pid>/maps)
    // and assumes ELF binaries. Both are Linux-specific; macOS has no procfs and
    // uses Mach-O binaries.
    #[cfg(target_os = "linux")]
    if matches!(
        config.resolve_frames(),
        StacktraceCollection::EnabledWithSymbolsInReceiver
            | StacktraceCollection::EnabledWithInprocessSymbols
    ) {
        let pid = crash_info
            .proc_info
            .as_ref()
            .context("Unable to resolve frames: No PID specified")?
            .pid;
        let enrichment = crash_info.enrich_callstacks(pid);
        finish_native_stacks(config, crash_info);
        enrichment?;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (config, crash_info);
    Ok(())
}

#[cfg(target_os = "linux")]
fn finish_native_stacks(config: &CrashtrackerConfiguration, crash_info: &mut CrashInfo) {
    // A software-generated fatal signal may be captured inside raise/pthread_kill.
    // Remove delivery frames from both copies of the crashed thread's stack.
    let si_code = crash_info
        .sig_info
        .as_ref()
        .map(|sig_info| sig_info.si_code);
    if config.trim_signal_delivery_frames() && si_code.is_some_and(|si_code| si_code <= 0) {
        let thread_directed = si_code == Some(libc::SI_TKILL);
        trim_signal_delivery_frames(&mut crash_info.error.stack, thread_directed);
        for thread in crash_info.error.threads.iter_mut().flatten() {
            if thread.crashed {
                trim_signal_delivery_frames(&mut thread.stack, thread_directed);
            }
        }
    }

    if config.name_unresolved_frames() {
        synthesize_module_offsets(&mut crash_info.error.stack);
        for thread in crash_info.error.threads.iter_mut().flatten() {
            synthesize_module_offsets(&mut thread.stack);
        }
    }
}

/// Stripped musl can report its hidden `__restore_sigs` as the preceding
/// `__setjmp`/`sigsetjmp` export, and x86_64 may omit raise itself. Only for
/// that recognizable pattern, trim the leading musl segment. `SI_TKILL` alone
/// is insufficient: a signal from another thread can interrupt unrelated libc
/// work in the crashing thread.
#[cfg(target_os = "linux")]
fn trim_signal_delivery_frames(stack: &mut crate::crash_info::StackTrace, thread_directed: bool) {
    fn module_name(frame: &crate::crash_info::StackFrame) -> Option<&str> {
        let path = frame.path.as_deref()?;
        Some(
            std::path::Path::new(path)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(path),
        )
    }

    fn is_delivery_function(function: &str) -> bool {
        matches!(
            function.strip_prefix("__GI_").unwrap_or(function),
            "raise"
                | "__libc_raise"
                | "gsignal"
                | "pthread_kill"
                | "__pthread_kill"
                | "__pthread_kill_implementation"
        )
    }

    let trim_musl_segment = thread_directed
        && stack.frames.first().is_some_and(|frame| {
            module_name(frame).is_some_and(|module| module.starts_with("ld-musl-"))
                && frame.function.as_deref().is_some_and(|function| {
                    matches!(function, "__restore_sigs" | "__setjmp" | "sigsetjmp")
                        || is_delivery_function(function)
                })
        });
    let delivery_frames = stack
        .frames
        .iter()
        .take_while(|frame| {
            let Some(basename) = module_name(frame) else {
                return false;
            };
            let in_libc = basename == "libc.so.6"
                || basename == "libpthread.so.0"
                || basename.starts_with("libc-")
                || basename.starts_with("ld-musl-");
            if !in_libc {
                return false;
            }
            (trim_musl_segment && basename.starts_with("ld-musl-"))
                || frame.function.as_deref().is_some_and(is_delivery_function)
        })
        .count();
    // An all-libc stack (e.g. a libc-internal abort) has no application frame
    // to promote; keep it rather than report nothing.
    if delivery_frames < stack.frames.len() {
        stack.frames.drain(..delivery_frames);
    }
}

#[cfg(target_os = "linux")]
fn synthesize_module_offsets(stack: &mut crate::crash_info::StackTrace) {
    for frame in &mut stack.frames {
        if frame.function.is_some() {
            continue;
        }
        let (Some(path), Some(relative_address)) =
            (frame.path.as_deref(), frame.relative_address.as_deref())
        else {
            continue;
        };
        let module = std::path::Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(path);
        frame.function = Some(format!("{module}+{relative_address}"));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::crash_info::{StackFrame, StackTrace};

    fn frame(path: &str, relative_address: &str, function: Option<&str>) -> StackFrame {
        StackFrame {
            path: Some(path.to_string()),
            relative_address: Some(relative_address.to_string()),
            function: function.map(str::to_string),
            ..Default::default()
        }
    }

    #[cfg_attr(miri, ignore = "safe frame trimming logic; no unsafe in path")]
    #[test]
    fn trims_only_leading_signal_delivery_frames() {
        let mut stack = StackTrace::from_frames(
            vec![
                frame("/lib/ld-musl-x86_64.so.1", "0x1", Some("raise")),
                frame("/opt/app", "0x2", Some("main")),
                frame("/lib/libc.so.6", "0x3", Some("__libc_start_main")),
            ],
            false,
        );

        trim_signal_delivery_frames(&mut stack, false);

        assert_eq!(stack.frames.len(), 2);
        assert_eq!(stack.frames[0].function.as_deref(), Some("main"));
        assert_eq!(
            stack.frames[1].function.as_deref(),
            Some("__libc_start_main")
        );
    }

    #[cfg_attr(miri, ignore = "safe frame trimming logic; no unsafe in path")]
    #[test]
    fn adds_module_offset_only_when_symbolization_has_no_name() {
        let mut stack = StackTrace::from_frames(
            vec![
                frame("/usr/lib/libcupti.so.12", "0x0000000000001234", None),
                frame("/opt/app", "0x2", Some("main")),
            ],
            false,
        );

        synthesize_module_offsets(&mut stack);

        assert_eq!(
            stack.frames[0].function.as_deref(),
            Some("libcupti.so.12+0x0000000000001234")
        );
        assert_eq!(stack.frames[1].function.as_deref(), Some("main"));
    }

    #[cfg_attr(miri, ignore = "safe frame trimming logic; no unsafe in path")]
    #[test]
    fn keeps_all_libc_stack() {
        let mut stack = StackTrace::from_frames(
            vec![
                frame("/lib/libc.so.6", "0x1", Some("abort")),
                frame("/lib/libc.so.6", "0x2", Some("__libc_message")),
            ],
            false,
        );

        trim_signal_delivery_frames(&mut stack, true);

        assert_eq!(stack.frames.len(), 2);
    }

    #[cfg_attr(miri, ignore = "safe frame trimming logic; no unsafe in path")]
    #[test]
    fn trims_musl_raise_segment_for_thread_directed_signals() {
        // musl raise: the signal is delivered in the hidden __restore_sigs, which
        // symbolizes as the preceding export; CFI-less raise may be skipped.
        for (path, symbol) in [
            ("/lib/ld-musl-x86_64.so.1", "__setjmp"),
            ("/lib/ld-musl-aarch64.so.1", "sigsetjmp"),
        ] {
            let mut stack = StackTrace::from_frames(
                vec![
                    frame(path, "0x5e4e0", Some(symbol)),
                    frame(path, "0x5e60c", None),
                    frame("/opt/app", "0x2", Some("main")),
                    frame(path, "0x3", Some("__libc_start_main")),
                ],
                false,
            );
            trim_signal_delivery_frames(&mut stack, true);
            assert_eq!(stack.frames.len(), 2);
            assert_eq!(stack.frames[0].function.as_deref(), Some("main"));
        }
    }

    #[cfg_attr(miri, ignore = "safe frame trimming logic; no unsafe in path")]
    #[test]
    fn keeps_libc_interrupted_by_thread_directed_signal() {
        for path in ["/lib/libc.so.6", "/lib/ld-musl-x86_64.so.1"] {
            let mut stack = StackTrace::from_frames(
                vec![
                    frame(path, "0x1", Some("poll")),
                    frame("/opt/app", "0x2", Some("main")),
                ],
                false,
            );
            let original = stack.clone();
            trim_signal_delivery_frames(&mut stack, true);
            assert_eq!(stack, original);
        }
    }

    #[cfg_attr(miri, ignore = "safe frame trimming logic; no unsafe in path")]
    #[test]
    fn keeps_unrelated_libc_frames_for_user_originated_signals() {
        let mut stack = StackTrace::from_frames(
            vec![
                frame("/lib/libc.so.6", "0x1", Some("poll")),
                frame("/opt/app", "0x2", Some("main")),
            ],
            false,
        );
        let original = stack.clone();
        trim_signal_delivery_frames(&mut stack, false);
        assert_eq!(stack, original);

        stack.frames[0].function = None;
        trim_signal_delivery_frames(&mut stack, false);
        assert_eq!(stack.frames.len(), 2);

        stack.frames[0].function = Some("raise".to_string());
        stack.frames[0].path = Some("/opt/app".to_string());
        trim_signal_delivery_frames(&mut stack, false);
        assert_eq!(stack.frames.len(), 2);
    }

    #[cfg_attr(miri, ignore)] // CrashInfo::test_instance spawns a process
    #[test]
    fn finish_native_stacks_changes_nothing_unless_opted_in() -> anyhow::Result<()> {
        use crate::crash_info::test_utils::TestInstance;

        let mut crash_info = CrashInfo::test_instance(1);
        crash_info.sig_info.as_mut().expect("sig_info").si_code = libc::SI_TKILL;
        crash_info.error.stack = StackTrace::from_frames(
            vec![
                frame("/lib/libc.so.6", "0x1", Some("raise")),
                frame("/usr/lib/libcupti.so.12", "0x2", None),
            ],
            false,
        );
        let expected = crash_info.error.stack.clone();

        finish_native_stacks(
            &CrashtrackerConfiguration::builder().build()?,
            &mut crash_info,
        );
        assert_eq!(crash_info.error.stack, expected);

        let opted_in = CrashtrackerConfiguration::builder()
            .resolve_frames(StacktraceCollection::EnabledWithSymbolsInReceiver)
            .trim_signal_delivery_frames(true)
            .name_unresolved_frames(true)
            .build()?;
        finish_native_stacks(&opted_in, &mut crash_info);
        assert_eq!(crash_info.error.stack.frames.len(), 1);
        assert_eq!(
            crash_info.error.stack.frames[0].function.as_deref(),
            Some("libcupti.so.12+0x2")
        );
        Ok(())
    }
}
