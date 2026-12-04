// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0
#![cfg(windows)]

use libdd_ipc::{SeqpacketConn, recv_raw_async, send_raw_async};
use std::os::windows::io::AsRawHandle;

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "requires native IPC sockets")]
async fn messages_queued_before_peer_exit_survive_a_failed_reply() {
    let (server, client) = SeqpacketConn::socketpair().unwrap();
    let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
    client.send_raw_blocking(b"first".to_vec(), &[]).unwrap();
    client
        .send_raw_blocking(b"second".to_vec(), &[file.as_raw_handle()])
        .unwrap();
    drop(client);

    let server = server.into_async_conn().unwrap();
    let (first, _) = recv_raw_async(&server, |buf| buf.to_vec()).await.unwrap();
    assert_eq!(first, b"first");
    assert!(send_raw_async(&server, vec![0]).await.is_err());

    let (second, handles) = recv_raw_async(&server, |buf| buf.to_vec())
        .await
        .expect("a failed reply must not discard queued messages");
    assert_eq!(second, b"second");
    assert_eq!(handles.len(), 1);
    assert!(recv_raw_async(&server, |buf| buf.to_vec()).await.is_err());
}
