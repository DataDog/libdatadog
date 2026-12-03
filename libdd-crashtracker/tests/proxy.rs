// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The proxy environment is read once when the first HTTP connector is constructed.
//! Keep this test in its own process so it controls that initial environment.

use core::net::SocketAddr;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc::{self, Receiver};
use std::thread;

use libdd_common::Endpoint;
use libdd_crashtracker::{CrashInfoBuilder, ErrorKind};

fn spawn_connect_proxy() -> (SocketAddr, Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (sender, receiver) = mpsc::channel();

    thread::spawn(move || {
        for stream in listener.incoming().take(2) {
            let mut stream = stream.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 1024];

            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let length = stream.read(&mut buffer).unwrap();
                if length == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..length]);
            }

            let request = String::from_utf8(request).unwrap();
            let target = request
                .lines()
                .next()
                .and_then(|line| line.split_ascii_whitespace().nth(1))
                .unwrap()
                .to_owned();
            sender.send(target).unwrap();
            stream
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .unwrap();
        }
    });

    (address, receiver)
}

#[cfg_attr(miri, ignore)]
#[tokio::test]
async fn direct_crash_requests_use_https_proxy() -> anyhow::Result<()> {
    let (proxy_address, targets) = spawn_connect_proxy();

    // The errors intake still reads this from the environment.
    unsafe { std::env::set_var("_DD_DIRECT_SUBMISSION_ENABLED", "true") };
    unsafe { std::env::set_var("HTTPS_PROXY", format!("http://{proxy_address}")) };
    unsafe { std::env::set_var("NO_PROXY", "") };
    unsafe { std::env::remove_var("REQUEST_METHOD") };

    let mut builder = CrashInfoBuilder::new();
    builder.with_kind(ErrorKind::UnixSignal)?;
    // Telemetry no longer reads its URL from the environment, so the endpoint is explicit.
    // The same endpoint is used by both the telemetry and the errors intake uploaders.
    let endpoint = Endpoint {
        api_key: Some("test-api-key".into()),
        ..Endpoint::from_slice("https://telemetry.example.invalid")
    };
    builder
        .build()?
        .async_upload_to_endpoint(&Some(endpoint))
        .await?;

    let targets = [targets.try_recv()?, targets.try_recv()?];

    assert_eq!(
        targets,
        [
            "telemetry.example.invalid:443",
            "telemetry.example.invalid:443",
        ]
    );

    Ok(())
}
