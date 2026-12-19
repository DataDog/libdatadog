// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use std::io;
#[cfg(unix)]
use std::os::unix::io::RawFd;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Instant;
use tokio::io::unix::AsyncFd;
use tokio::sync::oneshot;
use tracing::{error, info, warn};

use crate::auth::{ConnectionAuthorizer, THREAD_WORKER_IDENTITY};
use crate::config::Config;
use crate::entry::MainLoopConfig;
use crate::service::blocking::{CLIENT_READ_TIMEOUT, CLIENT_WRITE_TIMEOUT, SidecarTransport};
#[cfg(target_os = "linux")]
use crate::setup::AbstractUnixSocketLiaison;
use crate::setup::Liaison;
#[cfg(not(target_os = "linux"))]
use crate::setup::SharedDirLiaison;
use libdd_ipc::{PeerCredentials, SeqpacketConn, SeqpacketListener};

static MASTER_LISTENER: OnceLock<Mutex<Option<MasterListener>>> = OnceLock::new();

/// Run this thread as the worker it serves, including when creating shared memory.
///
/// Use raw Linux syscalls: glibc's wrappers would change every thread, stripping the PHP master's
/// privileges too. macOS provides per-thread identity switching.
///
/// New Tokio threads apply the chosen identity at startup; the watchdog checks for it each tick.
fn drop_listener_thread_privileges(uid: u32, gid: u32) {
    #[cfg(target_os = "linux")]
    {
        let euid = unsafe { libc::geteuid() };
        // Nothing to drop, or nothing to drop *to*.
        if euid != 0 || uid == 0 {
            return;
        }
        // The gettid wrapper requires glibc 2.30.
        let pid = unsafe { libc::getpid() };
        let tid = unsafe { libc::syscall(libc::SYS_gettid) } as libc::pid_t;
        if tid == pid {
            error!(
                "Refusing to drop privileges: this is the process's main thread (tid {tid}), not a sidecar thread. The host process must keep its own credentials."
            );
            return;
        }

        // Groups before the uid: both need the privilege we are about to give up.
        // SAFETY: setgroups takes a count and a pointer - null is valid for a count of zero;
        // setresgid/setresuid take three scalars. The raw syscalls are per-thread by design.
        let groups_rc =
            unsafe { libc::syscall(libc::SYS_setgroups, 0, std::ptr::null::<libc::gid_t>()) };
        let gid_rc = unsafe { libc::syscall(libc::SYS_setresgid, gid, gid, gid) };
        let uid_rc = unsafe { libc::syscall(libc::SYS_setresuid, uid, uid, uid) };
        if groups_rc != 0 || gid_rc != 0 || uid_rc != 0 {
            error!(
                "Failed dropping sidecar thread {tid} to uid {uid}/gid {gid} (setgroups={groups_rc}, setresgid={gid_rc}, setresuid={uid_rc}); continuing as uid {euid}"
            );
            return;
        }
        info!("Sidecar listener thread {tid} dropped from root to uid {uid}/gid {gid}");
    }
    #[cfg(target_os = "macos")]
    {
        // Public in <unistd.h> and part of libSystem, but absent from the `libc` crate's Apple
        // bindings.
        unsafe extern "C" {
            fn pthread_setugid_np(uid: libc::uid_t, gid: libc::gid_t) -> libc::c_int;
        }

        // SAFETY: neither takes a pointer, and both are infallible in the sense that matters here.
        let euid = unsafe { libc::geteuid() };

        // Nothing to drop, or nothing to drop *to*. This also covers a repeat call on a thread that
        // already dropped: its euid is no longer 0, and a second switch would be refused with
        // EPERM ("the current thread cannot already be assuming another identity").
        if euid != 0 || uid == 0 {
            return;
        }
        if unsafe { libc::pthread_main_np() } != 0 {
            error!(
                "Refusing to drop privileges: this is the process's main thread, not a sidecar \
                 thread. The host process must keep its own credentials."
            );
            return;
        }

        let mut tid: u64 = 0;
        // SAFETY: writes a single u64 through a valid pointer.
        unsafe { libc::pthread_threadid_np(libc::pthread_self(), &mut tid) };

        // SAFETY: two scalars, no pointers. Per-thread by design.
        if unsafe { pthread_setugid_np(uid, gid) } != 0 {
            let err = io::Error::last_os_error();
            error!(
                "Failed dropping sidecar thread {tid} to uid {uid}/gid {gid}: {err}; \
                 continuing as uid {euid}"
            );
            return;
        }
        info!("Sidecar listener thread {tid} dropped from root to uid {uid}/gid {gid}");
    }
}

/// Drop this thread's privileges if the served uid is already known.
///
/// Tokio's blocking threads inherit their creator's credentials, which may still be root.
/// Register this as `on_thread_start` so each thread checks its own identity.
///
/// The watchdog starts before a worker's identity is known and calls this again each tick.
pub(crate) fn drop_thread_privileges_if_known() {
    if let Some((uid, gid)) = THREAD_WORKER_IDENTITY.get() {
        drop_listener_thread_privileges(*uid, *gid);
    }
}

/// Called on the listener thread after authentication, before dispatching requests.
pub(crate) fn initialize_worker(peer: &PeerCredentials) {
    let &(uid, gid) = THREAD_WORKER_IDENTITY.get_or_init(|| {
        let host_uid = unsafe { libc::geteuid() };
        libdd_ipc::platform::set_shm_owner_uid(peer.uid);
        if host_uid != peer.uid {
            libdd_process_utils::unix_utils::set_restrict_worker_file_outputs(true);
        }
        (peer.uid, peer.gid)
    });
    drop_listener_thread_privileges(uid, gid);
}

pub struct MasterListener {
    shutdown_tx: Option<oneshot::Sender<()>>,
    thread_handle: Option<JoinHandle<()>>,
    /// The listener's number, and the file it refers to: `clear_inherited_state()` closes the
    /// number in forks, which would keep the name bound, only while it still is the listener.
    #[cfg(unix)]
    listener: Option<(RawFd, FileIdentity)>,
    /// Files to remove on an orderly shutdown, as reported by the liaison. Empty where the
    /// transport leaves nothing on disk, which is every platform but macOS today.
    bound_files: Vec<std::path::PathBuf>,
    /// The pid that bound them. A forked child inherits this struct but owns none of it, and
    /// must not remove files its parent is still listening on.
    owner_pid: u32,
}

/// The device and inode of a file, which a reused descriptor number does not keep.
#[cfg(unix)]
type FileIdentity = (libc::dev_t, libc::ino_t);

/// What `fd` refers to. Async-signal-safe: forked children call it.
#[cfg(unix)]
fn file_identity(fd: RawFd) -> Option<FileIdentity> {
    let stat = nix::sys::stat::fstat(fd).ok()?;
    Some((stat.st_dev, stat.st_ino))
}

/// Remove a listener's filesystem artifacts. Idempotent: an already-removed file is not an
/// error, which matters because more than one path can reach this.
fn reap(bound_files: &[std::path::PathBuf]) {
    for path in bound_files {
        if let Err(e) = std::fs::remove_file(path)
            && e.kind() != io::ErrorKind::NotFound
        {
            warn!("Could not remove {} on shutdown: {e}", path.display());
        }
    }
}

impl MasterListener {
    /// Start the master listener thread.
    ///
    /// This spawns a new OS thread that calls enter_listener_loop_with_config
    /// to create a Tokio runtime and listen for worker connections.
    /// Only one listener can be active per process.
    pub fn start(config: Config) -> io::Result<()> {
        // Here, before the listener thread exists, on the thread that may later fork. rustls keeps
        // its process-wide crypto provider in a blocking `OnceLock` of its own: a fork while the
        // listener thread installs it leaves the child, once promoted, blocked on it.
        libdd_networking::connector::install_crypto_provider();

        let pid = std::process::id();

        let listener_mutex = MASTER_LISTENER.get_or_init(|| Mutex::new(None));
        let mut listener_guard = listener_mutex
            .lock()
            .map_err(|e| io::Error::other(format!("Failed to acquire listener lock: {}", e)))?;

        if let Some(master) = listener_guard.as_ref() {
            // One that ended by itself, failing to start, is replaced once joined: two never run
            // at once.
            if master.owner_pid != pid || master.is_running() {
                return Err(io::Error::other("Master listener is already running"));
            }
            if let Some(mut ended) = listener_guard.take() {
                if let Some(handle) = ended.thread_handle.take() {
                    let _ = handle.join();
                }
                // Before binding: the new listener uses the same paths.
                reap(&ended.bound_files);
            }
        }

        #[cfg(target_os = "linux")]
        let liaison = AbstractUnixSocketLiaison::ipc_for_pid(pid);
        #[cfg(not(target_os = "linux"))]
        let liaison = SharedDirLiaison::ipc_for_pid(pid);

        let listener = liaison
            .attempt_listen()?
            .ok_or_else(|| io::Error::other("Failed to create IPC listener"))?;
        let bound_files = liaison.into_bound_files();

        #[cfg(unix)]
        let listener_identity =
            file_identity(listener.as_raw_fd()).map(|identity| (listener.as_raw_fd(), identity));

        let (shutdown_tx, shutdown_rx) = oneshot::channel();

        crate::use_thread_sidecar_shm_namespace(Some(pid));
        let thread_handle = thread::Builder::new()
            .name(format!("ddtrace-sidecar-listener-{}", pid))
            .spawn(move || {
                if let Err(e) = run_listener(listener, config, shutdown_rx) {
                    error!("Listener thread error: {}", e);
                }
            })
            .map_err(|e| io::Error::other(format!("Failed to spawn listener thread: {}", e)))?;

        *listener_guard = Some(MasterListener {
            shutdown_tx: Some(shutdown_tx),
            thread_handle: Some(thread_handle),
            #[cfg(unix)]
            listener: listener_identity,
            bound_files,
            owner_pid: pid,
        });

        Ok(())
    }

    /// Shutdown the master listener thread.
    ///
    /// Sends shutdown signal and joins the listener thread, waiting at most
    /// `LISTENER_JOIN_TIMEOUT` (10 seconds) for it to exit. A thread still running after that is
    /// detached with its code kept loaded, and an error is returned, so that a stuck listener
    /// cannot block the host's shutdown forever.
    ///
    /// In a process that inherited the listener through `fork()`, it returns an error at once
    /// and changes nothing: [`Self::clear_inherited_state`] handles that state.
    pub fn shutdown() -> io::Result<()> {
        let listener_mutex = MASTER_LISTENER.get_or_init(|| Mutex::new(None));
        let mut listener_guard = listener_mutex
            .lock()
            .map_err(|e| io::Error::other(format!("Failed to acquire listener lock: {}", e)))?;

        // Inherited across a fork: the thread does not exist here, and the bound files belong to
        // the parent, which still listens on them. Leave it all to `clear_inherited_state`.
        if listener_guard
            .as_ref()
            .is_some_and(|master| master.owner_pid != std::process::id())
        {
            return Err(io::Error::other(
                "The master listener belongs to the parent process; call clear_inherited_state",
            ));
        }

        if let Some(mut master) = listener_guard.take() {
            if let Some(tx) = master.shutdown_tx.take() {
                let _ = tx.send(());
            }

            let joined = master.thread_handle.take().map_or(Ok(()), |handle| {
                super::listener_shutdown::join_within(
                    handle,
                    super::listener_shutdown::LISTENER_JOIN_TIMEOUT,
                )
            });

            // Only here, never in `clear_inherited_state`: a forked child reaches that path
            // while the parent is still listening on these very files. Removing them while a
            // detached thread still listens is harmless: its bound socket stays valid.
            reap(&master.bound_files);
            joined?;

            info!("Master listener thread shut down successfully");
            Ok(())
        } else {
            Err(io::Error::other("No master listener is running"))
        }
    }

    /// Whether *this* process has a running master listener.
    ///
    /// A forked child inherits the state without the thread behind it, so the pid that started
    /// the listener is what makes this true - not the mere presence of inherited memory. That
    /// keeps the question answerable here instead of leaving every caller to pair it with a
    /// pid comparison of its own.
    pub fn is_active() -> bool {
        let listener_mutex = MASTER_LISTENER.get_or_init(|| Mutex::new(None));
        if let Ok(listener_guard) = listener_mutex.lock() {
            listener_guard
                .as_ref()
                .is_some_and(|master| master.owner_pid == std::process::id() && master.is_running())
        } else {
            false
        }
    }

    /// Remove the listener's files without touching the thread, for process exit.
    ///
    /// [`Self::shutdown`] is the orderly path, but it only runs if the SAPI runs PHP's module
    /// shutdown, and php-fpm's master does not: `fpm_pctl_exit()` calls `exit()` directly, so
    /// MSHUTDOWN never happens there and the socket would outlive every master. This is what
    /// an `atexit` handler calls instead.
    ///
    /// Deliberately minimal compared to `shutdown`. It does not signal or join the listener
    /// thread: at exit that thread may still be running, and joining from an exit handler could
    /// block for good. Unlinking the path while the thread still serves is harmless - the bound
    /// fd stays valid, only the name goes.
    pub fn reap_bound_files_at_exit() {
        let Some(listener_mutex) = MASTER_LISTENER.get() else {
            return;
        };
        // try_lock, never lock: an exit handler must not block on a thread that may be gone,
        // or on one that is mid-shutdown and about to reap these same files itself.
        let Ok(listener_guard) = listener_mutex.try_lock() else {
            return;
        };
        if let Some(master) = listener_guard.as_ref() {
            // A forked worker inherits the registration along with the parent's memory. Only
            // the process that bound these files may remove them.
            if master.owner_pid == std::process::id() {
                reap(&master.bound_files);
            }
        }
    }

    /// Clear inherited sidecar state after fork.
    ///
    /// # Safety
    /// Call in the child after fork, before starting threads. Inherited sidecar tasks
    /// and references to their state must not be used afterward.
    pub unsafe fn clear_inherited_state() -> io::Result<()> {
        crate::tracer::clear_inherited_state();
        unsafe { crate::service::telemetry::clear_inherited_state() };

        let listener_mutex = MASTER_LISTENER.get_or_init(|| Mutex::new(None));
        let mut listener_guard = listener_mutex
            .lock()
            .map_err(|e| io::Error::other(format!("Failed to acquire listener lock: {}", e)))?;

        if let Some(master) = listener_guard.take() {
            info!("Clearing inherited master listener state in child process");

            #[cfg(unix)]
            if let Some((listener_fd, identity)) = master.listener
                && file_identity(listener_fd) == Some(identity)
            {
                // SAFETY: `fork()` duplicated this fd into this process's fd table;
                // it refers to the same listening socket the parent's listener
                // thread (which does not exist here) still owns in the parent's own
                // fd table. Closing it here only drops this process's reference and
                // has no effect on the parent.
                unsafe {
                    libc::close(listener_fd);
                }
            }
            #[cfg(not(unix))]
            let _ = master;

            // Dropping the sender could wake the parent's inherited Tokio reactor.
            std::mem::forget(master);
        }

        Ok(())
    }
}

impl MasterListener {
    /// Whether the listener thread still runs: it only ends by itself if it fails to start, or its
    /// I/O driver does.
    fn is_running(&self) -> bool {
        self.thread_handle
            .as_ref()
            .is_some_and(|handle| !handle.is_finished())
    }
}

/// Accept connections for thread mode until shutdown. A failed accept ends neither the loop nor a
/// connection, as the host never starts another listener: it keeps its clients and retries.
async fn accept_socket_loop_thread(
    async_listener: AsyncFd<SeqpacketListener>,
    handler: Box<dyn Fn(SeqpacketConn)>,
    mut shutdown_rx: oneshot::Receiver<()>,
) -> io::Result<()> {
    let mut reported: Option<Instant> = None;
    loop {
        tokio::select! {
            _ = &mut shutdown_rx => {
                info!("Shutdown signal received in thread listener");
                break;
            }
            ready = async_listener.readable() => {
                match ready {
                    Ok(mut guard) => {
                        match guard.try_io(|inner| inner.get_ref().try_accept()) {
                            Ok(Ok(conn)) => {
                                handler(conn);
                            }
                            Ok(Err(e)) => {
                                // Out of descriptors, a client passing one still loses its
                                // connection meanwhile: its message cannot be received whole.
                                if reported.is_none_or(|at| {
                                    at.elapsed() >= crate::entry::ACCEPT_FAILURE_REPORT_INTERVAL
                                }) {
                                    reported = Some(Instant::now());
                                    crate::fd_limits::report_exhaustion(format_args!(
                                        "Failed to accept worker connection: {e}; retrying every \
                                         {:?}",
                                        crate::entry::ACCEPT_RETRY_DELAY
                                    ));
                                }
                                tokio::select! {
                                    _ = &mut shutdown_rx => {
                                        info!("Shutdown signal received in thread listener");
                                        break;
                                    }
                                    _ = tokio::time::sleep(crate::entry::ACCEPT_RETRY_DELAY) => {}
                                }
                            }
                            Err(_would_block) => continue,
                        }
                    }
                    Err(e) => {
                        return Err(io::Error::new(e.kind(), format!("IPC listener error: {e}")));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Run async work on the listener thread. Separate Tokio runtime workers can remain visible to
/// LSan/ASAN at process exit. Any blocking-pool threads use the privilege-drop callback below.
fn run_listener(
    listener: SeqpacketListener,
    _config: Config,
    shutdown_rx: oneshot::Receiver<()>,
) -> io::Result<()> {
    info!("Listener thread running, entering IPC server loop");

    let cancel = || {};
    let authorizer = ConnectionAuthorizer::for_in_process_listener();
    let loop_config = MainLoopConfig {
        enable_ctrl_c_handler: false,
        external_shutdown_rx: None,
        init_shm_eagerly: false,
        authorizer,
        drain_only_own_process: true,
        enable_cdn_fetching: false,
        allow_liveness_watch: false,
        exit_on_failure: false,
    };

    let runtime = tokio::runtime::Builder::new_current_thread()
        .on_thread_start(drop_thread_privileges_if_known)
        .enable_all()
        .build()
        .map_err(|e| io::Error::other(format!("Failed building tokio runtime: {}", e)))?;

    // into_async_listener() requires a Tokio reactor context, so it must be
    // called inside block_on rather than before the runtime is built.
    runtime
        .block_on(async {
            let async_listener = listener.into_async_listener()?;
            crate::entry::main_loop(
                move |handler| accept_socket_loop_thread(async_listener, handler, shutdown_rx),
                Arc::new(cancel),
                loop_config,
            )
            .await
        })
        .map_err(|e| io::Error::other(format!("Thread listener failed: {}", e)))?;

    info!("Listener thread exiting");
    Ok(())
}

/// Connect to the master listener as a worker.
pub fn connect_to_master(pid: i32) -> io::Result<Box<SidecarTransport>> {
    info!("Connecting to master listener (PID {})", pid);

    #[cfg(target_os = "linux")]
    let liaison = AbstractUnixSocketLiaison::ipc_for_pid(pid as u32);
    #[cfg(not(target_os = "linux"))]
    let liaison = SharedDirLiaison::ipc_for_pid(pid as u32);

    let conn = liaison
        .connect_to_server()
        .map_err(|e| io::Error::other(format!("Failed to connect to master listener: {}", e)))?;
    let mut transport = SidecarTransport::from(conn);
    // A master out of descriptors leaves the connection in its backlog: calls time out meanwhile.
    transport.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT))?;
    transport.set_read_timeout(Some(CLIENT_READ_TIMEOUT))?;

    crate::use_thread_sidecar_shm_namespace(Some(pid as u32));
    info!("Successfully connected to master listener");
    Ok(Box::new(transport))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::test_util::{is_rerun, lowest_free_fd, rerun, set_soft_nofile};
    use std::os::unix::io::AsRawFd;
    use std::time::{Duration, Instant};

    const TEST: &str = "setup::thread_listener::tests::\
                        a_thread_listener_out_of_descriptors_keeps_its_clients_and_accepts_again";
    const STALLED_FLUSH_TEST: &str =
        "setup::thread_listener::tests::a_flush_cut_short_by_a_stalled_agent_stops_the_watchdog";
    const EARLY_FAILURE_TEST: &str =
        "setup::thread_listener::tests::an_early_startup_failure_clears_registration";
    const FORKING_TEST: &str =
        "setup::thread_listener::tests::a_thread_listener_leaves_no_fd_directory_to_forks";
    const REUSED_NUMBER_TEST: &str = "setup::thread_listener::tests::\
                                      forks_close_the_registered_number_only_while_it_is_the_listener";
    const FULL_MASTER_TEST: &str = "setup::thread_listener::tests::\
                                    a_worker_connecting_to_a_master_out_of_descriptors_times_out";
    const INHERITED_LISTENER_TEST: &str =
        "setup::thread_listener::tests::shutdown_leaves_a_listener_inherited_from_the_parent";
    /// The pid of the master a re-run of [`FULL_MASTER_TEST`] connects to as a worker.
    const MASTER_PID: &str = "_DD_TEST_MASTER_PID";

    /// Reports to the test from its re-run process.
    fn say(line: &str) {
        let line = format!("{line}\n");
        // SAFETY: writes a live buffer to stdout, which needs no new descriptor.
        unsafe { libc::write(1, line.as_ptr().cast(), line.len()) };
    }

    /// The only listening socket of this process.
    fn listening_socket() -> RawFd {
        let listening = |fd: RawFd| {
            let mut accepting: libc::c_int = 0;
            let mut len = size_of::<libc::c_int>() as libc::socklen_t;
            // SAFETY: getsockopt only writes `accepting` and `len`.
            let rc = unsafe {
                libc::getsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_ACCEPTCONN,
                    (&raw mut accepting).cast(),
                    &mut len,
                )
            };
            rc == 0 && accepting != 0
        };
        let mut found = (0..1024).filter(|&fd| listening(fd));
        let fd = found.next().expect("no listening socket");
        assert_eq!(found.next(), None, "more than one listening socket");
        fd
    }

    /// The descriptor of this process reading /proc/`pid`/fd, if any.
    fn fd_directory_of(pid: u32) -> Option<RawFd> {
        // Listed first: the listing's own descriptor, which reads /proc/self/fd too, is closed by
        // the time the others are probed.
        let fds: Vec<RawFd> = std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(|fd| fd.ok()?.file_name().to_str()?.parse().ok())
            .collect();
        let directory = std::path::PathBuf::from(format!("/proc/{pid}/fd"));
        fds.into_iter().find(|fd| {
            std::fs::read_link(format!("/proc/self/fd/{fd}")).is_ok_and(|t| t == directory)
        })
    }

    /// An in-process listener out of descriptors must never end its host, a PHP-FPM master that
    /// never starts another one, nor drop its clients: it keeps serving them, keeps its name and
    /// registration, and accepts the waiting connection once a descriptor frees up. Only
    /// `shutdown` ends it, joining its thread.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_thread_listener_out_of_descriptors_keeps_its_clients_and_accepts_again() {
        use std::io::{BufRead, BufReader, Write};

        if is_rerun(TEST) {
            host_a_listener_out_of_descriptors();
        }
        let mut host = rerun(TEST)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = host.id();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(60));
            // SAFETY: only signals the host, should it hang.
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        });
        let mut to_host = host.stdin.take().unwrap();
        let mut lines = BufReader::new(host.stdout.take().unwrap())
            .lines()
            .map_while(Result::ok);
        assert!(
            lines.by_ref().any(|line| line == "READY"),
            "the listener host did not start"
        );
        let name = AbstractUnixSocketLiaison::ipc_for_pid(pid);
        // Queued, but the listener has no descriptor left to accept it with.
        let queued =
            SeqpacketConn::connect_abstract(name.path().as_os_str().as_encoded_bytes()).unwrap();
        writeln!(to_host, "QUEUED").unwrap();
        assert_eq!(
            lines.find(|line| line.starts_with("served=")).as_deref(),
            Some("served=true registered=true name_held=true fd_breakdown=true"),
            "while out of descriptors"
        );
        let mut queued = SidecarTransport::from(queued);
        queued
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let accepted = crate::service::blocking::ping(&mut queued);
        writeln!(to_host, "PINGED").unwrap();
        assert_eq!(
            lines
                .find(|line| line.starts_with("restart_refused="))
                .as_deref(),
            Some("restart_refused=true shut_down=true listener_threads=0"),
            "after the descriptors freed up"
        );
        assert!(
            accepted.is_ok(),
            "the waiting connection was not accepted: {accepted:?}"
        );
        assert_eq!(
            host.wait().unwrap().code(),
            Some(0),
            "the host process did not stay up"
        );
    }

    /// A worker connecting to a master out of descriptors waits in its backlog: its calls time out
    /// as on a subprocess sidecar, rather than waiting until a descriptor frees up.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_worker_connecting_to_a_master_out_of_descriptors_times_out() {
        use std::io::{BufRead, BufReader, Write};

        if is_rerun(FULL_MASTER_TEST) {
            match std::env::var(MASTER_PID) {
                Ok(master) => ping_the_master(master.parse().unwrap()),
                Err(_) => host_a_master_out_of_descriptors(),
            }
        }
        let mut host = rerun(FULL_MASTER_TEST)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = host.id();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(60));
            // SAFETY: only signals the host, should it hang.
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        });
        let mut to_host = host.stdin.take().unwrap();
        let mut lines = BufReader::new(host.stdout.take().unwrap())
            .lines()
            .map_while(Result::ok);
        assert!(
            lines.by_ref().any(|line| line == "READY"),
            "the master never ran out of descriptors"
        );
        let mut worker = rerun(FULL_MASTER_TEST)
            .env(MASTER_PID, pid.to_string())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let bound = CLIENT_READ_TIMEOUT + Duration::from_secs(3);
        let started = Instant::now();
        while worker.try_wait().unwrap().is_none() && started.elapsed() < bound {
            std::thread::sleep(Duration::from_millis(50));
        }
        let waited = started.elapsed();
        let finished = worker.try_wait().unwrap().is_some();
        if !finished {
            let _ = worker.kill();
        }
        writeln!(to_host, "DONE").unwrap();
        let report =
            String::from_utf8_lossy(&worker.wait_with_output().unwrap().stdout).into_owned();
        assert_eq!(
            host.wait().unwrap().code(),
            Some(0),
            "the master did not stay up"
        );
        assert!(
            finished,
            "the worker still waited for a reply after {waited:?}"
        );
        assert!(
            report
                .lines()
                .any(|line| line.starts_with("answered=false")),
            "the worker was answered: {report}"
        );
    }

    /// The re-run test process: a master that runs out of descriptors once its listener serves.
    fn host_a_master_out_of_descriptors() -> ! {
        MasterListener::start(crate::config::FromEnv::config()).unwrap();
        let mut transport = connect_to_master(std::process::id() as i32).unwrap();
        crate::service::blocking::ping(&mut transport).unwrap();
        let soft = set_soft_nofile(lowest_free_fd() as libc::rlim_t);
        say("READY");
        wait_for("DONE");
        set_soft_nofile(soft);
        // Bypass the test harness, and the listener thread.
        unsafe { libc::_exit(0) }
    }

    /// The re-run test process: a worker of `master`, as connect_to_master makes it.
    fn ping_the_master(master: i32) -> ! {
        let mut transport = connect_to_master(master).unwrap();
        let answered = crate::service::blocking::ping(&mut transport);
        say(&format!("answered={} ({answered:?})", answered.is_ok()));
        // SAFETY: leaves with the report written.
        unsafe { libc::_exit(0) }
    }

    /// Reads a line from stdin, which needs no new descriptor.
    fn wait_for(line: &str) {
        let mut read = Vec::new();
        let mut byte = 0u8;
        // SAFETY: reads one byte at a time into a live buffer.
        while unsafe { libc::read(0, (&raw mut byte).cast(), 1) } == 1 {
            if byte == b'\n' {
                if read == line.as_bytes() {
                    return;
                }
                read.clear();
            } else {
                read.push(byte);
            }
        }
        panic!("stdin closed before {line:?}");
    }

    /// The re-run test process: a PHP-FPM master with a listener that runs out of descriptors.
    fn host_a_listener_out_of_descriptors() -> ! {
        let pid = std::process::id();
        let log = std::env::temp_dir().join(format!("libdatadog-exhausted-listener.{pid}.log"));
        // SAFETY: the test harness only waits for this test meanwhile, reading no environment.
        unsafe {
            std::env::set_var(
                "_DD_DEBUG_SIDECAR_LOG_METHOD",
                format!("file://{}", log.display()),
            );
            std::env::set_var("_DD_DEBUG_SIDECAR_LOG_LEVEL", "error");
        }
        crate::log::enable_logging().unwrap();
        let config = crate::config::FromEnv::config();
        MasterListener::start(config.clone()).unwrap();
        let mut transport = connect_to_master(pid as i32).unwrap();
        transport
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        crate::service::blocking::ping(&mut transport).unwrap();

        // No free slot below the limit, which poll() needs to be above zero.
        let soft = set_soft_nofile(lowest_free_fd() as libc::rlim_t);
        say("READY");
        wait_for("QUEUED");
        // The listener tries to accept the queued connection meanwhile.
        std::thread::sleep(Duration::from_secs(1));
        let served = crate::service::blocking::ping(&mut transport).is_ok();
        let registered = MasterListener::is_active();
        set_soft_nofile(soft);
        let name = AbstractUnixSocketLiaison::ipc_for_pid(pid);
        let name_held =
            SeqpacketListener::bind_abstract(name.path().as_os_str().as_encoded_bytes()).is_err();
        let report = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_file(&log);
        let fd_breakdown =
            report.contains("Failed to accept worker connection") && report.contains("(memfd=");
        say(&format!(
            "served={served} registered={registered} name_held={name_held} \
             fd_breakdown={fd_breakdown}"
        ));
        wait_for("PINGED");
        let restart_refused = MasterListener::start(config).is_err();
        // Shutdown drains the connections of this process.
        drop(transport);
        let shut_down = MasterListener::shutdown().is_ok();
        let listener_threads = || {
            std::fs::read_dir("/proc/self/task")
                .unwrap()
                .flatten()
                .filter(|task| {
                    std::fs::read_to_string(task.path().join("comm"))
                        .is_ok_and(|name| name.trim_end() == "ddtrace-sidecar")
                })
                .count()
        };
        // The kernel still lists a joined thread for a moment.
        let joined = Instant::now();
        while listener_threads() > 0 && joined.elapsed() < Duration::from_secs(1) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let listener_threads = listener_threads();
        say(&format!(
            "restart_refused={restart_refused} shut_down={shut_down} \
             listener_threads={listener_threads}"
        ));
        // Bypass the test harness.
        unsafe { libc::_exit(0) }
    }

    /// A PHP-FPM master, often root, forks its workers while its listener serves: they must not
    /// inherit a descriptor reading its /proc/self/fd.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_thread_listener_leaves_no_fd_directory_to_forks() {
        if is_rerun(FORKING_TEST) {
            host_a_forking_listener();
        }
        let output = rerun(FORKING_TEST)
            .stdout(std::process::Stdio::piped())
            .output()
            .unwrap();
        let output = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            output.lines().find(|line| line.starts_with("held=")),
            Some("held=None inherited=false"),
            "host output: {output}"
        );
    }

    /// The re-run test process: a PHP-FPM master forking a worker while its listener serves.
    fn host_a_forking_listener() -> ! {
        let pid = std::process::id();
        MasterListener::start(crate::config::FromEnv::config()).unwrap();
        let mut transport = connect_to_master(pid as i32).unwrap();
        transport
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        // Served: main_loop is past its startup.
        crate::service::blocking::ping(&mut transport).unwrap();
        let held = fd_directory_of(pid);
        // SAFETY: the forked child only clears the inherited state, probes and leaves.
        let inherited = match unsafe { libc::fork() } {
            0 => unsafe {
                let _ = MasterListener::clear_inherited_state();
                libc::_exit(i32::from(fd_directory_of(pid).is_some()))
            },
            child => {
                let mut status = 0;
                // SAFETY: waits for our own child.
                unsafe { libc::waitpid(child, &mut status, 0) };
                !(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0)
            }
        };
        say(&format!("held={held:?} inherited={inherited}"));
        // Bypass the test harness, and the listener thread.
        unsafe { libc::_exit(0) }
    }

    /// Once an in-process listener failed, a stalled agent cuts the flush short. The watchdog must
    /// stop all the same: its thread outlives the listener's runtime, and would abort the host.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_flush_cut_short_by_a_stalled_agent_stops_the_watchdog() {
        if is_rerun(STALLED_FLUSH_TEST) {
            host_a_listener_failing_with_a_stalled_agent();
        }
        let output = rerun(STALLED_FLUSH_TEST)
            .stdout(std::process::Stdio::piped())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            stdout.lines().find(|line| line.starts_with("cut_short=")),
            Some("cut_short=true watchdog_stopped=true"),
            "host status {:?}",
            output.status
        );
        assert_eq!(
            output.status.code(),
            Some(0),
            "the host process did not stay up"
        );
    }

    /// The re-run test process: a host whose listener fails, as only an in-process one that is
    /// not out of descriptors does, while a trace is sent to an agent that never answers.
    fn host_a_listener_failing_with_a_stalled_agent() -> ! {
        use crate::service::{InstanceId, SerializedTracerHeaderTags, SessionConfig, blocking};
        use libdd_trace_utils::msgpack_encoder::v04::to_vec_from_v04;
        use libdd_trace_utils::test_utils::create_test_no_alloc_span;
        use libdd_trace_utils::trace_utils::TracerHeaderTags;
        use libdd_types::Endpoint;

        let agent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", agent.local_addr().unwrap());
        let (connected, sending) = std::sync::mpsc::channel();
        // Holds the first connection without ever answering it, nor accepting any other.
        std::thread::spawn(move || {
            let _held = agent.accept();
            let _ = connected.send(());
            loop {
                std::thread::park();
            }
        });
        let name = format!("libdatadog/stalled-flush.{}.sock", std::process::id());
        let (fail, failed) = oneshot::channel::<()>();
        let listener = std::thread::spawn({
            let name = name.clone();
            move || {
                let acquire = move || {
                    let listener = SeqpacketListener::bind_abstract(name.as_bytes())?;
                    let async_listener = listener.into_async_listener()?;
                    let serve = move |handler: Box<dyn Fn(SeqpacketConn)>| async move {
                        let mut failed = failed;
                        loop {
                            tokio::select! {
                                _ = &mut failed => return Err(io::Error::other("failed")),
                                ready = async_listener.readable() => {
                                    if let Ok(mut guard) = ready
                                        && let Ok(Ok(conn)) =
                                            guard.try_io(|inner| inner.get_ref().try_accept())
                                    {
                                        handler(conn);
                                    }
                                }
                            }
                        }
                    };
                    Ok((serve, || {}))
                };
                // As in thread mode.
                let loop_config = MainLoopConfig {
                    enable_ctrl_c_handler: false,
                    init_shm_eagerly: false,
                    authorizer: ConnectionAuthorizer::for_in_process_listener(),
                    drain_only_own_process: true,
                    enable_cdn_fetching: false,
                    allow_liveness_watch: false,
                    exit_on_failure: false,
                    ..Default::default()
                };
                let _ = crate::entry::enter_listener_loop_with_config(acquire, loop_config);
            }
        });
        let started = Instant::now();
        let conn = loop {
            match SeqpacketConn::connect_abstract(name.as_bytes()) {
                Ok(conn) => break conn,
                Err(_) if started.elapsed() < Duration::from_secs(10) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("the listener did not start: {e}"),
            }
        };
        let mut transport = SidecarTransport::from(conn);
        transport
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        blocking::set_connection_config(
            &mut transport,
            InstanceId::new("session", "runtime"),
            SessionConfig {
                endpoint: Endpoint::from_url(url.parse().unwrap()),
                flush_interval: Duration::from_millis(100),
                ..SessionConfig::for_test()
            },
        )
        .unwrap();
        let headers = SerializedTracerHeaderTags::try_from(TracerHeaderTags {
            lang: "php",
            ..Default::default()
        })
        .unwrap();
        let trace = to_vec_from_v04(&[vec![create_test_no_alloc_span(1, 2, 0, 3, true)]]);
        blocking::send_trace_v04_bytes(&mut transport, trace, headers).unwrap();
        sending
            .recv_timeout(Duration::from_secs(10))
            .expect("the trace was not sent");

        let failing = Instant::now();
        fail.send(()).unwrap();
        while !listener.is_finished() && failing.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(100));
        }
        let cut_short =
            listener.is_finished() && failing.elapsed() >= crate::entry::FAILED_FLUSH_TIMEOUT;
        // Its thread aborts the process unless the watchdog saw the shutdown.
        let watchdog_running = || {
            std::fs::read_dir("/proc/self/task")
                .unwrap()
                .flatten()
                .any(|task| {
                    std::fs::read_to_string(task.path().join("comm"))
                        .is_ok_and(|name| name.trim_end() == "dd-watchdog")
                })
        };
        while watchdog_running() && failing.elapsed() < Duration::from_secs(45) {
            std::thread::sleep(Duration::from_millis(100));
        }
        say(&format!(
            "cut_short={cut_short} watchdog_stopped={}",
            !watchdog_running()
        ));
        // Bypass the test harness, and the threads left.
        unsafe { libc::_exit(0) }
    }

    /// A forked worker closes the inherited listener, which would keep the name bound. If that
    /// number refers to another file by then, as when the listener closed before its registration
    /// changed, the worker must leave that file alone.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn forks_close_the_registered_number_only_while_it_is_the_listener() {
        if is_rerun(REUSED_NUMBER_TEST) {
            let pid = std::process::id();
            MasterListener::start(crate::config::FromEnv::config()).unwrap();
            // Answered once the listener thread took the number over, which it would fail to do
            // once the number refers to another file.
            let mut transport = connect_to_master(pid as i32).unwrap();
            crate::service::blocking::ping(&mut transport).unwrap();
            let listener_fd = listening_socket();
            let name = AbstractUnixSocketLiaison::ipc_for_pid(pid);
            let name = name.path().as_os_str().as_encoded_bytes();
            // SAFETY: the forked child only clears the inherited state, probes and leaves.
            let fork_closes_the_listener = |probe: &dyn Fn() -> bool| match unsafe { libc::fork() }
            {
                0 => unsafe {
                    let _ = MasterListener::clear_inherited_state();
                    libc::_exit(i32::from(!probe()))
                },
                child => {
                    let mut status = 0;
                    // SAFETY: waits for our own child.
                    unsafe { libc::waitpid(child, &mut status, 0) };
                    libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0
                }
            };
            // The child holds no copy of the listener: only the parent's still holds the name.
            let listener_closed = fork_closes_the_listener(&|| {
                // SAFETY: F_GETFD only probes the descriptor number.
                unsafe { libc::fcntl(listener_fd, libc::F_GETFD) == -1 }
            });
            // The number of the listener, now another file.
            let file = std::fs::File::open("/dev/null").unwrap();
            // SAFETY: dup2 makes the number refer to /dev/null, closing the listener here.
            assert_eq!(
                unsafe { libc::dup2(file.as_raw_fd(), listener_fd) },
                listener_fd
            );
            let name_freed = SeqpacketListener::bind_abstract(name).is_ok();
            let other_file_kept = fork_closes_the_listener(&|| {
                // SAFETY: F_GETFD only probes the descriptor number.
                unsafe { libc::fcntl(listener_fd, libc::F_GETFD) != -1 }
            });
            let cleared = listener_closed && name_freed && other_file_kept;
            if !cleared {
                say(&format!(
                    "listener_closed={listener_closed} name_freed={name_freed} \
                     other_file_kept={other_file_kept}"
                ));
            }
            // SAFETY: exits directly with pass/fail status, bypassing the listener thread.
            unsafe { libc::_exit(if cleared { 0 } else { 1 }) }
        }
        let output = rerun(REUSED_NUMBER_TEST)
            .stdout(std::process::Stdio::piped())
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    /// If the listener thread fails before it accepts anything, as when building its runtime runs
    /// into `EMFILE`, `is_active()` must turn false and a restart work, and forks must not close
    /// the number of the closed listener, reused by another file.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn an_early_startup_failure_clears_registration() {
        if is_rerun(EARLY_FAILURE_TEST) {
            let config = crate::config::FromEnv::config();
            // The number the listener takes: room for it only, not for the runtime of its thread.
            let listener_fd = lowest_free_fd();
            let soft = set_soft_nofile(listener_fd as libc::rlim_t + 1);
            MasterListener::start(config.clone()).unwrap();
            let started = Instant::now();
            while MasterListener::is_active() && started.elapsed() < Duration::from_secs(10) {
                std::thread::sleep(Duration::from_millis(10));
            }
            set_soft_nofile(soft);
            let inactive = !MasterListener::is_active();
            // The number of the closed listener, now another file.
            let file = std::fs::File::open("/dev/null").unwrap();
            // SAFETY: dup2 makes the free number refer to /dev/null.
            assert_eq!(
                unsafe { libc::dup2(file.as_raw_fd(), listener_fd) },
                listener_fd
            );
            // SAFETY: the forked child only clears the inherited state, probes and leaves.
            let reused_fd_kept = match unsafe { libc::fork() } {
                0 => unsafe {
                    let _ = MasterListener::clear_inherited_state();
                    libc::_exit(i32::from(libc::fcntl(listener_fd, libc::F_GETFD) == -1))
                },
                child => {
                    let mut status = 0;
                    // SAFETY: waits for our own child.
                    unsafe { libc::waitpid(child, &mut status, 0) };
                    libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0
                }
            };
            let restarted = MasterListener::start(config).is_ok();
            let cleared = inactive && reused_fd_kept && restarted;
            // SAFETY: exits directly with pass/fail status.
            unsafe { libc::_exit(if cleared { 0 } else { 1 }) }
        }
        let status = rerun(EARLY_FAILURE_TEST).status().unwrap();
        assert_eq!(status.code(), Some(0));
    }

    /// A forked child inherits the parent's `MasterListener`, whose thread does not exist in the
    /// child and whose bound files the parent still listens on. Its `shutdown()` must leave them.
    /// In a process of its own: the fake registration stays in `MASTER_LISTENER`, which other
    /// tests of this crate use.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn shutdown_leaves_a_listener_inherited_from_the_parent() {
        if is_rerun(INHERITED_LISTENER_TEST) {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("parent.sock");
            std::fs::write(&socket, b"").unwrap();
            // Stands in for the parent's thread: from the child, it never finishes.
            let (_release, blocked) = std::sync::mpsc::channel::<()>();
            let thread = std::thread::spawn(move || {
                let _ = blocked.recv();
            });
            *MASTER_LISTENER
                .get_or_init(|| Mutex::new(None))
                .lock()
                .unwrap() = Some(MasterListener {
                shutdown_tx: None,
                thread_handle: Some(thread),
                listener: None,
                bound_files: vec![socket.clone()],
                owner_pid: std::process::id().wrapping_add(1),
            });

            let started = Instant::now();
            let refused = MasterListener::shutdown().is_err();
            let returned_at_once = started.elapsed() < Duration::from_secs(1);
            let files_kept = socket.exists();
            // `_exit` skips destructors.
            drop(dir);
            if !(refused && returned_at_once && files_kept) {
                say(&format!(
                    "refused={refused} returned_at_once={returned_at_once} files_kept={files_kept}"
                ));
            }
            // SAFETY: exits directly with pass/fail status, leaving the blocked thread behind.
            unsafe {
                libc::_exit(if refused && returned_at_once && files_kept {
                    0
                } else {
                    1
                })
            }
        }
        let output = rerun(INHERITED_LISTENER_TEST)
            .stdout(std::process::Stdio::piped())
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}
