// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

mod common;

use common::*;
use httpmock::prelude::*;
use libdd_http_client_ffi::*;
use libdd_types_ffi::CharSlice;
use libdd_types_ffi::slice::ByteSlice;
use std::ptr::NonNull;

#[cfg_attr(
    miri,
    ignore = "prohibitively slow under miri (~288s); building HttpClient loads OS root certs via Connector::default()"
)]
#[test]
fn new_succeeds_for_a_tcp_config_without_connecting() {
    // Nothing listens here: building a client must not connect.
    let client = Cfg::for_addr(refused_addr()).build();
    assert!(client.is_ok(), "{:?}", client.err());
}

#[cfg_attr(
    miri,
    ignore = "prohibitively slow under miri (~182-436s); building HttpClient loads OS root certs via Connector::default()"
)]
#[test]
fn new_accepts_every_optional_setting() {
    let mut cfg = Cfg::new("http://localhost:8126")
        .default_header("Datadog-Meta-Lang", "ruby")
        .retries(3, 50);
    cfg.periodic = true;
    let client = cfg.build();
    assert!(client.is_ok(), "{:?}", client.err());
}

#[cfg(feature = "https")]
#[cfg_attr(
    miri,
    ignore = "prohibitively slow under miri (~320-396s); building HttpClient loads OS root certs via Connector::default()"
)]
#[test]
fn new_succeeds_for_an_https_base_url_without_a_preinstalled_crypto_provider() {
    let client = Cfg::new("https://localhost:8443").build();
    assert!(client.is_ok(), "{:?}", client.err());
}

/// The only miri-runnable test that builds a real client: the per-behavior
/// tests are skipped there. The sends target a refused address, but the FFI
/// slice conversion (headers/body/multipart) happens before the connect.
#[test]
fn one_offline_client_covers_the_miri_lifecycle_and_slice_handling() {
    let client = Cfg::for_addr(refused_addr()).build().expect("client");

    let request = Req::get("/x");
    let mut out: Option<Box<HttpResponse>> = None;
    let out_ptr = NonNull::from(&mut out).cast();
    let no_request = unsafe { ddog_http_client_send(client.0.as_ref(), None, None, Some(out_ptr)) };
    assert_eq!(
        take_error(no_request).unwrap_err().code,
        HttpClientErrorCode::InvalidArgument
    );
    let no_out = request
        .with_ffi(|r| unsafe { ddog_http_client_send(client.0.as_ref(), Some(r), None, None) });
    assert_eq!(
        take_error(no_out).unwrap_err().code,
        HttpClientErrorCode::InvalidArgument
    );
    assert!(out.is_none());

    let invalid_url = [b'/', 0xff, 0xfe];
    let request = HttpRequest {
        method: HttpMethod::Get,
        url: CharSlice::from_bytes(&invalid_url),
        headers: Default::default(),
        body: ByteSlice::default(),
        multipart: Default::default(),
        timeout_ms: 0,
    };
    let error = take_error(unsafe {
        ddog_http_client_send(client.0.as_ref(), Some(&request), None, Some(out_ptr))
    })
    .expect_err("non-UTF-8 url");
    assert_eq!(error.code, HttpClientErrorCode::InvalidArgument);

    let token = Token::new();
    assert!(token.cancel());
    let first = client
        .send_with(&Req::get("/a"), Some(&token))
        .err()
        .expect("cancelled");
    assert_eq!(first.code, HttpClientErrorCode::Cancelled);
    let second = client
        .send_with(&Req::get("/b"), Some(&token))
        .err()
        .expect("cancelled again");
    assert_eq!(second.code, HttpClientErrorCode::Cancelled);

    let refused = client
        .send(&Req::post("/c").header("X-Test", "1").body(b"payload"))
        .err()
        .expect("connection refused");
    assert_eq!(refused.code, HttpClientErrorCode::ConnectionFailed);
    let refused = client
        .send(&Req::post("/d").part(Part::new("p", b"v").content_type("text/plain")))
        .err()
        .expect("connection refused");
    assert_eq!(refused.code, HttpClientErrorCode::ConnectionFailed);
}

#[test]
#[cfg_attr(miri, ignore)]
fn a_client_with_a_shared_runtime_keeps_working_after_the_caller_frees_its_reference() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(GET);
        then.status(200);
    });
    let runtime = new_shared_runtime();
    let client = Cfg::new(server.base_url())
        .build_with_runtime(runtime)
        .expect("client");
    unsafe { free_shared_runtime(runtime) };

    let response = client.send(&Req::get("/ping")).expect("send");
    assert_eq!(response.status(), 200);
}

#[test]
#[cfg_attr(miri, ignore)]
fn several_clients_can_share_one_runtime() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(GET);
        then.status(200);
    });
    let runtime = new_shared_runtime();
    let first = Cfg::new(server.base_url())
        .build_with_runtime(runtime)
        .expect("first client");
    let second = Cfg::new(server.base_url())
        .build_with_runtime(runtime)
        .expect("second client");
    unsafe { free_shared_runtime(runtime) };

    assert_eq!(first.send(&Req::get("/a")).expect("first").status(), 200);
    drop(first);
    // The second client must survive the first being dropped.
    assert_eq!(second.send(&Req::get("/b")).expect("second").status(), 200);
}

#[test]
fn a_null_runtime_is_an_invalid_argument() {
    let error = Cfg::new("http://localhost:8126")
        .build_with_runtime(std::ptr::null())
        .err()
        .expect("a client needs a runtime");
    assert!(matches!(error.code, HttpClientErrorCode::InvalidArgument));
}
