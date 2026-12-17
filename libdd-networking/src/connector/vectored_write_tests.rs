// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Checks that every transport reports `is_write_vectored()` (so hyper doesn't flatten large
//! bodies) and that bodies arrive intact over TCP, TLS and Unix sockets, including with a slow
//! reader and with more chunks than hyper's 16-buffer write queue.

use super::*;
use crate::http_common::{self, Body};
use bytes::Bytes;
use core::hash::{Hash, Hasher};
use core::time::Duration;
use hyper::{Request, rt::Write as _};
use std::collections::hash_map::DefaultHasher;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

/// Hash of a whole body. `DefaultHasher::new()` always starts from the same state, so the test
/// and the server (same process) get the same value for the same bytes.
fn hash_of(body: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    body.hash(&mut hasher);
    hasher.finish()
}

/// `count` chunks of `size` bytes with a position dependent pattern.
fn chunks(count: usize, size: usize) -> Vec<Bytes> {
    (0..count)
        .map(|i| {
            Bytes::from(
                (0..size)
                    .map(|j| u8::try_from((i * 31 + j) % 251).unwrap())
                    .collect::<Vec<u8>>(),
            )
        })
        .collect()
}

fn expected(chunks: &[Bytes]) -> (usize, u64) {
    let body = chunks.concat();
    (body.len(), hash_of(&body))
}

/// A body made of one frame per chunk, with the length declared by the caller's
/// `Content-Length` header.
fn chunked_body(chunks: Vec<Bytes>) -> Body {
    Body::boxed(http_body_util::StreamBody::new(futures::stream::iter(
        chunks
            .into_iter()
            .map(|c| Ok::<_, core::convert::Infallible>(http_body::Frame::data(c))),
    )))
}

fn request(url: &str, chunks: Vec<Bytes>) -> Request<Body> {
    let (len, _) = expected(&chunks);
    Request::post(url)
        .header("content-length", len)
        .body(chunked_body(chunks))
        .unwrap()
}

/// Answers `200` with `"<received length>:<hash>"`, reading the body with `read_delay`
/// between 16 KiB reads.
async fn serve_one<S: AsyncRead + AsyncWrite + Unpin>(mut stream: S, read_delay: Duration) {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.unwrap());
    }
    let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
    let len: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .expect("content-length")
        .trim()
        .parse()
        .unwrap();
    let mut received = Vec::with_capacity(len);
    let mut buf = vec![0u8; 16 * 1024];
    while received.len() < len {
        let want = (len - received.len()).min(buf.len());
        let n = stream.read(&mut buf[..want]).await.unwrap();
        assert!(
            n > 0,
            "connection closed after {} of {len} bytes",
            received.len()
        );
        received.extend_from_slice(&buf[..n]);
        if !read_delay.is_zero() {
            tokio::time::sleep(read_delay).await;
        }
    }
    let body = format!("{}:{}", received.len(), hash_of(&received));
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
}

async fn assert_roundtrip(
    client: &http_common::GenericHttpClient<Connector>,
    url: &str,
    chunks: Vec<Bytes>,
) {
    use http_body_util::BodyExt as _;
    let (len, hash) = expected(&chunks);
    let response = tokio::time::timeout(
        Duration::from_secs(30),
        client.request(request(url, chunks)),
    )
    .await
    .expect("request timed out")
    .expect("request failed");
    assert_eq!(response.status(), 200);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body, format!("{len}:{hash}").as_bytes());
}

async fn tcp_server(read_delay: Duration) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        serve_one(stream, read_delay).await;
    });
    format!("http://{addr}/upload")
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn tcp_connection_reports_vectored_writes() {
    let url = tcp_server(Duration::ZERO).await;
    let mut connector = Connector::Http(connect::HttpConnector::new());
    let stream = connector
        .build_conn_stream(url.parse().unwrap(), false)
        .await
        .unwrap();
    assert!(matches!(stream, conn_stream::ConnStream::Tcp { .. }));
    assert!(stream.is_write_vectored());
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn tcp_large_single_chunk_body_roundtrip() {
    let url = tcp_server(Duration::ZERO).await;
    let client =
        http_common::new_default_client_with(Connector::Http(connect::HttpConnector::new()));
    assert_roundtrip(&client, &url, chunks(1, 8 * 1024 * 1024)).await;
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn tcp_many_chunks_slow_reader_roundtrip() {
    // More chunks than hyper's 16-buffer queue, with a slow reader to force partial writes.
    let url = tcp_server(Duration::from_millis(1)).await;
    let client =
        http_common::new_default_client_with(Connector::Http(connect::HttpConnector::new()));
    assert_roundtrip(&client, &url, chunks(40, 64 * 1024)).await;
}

#[cfg(unix)]
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn uds_connection_reports_vectored_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vectored.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let accept = tokio::spawn(async move { listener.accept().await.unwrap() });

    let uri = uds::socket_path_to_uri(&path).unwrap();
    let stream = conn_stream::ConnStream::from_uds_uri(uri).await.unwrap();
    assert!(matches!(stream, conn_stream::ConnStream::Udp { .. }));
    assert!(stream.is_write_vectored());
    accept.await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn uds_many_chunks_slow_reader_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vectored.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        serve_one(stream, Duration::from_millis(1)).await;
    });

    let base = uds::socket_path_to_uri(&path).unwrap();
    let url = format!(
        "{}://{}/upload",
        base.scheme_str().unwrap(),
        base.authority().unwrap()
    );
    let client =
        http_common::new_default_client_with(Connector::Http(connect::HttpConnector::new()));
    assert_roundtrip(&client, &url, chunks(40, 64 * 1024)).await;
}

// Needs the ring provider, which `fips` doesn't enable.
#[cfg(feature = "https")]
mod tls {
    use super::*;
    use alloc::sync::Arc;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

    async fn tls_server(read_delay: Duration) -> (String, Connector) {
        let rcgen::CertifiedKey { cert, key_pair } =
            rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());

        let server_config = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pair.serialize_der())),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));

        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(CertificateDer::from(cert.der().to_vec()))
            .unwrap();
        let client_config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let stream = acceptor.accept(stream).await.unwrap();
            serve_one(stream, read_delay).await;
        });

        (
            format!("https://localhost:{port}/upload"),
            Connector::Https(https::build_https_connector(client_config)),
        )
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn tls_connection_reports_vectored_writes() {
        let (url, mut connector) = tls_server(Duration::ZERO).await;
        let stream = connector
            .build_conn_stream(url.parse().unwrap(), true)
            .await
            .unwrap();
        assert!(matches!(stream, conn_stream::ConnStream::Tls { .. }));
        assert!(stream.is_write_vectored());
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn tls_many_chunks_slow_reader_roundtrip() {
        let (url, connector) = tls_server(Duration::from_millis(1)).await;
        let client = http_common::new_default_client_with(connector);
        assert_roundtrip(&client, &url, chunks(40, 64 * 1024)).await;
    }
}
