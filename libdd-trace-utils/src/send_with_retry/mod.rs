// Copyright 2024-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Provide [`send_with_retry`] utility to send a payload to an [`Endpoint`] with retries if the
//! request fails.

mod retry_strategy;
pub use retry_strategy::{RetryBackoffType, RetryStrategy};

mod compression;
pub use compression::CompressionStrategy;

use bytes::Bytes;
use futures::future::{Either, select};
use http::HeaderMap;
use libdd_capabilities::{HttpClientCapability, HttpError, SleepCapability};
use libdd_host_identity::entity_id::EntityHeadersExt;
use libdd_networking::endpoint::EndpointExt;
use libdd_types::Endpoint;
use std::time::Duration;
use tracing::{debug, error};

pub type Attempts = u32;

pub type SendWithRetryResult = Result<(http::Response<Bytes>, Attempts), SendWithRetryError>;

/// User-agent sent by the trace exporter.
pub const TRACE_EXPORTER_USER_AGENT: &str = concat!("Tracer/", env!("CARGO_PKG_VERSION"));

/// All errors contain the number of attempts after which the final error was returned
#[derive(Debug)]
pub enum SendWithRetryError {
    /// The request received an error HTTP code.
    Http(http::Response<Bytes>, Attempts),
    /// Treats timeout errors originated in the transport layer.
    Timeout(Attempts),
    /// Treats errors coming from networking.
    Network(HttpError, Attempts),
    /// Treats errors while reading the response body.
    ResponseBody(Attempts),
    /// Treats errors coming from building the request
    Build(Attempts),
}

impl std::fmt::Display for SendWithRetryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SendWithRetryError::Http(_, _) => write!(f, "Http error code received"),
            SendWithRetryError::Timeout(_) => write!(f, "Request timed out"),
            SendWithRetryError::Network(error, _) => write!(f, "Network error: {error}"),
            SendWithRetryError::ResponseBody(_) => write!(f, "Failed to read response body"),
            SendWithRetryError::Build(_) => {
                write!(f, "Failed to build request due to invalid property")
            }
        }
    }
}

impl std::error::Error for SendWithRetryError {}

/// Send the `payload` with a POST request to `target` using the provided `retry_strategy` if the
/// request fails.
/// HTTP 4xx/5xx responses are retried; other non-2xx responses are terminal
/// errors. Redirects are not followed by this helper.
///
/// Standard endpoint headers (user-agent, api-key, test-token) are set via
/// [`Endpoint::set_standard_headers`], entity headers via
/// [`EntityHeadersExt::with_entity_headers`]. Additional `headers` are appended to the request. The
/// request is executed with a timeout of [`Endpoint::timeout_ms`].
///
/// # Returns
///
/// Return a [`SendWithRetryResult`] containing the response and the number of attempts or an error
/// describing the last attempt failure.
///
/// # Errors
/// Fail if the request didn't succeed after applying the retry strategy.
///
/// # Example
///
/// ```rust, no_run
/// # use libdd_types::Endpoint;
/// # use libdd_capabilities::{HttpClientCapability, SleepCapability};
/// # use libdd_trace_utils::send_with_retry::*;
/// # async fn run() -> SendWithRetryResult {
/// let payload: Vec<u8> = vec![0, 1, 2, 3];
/// let target = Endpoint::from_url("localhost:8126/v04/traces".parse::<hyper::Uri>().unwrap());
/// let mut headers = http::HeaderMap::new();
/// headers.insert(
///     http::HeaderName::from_static("content-type"),
///     http::HeaderValue::from_static("application/msgpack"),
/// );
/// let retry_strategy = RetryStrategy::new(3, 10, RetryBackoffType::Exponential, Some(5));
/// let capabilities = libdd_capabilities_impl::NativeCapabilities::new_client();
/// send_with_retry(
///     &capabilities,
///     &target,
///     payload,
///     &headers,
///     &retry_strategy,
///     CompressionStrategy::None,
/// )
/// .await
/// # }
/// ```
#[allow(clippy::result_large_err)]
pub async fn send_with_retry<C: HttpClientCapability + SleepCapability>(
    capabilities: &C,
    target: &Endpoint,
    payload: Vec<u8>,
    headers: &HeaderMap,
    retry_strategy: &RetryStrategy,
    compression_strategy: CompressionStrategy,
) -> SendWithRetryResult {
    send_with_retry_and_size(
        capabilities,
        target,
        payload,
        headers,
        retry_strategy,
        compression_strategy,
    )
    .await
    .0
}

/// Send a payload with retries and return its post-compression size.
#[allow(clippy::result_large_err)]
pub async fn send_with_retry_and_size<C: HttpClientCapability + SleepCapability>(
    capabilities: &C,
    target: &Endpoint,
    payload: Vec<u8>,
    headers: &HeaderMap,
    retry_strategy: &RetryStrategy,
    compression_strategy: CompressionStrategy,
) -> (SendWithRetryResult, usize) {
    let mut request_attempt = 0;
    let timeout = Duration::from_millis(target.timeout_ms());

    debug!(
        url = %target.url(),
        payload_size = payload.len(),
        max_retries = retry_strategy.max_retries(),
        "Sending with retry"
    );

    #[cfg(feature = "host-compression")]
    let (compressed, compression_strategy) =
        compression::compress_with(payload, compression_strategy, |body, level| {
            capabilities.compress_zstd(body, level)
        });
    #[cfg(not(feature = "host-compression"))]
    let (compressed, compression_strategy) = compression::compress(payload, compression_strategy);
    let payload = Bytes::from(compressed);
    let payload_size = payload.len();

    let result = loop {
        request_attempt += 1;

        debug!(
            url = %target.url(),
            attempt = request_attempt,
            max_retries = retry_strategy.max_retries(),
            "Attempting request"
        );

        let mut builder = http::Request::builder()
            .method(http::Method::POST)
            .uri(target.url().clone());
        builder = target
            .set_standard_headers(builder, TRACE_EXPORTER_USER_AGENT)
            .with_entity_headers();
        for (key, value) in headers {
            builder = builder.header(key, value);
        }
        if let Some(headers) = builder.headers_mut() {
            compression::add_headers(headers, compression_strategy);
        }
        let req = match builder.body(payload.clone()) {
            Ok(r) => r,
            Err(_) => {
                break Err(SendWithRetryError::Build(request_attempt));
            }
        };

        let request = capabilities.request(req);
        let timeout = capabilities.sleep(timeout);
        futures::pin_mut!(request, timeout);
        let result = match select(request, timeout).await {
            Either::Left((response, _)) => Ok(response),
            Either::Right(((), _)) => Err(()),
        };

        match result {
            Ok(Ok(response)) => {
                let status = response.status();
                debug!(
                    url = %target.url(),
                    status = status.as_u16(),
                    attempt = request_attempt,
                    "Received response"
                );

                if status.is_client_error() || status.is_server_error() {
                    debug!(
                        status = status.as_u16(),
                        attempt = request_attempt,
                        max_retries = retry_strategy.max_retries(),
                        "Received error status code"
                    );

                    if request_attempt <= retry_strategy.max_retries() {
                        debug!(
                            attempt = request_attempt,
                            remaining_retries = retry_strategy.max_retries() - request_attempt + 1,
                            "Retrying after error status code"
                        );
                        retry_strategy.delay(request_attempt, capabilities).await;
                        continue;
                    } else {
                        error!(
                            status = status.as_u16(),
                            attempts = request_attempt,
                            "Max retries exceeded, returning HTTP error"
                        );
                        break Err(SendWithRetryError::Http(response, request_attempt));
                    }
                } else if status.is_success() {
                    debug!(
                        status = status.as_u16(),
                        attempts = request_attempt,
                        "Request succeeded"
                    );
                    break Ok((response, request_attempt));
                } else {
                    error!(
                        status = status.as_u16(),
                        attempts = request_attempt,
                        "Received non-success HTTP status, not retrying"
                    );
                    break Err(SendWithRetryError::Http(response, request_attempt));
                }
            }
            Ok(Err(e)) => {
                debug!(
                    url = %target.url(),
                    error = ?e,
                    attempt = request_attempt,
                    max_retries = retry_strategy.max_retries(),
                    "Request failed with error"
                );

                if request_attempt <= retry_strategy.max_retries() {
                    debug!(
                        attempt = request_attempt,
                        remaining_retries = retry_strategy.max_retries() - request_attempt + 1,
                        "Retrying after request error"
                    );
                    retry_strategy.delay(request_attempt, capabilities).await;
                    continue;
                } else {
                    let classified_error = match e {
                        HttpError::Timeout => SendWithRetryError::Timeout(request_attempt),
                        HttpError::InvalidRequest(_) => SendWithRetryError::Build(request_attempt),
                        HttpError::ResponseBody(_) => {
                            SendWithRetryError::ResponseBody(request_attempt)
                        }
                        other => SendWithRetryError::Network(other, request_attempt),
                    };
                    error!(
                        error = ?classified_error,
                        attempts = request_attempt,
                        "Max retries exceeded, returning request error"
                    );
                    break Err(classified_error);
                }
            }
            Err(_) => {
                debug!(
                    url = %target.url(),
                    attempt = request_attempt,
                    max_retries = retry_strategy.max_retries(),
                    "Request timed out"
                );

                if request_attempt <= retry_strategy.max_retries() {
                    debug!(
                        attempt = request_attempt,
                        remaining_retries = retry_strategy.max_retries() - request_attempt + 1,
                        "Retrying after timeout"
                    );
                    retry_strategy.delay(request_attempt, capabilities).await;
                    continue;
                } else {
                    error!(
                        attempts = request_attempt,
                        "Max retries exceeded, returning timeout error"
                    );
                    break Err(SendWithRetryError::Timeout(request_attempt));
                }
            }
        }
    };
    (result, payload_size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::poll_for_mock_hit;
    use httpmock::MockServer;
    use libdd_capabilities::HttpClientCapability;
    use libdd_capabilities_impl::NativeCapabilities;

    #[cfg(feature = "host-compression")]
    mod host_compression {
        use super::*;
        use crate::send_data::SendDataBuilder;
        use crate::tracer_payload::TracerPayloadCollection;
        use libdd_trace_protobuf::pb::{AgentPayload, TracerPayload};
        use prost::Message;
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Debug, Default)]
        struct Host {
            encoded_body: Option<&'static [u8]>,
            inputs: Arc<Mutex<Vec<Vec<u8>>>>,
            requests: Arc<Mutex<Vec<http::Request<Bytes>>>>,
        }

        impl HttpClientCapability for Host {
            fn new_client() -> Self {
                Self::default()
            }

            fn new_periodic() -> Self {
                Self::default()
            }

            fn compress_zstd(&self, body: &[u8], level: i32) -> Option<Vec<u8>> {
                assert_eq!(level, 1);
                self.inputs.lock().unwrap().push(body.to_vec());
                self.encoded_body.map(<[u8]>::to_vec)
            }

            async fn request(
                &self,
                request: http::Request<Bytes>,
            ) -> Result<http::Response<Bytes>, HttpError> {
                let mut requests = self.requests.lock().unwrap();
                requests.push(request);
                let mut response = http::Response::new(Bytes::new());
                *response.status_mut() = if requests.len() == 1 {
                    http::StatusCode::SERVICE_UNAVAILABLE
                } else {
                    http::StatusCode::ACCEPTED
                };
                Ok(response)
            }
        }

        impl SleepCapability for Host {
            fn new() -> Self {
                Self::default()
            }

            async fn sleep(&self, _duration: Duration) {}
        }

        #[tokio::test]
        async fn prepares_host_compressed_body_once_for_all_attempts() {
            const BODY: &[u8] = b"body";
            const ZSTD_BODY: &[u8] = &[40, 181, 47, 253, 32, 4, 33, 0, 0, 98, 111, 100, 121];
            let zstd = CompressionStrategy::Zstd { level: 1 };
            let (fallback, fallback_strategy) = compression::compress(BODY.to_vec(), zstd);
            let fallback_encoding = match fallback_strategy {
                CompressionStrategy::Zstd { .. } => Some("zstd"),
                CompressionStrategy::None => None,
            };
            let cases = [
                (zstd, Some(ZSTD_BODY), ZSTD_BODY, Some("zstd"), 1),
                (CompressionStrategy::None, Some(ZSTD_BODY), BODY, None, 0),
                (zstd, None, fallback.as_slice(), fallback_encoding, 1),
            ];

            for (strategy, encoded_body, body, encoding, encodes) in cases {
                let host = Host {
                    encoded_body,
                    ..Default::default()
                };
                let (result, size) = send_with_retry_and_size(
                    &host,
                    &Endpoint::from_slice("http://localhost/traces"),
                    BODY.to_vec(),
                    &HeaderMap::new(),
                    &RetryStrategy::new(1, 0, RetryBackoffType::Constant, None),
                    strategy,
                )
                .await;

                assert_eq!(result.unwrap().1, 2);
                assert_eq!(size, body.len());
                assert_eq!(*host.inputs.lock().unwrap(), vec![BODY.to_vec(); encodes]);
                for request in host.requests.lock().unwrap().iter() {
                    assert_eq!(request.body().as_ref(), body);
                    assert_eq!(
                        request
                            .headers()
                            .get(http::header::CONTENT_ENCODING)
                            .map(|value| value.to_str().unwrap()),
                        encoding,
                    );
                }
            }
        }

        #[tokio::test]
        async fn protobuf_send_counts_host_compressed_bytes() {
            const COMPRESSED: &[u8] = b"compressed";
            let host = Host {
                encoded_body: Some(COMPRESSED),
                ..Default::default()
            };
            let tracer_payload = TracerPayload {
                env: "test".to_string(),
                ..Default::default()
            };
            let result = SendDataBuilder::new(
                0,
                TracerPayloadCollection::V07(vec![tracer_payload.clone()]),
                Default::default(),
                &Endpoint::from_slice("http://localhost/traces"),
            )
            .with_api_key("test")
            .with_compression(CompressionStrategy::Zstd { level: 1 })
            .with_retry_strategy(RetryStrategy::new(1, 0, RetryBackoffType::Constant, None))
            .build()
            .send(&host)
            .await;

            assert!(result.last_result.is_ok());
            assert_eq!(result.bytes_sent, COMPRESSED.len() as u64);
            let inputs = host.inputs.lock().unwrap();
            assert_eq!(inputs.len(), 1);
            let payload = AgentPayload::decode(inputs[0].as_slice()).unwrap();
            assert_eq!(payload.tracer_payloads, vec![tracer_payload]);
            for request in host.requests.lock().unwrap().iter() {
                assert_eq!(request.headers()[http::header::CONTENT_ENCODING], "zstd");
                assert_eq!(request.body().as_ref(), COMPRESSED);
            }
        }
    }

    #[cfg_attr(miri, ignore)]
    #[tokio::test]
    async fn redirects_are_terminal_errors() {
        let server = MockServer::start_async().await;
        let redirect_target = server.mock(|when, then| {
            when.path("/redirect-target");
            then.status(200);
        });

        for status in [301, 302, 303, 304, 307, 308] {
            let body = if status == 304 {
                ""
            } else {
                "redirect response"
            };
            let mut response = server.mock(|when, then| {
                when.method(httpmock::Method::POST).path("/traces");
                then.status(status)
                    .header("Location", server.url("/redirect-target"))
                    .body(body);
            });
            let endpoint = Endpoint::from_slice(&server.url("/traces"));
            let strategy = RetryStrategy::new(3, 10, RetryBackoffType::Constant, None);
            let (result, size) = send_with_retry_and_size(
                &NativeCapabilities::new_client(),
                &endpoint,
                vec![1, 2, 3],
                &HeaderMap::new(),
                &strategy,
                CompressionStrategy::None,
            )
            .await;

            match result {
                Err(SendWithRetryError::Http(response, attempts)) => {
                    assert_eq!(response.status().as_u16(), status);
                    assert_eq!(response.body().as_ref(), body.as_bytes());
                    assert_eq!(attempts, 1);
                }
                other => panic!("expected terminal HTTP {status} error, got {other:?}"),
            }
            assert_eq!(size, 3);
            response.assert_calls(1);
            redirect_target.assert_calls(0);
            response.delete();
        }
    }

    #[cfg_attr(miri, ignore)]
    #[tokio::test]
    async fn test_zero_retries_on_error() {
        let server = MockServer::start();

        let mut mock_503 = server
            .mock_async(|_when, then| {
                then.status(503)
                    .header("content-type", "application/json")
                    .body(r#"{"status":"error"}"#);
            })
            .await;

        let _mock_202 = server
            .mock_async(|_when, then| {
                then.status(202)
                    .header("content-type", "application/json")
                    .body(r#"{"status":"ok"}"#);
            })
            .await;

        let target_endpoint =
            Endpoint::from_url(server.url("").to_owned().parse().unwrap()).with_api_key("test-key");

        let strategy = RetryStrategy::new(0, 2, RetryBackoffType::Constant, None);
        let capabilities = NativeCapabilities::new_client();

        tokio::spawn(async move {
            let result = send_with_retry(
                &capabilities,
                &target_endpoint,
                vec![0, 1, 2, 3],
                &HeaderMap::new(),
                &strategy,
                CompressionStrategy::None,
            )
            .await;
            assert!(result.is_err(), "Expected an error result");
            assert!(
                matches!(result.unwrap_err(), SendWithRetryError::Http(_, 1)),
                "Expected an http error with one attempt"
            );
        });

        assert!(poll_for_mock_hit(&mut mock_503, 10, 100, 1, true).await);
    }

    #[cfg_attr(miri, ignore)]
    #[tokio::test]
    async fn test_retry_logic_error_then_success() {
        let server = MockServer::start();

        let mut mock_503 = server
            .mock_async(|_when, then| {
                then.status(503)
                    .header("content-type", "application/json")
                    .body(r#"{"status":"error"}"#);
            })
            .await;

        let mut mock_202 = server
            .mock_async(|_when, then| {
                then.status(202)
                    .header("content-type", "application/json")
                    .body(r#"{"status":"ok"}"#);
            })
            .await;

        let target_endpoint =
            Endpoint::from_url(server.url("").to_owned().parse().unwrap()).with_api_key("test-key");

        let strategy = RetryStrategy::new(2, 250, RetryBackoffType::Constant, None);
        let capabilities = NativeCapabilities::new_client();

        tokio::spawn(async move {
            let result = send_with_retry(
                &capabilities,
                &target_endpoint,
                vec![0, 1, 2, 3],
                &HeaderMap::new(),
                &strategy,
                CompressionStrategy::None,
            )
            .await;
            assert!(
                matches!(result.unwrap(), (_, 2)),
                "Expected an ok result after two attempts"
            );
        });

        assert!(poll_for_mock_hit(&mut mock_503, 10, 100, 1, true).await);
        assert!(
            poll_for_mock_hit(&mut mock_202, 10, 100, 1, true).await,
            "Expected a retry request after a 5xx error"
        );
    }

    #[cfg_attr(miri, ignore)]
    #[tokio::test]
    async fn test_retry_logic_max_errors() {
        let server = MockServer::start();
        let max_retries = 3;
        let expected_total_attempts = max_retries + 1;
        let mut mock_503 = server
            .mock_async(|_when, then| {
                then.status(503)
                    .header("content-type", "application/json")
                    .body(r#"{"status":"error"}"#);
            })
            .await;

        let target_endpoint =
            Endpoint::from_url(server.url("").to_owned().parse().unwrap()).with_api_key("test-key");

        let strategy = RetryStrategy::new(max_retries, 10, RetryBackoffType::Constant, None);
        let capabilities = NativeCapabilities::new_client();

        tokio::spawn(async move {
            let result = send_with_retry(
                &capabilities,
                &target_endpoint,
                vec![0, 1, 2, 3],
                &HeaderMap::new(),
                &strategy,
                CompressionStrategy::None,
            )
            .await;
            assert!(
                matches!(result.unwrap_err(), SendWithRetryError::Http(_, attempts) if attempts == expected_total_attempts),
                "Expected an error result after max retry attempts"
            );
        });

        assert!(
            poll_for_mock_hit(
                &mut mock_503,
                10,
                100,
                expected_total_attempts as usize,
                true
            )
            .await,
            "Expected max retry attempts"
        );
    }

    #[cfg_attr(miri, ignore)]
    #[tokio::test]
    async fn test_retry_logic_no_errors() {
        let server = MockServer::start();
        let mut mock_202 = server
            .mock_async(|_when, then| {
                then.status(202)
                    .header("content-type", "application/json")
                    .body(r#"{"status":"Ok"}"#);
            })
            .await;

        let target_endpoint =
            Endpoint::from_url(server.url("").to_owned().parse().unwrap()).with_api_key("test-key");

        let strategy = RetryStrategy::new(2, 10, RetryBackoffType::Constant, None);
        let capabilities = NativeCapabilities::new_client();

        tokio::spawn(async move {
            let result = send_with_retry(
                &capabilities,
                &target_endpoint,
                vec![0, 1, 2, 3],
                &HeaderMap::new(),
                &strategy,
                CompressionStrategy::None,
            )
            .await;
            assert!(
                matches!(result, Ok((_, attempts)) if attempts == 1),
                "Expected an ok result after one attempts"
            );
        });

        assert!(
            poll_for_mock_hit(&mut mock_202, 10, 250, 1, true).await,
            "Expected only one request attempt"
        );
    }
}
