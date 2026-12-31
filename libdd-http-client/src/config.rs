// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Configuration types for `libdd-http-client`.

use std::time::Duration;

use crate::retry::RetryConfig;

/// Proxy configuration for an [`crate::HttpClient`].
///
/// Proxy URLs use the `http://` or `https://` scheme and may embed basic auth
/// credentials (`http://user:pass@proxy:8080`), so Debug redacts them.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ProxyConfig {
    /// Proxy URL applied to every destination.
    all: Option<String>,
    /// Proxy URL applied to `http` destinations only.
    http: Option<String>,
    /// Proxy URL applied to `https` destinations only.
    https: Option<String>,
    /// Entries (domains, IPs, CIDRs, `*`) that bypass the proxy, mirroring the
    /// `NO_PROXY` syntax.
    no_proxy: Vec<String>,
}

impl std::fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redact = |url: &Option<String>| url.as_ref().map(|_| "[REDACTED]");
        f.debug_struct("ProxyConfig")
            .field("all", &redact(&self.all))
            .field("http", &redact(&self.http))
            .field("https", &redact(&self.https))
            .field("no_proxy", &self.no_proxy)
            .finish()
    }
}

impl ProxyConfig {
    /// Route every destination through the proxy at `url`.
    pub fn all(url: impl Into<String>) -> Self {
        Self::default().with_all(url)
    }

    /// Route `http` destinations through the proxy at `url`.
    pub fn http(url: impl Into<String>) -> Self {
        Self::default().with_http(url)
    }

    /// Route `https` destinations through the proxy at `url`.
    pub fn https(url: impl Into<String>) -> Self {
        Self::default().with_https(url)
    }

    /// Route every destination without a scheme-specific proxy through the
    /// proxy at `url`.
    pub fn with_all(mut self, url: impl Into<String>) -> Self {
        self.all = Some(url.into());
        self
    }

    /// Route `http` destinations through the proxy at `url`, taking precedence
    /// over [`Self::with_all`].
    pub fn with_http(mut self, url: impl Into<String>) -> Self {
        self.http = Some(url.into());
        self
    }

    /// Route `https` destinations through the proxy at `url`, taking precedence
    /// over [`Self::with_all`].
    pub fn with_https(mut self, url: impl Into<String>) -> Self {
        self.https = Some(url.into());
        self
    }

    /// Add entries that bypass the proxy (same syntax as `NO_PROXY`).
    pub fn with_no_proxy(mut self, entries: impl IntoIterator<Item = String>) -> Self {
        self.no_proxy.extend(entries);
        self
    }

    /// Add the entries of a comma-separated `NO_PROXY`-style list. Entries are trimmed and empty
    /// ones skipped.
    pub fn with_no_proxy_list(self, list: &str) -> Self {
        self.with_no_proxy(
            list.split(',')
                .map(str::trim)
                .filter(|entry| !entry.is_empty())
                .map(str::to_owned),
        )
    }

    /// Whether any proxy destination is configured (a lone `no_proxy` list
    /// with no proxy URL has nothing to bypass and counts as empty).
    pub fn is_empty(&self) -> bool {
        self.all.is_none() && self.http.is_none() && self.https.is_none()
    }

    /// The proxy URL for every destination, if set.
    pub fn all_proxy(&self) -> Option<&str> {
        self.all.as_deref()
    }

    /// The proxy URL for `http` destinations, if set.
    pub fn http_proxy(&self) -> Option<&str> {
        self.http.as_deref()
    }

    /// The proxy URL for `https` destinations, if set.
    pub fn https_proxy(&self) -> Option<&str> {
        self.https.as_deref()
    }

    /// The entries bypassing the proxy.
    pub fn no_proxy(&self) -> &[String] {
        &self.no_proxy
    }

    /// The `no_proxy` entries as a comma-separated list.
    #[cfg(any(feature = "reqwest-backend", feature = "hyper-proxy"))]
    pub(crate) fn no_proxy_joined(&self) -> String {
        self.no_proxy.join(",")
    }
}

/// Base URL of a Unix socket or named pipe client whose configured base URL is not `http(s)`.
pub(crate) const LOCAL_TRANSPORT_BASE_URL: &str = "http://localhost";

/// Reduces `base_url` to `scheme://authority[/path]` without a trailing slash.
///
/// Returns [`crate::HttpClientError::InvalidConfig`] unless it is an `http` or `https` URL with a
/// host.
pub(crate) fn normalize_base_url(base_url: &str) -> Result<String, crate::HttpClientError> {
    let invalid = || {
        crate::HttpClientError::InvalidConfig(
            "base_url must be an http or https URL with a host".to_owned(),
        )
    };
    let parsed = url::Url::parse(base_url).map_err(|_| invalid())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host().is_none() {
        return Err(invalid());
    }
    Ok(format!(
        "{}://{}{}",
        parsed.scheme(),
        parsed.authority(),
        parsed.path().trim_end_matches('/')
    ))
}

/// Transport configuration for the HTTP backend.
///
/// This is a construction-time concern — once the `reqwest::Client` is built,
/// the transport is embedded in the client and this value is not retained.
#[derive(Debug, Clone, Default)]
pub(crate) enum TransportConfig {
    /// Standard TCP transport (HTTP or HTTPS depending on URL scheme).
    #[default]
    Tcp,
    /// Unix Domain Socket transport.
    #[cfg(unix)]
    UnixSocket(std::path::PathBuf),
    /// Windows Named Pipe transport.
    #[cfg(windows)]
    WindowsNamedPipe(std::ffi::OsString),
}

/// Idle timeout for connections kept alive by a client configured for periodic use (see
/// [`HttpClientBuilder::periodic`]).
///
/// Kept much smaller than typical keep-alive timeouts on the receiving end (e.g. the Datadog
/// agent), so that an idle pooled connection is dropped by our side before the receiver closes it.
pub(crate) const PERIODIC_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(5);

/// Max number of idle connections kept in a client's connection pool. This is a safety resource
/// bound that we don't really expect to hit in practice.
pub(crate) const POOL_MAX_IDLE: usize = 20;

/// Configuration for an [`crate::HttpClient`] instance.
///
/// Constructed via [`crate::HttpClient::new`] or [`HttpClientBuilder::build`].
#[derive(Debug, Clone)]
pub struct HttpClientConfig {
    base_url: String,
    timeout: Duration,
    treat_http_errors_as_errors: bool,
    retry: Option<RetryConfig>,
    /// If this client is setup for periodic flushes. This mostly affects connection pooling, see
    /// [`HttpClientBuilder::periodic`].
    periodic: bool,
    follow_redirects: bool,
    /// Proxy configuration; none by default.
    proxy: ProxyConfig,
    default_headers: Vec<(String, String)>,
}

impl HttpClientConfig {
    /// Create a config with the given base URL and timeout. HTTP errors are
    /// treated as errors by default.
    pub(crate) fn new(base_url: String, timeout: Duration) -> Self {
        Self {
            base_url,
            timeout,
            treat_http_errors_as_errors: true,
            retry: None,
            periodic: false,
            follow_redirects: false,
            proxy: ProxyConfig::default(),
            default_headers: Vec::new(),
        }
    }

    pub(crate) fn set_base_url(&mut self, base_url: String) {
        self.base_url = base_url;
    }

    /// The headers added to every request unless the request sets one of the same name.
    pub fn default_headers(&self) -> &[(String, String)] {
        &self.default_headers
    }

    /// The base URL for this client.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// The default request timeout.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Whether HTTP 4xx/5xx responses are returned as errors.
    pub fn treat_http_errors_as_errors(&self) -> bool {
        self.treat_http_errors_as_errors
    }

    /// The retry configuration, if retries are enabled.
    pub fn retry(&self) -> Option<&RetryConfig> {
        self.retry.as_ref()
    }

    /// If this client is setup for periodic flushes. See [HttpClientBuilder::periodic].
    pub fn periodic(&self) -> bool {
        self.periodic
    }

    /// Whether redirects are followed. See [HttpClientBuilder::follow_redirects].
    pub fn follow_redirects(&self) -> bool {
        self.follow_redirects
    }

    /// The proxy configuration for this client.
    pub fn proxy(&self) -> &ProxyConfig {
        &self.proxy
    }
}

/// Builder for [`crate::HttpClient`].
///
/// Obtain via [`crate::HttpClient::builder`].
#[derive(Debug)]
pub struct HttpClientBuilder {
    base_url: Option<String>,
    timeout: Option<Duration>,
    treat_http_errors_as_errors: bool,
    retry: Option<RetryConfig>,
    transport: TransportConfig,
    periodic: bool,
    follow_redirects: bool,
    proxy: ProxyConfig,
    default_headers: Vec<(String, String)>,
}

impl Default for HttpClientBuilder {
    fn default() -> Self {
        Self {
            base_url: Default::default(),
            timeout: Default::default(),
            treat_http_errors_as_errors: true,
            retry: Default::default(),
            transport: Default::default(),
            periodic: false,
            follow_redirects: false,
            proxy: ProxyConfig::default(),
            default_headers: Vec::new(),
        }
    }
}

impl HttpClientBuilder {
    /// Create a new builder with default settings.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the base URL. [`HttpClientBuilder::build`] normalizes it to
    /// `scheme://authority[/path]` (no trailing slash, query or fragment) and returns
    /// [`crate::HttpClientError::InvalidConfig`] unless it is an `http` or `https` URL with a host.
    ///
    /// With a Unix socket or named pipe transport the host is ignored, so any base URL is
    /// accepted: one that is not `http(s)` with a host (e.g. `unix:///var/run/datadog/apm.socket`)
    /// is replaced by `http://localhost`. An `https` base URL is rejected with those transports,
    /// since TLS is not supported over them.
    pub fn base_url(mut self, url: String) -> Self {
        self.base_url = Some(url);
        self
    }

    /// Set the default request timeout.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Configure whether HTTP 4xx/5xx responses are returned as errors.
    ///
    /// Default: `true`. Set to `false` to return all responses as successful,
    /// regardless of status code.
    pub fn treat_http_errors_as_errors(mut self, value: bool) -> Self {
        self.treat_http_errors_as_errors = value;
        self
    }

    /// Enable automatic retries with the given configuration.
    pub fn retry(mut self, config: RetryConfig) -> Self {
        self.retry = Some(config);
        self
    }

    /// Route all connections through the given Unix Domain Socket.
    ///
    /// The host portion of the URL is ignored for routing — all requests
    /// are sent over the socket regardless of the URL's host.
    #[cfg(unix)]
    pub fn unix_socket(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.transport = TransportConfig::UnixSocket(path.into());
        self
    }

    /// Route all connections through the given Windows Named Pipe.
    ///
    /// The host portion of the URL is ignored for routing — all requests
    /// are sent over the pipe regardless of the URL's host.
    #[cfg(windows)]
    pub fn windows_named_pipe(mut self, pipe: impl Into<std::ffi::OsString>) -> Self {
        self.transport = TransportConfig::WindowsNamedPipe(pipe.into());
        self
    }

    /// Set whether this client is used for periodic one-shot communication (typically
    /// regularly flushing to the agent or to the backend). Defaults to `false`.
    ///
    /// This setting sets the lifetime of pooled connections to a timeout much smaller than 60s
    /// (e.g. 5s).
    ///
    /// The rationale for having short-lived connection pooling is that we've experienced races when
    /// the connection pooling timeout is higher than the keep-alive timeout of the receiving end.
    /// It's then possible to pick an idle connection and start a request while the connection gets
    /// closed at the same time by the receiver, causing an error.
    ///
    /// Connection pooling was initially entirely disabled by this setting, but it happens that we
    /// send multiple separate requests in a short span of time (e.g. for telemetry on short-lived
    /// apps). In that situation, if we're agentless, making separate HTTPS connections is quite
    /// costly (can be on the order of magnitude of 0.5sec per connection). Having pooling with a
    /// short lifetime is a better choice, since we can reuse the same connection for those multiple
    /// consecutive requests, while avoiding the race condition.
    pub fn periodic(mut self, periodic: bool) -> Self {
        self.periodic = periodic;
        self
    }

    /// Follow HTTP redirects. Defaults to `false`: a 3xx response is returned as it is.
    ///
    /// Following a redirect resends the request, including its body and custom headers such as
    /// credentials, to the redirect target, even when it is another origin.
    ///
    /// Only the reqwest backend can follow redirects: with the hyper backend, enabling this makes
    /// [`HttpClientBuilder::build`] return [`crate::HttpClientError::InvalidConfig`].
    pub fn follow_redirects(mut self, follow: bool) -> Self {
        self.follow_redirects = follow;
        self
    }

    /// Route connections through the given proxy configuration.
    ///
    /// On the hyper backend, building a client with a non-empty [`ProxyConfig`]
    /// requires the `hyper-proxy` feature.
    pub fn proxy(mut self, config: ProxyConfig) -> Self {
        self.proxy = config;
        self
    }

    /// Add a header sent with every request. A header of the same name (case-insensitive) set on
    /// a request replaces it.
    pub fn default_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.default_headers.push((name.into(), value.into()));
        self
    }

    /// Add several default headers. See [`HttpClientBuilder::default_header`].
    pub fn default_headers<K, V>(mut self, it: impl IntoIterator<Item = (K, V)>) -> Self
    where
        K: Into<String>,
        V: Into<String>,
    {
        self.default_headers
            .extend(it.into_iter().map(|(k, v)| (k.into(), v.into())));
        self
    }

    /// Build the [`crate::HttpClient`].
    ///
    /// Returns [`crate::HttpClientError::InvalidConfig`] if required fields
    /// (base URL, timeout) were not set, or if a proxy is combined with a Unix socket or named
    /// pipe transport.
    pub fn build(self) -> Result<crate::HttpClient, crate::HttpClientError> {
        let base_url = self.base_url.ok_or_else(|| {
            crate::HttpClientError::InvalidConfig("base_url is required".to_owned())
        })?;
        let timeout = self.timeout.ok_or_else(|| {
            crate::HttpClientError::InvalidConfig("timeout is required".to_owned())
        })?;
        if !self.proxy.is_empty() && !matches!(self.transport, TransportConfig::Tcp) {
            return Err(crate::HttpClientError::InvalidConfig(
                "a proxy cannot be combined with a Unix socket or named pipe transport".to_owned(),
            ));
        }
        let config = HttpClientConfig {
            base_url,
            timeout,
            treat_http_errors_as_errors: self.treat_http_errors_as_errors,
            retry: self.retry,
            periodic: self.periodic,
            follow_redirects: self.follow_redirects,
            proxy: self.proxy,
            default_headers: self.default_headers,
        };
        crate::HttpClient::from_config_and_transport(config, self.transport)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ensure_crypto_provider() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }

    #[cfg(unix)]
    #[cfg_attr(miri, ignore = "no unsafe in path; pure builder validation logic")]
    #[test]
    fn a_proxy_cannot_be_combined_with_a_unix_socket() {
        let result = HttpClientBuilder::new()
            .base_url("http://localhost:8126".to_owned())
            .timeout(Duration::from_secs(3))
            .proxy(ProxyConfig::all("http://proxy:3128"))
            .unix_socket("/tmp/x.sock")
            .build();
        assert!(matches!(
            result,
            Err(crate::HttpClientError::InvalidConfig(_))
        ));
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure builder validation logic")]
    #[test]
    fn base_url_is_normalized() {
        for (input, expected) in [
            ("http://localhost:8126", "http://localhost:8126"),
            ("http://localhost:8126/", "http://localhost:8126"),
            ("HTTPS://Host:443/p/?q=1#f", "https://host/p"),
            ("http://base/prefix/", "http://base/prefix"),
        ] {
            assert_eq!(normalize_base_url(input).unwrap(), expected, "{input}");
        }
        for input in [
            "",
            "localhost:8126",
            "ftp://host",
            "http://",
            "/path",
            "unix:///x",
        ] {
            assert!(
                matches!(
                    normalize_base_url(input),
                    Err(crate::HttpClientError::InvalidConfig(_))
                ),
                "{input}"
            );
        }
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn a_tcp_client_rejects_a_base_url_that_is_not_http() {
        ensure_crypto_provider();
        for base_url in ["unix:///var/run/datadog/apm.socket", "localhost:8126", ""] {
            let result = HttpClientBuilder::new()
                .base_url(base_url.to_owned())
                .timeout(Duration::from_secs(5))
                .build();
            assert!(
                matches!(result, Err(crate::HttpClientError::InvalidConfig(_))),
                "{base_url:?}"
            );
        }
    }

    #[cfg(unix)]
    #[cfg_attr(miri, ignore)]
    #[test]
    fn a_unix_socket_client_accepts_any_base_url() {
        ensure_crypto_provider();
        for (base_url, expected) in [
            (
                "unix:///var/run/datadog/apm.socket",
                LOCAL_TRANSPORT_BASE_URL,
            ),
            ("localhost:8126", LOCAL_TRANSPORT_BASE_URL),
            ("", LOCAL_TRANSPORT_BASE_URL),
            ("http://agent:8126/prefix/", "http://agent:8126/prefix"),
        ] {
            let client = HttpClientBuilder::new()
                .base_url(base_url.to_owned())
                .timeout(Duration::from_secs(5))
                .unix_socket("/tmp/agent.sock")
                .build()
                .unwrap_or_else(|e| panic!("{base_url:?}: {e}"));
            assert_eq!(client.config().base_url(), expected, "{base_url:?}");
        }
    }

    #[cfg(unix)]
    #[cfg_attr(miri, ignore)]
    #[test]
    fn a_unix_socket_client_rejects_an_https_base_url() {
        ensure_crypto_provider();
        for base_url in ["https://agent", "HTTPS://agent:8126/prefix"] {
            let result = HttpClientBuilder::new()
                .base_url(base_url.to_owned())
                .timeout(Duration::from_secs(5))
                .unix_socket("/tmp/agent.sock")
                .build();
            assert!(
                matches!(result, Err(crate::HttpClientError::InvalidConfig(_))),
                "{base_url:?}"
            );
        }
    }

    #[cfg(windows)]
    #[cfg_attr(miri, ignore)]
    #[test]
    fn a_named_pipe_client_accepts_any_base_url() {
        ensure_crypto_provider();
        let client = HttpClientBuilder::new()
            .base_url(r"windows:\\.\pipe\agent".to_owned())
            .timeout(Duration::from_secs(5))
            .windows_named_pipe(r"\\.\pipe\agent")
            .build()
            .unwrap();
        assert_eq!(client.config().base_url(), LOCAL_TRANSPORT_BASE_URL);
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure builder validation logic")]
    #[test]
    fn no_proxy_list_is_split_trimmed_and_stripped_of_empty_entries() {
        let proxy = ProxyConfig::all("http://proxy:3128")
            .with_no_proxy_list(" localhost, ,127.0.0.1,,.internal.corp ");
        assert_eq!(
            proxy.no_proxy(),
            ["localhost", "127.0.0.1", ".internal.corp"]
        );
        assert!(
            ProxyConfig::default()
                .with_no_proxy_list("")
                .no_proxy()
                .is_empty()
        );
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure debug formatting check")]
    #[test]
    fn debug_redacts_proxy_urls() {
        let proxy = ProxyConfig::all("http://user:secret-all@proxy:3128")
            .with_http("http://user:secret-http@proxy:3128")
            .with_https("http://user:secret-https@proxy:3128")
            .with_no_proxy(["localhost".to_owned()]);
        let builder = HttpClientBuilder::new()
            .base_url("http://localhost:8126".to_owned())
            .timeout(Duration::from_secs(3))
            .proxy(proxy.clone());
        let debugs = [
            format!("{proxy:?}"),
            format!("{builder:?}"),
            #[cfg(any(feature = "reqwest-backend", feature = "hyper-proxy"))]
            {
                ensure_crypto_provider();
                format!("{:?}", builder.build().unwrap())
            },
        ];
        for debug in debugs {
            assert!(!debug.contains("secret"), "{debug}");
            assert!(debug.contains("localhost"), "{debug}");
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure config getter logic")]
    #[test]
    fn config_getters() {
        let config =
            HttpClientConfig::new("http://localhost:8126".to_owned(), Duration::from_secs(3));
        assert_eq!(config.base_url(), "http://localhost:8126");
        assert_eq!(config.timeout(), Duration::from_secs(3));
        assert!(config.treat_http_errors_as_errors());
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure builder validation logic")]
    #[test]
    fn builder_missing_base_url() {
        let result = HttpClientBuilder::new()
            .timeout(Duration::from_secs(5))
            .build();
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("base_url is required")
        );
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure builder validation logic")]
    #[test]
    fn builder_missing_timeout() {
        let result = HttpClientBuilder::new()
            .base_url("http://localhost".to_owned())
            .build();
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("timeout is required")
        );
    }

    #[cfg_attr(miri, ignore)] // real TLS/HTTP client construction is prohibitively slow under Miri
    #[test]
    fn builder_success() {
        ensure_crypto_provider();
        let client = HttpClientBuilder::new()
            .base_url("http://localhost:8126".to_owned())
            .timeout(Duration::from_secs(3))
            .build();
        assert!(client.is_ok());
    }

    #[cfg_attr(miri, ignore)] // real TLS/HTTP client construction is prohibitively slow under Miri
    #[test]
    fn builder_treat_http_errors_defaults_true() {
        ensure_crypto_provider();
        let client = HttpClientBuilder::new()
            .base_url("http://localhost".to_owned())
            .timeout(Duration::from_secs(1))
            .build()
            .unwrap();
        assert!(client.config().treat_http_errors_as_errors());
    }

    #[cfg_attr(miri, ignore)] // real TLS/HTTP client construction is prohibitively slow under Miri
    #[test]
    fn builder_treat_http_errors_set_false() {
        ensure_crypto_provider();
        let client = HttpClientBuilder::new()
            .base_url("http://localhost".to_owned())
            .timeout(Duration::from_secs(1))
            .treat_http_errors_as_errors(false)
            .build()
            .unwrap();
        assert!(!client.config().treat_http_errors_as_errors());
    }

    #[cfg_attr(miri, ignore)] // real TLS/HTTP client construction is prohibitively slow under Miri
    #[test]
    fn builder_periodic_defaults_false() {
        ensure_crypto_provider();
        let client = HttpClientBuilder::new()
            .base_url("http://localhost".to_owned())
            .timeout(Duration::from_secs(1))
            .build()
            .unwrap();
        assert!(!client.config().periodic());
    }

    #[cfg_attr(miri, ignore)] // real TLS/HTTP client construction is prohibitively slow under Miri
    #[test]
    fn builder_follow_redirects_defaults_false() {
        ensure_crypto_provider();
        let client = HttpClientBuilder::new()
            .base_url("http://localhost".to_owned())
            .timeout(Duration::from_secs(1))
            .build()
            .unwrap();
        assert!(!client.config().follow_redirects());
    }

    #[cfg_attr(miri, ignore)] // real TLS/HTTP client construction is prohibitively slow under Miri
    #[test]
    fn builder_periodic_set_true() {
        ensure_crypto_provider();
        let client = HttpClientBuilder::new()
            .base_url("http://localhost".to_owned())
            .timeout(Duration::from_secs(1))
            .periodic(true)
            .build()
            .unwrap();
        assert!(client.config().periodic());
    }
}
