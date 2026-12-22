// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use anyhow::Context;
use crossbeam_utils::atomic::AtomicCell;
#[cfg(target_os = "linux")]
use spawn_worker::read_pt_interp_self;
use spawn_worker::{Entrypoint, Stdio, entrypoint};
use std::fs::File;
use std::future::Future;
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant as TokioInstant;
use tokio_util::sync::CancellationToken;

use crate::auth::{ConnectionAuthorizer, Decision};
use crate::service::SidecarServer;
use crate::service::blocking::SidecarTransport;

use crate::setup::{self, IpcClient, IpcServer, Liaison};

use crate::config::{self, Config};
use crate::self_telemetry::self_telemetry;
use crate::service::{init_telemetry_sender, telemetry_action_receiver_task};
use crate::watchdog::Watchdog;
use crate::{ddog_daemon_entry_point, setup_daemon_process};

#[cfg(test)]
tokio::task_local! {
    static SIMULATED_STARTUP_DELAY: Duration;
}

/// How long a sidecar may take to shut down once it must exit: draining waits for every client,
/// including ones not stopped along with the sidecar, like CLI workers.
pub(crate) const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(10);

/// Flush budget once the listener failed: short, as the usual cause of a full descriptor table,
/// a stalled agent, would otherwise keep the dying sidecar around.
pub(crate) const FAILED_FLUSH_TIMEOUT: Duration = Duration::from_secs(5);

/// How long an accept loop waits after a failed accept: at a full descriptor table accept fails
/// even with nothing queued, so retrying at once would spin. A freed slot is used within that.
#[cfg(unix)]
pub(crate) const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);

/// A failing accept loop reports at most this often: each report scans the descriptor table.
#[cfg(unix)]
pub(crate) const ACCEPT_FAILURE_REPORT_INTERVAL: Duration = Duration::from_secs(10);

/// Exits the process after [`SHUTDOWN_DEADLINE`] unless it ends by itself first. A plain thread,
/// so that it fires even if the runtime is stuck.
pub(crate) fn exit_after_deadline(cause: &'static str) {
    let spawned = std::thread::Builder::new()
        .name("ddog-shutdown-deadline".to_owned())
        .spawn(move || {
            std::thread::sleep(SHUTDOWN_DEADLINE);
            // Logged by a thread of its own, given a moment: logging blocks if its destination
            // stalls, like a pipe nobody reads.
            let _ = std::thread::Builder::new().spawn(move || {
                tracing::warn!(
                    "Shutdown still incomplete {SHUTDOWN_DEADLINE:?} after {cause}, exiting"
                );
            });
            std::thread::sleep(Duration::from_millis(100));
            // _exit: atexit handlers would race the threads still running.
            #[cfg(unix)]
            unsafe {
                libc::_exit(1)
            }
            #[cfg(not(unix))]
            std::process::exit(1)
        });
    if let Err(e) = spawned {
        tracing::error!("Could not arm the shutdown deadline: {e}");
    }
}

/// Configuration for main_loop behavior
pub struct MainLoopConfig {
    pub enable_ctrl_c_handler: bool,
    pub external_shutdown_rx: Option<oneshot::Receiver<()>>,
    /// Set to false for Unix thread mode: authenticate and adopt the first worker's
    /// identity before initializing SHM.
    pub init_shm_eagerly: bool,
    /// Decides which peers may be served. The default expects an out-of-process sidecar
    /// spawned by a PHP process; in-process listeners must supply
    /// [`ConnectionAuthorizer::for_in_process_listener`] instead.
    pub authorizer: ConnectionAuthorizer,
    /// Whether shutdown waits only for the connections of this process. An in-process listener
    /// must not hold up the exit of its host for the connections of other processes, like forked
    /// children: these lose their connection and reconnect to a listener of their own.
    pub drain_only_own_process: bool,
    /// Whether connections may register a CDN source, causing this process to poll over HTTP.
    /// In-process listeners set this to false so applications open no CDN connections;
    /// their registration messages are ignored without starting a fetcher.
    pub enable_cdn_fetching: bool,
    /// Whether connections may register liveness pipes that outlive the connection.
    /// In-process listeners must disable this: worker-supplied descriptors would otherwise
    /// accumulate in the potentially privileged host's shared file descriptor table.
    pub allow_liveness_watch: bool,
    /// Whether a listener failure, e.g. out of descriptors, ends the process: it then arms the
    /// shutdown deadline. Either way the clients are closed rather than drained. In-process
    /// listeners must keep their host process alive.
    pub exit_on_failure: bool,
}

impl Default for MainLoopConfig {
    fn default() -> Self {
        Self {
            enable_ctrl_c_handler: true,
            external_shutdown_rx: None,
            init_shm_eagerly: true,
            authorizer: ConnectionAuthorizer::for_spawned_sidecar(),
            drain_only_own_process: false,
            enable_cdn_fetching: true,
            allow_liveness_watch: true,
            exit_on_failure: true,
        }
    }
}

pub async fn main_loop<L, C, Fut>(
    listener: L,
    cancel: Arc<C>,
    loop_config: MainLoopConfig,
) -> io::Result<()>
where
    L: FnOnce(Box<dyn Fn(IpcClient)>) -> Fut,
    Fut: Future<Output = io::Result<()>>,
    C: Fn() + Sync + Send + 'static,
{
    let config = Config::get();

    if let Some(shutdown_rx) = loop_config.external_shutdown_rx {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let _ = shutdown_rx.await;
            tracing::info!("External shutdown signal received");
            cancel();
        });
    }

    if loop_config.enable_ctrl_c_handler {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            if let Err(err) = tokio::signal::ctrl_c().await {
                tracing::error!("Error setting up signal handler {}", err);
            }
            tracing::info!("Received Ctrl-C Signal, shutting down");
            cancel();
        });
    }

    let (watchdog_shutdown_tx, watchdog_shutdown_rx) = mpsc::channel::<()>(1);
    let mut watchdog = Watchdog::from_receiver(watchdog_shutdown_rx);
    if config.max_memory != 0 {
        watchdog.max_memory_usage_bytes = config.max_memory;
    }

    let server = SidecarServer::new(watchdog.max_memory_usage_bytes)
        .with_cdn_fetching(loop_config.enable_cdn_fetching)
        .with_liveness_watch(loop_config.allow_liveness_watch);
    if loop_config.init_shm_eagerly {
        server.shm_limiters();
    }
    // Initialize telemetry synchronously so both the in-process helper and FFI callers can enqueue
    // actions before the receiver task gets its first poll.
    let (in_process_telemetry, telemetry_rx) = init_telemetry_sender();

    #[cfg(unix)]
    let server = server.with_appsec_telemetry(in_process_telemetry.clone());

    #[cfg(unix)]
    if let Some(appsec_config) = config.appsec_config.as_ref() {
        server.ensure_appsec_started(appsec_config).await;
    }

    #[cfg(not(unix))]
    drop(in_process_telemetry);

    tokio::spawn(telemetry_action_receiver_task(server.clone(), telemetry_rx));

    let (shutdown_complete_tx, mut shutdown_complete_rx) = mpsc::channel::<()>(1);

    let watchdog_handle = watchdog.spawn_watchdog(server.clone());
    let telemetry_handle = self_telemetry(server.clone(), watchdog_handle.clone());

    #[cfg(test)]
    if let Ok(delay) = SIMULATED_STARTUP_DELAY.try_with(|delay| *delay) {
        tokio::time::sleep(delay).await;
    }

    // Start the idle clock only once the listener can accept: an idle shutdown during setup
    // drops the connection the spawning process has already queued.
    let connections = Arc::new(ConnectionActivity::default());
    let max_idle_linger_time = config.idle_linger_time;
    let idle_shutdown = tokio::spawn({
        let cancel = cancel.clone();
        let connections = connections.clone();
        async move {
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;

                if connections.is_idle_for(max_idle_linger_time) {
                    cancel();
                    tracing::info!("No active connections - shutting down");
                    break;
                }
            }
        }
    });

    let authorizer = loop_config.authorizer;
    let drain_only_own_process = loop_config.drain_only_own_process;
    #[cfg(unix)]
    let defer_shm_init = !loop_config.init_shm_eagerly;
    // Closed on failure rather than drained, so that they reconnect to a fresh listener.
    let close_clients = CancellationToken::new();
    let listener_result = listener(Box::new({
        let shutdown_complete_tx = shutdown_complete_tx.clone();
        let server = server.clone();
        let close_clients = close_clients.clone();
        move |socket| {
            let peer = match socket.peer_credentials() {
                Ok(peer) => peer,
                Err(e) => {
                    tracing::warn!(
                        "IPC: rejected connection with unreadable peer credentials: {e}"
                    );
                    return;
                }
            };
            let decision = authorizer.authorize(&peer);
            authorizer.log_denied(&peer, decision);
            if decision == Decision::Deny {
                return;
            }
            #[cfg(unix)]
            if defer_shm_init {
                setup::thread_listener::initialize_worker(&peer);
                server.shm_limiters();
            }

            let connection = connections.accept();
            tracing::info!("connection accepted");

            let server = server.clone();
            // Connections not holding a sender are dropped with the runtime, once the drained
            // ones are done.
            let shutdown_complete_tx = (!drain_only_own_process || peer.pid == std::process::id())
                .then(|| shutdown_complete_tx.clone());
            let close_clients = close_clients.clone();
            tokio::spawn(async move {
                tokio::select! {
                    _ = server.accept_connection(socket) => {}
                    _ = close_clients.cancelled() => {}
                }
                drop(connection);
                tracing::info!("connection closed");

                // Once all tx/senders are dropped the receiver will complete
                drop(shutdown_complete_tx);
            });
        }
    }))
    .await;
    // The listener can also end on a signal or an error: an idle check left running would only
    // log a stray "No active connections" later.
    idle_shutdown.abort();
    let failed = listener_result.is_err();
    if let Err(e) = &listener_result {
        if loop_config.exit_on_failure {
            exit_after_deadline("the listener failed");
        }
        close_clients.cancel();
        // After the handover: scanning the descriptors takes a while with a raised limit.
        let outcome = if loop_config.exit_on_failure {
            "this sidecar shuts down, its clients reconnect to a fresh one"
        } else {
            "the listener closes, its clients reconnect"
        };
        crate::fd_limits::report_exhaustion(format_args!("{e}; {outcome}"));
    }

    // Wait for the drained connections independently of the watchdog. Outgoing work can
    // still hold substantial memory after the listener and the last client have closed.
    drop(shutdown_complete_tx);
    shutdown_complete_rx.recv().await;

    let flush = async {
        server.shutdown();
        // First: a stalled agent may cut the flush short.
        #[cfg(unix)]
        server.shutdown_appsec().await;
        _ = server.trace_flusher.join().await;
        drop(watchdog_shutdown_tx);
        _ = telemetry_handle.await;
    };
    if !failed {
        flush.await;
    } else if tokio::time::timeout(FAILED_FLUSH_TIMEOUT, flush)
        .await
        .is_err()
    {
        tracing::warn!("Flush incomplete {FAILED_FLUSH_TIMEOUT:?} after the listener failed");
    }
    // A flush cut short dropped the sender before the watchdog could see it, which needs this
    // runtime: its thread outlives an in-process listener's, and would abort the host.
    watchdog_handle.wait_for_shutdown().await;

    listener_result
}

struct ConnectionActivity {
    active: AtomicUsize,
    last_change: AtomicCell<TokioInstant>,
}

struct ActiveConnection(Arc<ConnectionActivity>);

impl ConnectionActivity {
    fn accept(self: &Arc<Self>) -> ActiveConnection {
        // Publish activity first so a concurrent idle check sees either the new
        // timestamp or the updated connection count.
        self.update_last_change();
        self.active.fetch_add(1, Ordering::Release);
        ActiveConnection(self.clone())
    }

    fn is_idle_for(&self, duration: Duration) -> bool {
        self.active.load(Ordering::Acquire) == 0 && self.last_change.load().elapsed() >= duration
    }

    fn update_last_change(&self) {
        self.last_change.store(TokioInstant::now());
    }
}

impl Default for ConnectionActivity {
    fn default() -> Self {
        Self {
            active: AtomicUsize::new(0),
            last_change: AtomicCell::new(TokioInstant::now()),
        }
    }
}

impl Drop for ActiveConnection {
    fn drop(&mut self) {
        self.0.update_last_change();
        self.0.active.fetch_sub(1, Ordering::Release);
    }
}

pub fn enter_listener_loop<F, L, Fut, C>(acquire_listener: F) -> anyhow::Result<()>
where
    F: FnOnce() -> io::Result<(L, C)>,
    L: FnOnce(Box<dyn Fn(IpcClient)>) -> Fut,
    Fut: Future<Output = io::Result<()>>,
    C: Fn() + Sync + Send + 'static,
{
    enter_listener_loop_with_config(acquire_listener, MainLoopConfig::default())
}

pub fn enter_listener_loop_with_config<F, L, Fut, C>(
    acquire_listener: F,
    loop_config: MainLoopConfig,
) -> anyhow::Result<()>
where
    F: FnOnce() -> io::Result<(L, C)>,
    L: FnOnce(Box<dyn Fn(IpcClient)>) -> Fut,
    Fut: Future<Output = io::Result<()>>,
    C: Fn() + Sync + Send + 'static,
{
    // `console-subscriber` requires Tokio's unstable task tracing support. Cargo's
    // `--all-features` does not set that compiler cfg, so only initialize the
    // subscriber when both halves of the opt-in are present.
    #[cfg(all(feature = "tokio-console", tokio_unstable))]
    console_subscriber::init();

    let mut builder = tokio::runtime::Builder::new_multi_thread();
    let runtime = builder.enable_all().build()?;
    let _g = runtime.enter();

    let (listener, cancel) = acquire_listener()?;

    runtime
        .block_on(main_loop(listener, Arc::new(cancel), loop_config))
        .map_err(|e| e.into())
}

pub fn daemonize(listener: IpcServer, cfg: Config) -> anyhow::Result<()> {
    daemonize_with_entrypoint(listener, cfg, entrypoint!(ddog_daemon_entry_point))
}

fn daemonize_with_entrypoint(
    listener: IpcServer,
    mut cfg: Config,
    daemon_entrypoint: Entrypoint,
) -> anyhow::Result<()> {
    #[allow(unused_unsafe)] // the unix method is unsafe
    let mut spawn_cfg = unsafe { spawn_worker::SpawnWorker::new() };

    #[cfg(target_os = "linux")]
    if cfg.spawn_without_trampoline && read_pt_interp_self().is_some() {
        spawn_cfg.spawn_method(spawn_worker::SpawnMethod::Direct);
    }

    spawn_cfg.target(daemon_entrypoint);

    match cfg.log_method {
        config::LogMethod::File(ref path) => {
            match File::options()
                .append(true)
                .truncate(false)
                .create(true)
                .open(path)
            {
                Ok(file) => {
                    let (out, err) = (Stdio::from(&file), Stdio::from(&file));
                    spawn_cfg.stdout(out);
                    spawn_cfg.stderr(err);
                }
                Err(e) => {
                    tracing::warn!("Failed to open logfile for sidecar: {:?}", e);
                    cfg.log_method = config::LogMethod::Disabled;
                    spawn_cfg.stdout(Stdio::Null);
                    spawn_cfg.stderr(Stdio::Null);
                }
            }
        }
        config::LogMethod::Disabled => {
            spawn_cfg.stdout(Stdio::Null);
            spawn_cfg.stderr(Stdio::Null);
        }
        _ => {}
    }

    for (env, val) in cfg.to_env().into_iter() {
        spawn_cfg.append_env(env, val);
    }
    spawn_cfg.append_env("LSAN_OPTIONS", "detect_leaks=0");

    // In ASAN builds the sidecar is the "main object" when exec'd directly by
    // ld.so, so libclang_rt.asan lands behind libc in the link map. ASAN
    // would otherwise abort with "does not come first in initial library list."
    // set_env replaces any inherited ASAN_OPTIONS so getenv in the child finds
    // our value first.
    #[cfg(target_os = "linux")]
    {
        let asan_init =
            unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"__asan_init".as_ptr() as *const _) };
        if !asan_init.is_null() {
            let existing = std::env::var("ASAN_OPTIONS").unwrap_or_default();
            let asan_opts = if existing.is_empty() {
                "verify_asan_link_order=0".to_owned()
            } else {
                format!("{}:verify_asan_link_order=0", existing)
            };
            spawn_cfg.set_env("ASAN_OPTIONS", asan_opts);
        }
    }

    setup_daemon_process(listener, &mut spawn_cfg)?;

    spawn_cfg
        .shared_lib_dependencies(cfg.library_dependencies)
        .wait_spawn()
        .map_err(io::Error::other)
        .context("Could not spawn the sidecar daemon")?;

    Ok(())
}

pub fn start_or_connect_to_sidecar(cfg: Config) -> anyhow::Result<SidecarTransport> {
    start_or_connect_to_sidecar_with_entrypoint(cfg, entrypoint!(ddog_daemon_entry_point))
}

pub fn start_or_connect_to_sidecar_with_entrypoint(
    cfg: Config,
    daemon_entrypoint: Entrypoint,
) -> anyhow::Result<SidecarTransport> {
    #[cfg(unix)]
    crate::use_thread_sidecar_shm_namespace(None);
    // On Windows, named-pipe buffer sizes are fixed at creation time.  Set the global before
    // attempt_listen so that the initial server pipe (created by this process and handed to the
    // daemon) uses the configured size.  The daemon restores the same value at startup so that
    // subsequent try_accept calls also use the right size.
    #[cfg(windows)]
    if cfg.pipe_buffer_size > 0 {
        libdd_ipc::platform::set_pipe_buffer_size(cfg.pipe_buffer_size);
    }

    // The pipes and the spawned daemon must belong to the process identity, not to an
    // impersonated user.
    #[cfg(windows)]
    let _identity = libdd_ipc::platform::ProcessIdentityGuard::enter();

    let liaison = setup::liaison_for_ipc_mode(cfg.ipc_mode);

    // On macos only actually listening binds the sidecar socket, so there might be a race, unlike
    // linux where binding the socket is sufficient. Hence we need a retry-loop on macos for this
    // edge case.
    let deadline = cfg!(target_os = "macos").then(|| Instant::now() + Duration::from_secs(1));
    let err = loop {
        match liaison.attempt_listen() {
            Ok(Some(listener)) => {
                daemonize_with_entrypoint(listener, cfg, daemon_entrypoint)?;
                break None;
            }
            Ok(None) => break None,
            // A refusal from the directory checks is a hard failure, retrying that is pointless.
            Err(ref e) if e.kind() == io::ErrorKind::PermissionDenied => {
                break Some(
                    anyhow::Error::from(io::Error::new(e.kind(), e.to_string()))
                        .context("Refusing to start the sidecar"),
                );
            }
            Err(_e) if deadline.is_some_and(|d| Instant::now() < d) => {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            err => break err.context("Error starting sidecar").err(),
        }
    };

    Ok(SidecarTransport::from(
        liaison
            .connect_to_server()
            .map_err(|e| err.unwrap_or(e.into()))?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    fn monitor(connections: &Arc<ConnectionActivity>) -> tokio::task::JoinHandle<()> {
        let connections = connections.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                if connections.is_idle_for(Duration::from_secs(3)) {
                    break;
                }
            }
        })
    }

    async fn advance(duration: Duration) {
        tokio::time::advance(duration).await;
        tokio::task::yield_now().await;
    }

    #[cfg_attr(miri, ignore = "tokio paused-time idle-timer logic; no unsafe in path")]
    #[tokio::test(start_paused = true)]
    async fn idle_without_connections_expires() {
        let connections = Arc::new(ConnectionActivity::default());
        let task = monitor(&connections);
        advance(Duration::from_secs(2)).await;
        assert!(!task.is_finished());
        advance(Duration::from_secs(1)).await;
        task.await.unwrap();
    }

    #[cfg_attr(miri, ignore = "tokio paused-time idle-timer logic; no unsafe in path")]
    #[tokio::test(start_paused = true)]
    async fn short_connections_reset_idle_deadline() {
        let connections = Arc::new(ConnectionActivity::default());
        let task = monitor(&connections);
        // Each complete session is invisible to a periodic active-count sampler.
        for _ in 0..20 {
            advance(Duration::from_millis(400)).await;
            drop(connections.accept());
            tokio::task::yield_now().await;
            assert!(!task.is_finished());
        }
        advance(Duration::from_secs(2)).await;
        assert!(!task.is_finished());
        advance(Duration::from_secs(1)).await;
        task.await.unwrap();
    }

    #[cfg_attr(miri, ignore = "tokio paused-time idle-timer logic; no unsafe in path")]
    #[tokio::test(start_paused = true)]
    async fn linger_starts_after_last_connection_closes() {
        let connections = Arc::new(ConnectionActivity::default());
        let task = monitor(&connections);
        let first = connections.accept();
        let last = connections.accept();
        advance(Duration::from_secs(10)).await;
        assert!(!task.is_finished());
        drop(first);
        advance(Duration::from_secs(10)).await;
        assert!(!task.is_finished());
        drop(last);
        advance(Duration::from_secs(2)).await;
        assert!(!task.is_finished());
        advance(Duration::from_secs(1)).await;
        task.await.unwrap();
    }

    #[cfg_attr(miri, ignore = "tokio paused-time idle-timer logic; no unsafe in path")]
    #[tokio::test(start_paused = true)]
    async fn accept_invalidates_an_armed_idle_timer() {
        let connections = Arc::new(ConnectionActivity::default());
        let task = monitor(&connections);
        advance(Duration::from_secs(2)).await;
        let connection = connections.accept();
        advance(Duration::from_secs(2)).await;
        assert!(!task.is_finished());
        drop(connection);
        advance(Duration::from_secs(2)).await;
        assert!(!task.is_finished());
        advance(Duration::from_secs(1)).await;
        task.await.unwrap();
    }

    #[cfg_attr(miri, ignore = "tokio paused-time idle-timer logic; no unsafe in path")]
    #[tokio::test(start_paused = true)]
    async fn noop_idle_cancel_allows_later_thread_mode_connections() {
        let connections = Arc::new(ConnectionActivity::default());
        let task = monitor(&connections);
        advance(Duration::from_secs(3)).await;
        task.await.unwrap();

        // Thread listeners keep accepting until their explicit shutdown signal.
        let connection = connections.accept();
        assert_eq!(connections.active.load(Ordering::Acquire), 1);
        drop(connection);
        assert_eq!(connections.active.load(Ordering::Acquire), 0);
    }

    #[tokio::test(start_paused = true)]
    #[cfg_attr(miri, ignore = "the watchdog thread aborts on miri's slow wall clock")]
    async fn idle_linger_starts_when_listener_starts() {
        let linger = Config::get().idle_linger_time;
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel = {
            let cancelled = cancelled.clone();
            move || cancelled.store(true, Ordering::SeqCst)
        };
        let cancelled_before_listening = Arc::new(AtomicBool::new(true));
        let idle_wait = Arc::new(AtomicCell::new(Duration::ZERO));
        let listener = {
            let cancelled = cancelled.clone();
            let cancelled_before_listening = cancelled_before_listening.clone();
            let idle_wait = idle_wait.clone();
            move |_handler: Box<dyn Fn(IpcClient)>| async move {
                cancelled_before_listening
                    .store(cancelled.load(Ordering::SeqCst), Ordering::SeqCst);
                let listening = TokioInstant::now();
                while !cancelled.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                idle_wait.store(listening.elapsed());
                Ok(())
            }
        };
        let loop_config = MainLoopConfig {
            enable_ctrl_c_handler: false,
            init_shm_eagerly: false,
            ..Default::default()
        };

        SIMULATED_STARTUP_DELAY
            .scope(
                linger + Duration::from_secs(1),
                main_loop(listener, Arc::new(cancel), loop_config),
            )
            .await
            .unwrap();

        assert!(
            !cancelled_before_listening.load(Ordering::SeqCst),
            "idle shutdown fired before the listener started"
        );
        assert!(
            idle_wait.load() >= linger,
            "idle shutdown fired {:?} after listening, before the {linger:?} linger",
            idle_wait.load()
        );
    }
}
