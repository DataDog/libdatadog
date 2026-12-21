// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use alloc::sync::Arc;
use core::task::{Context, Poll};

use futures::FutureExt;
use futures::future::BoxFuture;
use hyper_util::client::legacy::connect::proxy::Tunnel;
use hyper_util::client::proxy::matcher::Matcher;

use super::Connector;
use super::conn_stream::{ConnStream, ConnStreamError};
#[cfg(feature = "tls-core")]
use super::{HttpConnector, https};

/// Whether `Connector::with_proxy` can actually route through the proxy at
/// `url`. hyper-util's matcher silently drops some URLs `http::Uri` accepts
/// (username-only or empty userinfo, raw non-ASCII hosts) and accepts socks
/// schemes it cannot dial; a matcher built from those connects directly,
/// so callers must reject them.
pub fn proxy_url_routable(url: &str) -> bool {
    let Ok(uri) = url.parse::<http::Uri>() else {
        return false;
    };
    if !matches!(uri.scheme_str(), Some("http") | Some("https")) || uri.host().is_none() {
        return false;
    }

    let probe = http::Uri::from_static("http://proxy-validation.invalid/");
    Matcher::builder()
        .all(url)
        .build()
        .intercept(&probe)
        .is_some()
}

/// Wraps a direct `Connector` to route its connections through the proxies
/// selected by a `Matcher`.
#[derive(Clone)]
pub(super) struct HttpProxyConnector {
    matcher: Arc<Matcher>,
    #[cfg(feature = "tls-core")]
    tls_config: Option<rustls::ClientConfig>,
    #[cfg(feature = "tls-core")]
    proxy_dialer: Option<hyper_rustls::HttpsConnector<HttpConnector>>,
    direct: Connector,
}

impl HttpProxyConnector {
    /// Reuses the direct connector's TLS configuration to avoid loading root certificates again.
    pub(super) fn new(
        direct: Connector,
        matcher: Matcher,
        #[cfg(feature = "tls-core")] tls_config: Option<rustls::ClientConfig>,
    ) -> Self {
        #[cfg(feature = "tls-core")]
        let proxy_dialer = tls_config.clone().map(https::build_https_connector);
        Self {
            matcher: Arc::new(matcher),
            #[cfg(feature = "tls-core")]
            tls_config,
            #[cfg(feature = "tls-core")]
            proxy_dialer,
            direct,
        }
    }

    pub(super) fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), ConnStreamError>> {
        tower_service::Service::poll_ready(&mut self.direct, cx)
    }

    pub(super) fn build_conn_stream(
        &mut self,
        uri: hyper::Uri,
        require_tls: bool,
    ) -> BoxFuture<'static, Result<ConnStream, ConnStreamError>> {
        let Some(intercept) = self.matcher.intercept(&uri) else {
            return tower_service::Service::call(&mut self.direct, uri);
        };

        // Tunnel defaults to 443 when the destination omits a port, even for
        // HTTP. Normalize only the tunnel destination; proxy matching and the
        // request URI retain their original scheme, host and path.
        let uri = match tunnel_destination(uri) {
            Ok(uri) => uri,
            Err(error) => return futures::future::ready(Err(error.into())).boxed(),
        };

        #[cfg(feature = "tls-core")]
        if let (Some(tls_config), Some(proxy_dialer)) = (&self.tls_config, &self.proxy_dialer) {
            let mut tunnel = Tunnel::new(intercept.uri().clone(), proxy_dialer.clone());
            if let Some(auth) = intercept.basic_auth() {
                tunnel = tunnel.with_auth(auth.clone());
            }

            let mut https = hyper_rustls::HttpsConnectorBuilder::new()
                .with_tls_config(tls_config.clone())
                .https_or_http()
                .enable_http1()
                .wrap_connector(tunnel);

            return ConnStream::from_https_connector_with_uri(&mut https, uri, require_tls).boxed();
        }

        // No crypto provider is available, proxy only via http
        if !require_tls && intercept.uri().scheme_str() == Some("http") {
            let mut tunnel = Tunnel::new(intercept.uri().clone(), super::new_http_connector());
            if let Some(auth) = intercept.basic_auth() {
                tunnel = tunnel.with_auth(auth.clone());
            }
            return ConnStream::from_tunnel_with_uri(&mut tunnel, uri).boxed();
        }

        futures::future::ready(Err(
            super::errors::Error::CannotEstablishTlsConnection.into()
        ))
        .boxed()
    }
}

fn tunnel_destination(uri: hyper::Uri) -> Result<hyper::Uri, http::Error> {
    if uri.scheme_str() != Some("http") || uri.port_u16().is_some() {
        return Ok(uri);
    }
    let mut parts = uri.into_parts();
    if let Some(authority) = &parts.authority {
        parts.authority = Some(format!("{authority}:80").parse()?);
    }
    Ok(hyper::Uri::from_parts(parts)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[cfg_attr(miri, ignore = "no unsafe in path; pure proxy URL matching")]
    #[test]
    fn proxy_url_routable_pins_the_matcher_quirks() {
        for url in [
            "http://user@proxy:8080",
            "http://@proxy:8080",
            "http://caf\u{e9}.example:8080",
            "socks5://proxy:1080",
            "//proxy:8080",
            "proxy:8080",
            "ftp://proxy",
            "http://",
            "not a url",
            "",
        ] {
            assert!(!proxy_url_routable(url), "accepted {url}");
        }

        for url in [
            "http://user:pass@proxy:8080",
            "http://user:@proxy:8080",
            "http://:pass@proxy:8080",
            "http://proxy:8080",
            "http://proxy",
            "https://[::1]:8443",
            "http://xn--caf-dma.example:8080",
        ] {
            assert!(proxy_url_routable(url), "rejected {url}");
        }
    }

    #[cfg_attr(miri, ignore = "native proxy machinery; no crate unsafe in path")]
    #[tokio::test]
    async fn proxy_connect_preserves_scheme_ports_and_authentication() {
        let listener = Arc::new(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap());
        let Connector::Proxy(mut connector) = Connector::with_proxy(
            Matcher::builder()
                .all(format!(
                    "http://user:password@{}",
                    listener.local_addr().unwrap()
                ))
                .build(),
        ) else {
            panic!("with_proxy should construct a proxy connector");
        };
        #[cfg(feature = "tls-core")]
        let tls_available = connector.tls_config.is_some() && connector.proxy_dialer.is_some();
        #[cfg(not(feature = "tls-core"))]
        let tls_available = false;
        let timeout = core::time::Duration::from_secs(5);
        for (destination, expected) in [
            ("http://cdn.example/config", "cdn.example:80"),
            ("http://cdn.example:8080/config", "cdn.example:8080"),
            ("http://[::1]/config", "[::1]:80"),
            ("https://cdn.example/config", "cdn.example:443"),
            ("https://cdn.example:8443/config", "cdn.example:8443"),
        ] {
            // Without TLS (including unavailable roots), HTTPS fails before
            // contacting the proxy. Do not start a server that cannot be used.
            if destination.starts_with("https") && !tls_available {
                assert!(
                    tokio::time::timeout(
                        timeout,
                        connector.build_conn_stream(destination.parse().unwrap(), true)
                    )
                    .await
                    .expect("unavailable TLS should fail promptly")
                    .is_err()
                );
                continue;
            }
            let listener = Arc::clone(&listener);
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(stream.read_u8().await.unwrap());
                }
                stream
                    .write_all(b"HTTP/1.1 502 Test Complete\r\n\r\n")
                    .await
                    .unwrap();
                String::from_utf8(request).unwrap()
            });
            assert!(
                tokio::time::timeout(
                    timeout,
                    connector.build_conn_stream(
                        destination.parse().unwrap(),
                        destination.starts_with("https")
                    ),
                )
                .await
                .expect("proxy exchange should complete")
                .is_err()
            );
            let request = tokio::time::timeout(timeout, server)
                .await
                .expect("proxy should receive a CONNECT request")
                .unwrap();
            assert!(
                request.starts_with(&format!("CONNECT {expected} HTTP/1.1\r\n")),
                "{request}"
            );
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("proxy-authorization: basic dxnlcjpwyxnzd29yza==\r\n")
            );
        }
    }

    #[cfg_attr(miri, ignore = "native proxy machinery; no crate unsafe in path")]
    #[tokio::test]
    async fn no_proxy_connects_directly() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let Connector::Proxy(mut connector) = Connector::with_proxy(
            Matcher::builder()
                .all("http://127.0.0.1:1")
                .no("127.0.0.1")
                .build(),
        ) else {
            panic!("with_proxy should construct a proxy connector");
        };
        let uri = format!("http://{}/config", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        assert!(connector.build_conn_stream(uri, false).await.is_ok());
    }

    #[cfg_attr(miri, ignore = "native proxy machinery; no crate unsafe in path")]
    #[tokio::test]
    async fn undialable_proxy_fails_instead_of_connecting_directly() {
        let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let Connector::Proxy(mut connector) =
            Connector::with_proxy(Matcher::builder().all("https://127.0.0.1:1").build())
        else {
            panic!("with_proxy should construct a proxy connector");
        };
        #[cfg(feature = "tls-core")]
        {
            connector.tls_config = None;
            connector.proxy_dialer = None;
        }
        let uri = format!("http://{}/config", origin.local_addr().unwrap())
            .parse()
            .unwrap();
        let error = match connector.build_conn_stream(uri, false).await {
            Ok(_) => panic!("an https proxy without TLS must not connect directly"),
            Err(error) => error,
        };
        assert_eq!(
            error.downcast_ref::<super::super::errors::Error>(),
            Some(&super::super::errors::Error::CannotEstablishTlsConnection)
        );
    }
}
