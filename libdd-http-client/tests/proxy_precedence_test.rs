// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Scheme-specific proxies take precedence over the `all` proxy, and `no_proxy`
//! entries bypass the proxy, on every backend that can proxy.
#![cfg(any(feature = "reqwest-backend", feature = "hyper-proxy"))]

use libdd_http_client::{HttpClient, HttpMethod, HttpRequest, ProxyConfig};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// A proxy stand-in counting the connections it receives, whatever they ask,
/// and how many of them carried `Proxy-Authorization`.
async fn spawn_counting_proxy() -> (String, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let authorized = Arc::new(AtomicUsize::new(0));
    let (counter, auth_counter) = (hits.clone(), authorized.clone());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 1024];
            let n = socket.read(&mut buf).await.unwrap_or(0);
            if String::from_utf8_lossy(&buf[..n])
                .to_ascii_lowercase()
                .contains("proxy-authorization:")
            {
                auth_counter.fetch_add(1, Ordering::SeqCst);
            }
            let _ = socket
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\ncontent-length: 0\r\n\r\n")
                .await;
        }
    });
    (url, hits, authorized)
}

/// A destination answering every request with `200 OK`.
async fn spawn_destination() -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                .await;
        }
    });
    addr
}

/// Sends a request to `url` through `proxy`, returning the response status if
/// one came back. Most tests ignore it and only check which proxy received the
/// request.
async fn send(proxy: &ProxyConfig, url: &str) -> Option<u16> {
    let client = HttpClient::builder()
        .base_url(url.to_owned())
        .timeout(Duration::from_secs(5))
        .proxy(proxy.clone())
        .build()
        .unwrap();
    client
        .send(HttpRequest::new(HttpMethod::Get, url.to_owned()))
        .await
        .ok()
        .map(|response| response.status_code())
}

#[cfg_attr(miri, ignore)]
#[tokio::test]
async fn scheme_specific_proxies_take_precedence_over_all() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (all_url, all_hits, _) = spawn_counting_proxy().await;
    let (http_url, http_hits, _) = spawn_counting_proxy().await;
    let (https_url, https_hits, _) = spawn_counting_proxy().await;
    let hits = || [&all_hits, &http_hits, &https_hits].map(|hits| hits.swap(0, Ordering::SeqCst));

    let all_and_http = ProxyConfig::all(&all_url).with_http(&http_url);
    send(&all_and_http, "http://example.invalid/").await;
    assert_eq!(
        hits(),
        [0, 1, 0],
        "http destination with all + http proxies"
    );
    send(&all_and_http, "https://example.invalid/").await;
    assert_eq!(
        hits(),
        [1, 0, 0],
        "https destination with all + http proxies"
    );

    let http_and_https = ProxyConfig::http(&http_url).with_https(&https_url);
    send(&http_and_https, "http://example.invalid/").await;
    assert_eq!(
        hits(),
        [0, 1, 0],
        "http destination with http + https proxies"
    );
    send(&http_and_https, "https://example.invalid/").await;
    assert_eq!(
        hits(),
        [0, 0, 1],
        "https destination with http + https proxies"
    );
}

#[cfg_attr(miri, ignore)]
#[tokio::test]
async fn the_all_proxy_credentials_never_reach_a_scheme_specific_proxy() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (all_url, all_hits, _) = spawn_counting_proxy().await;
    let (http_url, http_hits, http_authorized) = spawn_counting_proxy().await;
    let all_with_credentials = all_url.replacen("http://", "http://user:secret@", 1);

    let proxy = ProxyConfig::all(all_with_credentials).with_http(&http_url);
    send(&proxy, "http://example.invalid/").await;
    assert_eq!(all_hits.load(Ordering::SeqCst), 0);
    assert_eq!(http_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        http_authorized.load(Ordering::SeqCst),
        0,
        "the http proxy received the all proxy's credentials"
    );
}

#[cfg_attr(miri, ignore)]
#[tokio::test]
async fn a_wildcard_no_proxy_bypasses_the_proxy_for_ip_destinations() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (proxy_url, proxy_hits, _) = spawn_counting_proxy().await;
    let destination = spawn_destination().await;

    let proxy = ProxyConfig::all(proxy_url).with_no_proxy(["*".to_owned()]);
    let status = send(&proxy, &format!("http://{destination}/")).await;
    assert_eq!(
        proxy_hits.load(Ordering::SeqCst),
        0,
        "the request reached the proxy"
    );
    assert_eq!(status, Some(200));
}

#[cfg_attr(miri, ignore)]
#[tokio::test]
async fn no_proxy_entries_match_hosts_case_insensitively() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (proxy_url, proxy_hits, _) = spawn_counting_proxy().await;
    let destination = spawn_destination().await;

    let proxy = ProxyConfig::all(proxy_url).with_no_proxy(["LOCALHOST".to_owned()]);
    let status = send(&proxy, &format!("http://localhost:{}/", destination.port())).await;
    assert_eq!(
        proxy_hits.load(Ordering::SeqCst),
        0,
        "the request reached the proxy"
    );
    assert_eq!(status, Some(200));
}
