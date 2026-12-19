// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#[cfg(unix)]
mod unix;

#[cfg(unix)]
pub use unix::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use self::windows::*;

// Bounded join of the thread-based listener, shared by both platforms
#[cfg(any(unix, windows))]
mod listener_shutdown;

// Thread-based listener module (Unix)
#[cfg(unix)]
pub mod thread_listener;
#[cfg(unix)]
pub use thread_listener::{MasterListener, connect_to_master};

// Thread-based listener module (Windows)
#[cfg(windows)]
pub mod thread_listener_windows;
#[cfg(windows)]
pub use thread_listener_windows::{MasterListener, connect_to_master};

use libdd_ipc::SeqpacketConn;
use std::io;

/// Implementations of this interface must provide behavior repeatable across processes with the
/// same version of library.
/// Allowing all instances of the same version of the library to establish a shared connection
pub trait Liaison: Sized {
    fn connect_to_server(&self) -> io::Result<SeqpacketConn>;
    fn attempt_listen(&self) -> io::Result<Option<IpcServer>>;
    fn ipc_shared() -> Self;
    fn ipc_per_process() -> Self;

    fn into_bound_files(self) -> Vec<std::path::PathBuf> {
        Vec::new()
    }
}

/// The liaison a subprocess sidecar listens on / connects to for the given `ipc_mode`. Shared by
/// `start_or_connect_to_sidecar` and the crashtracker collector (`crashtracker_ipc_socket_path`) so
/// both always target the same socket. (Thread mode keys the socket by the master PID instead.)
pub fn liaison_for_ipc_mode(ipc_mode: crate::config::IpcMode) -> DefaultLiason {
    match ipc_mode {
        crate::config::IpcMode::Shared => DefaultLiason::ipc_shared(),
        crate::config::IpcMode::InstancePerProcess => DefaultLiason::ipc_per_process(),
    }
}
