// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Check that the hyper connector does not resolve names with libc's `getaddrinfo`.
//!
//! glibc's `getaddrinfo` takes process-global locks, such as the one in `__check_pf`. A child
//! forked while a tokio blocking-pool thread is inside it inherits the lock held by a thread
//! that does not exist in the child, so the child's next lookup hangs forever.
//!
//! This test binary defines its own `getaddrinfo`, which every caller linked into the binary
//! uses instead of libc's, and counts the calls.

#![cfg(all(target_os = "linux", feature = "http-client", not(miri)))]

use core::ffi::{c_char, c_int, c_void};
use core::net::Ipv4Addr;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::net::ToSocketAddrs;

use libdd_networking::http_common::{self, Body};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

static GETADDRINFO_CALLS: AtomicUsize = AtomicUsize::new(0);

/// `EAI_FAIL` from `<netdb.h>`, the same on glibc and musl.
const EAI_FAIL: c_int = -4;

#[unsafe(no_mangle)]
extern "C" fn getaddrinfo(
    _node: *const c_char,
    _service: *const c_char,
    _hints: *const c_void,
    _res: *mut *mut c_void,
) -> c_int {
    GETADDRINFO_CALLS.fetch_add(1, Ordering::SeqCst);
    EAI_FAIL
}

async fn serve_one(listener: TcpListener) {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut request = Vec::new();
    let mut buf = [0u8; 1024];
    while !request.ends_with(b"\r\n\r\n") {
        let n = stream.read(&mut buf).await.unwrap();
        assert_ne!(
            n, 0,
            "connection closed before the end of the request headers"
        );
        request.extend_from_slice(&buf[..n]);
    }
    stream
        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
}

#[tokio::test]
async fn connector_resolves_localhost_without_getaddrinfo() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(serve_one(listener));

    let client = http_common::new_default_client();
    let request = http::Request::get(format!("http://localhost:{port}/"))
        .body(Body::empty())
        .unwrap();
    let response = client.request(request).await;

    assert_eq!(
        GETADDRINFO_CALLS.load(Ordering::SeqCst),
        0,
        "the connector resolved localhost with libc's getaddrinfo"
    );
    assert_eq!(response.unwrap().status(), 200);
    server.await.unwrap();

    // The override must be the getaddrinfo libc callers get, or the check above proves nothing.
    assert!(("localhost", port).to_socket_addrs().is_err());
    assert_eq!(GETADDRINFO_CALLS.load(Ordering::SeqCst), 1);
}
