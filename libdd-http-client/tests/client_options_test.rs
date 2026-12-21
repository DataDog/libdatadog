// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Client-level request handling shared by all backends: default headers and request validation.

use httpmock::prelude::*;
use libdd_http_client::{HttpClient, HttpMethod, HttpRequest};
use std::time::Duration;

fn ensure_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

#[cfg_attr(miri, ignore)]
#[tokio::test]
async fn default_headers_are_sent_and_request_headers_replace_them() {
    ensure_crypto_provider();
    let server = MockServer::start_async().await;
    let mock = server
        .mock_async(|when, then| {
            when.method(GET)
                .path("/h")
                .header("x-keep", "default")
                .header("x-replace", "request");
            then.status(200);
        })
        .await;

    let client = HttpClient::builder()
        .base_url(server.url("/"))
        .timeout(Duration::from_secs(5))
        .default_header("X-Keep", "default")
        .default_headers([("X-Replace", "default")])
        .build()
        .unwrap();
    let req =
        HttpRequest::new(HttpMethod::Get, server.url("/h")).with_header("x-REPLACE", "request");
    client.send(req).await.unwrap();
    mock.assert_async().await;
}

#[cfg_attr(miri, ignore)]
#[tokio::test]
async fn a_request_with_both_a_body_and_multipart_parts_is_rejected() {
    use libdd_http_client::{HttpClientError, MultipartPart};
    ensure_crypto_provider();
    let client = HttpClient::new("http://127.0.0.1:1".to_owned(), Duration::from_secs(1)).unwrap();
    let req = HttpRequest::new(HttpMethod::Post, "/x".to_owned())
        .with_body(b"a".to_vec())
        .with_multipart_part(MultipartPart::new("f", b"b".to_vec()));
    let result = client.send(req).await;
    assert!(
        matches!(result, Err(HttpClientError::InvalidConfig(_))),
        "{result:?}"
    );
}
