// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Message-boundary-preserving IPC sockets for Unix.
//!
//! - Linux: `AF_UNIX SOCK_SEQPACKET` with `SCM_RIGHTS` for fd transfer.
//! - macOS: `AF_UNIX SOCK_DGRAM` with an fd-passing connection handshake. This emulates the
//!   semantics which SOCK_SEQPACKET provides us on Linux.

use nix::sys::socket::{AddressFamily, SockFlag, SockType, recvmsg, sendmsg};
pub use nix::sys::socket::{ControlMessage, ControlMessageOwned, MsgFlags, UnixAddr};
#[cfg(target_os = "linux")]
use std::mem::MaybeUninit;
use std::{
    io,
    os::unix::io::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::io::unix::AsyncFd;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(not(target_os = "linux"))]
mod macos;
mod recv_buf;
use recv_buf::with_recv_buf;

#[cfg(target_os = "linux")]
pub use linux::{bind_abstract, connect_abstract, is_listening};
#[cfg(not(target_os = "linux"))]
pub use macos::is_listening;

use crate::platform::message::MAX_FDS;
#[cfg(not(target_os = "macos"))]
pub use linux::get_peer_credentials;
#[cfg(target_os = "macos")]
pub use macos::get_peer_credentials;

/// Global socket buffer size. Determines `max_message_size()` and is applied to new connections.
static SOCKET_BUFFER_SIZE: AtomicUsize = AtomicUsize::new(4 * 1024 * 1024);

/// Set the socket send/receive buffer size used for all future connections.
///
/// This also determines [`max_message_size()`]. Call before creating connections for the new
/// size to take effect on `socketpair`/`connect` calls (macOS).
pub fn set_socket_buffer_size(size: usize) {
    SOCKET_BUFFER_SIZE.store(size, Ordering::Relaxed);
}

/// Maximum IPC message payload size, equal to the configured socket buffer size.
pub fn max_message_size() -> usize {
    SOCKET_BUFFER_SIZE.load(Ordering::Relaxed)
}

/// Extra receive-buffer overhead for the wire format.  Zero on Unix because fds are
/// transferred out-of-band via `SCM_RIGHTS`; non-zero on Windows (see `sockets.rs`).
pub const HANDLE_SUFFIX_SIZE: usize = 0;

pub use crate::platform::peer_credentials::PeerCredentials;

pub(super) fn create_unix_socket(sock_type: SockType) -> io::Result<OwnedFd> {
    let fd = nix::sys::socket::socket(AddressFamily::Unix, sock_type, SockFlag::empty(), None)
        .map_err(io::Error::from)?;
    // Set close-on-exec (portable across Linux and macOS).
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) };
    if flags >= 0 {
        unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, flags | libc::FD_CLOEXEC) };
    }
    Ok(fd)
}

pub(super) fn set_nonblocking(fd: RawFd, nonblocking: bool) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    let new_flags = if nonblocking {
        flags | libc::O_NONBLOCK
    } else {
        flags & !libc::O_NONBLOCK
    };
    if unsafe { libc::fcntl(fd, libc::F_SETFL, new_flags) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn sendmsg_raw(
    fd: RawFd,
    data: &[u8],
    fds: &[RawFd],
    flags: MsgFlags,
) -> io::Result<()> {
    let iov = [io::IoSlice::new(data)];
    if fds.is_empty() {
        sendmsg::<UnixAddr>(fd, &iov, &[], flags, None)
    } else {
        sendmsg::<UnixAddr>(fd, &iov, &[ControlMessage::ScmRights(fds)], flags, None)
    }
    .map(|_| ())
    .map_err(io::Error::from)
}

/// Closes the descriptors a truncated message brought, which nix does not hand out.
fn close_truncated_rights(cmsg_buf: &[u8]) {
    // Ensure `cmsghdr` alignment before handing the buffer to `CMSG_FIRSTHDR` / `CMSG_NXTHDR`:
    // `nix::sys::socket::recvmsg` takes a `Vec<u8>`, which only guarantees 1-byte alignment.
    let mut aligned_storage;
    let cmsg_buf = if (cmsg_buf.as_ptr() as usize).is_multiple_of(align_of::<libc::cmsghdr>()) {
        cmsg_buf
    } else {
        const { assert!(align_of::<usize>() >= align_of::<libc::cmsghdr>()) };
        aligned_storage = vec![0usize; cmsg_buf.len().div_ceil(size_of::<usize>())];
        // SAFETY: `aligned_storage` has at least `cmsg_buf.len()` initialized bytes.
        let dst = unsafe {
            std::slice::from_raw_parts_mut(
                aligned_storage.as_mut_ptr().cast::<u8>(),
                cmsg_buf.len(),
            )
        };
        dst.copy_from_slice(cmsg_buf);
        dst
    };

    // SAFETY: the buffer outlives the header, is aligned to `cmsghdr`, and was zeroed before the
    // kernel filled its start, so the walk ends at the first header it did not write.
    unsafe {
        let mut header: libc::msghdr = std::mem::zeroed();
        header.msg_control = cmsg_buf.as_ptr() as *mut libc::c_void;
        header.msg_controllen = cmsg_buf.len() as _;
        let buf_end = cmsg_buf.as_ptr() as usize + cmsg_buf.len();
        let data_offset = libc::CMSG_LEN(0) as usize;
        let mut cmsg = libc::CMSG_FIRSTHDR(&header);
        while !cmsg.is_null() {
            let hdr = *cmsg;
            let cmsg_len = hdr.cmsg_len as usize;
            if cmsg_len < data_offset {
                break;
            }
            let Some(cmsg_end) = (cmsg as usize).checked_add(cmsg_len) else {
                break;
            };
            let clamped_end = cmsg_end.min(buf_end);
            if hdr.cmsg_level == libc::SOL_SOCKET && hdr.cmsg_type == libc::SCM_RIGHTS {
                let data_ptr = libc::CMSG_DATA(cmsg);
                let data_len = clamped_end.saturating_sub(data_ptr as usize);
                let fds = data_ptr.cast::<libc::c_int>();
                let count = data_len / size_of::<libc::c_int>();
                for i in 0..count {
                    let fd = fds.add(i).read_unaligned();
                    if fd >= 0 {
                        libc::close(fd);
                    }
                }
            }
            if cmsg_end > buf_end {
                break;
            }
            cmsg = libc::CMSG_NXTHDR(&header, cmsg);
        }
    }
}

/// Logs at error level at most every few seconds, the rest at debug: a full descriptor table
/// drops the descriptors of every message passing some, on every connection.
fn report_dropped_descriptors() {
    const INTERVAL: Duration = Duration::from_secs(5);
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let now = Instant::now();
    let due = LAST.lock().is_ok_and(|mut last| {
        let due = last.is_none_or(|last| now.duration_since(last) >= INTERVAL);
        if due {
            *last = Some(now);
        }
        due
    });
    const DROPPED: &str = "IPC receive: the descriptors passed with a message were dropped \
        (MSG_CTRUNC: out of descriptors, or more passed than a message takes); the connection \
        is closed";
    if due {
        tracing::error!("{DROPPED}");
    } else {
        tracing::debug!("{DROPPED}");
    }
}

pub(super) fn recvmsg_raw(
    fd: RawFd,
    buf: &mut [u8],
    flags: MsgFlags,
) -> io::Result<(usize, Vec<OwnedFd>)> {
    // On macOS the kernel stores SCM_RIGHTS internally as pointer-sized (8 bytes) entries.
    #[cfg(target_os = "macos")]
    let cmsg_space =
        unsafe { libc::CMSG_SPACE((size_of::<usize>() * MAX_FDS) as libc::c_uint) } as usize;
    #[cfg(not(target_os = "macos"))]
    let cmsg_space =
        unsafe { libc::CMSG_SPACE((size_of::<libc::c_int>() * MAX_FDS) as libc::c_uint) } as usize;
    let mut cmsg_buf = vec![0u8; cmsg_space];
    let mut iov = [io::IoSliceMut::new(buf)];

    // SCM_RIGHTS creates new descriptors; the sender's close-on-exec flag is not
    // inherited. Set it atomically where the receive API supports it.
    #[cfg(target_os = "linux")]
    let flags = flags | MsgFlags::MSG_CMSG_CLOEXEC;
    let msg = recvmsg::<UnixAddr>(fd, &mut iov, Some(&mut cmsg_buf), flags).map_err(|e| {
        // XNU reports descriptors that do not fit in the receiver's table as EMSGSIZE
        // (`unp_externalize`): a full table, which EMFILE says, not a datagram too long for the
        // buffer, which MSG_TRUNC reports.
        #[cfg(target_os = "macos")]
        if e == nix::errno::Errno::EMSGSIZE {
            return io::Error::from_raw_os_error(libc::EMFILE);
        }
        io::Error::from(e)
    })?;

    let bytes = msg.bytes;
    if msg.flags.contains(MsgFlags::MSG_CTRUNC) {
        // Unusable without its descriptors: the error ends the connection, as nix's ENOBUFS did.
        close_truncated_rights(&cmsg_buf);
        report_dropped_descriptors();
        return Err(io::Error::from_raw_os_error(libc::ENOBUFS));
    }
    let mut owned_fds = Vec::new();
    for cmsg in msg.cmsgs().map_err(io::Error::from)? {
        if let ControlMessageOwned::ScmRights(raw_fds) = cmsg {
            for raw_fd in raw_fds {
                owned_fds.push(unsafe { OwnedFd::from_raw_fd(raw_fd) });
            }
        }
    }
    if bytes == 0 {
        // 0 bytes means EOF (peer closed connection), not a valid datagram.
        // Legitimate acks are always at least 1 byte. Dropping `owned_fds` closes the
        // descriptors an empty datagram may still have passed.
        return Err(io::Error::from(io::ErrorKind::BrokenPipe));
    }
    if msg.flags.contains(MsgFlags::MSG_TRUNC) {
        // The kernel discarded the tail of the message: decoding the remainder would misread it.
        // Dropping `owned_fds` closes the handles that came with it.
        return Err(io::Error::from_raw_os_error(libc::EMSGSIZE));
    }
    // Own the whole batch before fallible setup so an error closes every fd.
    #[cfg(not(target_os = "linux"))]
    for fd in &owned_fds {
        let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) };
        if flags < 0
            || unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok((bytes, owned_fds))
}

pub(super) fn poll_with_timeout(
    fd: RawFd,
    event: libc::c_short,
    timeout: Option<Duration>,
) -> io::Result<()> {
    let timeout_ms: i32 = match timeout {
        None => -1,
        Some(d) => d.as_millis().min(i32::MAX as u128) as i32,
    };
    let mut pfd = libc::pollfd {
        fd,
        events: event,
        revents: 0,
    };
    loop {
        let ret = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if ret > 0 {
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

/// A listening socket for accepting IPC connections.
///
/// - Linux: `AF_UNIX SOCK_SEQPACKET` with `listen`/`accept`.
/// - macOS: `AF_UNIX SOCK_DGRAM` rendezvous socket; clients connect via fd-passing handshake.
///
/// Also constructable from a pre-bound fd (e.g. received from a parent process).
/// Implements `IntoRawFd` so the fd can be transferred to a child process via `spawn_worker`.
pub struct SeqpacketListener {
    pub inner: OwnedFd,
}

impl SeqpacketListener {
    /// Construct from a pre-bound fd (e.g. received from a parent process via `spawn_worker`).
    pub fn from_owned_fd(fd: OwnedFd) -> Self {
        Self { inner: fd }
    }

    /// Wrap in a Tokio `AsyncFd` for use in async server accept loops.
    ///
    /// Sets the socket to non-blocking mode, then wraps in `AsyncFd<SeqpacketListener>`.
    /// Requires a running Tokio runtime.
    pub fn into_async_listener(self) -> io::Result<AsyncFd<SeqpacketListener>> {
        set_nonblocking(self.inner.as_raw_fd(), true)?;
        AsyncFd::new(self)
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.inner.as_raw_fd()
    }
}

impl AsRawFd for SeqpacketListener {
    fn as_raw_fd(&self) -> RawFd {
        self.inner.as_raw_fd()
    }
}

impl IntoRawFd for SeqpacketListener {
    fn into_raw_fd(self) -> RawFd {
        self.inner.into_raw_fd()
    }
}

/// Exposes the liveness fd for the emulated `SOCK_SEQPACKET` on macos, to avoid blocking the peer
/// on connection close.
pub trait LivenessAware {
    fn liveness_raw_fd(&self) -> Option<RawFd> {
        None
    }
}

impl LivenessAware for OwnedFd {}

/// A connected socket providing message-boundary-preserving IPC.
///
/// - Linux: `AF_UNIX SOCK_SEQPACKET`.
/// - macOS: `AF_UNIX SOCK_DGRAM` socketpair endpoint (4 MiB buffers).
pub struct SeqpacketConn {
    pub(super) inner: OwnedFd,
    /// On macOS, closing any local fd for the peer end of a SOCK_DGRAM socketpair
    /// immediately disconnects this socket, even if the peer is still alive in another
    /// process. Keep `_peer` alive here so the connection remains valid until this
    /// `SeqpacketConn` is dropped.
    #[cfg(target_os = "macos")]
    _peer: Option<OwnedFd>,
    /// macOS only: one end of a liveness pipe.  Client holds the write end, server holds
    /// the read end.  Polling either end for `POLLHUP` detects peer disconnection:
    /// write-end POLLHUP ← server closed read end; read-end POLLHUP ← client closed write end.
    #[cfg(target_os = "macos")]
    liveness: Option<OwnedFd>,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
}

impl LivenessAware for SeqpacketConn {
    #[cfg(target_os = "macos")]
    fn liveness_raw_fd(&self) -> Option<RawFd> {
        self.liveness.as_ref().map(|l| l.as_raw_fd())
    }
}

impl SeqpacketConn {
    pub(super) fn from_owned(
        fd: OwnedFd,
        #[cfg(target_os = "macos")] liveness: Option<OwnedFd>,
    ) -> io::Result<Self> {
        set_nonblocking(fd.as_raw_fd(), true)?;
        Ok(Self {
            inner: fd,
            #[cfg(target_os = "macos")]
            _peer: None,
            #[cfg(target_os = "macos")]
            liveness,
            read_timeout: None,
            write_timeout: None,
        })
    }

    /// Retrieve the peer process's credentials (pid, uid).
    pub fn peer_credentials(&self) -> io::Result<PeerCredentials> {
        get_peer_credentials(self.inner.as_raw_fd())
    }

    /// Non-blocking send. Takes ownership of `data` and returns `Err(WouldBlock)`
    /// if the socket buffer is full.
    ///
    /// Note: `O_NONBLOCK` is always set on `SeqpacketConn` sockets (via `from_owned`), so
    /// `MSG_DONTWAIT` is not needed and is intentionally omitted — on macOS `AF_UNIX SOCK_DGRAM`
    /// socketpairs, `MSG_DONTWAIT` can return EINVAL instead of EAGAIN.
    pub fn try_send_raw(&self, data: Vec<u8>, fds: &[RawFd]) -> io::Result<()> {
        #[cfg(target_os = "macos")]
        self.poll_liveness_pipe()?;
        sendmsg_raw(self.inner.as_raw_fd(), &data, fds, MsgFlags::empty())
    }

    /// Blocking send. Polls for writability (respecting write_timeout), then sends.
    pub fn send_raw_blocking(&self, data: Vec<u8>, fds: &[RawFd]) -> io::Result<()> {
        #[cfg(target_os = "macos")]
        self.poll_liveness_pipe()?;
        let fd = self.inner.as_raw_fd();
        loop {
            match sendmsg_raw(fd, &data, fds, MsgFlags::empty()) {
                Ok(()) => return Ok(()),
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                    poll_with_timeout(fd, libc::POLLOUT, self.write_timeout)?;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Non-blocking receive. Returns `Err(WouldBlock)` if no message available.
    pub fn try_recv_raw(&self, buf: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
        recvmsg_raw(self.inner.as_raw_fd(), buf, MsgFlags::empty())
    }

    /// Non-blocking drain of up to `max` available ack messages. Returns the count drained.
    ///
    /// `max` should be `send_count - ack_count` (the number of outstanding unacknowledged
    /// messages); passing a tight bound avoids initialising more kernel structures than needed
    /// and lets the loop exit without a final `WouldBlock` syscall.
    ///
    /// Acks are always 1-byte payloads with no file descriptors, so a minimal per-slot buffer
    /// suffices. On Linux, `recvmmsg(2)` batches up to 100 receives into a single syscall; on
    /// other platforms individual `try_recv_raw` calls are used instead.
    pub fn drain_acks_nonblocking(&self, max: usize) -> io::Result<usize> {
        if max == 0 {
            return Ok(0);
        }
        #[cfg(target_os = "linux")]
        {
            const BATCH: usize = 100;
            // Only initialise as many slots as we could possibly need.
            let batch = max.min(BATCH);
            // SAFETY: bufs/iovs/msgs are written before being passed to recvmmsg.
            // msg_name and msg_control must be null; all other fields are either set
            // explicitly below or are output-only (msg_flags, msg_len).
            let mut bufs = [const { MaybeUninit::<[u8; 1]>::uninit() }; BATCH];
            let mut iovs = [const { MaybeUninit::<libc::iovec>::uninit() }; BATCH];
            let mut msgs = [const { MaybeUninit::<libc::mmsghdr>::uninit() }; BATCH];
            for i in 0..batch {
                unsafe {
                    (*iovs[i].as_mut_ptr()).iov_base = bufs[i].as_mut_ptr() as *mut libc::c_void;
                    (*iovs[i].as_mut_ptr()).iov_len = 1;
                    (*msgs[i].as_mut_ptr()).msg_hdr.msg_name = std::ptr::null_mut();
                    (*msgs[i].as_mut_ptr()).msg_hdr.msg_namelen = 0;
                    // addr_of_mut avoids creating a mutable reference to an array slot.
                    (*msgs[i].as_mut_ptr()).msg_hdr.msg_iov = iovs[i].as_mut_ptr();
                    (*msgs[i].as_mut_ptr()).msg_hdr.msg_iovlen = 1;
                    (*msgs[i].as_mut_ptr()).msg_hdr.msg_control = std::ptr::null_mut();
                    (*msgs[i].as_mut_ptr()).msg_hdr.msg_controllen = 0;
                }
            }
            let fd = self.inner.as_raw_fd();
            let mut total = 0usize;
            loop {
                let this_batch = (max - total).min(batch) as libc::c_uint;
                let n = unsafe {
                    libc::recvmmsg(
                        fd,
                        msgs[0].as_mut_ptr(),
                        this_batch,
                        libc::MSG_DONTWAIT as _, // seems to be inconsistent, sometimes i32, u32
                        std::ptr::null_mut(),
                    )
                };
                if n < 0 {
                    let e = io::Error::last_os_error();
                    return if e.kind() == io::ErrorKind::WouldBlock {
                        Ok(total)
                    } else {
                        Err(e)
                    };
                }
                let n = n as usize;
                for msg in msgs.iter().take(n) {
                    if unsafe { msg.assume_init_ref() }.msg_len == 0 {
                        return Err(io::Error::from(io::ErrorKind::BrokenPipe));
                    }
                }
                total += n;
                if n < this_batch as usize || total >= max {
                    return Ok(total);
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let mut buf = [0u8; 1];
            let mut total = 0usize;
            loop {
                if total >= max {
                    return Ok(total);
                }
                match self.try_recv_raw(&mut buf) {
                    Ok(_) => total += 1,
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(total),
                    Err(e) => return Err(e),
                }
            }
        }
    }

    /// Blocking receive. Polls for readability (respecting read_timeout), then receives.
    pub fn recv_raw_blocking(&self, buf: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
        let fd = self.inner.as_raw_fd();
        loop {
            match recvmsg_raw(fd, buf, MsgFlags::empty()) {
                Ok(r) => return Ok(r),
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                    // On macOS, also watch the liveness pipe so a peer that disconnects while
                    // we're waiting for a response is detected immediately (BrokenPipe) rather
                    // than only after the full read_timeout elapses.
                    #[cfg(target_os = "macos")]
                    self.poll_readable_with_liveness(self.read_timeout)?;
                    #[cfg(not(target_os = "macos"))]
                    poll_with_timeout(fd, libc::POLLIN, self.read_timeout)?;
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub fn set_read_timeout(&mut self, d: Option<Duration>) -> io::Result<()> {
        self.read_timeout = d;
        Ok(())
    }

    pub fn set_write_timeout(&mut self, d: Option<Duration>) -> io::Result<()> {
        self.write_timeout = d;
        Ok(())
    }

    fn setsockopt_int(&self, optname: libc::c_int, size: usize) -> io::Result<()> {
        let size_c = size as libc::c_int;
        let ret = unsafe {
            libc::setsockopt(
                self.inner.as_raw_fd(),
                libc::SOL_SOCKET,
                optname,
                &size_c as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if ret < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    pub fn set_sndbuf_size(&self, size: usize) -> io::Result<()> {
        set_socket_buffer_size(size);
        self.setsockopt_int(libc::SO_SNDBUF, size)
    }

    pub fn set_rcvbuf_size(&self, size: usize) -> io::Result<()> {
        self.setsockopt_int(libc::SO_RCVBUF, size)
    }

    /// Largest message the kernel accepts on this connection, derived from the actual send
    /// buffer size. That may be lower than requested: Linux caps it at twice
    /// `net.core.wmem_max`.
    pub fn max_send_size(&self) -> usize {
        let mut size: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        let ret = unsafe {
            libc::getsockopt(
                self.inner.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                &mut size as *mut _ as *mut libc::c_void,
                &mut len,
            )
        };
        if ret < 0 {
            return max_message_size();
        }
        // unix_dgram_sendmsg() rejects messages larger than sk_sndbuf - 32 with EMSGSIZE.
        #[cfg(target_os = "linux")]
        let size = size - 32;
        // macOS queues a datagram on the receiving socket along with a 16-byte record of the
        // sender's address, and fails the send with ENOBUFS when both don't fit in its receive
        // buffer. Both ends of a connection get the same buffer size (see `set_dgram_buffers`),
        // so the largest datagram is 16 bytes smaller than our send buffer.
        #[cfg(target_os = "macos")]
        let size = size - 16;
        usize::try_from(size).unwrap_or(0).min(max_message_size())
    }

    /// Convert to an async connection for use in async server dispatch loops.
    pub fn into_async_conn(self) -> io::Result<AsyncConn> {
        AsyncFd::new(self)
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.inner.as_raw_fd()
    }

    /// Closes the sockets of a connection inherited by a fork child from a thread which did not
    /// survive the fork, so that the peer drops the connection.
    ///
    /// # Safety
    ///
    /// The connection must never be used or dropped afterwards, but leaked: its fd numbers may get
    /// reused. That thread may have been in the middle of changing any of its state, so leaking
    /// it is the only safe option anyway.
    pub unsafe fn close_inherited_fds(&self) {
        let fds = [
            Some(self.inner.as_raw_fd()),
            #[cfg(target_os = "macos")]
            self._peer.as_ref().map(|fd| fd.as_raw_fd()),
            #[cfg(target_os = "macos")]
            self.liveness.as_ref().map(|fd| fd.as_raw_fd()),
        ];
        for fd in fds.into_iter().flatten() {
            unsafe { libc::close(fd) };
        }
    }
}

impl AsRawFd for SeqpacketConn {
    fn as_raw_fd(&self) -> RawFd {
        self.inner.as_raw_fd()
    }
}

/// The async connection type on Unix: a Tokio `AsyncFd` wrapping the connection.
///
/// Wraps the full `SeqpacketConn` (not just its raw fd) so that macOS's `_peer` and
/// `liveness` fds stay alive for as long as the async connection is in use.
pub type AsyncConn = AsyncFd<SeqpacketConn>;

/// Async receive on a Tokio `AsyncFd`-wrapped IPC connection.
///
/// Receives into a thread-local buffer of `max_message_size()` bytes (avoids a per-call heap
/// allocation of up to 4 MB; see `with_recv_buf` for how it is kept mostly unresident), then
/// calls `decode` with the received byte slice so the caller can decode in-place without an
/// intermediate `Vec<u8>`.  Zero buffer allocations per call once the thread-local exists.
///
/// The buffer is borrowed only inside the synchronous `try_io` closure and is always released
/// before the next `.await`, so it is safe to reuse across concurrent tasks on the same thread
/// (Tokio's cooperative scheduler never runs two tasks simultaneously on the same thread).
///
/// `decode` is wrapped in `Option` so that the `FnOnce` callback can be moved into the
/// `FnMut` closure required by `try_io`; it is only called once (on successful receive).
///
/// Used by the server dispatch loop (generated by `#[service]` macro).
pub async fn recv_raw_async<F, T, C>(fd: &AsyncFd<C>, decode: F) -> io::Result<(T, Vec<OwnedFd>)>
where
    F: FnOnce(&[u8]) -> T,
    C: AsRawFd + LivenessAware,
{
    // Wrap in Option to satisfy FnMut (take() is only called on successful receive).
    let mut decode = Some(decode);

    // On macOS the connection exposes a liveness fd we watch alongside the data fd so a peer that
    // disconnects while we're waiting for the next message is detected immediately as `BrokenPipe`,
    // instead of waiting forever for a message that will now never arrive.
    let liveness_async = match fd.get_ref().liveness_raw_fd() {
        // SAFETY: `raw` is owned by `*fd.get_ref()`, which outlives this function's `fd`
        // borrow; the BorrowedFd built from it is only used (and dropped) within that same
        // lifetime, never after `fd` itself could have been dropped.
        Some(raw) => Some(AsyncFd::new(unsafe {
            std::os::fd::BorrowedFd::borrow_raw(raw)
        })?),
        None => None,
    };

    loop {
        let mut guard = match &liveness_async {
            Some(liveness_async) => {
                tokio::select! {
                    biased;
                    guard = fd.readable() => guard?,
                    liveness = liveness_async.readable() => {
                        // Peer's liveness pipe write end closed: it disconnected. Consume the
                        // readiness guard so a future poll of this fd doesn't see stale
                        // "not ready" state, then report the connection as gone.
                        drop(liveness?);
                        return Err(io::Error::from(io::ErrorKind::BrokenPipe));
                    }
                }
            }
            None => fd.readable().await?,
        };
        match guard.try_io(|inner| {
            with_recv_buf(|buf| {
                let mut result = recvmsg_raw(inner.as_raw_fd(), buf, MsgFlags::empty());
                // A peer closing with unread data (e.g. acks) resets the connection. Linux reports
                // that before the messages the peer sent earlier: receive those, EOF follows them.
                if matches!(&result, Err(e) if e.raw_os_error() == Some(libc::ECONNRESET)) {
                    result = recvmsg_raw(inner.as_raw_fd(), buf, MsgFlags::empty());
                }
                match result {
                    Err(e) => {
                        // A truncated message filled the whole buffer before being rejected.
                        let touched = match e.raw_os_error() {
                            Some(libc::EMSGSIZE) => buf.len(),
                            _ => 0,
                        };
                        (Err(e), touched)
                    }
                    Ok((n, fds)) => {
                        // recvmsg_raw's &mut borrow of buf has ended; safe to read &buf[..n].
                        #[allow(clippy::unwrap_used)] // SAFETY: take() is only reached once
                        let decoded = unsafe { decode.take().unwrap_unchecked()(&buf[..n]) };
                        (Ok((decoded, fds)), n)
                    }
                }
            })
            .and_then(|result| result)
        }) {
            Ok(Ok(x)) => return Ok(x),
            Ok(Err(e)) => return Err(e),
            Err(_would_block) => continue,
        }
    }
}

/// Async send on a Tokio `AsyncFd`-wrapped IPC connection.
///
/// Used by the server dispatch loop (generated by `#[service]` macro) to send acks and
/// responses without blocking the async thread.
/// Takes ownership of `data` for API symmetry with Windows, where it may remain pending.
pub async fn send_raw_async<C: AsRawFd>(fd: &AsyncFd<C>, data: Vec<u8>) -> io::Result<()> {
    loop {
        let mut guard = fd.writable().await?;
        match guard.try_io(|inner| sendmsg_raw(inner.as_raw_fd(), &data, &[], MsgFlags::empty())) {
            Ok(result) => return result,
            Err(_would_block) => continue,
        }
    }
}

/// Send a response with OS handles, keeping their owner alive until the send completes.
pub async fn send_raw_with_handles_async<C: AsRawFd, T: crate::handles::TransferHandles + Sync>(
    fd: &AsyncFd<C>,
    data: Vec<u8>,
    value: &T,
) -> io::Result<()> {
    let mut sink = crate::handles::FdSink::new();
    let Ok(()) = value.copy_handles(&mut sink);
    loop {
        let mut guard = fd.writable().await?;
        match guard
            .try_io(|inner| sendmsg_raw(inner.as_raw_fd(), &data, sink.fds(), MsgFlags::empty()))
        {
            Ok(result) => return result,
            Err(_would_block) => continue,
        }
    }
}

/// Send `count` 1-byte ack messages using a single `sendmmsg(2)` syscall.
///
/// Used by the server dispatch loop (Linux only) to flush batched acks for fire-and-forget
/// methods in one syscall instead of one `sendmsg` per call.  Best-effort: errors are silently
/// dropped because the client's `send_count`/`ack_count` tracking handles missing acks by
/// waiting for all outstanding ones at the next blocking call.
#[cfg(target_os = "linux")]
pub async fn send_acks_async<C: AsRawFd>(fd: &AsyncFd<C>, count: u32) {
    const MAX_BATCH: usize = crate::ACK_BUFFER_SIZE as usize;
    let count = (count as usize).min(MAX_BATCH);
    if count == 0 {
        return;
    }

    // Only `offset` (a usize) lives across `.await` — keeping the future `Send`.
    // The !Send iovec/mmsghdr arrays are constructed inside the synchronous try_io
    // closure so they never appear in the async state machine.
    let mut offset = 0usize;
    loop {
        let mut guard = match fd.writable().await {
            Ok(g) => g,
            Err(_) => return,
        };
        match guard.try_io(|inner| {
            // Build arrays here (inside the synchronous closure, not across .await) so that
            // !Send *mut c_void pointers never appear in the async state machine.
            // SAFETY: zeroed mmsghdr/iovec are valid initial states; null pointers in unused
            // fields (msg_name, msg_control) are correct — the kernel ignores them for SEQPACKET.
            let ack_byte: u8 = 0;
            let mut iovs: [libc::iovec; MAX_BATCH] = unsafe { core::mem::zeroed() };
            let mut msgs: [libc::mmsghdr; MAX_BATCH] = unsafe { core::mem::zeroed() };
            let batch = count - offset;
            for i in 0..batch {
                iovs[i].iov_base = &ack_byte as *const u8 as *mut libc::c_void;
                iovs[i].iov_len = 1;
                msgs[i].msg_hdr.msg_iov = &mut iovs[i] as *mut libc::iovec;
                msgs[i].msg_hdr.msg_iovlen = 1;
            }
            let n = unsafe {
                libc::sendmmsg(
                    inner.as_raw_fd(),
                    msgs.as_mut_ptr(),
                    batch as libc::c_uint,
                    0,
                )
            };
            if n < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        }) {
            Ok(Ok(sent)) => {
                offset += sent;
                if offset >= count {
                    return;
                }
                // partial send: loop to retry the remainder
            }
            // drop on error:
            // the client may already have terminated and we're processing outstanding messages
            Ok(Err(_)) => return,
            Err(_would_block) => {} // re-register for writability
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_truncated_rights_clamps_bounds_and_skips_negative_fds() {
        let mut pipe = [-1; 2];
        // SAFETY: `pipe` writes two new file descriptors.
        assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);

        let payload_len = 2 * size_of::<libc::c_int>();
        let space = unsafe { libc::CMSG_SPACE(payload_len as libc::c_uint) } as usize;
        let mut storage = vec![0usize; space.div_ceil(size_of::<usize>())];
        let buf =
            unsafe { std::slice::from_raw_parts_mut(storage.as_mut_ptr().cast::<u8>(), space) };

        // Case 1: valid fd alongside -1 (must close pipe[0] and ignore -1).
        unsafe {
            let mut header: libc::msghdr = std::mem::zeroed();
            header.msg_control = buf.as_mut_ptr() as *mut libc::c_void;
            header.msg_controllen = buf.len() as _;
            let cmsg = libc::CMSG_FIRSTHDR(&header);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(payload_len as libc::c_uint) as _;
            let data = libc::CMSG_DATA(cmsg).cast::<libc::c_int>();
            data.add(0).write_unaligned(pipe[0]);
            data.add(1).write_unaligned(-1);
        }
        close_truncated_rights(buf);
        assert_eq!(unsafe { libc::fcntl(pipe[0], libc::F_GETFD) }, -1);

        // Case 2: oversized cmsg_len extending past buf.len() in an unaligned slice (must realign,
        // clamp, and close pipe[1]).
        buf.fill(0);
        unsafe {
            let mut header: libc::msghdr = std::mem::zeroed();
            header.msg_control = buf.as_mut_ptr() as *mut libc::c_void;
            header.msg_controllen = buf.len() as _;
            let cmsg = libc::CMSG_FIRSTHDR(&header);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = (buf.len() + 64) as _;
            let data = libc::CMSG_DATA(cmsg).cast::<libc::c_int>();
            data.add(0).write_unaligned(pipe[1]);
            data.add(1).write_unaligned(-1);
        }
        let mut unaligned = vec![0u8; buf.len() + 1];
        unaligned[1..].copy_from_slice(buf);
        close_truncated_rights(&unaligned[1..]);
        assert_eq!(unsafe { libc::fcntl(pipe[1], libc::F_GETFD) }, -1);
    }
}
