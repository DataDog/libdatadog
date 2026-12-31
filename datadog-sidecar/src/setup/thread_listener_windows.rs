// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use std::io;
use std::sync::{Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use tokio::sync::oneshot;
use tracing::{error, info};

use crate::auth::ConnectionAuthorizer;
use crate::config::Config;
use crate::entry::MainLoopConfig;
use crate::service::blocking::SidecarTransport;
use crate::setup::Liaison;
use crate::setup::NamedPipeLiaison;
use libdd_ipc::{AsyncConn, SeqpacketListener};

static MASTER_LISTENER: OnceLock<Mutex<Option<MasterListener>>> = OnceLock::new();

pub struct MasterListener {
    shutdown_tx: Option<oneshot::Sender<()>>,
    thread_handle: Option<JoinHandle<()>>,
}

impl MasterListener {
    /// Start the master listener thread using Windows Named Pipes.
    ///
    /// This spawns a new OS thread that creates a named pipe server
    /// to listen for worker connections. Only one listener can be active per process.
    pub fn start(_config: Config) -> io::Result<()> {
        let pid = std::process::id();

        let listener_mutex = MASTER_LISTENER.get_or_init(|| Mutex::new(None));
        let mut listener_guard = listener_mutex
            .lock()
            .map_err(|e| io::Error::other(format!("Failed to acquire listener lock: {}", e)))?;

        if listener_guard.is_some() {
            return Err(io::Error::other("Master listener is already running"));
        }

        let liaison = NamedPipeLiaison::new(format!("libdatadog_{}_", pid));
        let listener = liaison
            .attempt_listen()?
            .ok_or_else(|| io::Error::other("Failed to bind master listener pipe"))?;

        let (shutdown_tx, shutdown_rx) = oneshot::channel();

        let thread_handle = thread::Builder::new()
            .name(format!("ddtrace-sidecar-listener-{}", pid))
            .spawn(move || {
                if let Err(e) = run_listener_windows(listener, shutdown_rx) {
                    error!("Listener thread error: {}", e);
                }
            })
            .map_err(|e| io::Error::other(format!("Failed to spawn listener thread: {}", e)))?;

        *listener_guard = Some(MasterListener {
            shutdown_tx: Some(shutdown_tx),
            thread_handle: Some(thread_handle),
        });

        info!("Started Windows named pipe listener (PID {})", pid);
        Ok(())
    }

    /// Shutdown the master listener thread.
    ///
    /// Waits at most `LISTENER_JOIN_TIMEOUT` (10 seconds) for the thread to exit. A thread still
    /// running after that is detached with its code kept loaded, and an error is returned, so that
    /// a stuck listener cannot block the host's shutdown forever.
    pub fn shutdown() -> io::Result<()> {
        let listener_mutex = MASTER_LISTENER.get_or_init(|| Mutex::new(None));
        let mut listener_guard = listener_mutex
            .lock()
            .map_err(|e| io::Error::other(format!("Failed to acquire listener lock: {}", e)))?;

        if let Some(mut master) = listener_guard.take() {
            if let Some(tx) = master.shutdown_tx.take() {
                let _ = tx.send(());
            }

            if let Some(handle) = master.thread_handle.take() {
                super::listener_shutdown::join_within(
                    handle,
                    super::listener_shutdown::LISTENER_JOIN_TIMEOUT,
                )?;
            }

            info!("Master listener thread shut down successfully");
            Ok(())
        } else {
            Err(io::Error::other("No master listener is running"))
        }
    }

    /// Whether this process has a running master listener.
    /// Windows does not inherit this state across process creation.
    pub fn is_active() -> bool {
        let listener_mutex = MASTER_LISTENER.get_or_init(|| Mutex::new(None));
        if let Ok(listener_guard) = listener_mutex.lock() {
            listener_guard.is_some()
        } else {
            false
        }
    }

    /// Counterpart of the Unix entry point, and a no-op here.
    pub fn reap_bound_files_at_exit() {}

    /// No-op on Windows; kept for API compatibility with Unix.
    ///
    /// # Safety
    /// No requirements on Windows, which does not support fork.
    pub unsafe fn clear_inherited_state() -> io::Result<()> {
        Ok(())
    }
}

/// Accept connections in a loop using IOCP-backed async named pipes.
///
/// `listener.accept_async()` uses Tokio's Windows named-pipe reactor so that
/// `connect().await` is directly `select!`-cancellable — no `spawn_blocking` or
/// polling loop.  When the shutdown signal arrives the select arm fires immediately
/// and the accept future is dropped cleanly.
async fn accept_socket_loop_thread_windows(
    listener: SeqpacketListener,
    handler: Box<dyn Fn(AsyncConn)>,
    mut shutdown_rx: oneshot::Receiver<()>,
) -> io::Result<()> {
    loop {
        tokio::select! {
            _ = &mut shutdown_rx => {
                info!("Shutdown signal received in Windows pipe listener");
                break;
            }
            result = listener.accept_async() => {
                handler(result?);
            }
        }
    }
    Ok(())
}

/// Entry point for Windows named pipe listener.
fn run_listener_windows(
    listener: SeqpacketListener,
    shutdown_rx: oneshot::Receiver<()>,
) -> io::Result<()> {
    info!("Listener thread running, creating Windows named pipe server");

    let loop_config = MainLoopConfig {
        enable_ctrl_c_handler: false,
        external_shutdown_rx: None,
        init_shm_eagerly: true,
        // Resolves to AuthPolicy::OsEnforced on Windows: the pipe's DACL already refuses
        // cross-user connects.
        authorizer: ConnectionAuthorizer::for_in_process_listener(),
        drain_only_own_process: true,
        enable_cdn_fetching: false,
        allow_liveness_watch: false,
        exit_on_failure: false,
    };

    crate::entry::enter_listener_loop_with_config(
        move || {
            let cancel = || {};
            Ok((
                move |handler| accept_socket_loop_thread_windows(listener, handler, shutdown_rx),
                cancel,
            ))
        },
        loop_config,
    )
    .map_err(|e| io::Error::other(format!("Windows thread listener failed: {}", e)))?;

    info!("Listener thread exiting");
    Ok(())
}

/// Connect to the master listener as a worker using Windows Named Pipes.
pub fn connect_to_master(pid: i32) -> io::Result<Box<SidecarTransport>> {
    info!("Connecting to master listener via named pipe (PID {})", pid);

    let liaison = NamedPipeLiaison::new(format!("libdatadog_{}_", pid));
    let conn = liaison
        .connect_to_server()
        .map_err(|e| io::Error::other(format!("Failed to connect to master listener: {}", e)))?;

    info!("Successfully connected to master listener");
    Ok(Box::new(SidecarTransport::from(conn)))
}
