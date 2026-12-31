// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! reqwest-based HTTP backend (compiled when the `reqwest-backend` feature is active).

use crate::config::{HttpClientConfig, TransportConfig};
use crate::request::HttpMethod;
use crate::{HttpClientError, HttpRequest, HttpResponse};

/// A backend that sends HTTP requests via [`reqwest::Client`].
///
/// Holds a connection-pooling client that is reused across all requests.
#[derive(Debug)]
pub(crate) struct ReqwestBackend {
    client: reqwest::Client,
    /// Whether the client's base URL uses `https`, recorded at construction.
    base_url_is_https: bool,
}

impl super::Backend for ReqwestBackend {
    // Creates a `reqwest::Client` with connection pooling enabled.
    fn new(
        client_config: &HttpClientConfig,
        transport: TransportConfig,
    ) -> Result<Self, HttpClientError> {
        let mut builder = reqwest::Client::builder().timeout(client_config.timeout());
        if !client_config.follow_redirects() {
            builder = builder.redirect(reqwest::redirect::Policy::none());
        }
        let base_url_is_https = is_https_url(client_config.base_url());

        // Without `no_proxy()`, reqwest reads the proxy environment variables
        // and system proxy settings.
        let proxy_config = client_config.proxy();
        if proxy_config.is_empty() {
            builder = builder.no_proxy();
        } else {
            // One proxy per scheme: reqwest takes `Proxy-Authorization` from the
            // first configured proxy with credentials matching the destination,
            // not from the one it connects through, so overlapping proxies would
            // send one proxy's credentials to another.
            let no_proxy = reqwest::NoProxy::from_string(&proxy_config.no_proxy_joined());
            let all = proxy_config.all_proxy();
            if let Some(url) = proxy_config.http_proxy().or(all) {
                builder = add_proxy(builder, url, |url| reqwest::Proxy::http(url), &no_proxy)?;
            }
            if let Some(url) = proxy_config.https_proxy().or(all) {
                builder = add_proxy(builder, url, |url| reqwest::Proxy::https(url), &no_proxy)?;
            }
            // The proxies are added first so their URLs are still validated.
            if proxy_config.no_proxy_matches_all() {
                builder = builder.no_proxy();
            }
        }

        // Route reqwest HTTPS through the shared TLS configuration so the
        // compromised-key distrust check and the selected crypto provider apply
        // (see `crate::tls`). Without this, reqwest would build its own platform
        // verifier, bypassing the distrust wrapper.
        //
        // Only HTTPS base URLs get the preconfigured TLS backend: building the
        // configuration eagerly loads the system CA roots, which must not happen
        // for plain-HTTP clients in minimal environments that have no CA
        // certificates installed.
        //
        // reqwest builds its default rustls configuration, and panics without a crypto provider,
        // even for plain-HTTP base URLs, so the provider is installed in every case.
        #[cfg(any(feature = "https", feature = "fips"))]
        crate::tls::ensure_crypto_provider_initialized();
        #[cfg(any(feature = "https", feature = "fips"))]
        if base_url_is_https {
            builder = builder.tls_backend_preconfigured(crate::tls::build_tls_config()?);
        } else if client_config.follow_redirects() {
            // Plain-HTTP clients have no preconfigured TLS backend (see above),
            // so a redirect to an `https` URL would negotiate TLS on reqwest's
            // default verifier, bypassing the compromised-key distrust check.
            // Stop such redirects instead of following them: the redirect
            // response itself is returned to the caller and no TLS connection
            // to the redirected URL is ever made.
            builder = builder.redirect(reqwest::redirect::Policy::custom(|attempt| {
                // Custom policies do not inherit the default hop limit, so keep
                // parity with reqwest's default (`Policy::limited(10)`) to bound
                // loops: `previous()` includes the initial URL, so the default
                // allows 10 redirects and errors on the 11th.
                if attempt.previous().len() > 10 {
                    attempt.error("too many redirects")
                } else if attempt.url().scheme().eq_ignore_ascii_case("http") {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }));
        }

        match transport {
            TransportConfig::Tcp => {}
            #[cfg(unix)]
            TransportConfig::UnixSocket(path) => {
                builder = builder.unix_socket(path);
            }
            #[cfg(windows)]
            TransportConfig::WindowsNamedPipe(pipe) => {
                builder = builder.windows_named_pipe(pipe);
            }
        }

        // Limit the number of idle connections kept in the pool, as a safety resource bound.
        builder = builder.pool_max_idle_per_host(crate::config::POOL_MAX_IDLE);

        // Miri's `setsockopt` shim accepts only SO_REUSEADDR/IP_TTL/TCP_NODELAY, while
        // reqwest enables TCP keepalive (SO_KEEPALIVE, TCP_KEEPIDLE/INTVL/RETRIES) and
        // TCP_USER_TIMEOUT by default — any of them aborts every real connect under miri.
        // All four fold into one gate: any value left set makes hyper-util call the option.
        #[cfg(miri)]
        {
            builder = builder
                .tcp_keepalive(None)
                .tcp_keepalive_interval(None)
                .tcp_keepalive_retries(None);
        }
        #[cfg(all(
            miri,
            any(target_os = "android", target_os = "fuchsia", target_os = "linux")
        ))]
        {
            builder = builder.tcp_user_timeout(None);
        }

        if client_config.periodic() {
            builder = builder.pool_idle_timeout(crate::config::PERIODIC_POOL_IDLE_TIMEOUT);
        }

        let client = builder
            .build()
            .map_err(|e| HttpClientError::InvalidConfig(error_chain(&e)))?;
        Ok(Self {
            client,
            base_url_is_https,
        })
    }

    async fn send(
        &self,
        request: HttpRequest,
        config: &HttpClientConfig,
    ) -> Result<HttpResponse, HttpClientError> {
        if is_https_url(&request.url) != self.base_url_is_https {
            return Err(super::scheme_mismatch(&request.url));
        }

        let method = match request.method {
            HttpMethod::Get => reqwest::Method::GET,
            HttpMethod::Post => reqwest::Method::POST,
            HttpMethod::Put => reqwest::Method::PUT,
            HttpMethod::Delete => reqwest::Method::DELETE,
            HttpMethod::Head => reqwest::Method::HEAD,
            HttpMethod::Patch => reqwest::Method::PATCH,
            HttpMethod::Options => reqwest::Method::OPTIONS,
        };

        let mut builder = request.headers.iter().fold(
            self.client.request(method, &request.url),
            |builder, (name, value)| builder.header(name, value),
        );

        if !request.multipart_parts.is_empty() && !request.body.is_empty() {
            return Err(HttpClientError::InvalidConfig(
                "request cannot have both multipart parts and a body".to_owned(),
            ));
        }

        if !request.multipart_parts.is_empty() {
            builder = builder.multipart(build_multipart_form(request.multipart_parts)?);
        } else if !request.body.is_empty() {
            builder = builder.body(request.body);
        }

        if let Some(timeout) = request.timeout {
            builder = builder.timeout(timeout);
        }

        let response = builder.send().await.map_err(map_reqwest_error)?;

        let status = response.status().as_u16();

        // Collect headers before consuming the response body.
        let headers: Vec<(String, String)> = response
            .headers()
            .iter()
            .map(|(name, value)| {
                let v = value.to_str().map_err(|_| {
                    HttpClientError::IoError(format!(
                        "response header '{}' contains non-UTF-8 value",
                        name
                    ))
                })?;
                Ok((name.as_str().to_string(), v.to_string()))
            })
            .collect::<Result<Vec<_>, HttpClientError>>()?;

        let body_bytes = response.bytes().await.map_err(map_reqwest_error)?;

        if config.treat_http_errors_as_errors() && status >= 400 {
            return Err(HttpClientError::RequestFailed {
                status,
                body: String::from_utf8_lossy(&body_bytes).into_owned(),
            });
        }

        Ok(HttpResponse {
            status_code: status,
            headers,
            body: body_bytes,
        })
    }
}

/// Adds the proxy at `url` to `builder`, honoring the `no_proxy` bypass entries.
/// The error never echoes the URL, which may carry credentials.
fn add_proxy(
    builder: reqwest::ClientBuilder,
    url: &str,
    proxy: impl FnOnce(&str) -> reqwest::Result<reqwest::Proxy>,
    no_proxy: &Option<reqwest::NoProxy>,
) -> Result<reqwest::ClientBuilder, HttpClientError> {
    if !proxy_url_routable(url) {
        return Err(HttpClientError::InvalidConfig(
            "invalid proxy URL: the transport cannot route through it".to_owned(),
        ));
    }
    let proxy = proxy(url)
        .map_err(|e| HttpClientError::InvalidConfig(error_chain(&e)))?
        .no_proxy(no_proxy.clone());
    Ok(builder.proxy(proxy))
}

/// Whether reqwest actually routes through the proxy at `url`. reqwest hands
/// the normalized URL (`user:@` becomes `user@`) to hyper-util's matcher,
/// which re-parses it as an `http::Uri` and drops userinfo without a `:`; a
/// URL it cannot parse (e.g. `{` in the host, which `url` accepts) or a
/// username without a password silently connects directly.
fn proxy_url_routable(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && (url.username().is_empty() || url.password().is_some())
            && url.as_str().parse::<http::Uri>().is_ok()
    })
}

/// Convert our `MultipartPart` list into a `reqwest::multipart::Form`.
fn build_multipart_form(
    parts: Vec<crate::request::MultipartPart>,
) -> Result<reqwest::multipart::Form, HttpClientError> {
    parts
        .into_iter()
        .try_fold(reqwest::multipart::Form::new(), |form, part| {
            let mut reqwest_part = reqwest::multipart::Part::bytes(part.data.to_vec());

            if let Some(filename) = part.filename {
                reqwest_part = reqwest_part.file_name(filename);
            }

            if let Some(ct) = part.content_type {
                reqwest_part = reqwest_part
                    .mime_str(&ct)
                    .map_err(|e| HttpClientError::InvalidConfig(e.to_string()))?;
            }

            Ok(form.part(part.name, reqwest_part))
        })
}

/// Returns whether `url` is parsed with an `https` scheme.
fn is_https_url(url: &str) -> bool {
    reqwest::Url::parse(url)
        .map(|url| url.scheme().eq_ignore_ascii_case("https"))
        .unwrap_or(false)
}

/// Map a `reqwest::Error` to our `HttpClientError` variants.
///
/// The message includes the whole error source chain, since relevant details
/// (e.g. TLS rejection reasons) only appear in nested sources.
fn map_reqwest_error(e: reqwest::Error) -> HttpClientError {
    if e.is_timeout() {
        HttpClientError::TimedOut
    } else if e.is_connect() {
        HttpClientError::ConnectionFailed(error_chain(&e))
    } else if e.is_builder() {
        HttpClientError::InvalidConfig(error_chain(&e))
    } else {
        HttpClientError::IoError(error_chain(&e))
    }
}

/// Renders an error together with its whole source chain.
fn error_chain(error: &dyn std::error::Error) -> String {
    let mut chain = error.to_string();
    let mut source = error.source();
    while let Some(error) = source {
        chain.push_str(": ");
        chain.push_str(&error.to_string());
        source = error.source();
    }
    chain
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HttpRequest;
    use crate::backend::Backend;
    use crate::config::{HttpClientConfig, TransportConfig};
    use crate::request::HttpMethod;
    use core::time::Duration;

    fn backend(base_url: &str) -> (ReqwestBackend, HttpClientConfig) {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let config = HttpClientConfig::new(base_url.to_owned(), Duration::from_secs(5));
        let backend = ReqwestBackend::new(&config, TransportConfig::Tcp).expect("valid config");
        (backend, config)
    }

    /// Asserts that `request_url` through a client built with `base_url` is
    /// rejected as a non-retryable scheme-mismatch configuration error.
    async fn assert_scheme_mismatch(base_url: &str, request_url: &str) {
        let (backend, config) = backend(base_url);
        let request = HttpRequest::new(HttpMethod::Get, request_url.to_owned());
        let error = backend.send(request, &config).await.expect_err(&format!(
            "request URL '{request_url}' must be rejected by a '{base_url}' client"
        ));
        assert!(
            matches!(error, HttpClientError::InvalidConfig(ref message) if message.contains("scheme")),
            "unexpected error: {error}"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn proxy_urls_reqwest_cannot_route_through_are_rejected() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let build = |url: &str| {
            crate::HttpClient::builder()
                .base_url("http://localhost:8126".to_owned())
                .timeout(Duration::from_secs(5))
                .proxy(crate::ProxyConfig::all(url))
                .build()
        };
        for url in [
            "http://user@127.0.0.1:1",
            "http://user:@127.0.0.1:1",
            "http://pro{xy:3128",
            "socks5://127.0.0.1:1080",
            "not a url",
        ] {
            assert!(
                matches!(build(url), Err(HttpClientError::InvalidConfig(ref message)) if !message.contains(url)),
                "expected non-disclosing InvalidConfig for {url}"
            );
        }
        for url in [
            "http://user:pass@127.0.0.1:1",
            "http://:pass@127.0.0.1:1",
            "http://127.0.0.1:1",
        ] {
            assert!(build(url).is_ok(), "rejected {url}");
        }
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn rejects_request_urls_that_mismatch_the_base_scheme() {
        // HTTPS requests through a plain-HTTP client.
        assert_scheme_mismatch("http://localhost:8126", "https://example.com/").await;
        assert_scheme_mismatch("http://localhost:8126", " https://example.com/").await;
        assert_scheme_mismatch("http://localhost:8126", "ht	tps://example.com/").await;
        // Plain-HTTP requests through an HTTPS-based client.
        assert_scheme_mismatch("https://localhost:8126", "http://localhost:8126/ping").await;
        assert_scheme_mismatch("https://localhost:8126", " http://localhost:8126/ping").await;
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn matching_scheme_request_urls_pass_url_validation() {
        let (backend, config) = backend("http://localhost:8126");
        // Port 1 (discard protocol) is not served; the request must pass URL
        // validation and proceed to the refused connection.
        let request = HttpRequest::new(HttpMethod::Get, "http://127.0.0.1:1/ping".to_owned());
        if let Err(HttpClientError::InvalidConfig(message)) = backend.send(request, &config).await {
            panic!("request with a matching scheme must pass URL validation: {message}");
        }
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn a_malformed_header_is_a_non_retryable_invalid_config() {
        let (backend, config) = backend("http://localhost:8126");
        let mut request = HttpRequest::new(HttpMethod::Get, "http://127.0.0.1:1/".to_owned());
        request
            .headers_mut()
            .push(("bad header".to_owned(), "v".to_owned()));

        let error = backend
            .send(request, &config)
            .await
            .expect_err("malformed header");

        assert!(
            matches!(error, HttpClientError::InvalidConfig(_)),
            "unexpected error: {error}"
        );
        assert!(!crate::retry::is_retryable(&error));
    }
}
