// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Check that `prepare_for_fork` keeps a child forked mid-initialization of the default connector
//! from inheriting it half-built; its own binary, as the connector is process-wide.

// Roots load from `SSL_CERT_FILE` on Linux only, and need a crypto provider (`https`/`fips`):
// without either, building the connector fails before it opens `SSL_CERT_FILE`.
#![cfg(all(
    target_os = "linux",
    any(feature = "https", feature = "fips"),
    not(feature = "use_webpki_roots"),
    not(miri)
))]

// The crate lints require `alloc`/`core` imports over their `std` aliases; `alloc`
// needs an explicit `extern crate` in integration tests.
extern crate alloc;

use alloc::ffi::CString;
use core::time::Duration;
use std::fs::OpenOptions;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::time::Instant;

use libdd_networking::connector::Connector;

#[test]
fn child_forked_while_the_default_connector_is_built_can_use_it() {
    // Point the root certificates at a FIFO: building the connector blocks reading it until this
    // test closes the write end, which holds the build mid-initialization for as long as needed.
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("roots.pem");
    let fifo_c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(
        unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) },
        0,
        "mkfifo failed"
    );
    // SAFETY: no other thread runs yet.
    unsafe { std::env::set_var("SSL_CERT_FILE", &fifo) };

    let builder = std::thread::spawn(|| drop(Connector::default()));

    // A non-blocking open for writing only succeeds once the builder has the read end open, i.e.
    // once it is inside the connector's initializer.
    let deadline = Instant::now() + Duration::from_secs(10);
    let writer = loop {
        match OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
        {
            Ok(writer) => break writer,
            Err(e) if e.raw_os_error() == Some(libc::ENXIO) => {
                assert!(
                    Instant::now() < deadline,
                    "the connector never read the roots"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(e) => panic!("cannot open the roots FIFO: {e}"),
        }
    };

    // Let the build finish only once `prepare_for_fork` below is (very likely) waiting on it;
    // an empty roots file just makes the connector fall back to plain HTTP.
    let finisher = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        drop(writer);
    });

    libdd_networking::prepare_for_fork();

    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork failed: {}", io::Error::last_os_error());
    if pid == 0 {
        let used = std::panic::catch_unwind(|| drop(Connector::default()));
        // SAFETY: leave without running the parent's inherited exit handlers.
        unsafe { libc::_exit(if used.is_ok() { 0 } else { 1 }) };
    }

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut status = 0;
    loop {
        let waited = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if waited == pid {
            break;
        }
        assert_eq!(waited, 0, "waitpid failed: {}", io::Error::last_os_error());
        if Instant::now() >= deadline {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, &mut status, 0);
            }
            panic!("child blocked on the default connector it inherited mid-initialization");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(libc::WIFEXITED(status), "child did not exit: {status}");
    assert_eq!(
        libc::WEXITSTATUS(status),
        0,
        "child failed to use the connector"
    );

    finisher.join().unwrap();
    builder.join().unwrap();
}
