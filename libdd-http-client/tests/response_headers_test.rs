// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Responses whose header values are not visible ASCII are still returned.

use libdd_http_client::{HttpClient, HttpMethod, HttpRequest, HttpResponse};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// A server answering every request with the raw bytes of `response`, one
/// request per connection.
async fn spawn_raw_server(response: &'static [u8]) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut request = Vec::new();
            let mut buf = [0u8; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match socket.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&buf[..n]),
                }
            }
            let _ = socket.write_all(response).await;
        }
    });
    url
}

async fn get(url: &str) -> HttpResponse {
    let client = HttpClient::builder()
        .base_url(url.to_owned())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    client
        .send(HttpRequest::new(HttpMethod::Get, url.to_owned()))
        .await
        .unwrap()
}

fn header<'a>(response: &'a HttpResponse, name: &str) -> Option<&'a str> {
    response
        .headers()
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, v)| v.as_str())
}

#[cfg_attr(miri, ignore)]
#[tokio::test]
async fn utf8_header_value_is_returned_intact() {
    let url = spawn_raw_server(
        b"HTTP/1.1 200 OK\r\nx-test: caf\xc3\xa9\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
    )
    .await;

    let response = get(&url).await;

    assert_eq!(response.status_code(), 200);
    assert_eq!(header(&response, "x-test"), Some("café"));
}

#[cfg_attr(miri, ignore)]
#[tokio::test]
async fn obs_text_header_byte_is_replaced() {
    let url = spawn_raw_server(
        b"HTTP/1.1 200 OK\r\nx-test: caf\xe9\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
    )
    .await;

    let response = get(&url).await;

    assert_eq!(response.status_code(), 200);
    assert_eq!(header(&response, "x-test"), Some("caf\u{FFFD}"));
}
