// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use httpmock::prelude::*;
use libdd_http_client::{
    HttpClient, HttpClientError, HttpMethod, HttpRequest, MultipartPart, RetryConfig,
};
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

/// A request with a small JSON part, a 300 kB binary part and an empty part, and the data of the
/// parts that must show up verbatim in the body.
fn large_multipart_request(url: String) -> (HttpRequest, Vec<Vec<u8>>) {
    let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let metadata = br#"{"case_id":"123"}"#.to_vec();
    let req = HttpRequest::new(HttpMethod::Post, url)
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

/// Whether `req` is a well-formed multipart request carrying `part_data`, independently of the
/// backend (the boundary and the exact framing differ between backends): an exact
/// `Content-Length` and no chunked encoding, a body delimited by the boundary announced in
/// `Content-Type`, and every part's data present verbatim and in order.
fn is_expected_multipart(req: &HttpMockRequest, part_data: &[Vec<u8>]) -> bool {
    let header = |name: &str| {
        req.headers_vec()
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    };
    let body = req.body_ref();

    let Some(boundary) =
        header("content-type").and_then(|ct| ct.strip_prefix("multipart/form-data; boundary="))
    else {
        return false;
    };
    let opening = format!("--{boundary}\r\n");
    let closing = format!("--{boundary}--\r\n");
    // Three parts: three opening delimiters, then the closing one.
    let openings = body
        .windows(opening.len())
        .filter(|w| *w == opening.as_bytes())
        .count();

    let mut from = 0;
    let in_order = part_data
        .iter()
        .all(|data| match find(&body[from..], data) {
            Some(at) => {
                from += at + data.len();
                true
            }
            None => false,
        });

    header("content-length").is_some_and(|l| l == body.len().to_string())
        && header("transfer-encoding").is_none()
        && body.starts_with(opening.as_bytes())
        && body.ends_with(closing.as_bytes())
        && openings == 3
        && in_order
}

#[cfg_attr(miri, ignore)]
#[tokio::test]
async fn test_multipart_body_has_a_content_length_and_arrives_intact() {
    ensure_crypto_provider();
    let server = MockServer::start_async().await;
    let (req, part_data) = large_multipart_request(server.url("/upload"));

    let mock = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/upload")
                .is_true(move |req| is_expected_multipart(req, &part_data));
            then.status(200);
        })
        .await;
    let client = HttpClient::new(server.url("/"), Duration::from_secs(10)).unwrap();

    let response = client.send(req).await.unwrap();
    assert_eq!(response.status_code(), 200);

    mock.assert_calls_async(1).await;
}

#[cfg_attr(miri, ignore)]
#[tokio::test]
async fn test_multipart_body_is_rebuilt_on_each_retry() {
    ensure_crypto_provider();
    let server = MockServer::start_async().await;
    let (req, part_data) = large_multipart_request(server.url("/upload"));

    // The mock only matches complete, well-formed payloads, and the 503 makes the client retry:
    // every attempt must carry the whole payload again.
    let mock = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/upload")
                .is_true(move |req| is_expected_multipart(req, &part_data));
            then.status(503);
        })
        .await;
    let client = HttpClient::builder()
        .base_url(server.url("/"))
        .timeout(Duration::from_secs(10))
        .retry(
            RetryConfig::new()
                .max_retries(2)
                .with_jitter(false)
                .initial_delay(Duration::from_millis(10)),
        )
        .build()
        .unwrap();

    let result = client.send(req).await;
    assert!(matches!(
        result,
        Err(HttpClientError::RequestFailed { status: 503, .. })
    ));

    mock.assert_calls_async(3).await;
}
