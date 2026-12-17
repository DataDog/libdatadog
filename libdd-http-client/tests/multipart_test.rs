// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use httpmock::prelude::*;
use libdd_http_client::{HttpClient, HttpMethod, HttpRequest, MultipartPart};
use std::time::Duration;

fn ensure_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

#[cfg_attr(miri, ignore)]
#[tokio::test]
async fn test_multipart_upload() {
    ensure_crypto_provider();
    let server = MockServer::start_async().await;

    let mock = server
        .mock_async(|when, then| {
            when.method(POST).path("/upload");
            then.status(200).body("ok");
        })
        .await;

    let client = HttpClient::new(server.url("/"), Duration::from_secs(5)).unwrap();

    let req = HttpRequest::new(HttpMethod::Post, server.url("/upload"))
        .with_multipart_part(
            MultipartPart::new("metadata", br#"{"case_id":"123"}"#.as_slice())
                .with_content_type("application/json"),
        )
        .with_multipart_part(
            MultipartPart::new("file", b"binary data here".as_slice())
                .with_filename("data.bin")
                .with_content_type("application/octet-stream"),
        );

    let response = client.send(req).await.unwrap();
    assert_eq!(response.status_code(), 200);

    mock.assert_async().await;
}

#[cfg_attr(miri, ignore)]
#[tokio::test]
async fn test_multipart_sets_content_type() {
    ensure_crypto_provider();
    let server = MockServer::start_async().await;

    let mock = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/upload")
                .header_exists("content-type");
            then.status(200).body("ok");
        })
        .await;

    let client = HttpClient::new(server.url("/"), Duration::from_secs(5)).unwrap();

    let req = HttpRequest::new(HttpMethod::Post, server.url("/upload"))
        .with_multipart_part(MultipartPart::new("field", b"value".as_slice()));

    let response = client.send(req).await.unwrap();
    assert_eq!(response.status_code(), 200);

    mock.assert_async().await;
}

#[cfg_attr(miri, ignore)]
#[tokio::test]
async fn test_multipart_replaces_an_existing_content_type() {
    ensure_crypto_provider();
    let server = MockServer::start_async().await;
    let mock = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/upload")
                .header_prefix("content-type", "multipart/form-data; boundary=")
                .header_count("^content-type$", ".*", 1);
            then.status(200);
        })
        .await;
    let client = HttpClient::new(server.url("/"), Duration::from_secs(5)).unwrap();

    for name in ["Content-Type", "content-type"] {
        let req = HttpRequest::new(HttpMethod::Post, server.url("/upload"))
            .with_header(name, "application/json")
            .with_multipart_part(MultipartPart::new("p", b"v".as_slice()));
        client.send(req).await.unwrap();
    }

    mock.assert_calls_async(2).await;
}

/// Requests received by a [`raw_server`]: the lower-cased request head and the body.
type Received = (String, Vec<u8>);

/// A raw HTTP server that records every request completely. The first `drop_first` connections
/// are closed without a response, to make the client retry.
fn raw_server(drop_first: usize) -> (String, std::sync::mpsc::Receiver<Received>) {
    use std::io::{Read, Write};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for (index, stream) in listener.incoming().flatten().enumerate() {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let mut stream = stream;
                if index < drop_first {
                    return;
                }
                let mut data = Vec::new();
                let mut buf = vec![0u8; 64 * 1024];
                let (head_end, content_length) = loop {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    data.extend_from_slice(&buf[..n]);
                    if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&data[..pos]).to_ascii_lowercase();
                        let length = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .map_or(0, |v| v.trim().parse::<usize>().unwrap());
                        break (pos + 4, length);
                    }
                };
                while data.len() < head_end + content_length {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    data.extend_from_slice(&buf[..n]);
                }
                let head = String::from_utf8_lossy(&data[..head_end]).to_ascii_lowercase();
                let body = data[head_end..head_end + content_length].to_vec();
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                );
                let _ = tx.send((head, body));
            });
        }
    });
    (url, rx)
}

/// A request with a small JSON part, a 300 kB binary part and an empty part, and the data of the
/// parts that must show up verbatim in the body.
fn large_multipart_request(url: &str) -> (HttpRequest, Vec<Vec<u8>>) {
    let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let metadata = br#"{"case_id":"123"}"#.to_vec();
    let req = HttpRequest::new(HttpMethod::Post, format!("{url}/upload"))
        .with_multipart_part(
            MultipartPart::new("metadata", metadata.clone()).with_content_type("application/json"),
        )
        .with_multipart_part(
            MultipartPart::new("file", big.clone())
                .with_filename("data.bin")
                .with_content_type("application/octet-stream"),
        )
        .with_multipart_part(MultipartPart::new("empty", Vec::new()));
    (req, vec![metadata, big])
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Checks what the server received, independently of the backend (the boundary and the exact
/// framing differ between backends): an exact `Content-Length` and no chunked encoding, a
/// well-formed multipart body for the boundary announced in `Content-Type`, and every part's
/// data present verbatim and in order.
fn assert_multipart_received(head: &str, body: &[u8], part_data: &[Vec<u8>]) {
    assert!(
        head.contains(&format!("content-length: {}", body.len())),
        "head: {head}"
    );
    assert!(!head.contains("transfer-encoding"), "head: {head}");

    let boundary = head
        .lines()
        .find_map(|l| l.strip_prefix("content-type: multipart/form-data; boundary="))
        .expect("multipart content-type")
        .trim();
    // The head is lower-cased by the server: the boundary must be compared case-insensitively.
    let body_lower = body.to_ascii_lowercase();
    let opening = format!("--{boundary}\r\n");
    let closing = format!("--{boundary}--\r\n");
    assert!(body_lower.starts_with(opening.as_bytes()));
    assert!(body_lower.ends_with(closing.as_bytes()));
    // Three parts: three opening delimiters, then the closing one.
    assert_eq!(
        body_lower
            .windows(opening.len())
            .filter(|w| *w == opening.as_bytes())
            .count(),
        3
    );

    let mut from = 0;
    for data in part_data {
        let at = find(&body[from..], data).expect("part data present, in order");
        from += at + data.len();
    }
}

#[cfg_attr(miri, ignore)]
#[tokio::test]
async fn test_multipart_body_has_a_content_length_and_arrives_intact() {
    ensure_crypto_provider();
    let (url, received) = raw_server(0);
    let client = HttpClient::new(url.clone(), Duration::from_secs(10)).unwrap();
    let (req, part_data) = large_multipart_request(&url);

    let response = client.send(req).await.unwrap();
    assert_eq!(response.status_code(), 200);

    let (head, body) = received.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_multipart_received(&head, &body, &part_data);
}

#[cfg_attr(miri, ignore)]
#[tokio::test]
async fn test_multipart_body_is_rebuilt_on_each_retry() {
    ensure_crypto_provider();
    // The first two connections are closed without an answer: the third attempt must still send
    // the complete payload.
    let (url, received) = raw_server(2);
    let client = HttpClient::builder()
        .base_url(url.clone())
        .timeout(Duration::from_secs(10))
        .retry(
            libdd_http_client::RetryConfig::new()
                .max_retries(3)
                .with_jitter(false)
                .initial_delay(Duration::from_millis(10)),
        )
        .build()
        .unwrap();
    let (req, part_data) = large_multipart_request(&url);

    let response = client.send(req).await.unwrap();
    assert_eq!(response.status_code(), 200);

    let (head, body) = received.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_multipart_received(&head, &body, &part_data);
}
