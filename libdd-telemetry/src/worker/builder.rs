// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! [`TelemetryWorkerBuilder`]: configuration entry point of the telemetry worker.

pub(in crate::worker) mod options;

use super::{
    InnerTelemetryShutdown, LifecycleAction, TelemetryWorker, TelemetryWorkerData,
    TelemetryWorkerHandle, metric_ring::MetricRing, scheduler, store,
};
use crate::{
    data::{self, Application, Host},
    metrics::{MetricBuckets, MetricContexts},
};
use options::{AgentSettings, WorkerOptions, detect_agent_uds_socket};

use libdd_capabilities::{HttpClientCapability, MaybeSend, SleepCapability};
use libdd_common::mutable_metadata::{MutableMetadata, MutableMetadataHandle};
use std::collections::HashSet;
use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;
use tokio::sync::mpsc;
#[cfg(not(target_arch = "wasm32"))]
use tokio::{runtime, task::JoinHandle};
use tokio_util::sync::CancellationToken;

#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Condvar, Mutex};

/// How many dependencies/integrations/configs we keep in memory at most
pub const MAX_ITEMS: usize = 5000;

/// Subdomain of the telemetry intake, used for direct submission.
pub const PROD_INTAKE_SUBDOMAIN: &str = "instrumentation-telemetry-intake";

/// Default interval between heartbeats.
pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);
/// Default interval between extended heartbeats (24 hours).
pub const DEFAULT_EXTENDED_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60 * 60 * 24);
/// Default maximum number of endpoints serialized into one payload.
pub const DEFAULT_ENDPOINTS_MESSAGE_LIMIT: u32 = 300;

/// Partial endpoint configuration applied through
/// [`TelemetryWorkerBuilder::set_endpoint`].
///
/// A `None` (or, for `timeout_ms`, `0`) field leaves the corresponding endpoint
/// value untouched, so the struct doubles as a patch. `use_system_resolver` is
/// always applied.
#[derive(Debug, Default)]
pub struct TelemetryEndpoint {
    pub url: Option<String>,
    pub api_key: Option<String>,
    pub timeout_ms: u64,
    /// Sets X-Datadog-Test-Session-Token header on any request
    pub test_token: Option<String>,
    /// Use the system DNS resolver when building the HTTP client. If false, the default
    /// in-process resolver is used.
    pub use_system_resolver: bool,
}

#[derive(Debug, Default, Clone, Copy)]
pub enum TelemetryWorkerFlavor {
    /// Send all telemetry messages including lifecycle events like app-started, heartbeats,
    /// dependencies and configurations
    #[default]
    Full,
    /// Only send telemetry data not tied to the lifecycle of the app like logs and metrics
    MetricsLogs,
}

/// Single entry point to configure and start a [`TelemetryWorker`].
///
/// Every option is set through a `set_*` method; the worker is then started with
/// [`spawn`](Self::spawn), [`run`](Self::run) or [`build_worker`](Self::build_worker).
///
/// The endpoint can be given explicitly ([`set_endpoint`](Self::set_endpoint),
/// [`set_endpoint_uri`](Self::set_endpoint_uri)) or auto-detected from the agent settings
/// ([`set_default_agent_endpoint`](Self::set_default_agent_endpoint),
/// [`set_agent_host`](Self::set_agent_host), [`set_trace_agent_url`](Self::set_trace_agent_url),
/// ...). Agent settings are only used when no endpoint was set explicitly. This crate never reads
/// the process environment: callers pass the values they resolved themselves.
pub struct TelemetryWorkerBuilder {
    pub(super) host: Host,
    pub(super) application: Application,
    pub(super) runtime_id: Option<String>,
    /// When provided, overrides `runtime_id`.
    pub(super) mutable_metadata: Option<MutableMetadataHandle>,
    pub(super) dependencies: store::Store<data::Dependency, data::DependencyKey>,
    pub(super) integrations: store::Store<data::Integration>,
    pub(super) configurations: store::Store<data::Configuration>,
    pub(super) endpoints: store::Store<data::Endpoint>,
    pub(super) native_deps: bool,
    pub(super) rust_shared_lib_deps: bool,
    pub(super) config: WorkerOptions,
    /// Agent auto-detection inputs; `Some` once any of them was provided.
    pub(super) agent_settings: Option<AgentSettings>,
    pub(super) flavor: TelemetryWorkerFlavor,
    pub(super) install_signature: Option<data::InstallSignature>,
}

impl TelemetryWorkerBuilder {
    /// Creates a new telemetry worker builder and infer host information automatically
    pub fn new_fetch_host(
        service_name: String,
        language_name: String,
        language_version: String,
        tracer_version: String,
    ) -> Self {
        Self {
            host: crate::build_host(),
            ..Self::new(
                String::new(),
                service_name,
                language_name,
                language_version,
                tracer_version,
            )
        }
    }

    /// Creates a new telemetry worker builder with the given hostname
    pub fn new(
        hostname: String,
        service_name: String,
        language_name: String,
        language_version: String,
        tracer_version: String,
    ) -> Self {
        Self {
            host: Host {
                hostname,
                ..Default::default()
            },
            application: Application {
                service_name,
                language_name,
                language_version,
                tracer_version,
                ..Default::default()
            },
            runtime_id: None,
            mutable_metadata: None,
            dependencies: store::Store::new(MAX_ITEMS),
            integrations: store::Store::new(MAX_ITEMS),
            configurations: store::Store::new(MAX_ITEMS),
            endpoints: store::Store::new(10000),
            native_deps: true,
            rust_shared_lib_deps: false,
            config: WorkerOptions::default(),
            agent_settings: None,
            flavor: TelemetryWorkerFlavor::default(),
            install_signature: None,
        }
    }

    // ---- Application / host / runtime ----

    /// Sets (or clears) the application's service version.
    pub fn set_service_version(&mut self, value: Option<String>) -> &mut Self {
        self.application.service_version = value;
        self
    }

    /// Sets (or clears) the application's environment.
    pub fn set_env(&mut self, value: Option<String>) -> &mut Self {
        self.application.env = value;
        self
    }

    /// Sets (or clears) the name of the language runtime.
    pub fn set_runtime_name(&mut self, value: Option<String>) -> &mut Self {
        self.application.runtime_name = value;
        self
    }

    /// Sets (or clears) the version of the language runtime.
    pub fn set_runtime_version(&mut self, value: Option<String>) -> &mut Self {
        self.application.runtime_version = value;
        self
    }

    /// Sets (or clears) the patches applied to the language runtime.
    pub fn set_runtime_patches(&mut self, value: Option<String>) -> &mut Self {
        self.application.runtime_patches = value;
        self
    }

    /// Sets (or clears) the process tags.
    pub fn set_process_tags(&mut self, value: Option<String>) -> &mut Self {
        self.application.process_tags = value;
        self
    }

    /// Sets (or clears) the container id of the host.
    pub fn set_container_id(&mut self, value: Option<String>) -> &mut Self {
        self.host.container_id = value;
        self
    }

    /// Sets (or clears) the operating system of the host.
    pub fn set_os(&mut self, value: Option<String>) -> &mut Self {
        self.host.os = value;
        self
    }

    /// Sets (or clears) the kernel name of the host.
    pub fn set_kernel_name(&mut self, value: Option<String>) -> &mut Self {
        self.host.kernel_name = value;
        self
    }

    /// Sets (or clears) the kernel release of the host.
    pub fn set_kernel_release(&mut self, value: Option<String>) -> &mut Self {
        self.host.kernel_release = value;
        self
    }

    /// Sets (or clears) the kernel version of the host.
    pub fn set_kernel_version(&mut self, value: Option<String>) -> &mut Self {
        self.host.kernel_version = value;
        self
    }

    /// Sets (or clears) the runtime id. A random one is generated when unset.
    pub fn set_runtime_id(&mut self, value: Option<String>) -> &mut Self {
        self.runtime_id = value;
        self
    }

    /// Sets (or clears) a shared, mutable metadata handle. When provided, it overrides the
    /// runtime id.
    pub fn set_mutable_metadata(&mut self, value: Option<MutableMetadataHandle>) -> &mut Self {
        self.mutable_metadata = value;
        self
    }

    /// Sets (or clears) the install signature.
    pub fn set_install_signature(&mut self, value: Option<data::InstallSignature>) -> &mut Self {
        self.install_signature = value;
        self
    }

    /// Selects which kind of telemetry the worker sends.
    pub fn set_flavor(&mut self, flavor: TelemetryWorkerFlavor) -> &mut Self {
        self.flavor = flavor;
        self
    }

    /// Whether to report native dependencies.
    pub fn set_native_deps(&mut self, enabled: bool) -> &mut Self {
        self.native_deps = enabled;
        self
    }

    /// Whether to report the Rust shared library dependencies.
    pub fn set_rust_shared_lib_deps(&mut self, enabled: bool) -> &mut Self {
        self.rust_shared_lib_deps = enabled;
        self
    }

    // ---- Initial data ----

    /// Adds a dependency to report with the first payloads.
    pub fn add_dependency(&mut self, dependency: data::Dependency) -> &mut Self {
        self.dependencies.insert(dependency);
        self
    }

    /// Adds an integration to report with the first payloads.
    pub fn add_integration(&mut self, integration: data::Integration) -> &mut Self {
        self.integrations.insert(integration);
        self
    }

    /// Adds a configuration to report with the first payloads.
    pub fn add_configuration(&mut self, configuration: data::Configuration) -> &mut Self {
        self.configurations.insert(configuration);
        self
    }

    /// Adds an endpoint to report with the first payloads.
    pub fn add_endpoint(&mut self, endpoint: data::Endpoint) -> &mut Self {
        self.endpoints.insert(endpoint);
        self
    }

    // ---- Worker behavior ----

    /// Sets the interval between heartbeats.
    pub fn set_heartbeat_interval(&mut self, interval: Duration) -> &mut Self {
        self.config.set_heartbeat_interval(interval);
        self
    }

    /// Sets the interval between extended heartbeats.
    pub fn set_extended_heartbeat_interval(&mut self, interval: Duration) -> &mut Self {
        self.config.set_extended_heartbeat_interval(interval);
        self
    }

    /// Sets the maximum number of endpoints serialized into one payload.
    pub fn set_endpoints_message_limit(&mut self, limit: u32) -> &mut Self {
        self.config.set_endpoints_message_limit(limit);
        self
    }

    /// Enables or disables the telemetry debug logging.
    pub fn set_debug_logging_enabled(&mut self, enabled: bool) -> &mut Self {
        self.config.set_debug_logging_enabled(enabled);
        self
    }

    /// Enables or disables the telemetry debug header on requests.
    pub fn set_debug_enabled(&mut self, enabled: bool) -> &mut Self {
        self.config.debug_enabled = enabled;
        self
    }

    /// Prevents `LifecycleAction::Stop` from terminating the worker (except if the handle is
    /// dropped).
    pub fn set_restartable(&mut self, restartable: bool) -> &mut Self {
        self.config.restartable = restartable;
        self
    }

    /// Whether to emit the `app-started`/`app-closing` lifecycle payloads.
    pub fn set_emit_app_lifecycle(&mut self, enabled: bool) -> &mut Self {
        self.config.emit_app_lifecycle = enabled;
        self
    }

    /// Sets (or clears) the session id.
    pub fn set_session_id(&mut self, value: Option<String>) -> &mut Self {
        self.config.session_id = value;
        self
    }

    /// Sets (or clears) the parent session id.
    pub fn set_parent_session_id(&mut self, value: Option<String>) -> &mut Self {
        self.config.parent_session_id = value;
        self
    }

    /// Sets (or clears) the root session id.
    pub fn set_root_session_id(&mut self, value: Option<String>) -> &mut Self {
        self.config.root_session_id = value;
        self
    }

    // ---- Endpoint ----

    /// Enables or disables direct submission to the intake. The endpoint path is rewritten
    /// accordingly, and endpoints set afterwards also take the setting into account.
    pub fn set_direct_submission_enabled(&mut self, enabled: bool) -> anyhow::Result<&mut Self> {
        self.config.set_direct_submission_enabled(enabled)?;
        Ok(self)
    }

    /// Applies a [`TelemetryEndpoint`] patch to the endpoint, then rewrites the path to the
    /// telemetry path appropriate for the resulting scheme and API key. This accepts original,
    /// human-facing URL strings; callers that already hold a parsed [`http::Uri`] must use
    /// [`set_endpoint_uri`](Self::set_endpoint_uri) to avoid re-parsing encoded `file`, `unix`,
    /// or `windows` URIs.
    pub fn set_endpoint(&mut self, endpoint: TelemetryEndpoint) -> anyhow::Result<&mut Self> {
        self.config.set_endpoint(endpoint)?;
        Ok(self)
    }

    /// Sets the endpoint URL from an already-parsed [`http::Uri`]. Other endpoint properties
    /// remain unchanged.
    pub fn set_endpoint_uri(&mut self, uri: http::Uri) -> anyhow::Result<&mut Self> {
        self.config.set_endpoint_uri(uri)?;
        Ok(self)
    }

    /// Sets (or, with `None`, clears) the `X-Datadog-Test-Session-Token` header sent with
    /// requests. Has no effect while no endpoint is set.
    pub fn set_endpoint_test_token<T: Into<std::borrow::Cow<'static, str>>>(
        &mut self,
        test_token: Option<T>,
    ) -> &mut Self {
        self.config.set_endpoint_test_token(test_token);
        self
    }

    /// The endpoint set so far, if any. Agent auto-detection is only resolved when the worker
    /// is built (except for [`set_default_agent_endpoint`](Self::set_default_agent_endpoint)).
    pub fn endpoint(&self) -> Option<&libdd_common::Endpoint> {
        self.config.endpoint()
    }

    // ---- Agent auto-detection ----

    fn agent_settings_mut(&mut self) -> &mut AgentSettings {
        self.agent_settings
            .get_or_insert_with(AgentSettings::default)
    }

    /// Targets the default local agent: the APM Unix socket if it exists, otherwise
    /// `http://localhost:8126`. The endpoint is resolved immediately, replacing any previous
    /// one, so it can be refined with [`set_endpoint`](Self::set_endpoint) afterwards.
    ///
    /// This never reads environment variables; its only side effect is one filesystem probe for
    /// the agent socket.
    pub fn set_default_agent_endpoint(&mut self) -> &mut Self {
        let settings = AgentSettings {
            agent_uds_socket_found: detect_agent_uds_socket(),
            ..Default::default()
        };
        self.config.resolve_agent_endpoint(&settings);
        self
    }

    /// Agent host used to build the agent URL (`DD_AGENT_HOST`).
    pub fn set_agent_host(&mut self, value: Option<String>) -> &mut Self {
        self.agent_settings_mut().agent_host = value;
        self
    }

    /// Agent port used to build the agent URL (`DD_TRACE_AGENT_PORT`).
    pub fn set_trace_agent_port(&mut self, value: Option<u16>) -> &mut Self {
        self.agent_settings_mut().trace_agent_port = value;
        self
    }

    /// Full agent URL (`DD_TRACE_AGENT_URL`); takes precedence over host and port.
    pub fn set_trace_agent_url(&mut self, value: Option<String>) -> &mut Self {
        self.agent_settings_mut().trace_agent_url = value;
        self
    }

    /// Windows named pipe of the agent (`DD_TRACE_PIPE_NAME`).
    pub fn set_trace_pipe_name(&mut self, value: Option<String>) -> &mut Self {
        self.agent_settings_mut().trace_pipe_name = value;
        self
    }

    /// API key, used when direct submission is enabled (`DD_API_KEY`).
    pub fn set_api_key(&mut self, value: Option<String>) -> &mut Self {
        self.agent_settings_mut().api_key = value;
        self
    }

    /// Datadog site used to build the intake URL when direct submission is enabled (`DD_SITE`).
    pub fn set_site(&mut self, value: Option<String>) -> &mut Self {
        self.agent_settings_mut().site = value;
        self
    }

    /// Intake URL override, used when direct submission is enabled (`DD_APM_TELEMETRY_DD_URL`).
    pub fn set_telemetry_dd_url(&mut self, value: Option<String>) -> &mut Self {
        self.agent_settings_mut().telemetry_dd_url = value;
        self
    }

    /// Whether the agent's default Unix socket exists. See
    /// [`detect_agent_uds_socket`](Self::detect_agent_uds_socket).
    pub fn set_agent_uds_socket_found(&mut self, found: bool) -> &mut Self {
        self.agent_settings_mut().agent_uds_socket_found = found;
        self
    }

    /// Checks on the filesystem whether the agent's default Unix socket exists.
    /// Always `false` on non-Unix platforms.
    pub fn detect_agent_uds_socket() -> bool {
        detect_agent_uds_socket()
    }

    /// Resolves the endpoint from the agent settings, unless one was already set.
    fn resolve_endpoint(&mut self) {
        if self.config.endpoint.is_none()
            && let Some(settings) = &self.agent_settings
        {
            self.config.resolve_agent_endpoint(settings);
        }
    }

    // ---- Getters ----

    /// The configured heartbeat interval.
    pub fn heartbeat_interval(&self) -> Duration {
        self.config.telemetry_heartbeat_interval
    }

    /// The configured extended heartbeat interval.
    pub fn extended_heartbeat_interval(&self) -> Duration {
        self.config.telemetry_extended_heartbeat_interval
    }

    /// The configured maximum number of endpoints serialized into one payload.
    pub fn endpoints_message_limit(&self) -> u32 {
        self.config.endpoints_message_limit
    }

    /// The configured runtime id, if any.
    pub fn runtime_id(&self) -> Option<&str> {
        self.runtime_id.as_deref()
    }

    /// The configured session id, if any.
    pub fn session_id(&self) -> Option<&str> {
        self.config.session_id.as_deref()
    }

    /// The configured parent session id, if any.
    pub fn parent_session_id(&self) -> Option<&str> {
        self.config.parent_session_id.as_deref()
    }

    /// The configured root session id, if any.
    pub fn root_session_id(&self) -> Option<&str> {
        self.config.root_session_id.as_deref()
    }

    /// The application metadata.
    pub fn application(&self) -> &Application {
        &self.application
    }

    /// The host metadata.
    pub fn host(&self) -> &Host {
        &self.host
    }

    /// Build the corresponding worker and its handle.
    pub fn build_worker<C: HttpClientCapability + SleepCapability + MaybeSend + Sync + 'static>(
        mut self,
        #[cfg(not(target_arch = "wasm32"))] tokio_runtime: Option<runtime::Handle>,
    ) -> (TelemetryWorkerHandle<C>, TelemetryWorker<C>) {
        let (tx, mailbox) = mpsc::channel(5000);
        #[cfg(not(target_arch = "wasm32"))]
        let shutdown = Arc::new(InnerTelemetryShutdown {
            is_shutdown: Mutex::new(false),
            condvar: Condvar::new(),
        });
        let contexts = MetricContexts::default();
        let metric_ring = Arc::new(MetricRing::new());
        let token = CancellationToken::new();
        self.resolve_endpoint();
        let config = self.config;
        let telemetry_heartbeat_interval = config.telemetry_heartbeat_interval;
        let telemetry_extended_heartbeat_interval = config.telemetry_extended_heartbeat_interval;
        let capabilities = C::new_periodic();

        let metrics_flush_interval =
            telemetry_heartbeat_interval.min(MetricBuckets::METRICS_FLUSH_INTERVAL);

        let mutable_metadata = self.mutable_metadata.unwrap_or_else(|| {
            let mut metadata = MutableMetadata::default();
            metadata.runtime_id = self
                .runtime_id
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            metadata.into()
        });
        let worker = TelemetryWorker {
            flavor: self.flavor,
            data: TelemetryWorkerData {
                started: false,
                dependencies: self.dependencies,
                integrations: self.integrations,
                configurations: self.configurations,
                endpoints: self.endpoints,
                endpoints_is_first: true,
                products: data::Products::default(),
                products_pending: HashSet::new(),
                logs: store::QueueHashMap::default(),
                metric_contexts: contexts.clone(),
                metric_buckets: MetricBuckets::default(),
                host: self.host,
                app: self.application,
                install_signature: self.install_signature,
            },
            config,
            mailbox,
            seq_id: AtomicU64::new(1),
            mutable_metadata,
            capabilities,
            metrics_flush_interval,
            deadlines: scheduler::Scheduler::new(vec![
                (metrics_flush_interval, LifecycleAction::FlushMetricAggr),
                (telemetry_heartbeat_interval, LifecycleAction::FlushData),
                (
                    telemetry_extended_heartbeat_interval,
                    LifecycleAction::ExtendedHeartbeat,
                ),
            ]),
            cancellation_token: token.clone(),
            next_action: None,
            stopped: false,
            metric_ring: metric_ring.clone(),
        };

        (
            TelemetryWorkerHandle {
                sender: tx,
                #[cfg(not(target_arch = "wasm32"))]
                shutdown,
                cancellation_token: token,
                #[cfg(not(target_arch = "wasm32"))]
                runtime: tokio_runtime,
                contexts,
                metric_ring,
                _phantom: PhantomData,
            },
            worker,
        )
    }

    /// Spawns a telemetry worker task in the current tokio runtime.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn spawn<C: HttpClientCapability + SleepCapability + MaybeSend + Sync + 'static>(
        self,
    ) -> (TelemetryWorkerHandle<C>, JoinHandle<()>) {
        let tokio_runtime = tokio::runtime::Handle::current();

        let (worker_handle, worker) = self.build_worker::<C>(Some(tokio_runtime.clone()));

        let join_handle = tokio_runtime.spawn(async move { worker.run_loop().await });

        (worker_handle, join_handle)
    }

    /// Spawns a telemetry worker in a new thread and returns a handle to interact with it.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn run<C: HttpClientCapability + SleepCapability + MaybeSend + Sync + 'static>(
        self,
    ) -> anyhow::Result<TelemetryWorkerHandle<C>> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (handle, worker) = self.build_worker::<C>(Some(runtime.handle().clone()));
        let notify_shutdown = handle.shutdown.clone();
        std::thread::spawn(move || {
            runtime.block_on(worker.run_loop());
            runtime.shutdown_background();
            notify_shutdown.shutdown_finished();
        });

        Ok(handle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_builder() -> TelemetryWorkerBuilder {
        TelemetryWorkerBuilder::new(
            "h".into(),
            "svc".into(),
            "lang".into(),
            "1".into(),
            "tv".into(),
        )
    }

    #[test]
    fn builder_resolves_agent_settings_lazily() {
        let mut b = test_builder();
        b.set_agent_host(Some("example.org".into()))
            .set_trace_agent_port(Some(1));
        assert!(b.endpoint().is_none());
        b.resolve_endpoint();
        assert_eq!(
            b.endpoint().unwrap().url.to_string(),
            "http://example.org:1/telemetry/proxy/api/v2/apmtelemetry"
        );
    }

    #[test]
    fn builder_explicit_endpoint_wins_over_agent_settings() {
        let mut b = test_builder();
        b.set_agent_host(Some("example.org".into()));
        b.set_endpoint(TelemetryEndpoint {
            url: Some("http://127.0.0.1:2".to_owned()),
            ..Default::default()
        })
        .unwrap();
        b.resolve_endpoint();
        assert_eq!(
            b.endpoint().unwrap().url.to_string(),
            "http://127.0.0.1:2/telemetry/proxy/api/v2/apmtelemetry"
        );
    }

    #[test]
    fn builder_direct_submission_uses_intake() {
        let mut b = test_builder();
        b.set_direct_submission_enabled(true)
            .unwrap()
            .set_api_key(Some("key".into()))
            .set_site(Some("datad0g.com".into()));
        b.resolve_endpoint();
        let endpoint = b.endpoint().unwrap();
        assert_eq!(
            endpoint.url.to_string(),
            "https://instrumentation-telemetry-intake.datad0g.com/api/v2/apmtelemetry"
        );
        assert!(endpoint.api_key.is_some());
    }

    #[test]
    fn builder_default_agent_sets_endpoint() {
        let mut b = test_builder();
        b.set_default_agent_endpoint();
        assert!(b.endpoint().is_some());
    }

    #[test]
    fn builder_setters_and_defaults() {
        let mut b = test_builder();
        assert_eq!(b.heartbeat_interval(), DEFAULT_HEARTBEAT_INTERVAL);
        assert_eq!(
            b.extended_heartbeat_interval(),
            DEFAULT_EXTENDED_HEARTBEAT_INTERVAL
        );
        b.set_heartbeat_interval(Duration::from_secs(1))
            .set_extended_heartbeat_interval(Duration::from_secs(2))
            .set_endpoints_message_limit(3)
            .set_session_id(Some("s".into()));
        assert_eq!(b.heartbeat_interval(), Duration::from_secs(1));
        assert_eq!(b.extended_heartbeat_interval(), Duration::from_secs(2));
        assert_eq!(b.config.endpoints_message_limit, 3);
        assert_eq!(b.session_id(), Some("s"));
    }
}
