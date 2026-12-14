// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#![cfg(feature = "hyper-proxy")]

mod common;

use common::*;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread::{self, JoinHandle};

fn read_head(stream: &mut std::net::TcpStream) -> String {
    let mut head = Vec::new();
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        let mut chunk = [0u8; 1024];
        let read = stream.read(&mut chunk).expect("read");
        assert!(
            read > 0,
            "connection closed before the request was complete"
        );
        head.extend_from_slice(&chunk[..read]);
    }
    String::from_utf8_lossy(&head).to_ascii_lowercase()
}

/// Plays an HTTP proxy for one tunneled request: accepts the `CONNECT`, then answers the request
/// sent through the tunnel. Returns the `CONNECT` line.
fn serve_once(listener: TcpListener) -> JoinHandle<String> {
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let connect = read_head(&mut stream);
        stream
            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
            .expect("write");
        let _tunneled = read_head(&mut stream);
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .expect("write");
        connect.lines().next().unwrap_or_default().to_owned()
    })
}

#[test]
#[cfg_attr(miri, ignore)]
fn requests_go_through_the_configured_proxy() {
    let proxy = TcpListener::bind("127.0.0.1:0").expect("bind");
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    let server = serve_once(proxy);
    // Nothing listens on the destination: only the proxy can answer.
    let client = Cfg::new("http://destination.invalid")
        .proxy(&proxy_url)
        .build()
        .expect("client");

    let response = client.send(&Req::get("/info")).expect("send");

    assert_eq!(response.status(), 200);
    assert_eq!(response.body(), b"ok");
    let connect = server.join().expect("server thread");
    assert!(
        connect.starts_with("connect destination.invalid:80"),
        "{connect}"
    );
}

#[test]
#[cfg_attr(miri, ignore)]
fn destinations_in_no_proxy_bypass_the_proxy() {
    // The proxy never answers: a request that reaches it would fail.
    let proxy = TcpListener::bind("127.0.0.1:0").expect("bind");
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    let destination = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = destination.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = destination.accept().expect("accept");
        read_head(&mut stream);
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .expect("write");
    });
    let client = Cfg::for_addr(addr)
        .proxy(&proxy_url)
        .no_proxy(" example.test , 127.0.0.1 ,, ")
        .build()
        .expect("client");

    let response = client.send(&Req::get("/info")).expect("send");

    assert_eq!(response.status(), 200);
    server.join().expect("server thread");
    proxy.set_nonblocking(true).expect("nonblocking");
    assert!(proxy.accept().is_err(), "the request reached the proxy");
}

#[test]
#[cfg_attr(miri, ignore)]
fn an_unroutable_proxy_url_is_rejected() {
    let error = Cfg::new("http://localhost")
        .proxy("socks5://proxy:1080")
        .build()
        .err()
        .expect("rejected");
    assert_eq!(
        error.code,
        libdd_http_client_ffi::HttpClientErrorCode::InvalidConfig
    );
}
