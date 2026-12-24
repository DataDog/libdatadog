// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#[cfg(feature = "http-client")]
use futures::future::BoxFuture;
#[cfg(feature = "http-client")]
use futures::{FutureExt, future};
#[cfg(feature = "http-client")]
use hyper_util::client::legacy::connect;

#[cfg(feature = "http-client")]
use core::future::Future;
#[cfg(feature = "http-client")]
use core::pin::Pin;
#[cfg(feature = "http-client")]
use core::task::{Context, Poll};

#[cfg(any(feature = "http-client", feature = "tls-distrust"))]
use once_cell::race::OnceBox;

#[cfg(unix)]
pub mod uds;

pub mod named_pipe;

pub mod errors;

#[cfg(feature = "http-client")]
mod conn_stream;
#[cfg(feature = "http-client")]
use conn_stream::{ConnStream, ConnStreamError};

#[cfg(any(
    all(feature = "tls-core", not(feature = "use_webpki_roots")),
    feature = "tls-distrust"
))]
mod certificate_distrust;

#[cfg(feature = "tls-distrust")]
pub use certificate_distrust::platform_verifier_with_distrust;

#[cfg(feature = "hyper-proxy")]
mod proxy;

#[cfg(feature = "hyper-proxy")]
pub use hyper_util::client::proxy::matcher::Matcher;

#[cfg(feature = "hyper-proxy")]
pub use proxy::proxy_url_routable;

// Skipped under Miri: the certificate distrust tests exercise ring-backed
// signature verification, whose FFI cannot execute there.
#[cfg(all(test, feature = "https", not(feature = "use_webpki_roots"), not(miri)))]
mod certificate_distrust_tests;

#[cfg(all(test, feature = "http-client"))]
mod vectored_write_tests;

#[cfg(feature = "http-client")]
#[derive(Clone)]
// `proxy::HttpProxyConnector` is crate internal, and the field anyway not pub.
#[allow(private_interfaces)]
pub enum Connector {
    Http(connect::HttpConnector),
    #[cfg(feature = "tls-core")]
    Https(hyper_rustls::HttpsConnector<connect::HttpConnector>),
    #[cfg(feature = "hyper-proxy")]
    Proxy(Box<proxy::HttpProxyConnector>),
}

/// The cell type of this crate's lazily built statics: `DEFAULT_CONNECTOR`, the TLS configuration
/// of the reqwest client builder, and the distrusted keys of the certificate verifier. It must
/// never make a caller wait for another thread.
///
/// On Linux, building the connector loads the root certificates, which is slow enough for a
/// `fork()` to land in the middle of it. A `LazyLock` or `OnceLock` would then be inherited marked
/// as being initialized by a thread that does not exist in the child, and the child would block
/// forever on first use. `OnceBox` publishes the finished value with a compare-exchange instead:
/// the child finds it empty and builds its own. Threads racing on the first use may each build a
/// value; one is kept. If building panics, the cell stays empty and the next use retries, where a
/// `LazyLock` would stay poisoned.
///
/// This only keeps a fork from leaving the cell stuck. A value published before the fork is
/// inherited as is: a lock in its internal state, such as the connector's rustls session cache,
/// that a parent thread holds at the fork can still block the child's first HTTPS handshake.
#[cfg(any(feature = "http-client", feature = "tls-distrust"))]
type NonBlockingCell<T> = OnceBox<T>;

#[cfg(feature = "http-client")]
static DEFAULT_CONNECTOR: NonBlockingCell<Connector> = NonBlockingCell::new();

#[cfg(feature = "http-client")]
impl Default for Connector {
    fn default() -> Self {
        DEFAULT_CONNECTOR
            .get_or_init(|| Box::new(Connector::new()))
            .clone()
    }
}

#[cfg(feature = "http-client")]
impl Connector {
    /// Make sure this function is not called frequently. Fetching the root certificates is an
    /// expensive operation. Access the globally cached connector via Connector::default(), which
    /// calls this once, or once per thread racing on its first use.
    fn new() -> Self {
        #[cfg(feature = "tls-core")]
        let tls_config = https::build_tls_config().ok();

        Self::direct(
            #[cfg(feature = "tls-core")]
            tls_config,
        )
    }

    /// A connector routing connections through the proxies selected by `matcher`.
    #[cfg(feature = "hyper-proxy")]
    pub fn with_proxy(matcher: Matcher) -> Self {
        #[cfg(feature = "tls-core")]
        let tls_config = https::build_tls_config().ok();

        let direct = Self::direct(
            #[cfg(feature = "tls-core")]
            tls_config.clone(),
        );

        Connector::Proxy(Box::new(proxy::HttpProxyConnector::new(
            direct,
            matcher,
            #[cfg(feature = "tls-core")]
            tls_config,
        )))
    }

    /// A direct connector using `tls_config`, or plain HTTP if no TLS configuration could be
    /// built.
    fn direct(#[cfg(feature = "tls-core")] tls_config: Option<rustls::ClientConfig>) -> Self {
        #[cfg(feature = "tls-core")]
        if let Some(tls_config) = tls_config {
            return Connector::Https(https::build_https_connector(tls_config));
        }

        Connector::Http(connect::HttpConnector::new())
    }

    fn build_conn_stream(
        &mut self,
        uri: hyper::Uri,
        require_tls: bool,
    ) -> BoxFuture<'static, Result<ConnStream, ConnStreamError>> {
        match self {
            Self::Http(c) => {
                if require_tls {
                    future::err::<ConnStream, ConnStreamError>(
                        errors::Error::CannotEstablishTlsConnection.into(),
                    )
                    .boxed()
                } else {
                    ConnStream::from_http_connector_with_uri(c, uri).boxed()
                }
            }
            #[cfg(feature = "tls-core")]
            Self::Https(c) => {
                ConnStream::from_https_connector_with_uri(c, uri, require_tls).boxed()
            }
            #[cfg(feature = "hyper-proxy")]
            Self::Proxy(p) => p.build_conn_stream(uri, require_tls),
        }
    }
}

/// Installs the process-wide rustls crypto provider that the connectors use, unless one is set.
///
/// rustls keeps that provider in a `OnceLock` of its own, which a `fork()` during the install would
/// leave blocked in the child. A host that starts threads which may build connectors, and that
/// may fork, can call this first, on the thread that forks: no later install can then race a fork.
///
/// Only the `https` feature (ring) installs a provider. In the other builds, it does nothing:
/// - With `fips`, the host must install its FIPS provider before any TLS use. A host that does so
///   before it starts those threads closes the same window. Otherwise rustls installs a provider
///   from its crate features on the first thread that builds a TLS configuration, and that install
///   can race a fork.
/// - With `tls-core` alone, the host must also install a provider: without one, building a TLS
///   configuration fails, and nothing is installed.
/// - Without `tls-core`, there is no TLS and so no provider.
pub fn install_crypto_provider() {
    #[cfg(feature = "tls-core")]
    https::ensure_crypto_provider_initialized();
}

#[cfg(feature = "tls-core")]
pub(crate) mod https {
    #[cfg(feature = "use_webpki_roots")]
    use hyper_rustls::ConfigBuilderExt;

    use rustls::ClientConfig;

    /// Ensures the rustls default CryptoProvider is installed (ring for non-FIPS).
    /// In FIPS mode, the caller must install the FIPS provider before any TLS use.
    #[cfg(feature = "https")]
    pub(super) fn ensure_crypto_provider_initialized() {
        // Not a `Once`: like `DEFAULT_CONNECTOR`, a fork during its initialization would leave
        // the child blocked on it. Installing is idempotent: if another thread installed a
        // provider first, `install_default` only reports that one is already set. rustls's own
        // `OnceLock` is still held while it stores the provider `Arc`, a much shorter window.
        // `libdd-http-client`'s `tls::ensure_crypto_provider_initialized` mirrors this.
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            let _ = rustls::crypto::ring::default_provider().install_default();
        }
    }

    /// In FIPS mode, the caller must install the FIPS-compliant crypto provider
    /// (e.g., aws-lc-rs FIPS) before any TLS connections are established.
    #[cfg(not(feature = "https"))]
    pub(super) fn ensure_crypto_provider_initialized() {}

    #[cfg(any(feature = "https", feature = "fips"))]
    fn require_crypto_provider() -> anyhow::Result<()> {
        Ok(())
    }

    #[cfg(not(any(feature = "https", feature = "fips")))]
    fn require_crypto_provider() -> anyhow::Result<()> {
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            anyhow::bail!("no rustls CryptoProvider installed");
        }
        Ok(())
    }

    #[cfg(test)]
    thread_local! {
        /// TLS configurations built by this thread, so tests can check how often the root
        /// certificates are loaded.
        pub(crate) static TLS_CONFIGS_BUILT: core::cell::Cell<usize> =
            const { core::cell::Cell::new(0) };
    }

    /// Builds the TLS configuration shared by every libdd-networking HTTPS client:
    /// the hyper connector, the hyper-proxy tunnel and dialer, and the reqwest
    /// client builder (see `EndpointExt::to_reqwest_client_builder`).
    #[cfg(feature = "use_webpki_roots")]
    pub(crate) fn build_tls_config() -> anyhow::Result<ClientConfig> {
        ensure_crypto_provider_initialized(); // One-time initialization of a crypto provider if needed
        #[cfg(test)]
        TLS_CONFIGS_BUILT.with(|built| built.set(built.get() + 1));
        require_crypto_provider()?;

        Ok(ClientConfig::builder()
            .with_webpki_roots()
            .with_no_client_auth())
    }

    #[cfg(not(feature = "use_webpki_roots"))]
    /// Builds the client TLS config using the system trust roots.
    /// `SSL_CERT_FILE` and `SSL_CERT_DIR` variable are only supported on linux, see
    /// `rustls_platform_verifier` doc for details.
    ///
    /// The platform verifier is wrapped with an application-level distrust check that
    /// rejects known-compromised public keys, until `rustls-webpki` can be updated to
    /// a version carrying the upstream fix (see `certificate_distrust`).
    pub(crate) fn build_tls_config() -> anyhow::Result<ClientConfig> {
        use alloc::sync::Arc;

        use super::certificate_distrust::DistrustServerCertVerifier;

        ensure_crypto_provider_initialized(); // One-time initialization of a crypto provider if needed
        #[cfg(test)]
        TLS_CONFIGS_BUILT.with(|built| built.set(built.get() + 1));
        require_crypto_provider()?;

        let builder = ClientConfig::builder();
        let verifier =
            DistrustServerCertVerifier::platform_with_distrust(builder.crypto_provider().clone())?;
        Ok(builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth())
    }

    pub(super) fn build_https_connector(
        tls_config: ClientConfig,
    ) -> hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector> {
        hyper_rustls::HttpsConnectorBuilder::new()
            .with_tls_config(tls_config)
            .https_or_http()
            .enable_http1()
            .build()
    }

    #[cfg(feature = "reqwest")]
    static REQWEST_TLS_CONFIG: super::NonBlockingCell<ClientConfig> = super::NonBlockingCell::new();

    /// The TLS configuration of a reqwest client builder, which [`build_tls_config`] builds once
    /// instead of loading the root certificates for every client. A failure is not cached: the
    /// next call tries again, for example once CA certificates are installed.
    #[cfg(feature = "reqwest")]
    pub(crate) fn cached_tls_config() -> anyhow::Result<ClientConfig> {
        cached_with_own_session_store(&REQWEST_TLS_CONFIG, build_tls_config)
    }

    /// A clone of the configuration in `cell`, built by `build` on first use, with a session store
    /// of its own. Clones share the verifier, which holds the root certificates, but not the
    /// session store: that is a mutex, which a `fork()` could leave held in the child, and every
    /// client had a store of its own before the configuration was cached.
    #[cfg(feature = "reqwest")]
    fn cached_with_own_session_store(
        cell: &super::NonBlockingCell<ClientConfig>,
        build: impl FnOnce() -> anyhow::Result<ClientConfig>,
    ) -> anyhow::Result<ClientConfig> {
        let mut config = cell.get_or_try_init(|| build().map(Box::new))?.clone();
        config.resumption = rustls::client::Resumption::default();
        Ok(config)
    }

    #[cfg(all(test, feature = "https"))]
    mod tests {
        /// Verify that a provider is installed, and that a later call keeps it. Deterministic in
        /// a process of its own (nextest); in a shared process another test may have installed it
        /// first, which can only make it pass.
        #[test]
        #[cfg_attr(miri, ignore)]
        fn test_installs_a_crypto_provider_and_keeps_it() {
            super::ensure_crypto_provider_initialized();
            let installed = rustls::crypto::CryptoProvider::get_default()
                .expect("a crypto provider is installed")
                .clone();
            super::ensure_crypto_provider_initialized();
            let current = rustls::crypto::CryptoProvider::get_default()
                .expect("a provider is still installed");
            assert!(alloc::sync::Arc::ptr_eq(&installed, current));
        }

        /// `install_crypto_provider` leaves a process-wide provider installed.
        #[test]
        #[cfg_attr(miri, ignore)]
        fn test_install_crypto_provider_installs_one() {
            super::super::install_crypto_provider();
            assert!(rustls::crypto::CryptoProvider::get_default().is_some());
        }

        /// Every client gets a session store of its own, not the one of the cached
        /// configuration, whose mutex a `fork()` could leave held in the child. A client resumes
        /// its own sessions, but not those of another client.
        #[test]
        #[cfg(feature = "reqwest")]
        #[cfg_attr(miri, ignore)]
        fn test_cached_tls_configs_get_a_session_store_of_their_own() {
            use alloc::sync::Arc;
            use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
            use rustls::{
                ClientConfig, ClientConnection, HandshakeKind, RootCertStore, ServerConfig,
                ServerConnection,
            };

            /// Runs a handshake in memory, including the session tickets sent after it.
            fn handshake(client: &Arc<ClientConfig>, server: &Arc<ServerConfig>) -> HandshakeKind {
                let name = ServerName::try_from("localhost").unwrap();
                let mut client = ClientConnection::new(client.clone(), name).unwrap();
                let mut server = ServerConnection::new(server.clone()).unwrap();
                for _ in 0..8 {
                    let mut bytes = Vec::new();
                    while client.wants_write() {
                        client.write_tls(&mut bytes).unwrap();
                    }
                    let mut unread = &bytes[..];
                    while !unread.is_empty() {
                        server.read_tls(&mut unread).unwrap();
                    }
                    server.process_new_packets().unwrap();
                    let mut bytes = Vec::new();
                    while server.wants_write() {
                        server.write_tls(&mut bytes).unwrap();
                    }
                    let mut unread = &bytes[..];
                    while !unread.is_empty() {
                        client.read_tls(&mut unread).unwrap();
                    }
                    client.process_new_packets().unwrap();
                }
                client.handshake_kind().expect("the handshake completed")
            }

            super::ensure_crypto_provider_initialized();
            let rcgen::CertifiedKey { cert, key_pair } =
                rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
            let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pair.serialize_der()));
            let server = Arc::new(
                ServerConfig::builder()
                    .with_no_client_auth()
                    .with_single_cert(vec![cert.der().clone()], key)
                    .unwrap(),
            );
            let mut roots = RootCertStore::empty();
            roots.add(cert.der().clone()).unwrap();

            let cell = super::super::NonBlockingCell::new();
            let build = || {
                Ok(ClientConfig::builder()
                    .with_root_certificates(roots)
                    .with_no_client_auth())
            };
            let first = Arc::new(super::cached_with_own_session_store(&cell, build).unwrap());
            let cached = || -> anyhow::Result<ClientConfig> { unreachable!("built once") };
            let second = Arc::new(super::cached_with_own_session_store(&cell, cached).unwrap());

            assert_eq!(handshake(&first, &server), HandshakeKind::Full);
            assert_eq!(handshake(&first, &server), HandshakeKind::Resumed);
            assert_eq!(
                handshake(&second, &server),
                HandshakeKind::Full,
                "resumed a session of another client"
            );
        }
    }
}

#[cfg(feature = "http-client")]
impl tower_service::Service<hyper::Uri> for Connector {
    type Response = ConnStream;
    type Error = ConnStreamError;

    // This lint gets lifted in this place in a newer version, see:
    // https://github.com/rust-lang/rust-clippy/pull/8030
    #[allow(clippy::type_complexity)]
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn call(&mut self, uri: hyper::Uri) -> Self::Future {
        match uri.scheme_str() {
            Some("unix") => conn_stream::ConnStream::from_uds_uri(uri).boxed(),
            Some("windows") => conn_stream::ConnStream::from_named_pipe_uri(uri).boxed(),
            Some("https") => self.build_conn_stream(uri, true),
            _ => self.build_conn_stream(uri, false),
        }
    }

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        match self {
            Connector::Http(c) => c.poll_ready(cx).map_err(|e| e.into()),
            #[cfg(feature = "tls-core")]
            Connector::Https(c) => c.poll_ready(cx),
            #[cfg(feature = "hyper-proxy")]
            Connector::Proxy(p) => p.poll_ready(cx),
        }
    }
}

#[cfg(all(test, feature = "http-client"))]
mod tests {
    use crate::http_common;
    #[cfg(any(feature = "use_webpki_roots", target_os = "linux"))]
    use {super::*, std::env};
    #[cfg(feature = "tls-core")]
    use {crate::http_common::Body, hyper::Request};

    #[test]
    #[cfg_attr(miri, ignore)]
    #[cfg(not(feature = "use_webpki_roots"))]
    /// Verify that the Connector type implements the correct bound Connect + Clone
    /// to be able to use the hyper::Client
    fn test_hyper_client_from_connector() {
        let _ = http_common::new_default_client();
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    #[cfg(feature = "use_webpki_roots")]
    fn test_hyper_client_from_connector_with_webpki_roots() {
        let _ = http_common::new_default_client();
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    #[cfg(not(feature = "use_webpki_roots"))]
    // Only Linux eagerly loads roots at connector construction; macOS/Windows verify lazily
    // during the TLS handshake, so SSL_CERT_FILE/SSL_CERT_DIR cannot be exercised there.
    #[cfg(target_os = "linux")]
    /// Verify that Connector falls back to Http when native root certificates
    /// are not available and webpki roots are not enabled.
    fn test_missing_root_certificates_only_allow_http_connections() {
        const ENV_SSL_CERT_FILE: &str = "SSL_CERT_FILE";
        const ENV_SSL_CERT_DIR: &str = "SSL_CERT_DIR";
        let old_value = env::var(ENV_SSL_CERT_FILE).unwrap_or_default();
        let old_dir_value = env::var(ENV_SSL_CERT_DIR).unwrap_or_default();

        unsafe { env::set_var(ENV_SSL_CERT_FILE, "this/folder/does/not/exist") };
        unsafe { env::set_var(ENV_SSL_CERT_DIR, "this/folder/does/not/exist") };
        let connector = Connector::direct(
            #[cfg(feature = "tls-core")]
            https::build_tls_config().ok(),
        );

        assert!(matches!(connector, Connector::Http(_)));

        unsafe { env::set_var(ENV_SSL_CERT_FILE, old_value) };
        unsafe { env::set_var(ENV_SSL_CERT_DIR, old_dir_value) };
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    #[cfg(feature = "tls-core")]
    /// Verify that building the connector loads the root certificates only once.
    fn test_new_builds_tls_config_once() {
        let built = || super::https::TLS_CONFIGS_BUILT.with(|built| built.get());
        let before = built();
        let _connector = super::Connector::new();
        assert_eq!(built() - before, 1);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    #[cfg(feature = "tls-core")]
    /// Verify that `Connector::default()` clones one cached connector instead of loading the root
    /// certificates again.
    fn test_default_reuses_the_cached_connector() {
        let built = || super::https::TLS_CONFIGS_BUILT.with(|built| built.get());
        let _first = super::Connector::default();
        let after_first = built();
        let _second = super::Connector::default();
        let _third = super::Connector::default();
        assert_eq!(built(), after_first);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    #[cfg(all(feature = "reqwest", feature = "https"))]
    /// Verify that the reqwest client builder reuses one TLS configuration instead of loading the
    /// root certificates for every client.
    fn test_reqwest_client_builder_reuses_the_tls_config() {
        use crate::endpoint::EndpointExt;

        let built = || super::https::TLS_CONFIGS_BUILT.with(|built| built.get());
        let endpoint = libdd_types::Endpoint::from_slice("https://localhost:8126");
        let _first = endpoint
            .to_reqwest_client_builder()
            .expect("an https client builder");
        let after_first = built();
        let _second = endpoint
            .to_reqwest_client_builder()
            .expect("an https client builder");
        assert_eq!(built(), after_first);
    }

    /// The child of a fork made while another thread initializes a `NonBlockingCell`, the cell
    /// type of the statics of this crate, must not wait for that thread, which does not exist in
    /// the child. With `OnceLock` or `LazyLock`, the child blocks forever.
    #[test]
    #[cfg(unix)]
    #[cfg_attr(miri, ignore)]
    fn test_a_child_forked_during_cell_initialization_does_not_block() {
        use core::sync::atomic::{AtomicBool, Ordering};
        use core::time::Duration;

        static CELL: super::NonBlockingCell<u32> = super::NonBlockingCell::new();
        static INITIALIZING: AtomicBool = AtomicBool::new(false);
        static RELEASE: AtomicBool = AtomicBool::new(false);

        let initializer = std::thread::spawn(|| {
            *CELL.get_or_init(|| {
                INITIALIZING.store(true, Ordering::SeqCst);
                while !RELEASE.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Box::new(1)
            })
        });
        while !INITIALIZING.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }

        // SAFETY: the child only allocates and uses the cell, then leaves with `_exit`; allocating
        // after forking a multithreaded process relies on libc's fork-aware allocator.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            // A panic must not unwind into the test harness inherited from the parent.
            let built_its_own = std::panic::catch_unwind(|| *CELL.get_or_init(|| Box::new(2)) == 2)
                .unwrap_or(false);
            // SAFETY: `_exit` is async-signal-safe and skips the parent's inherited exit handlers.
            unsafe { libc::_exit(if built_its_own { 0 } else { 1 }) };
        }

        // Wait up to 20 s, then kill the child so that a regression fails instead of hanging.
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let mut status = 0;
        let exited = loop {
            // SAFETY: plain syscall on our own child.
            let waited = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
            if waited == pid {
                break true;
            }
            assert_eq!(waited, 0, "waitpid failed");
            if std::time::Instant::now() >= deadline {
                // SAFETY: plain syscalls on our own child.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                    libc::waitpid(pid, &mut status, 0);
                }
                break false;
            }
            std::thread::sleep(Duration::from_millis(10));
        };

        RELEASE.store(true, Ordering::SeqCst);
        assert_eq!(initializer.join().unwrap(), 1);
        assert_eq!(*CELL.get_or_init(|| Box::new(3)), 1);
        assert!(
            exited,
            "the forked child blocked on the parent's initialization"
        );
        assert!(libc::WIFEXITED(status), "child status {status}");
        assert_eq!(
            libc::WEXITSTATUS(status),
            0,
            "child did not initialize its own value"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    #[cfg(all(feature = "tls-core", feature = "hyper-proxy"))]
    fn test_with_proxy_builds_tls_config_once() {
        use super::Matcher;

        let built = || super::https::TLS_CONFIGS_BUILT.with(|built| built.get());
        let before = built();
        let _connector = super::Connector::with_proxy(Matcher::builder().build());
        assert_eq!(built() - before, 1);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    #[cfg(feature = "use_webpki_roots")]
    #[cfg(feature = "tls-core")]
    /// Verify that Connector builds an Https connector using webpki certificates
    /// even when native root certificates are not available.
    fn test_missing_root_certificates_use_webpki_certificates() {
        const ENV_SSL_CERT_FILE: &str = "SSL_CERT_FILE";
        let old_value = env::var(ENV_SSL_CERT_FILE).unwrap_or_default();

        unsafe { env::set_var(ENV_SSL_CERT_FILE, "this/folder/does/not/exist") };
        let connector = Connector::direct(https::build_tls_config().ok());
        assert!(matches!(connector, Connector::Https(_)));

        unsafe { env::set_var(ENV_SSL_CERT_FILE, old_value) };
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    #[cfg(feature = "tls-core")]
    /// Verify that a HTTPS GET request succeeds using
    /// the default Connector (native platform TLS verifier or webpki roots).
    async fn test_https_request_succeeds() {
        let client = http_common::new_default_client();
        let request = Request::get("https://www.datadoghq.com")
            .body(Body::empty())
            .expect("failed to build request");
        let response = client
            .request(request)
            .await
            .expect("HTTPS request to datadoghq.com failed");
        let status = response.status();
        // Accept any successful (2xx) or redirect (3xx) response.
        assert!(
            status.is_success() || status.is_redirection(),
            "unexpected status code: {status}"
        );
    }
}
