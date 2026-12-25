// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::config::{HttpClientConfig, TransportConfig};
use crate::request::HttpMethod;
use crate::{HttpClientError, HttpRequest, HttpResponse};

use http_body_util::BodyExt;
use libdd_networking::connector::Connector;
use libdd_networking::http_common::{self, Body};
use libdd_types::multipart::{MultipartFormData, MultipartPart};
use std::task::Poll;

/// Build the connector for a client: direct unless a proxy is configured.
fn build_connector(config: &HttpClientConfig) -> Result<Connector, HttpClientError> {
    let proxy = config.proxy();
    if proxy.is_empty() {
        return Ok(Connector::default());
    }

    #[cfg(not(feature = "hyper-proxy"))]
    {
        Err(HttpClientError::InvalidConfig(
            "proxy configuration requires the `hyper-proxy` feature on libdd-http-client"
                .to_owned(),
        ))
    }

    #[cfg(feature = "hyper-proxy")]
    {
        use libdd_networking::connector::{Matcher, proxy_url_routable};

        // The error never echoes the URL, which may carry credentials.
        let validate = |url: Option<&str>| -> Result<(), HttpClientError> {
            let Some(url) = url else { return Ok(()) };
            if !proxy_url_routable(url) {
                return Err(HttpClientError::InvalidConfig(
                    "invalid proxy URL: the transport cannot route through it".to_owned(),
                ));
            }
            Ok(())
        };
        validate(proxy.all_proxy())?;
        validate(proxy.http_proxy())?;
        validate(proxy.https_proxy())?;
        if proxy.no_proxy_matches_all() {
            return Ok(Connector::default());
        }

        let mut matcher = Matcher::builder();
        if let Some(url) = proxy.all_proxy() {
            matcher = matcher.all(url.to_owned());
        }
        if let Some(url) = proxy.http_proxy() {
            matcher = matcher.http(url.to_owned());
        }
        if let Some(url) = proxy.https_proxy() {
            matcher = matcher.https(url.to_owned());
        }
        let no_proxy = proxy.no_proxy_joined();
        if !no_proxy.is_empty() {
            matcher = matcher.no(no_proxy);
        }
        Ok(Connector::with_proxy(matcher.build()))
    }
}

pub(crate) struct HyperBackend {
    client: http_common::GenericHttpClient<Connector>,
    transport: TransportConfig,
    base_url_is_https: bool,
}

impl std::fmt::Debug for HyperBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HyperBackend")
            .field("transport", &self.transport)
            .field("base_url_is_https", &self.base_url_is_https)
            .finish_non_exhaustive()
    }
}

/// Returns whether `url` parses with an `https` scheme.
fn is_https_url(url: &str) -> bool {
    url.parse::<hyper::Uri>().is_ok_and(|uri| {
        uri.scheme_str()
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https"))
    })
}

impl HyperBackend {
    /// Rewrite the request URL for UDS/Named Pipe transports.
    fn rewrite_url(&self, url: &str) -> Result<hyper::Uri, HttpClientError> {
        match &self.transport {
            TransportConfig::Tcp => url.parse().map_err(|e: hyper::http::uri::InvalidUri| {
                HttpClientError::InvalidConfig(e.to_string())
            }),
            #[cfg(unix)]
            TransportConfig::UnixSocket(path) => build_transport_uri(
                url,
                libdd_networking::connector::uds::socket_path_to_uri(path),
            ),
            #[cfg(windows)]
            TransportConfig::WindowsNamedPipe(pipe) => build_transport_uri(
                url,
                libdd_networking::connector::named_pipe::named_pipe_path_to_uri(
                    std::path::Path::new(pipe),
                ),
            ),
        }
    }
}

/// Build a transport URI by combining a transport-specific base URI with the
/// path from the original request URL.
fn build_transport_uri(
    url: &str,
    transport_uri: Result<hyper::Uri, hyper::http::Error>,
) -> Result<hyper::Uri, HttpClientError> {
    let parsed: hyper::Uri = url
        .parse()
        .map_err(|e: hyper::http::uri::InvalidUri| HttpClientError::InvalidConfig(e.to_string()))?;
    let request_path = parsed.path_and_query().map_or("/", |pq| pq.as_str());
    let base = transport_uri.map_err(|e| HttpClientError::InvalidConfig(e.to_string()))?;
    format!(
        "{}://{}{}",
        base.scheme_str().unwrap_or("unix"),
        base.authority().map_or("", |a| a.as_str()),
        request_path
    )
    .parse()
    .map_err(|e: hyper::http::uri::InvalidUri| HttpClientError::InvalidConfig(e.to_string()))
}

/// Build the request body from an HttpRequest, returning the body and an
/// optional Content-Type header for multipart requests.
fn build_body(request: &mut HttpRequest) -> Result<(Body, Option<String>), HttpClientError> {
    if !request.multipart_parts.is_empty() && !request.body.is_empty() {
        return Err(HttpClientError::InvalidConfig(
            "request cannot have both multipart parts and a body".to_owned(),
        ));
    }

    if !request.multipart_parts.is_empty() {
        let parts: Vec<MultipartPart> = std::mem::take(&mut request.multipart_parts)
            .into_iter()
            .map(convert_multipart_part)
            .collect();
        let form = MultipartFormData::encode(parts);
        let ct = form.content_type();
        let length = form.content_length();
        Ok((
            Body::boxed(ChunkedBody::new(form.into_chunks(), length)),
            Some(ct),
        ))
    } else if !request.body.is_empty() {
        let body = std::mem::take(&mut request.body);
        Ok((Body::from_bytes(body), None))
    } else {
        Ok((Body::empty(), None))
    }
}

/// A body sent as one frame per chunk, without merging them. Its exact length is reported so
/// hyper sends `Content-Length` instead of chunked encoding.
struct ChunkedBody {
    chunks: std::vec::IntoIter<bytes::Bytes>,
    remaining: u64,
}

impl ChunkedBody {
    fn new(chunks: Vec<bytes::Bytes>, length: usize) -> Self {
        Self {
            chunks: chunks.into_iter(),
            remaining: u64::try_from(length).unwrap_or(u64::MAX),
        }
    }
}

impl hyper::body::Body for ChunkedBody {
    type Data = bytes::Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        let next = self.chunks.next();
        if let Some(chunk) = &next {
            self.remaining = self
                .remaining
                .saturating_sub(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
        }
        std::task::Poll::Ready(next.map(|chunk| Ok(hyper::body::Frame::data(chunk))))
    }

    fn is_end_stream(&self) -> bool {
        self.chunks.len() == 0
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        hyper::body::SizeHint::with_exact(self.remaining)
    }
}

fn convert_multipart_part(p: crate::request::MultipartPart) -> MultipartPart {
    let mut part = MultipartPart::new(p.name, p.data);
    if let Some(f) = p.filename {
        part = part.filename(f);
    }
    if let Some(ct) = p.content_type {
        part = part.content_type(ct);
    }
    part
}

fn convert_method(method: HttpMethod) -> hyper::http::Method {
    match method {
        HttpMethod::Get => hyper::http::Method::GET,
        HttpMethod::Post => hyper::http::Method::POST,
        HttpMethod::Put => hyper::http::Method::PUT,
        HttpMethod::Delete => hyper::http::Method::DELETE,
        HttpMethod::Head => hyper::http::Method::HEAD,
        HttpMethod::Patch => hyper::http::Method::PATCH,
        HttpMethod::Options => hyper::http::Method::OPTIONS,
    }
}

fn collect_response_headers<T>(
    response: &hyper::http::Response<T>,
) -> Result<Vec<(String, String)>, HttpClientError> {
    response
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
        .collect()
}

fn map_hyper_error(e: hyper_util::client::legacy::Error) -> HttpClientError {
    let err = http_common::ClientError::from(e);
    match err.kind() {
        http_common::ErrorKind::Timeout => HttpClientError::TimedOut,
        http_common::ErrorKind::Closed => HttpClientError::ConnectionFailed(err.to_string()),
        _ => HttpClientError::IoError(err.to_string()),
    }
}

impl super::Backend for HyperBackend {
    fn new(
        client_config: &HttpClientConfig,
        transport: TransportConfig,
    ) -> Result<Self, HttpClientError> {
        if client_config.follow_redirects() {
            return Err(HttpClientError::InvalidConfig(
                "the hyper backend does not follow redirects".to_owned(),
            ));
        }
        let mut builder = http_common::client_builder();

        // Limit the number of idle connections kept in the pool, as a safety resource bound.
        builder.pool_max_idle_per_host(crate::config::POOL_MAX_IDLE);

        if client_config.periodic() {
            // Pool connections with a small idle timeout instead of disabling pooling entirely,
            // so consecutive requests within a flush interval can still reuse a connection
            // while avoiding reusing connections the receiver may have closed.
            builder
                .pool_timer(hyper_util::rt::TokioTimer::new())
                .pool_idle_timeout(crate::config::PERIODIC_POOL_IDLE_TIMEOUT);
        }

        Ok(Self {
            client: builder.build(build_connector(client_config)?),
            transport,
            base_url_is_https: is_https_url(client_config.base_url()),
        })
    }

    async fn send(
        &self,
        mut request: HttpRequest,
        config: &HttpClientConfig,
    ) -> Result<HttpResponse, HttpClientError> {
        if is_https_url(&request.url) != self.base_url_is_https {
            return Err(super::scheme_mismatch(&request.url));
        }
        let uri = self.rewrite_url(&request.url)?;
        let method = convert_method(request.method);
        let (body, multipart_content_type) = build_body(&mut request)?;

        let mut builder = request.headers.iter().fold(
            hyper::http::Request::builder().method(method).uri(uri),
            |builder, (name, value)| builder.header(name.as_str(), value.as_str()),
        );

        if let Some(ct) = multipart_content_type {
            builder = builder.header("content-type", ct);
        }

        let hyper_request = builder
            .body(body)
            .map_err(|e| HttpClientError::InvalidConfig(e.to_string()))?;

        let timeout = request.timeout.unwrap_or(config.timeout());
        let (status, headers, body_bytes) = tokio::time::timeout(timeout, async {
            let response = self
                .client
                .request(hyper_request)
                .await
                .map_err(map_hyper_error)?;

            let status = response.status().as_u16();
            let headers = collect_response_headers(&response)?;

            let body_bytes = response
                .into_body()
                .collect()
                .await
                .map_err(|e| HttpClientError::IoError(e.to_string()))?
                .to_bytes();

            Ok::<_, HttpClientError>((status, headers, body_bytes))
        })
        .await
        .map_err(|_| HttpClientError::TimedOut)??;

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
