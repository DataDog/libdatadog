// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Sidecar-style crashtracker receiver that listens on a Unix socket.
//! Used by integration tests to verify the socket-based receiver path

#[cfg(not(unix))]
fn main() {}

#[cfg(unix)]
fn main() -> anyhow::Result<()> {
    let socket_path = std::env::args()
        .nth(1)
        .expect("usage: crashtracker_unix_socket_receiver <socket_path>");
    #[cfg(target_os = "linux")]
    if std::env::var_os("DD_TEST_RESTRICTED_RECEIVER").is_some() {
        use anyhow::Context;
        use libdd_crashtracker::{
            ReceiverFileAccess, async_receiver_entry_point_stream, get_receiver_unix_socket,
        };
        use tokio::io::BufReader;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        return rt.block_on(async {
            let listener = get_receiver_unix_socket(&socket_path)?;
            let (stream, _) = listener.accept().await?;
            let peer_pid = stream
                .peer_cred()?
                .pid()
                .context("missing socket peer PID")?;
            let access = ReceiverFileAccess::Restricted {
                peer_pid: u32::try_from(peer_pid)?,
            };
            async_receiver_entry_point_stream(BufReader::new(stream), access).await
        });
    }
    libdd_crashtracker::receiver_entry_point_unix_socket(&socket_path)
}
