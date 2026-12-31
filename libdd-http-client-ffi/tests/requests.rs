// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

mod common;

use common::*;
use httpmock::prelude::*;
use libdd_http_client_ffi::*;
use libdd_types_ffi::CharSlice;
use libdd_types_ffi::slice::ByteSlice;
use std::ptr::NonNull;
use std::sync::Arc;
use std::thread;

/// A client for requests that fail before anything is sent.
fn offline_client() -> Client {
    Cfg::new("http://localhost").build().expect("client")
}

#[test]
#[cfg_attr(miri, ignore)]
fn every_method_is_supported() {
    let server = MockServer::start();
    let client = Cfg::new(server.base_url()).build().expect("client");

    for (method, mock_method) in [
        (HttpMethod::Get, Method::GET),
        (HttpMethod::Post, Method::POST),
        (HttpMethod::Put, Method::PUT),
        (HttpMethod::Delete, Method::DELETE),
        (HttpMethod::Head, Method::HEAD),
        (HttpMethod::Patch, Method::PATCH),
        (HttpMethod::Options, Method::OPTIONS),
    ] {
        let mock = server.mock(|when, then| {
            when.method(mock_method).path("/m");
            then.status(200).body("ok");
        });

        let response = client.send(&Req::new(method, "/m")).expect("send");

        assert_eq!(response.status(), 200);
        mock.assert();
    }
}

#[test]
#[cfg_attr(miri, ignore)]
fn post_sends_a_binary_body_and_its_headers_unchanged() {
    let server = MockServer::start();
    // The body is not valid UTF-8, so only its length can be matched.
    let mock = server.mock(|when, then| {
        when.method(POST)
            .path("/v0.4/traces")
            .header("content-type", "application/msgpack")
            .header("x-datadog-trace-count", "3")
            .header("content-length", "7");
        then.status(200);
    });
    let client = Cfg::new(server.base_url()).build().expect("client");

    let request = Req::post("/v0.4/traces")
        .header("Content-Type", "application/msgpack")
        .header("X-Datadog-Trace-Count", "3")
        .body(vec![0x00, 0xff, 0x92, 0xa1, b'a', 0x00, 0x80]);
    client.send(&request).expect("send");

    mock.assert();
}

#[test]
#[cfg_attr(miri, ignore)]
fn post_sends_a_payload_as_large_as_a_trace_chunk() {
    let size = 5 * 1024 * 1024;
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method(POST)
            .path("/big")
            .header("content-length", size.to_string());
        then.status(200);
    });
    let client = Cfg::new(server.base_url())
        .timeout_ms(30_000)
        .build()
        .expect("client");

    let response = client
        .send(&Req::post("/big").body(vec![0xab; size]))
        .expect("send");

    assert_eq!(response.status(), 200);
    mock.assert();
}

#[test]
#[cfg_attr(miri, ignore)]
fn a_relative_url_is_appended_to_the_base_url_with_its_query() {
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method(GET)
            .path("/v0.7/config")
            .query_param("a", "1")
            .query_param("b", "two");
        then.status(200);
    });
    let client = Cfg::new(server.base_url()).build().expect("client");

    client
        .send(&Req::get("/v0.7/config?a=1&b=two"))
        .expect("send");

    mock.assert();
}

#[test]
#[cfg_attr(miri, ignore)]
fn an_absolute_url_ignores_the_base_url() {
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.path("/abs");
        then.status(200);
    });
    // The base URL is unreachable: only the absolute URL can succeed.
    let client = Cfg::for_addr(refused_addr()).build().expect("client");

    let response = client.send(&Req::get(server.url("/abs"))).expect("send");

    assert_eq!(response.status(), 200);
    mock.assert();
}

#[cfg_attr(
    miri,
    ignore = "prohibitively slow under miri (~290s via Connector::default()); covered by client::tests::an_absolute_url_with_another_scheme_than_the_base_is_an_invalid_argument"
)]
#[test]
fn an_absolute_url_with_another_scheme_than_the_base_is_an_invalid_argument() {
    let error = offline_client()
        .send(&Req::get("https://localhost:1/x"))
        .err()
        .expect("scheme mismatch");

    assert_eq!(error.code, HttpClientErrorCode::InvalidArgument);
}

#[test]
#[cfg_attr(miri, ignore)]
fn a_cross_origin_redirect_is_returned_and_not_followed() {
    let origin = MockServer::start();
    let target = MockServer::start();
    let redirect = origin.mock(|when, then| {
        when.method(POST).path("/redirect");
        then.status(307).header("Location", target.url("/target"));
    });
    let reached = target.mock(|when, then| {
        when.path_prefix("/");
        then.status(200);
    });
    let client = Cfg::new(origin.base_url())
        .default_header("DD-API-KEY", "secret")
        .build()
        .expect("client");

    let response = client
        .send(&Req::post("/redirect").body(b"payload".to_vec()))
        .expect("send");

    assert_eq!(response.status(), 307);
    assert_eq!(response.header("location"), Some(target.url("/target")));
    redirect.assert();
    // Nothing reaches the other origin, so neither the API key nor the body does.
    reached.assert_calls(0);
}

#[test]
#[cfg_attr(miri, ignore)]
fn default_headers_are_sent_with_every_request() {
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.header("datadog-meta-lang", "ruby")
            .header("datadog-meta-tracer-version", "2.0.0");
        then.status(200);
    });
    let client = Cfg::new(server.base_url())
        .default_header("Datadog-Meta-Lang", "ruby")
        .default_header("Datadog-Meta-Tracer-Version", "2.0.0")
        .build()
        .expect("client");

    client.send(&Req::get("/a")).expect("first");
    client.send(&Req::get("/b")).expect("second");

    mock.assert_calls(2);
}

#[test]
#[cfg_attr(miri, ignore)]
fn request_headers_replace_default_headers_case_insensitively() {
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.header("x-override", "request")
            .header("x-keep", "default")
            .header("x-extra", "1");
        then.status(200);
    });
    let client = Cfg::new(server.base_url())
        .default_header("X-Override", "default")
        .default_header("X-Keep", "default")
        .build()
        .expect("client");

    client
        .send(
            &Req::get("/h")
                .header("x-override", "request")
                .header("X-Extra", "1"),
        )
        .expect("send");

    mock.assert();
}

#[cfg_attr(
    miri,
    ignore = "prohibitively slow under miri (~320-386s via Connector::default()); FFI header slice handling is covered by lifecycle::one_offline_client_covers_the_miri_lifecycle_and_slice_handling"
)]
#[test]
fn an_invalid_header_name_is_rejected() {
    let error = offline_client()
        .send(&Req::get("/h").header("bad header", "v"))
        .err()
        .expect("invalid header name");

    assert_eq!(error.code, HttpClientErrorCode::InvalidArgument);
}

#[cfg_attr(
    miri,
    ignore = "prohibitively slow under miri (~322-393s via Connector::default()); retry behavior has no unsafe in path"
)]
#[test]
fn a_malformed_request_is_not_retried() {
    let client = Cfg::new("http://localhost")
        .retries(3, 5_000)
        .build()
        .expect("client");
    let started = std::time::Instant::now();

    let error = client
        .send(&Req::get("/h").header("bad header", "v"))
        .err()
        .expect("invalid header name");

    assert_eq!(error.code, HttpClientErrorCode::InvalidArgument);
    assert!(started.elapsed() < std::time::Duration::from_secs(4));
}

#[cfg_attr(
    miri,
    ignore = "prohibitively slow under miri (~291s via Connector::default()); URL parsing has no unsafe in path"
)]
#[test]
fn a_malformed_absolute_url_is_an_invalid_argument() {
    let error = offline_client()
        .send(&Req::get("http://exa mple/x"))
        .err()
        .expect("malformed url");

    assert_eq!(error.code, HttpClientErrorCode::InvalidArgument);
}

#[cfg(feature = "reqwest-backend")]
#[test]
fn an_invalid_multipart_content_type_is_an_invalid_argument() {
    let error = offline_client()
        .send(&Req::post("/x").part(Part::new("p", b"v").content_type("not a mime")))
        .err()
        .expect("invalid content type");

    assert_eq!(error.code, HttpClientErrorCode::InvalidArgument);
}

#[test]
#[cfg_attr(miri, ignore)]
fn a_multipart_body_is_encoded_with_its_parts() {
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method(POST)
            .path("/debugger/v1/diagnostics")
            .header_prefix("content-type", "multipart/form-data; boundary=")
            .body_includes(r#"name="event""#)
            .body_includes(r#"filename="event.json""#)
            .body_includes("application/json")
            .body_includes(r#"{"a":1}"#)
            .body_includes(r#"name="file""#)
            .body_includes(r#"filename="archive.zip""#)
            .body_includes("archive-content");
        then.status(200);
    });
    let client = Cfg::new(server.base_url()).build().expect("client");

    let request = Req::post("/debugger/v1/diagnostics")
        .part(
            Part::new("event", br#"{"a":1}"#)
                .filename("event.json")
                .content_type("application/json"),
        )
        .part(
            Part::new("file", b"archive-content")
                .filename("archive.zip")
                .content_type("application/octet-stream"),
        );
    client.send(&request).expect("send");

    mock.assert();
}

/// Expects a multipart request that carries exactly one `Content-Type`.
fn multipart_mock(server: &MockServer) -> httpmock::Mock<'_> {
    server.mock(|when, then| {
        when.method(POST)
            .header_prefix("content-type", "multipart/form-data; boundary=")
            .header_count("^content-type$", ".*", 1);
        then.status(200);
    })
}

#[test]
#[cfg_attr(miri, ignore)]
fn multipart_replaces_a_default_content_type() {
    let server = MockServer::start();
    let mock = multipart_mock(&server);
    let client = Cfg::new(server.base_url())
        .default_header("Content-Type", "application/json")
        .build()
        .expect("client");

    client
        .send(&Req::post("/upload").part(Part::new("p", b"v")))
        .expect("send");

    mock.assert();
}

#[test]
#[cfg_attr(miri, ignore)]
fn multipart_replaces_a_request_content_type() {
    let server = MockServer::start();
    let mock = multipart_mock(&server);
    let client = Cfg::new(server.base_url()).build().expect("client");

    client
        .send(
            &Req::post("/upload")
                .header("content-type", "text/plain")
                .part(Part::new("p", b"v")),
        )
        .expect("send");

    mock.assert();
}

#[test]
#[cfg_attr(miri, ignore)]
fn a_default_content_type_still_applies_without_multipart() {
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method(POST)
            .header("content-type", "application/json")
            .header_count("^content-type$", ".*", 1);
        then.status(200);
    });
    let client = Cfg::new(server.base_url())
        .default_header("Content-Type", "application/json")
        .build()
        .expect("client");

    client
        .send(&Req::post("/json").body(b"{}".to_vec()))
        .expect("send");

    mock.assert();
}

#[cfg_attr(
    miri,
    ignore = "prohibitively slow under miri (~257-433s via Connector::default()); FFI slice handling is covered by lifecycle::one_offline_client_covers_the_miri_lifecycle_and_slice_handling"
)]
#[test]
fn a_body_and_multipart_parts_are_mutually_exclusive() {
    let error = offline_client()
        .send(
            &Req::post("/x")
                .body(b"raw".to_vec())
                .part(Part::new("p", b"v")),
        )
        .err()
        .expect("body + multipart");

    assert_eq!(error.code, HttpClientErrorCode::InvalidArgument);
}

#[cfg_attr(
    miri,
    ignore = "prohibitively slow under miri (~318-387s via Connector::default()); null-client FFI check is covered by client::tests::send_rejects_a_null_client, null request/out by lifecycle::one_offline_client_covers_the_miri_lifecycle_and_slice_handling"
)]
#[test]
fn send_rejects_null_pointers() {
    let client = offline_client();
    let request = Req::get("/x");

    unsafe {
        let mut out: Option<Box<HttpResponse>> = None;
        let out_ptr = NonNull::from(&mut out).cast();
        let no_client =
            request.with_ffi(|r| ddog_http_client_send(None, Some(r), None, Some(out_ptr)));
        assert_eq!(
            take_error(no_client).unwrap_err().code,
            HttpClientErrorCode::InvalidArgument
        );

        let no_request = ddog_http_client_send(client.0.as_ref(), None, None, Some(out_ptr));
        assert_eq!(
            take_error(no_request).unwrap_err().code,
            HttpClientErrorCode::InvalidArgument
        );

        let no_out =
            request.with_ffi(|r| ddog_http_client_send(client.0.as_ref(), Some(r), None, None));
        assert_eq!(
            take_error(no_out).unwrap_err().code,
            HttpClientErrorCode::InvalidArgument
        );
    }
}

#[cfg_attr(
    miri,
    ignore = "prohibitively slow under miri (~290s via Connector::default()); non-UTF-8 URL sends are covered by lifecycle::one_offline_client_covers_the_miri_lifecycle_and_slice_handling"
)]
#[test]
fn send_rejects_a_url_that_is_not_utf8() {
    let client = offline_client();
    let invalid = [b'/', 0xff, 0xfe];
    let request = HttpRequest {
        method: HttpMethod::Get,
        url: CharSlice::from_bytes(&invalid),
        headers: Default::default(),
        body: ByteSlice::default(),
        multipart: Default::default(),
        timeout_ms: 0,
    };

    let mut out: Option<Box<HttpResponse>> = None;
    let out_ptr = NonNull::from(&mut out).cast();
    let error = take_error(unsafe {
        ddog_http_client_send(client.0.as_ref(), Some(&request), None, Some(out_ptr))
    })
    .expect_err("non-UTF-8 url");

    assert_eq!(error.code, HttpClientErrorCode::InvalidArgument);
}

#[test]
#[cfg_attr(miri, ignore)]
fn one_client_can_be_used_from_several_threads_at_once() {
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method(POST).path_prefix("/t");
        then.status(200).body("ok");
    });
    let client = Arc::new(
        Cfg::new(server.base_url())
            .timeout_ms(10_000)
            .build()
            .expect("client"),
    );

    let threads: Vec<_> = (0..8)
        .map(|i| {
            let client = client.clone();
            thread::spawn(move || {
                for j in 0..5 {
                    let response = client
                        .send(&Req::post(format!("/t{i}-{j}")).body(vec![i as u8; 64]))
                        .expect("send");
                    assert_eq!(response.status(), 200);
                    assert_eq!(response.body(), b"ok");
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().expect("sender thread panicked");
    }

    mock.assert_calls(40);
}
