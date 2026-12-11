// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! macOS IPC socket implementation using `AF_UNIX SOCK_DGRAM` with an fd-passing handshake.
//!
//! ## Connection protocol
//!
//! macOS does not support `AF_UNIX SOCK_SEQPACKET`, so we emulate the same semantics:
//!
//! **Server side** (`SeqpacketListener`):
//! - Binds a `SOCK_DGRAM` socket to a filesystem path (the "rendezvous" socket).
//! - Calls `try_accept()` which does `recvmsg()` and extracts the client fd from SCM_RIGHTS.
//!   Messages without SCM_RIGHTS (liveness probes) are silently discarded.
//!
//! **Client side** (`SeqpacketConn::connect`):
//! - Creates a `socketpair(AF_UNIX, SOCK_DGRAM)` with 4 MiB send/recv buffers.
//! - Sends one socketpair end to the server's rendezvous path via a **fresh, unconnected** DGRAM
//!   socket (using `sendmsg` with `SCM_RIGHTS`). The client retains the other end.
//!
//! **Liveness probe** (`is_listening`):
//! - Sends a 1-byte datagram **without** SCM_RIGHTS to the rendezvous socket.
//! - Success → live server.  `ECONNRESET` → stale socket file.

use super::{
    ControlMessage, MsgFlags, SeqpacketConn, SeqpacketListener, UnixAddr, create_unix_socket,
    max_message_size, poll_with_timeout, sendmsg, set_nonblocking,
};
use crate::PeerCredentials;
use nix::sys::socket::{AddressFamily, SockFlag, SockType, bind, getsockopt, sockopt};
use std::os::fd::RawFd;
use std::{
    ffi::CString,
    io,
    os::unix::{
        ffi::OsStrExt,
        io::{AsRawFd, FromRawFd, OwnedFd},
    },
    path::Path,
    time::Duration,
};
use tracing::error;

/// macOS `sockaddr_un::sun_path` is only 104 bytes (103 usable). When the socket path
/// exceeds that, cd to the socket's parent directory for the operation using the
/// thread-local `pthread_chdir_np` (unlike `chdir`, this does not affect other threads),
/// then restore via `pthread_fchdir_np`.
fn with_short_path<T, F: FnOnce(&Path) -> io::Result<T>>(path: &Path, f: F) -> io::Result<T> {
    const SUN_PATH_MAX: usize = 103;
    if path.as_os_str().len() <= SUN_PATH_MAX {
        return f(path);
    }
    unsafe extern "C" {
        fn pthread_chdir_np(path: *const libc::c_char) -> libc::c_int;
        fn pthread_fchdir_np(fd: libc::c_int) -> libc::c_int;
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "socket path has no filename")
    })?;
    // Save the calling thread's CWD as an fd so we can restore it unconditionally.
    let saved = unsafe { libc::open(c".".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if saved < 0 {
        return Err(io::Error::last_os_error());
    }
    let saved_owned = unsafe { OwnedFd::from_raw_fd(saved) };
    let dir_cstr = CString::new(dir.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "socket dir path contains NUL"))?;
    let chdir_err = unsafe { pthread_chdir_np(dir_cstr.as_ptr()) };
    if chdir_err != 0 {
        return Err(io::Error::from_raw_os_error(chdir_err));
    }
    let result = f(Path::new(name));
    let restore_err = unsafe { pthread_fchdir_np(saved_owned.as_raw_fd()) };
    if restore_err != 0 {
        // The calling thread's CWD is now left pointing at `dir`, which would silently corrupt
        // any later relative-path resolution on this thread; surface that instead of the
        // (possibly successful) callback result.
        error!(
            "pthread_fchdir_np failed to restore thread CWD after socket op: errno {restore_err}"
        );
        if result.is_ok() {
            return Err(io::Error::from_raw_os_error(restore_err));
        }
    }
    result
}

fn create_dgram_socket() -> io::Result<OwnedFd> {
    create_unix_socket(SockType::Datagram)
}

fn set_dgram_buffers(fd: i32) -> io::Result<()> {
    let size = max_message_size() as libc::c_int;
    let len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    for opt in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
        if unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                opt,
                &size as *const _ as *const libc::c_void,
                len,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

impl SeqpacketListener {
    /// Bind to a filesystem path (DGRAM rendezvous socket; no `listen()` needed).
    ///
    /// Removes any stale socket file before binding (standard Unix practice).
    pub fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        let _ = std::fs::remove_file(path);
        let fd = create_dgram_socket()?;
        set_dgram_buffers(fd.as_raw_fd())?;
        with_short_path(path, |short| {
            let addr = UnixAddr::new(short).map_err(io::Error::from)?;
            bind(fd.as_raw_fd(), &addr).map_err(io::Error::from)
        })?;
        Ok(Self { inner: fd })
    }

    /// Accept a connection by receiving a client fd via SCM_RIGHTS.
    ///
    /// Returns `Err(WouldBlock)` when no connection is pending. Discards liveness probes, without
    /// SCM_RIGHTS, and datagrams any local process may send: an error is the listener's own.
    pub fn try_accept(&self) -> io::Result<SeqpacketConn> {
        loop {
            // Use an 8-byte buffer rather than 1 byte: `recvmsg_raw` rejects a datagram
            // that doesn't fit with EMSGSIZE, even a fractionally larger-than-expected one.
            let mut buf = [0u8; 8];
            let (_, owned_fds) = match super::recvmsg_raw(
                self.inner.as_raw_fd(),
                &mut buf,
                MsgFlags::MSG_DONTWAIT,
            ) {
                Ok(received) => received,
                // Consumed, and its descriptors closed: an empty datagram (BrokenPipe), one too
                // long for the buffer (EMSGSIZE), or one passing more descriptors than a receive
                // takes (ENOBUFS). The client retries via the reconnect mechanism.
                Err(e)
                    if e.kind() == io::ErrorKind::BrokenPipe
                        || matches!(e.raw_os_error(), Some(libc::EMSGSIZE | libc::ENOBUFS)) =>
                {
                    tracing::debug!("rendezvous socket: datagram discarded: {e}");
                    continue;
                }
                Err(e) => return Err(e),
            };
            let mut it = owned_fds.into_iter();
            if let Some(client_fd) = it.next() {
                // `connect()` passes its datagram socket: any other descriptor is no connection,
                // which `from_owned` would not notice.
                if !matches!(
                    getsockopt(&client_fd, sockopt::SockType),
                    Ok(SockType::Datagram)
                ) {
                    tracing::debug!(
                        "rendezvous socket: handshake without a datagram socket discarded"
                    );
                    continue;
                }
                // The second fd (if present) is the liveness pipe read end from `connect()`.
                // Holding it alive lets the client detect when we drop this connection.
                // Unlike socketpairs, pipes aren't autoclosed when the transferred end is closed
                // locally.
                match SeqpacketConn::from_owned(client_fd, it.next()) {
                    Ok(conn) => return Ok(conn),
                    // Not a connection: dropped, its descriptors closed.
                    Err(e) => tracing::debug!("rendezvous socket: handshake discarded: {e}"),
                }
                continue;
            }
            // No SCM_RIGHTS: liveness probe — discard and try the next message.
            // If the socket is empty, the next recvmsg call returns WouldBlock.
        }
    }
}

impl SeqpacketConn {
    /// Create a connected pair (SOCK_DGRAM with 4 MiB buffers, for testing / in-process use).
    pub fn socketpair() -> io::Result<(Self, Self)> {
        let mut fds = [0i32; 2];
        if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, fds.as_mut_ptr()) } == -1 {
            return Err(io::Error::last_os_error());
        }
        let fd0 = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let fd1 = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        set_dgram_buffers(fd0.as_raw_fd())?;
        set_dgram_buffers(fd1.as_raw_fd())?;
        Ok((Self::from_owned(fd0, None)?, Self::from_owned(fd1, None)?))
    }

    /// Connect to a server at the given filesystem path using the fd-passing handshake.
    ///
    /// Creates a `SOCK_DGRAM` socketpair with 4 MiB buffers and a liveness pipe, then
    /// sends the server end of the socketpair **and** the read end of the liveness pipe
    /// to the rendezvous socket via SCM_RIGHTS.  Returns the client end of the socketpair.
    ///
    /// The liveness pipe enables disconnect detection: when the daemon drops its
    /// `SeqpacketConn` (closing `liveness_read`), `POLLHUP` appears on `liveness_write`
    /// and subsequent sends return `BrokenPipe`.
    pub fn connect(path: impl AsRef<Path>) -> io::Result<Self> {
        let mut fds = [0i32; 2];
        if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, fds.as_mut_ptr()) } == -1 {
            return Err(io::Error::last_os_error());
        }
        let fd_client = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let fd_server = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        set_dgram_buffers(fd_client.as_raw_fd())?;
        set_dgram_buffers(fd_server.as_raw_fd())?;

        // Create a liveness pipe.  The read end is sent to the daemon; we keep the
        // write end.  When the daemon drops its connection (closing liveness_read),
        // poll on liveness_write returns POLLHUP — enabling disconnect detection even
        // though _peer keeps the socketpair alive to prevent EINVAL on sendmsg.
        let mut pipe_fds = [-1i32; 2];
        if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } == -1 {
            return Err(io::Error::last_os_error());
        }
        let liveness_read = unsafe { OwnedFd::from_raw_fd(pipe_fds[0]) };
        let liveness_write = unsafe { OwnedFd::from_raw_fd(pipe_fds[1]) };
        // Set FD_CLOEXEC on both pipe ends so they are not inherited across exec().
        for &fd in &[liveness_read.as_raw_fd(), liveness_write.as_raw_fd()] {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if flags >= 0 {
                unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
            }
        }

        // A fresh unconnected DGRAM socket is required for the handshake sendmsg.
        // fd_client is already "connected" to fd_server and cannot reach the rendezvous path.
        let handshake_fd = create_dgram_socket()?;
        let server_raw = fd_server.as_raw_fd();
        let liveness_r_raw = liveness_read.as_raw_fd();
        let iov = [std::io::IoSlice::new(&[0u8])];
        with_short_path(path.as_ref(), |short| {
            let addr = UnixAddr::new(short).map_err(io::Error::from)?;
            sendmsg::<UnixAddr>(
                handshake_fd.as_raw_fd(),
                &iov,
                &[ControlMessage::ScmRights(&[server_raw, liveness_r_raw])],
                MsgFlags::empty(),
                Some(&addr),
            )
            .map_err(io::Error::from)
        })?;
        // liveness_read was sent via SCM_RIGHTS; drop our local copy (daemon has the reference).
        drop(liveness_read);
        // Keep fd_server (_peer) to prevent EINVAL: on macOS, closing the local fd for the
        // peer end of a SOCK_DGRAM socketpair disconnects this end even when the peer socket
        // is alive in the daemon via SCM_RIGHTS.
        // Keep liveness_w (liveness_write) to detect daemon death via POLLHUP.
        Self::from_owned_pair(fd_client, fd_server, Some(liveness_write))
    }

    pub(super) fn poll_liveness_pipe(&self) -> io::Result<()> {
        if let Some(ref lw) = self.liveness {
            let mut pfd = libc::pollfd {
                fd: lw.as_raw_fd(),
                events: libc::POLLHUP as libc::c_short,
                revents: 0,
            };
            let ret = unsafe { libc::poll(&mut pfd, 1, 0) };
            if ret > 0 && pfd.revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                return Err(io::Error::from(io::ErrorKind::BrokenPipe));
            }
        }
        Ok(())
    }

    /// Poll for a new message and watch the liveness probe to detect any `BrokenPipe` immediately,
    /// instead of only after the full `timeout` elapses.
    pub(super) fn poll_readable_with_liveness(&self, timeout: Option<Duration>) -> io::Result<()> {
        let Some(ref lw) = self.liveness else {
            return poll_with_timeout(self.inner.as_raw_fd(), libc::POLLIN, timeout);
        };
        let timeout_ms: i32 = match timeout {
            None => -1,
            Some(d) => d.as_millis().min(i32::MAX as u128) as i32,
        };
        let mut pfds = [
            libc::pollfd {
                fd: self.inner.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: lw.as_raw_fd(),
                events: libc::POLLHUP as libc::c_short,
                revents: 0,
            },
        ];
        loop {
            let ret =
                unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
            if ret > 0 {
                if pfds[0].revents & libc::POLLIN != 0 {
                    return Ok(());
                }
                if pfds[1].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                    return Err(io::Error::from(io::ErrorKind::BrokenPipe));
                }
                return Ok(());
            }
            if ret == 0 {
                return Err(io::Error::from(io::ErrorKind::TimedOut));
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }

    /// Create from a connected fd plus a peer fd that must be kept alive.
    ///
    /// On macOS, the peer fd must be kept open locally to maintain the SOCK_DGRAM
    /// socketpair connection on this end.  It is stored in `_peer` and closed when
    /// this `SeqpacketConn` is dropped.
    pub(super) fn from_owned_pair(
        client: OwnedFd,
        peer: OwnedFd,
        liveness: Option<OwnedFd>,
    ) -> io::Result<Self> {
        set_nonblocking(client.as_raw_fd(), true)?;
        Ok(Self {
            inner: client,
            _peer: Some(peer),
            liveness,
            read_timeout: None,
            write_timeout: None,
        })
    }
}

/// Returns `true` if a live server is listening at the given socket path.
///
/// Sends a 1-byte probe datagram (no SCM_RIGHTS) to the path.
/// - Success → live server (the server's `try_accept` silently discards the probe).
/// - `ECONNRESET` → stale socket file (no live receiver).
pub fn is_listening<P: AsRef<Path>>(path: P) -> io::Result<bool> {
    if !path.as_ref().exists() {
        return Ok(false);
    }
    let probe = nix::sys::socket::socket(
        AddressFamily::Unix,
        SockType::Datagram,
        SockFlag::empty(),
        None,
    )
    .map_err(io::Error::from)?;
    let iov = [std::io::IoSlice::new(&[0u8])];
    Ok(with_short_path(path.as_ref(), |short| {
        let addr = UnixAddr::new(short).map_err(io::Error::from)?;
        sendmsg::<UnixAddr>(probe.as_raw_fd(), &iov, &[], MsgFlags::empty(), Some(&addr))
            .map_err(io::Error::from)
    })
    .is_ok())
}

/// Credentials of the peer on a connection established by the handshake above.
///
/// A pid reuse race is only theoretical and not achievable in practice, so we don't handle this.
pub fn get_peer_credentials(fd: RawFd) -> io::Result<PeerCredentials> {
    let mut pid: libc::pid_t = 0;
    let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    if unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            &mut pid as *mut _ as *mut libc::c_void,
            &mut len,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    let pid = pid as u32;
    // ESRCH rather than a formatted message to keep it async-signal-safe.
    let (uid, gid) = crate::platform::process::effective_ids_of(pid)
        .ok_or_else(|| io::Error::from_raw_os_error(libc::ESRCH))?;
    Ok(PeerCredentials { pid, uid, gid })
}

#[cfg(test)]
mod tests {
    // Every test here drives real sockets: a bound AF_UNIX path, a socketpair, or a wait for
    // hangup through `poll` or mio's `kqueue`. Miri implements none of those - it supports
    // only AF_INET/AF_INET6, refuses those foreign calls, and its isolation blocks the `mkdir`
    // a bound path needs - so none of them can run under it.
    use super::*;

    /// Datagrams that are no handshake, which any local process may send, are discarded: the
    /// listener accepts the connection behind them.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn datagrams_that_are_no_handshake_are_discarded() {
        let tmpdir = tempfile::tempdir().expect("tempdir");
        let path = tmpdir.path().join("test.sock");
        let listener = SeqpacketListener::bind(&path).expect("bind");
        let files: Vec<_> = (0..=crate::platform::message::MAX_FDS)
            .map(|_| std::fs::File::open("/dev/null").expect("open"))
            .collect();
        let fds: Vec<RawFd> = files.iter().map(|file| file.as_raw_fd()).collect();
        let addr = UnixAddr::new(&path).expect("addr");
        let sender = create_dgram_socket().expect("socket");
        let send = |data: &[u8], cmsgs: &[ControlMessage]| {
            sendmsg::<UnixAddr>(
                sender.as_raw_fd(),
                &[std::io::IoSlice::new(data)],
                cmsgs,
                MsgFlags::empty(),
                Some(&addr),
            )
            .expect("send");
        };
        // Empty, too long for the handshake buffer, passing a file that is no socket, and passing
        // more descriptors than a handshake does.
        send(&[], &[ControlMessage::ScmRights(&fds[..1])]);
        send(&[0; 16], &[]);
        send(&[0], &[ControlMessage::ScmRights(&fds[..1])]);
        send(&[0], &[ControlMessage::ScmRights(&fds)]);
        let client = SeqpacketConn::connect(&path).expect("connect");
        let server = listener.try_accept().expect("try_accept");
        client
            .try_send_raw(vec![1u8; 10], &[])
            .expect("client send");
        let mut buf = vec![0u8; 64];
        let (n, _) = server.try_recv_raw(&mut buf).expect("server recv");
        assert_eq!(&buf[..n], &[1u8; 10]);
    }

    /// Verify that connect/accept round-trip works for both directions.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_connect_accept_send_recv() {
        let tmpdir = tempfile::tempdir().expect("tempdir");
        let path = tmpdir.path().join("test.sock");
        let listener = SeqpacketListener::bind(&path).expect("bind");
        let client = SeqpacketConn::connect(&path).expect("connect");
        let server = listener.try_accept().expect("try_accept");

        // Client → server
        client
            .try_send_raw(vec![1u8; 10], &[])
            .expect("client send");
        let mut buf = vec![0u8; 64];
        let (n, _) = server.try_recv_raw(&mut buf).expect("server recv");
        assert_eq!(&buf[..n], &[1u8; 10]);

        // Server → client (use a large enough buffer for 220 bytes)
        let mut buf220 = vec![0u8; 256];
        server
            .try_send_raw(vec![2u8; 220], &[])
            .expect("server send 220B");
        let (n, _) = client.try_recv_raw(&mut buf220).expect("client recv");
        assert_eq!(n, 220);
    }

    /// Confirm macOS-specific SOCK_DGRAM socketpair behaviour: closing one end of a
    /// socketpair in the same process disconnects the other end.  This documents why
    /// `SeqpacketConn::connect` keeps `fd_server` alive in `_peer`.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_socketpair_peer_drop_disconnects() {
        let (conn0, conn1) = SeqpacketConn::socketpair().expect("socketpair");

        // Both ends alive: send must succeed.
        conn0
            .try_send_raw(vec![42u8; 10], &[])
            .expect("send with peer alive");

        // Drop the peer: on macOS this disconnects conn0.
        drop(conn1);
        assert!(
            conn0.try_send_raw(vec![42u8; 10], &[]).is_err(),
            "expected send error after dropping peer on macOS"
        );
    }

    /// A peer that disconnects while we're blocked in `recv_raw_blocking` must be detected
    /// immediately (via the liveness pipe) rather than only once the whole read_timeout
    /// elapses. This reproduces the real-world scenario in `broken_pipe.phpt`: the daemon
    /// closes its connection after failing to decode a garbled message (see the IPC serve
    /// loop's `Ok((Err(_), _)) => break` arm), and the client is waiting on a `call()`'s
    /// `recv_raw_blocking` for the response that will now never arrive. Before this fix,
    /// `recv_raw_blocking` only polled the data socket, so it had no way to learn the peer
    /// was gone and just blocked for the full timeout, then returned a generic `TimedOut`
    /// (which `with_retry` treats as non-reconnectable) instead of `BrokenPipe`.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_recv_blocking_detects_peer_disconnect_promptly() {
        let tmpdir = tempfile::tempdir().expect("tempdir");
        let path = tmpdir.path().join("test.sock");
        let listener = SeqpacketListener::bind(&path).expect("bind");
        let mut client = SeqpacketConn::connect(&path).expect("connect");
        let server = listener.try_accept().expect("try_accept");

        // Generous timeout: if the fix regresses, this test would otherwise have to wait out
        // this whole duration before failing, so keep it well above scheduling jitter but far
        // below what a CI timeout would tolerate for a passing run.
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set_read_timeout");

        // Simulate the daemon closing its connection (e.g. after a decode failure).
        drop(server);

        let start = std::time::Instant::now();
        let err = client
            .recv_raw_blocking(&mut [0u8; 64])
            .expect_err("expected recv to fail after peer disconnect");
        let elapsed = start.elapsed();

        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
        assert!(
            elapsed < Duration::from_secs(1),
            "recv_raw_blocking took {elapsed:?} to notice the disconnect; \
             expected near-immediate detection via the liveness pipe, not a timeout wait"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_recv_blocking_drains_queued_message_before_peer_disconnect() {
        let tmpdir = tempfile::tempdir().expect("tempdir");
        let path = tmpdir.path().join("test.sock");
        let listener = SeqpacketListener::bind(&path).expect("bind");
        let mut client = SeqpacketConn::connect(&path).expect("connect");
        let server = listener.try_accept().expect("try_accept");

        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set_read_timeout");

        // Start the receiver first, with nothing queued yet, so it actually enters
        // poll_readable_with_liveness's blocking poll() -- then fire both events close
        // together so poll() is likely to observe them simultaneously.
        let handle = std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            let (n, _) = client
                .recv_raw_blocking(&mut buf)
                .expect("expected the queued message, not BrokenPipe");
            buf[..n].to_vec()
        });
        std::thread::sleep(Duration::from_millis(50));
        server.try_send_raw(b"final".to_vec(), &[]).expect("send");
        drop(server);

        let got = handle.join().expect("receiver thread");
        assert_eq!(got, b"final");
    }

    /// Async counterpart of `test_recv_blocking_detects_peer_disconnect_promptly`, covering
    /// `recv_raw_async` (used by the macro-generated server dispatch loop) rather than the
    /// client-side `recv_raw_blocking`. This reproduces the real-world
    /// `pcntl_fork_thread_mode_orphan.phpt` hang: in thread mode, the main PHP thread connects
    /// to its own in-process sidecar listener as a worker, and `datadog_sidecar_shutdown()`
    /// drops that connection from the client side. Before this fix, the server-side task
    /// handling that connection only polled the data socket via `fd.readable()`, so it never
    /// learned the client was gone and awaited forever instead of the listener's shutdown
    /// completing (`shutdown_complete_rx` never resolved).
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn test_recv_async_detects_peer_disconnect_promptly() {
        let tmpdir = tempfile::tempdir().expect("tempdir");
        let path = tmpdir.path().join("test.sock");
        let listener = SeqpacketListener::bind(&path).expect("bind");
        let client = SeqpacketConn::connect(&path).expect("connect");
        let server = listener.try_accept().expect("try_accept");
        let server = server.into_async_conn().expect("into_async_conn");

        // Simulate the client (e.g. the main PHP thread) disconnecting.
        drop(client);

        let start = std::time::Instant::now();
        let err = crate::recv_raw_async(&server, |buf: &[u8]| buf.to_vec())
            .await
            .expect_err("expected recv to fail after peer disconnect");
        let elapsed = start.elapsed();

        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
        assert!(
            elapsed < Duration::from_secs(1),
            "recv_raw_async took {elapsed:?} to notice the disconnect; \
             expected near-immediate detection via the liveness pipe, not an indefinite wait"
        );
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn test_recv_async_drains_queued_message_before_peer_disconnect() {
        let tmpdir = tempfile::tempdir().expect("tempdir");
        let path = tmpdir.path().join("test.sock");
        let listener = SeqpacketListener::bind(&path).expect("bind");
        let client = SeqpacketConn::connect(&path).expect("connect");
        let server = listener.try_accept().expect("try_accept");
        let server = server.into_async_conn().expect("into_async_conn");

        client.try_send_raw(b"final".to_vec(), &[]).expect("send");
        drop(client);

        let (got, _) = crate::recv_raw_async(&server, |buf: &[u8]| buf.to_vec())
            .await
            .expect("expected the queued message, not BrokenPipe");
        assert_eq!(got, b"final");
    }

    /// Both ends of a connection get the same buffer size, but macOS queues a datagram on the
    /// receiving socket along with an address record. A message of the advertised size must still
    /// fit there, or the send fails with ENOBUFS and the client drops the connection.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn test_message_of_max_send_size_is_received() {
        let tmpdir = tempfile::tempdir().expect("tempdir");
        let path = tmpdir.path().join("test.sock");
        let listener = SeqpacketListener::bind(&path).expect("bind");
        let client = SeqpacketConn::connect(&path).expect("connect");
        let server = listener.try_accept().expect("try_accept");
        let server = server.into_async_conn().expect("into_async_conn");

        let mut client = crate::IpcClientConn::new(client);
        let limit = client.max_send_size();
        client.try_send(vec![7; limit], &[]).expect("send at limit");
        assert!(!client.is_closed());

        let (got, _) = crate::recv_raw_async(&server, |buf: &[u8]| buf.len())
            .await
            .expect("recv");
        assert_eq!(got, limit);
    }
}
