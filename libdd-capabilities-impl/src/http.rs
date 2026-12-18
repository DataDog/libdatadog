// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Native HTTP client implementation backed by hyper.

/// Opt-in request extension limiting response bytes buffered by the native client.
///
/// Insert into `http::Request::extensions_mut()` to reject an oversized body
/// during collection, including chunked bodies with no declared length. Requests
/// without this extension retain their existing behavior. This is local client
/// policy, never an HTTP header sent to the receiver.
#[derive(Clone, Copy, Debug)]
pub struct ResponseBodyLimit(pub usize);

mod native {
    use super::ResponseBodyLimit;
    use std::fs::OpenOptions;
    use std::future::Future;
    use std::io::Write;
    use std::sync::Arc;

    use once_cell::race::OnceBox;

    use libdd_capabilities::http::{
        BodySender, ChunkFuture, HttpClientCapability, HttpError, ResponseFuture,
        StreamingBodySender,
    };
    use libdd_capabilities::maybe_send::MaybeSend;
    use libdd_networking::connector::Connector;
    use libdd_networking::http_common::{
        Body, GenericHttpClient, new_client_periodic, new_client_periodic_with, new_default_client,
        new_default_client_with,
    };
    use libdd_types::MutexExt;

    use http_body_util::{BodyExt, Limited};

    #[derive(Clone)]
    pub struct NativeHttpClient {
        /// Built on first use. A `OnceBox`, not a `OnceLock`: building the first client builds the
        /// default connector, which loads the root certificates on Linux. A `fork()` landing in
        /// the middle of it would leave a `OnceLock` marked as being initialized by a thread that
        /// does not exist in the child, and a client reused in the child would block forever.
        client: Arc<OnceBox<GenericHttpClient<Connector>>>,
        /// If this client is setup for periodic flushes. This mostly affects connection pooling,
        /// see [`HttpClientCapability::new_periodic`].
        periodic: bool,
        /// Overrides the process-wide default connector.
        connector: Option<Connector>,
    }

    pub struct NativeBodySender(libdd_networking::http_common::Sender);

    impl StreamingBodySender for NativeBodySender {
        fn send_chunk(&mut self, data: bytes::Bytes) -> ChunkFuture<'_> {
            Box::pin(async move { self.0.send_data(data).await.map_err(HttpError::Network) })
        }
    }

    impl std::fmt::Debug for NativeHttpClient {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("NativeHttpClient")
                .field("initialized", &self.client.get().is_some())
                .field("periodic", &self.periodic)
                .field("custom_connector", &self.connector.is_some())
                .finish()
        }
    }

    impl NativeHttpClient {
        /// Like [`HttpClientCapability::new_client`], but sets a small lifetime on pooled
        /// connections. See [`HttpClientCapability::new_periodic`] for rationale.
        pub fn new_periodic() -> Self {
            Self {
                client: Arc::new(OnceBox::new()),
                periodic: true,
                connector: None,
            }
        }

        /// A client whose connections use `connector` instead of the
        /// process-wide default connector.
        /// `periodic` mirrors [`NativeHttpClient::new_periodic`].
        pub fn with_connector(connector: Connector, periodic: bool) -> Self {
            Self {
                client: Arc::new(OnceBox::new()),
                periodic,
                connector: Some(connector),
            }
        }

        fn build_client(
            periodic: bool,
            connector: Option<&Connector>,
        ) -> GenericHttpClient<Connector> {
            match connector {
                Some(connector) if periodic => new_client_periodic_with(connector.clone()),
                Some(connector) => new_default_client_with(connector.clone()),
                None if periodic => new_client_periodic(),
                None => new_default_client(),
            }
        }
    }

    /// Record `body` to the on-disk location referenced by `uri` (which must have a `file://`
    /// scheme), then return a synthetic 202 response.
    ///
    /// If the location is a directory (the path ends with a separator, as the offline
    /// telemetry writer passes `file:///dir/`), each request is written to its own
    /// `telemetry-<seq>-<pid>-<ts>.json` file inside it — ordinal-first so a lexicographic sort
    /// reproduces emission order. Otherwise the body is appended as a newline-terminated record to
    /// that single file.
    fn write_to_file_endpoint(
        uri: &http::Uri,
        body: bytes::Bytes,
    ) -> Result<http::Response<bytes::Bytes>, HttpError> {
        let path = libdd_types::decode_uri_path_in_authority(uri)
            .map_err(|e| HttpError::Other(anyhow::anyhow!("invalid file:// URI: {e}")))?;

        // Worker endpoints need constrained file opens. Directory mode also creates and renames
        // paths without validation, so disable it when restrictions are enabled.
        // Output restriction is not implemented on AIX (see libdd-process-utils).
        #[cfg(all(unix, not(target_os = "aix")))]
        let restricted = libdd_process_utils::unix_utils::worker_file_outputs_restricted();
        #[cfg(not(all(unix, not(target_os = "aix"))))]
        let restricted = false;

        let is_dir = path.to_string_lossy().ends_with(std::path::MAIN_SEPARATOR) || path.is_dir();
        if is_dir {
            if restricted {
                return Err(HttpError::Other(anyhow::anyhow!(
                    "directory-mode file:// telemetry output is disabled under output restriction"
                )));
            }
            std::fs::create_dir_all(&path)
                .map_err(|e| HttpError::Other(anyhow::anyhow!("creating {path:?}: {e}")))?;
            // Process-wide sequence so successive requests get distinct, ordered filenames.
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let name = format!("telemetry-{seq:020}-{}-{ts}.json", std::process::id());
            // Write to a temp file then rename, so a concurrent reader never sees a partial file.
            let dest = path.join(name);
            let tmp = dest.with_extension("json.tmp");
            std::fs::write(&tmp, &body)
                .map_err(|e| HttpError::Other(anyhow::anyhow!("writing {tmp:?}: {e}")))?;
            std::fs::rename(&tmp, &dest)
                .map_err(|e| HttpError::Other(anyhow::anyhow!("renaming to {dest:?}: {e}")))?;
        } else {
            // Serialize writes to avoid large writes interleaving. This is a global lock,
            // but totally acceptable for the debug-case of file://.
            static WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _guard = WRITE_LOCK.lock_or_panic();

            #[cfg(all(unix, not(target_os = "aix")))]
            let mut file = if restricted {
                libdd_process_utils::unix_utils::open_regular_for_append(&path)
                    .map_err(|e| HttpError::Other(anyhow::anyhow!("opening {path:?}: {e}")))?
            } else {
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
                    .map_err(|e| HttpError::Other(anyhow::anyhow!("opening {path:?}: {e}")))?
            };
            #[cfg(not(all(unix, not(target_os = "aix"))))]
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .map_err(|e| HttpError::Other(anyhow::anyhow!("opening {path:?}: {e}")))?;
            let mut record = body.to_vec();
            record.push(b'\n');
            file.write_all(&record)
                .map_err(|e| HttpError::Other(anyhow::anyhow!("writing {path:?}: {e}")))?;
        }

        http::Response::builder()
            .status(http::StatusCode::ACCEPTED)
            .body(bytes::Bytes::new())
            .map_err(|e| HttpError::Other(e.into()))
    }

    impl HttpClientCapability for NativeHttpClient {
        fn new_client() -> Self {
            Self {
                client: Arc::new(OnceBox::new()),
                periodic: false,
                connector: None,
            }
        }

        fn new_periodic() -> Self {
            NativeHttpClient::new_periodic()
        }

        #[allow(clippy::manual_async_fn)]
        fn request(
            &self,
            req: http::Request<bytes::Bytes>,
        ) -> impl Future<Output = Result<http::Response<bytes::Bytes>, HttpError>> + MaybeSend
        {
            let periodic = self.periodic;
            let connector = self.connector.clone();
            let client_lock = self.client.clone();
            let response_limit = req.extensions().get::<ResponseBodyLimit>().copied();
            async move {
                // file:// URIs short-circuit to the on-disk recorder used by tests.
                if req.uri().scheme_str() == Some("file") {
                    let (parts, body) = req.into_parts();
                    return write_to_file_endpoint(&parts.uri, body);
                }

                let client = client_lock
                    .get_or_init(|| {
                        Box::new(NativeHttpClient::build_client(periodic, connector.as_ref()))
                    })
                    .clone();
                let hyper_req = req.map(Body::from_bytes);

                let response = client
                    .request(hyper_req)
                    .await
                    .map_err(|e| HttpError::Network(e.into()))?;

                let (parts, body) = response.into_parts();
                let collected = match response_limit {
                    Some(ResponseBodyLimit(limit)) => Limited::new(body, limit)
                        .collect()
                        .await
                        .map_err(|e| HttpError::ResponseBody(anyhow::Error::from_boxed(e)))?
                        .to_bytes(),
                    None => body
                        .collect()
                        .await
                        .map_err(|e| HttpError::ResponseBody(e.into()))?
                        .to_bytes(),
                };

                Ok(http::Response::from_parts(parts, collected))
            }
        }

        fn request_streamed(&self, req: http::Request<()>) -> (BodySender, ResponseFuture) {
            let client = self
                .client
                .get_or_init(|| {
                    Box::new(NativeHttpClient::build_client(
                        false,
                        self.connector.as_ref(),
                    ))
                })
                .clone();
            let response_limit = req.extensions().get::<ResponseBodyLimit>().copied();
            let (sender, body) = Body::channel();
            let hyper_req = req.map(|()| body);
            let fut = async move {
                let response = client
                    .request(hyper_req)
                    .await
                    .map_err(|e| HttpError::Network(e.into()))?;

                let (parts, body) = response.into_parts();
                let collected = match response_limit {
                    Some(ResponseBodyLimit(limit)) => Limited::new(body, limit)
                        .collect()
                        .await
                        .map_err(|e| HttpError::ResponseBody(anyhow::Error::from_boxed(e)))?
                        .to_bytes(),
                    None => body
                        .collect()
                        .await
                        .map_err(|e| HttpError::ResponseBody(e.into()))?
                        .to_bytes(),
                };

                Ok(http::Response::from_parts(parts, collected))
            };
            (Box::new(NativeBodySender(sender)), Box::pin(fut))
        }
    }
}

pub use native::NativeHttpClient;
