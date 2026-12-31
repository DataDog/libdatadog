// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The public `HttpClient` struct.

use crate::backend::Backend;
use crate::config::{HttpClientBuilder, HttpClientConfig, TransportConfig};
use crate::{HttpClientError, HttpRequest, HttpResponse};
use std::time::Duration;

// reqwest wins when both backends are enabled, so `reqwest-backend` can be added to the defaults.
#[cfg(all(feature = "hyper-backend", not(feature = "reqwest-backend")))]
type BackendImpl = crate::backend::hyper_backend::HyperBackend;

#[cfg(feature = "reqwest-backend")]
type BackendImpl = crate::backend::reqwest_backend::ReqwestBackend;

/// A high-level async HTTP client.
///
/// Constructed once and reused across many [`HttpClient::send`] calls. Holds
/// a connection pool internally.
#[derive(Debug)]
pub struct HttpClient {
    backend: BackendImpl,
    config: HttpClientConfig,
}

impl HttpClient {
    /// Construct a client for the given base URL and default timeout.
    ///
    /// This is the simple constructor for the common case. Use
    /// [`HttpClient::builder`] for advanced configuration.
    pub fn new(base_url: String, timeout: Duration) -> Result<Self, HttpClientError> {
        Self::from_config(HttpClientConfig::new(base_url, timeout))
    }

    /// Returns a builder for constructing an `HttpClient` with advanced options.
    pub fn builder() -> HttpClientBuilder {
        HttpClientBuilder::new()
    }

    pub(crate) fn from_config(config: HttpClientConfig) -> Result<Self, HttpClientError> {
        Self::from_config_and_transport(config, TransportConfig::Tcp)
    }

    pub(crate) fn from_config_and_transport(
        mut config: HttpClientConfig,
        transport: TransportConfig,
    ) -> Result<Self, HttpClientError> {
        let local = !matches!(transport, TransportConfig::Tcp);
        let base_url = match crate::config::normalize_base_url(config.base_url()) {
            // TLS is not supported over a socket or pipe. The scheme is lowercase once normalized.
            Ok(base_url) if local && base_url.starts_with("https://") => {
                return Err(HttpClientError::InvalidConfig(
                    "an https base_url cannot be combined with a Unix socket or named pipe \
                     transport"
                        .to_owned(),
                ));
            }
            Ok(base_url) => base_url,
            // A socket or pipe ignores the host, so any base URL is accepted. One that is not
            // http(s) is replaced so request paths still resolve to URLs the backends can send.
            Err(_) if local => crate::config::LOCAL_TRANSPORT_BASE_URL.to_owned(),
            Err(e) => return Err(e),
        };
        config.set_base_url(base_url);
        Ok(Self {
            backend: BackendImpl::new(&config, transport)?,
            config,
        })
    }

    /// The client's configuration.
    pub fn config(&self) -> &HttpClientConfig {
        &self.config
    }

    /// Send an HTTP request and return the response.
    ///
    /// If retry is configured, all errors except
    /// [`HttpClientError::InvalidConfig`] are retried with exponential
    /// backoff.
    pub async fn send(&self, mut request: HttpRequest) -> Result<HttpResponse, HttpClientError> {
        self.resolve_url(&mut request)?;
        self.apply_default_headers(&mut request);
        // The backends set the multipart Content-Type (with its boundary): drop any existing one.
        if !request.multipart_parts().is_empty() {
            request
                .headers_mut()
                .retain(|(name, _)| !name.eq_ignore_ascii_case("content-type"));
        }
        match self.config.retry() {
            Some(retry) => self.send_with_retry(request, retry).await,
            None => self.send_once(request).await,
        }
    }

    /// Joins a request path (`/...`) onto the base URL. An absolute `http(s)` URL is kept as is
    /// (the backend checks that its scheme matches the base URL's). Anything else is rejected.
    fn resolve_url(&self, request: &mut HttpRequest) -> Result<(), HttpClientError> {
        let url = request.url();
        if has_prefix_ignore_case(url, "https://") || has_prefix_ignore_case(url, "http://") {
            Ok(())
        } else if url.starts_with('/') && !url.starts_with("//") {
            request.url = format!("{}{url}", self.config.base_url());
            Ok(())
        } else {
            Err(HttpClientError::InvalidConfig(format!(
                "request URL '{url}' must be an absolute http(s) URL or a path starting with '/'"
            )))
        }
    }

    /// Request headers replace the defaults of the same name (case-insensitive).
    fn apply_default_headers(&self, request: &mut HttpRequest) {
        let defaults = self.config.default_headers();
        if defaults.is_empty() {
            return;
        }
        let headers = request.headers_mut();
        let mut merged: Vec<(String, String)> = defaults
            .iter()
            .filter(|(name, _)| {
                !headers
                    .iter()
                    .any(|(request_name, _)| request_name.eq_ignore_ascii_case(name))
            })
            .cloned()
            .collect();
        merged.append(headers);
        *headers = merged;
    }

    async fn send_once(&self, request: HttpRequest) -> Result<HttpResponse, HttpClientError> {
        self.backend.send(request, &self.config).await
    }

    async fn send_with_retry(
        &self,
        request: HttpRequest,
        retry: &crate::retry::RetryConfig,
    ) -> Result<HttpResponse, HttpClientError> {
        let mut last_err = None;

        for attempt in 0..=retry.max_retries {
            let req = request.clone();
            match self.send_once(req).await {
                Ok(response) => return Ok(response),
                Err(err) => {
                    if attempt < retry.max_retries && crate::retry::is_retryable(&err) {
                        let delay = retry.delay_for_attempt(attempt + 1);
                        tokio::time::sleep(delay).await;
                        last_err = Some(err);
                    } else {
                        return Err(err);
                    }
                }
            }
        }

        Err(last_err.unwrap_or_else(|| {
            HttpClientError::IoError("retry loop ended unexpectedly".to_owned())
        }))
    }
}

fn has_prefix_ignore_case(s: &str, prefix: &str) -> bool {
    s.get(..prefix.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ensure_crypto_provider() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }

    #[cfg_attr(miri, ignore)] // real TLS/HTTP client construction is prohibitively slow under Miri
    #[test]
    fn new_creates_client() {
        ensure_crypto_provider();
        let client = HttpClient::new("http://localhost:8126".to_owned(), Duration::from_secs(3));
        assert!(client.is_ok());
        let client = client.unwrap();
        assert_eq!(client.config().base_url(), "http://localhost:8126");
        assert_eq!(client.config().timeout(), Duration::from_secs(3));
    }

    #[cfg_attr(miri, ignore)] // real TLS/HTTP client construction is prohibitively slow under Miri
    #[test]
    fn builder_creates_client() {
        ensure_crypto_provider();
        let client = HttpClient::builder()
            .base_url("http://localhost:8126".to_owned())
            .timeout(Duration::from_secs(5))
            .build();
        let client = client.unwrap();
        assert_eq!(client.config().base_url(), "http://localhost:8126");
        assert_eq!(client.config().timeout(), Duration::from_secs(5));
    }

    #[cfg_attr(miri, ignore)]
    #[tokio::test]
    async fn send_returns_error_when_no_server() {
        ensure_crypto_provider();
        let client =
            HttpClient::new("http://localhost".to_owned(), Duration::from_secs(1)).unwrap();
        let req = crate::HttpRequest::new(
            crate::request::HttpMethod::Get,
            "http://localhost/ping".to_owned(),
        );
        let result = client.send(req).await;
        // With the real reqwest backend, connecting to localhost with no server
        // should fail with ConnectionFailed.
        assert!(result.is_err());
    }

    fn merged(defaults: &[(&str, &str)], request: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut builder = HttpClient::builder()
            .base_url("http://localhost:8126".to_owned())
            .timeout(Duration::from_secs(3))
            .default_headers(defaults.iter().copied());
        builder = builder.default_header("X-Last", "d");
        ensure_crypto_provider();
        let client = builder.build().unwrap();
        let mut req = HttpRequest::new(crate::HttpMethod::Get, "http://localhost:8126/".to_owned())
            .with_headers(request.iter().copied());
        client.apply_default_headers(&mut req);
        req.headers().to_vec()
    }

    fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items
            .iter()
            .map(|(n, v)| (n.to_string(), v.to_string()))
            .collect()
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn request_headers_replace_the_defaults_of_the_same_name_case_insensitively() {
        assert_eq!(
            merged(
                &[("X-Override", "default"), ("X-Keep", "default")],
                &[("x-override", "request"), ("X-Extra", "1")]
            ),
            pairs(&[
                ("X-Keep", "default"),
                ("X-Last", "d"),
                ("x-override", "request"),
                ("X-Extra", "1")
            ])
        );
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn a_repeated_request_header_is_kept_as_many_times_as_given() {
        assert_eq!(
            merged(&[("X-A", "default")], &[("x-a", "1"), ("X-A", "2")]),
            pairs(&[("X-Last", "d"), ("x-a", "1"), ("X-A", "2")])
        );
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn request_urls_are_resolved_against_the_base_url() {
        ensure_crypto_provider();
        let client =
            HttpClient::new("http://base:1/prefix/".to_owned(), Duration::from_secs(3)).unwrap();
        let resolve = |url: &str| {
            let mut req = HttpRequest::new(crate::HttpMethod::Get, url.to_owned());
            client.resolve_url(&mut req).map(|()| req.url().to_owned())
        };
        for (url, expected) in [
            ("/v0.4/traces?a=1", "http://base:1/prefix/v0.4/traces?a=1"),
            ("http://other:1/x?a=1", "http://other:1/x?a=1"),
            ("HTTP://Other/x", "HTTP://Other/x"),
            ("HTTPS://Other/x", "HTTPS://Other/x"),
        ] {
            assert_eq!(resolve(url).unwrap(), expected);
        }
        for url in [
            "v0.4/traces",
            "",
            "ftp://base/x",
            "//base/x",
            " http://base/x",
        ] {
            assert!(
                matches!(resolve(url), Err(HttpClientError::InvalidConfig(_))),
                "{url:?}"
            );
        }
    }
}
