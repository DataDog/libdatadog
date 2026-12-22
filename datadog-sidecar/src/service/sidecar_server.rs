// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::log::{MULTI_LOG_FILTER, MULTI_LOG_WRITER, TemporarilyRetainedMapStats};
use crate::service::{
    ApplicationConfig, ConnectionSessionHandle, ContextDD, EvpTransportConfigWithIdentity,
    FfeFlagEvaluationBatchV2, FfeTelemetryContext, FlagEvalEventContext, InstanceId,
    MAX_FIELD_LENGTH, SerializedTracerHeaderTags, SessionConfig, SidecarAction,
    SidecarFlushOptions, SidecarInterface,
    application::ActiveApplication,
    connection_session::ConnectionSession,
    dogstatsd_pool::DogStatsDPool,
    sidecar_interface::serve_sidecar_interface_connection,
    telemetry::{TelemetryCachedClient, TelemetryCachedClientSet},
    tracing::TraceFlusher,
};
use libdd_ipc::SeqpacketConn;
use libdd_ipc::platform::{AnonHandle, FileBackedHandle, MappedMem, MemoryHandle, ShmHandle};
#[cfg(unix)]
use libdd_ipc::rate_limiter::LocalLimiter;
use libdd_telemetry::metrics::MetricContext;
use libdd_telemetry::worker::{LifecycleAction, TelemetryActions, TelemetryWorkerStats};
use libdd_trace_normalization::normalizer_v1;
use libdd_trace_utils::msgpack_encoder;
use libdd_trace_utils::msgpack_encoder::v04::V1DowngradeOptions;
use libdd_trace_utils::send_with_retry::{RetryBackoffType, RetryStrategy};
use libdd_trace_utils::span::BytesData;
use libdd_trace_utils::trace_utils::SendData;
use libdd_trace_utils::tracer_payload::TraceChunks;
use libdd_trace_utils::tracer_payload::TraceEncoding;
use libdd_trace_utils::tracer_payload::decode_to_trace_chunks;
use libdd_types::Endpoint;
use libdd_types::MutexExt;
use manual_future::ManualFutureCompleter;
use std::borrow::Borrow;
use std::borrow::Cow;
use std::collections::HashMap;
#[cfg(unix)]
use std::os::unix::ffi::OsStringExt;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime};
use tracing::{debug, error, info, trace, warn};

#[cfg(unix)]
use crate::appsec::{AppSecConnection, AppSecManager};
#[cfg(unix)]
use crate::config::AppSecConfig;
use crate::service::agent_info::{AgentInfoGuard, AgentInfos};
use crate::service::data_streams_flusher::{
    DsmTableKey, DsmTables, flush_all_dsm_now, get_or_create_dsm_table,
};
use crate::service::debugger_diagnostics_bookkeeper::{
    DebuggerDiagnosticsBookkeeper, DebuggerDiagnosticsBookkeeperStats,
};
use crate::service::evp_proxy;
use crate::service::ffe_exposures_flusher;
use crate::service::ffe_flagevaluation_flusher;
use crate::service::ffe_metrics_flusher;
use crate::service::kafka_cluster_ids::KafkaClusterIds;
#[cfg(windows)]
use crate::service::remote_configs::RemoteConfigNotifyTarget;
use crate::service::remote_configs::RemoteConfigs;
use crate::service::stats_flusher::{
    ConcentratorKey, SpanConcentratorState, flush_all_stats_now, get_or_create_concentrator,
};
#[cfg(unix)]
use crate::service::telemetry::InProcessTelemetryClientFactory;
use crate::service::tracing::trace_flusher::{PayloadPermit, TraceFlusherStats};
use crate::tracer::ShmLimiters;
use futures::FutureExt;
use libdd_capabilities_impl::NativeCapabilities;
use libdd_data_pipeline::agent_info::schema::AgentInfoStruct;
use libdd_dogstatsd_client::DogStatsDActionOwned;
use libdd_ipc::ipc_server::OwnedServerConn;
use libdd_live_debugger::sender::DebuggerType;
use libdd_remote_config::fetch::MultiTargetStats;
use libdd_tinybytes as tinybytes;
use libdd_trace_utils::tracer_header_tags::{TracerGenericTags, TracerHeaderTags};
use libdd_types::tag::Tag;
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
pub struct SidecarStats {
    trace_flusher: TraceFlusherStats,
    active_connections: u32,
    active_telemetry_clients: u32,
    active_apps: u32,
    remote_config_clients: u32,
    remote_configs: MultiTargetStats,
    debugger_diagnostics_bookkeeping: DebuggerDiagnosticsBookkeeperStats,
    telemetry_metrics_contexts: u32,
    telemetry_worker: TelemetryWorkerStats,
    telemetry_worker_errors: u32,
    log_writer: TemporarilyRetainedMapStats,
    log_filter: TemporarilyRetainedMapStats,
}

/// The `SidecarServer` struct represents a server that handles sidecar operations.
///
/// It holds the state shared across connections: the `TraceFlusher` for sending trace data,
/// telemetry clients, remote config fetchers, and similar aggregators. Session and application
/// state lives on the individual connections.
#[derive(Clone)]
pub struct SidecarServer {
    /// An `Arc` wrapped `TraceFlusher` used for sending trace data.
    pub(crate) trace_flusher: Arc<TraceFlusher>,
    /// Counters of the live connections and their applications.
    connection_stats: Arc<ConnectionStats>,
    /// A `Mutex` guarded `HashMap` that stores the active telemetry clients.
    pub(crate) telemetry_clients: TelemetryCachedClientSet,
    /// A `Mutex` guarded optional `ManualFutureCompleter` for telemetry configuration.
    pub self_telemetry_config:
        Arc<Mutex<Option<ManualFutureCompleter<libdd_telemetry::config::Config>>>>,
    /// Weak references to per-connection payload counters, for telemetry aggregation.
    pub(crate) connection_counters: Arc<Mutex<Vec<Weak<AtomicU64>>>>,
    /// All tracked agent infos per endpoint
    pub agent_infos: AgentInfos,
    /// DogStatsD clients per endpoint
    dogstatsd: DogStatsDPool,
    /// All remote config handling
    remote_configs: RemoteConfigs,
    cdn_configs: super::ffe_config::CdnConfigs,
    cdn_enabled: bool,
    /// Only subprocess sidecars may retain client liveness writers across connections.
    allow_liveness_watch: bool,
    /// Diagnostics bookkeeper
    debugger_diagnostics_bookkeeper: Arc<DebuggerDiagnosticsBookkeeper>,
    /// Per-env&version SHM span concentrators (global across all sessions).
    pub(crate) span_concentrators: Arc<Mutex<HashMap<ConcentratorKey, Arc<SpanConcentratorState>>>>,
    /// Per-(env, version, service, primary tag) SHM DSM tables (global across all sessions).
    pub(crate) dsm_tables: DsmTables,
    /// Kafka cluster ids by bootstrap servers, published for all processes (global across all
    /// sessions).
    pub(crate) kafka_cluster_ids: KafkaClusterIds,
    /// Rate limit of the reports of descriptors dropped on receive, shared by all connections.
    #[cfg(unix)]
    dropped_descriptors_log: Arc<LocalLimiter>,
    /// HTTP client shared by FFE fire-and-forget forwarders for connection reuse.
    pub(crate) ffe_http_client: NativeCapabilities,
    /// Sidecar-owned exposure cache, shared across sessions/connections.
    pub(crate) ffe_exposure_deduplicator: ffe_exposures_flusher::ExposureDeduplicator,
    /// AppSec lifecycle and active backend, when supplied by the embedding application.
    #[cfg(unix)]
    appsec: Option<Arc<AppSecManager>>,
    /// Sidecar-owned EVP flagevaluation coalescer, shared across PHP request lifetimes.
    pub(crate) ffe_flagevaluation_coalescer: ffe_flagevaluation_flusher::FlagEvaluationCoalescer,
}

#[derive(Default)]
struct ConnectionStats {
    connections: AtomicU32,
    applications: AtomicU32,
    remote_config_clients: AtomicU32,
}

#[cfg(target_os = "linux")]
fn retain_liveness_writer(
    writer: libdd_ipc::platform::PlatformHandle<std::io::PipeWriter>,
) -> std::io::Result<tokio::task::JoinHandle<()>> {
    // The empty pipe is always writable. Wait only for EPOLLERR when its last reader closes.
    let writer = tokio::io::unix::AsyncFd::with_interest(writer, tokio::io::Interest::ERROR)?;
    Ok(tokio::spawn(async move {
        let _ = writer.ready(tokio::io::Interest::ERROR).await;
    }))
}

/// The application slot of a connection, keeping the server-wide counters up to date.
struct ApplicationSlot {
    app: Option<ActiveApplication>,
    stats: Arc<ConnectionStats>,
}

impl ApplicationSlot {
    fn counted(&self) -> (u32, u32) {
        (
            u32::from(self.app.is_some()),
            u32::from(self.app.as_ref().is_some_and(|a| a.has_remote_config())),
        )
    }

    fn modify<R>(&mut self, f: impl FnOnce(&mut Option<ActiveApplication>) -> R) -> R {
        let (apps_before, rc_before) = self.counted();
        let result = f(&mut self.app);
        let (apps_after, rc_after) = self.counted();
        self.stats
            .applications
            .fetch_add(apps_after, Ordering::Relaxed);
        self.stats
            .applications
            .fetch_sub(apps_before, Ordering::Relaxed);
        self.stats
            .remote_config_clients
            .fetch_add(rc_after, Ordering::Relaxed);
        self.stats
            .remote_config_clients
            .fetch_sub(rc_before, Ordering::Relaxed);
        result
    }
}

impl Drop for ApplicationSlot {
    fn drop(&mut self) {
        self.modify(|app| *app = None);
    }
}

/// Whether a receive error dropped the descriptors passed with a message: ENOBUFS, for MSG_CTRUNC,
/// or on macOS EMFILE, as `recvmsg_raw` reads XNU's EMSGSIZE for descriptors that do not fit.
#[cfg(unix)]
fn drops_passed_descriptors(e: &std::io::Error) -> bool {
    match e.raw_os_error() {
        Some(libc::ENOBUFS) => true,
        #[cfg(target_os = "macos")]
        Some(libc::EMFILE) => true,
        _ => false,
    }
}

/// Per-connection handler, owning all session and application state of its client.
struct ConnectionSidecarHandler {
    cdn_subscription: Option<super::ffe_config::CdnConnection>,
    cdn_notify_enabled: Arc<std::sync::atomic::AtomicBool>,
    cdn_remote_config_generation: u64,
    server: SidecarServer,
    /// Per-connection counter incremented on each received IPC message.
    submitted_payloads: Arc<AtomicU64>,
    /// Set by set_connection_config.
    session: ConnectionSessionHandle,
    /// The application of the request currently processed by the client.
    application: ApplicationSlot,
    /// All telemetry metric registrations received on this connection, keyed by metric name.
    /// Used to auto-register metrics in newly-created telemetry clients when a metric point
    /// for a previously registered metric arrives for a new (service, env) combination.
    metric_registrations: HashMap<String, MetricContext>,
    /// The connection this handler serves.
    connection: OwnedServerConn,
    /// The AppSec client of this connection.
    #[cfg(unix)]
    appsec: AppSecConnection,
}

impl ConnectionSidecarHandler {
    fn new(server: SidecarServer, connection: OwnedServerConn) -> Self {
        let submitted_payloads = Arc::new(AtomicU64::new(0));
        server
            .connection_counters
            .lock_or_panic()
            .push(Arc::downgrade(&submitted_payloads));
        server
            .connection_stats
            .connections
            .fetch_add(1, Ordering::Relaxed);
        let application = ApplicationSlot {
            app: None,
            stats: server.connection_stats.clone(),
        };
        let session = ConnectionSessionHandle::default();
        Self {
            cdn_subscription: None,
            cdn_notify_enabled: Arc::default(),
            cdn_remote_config_generation: 0,
            server,
            submitted_payloads,
            #[cfg(unix)]
            appsec: AppSecConnection::new(session.clone()),
            session,
            application,
            metric_registrations: Default::default(),
            connection,
        }
    }

    fn application_identity(&self) -> Option<(String, String)> {
        self.application
            .app
            .as_ref()
            .map(|app| (app.config.service_name.clone(), app.config.env_name.clone()))
    }

    /// Snapshot the current application's identity before the batch enters the shared coalescer.
    /// Any explicit batch context opts out; an absent application leaves the batch unattributed.
    fn attach_flagevaluation_application(&self, batch: &mut FfeFlagEvaluationBatchV2) {
        if batch.context != FfeTelemetryContext::default() {
            return;
        }
        let Some(app) = self.application.app.as_ref() else {
            return;
        };
        let config = &app.config;
        // Bound identity before copying it into the batch, each row, and aggregation keys.
        // Keep counts unattributed rather than copying or truncating oversized identities.
        if [&config.service_name, &config.env_name, &config.app_version]
            .into_iter()
            .any(|field| field.chars().nth(MAX_FIELD_LENGTH).is_some())
        {
            debug!(
                "ffe_flagevaluation: application identity exceeds {MAX_FIELD_LENGTH} characters, \
                 batch left unattributed"
            );
            return;
        }
        batch.context = FfeTelemetryContext {
            service: config.service_name.clone(),
            env: config.env_name.clone(),
            version: config.app_version.clone(),
        };
        if batch.context.service.is_empty() {
            return;
        }
        for event in &mut batch.flag_evaluations {
            let event = &mut event.event;
            // Degraded events must remain context-free, even with application attribution.
            if event.is_degraded {
                continue;
            }
            let context = event.context.get_or_insert(FlagEvalEventContext {
                evaluation: None,
                dd: None,
            });
            if context.dd.as_ref().is_none_or(|dd| dd.service.is_empty()) {
                context.dd = Some(ContextDD {
                    service: batch.context.service.clone(),
                });
            }
        }
    }

    /// Processes actions for the given (service, env), or the current application if `None`.
    fn process_actions(&self, target: Option<(String, String)>, actions: Vec<SidecarAction>) {
        let Some(session) = self.session.load() else {
            info!("Dropping actions sent on a connection without configuration");
            return;
        };
        let trace_config = &session.tracer_config;
        let instance_id = &session.instance_id;
        let evp_transport = session.get_evp_transport(evp_proxy::EVENT_PLATFORM_INTAKE_SUBDOMAIN);
        let explicit_evp_transport =
            session.get_explicit_evp_transport(evp_proxy::EVENT_PLATFORM_INTAKE_SUBDOMAIN);

        let ffe_http_client = self.server.ffe_http_client.clone();
        let actions: Vec<SidecarAction> = actions
            .into_iter()
            .filter_map(|a| match a {
                SidecarAction::FfeExposureBatch(batch) => {
                    if let Some(transport) = evp_transport.clone() {
                        let batch = batch.clone();
                        let client = ffe_http_client.clone();
                        let deduplicator = self.server.ffe_exposure_deduplicator.clone();
                        tokio::spawn(async move {
                            ffe_exposures_flusher::send_batch(
                                &client,
                                &transport,
                                &deduplicator,
                                batch,
                            )
                            .await;
                        });
                    } else {
                        debug!("ffe_exposures_flusher: no connection transport, dropping batch");
                    }
                    None
                }
                SidecarAction::FfeFlagEvaluationBatch(mut batch) => {
                    if target.is_none() {
                        self.attach_flagevaluation_application(&mut batch);
                    }
                    if let Some(transport) = explicit_evp_transport.clone() {
                        self.server.ffe_flagevaluation_coalescer.enqueue_with_transport(
                            ffe_http_client.clone(),
                            transport,
                            batch,
                        );
                    } else if let Some(base) = trace_config.endpoint.as_ref() {
                        if let Some(ep) = ffe_flagevaluation_flusher::flagevaluation_endpoint(base)
                        {
                            self.server.ffe_flagevaluation_coalescer.enqueue(
                                ffe_http_client.clone(),
                                ep,
                                batch,
                                ffe_flagevaluation_flusher::evp_origin_from_language(
                                    &trace_config.language,
                                ),
                                trace_config.tracer_version.as_str(),
                            );
                        } else {
                            debug!(
                                "ffe_flagevaluation_flusher: could not derive endpoint, dropping batch"
                            );
                        }
                    } else {
                        debug!(
                            "ffe_flagevaluation_flusher: no session endpoint, dropping batch"
                        );
                    }
                    None
                }
                SidecarAction::FfeEvaluationMetrics { context, metrics } => {
                    if let Some(ep) = session.otlp_metrics_endpoint.clone() {
                        let client = ffe_http_client.clone();
                        let context = context.clone();
                        let metrics = metrics.clone();
                        tokio::spawn(async move {
                            ffe_metrics_flusher::send_metrics(&client, &ep, context, metrics).await;
                        });
                    } else {
                        debug!("ffe_metrics_flusher: no configured endpoint, dropping batch");
                    }
                    None
                }
                action => Some(action),
            })
            .collect();

        if actions.is_empty() {
            return;
        }

        let Some((service, env)) = target.or_else(|| self.application_identity()) else {
            info!("No application found for instance {instance_id:?}");
            return;
        };
        let (service, env) = (service.as_str(), env.as_str());
        let runtime_metadata = session.runtime_metadata();

        {
            let process_tags = session.process_tags_with_svc_source();
            let session_config = &session.telemetry_config;

            // A client can retire between lookup and locking it. Retry while retaining the
            // guard used to check for Some, so Stop cannot slip between checking and enqueueing.
            let mut telemetry_mutex = self.server.telemetry_clients.get_or_create(
                service,
                env,
                instance_id,
                &runtime_metadata,
                || session_config.clone(),
                process_tags.clone(),
            );
            let mut telemetry_guard = telemetry_mutex.lock_or_panic();
            while telemetry_guard.is_none() {
                drop(telemetry_guard);
                telemetry_mutex = self.server.telemetry_clients.get_or_create(
                    service,
                    env,
                    instance_id,
                    &runtime_metadata,
                    || session_config.clone(),
                    process_tags.clone(),
                );
                telemetry_guard = telemetry_mutex.lock_or_panic();
            }
            let Some(telemetry) = telemetry_guard.as_mut() else {
                return;
            };

            // Auto-register any metrics known to this connection but not yet registered
            // in this telemetry client (e.g., the client was just created for a new service/env).
            for action in &actions {
                if let SidecarAction::AddTelemetryMetricPoint((name, _, _)) = action
                    && !telemetry.telemetry_metrics.contains_key(name)
                    && let Some(metric) = self.metric_registrations.get(name)
                {
                    telemetry.register_metric(metric.clone());
                }
            }

            let mut actions_to_process: Vec<SidecarAction> = vec![];
            let mut composer_paths_to_process = vec![];
            let mut buffered_info_changed = false;
            let mut remove_client = false;

            for action in actions {
                match action {
                    SidecarAction::Telemetry(TelemetryActions::AddIntegration(ref integration)) => {
                        if telemetry.shared.integrations.insert(integration.clone()) {
                            actions_to_process.push(action);
                            buffered_info_changed = true;
                        }
                    }
                    SidecarAction::PhpComposerTelemetryFile(path) => {
                        if telemetry.shared.composer_paths.insert(path.clone()) {
                            composer_paths_to_process.push(path);
                            buffered_info_changed = true;
                        }
                    }
                    SidecarAction::Telemetry(TelemetryActions::AddConfig(_)) => {
                        telemetry.shared.config_sent = true;
                        buffered_info_changed = true;
                        actions_to_process.push(action);
                    }
                    SidecarAction::Telemetry(TelemetryActions::AddEndpoint(_)) => {
                        telemetry.shared.last_endpoints_push = SystemTime::now();
                        buffered_info_changed = true;
                        actions_to_process.push(action);
                    }
                    SidecarAction::Telemetry(TelemetryActions::Lifecycle(
                        LifecycleAction::Stop,
                    )) => {
                        remove_client = true;
                        actions_to_process.push(action);
                    }
                    _ => {
                        actions_to_process.push(action);
                    }
                }
            }

            if buffered_info_changed {
                info!(
                    "Buffered telemetry info changed for instance {instance_id:?} and {service}/{env}"
                );
                telemetry.write_shm_file();
            }

            if !actions_to_process.is_empty() {
                // Queued sends only retain worker handles, so Stop can retire the cached
                // client without discarding earlier batches that have yet to run.
                let processed = telemetry.process_actions(actions_to_process);
                let worker = telemetry.worker.clone();
                let last_handle = telemetry.handle.take();
                telemetry.handle = Some(tokio::spawn(async move {
                    if let Some(last_handle) = last_handle {
                        last_handle.await.ok();
                    };
                    debug!("Sending Processed Actions :{processed:?}");
                    worker.send_msgs(processed).await.ok();
                }));
            }

            if !composer_paths_to_process.is_empty() {
                let worker = telemetry.worker.clone();
                let last_handle = telemetry.handle.take();
                telemetry.handle = Some(tokio::spawn(async move {
                    if let Some(last_handle) = last_handle {
                        last_handle.await.ok();
                    };
                    let composer_actions =
                        TelemetryCachedClient::process_composer_paths(composer_paths_to_process)
                            .await;
                    debug!("Sending Composer Paths :{composer_actions:?}");
                    worker.send_msgs(composer_actions).await.ok();
                }));
            }

            // Mark the client retired before unlocking it, so another batch cannot be
            // queued behind Stop while this client is still in the cache.
            let retired_client = if remove_client {
                telemetry_guard.take()
            } else {
                None
            };

            // Stats and flush lock the cache before individual clients. Release the client
            // guard before acquiring the cache to preserve that lock order.
            drop(telemetry_guard);

            if remove_client {
                self.server.telemetry_clients.remove_telemetry_client(
                    service,
                    env,
                    &telemetry_mutex,
                );
                drop(retired_client);
                info!("Removing telemetry client for instance {instance_id:?}");
            }
        }
    }

    fn update_session(&self, what: &str, f: impl FnOnce(&mut ConnectionSession)) {
        if !self.session.update(f) {
            debug!("Ignoring {what} for a connection without configuration");
        }
    }
}

impl Drop for ConnectionSidecarHandler {
    fn drop(&mut self) {
        // Let the appsec helper drop the client of this connection.
        #[cfg(unix)]
        if let Some(appsec) = self.server.appsec.as_ref() {
            appsec.disconnect(&mut self.appsec);
        }
        self.server
            .connection_stats
            .connections
            .fetch_sub(1, Ordering::Relaxed);
    }
}

impl Default for SidecarServer {
    fn default() -> Self {
        Self::new(crate::watchdog::DEFAULT_MAX_MEMORY_USAGE_BYTES)
    }
}

impl SidecarServer {
    /// A server whose received payloads hold at most a share of `max_memory`, the watchdog's
    /// limit.
    pub(crate) fn new(max_memory: usize) -> Self {
        Self {
            trace_flusher: Arc::new(TraceFlusher::new(max_memory)),
            connection_stats: Default::default(),
            telemetry_clients: Default::default(),
            self_telemetry_config: Default::default(),
            connection_counters: Default::default(),
            agent_infos: Default::default(),
            dogstatsd: Default::default(),
            remote_configs: Default::default(),
            cdn_configs: Default::default(),
            cdn_enabled: false,
            allow_liveness_watch: false,
            debugger_diagnostics_bookkeeper: Default::default(),
            span_concentrators: Default::default(),
            dsm_tables: Default::default(),
            kafka_cluster_ids: Default::default(),
            #[cfg(unix)]
            dropped_descriptors_log: Default::default(),
            ffe_http_client: Default::default(),
            ffe_exposure_deduplicator: Default::default(),
            #[cfg(unix)]
            appsec: None,
            ffe_flagevaluation_coalescer: Default::default(),
        }
    }

    pub(crate) fn with_liveness_watch(mut self, enabled: bool) -> Self {
        self.allow_liveness_watch = enabled;
        self
    }

    pub(crate) fn with_cdn_fetching(mut self, enabled: bool) -> Self {
        self.cdn_enabled = enabled;
        self
    }

    pub(crate) fn shm_limiters(&self) -> &ShmLimiters {
        self.remote_configs.shm_limiters()
    }

    #[cfg(unix)]
    pub(crate) fn with_appsec_telemetry(
        mut self,
        telemetry: InProcessTelemetryClientFactory,
    ) -> Self {
        self.appsec = Some(Arc::new(AppSecManager::new(telemetry)));
        self
    }

    #[cfg(unix)]
    pub(crate) async fn ensure_appsec_started(&self, config: &AppSecConfig) -> bool {
        let Some(appsec) = self.appsec.as_ref() else {
            error!("AppSec is unavailable: no lifecycle manager was configured");
            return false;
        };
        appsec.ensure_started(config).await
    }

    #[cfg(unix)]
    pub(crate) async fn shutdown_appsec(&self) {
        if let Some(appsec) = self.appsec.as_ref() {
            appsec.shutdown().await;
        }
    }

    /// Accepts a new connection and starts processing requests.
    ///
    /// This function creates a per-connection `ConnectionSidecarHandler` and serves the connection,
    /// then runs cleanup when the connection closes.
    ///
    /// # Arguments
    ///
    /// * `conn`: The connection to the client.
    pub async fn accept_connection(self, conn: SeqpacketConn) {
        let server_conn = match OwnedServerConn::new(conn) {
            Ok(c) => c,
            Err(e) => {
                error!("IPC serve: failed to set up connection: {e}");
                return;
            }
        };
        serve_sidecar_interface_connection(&mut ConnectionSidecarHandler::new(self, server_conn))
            .await;
    }

    /// Maps a received trace payload of `len` bytes, if the budget of
    /// [`TraceFlusher::reserve_mapped`] takes it. Rejected, it is never mapped, and dropping the
    /// handle closes its descriptor.
    fn receive_trace_shm(
        &self,
        handle: ShmHandle,
        len: usize,
    ) -> Option<(PayloadPermit, MappedMem<AnonHandle>)> {
        // Producers size a handle for the largest payload, and fill a few pages of it.
        let size = len.min(handle.get_size());
        let permit = self.trace_flusher.reserve_mapped(size, "trace")?;
        match handle.map() {
            // The spans decoded from the payload borrow the mapping until their flush; detached,
            // it holds no descriptor meanwhile.
            Ok(mapped) => Some((permit, mapped.into_detached())),
            Err(e) => {
                error!("Failed mapping shared trace data memory: {}", e);
                None
            }
        }
    }

    /// Returns the number of open connections.
    pub fn active_connection_count(&self) -> usize {
        self.connection_stats.connections.load(Ordering::Relaxed) as usize
    }

    fn send_trace_v04(
        &self,
        headers: &SerializedTracerHeaderTags,
        data: tinybytes::Bytes,
        target: &Endpoint,
        retry_interval: u64,
        flush_interval: Duration,
        permit: PayloadPermit,
    ) {
        let headers: TracerHeaderTags = match headers.try_into() {
            Ok(headers) => headers,
            Err(e) => {
                error!(
                    "Failed to convert SerializedTracerHeaderTags into TracerHeaderTags with error {:?}",
                    e
                );
                return;
            }
        };
        self.send_trace(
            headers,
            data,
            target,
            retry_interval,
            flush_interval,
            TraceEncoding::V04,
            permit,
        )
    }

    /// Entry point for the V1 trace path. Input bytes are a V1 msgpack `TracerPayload` from the
    /// SDK; the [`TraceEncoding::V1`] tag drives [`decode_to_trace_chunks`] to the V1 decoder,
    /// and [`SendData`] then re-encodes the same shape as V1 on the wire to the agent.
    ///
    /// Unlike `send_trace_v04`, only the generic bool/int flags plus `lang_interpreter`/
    /// `lang_vendor` (which have no equivalent in the V1 payload model) cross the IPC boundary —
    /// no full `TracerHeaderTags`/`SerializedTracerHeaderTags` envelope. The remaining fields
    /// (`lang`, `lang_version`, `tracer_version`, `container_id`) are read back out of the
    /// decoded V1 payload once it's available below and still forwarded to the agent as
    /// `Datadog-Meta-*`/`Datadog-Container-Id` headers: the agent relies on those headers, not
    /// just the payload body, to identify the source of malformed payloads or misbehaving
    /// tracers when it can't decode the body, and populating them only on the agent side would
    /// leave a gap whenever a tracer is upgraded ahead of its agent.
    ///
    /// Sends a V1 payload, negotiating with the agent (see [`Self::agent_supports_v1`]): V1 to
    /// `v1_target` when the agent advertises `/v1.0/traces` or agentless, else downgrade to v0.4.
    /// `force_v04` (`DD_TRACE_AGENT_PROTOCOL_VERSION=0.4`) always downgrades.
    #[allow(clippy::too_many_arguments)]
    fn send_trace_v1(
        &self,
        session: &ConnectionSession,
        generic: TracerGenericTags,
        lang_interpreter: &str,
        lang_vendor: &str,
        data: tinybytes::Bytes,
        v1_target: &Endpoint,
        v04_target: &Endpoint,
        retry_interval: u64,
        flush_interval: Duration,
        force_v04: bool,
        permit: PayloadPermit,
    ) {
        let supports_v1 = !force_v04 && Self::agent_supports_v1(session, v04_target);
        match decode_to_trace_chunks(data, TraceEncoding::V1) {
            Ok((mut payload, size)) => {
                let TraceChunks::V1(tracer_payload) = &mut payload else {
                    unreachable!(
                        "decode_to_trace_chunks(_, TraceEncoding::V1) always returns TraceChunks::V1"
                    );
                };
                // The payload was encoded from a builder that already deduped every map
                // (`ddog_send_traces_to_sidecar_v1`), so don't dedup it a second time.
                tracer_payload.mark_deduped();
                // Cheap refcounted clones: decouples the header strings from `payload`'s
                // borrow so `payload` can still be moved into `enqueue_trace` below.
                let lang = tracer_payload.language_name.clone();
                let lang_version = tracer_payload.language_version.clone();
                let tracer_version = tracer_payload.tracer_version.clone();
                let container_id = tracer_payload.container_id.clone();

                // Agentless payloads skip the agent, so normalize them as it would have.
                if supports_v1 && v1_target.api_key().is_some() {
                    tracer_payload.chunks.retain_mut(|chunk| {
                        normalizer_v1::normalize_chunk(chunk, lang.borrow())
                            .inspect_err(|e| warn!("Dropping agentless V1 trace chunk: {e}"))
                            .is_ok()
                    });
                }

                // The V1 endpoint expects the tracer to mark top-level spans (`_dd.top_level`).
                if supports_v1
                    && tracer_payload
                        .chunks
                        .iter()
                        .any(|c| !c.spans.iter().any(libdd_trace_model::Span::has_top_level))
                {
                    warn!("V1 trace chunk without a top-level span; the tracer must mark them");
                }

                let headers = TracerHeaderTags {
                    lang: lang.borrow(),
                    lang_version: lang_version.borrow(),
                    lang_interpreter,
                    lang_vendor,
                    tracer_version: tracer_version.borrow(),
                    container_id: container_id.borrow(),
                    generic,
                };

                if supports_v1 {
                    debug!(
                        "Received {} bytes of data for {:?} with headers {:?}",
                        size, v1_target, headers
                    );
                    trace!("Parsed the trace payload and enqueuing it for sending: {payload:?}");
                    self.enqueue_trace(
                        payload,
                        size,
                        headers,
                        v1_target,
                        retry_interval,
                        flush_interval,
                        session.agent_info().cloned(),
                        permit,
                    );
                    return;
                }

                // Agent lacks `/v1.0/traces` or is older than 7.79: downgrade to v0.4 and re-decode
                // so the existing v0.4 send path handles serialization/retries unchanged.
                let TraceChunks::V1(tracer_payload) = &payload else {
                    unreachable!("payload is still TraceChunks::V1");
                };
                // Native span events only once `/info` advertises them.
                let opts = V1DowngradeOptions {
                    native_span_events: session.agent_info().is_some_and(|info| {
                        Self::peek_agent_info(info, |info| info.span_events == Some(true))
                    }),
                };
                let v04_bytes = msgpack_encoder::v04::to_vec_from_v1_with(tracer_payload, opts);
                match decode_to_trace_chunks(tinybytes::Bytes::from(v04_bytes), TraceEncoding::V04)
                {
                    Ok((v04_payload, v04_size)) => {
                        debug!(
                            "Agent does not accept V1; downgrading to v0.4 ({} bytes) for {:?} with headers {:?}",
                            v04_size, v04_target, headers
                        );
                        self.enqueue_trace(
                            v04_payload,
                            v04_size,
                            headers,
                            v04_target,
                            retry_interval,
                            flush_interval,
                            None,
                            permit,
                        );
                    }
                    Err(e) => error!(
                        "Failed to re-decode downgraded v0.4 trace payload with error {:?}",
                        e
                    ),
                }
            }
            Err(e) => {
                error!(
                    "Failed to collect trace chunks from msgpack with error {:?}",
                    e
                )
            }
        }
    }

    /// Whether the agent accepts V1 (non-blocking). Fails closed to v0.4 until `/info` advertises
    /// `/v1.0/traces`, so we never send V1 to an agent that can't decode it, and after a 404 from
    /// it until `/info` changes. Agents before 7.79 get v0.4 too (see
    /// [`AgentInfoGuard::v1_active`]). Agentless is always V1.
    fn agent_supports_v1(session: &ConnectionSession, v04_target: &Endpoint) -> bool {
        if v04_target.api_key().is_some() {
            return true;
        }
        // The session's `/info` is fetched since `set_connection_config`. A fetcher keyed by the
        // trace endpoint would be a separate, cold one.
        session.agent_info().is_some_and(|info| info.v1_active())
    }

    /// Applies `f` to the agent info without blocking the send path; false until it is fetched.
    fn peek_agent_info(info: &AgentInfoGuard, f: impl Fn(&AgentInfoStruct) -> bool) -> bool {
        let info = info.get();
        // `peek` borrows the resolved info; polling (which clones the whole struct) is only
        // needed until the first poll resolves it.
        match info.peek() {
            Some(info) => f(info),
            None => info.now_or_never().is_some_and(|info| f(&info)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn send_trace(
        &self,
        headers: TracerHeaderTags,
        data: tinybytes::Bytes,
        target: &Endpoint,
        retry_interval: u64,
        flush_interval: Duration,
        encoding: TraceEncoding,
        permit: PayloadPermit,
    ) {
        debug!(
            "Received {} bytes of data for {:?} with headers {:?}",
            data.len(),
            target,
            headers
        );

        match decode_to_trace_chunks(data, encoding) {
            Ok((payload, size)) => {
                trace!("Parsed the trace payload and enqueuing it for sending: {payload:?}");
                self.enqueue_trace(
                    payload,
                    size,
                    headers,
                    target,
                    retry_interval,
                    flush_interval,
                    None,
                    permit,
                );
            }
            Err(e) => {
                error!(
                    "Failed to collect trace chunks from msgpack with error {:?}",
                    e
                )
            }
        }
    }

    /// `v1_agent_info`: for a V1 send, the agent info in which a 404 turns V1 off.
    #[allow(clippy::too_many_arguments)]
    fn enqueue_trace(
        &self,
        payload: TraceChunks<BytesData>,
        size: usize,
        headers: TracerHeaderTags,
        target: &Endpoint,
        retry_interval: u64,
        flush_interval: Duration,
        v1_agent_info: Option<Arc<AgentInfoGuard>>,
        permit: PayloadPermit,
    ) {
        let mut data = SendData::new(
            size,
            payload.into_tracer_payload_collection(),
            headers,
            target,
        );
        let strategy = RetryStrategy::new(5, retry_interval, RetryBackoffType::Exponential, None);
        data.set_retry_strategy(strategy);
        self.trace_flusher
            .enqueue(data, flush_interval, v1_agent_info, permit);
    }

    pub async fn compute_stats(&self) -> SidecarStats {
        let (futures, metric_counts, active_telemetry_clients): (Vec<_>, Vec<_>, u32) = {
            let clients = self.telemetry_clients.inner.lock_or_panic();
            let futures = clients
                .values()
                .filter_map(|client| {
                    client
                        .client
                        .lock_or_panic()
                        .as_ref()
                        .and_then(|c| c.worker.stats().ok())
                })
                .collect::<Vec<_>>();

            let metric_counts = clients
                .values()
                .map(|client| {
                    client
                        .client
                        .lock_or_panic()
                        .as_ref()
                        .map_or(0, |c| c.telemetry_metrics.len() as u32)
                })
                .collect::<Vec<_>>();

            (
                futures,
                metric_counts,
                clients.len().try_into().unwrap_or(u32::MAX),
            )
        };

        let telemetry_stats = futures::future::join_all(futures).await;
        let telemetry_stats_errors = telemetry_stats.iter().filter(|r| r.is_err()).count() as u32;
        let connection_stats = &self.connection_stats;

        SidecarStats {
            trace_flusher: self.trace_flusher.stats(),
            active_connections: connection_stats.connections.load(Ordering::Relaxed),
            active_telemetry_clients,
            active_apps: connection_stats.applications.load(Ordering::Relaxed),
            remote_config_clients: connection_stats
                .remote_config_clients
                .load(Ordering::Relaxed),
            remote_configs: self.remote_configs.stats(),
            debugger_diagnostics_bookkeeping: self.debugger_diagnostics_bookkeeper.stats(),
            telemetry_metrics_contexts: metric_counts.into_iter().sum(),
            telemetry_worker_errors: telemetry_stats_errors
                + telemetry_stats.iter().filter(|v| v.is_err()).count() as u32,
            telemetry_worker: telemetry_stats.into_iter().filter_map(|v| v.ok()).sum(),
            log_filter: MULTI_LOG_FILTER.stats(),
            log_writer: MULTI_LOG_WRITER.stats(),
        }
    }

    pub fn shutdown(&self) {
        self.cdn_configs.shutdown();
        self.remote_configs.shutdown();
    }
}

impl SidecarInterface for ConnectionSidecarHandler {
    async fn set_cdn_configuration(
        &mut self,
        config: Option<crate::shm_remote_config::CdnRegistration>,
    ) {
        let Some(config) = config.filter(|_| self.server.cdn_enabled) else {
            self.cdn_subscription = None;
            return;
        };
        if self
            .cdn_subscription
            .as_ref()
            .is_some_and(|s| s.config == config)
        {
            return;
        }
        self.cdn_subscription = None;
        // Only an explicitly RC-enabled session with a registered application may
        // receive signals. SIGVTALRM's default disposition terminates a process.
        let session = self.session.clone();
        let enabled = self.cdn_notify_enabled.clone();
        let notify = Arc::new(move || {
            use libdd_remote_config::fetch::NotifyTarget;
            if enabled.load(Ordering::Acquire)
                && let Some(session) = session.load().filter(|s| s.remote_config_enabled)
                && let Some(target) = session.notify_target()
            {
                target.notify();
            }
        });
        match super::ffe_config::CdnConnection::new(
            self.server.cdn_configs.clone(),
            self.server.remote_configs.publications.clone(),
            config,
            notify,
            self.cdn_remote_config_generation,
        ) {
            Ok(connection) => self.cdn_subscription = Some(connection),
            Err(error) => warn!("Could not register CDN configuration: {error}"),
        }
    }

    fn recv_counter(&self) -> &AtomicU64 {
        &self.submitted_payloads
    }

    fn connection(&self) -> &OwnedServerConn {
        &self.connection
    }

    /// A full descriptor table drops the descriptors of every message passing some, on every
    /// connection: reported at error level at most every 5 s, the rest at debug.
    #[cfg(unix)]
    fn on_receive_error(&self, e: &std::io::Error) {
        if !drops_passed_descriptors(e) {
            return;
        }
        let dropped = format_args!(
            "IPC receive: {e}: the descriptors passed with a message were dropped, as the \
             descriptor table is full or more were passed than a message takes; the connection \
             is closed"
        );
        if self
            .server
            .dropped_descriptors_log
            .inc(1, Duration::from_secs(5))
        {
            error!("{dropped}");
        } else {
            debug!("{dropped}");
        }
    }

    async fn enter_crashtracker_receiver(&mut self) {
        #[cfg(unix)]
        crate::crashtracker::run_crashtracker_receiver(
            self.connection.async_conn(),
            self.connection.peer().pid,
        )
        .await;
    }

    async fn enqueue_actions(&mut self, actions: Vec<SidecarAction>) {
        self.process_actions(None, actions);
    }

    async fn enqueue_actions_for_service(
        &mut self,
        service_name: String,
        env_name: String,
        actions: Vec<SidecarAction>,
    ) {
        self.process_actions(Some((service_name, env_name)), actions);
    }

    async fn register_telemetry_metric(&mut self, metric: MetricContext) {
        self.metric_registrations
            .entry(metric.name.clone())
            .or_insert(metric);
    }

    async fn set_connection_config(
        &mut self,
        instance_id: InstanceId,
        #[cfg(windows)] remote_config_notify_target: Option<RemoteConfigNotifyTarget>,
        config: SessionConfig,
    ) {
        debug!("Set connection config for {instance_id:?} to {config:?}");

        self.server.trace_flusher.min_force_flush_size_bytes.store(
            u32::try_from(config.force_flush_size).unwrap_or(u32::MAX),
            Ordering::Relaxed,
        );
        self.server.trace_flusher.min_force_drop_size_bytes.store(
            u32::try_from(config.force_drop_size).unwrap_or(u32::MAX),
            Ordering::Relaxed,
        );

        let mut session = ConnectionSession::from_config(
            instance_id,
            config,
            #[cfg(unix)]
            self.connection.peer().pid,
            #[cfg(windows)]
            remote_config_notify_target,
            &self.server.agent_infos,
            &self.server.dogstatsd,
        );
        if let Some(previous) = self.session.load() {
            session.preserve_evp_transports(&previous);
        }

        if let Some(completer) = self.server.self_telemetry_config.lock_or_panic().take() {
            let config = session.telemetry_config.clone();
            tokio::spawn(async move {
                completer.complete(config).await;
            });
        }

        self.cdn_notify_enabled.store(false, Ordering::Release);
        self.cdn_remote_config_generation = 0;
        if let Some(cdn) = &self.cdn_subscription {
            cdn.notify_current(0);
        }
        self.session.store(session);
        // The application is registered for the previous session: the client sends it again.
        self.application.modify(|app| *app = None);
    }

    async fn add_session_evp_transports(&mut self, configs: Vec<EvpTransportConfigWithIdentity>) {
        self.update_session("EVP transports", |session| {
            for config in configs {
                if let Err(error) = session.add_evp_transport(config) {
                    warn!("rejected EVP transport configuration: {error}");
                }
            }
        });
    }

    async fn set_process_tags(&mut self, process_tags: Vec<Tag>) {
        self.update_session("process tags", |session| {
            session.set_process_tags(process_tags)
        });

        // The remote config target is derived from the process tags.
        let Some(session) = self.session.load() else {
            return;
        };
        let Some(notify_target) = session.notify_target() else {
            return;
        };
        self.application.modify(|app| {
            if let Some(app) = app {
                app.update_remote_config(&self.server.remote_configs, &session, 0, notify_target);
            }
        });
    }

    async fn set_user_service_defined(&mut self, is_defined: bool) {
        self.update_session("user service flag", |session| {
            session.set_user_service_defined(is_defined)
        });
    }

    async fn set_application(
        &mut self,
        application: Option<ApplicationConfig>,
        remote_config_generation: u64,
    ) {
        self.cdn_remote_config_generation = remote_config_generation;
        self.cdn_notify_enabled
            .store(application.is_some(), Ordering::Release);
        let session = self.session.load();
        self.application.modify(|current| {
            let Some(config) = application else {
                if current.take().is_some() {
                    debug!(
                        "Cleared the application of {:?}",
                        session.map(|s| s.instance_id.clone())
                    );
                }
                return;
            };
            debug!(
                "Registered application metadata: instance {:?}, service: {}, env: {}, version: {}",
                session.as_ref().map(|s| &s.instance_id),
                config.service_name,
                config.env_name,
                config.app_version
            );
            let app = match current {
                Some(app) if app.config == config => return,
                Some(app) => {
                    app.update(config);
                    app
                }
                None => current.insert(ActiveApplication::new(config)),
            };
            if let Some(session) = session
                && let Some(notify_target) = session.notify_target()
            {
                app.update_remote_config(
                    &self.server.remote_configs,
                    &session,
                    remote_config_generation,
                    notify_target,
                );
            }
        });
        if let Some(cdn) = &self.cdn_subscription {
            cdn.notify_current(remote_config_generation);
        }
    }

    async fn send_trace_v04_shm(
        &mut self,
        handle: ShmHandle,
        len: usize,
        headers: SerializedTracerHeaderTags,
    ) {
        let Some(session) = self.session.load() else {
            warn!("Received trace data on a connection without configuration");
            return;
        };
        let trace_config = &session.tracer_config;
        if let Some(endpoint) = trace_config.endpoint.clone() {
            let Some((permit, mapped)) = self.server.receive_trace_shm(handle, len) else {
                return;
            };
            let server = self.server.clone();
            let retry_interval = trace_config.retry_interval;
            let flush_interval = trace_config.flush_interval;
            self.server.trace_flusher.submit(permit, move |permit| {
                server.send_trace_v04(
                    &headers,
                    tinybytes::Bytes::from(mapped),
                    &endpoint,
                    retry_interval,
                    flush_interval,
                    permit,
                );
            });
        } else {
            warn!(
                "Received trace data ({handle:?}) for missing session {}",
                session.instance_id.session_id
            );
        }
    }

    async fn send_trace_v04_bytes(&mut self, data: Vec<u8>, headers: SerializedTracerHeaderTags) {
        let Some(session) = self.session.load() else {
            warn!("Received trace data on a connection without configuration");
            return;
        };
        let trace_config = &session.tracer_config;

        if let Some(endpoint) = trace_config.endpoint.clone() {
            let Some(permit) = self.server.trace_flusher.reserve_bytes(data.len(), "trace") else {
                return;
            };
            let server = self.server.clone();
            let retry_interval = trace_config.retry_interval;
            let flush_interval = trace_config.flush_interval;
            self.server.trace_flusher.submit(permit, move |permit| {
                let bytes = tinybytes::Bytes::from(data);
                server.send_trace_v04(
                    &headers,
                    bytes,
                    &endpoint,
                    retry_interval,
                    flush_interval,
                    permit,
                );
            });
        } else {
            warn!(
                "Received trace data for missing session {}",
                session.instance_id.session_id
            );
        }
    }

    async fn send_trace_v1_shm(
        &mut self,
        handle: ShmHandle,
        len: usize,
        generic: TracerGenericTags,
        lang_interpreter: String,
        lang_vendor: String,
    ) {
        let Some(session) = self.session.load() else {
            warn!("Received trace data on a connection without configuration");
            return;
        };
        let trace_config = &session.tracer_config;
        if let (Some(v1_endpoint), Some(v04_endpoint)) = (
            trace_config.endpoint_v1.clone(),
            trace_config.endpoint.clone(),
        ) {
            let Some((permit, mapped)) = self.server.receive_trace_shm(handle, len) else {
                return;
            };
            let server = self.server.clone();
            let retry_interval = trace_config.retry_interval;
            let flush_interval = trace_config.flush_interval;
            let force_v04 = trace_config.force_v04;
            let session = session.clone();
            self.server.trace_flusher.submit(permit, move |permit| {
                server.send_trace_v1(
                    &session,
                    generic,
                    &lang_interpreter,
                    &lang_vendor,
                    tinybytes::Bytes::from(mapped),
                    &v1_endpoint,
                    &v04_endpoint,
                    retry_interval,
                    flush_interval,
                    force_v04,
                    permit,
                );
            });
        } else {
            warn!(
                "Received trace data ({handle:?}) for missing session {}",
                session.instance_id.session_id
            );
        }
    }

    async fn send_trace_v1_bytes(
        &mut self,
        data: Vec<u8>,
        generic: TracerGenericTags,
        lang_interpreter: String,
        lang_vendor: String,
    ) {
        let Some(session) = self.session.load() else {
            warn!("Received trace data on a connection without configuration");
            return;
        };
        let trace_config = &session.tracer_config;

        if let (Some(v1_endpoint), Some(v04_endpoint)) = (
            trace_config.endpoint_v1.clone(),
            trace_config.endpoint.clone(),
        ) {
            let Some(permit) = self.server.trace_flusher.reserve_bytes(data.len(), "trace") else {
                return;
            };
            let server = self.server.clone();
            let retry_interval = trace_config.retry_interval;
            let flush_interval = trace_config.flush_interval;
            let force_v04 = trace_config.force_v04;
            let session = session.clone();
            self.server.trace_flusher.submit(permit, move |permit| {
                let bytes = tinybytes::Bytes::from(data);
                server.send_trace_v1(
                    &session,
                    generic,
                    &lang_interpreter,
                    &lang_vendor,
                    bytes,
                    &v1_endpoint,
                    &v04_endpoint,
                    retry_interval,
                    flush_interval,
                    force_v04,
                    permit,
                );
            });
        } else {
            warn!(
                "Received trace data for missing session {}",
                session.instance_id.session_id
            );
        }
    }

    async fn send_debugger_data_shm(&mut self, handle: ShmHandle, debugger_type: DebuggerType) {
        let Some(session) = self.session.load() else {
            warn!("Received live debugger data on a connection without configuration");
            return;
        };
        // Within the budget of trace payloads: it may wait for a slow agent too. Its handle is
        // sized to its data, as no length comes with it.
        let Some(permit) = self
            .server
            .trace_flusher
            .reserve_mapped(handle.get_size(), "live debugger")
        else {
            return;
        };
        match handle.map() {
            Ok(mapped) => {
                if let Some(app) = self.application.app.as_mut() {
                    // Detached like trace payloads.
                    session.send_debugger_data(
                        app,
                        debugger_type,
                        mapped.into_detached(),
                        Some(permit),
                    );
                } else {
                    warn!(
                        "No application for {:?} - skipping live debugger data",
                        session.instance_id
                    );
                }
            }
            Err(e) => error!("Failed mapping shared debugger data memory: {}", e),
        }
    }

    async fn send_debugger_diagnostics(&mut self, diagnostics_payload: Vec<u8>) {
        let Some(session) = self.session.load() else {
            warn!("Received live debugger diagnostics on a connection without configuration");
            return;
        };
        let payload = match serde_json::from_slice(diagnostics_payload.as_slice()) {
            Ok(payload) => payload,
            Err(e) => {
                error!("Received invalid live debugger diagnostics: {e}");
                return;
            }
        };
        // We segregate RC by endpoint.
        // So we assume that runtime ids are unique per endpoint and we can safely filter globally.
        if self
            .server
            .debugger_diagnostics_bookkeeper
            .add_payload(&payload)
        {
            if let Some(app) = self.application.app.as_mut() {
                #[allow(clippy::unwrap_used)]
                session.send_debugger_data(
                    app,
                    DebuggerType::Diagnostics,
                    serde_json::to_vec(&vec![payload]).unwrap(),
                    None,
                );
            } else {
                warn!(
                    "No application for {:?} - skipping live debugger diagnostics",
                    session.instance_id
                );
            }
        }
    }

    async fn acquire_exception_hash_rate_limiter(
        &mut self,
        exception_hash: u64,
        granularity: Duration,
    ) {
        if let Some(limiter) = &self.server.shm_limiters().exceptions {
            limiter.lock_or_panic().add(exception_hash, granularity);
        }
    }

    async fn send_dogstatsd_actions(&mut self, actions: Vec<DogStatsDActionOwned>) {
        let Some(client) = self.session.load().and_then(|s| s.dogstatsd.clone()) else {
            return;
        };
        // The first send may resolve the endpoint, keep that off the connection.
        tokio::spawn(async move { client.send_owned(actions) });
    }

    async fn add_span_to_concentrator(
        &mut self,
        env: String,
        version: String,
        span: libdd_ipc::shm_stats::OwnedShmSpanInput,
    ) {
        let Some(session) = self.session.load() else {
            return;
        };
        let session_id = session.instance_id.session_id.as_str();
        // Lazily create the concentrator on first IPC span for this (env, version, service).
        // The session id is intentionally passed as the stats runtime_id: all processes of a
        // session (e.g. php-fpm workers) then report as one runtime, which keeps the backend
        // cardinality of client-side stats low.
        if let Some(state) = get_or_create_concentrator(
            &self.server.span_concentrators,
            &self.server.telemetry_clients,
            &env,
            &version,
            session_id,
            &session,
        ) {
            let mut tag_buf = Vec::new();
            let input = span.as_shm_input(&mut tag_buf);
            state.concentrator.add_span(&input);
        }
    }

    async fn add_dsm_checkpoint(
        &mut self,
        env: String,
        version: String,
        service: String,
        primary_tag: String,
        checkpoint: libdd_ipc::shm_dsm_checkpoint::OwnedDsmCheckpoint,
    ) {
        let Some(session) = self.session.load() else {
            return;
        };
        // Lazily create the table on the first IPC checkpoint for this key.
        let key = DsmTableKey {
            env,
            version,
            service,
            primary_tag,
        };
        if let Some(state) = get_or_create_dsm_table(&self.server.dsm_tables, key, &session) {
            let mut edge_tag_buf = Vec::new();
            state
                .checkpoints
                .add_checkpoint(&checkpoint.as_shm_input(&mut edge_tag_buf));
        }
    }

    async fn add_dsm_backlog(
        &mut self,
        env: String,
        version: String,
        service: String,
        primary_tag: String,
        backlog: libdd_ipc::shm_dsm_backlog::OwnedDsmBacklog,
    ) {
        let Some(session) = self.session.load() else {
            return;
        };
        let key = DsmTableKey {
            env,
            version,
            service,
            primary_tag,
        };
        if let Some(state) = get_or_create_dsm_table(&self.server.dsm_tables, key, &session) {
            state.backlogs.add_backlog(&backlog.as_shm_input());
        }
    }

    async fn set_kafka_cluster_id(&mut self, bootstrap_servers: String, cluster_id: String) {
        self.server
            .kafka_cluster_ids
            .set(bootstrap_servers, cluster_id);
    }

    async fn flush(&mut self, options: SidecarFlushOptions) {
        let flag_evaluations = options.flag_evaluations;
        let ffe_coalescer = self.server.ffe_flagevaluation_coalescer.clone();
        let ffe_http_client = self.server.ffe_http_client.clone();
        let flush_flag_evaluations = async move {
            if flag_evaluations {
                ffe_coalescer.flush_now(ffe_http_client).await;
            }
        };

        let traces_and_stats = options.traces_and_stats;
        let flusher = self.server.trace_flusher.clone();
        let span_concentrators = self.server.span_concentrators.clone();
        let dsm_tables = self.server.dsm_tables.clone();
        let flush_traces_and_stats = async move {
            if traces_and_stats {
                if let Err(e) = tokio::spawn(async move { flusher.flush().await }).await {
                    error!("Failed flushing traces: {e:?}");
                }
                flush_all_stats_now(&span_concentrators).await;
                flush_all_dsm_now(&dsm_tables).await;
                debug!("Finished executing flush() for traces and stats")
            }
        };

        tokio::join!(flush_flag_evaluations, flush_traces_and_stats);

        if options.telemetry {
            let workers: Vec<_> = {
                let clients = self.server.telemetry_clients.inner.lock_or_panic();
                clients
                    .values()
                    .filter_map(|entry| {
                        entry
                            .client
                            .lock_or_panic()
                            .as_ref()
                            .map(|c| c.worker.clone())
                    })
                    .collect()
            };
            futures::future::join_all(workers.into_iter().map(|worker| async move {
                let _ = worker
                    .send_msg(TelemetryActions::Lifecycle(
                        LifecycleAction::FlushMetricAggr,
                    ))
                    .await;
                let _ = worker
                    .send_msg(TelemetryActions::Lifecycle(LifecycleAction::FlushData))
                    .await;
                // now await completion
                let (tx, rx) = futures::channel::oneshot::channel();
                let _ = worker.send_msg(TelemetryActions::CollectStats(tx)).await;
                let _ = rx.await;
            }))
            .await;
        }
    }

    async fn flush_signal(
        &mut self,
        options: SidecarFlushOptions,
        completion: libdd_ipc::platform::PlatformHandle<std::io::PipeWriter>,
    ) {
        self.flush(options).await;
        drop(completion);
    }

    async fn register_liveness(
        &mut self,
        writer: libdd_ipc::platform::PlatformHandle<std::io::PipeWriter>,
    ) {
        if !self.server.allow_liveness_watch {
            return;
        }
        #[cfg(target_os = "linux")]
        {
            // The task outlives this connection and releases its writer on client exit.
            if let Err(error) = retain_liveness_writer(writer) {
                warn!("Could not register process liveness pipe: {error}");
            }
        }
        #[cfg(not(target_os = "linux"))]
        drop(writer);
    }

    async fn set_test_session_token(&mut self, token: String) {
        let token = if token.is_empty() {
            None
        } else {
            Some(Cow::Owned(token))
        };
        debug!("Update test token of the connection to {token:?}");
        self.update_session("test session token", |session| {
            session.set_test_session_token(token)
        });
    }

    async fn ping(&mut self) {}

    async fn dump(&mut self) -> String {
        crate::dump::dump().await
    }

    async fn stats(&mut self) -> String {
        let stats = self.server.compute_stats().await;
        #[allow(clippy::expect_used)]
        simd_json::serde::to_string(&stats).expect("unable to serialize stats to string")
    }

    async fn ensure_appsec_started(&mut self, log_file_path: Vec<u8>, log_level: String) -> bool {
        #[cfg(unix)]
        {
            let config = AppSecConfig {
                log_file_path: std::ffi::OsString::from_vec(log_file_path),
                log_level,
            };
            self.server.ensure_appsec_started(&config).await
        }
        #[cfg(not(unix))]
        {
            _ = (log_file_path, log_level);
            false
        }
    }

    async fn send_appsec_message(&mut self, data: Vec<u8>, client_init: bool) -> (Vec<u8>, bool) {
        #[cfg(unix)]
        {
            let Some(appsec) = self.server.appsec.as_ref() else {
                warn!("appsec: no backend is available");
                return (vec![], true /* disconnect */);
            };

            if self.session.load().is_none() {
                warn!(
                    "appsec: extension has sent an appsec message on a connection \
                     without configuration"
                );
                return (vec![], true /* disconnect */);
            }

            let Some(response) = appsec
                .send_message(&mut self.appsec, data, client_init)
                .await
            else {
                info!("appsec: not in running phase anymore");
                return (vec![], true /* disconnect */);
            };
            (response.data, response.disconnect)
        }
        #[cfg(not(unix))]
        {
            _ = (data, client_init);
            (vec![], false)
        }
    }
}

#[cfg(all(test, unix))]
#[path = "flagevaluation_privacy_tests.rs"]
mod flagevaluation_privacy_tests;

#[cfg(all(test, unix))]
// These tests exercise private connection state, so keep them in this module.
#[path = "../../tests/unit/cdn.rs"]
mod cdn_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::evp_proxy;
    use crate::service::{
        DynamicInstrumentationConfigState, EvpProducerIdentity, EvpTransportConfig,
        EvpTransportMode, FfeEvaluationMetric, FfeExposure, FfeExposureBatch,
        FfeFlagEvaluationBatch, FfeFlagEvaluationBatchV2, FfeFlagEvaluationEvent,
        FfeTelemetryContext, FlagEvaluationEnvironment, FlagKey, RuntimeMetadata,
        sender::SidecarSender, sidecar_interface::SidecarInterfaceChannel,
    };
    use httpmock::{Method::POST, MockServer};
    use libdd_ffe::telemetry::flagevaluation::EVP_FLAGEVALUATION_PATH;
    use libdd_ipc::PeerCredentials;
    use libdd_telemetry::config::Config;
    use tokio::time::{Duration as TokioDuration, sleep};

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[cfg_attr(miri, ignore = "requires native pipe readiness")]
    async fn liveness_writer_waits_for_client_exit_and_reports_sidecar_exit() {
        use libdd_ipc::platform::PlatformHandle;
        use std::os::fd::AsRawFd;

        let (reader, writer) = std::io::pipe().unwrap();
        let task = retain_liveness_writer(PlatformHandle::from(writer)).unwrap();
        tokio::task::yield_now().await;
        assert!(!task.is_finished());
        drop(reader);
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();

        let (reader, writer) = std::io::pipe().unwrap();
        let task = retain_liveness_writer(PlatformHandle::from(writer)).unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let mut fd = libc::pollfd {
            fd: reader.as_raw_fd(),
            events: 0,
            revents: 0,
        };
        // SAFETY: fd points to one initialized pollfd for the duration of the call.
        assert_eq!(unsafe { libc::poll(&mut fd, 1, 0) }, 1);
        assert_ne!(fd.revents & libc::POLLHUP, 0);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[cfg_attr(miri, ignore = "requires native IPC sockets")]
    async fn disabled_liveness_watch_releases_repeated_registrations() {
        use super::super::blocking::SidecarTransport;
        use libdd_ipc::platform::PlatformHandle;
        use std::os::fd::AsRawFd;

        let (reader, writer) = std::io::pipe().unwrap();
        let (client, server) = SeqpacketConn::socketpair().unwrap();
        let server = tokio::spawn(SidecarServer::default().accept_connection(server));
        tokio::task::spawn_blocking(move || {
            let mut transport = SidecarTransport::from(client);
            // Repeated SCM_RIGHTS transfers of the same pipe each create a new server fd.
            for _ in 0..16 {
                transport
                    .inner
                    .channel
                    .send_request_blocking(
                        &super::super::sidecar_interface::SidecarInterfaceRequest::RegisterLiveness {
                            writer: PlatformHandle::from(writer.try_clone().unwrap()),
                        },
                    )
                    .unwrap();
            }
            drop(writer);
            // The reply confirms every registration was processed. Keep the connection and
            // reader open to verify that neither disconnect nor client exit is needed for cleanup.
            transport.inner.channel.call_ping().unwrap();
            let mut fd = libc::pollfd {
                fd: reader.as_raw_fd(),
                events: 0,
                revents: 0,
            };
            // SAFETY: fd points to one initialized pollfd for the duration of the call.
            assert_eq!(unsafe { libc::poll(&mut fd, 1, 0) }, 1);
            assert_ne!(fd.revents & libc::POLLHUP, 0);
        })
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[cfg_attr(miri, ignore = "requires native IPC sockets")]
    async fn liveness_pipe_outlives_the_registering_connection() {
        use super::super::blocking::SidecarTransport;
        use libdd_ipc::platform::PlatformHandle;
        use std::os::fd::AsRawFd;

        let (reader, writer) = std::io::pipe().unwrap();
        let (client, server) = SeqpacketConn::socketpair().unwrap();
        let server = tokio::spawn(
            SidecarServer::default()
                .with_liveness_watch(true)
                .accept_connection(server),
        );
        tokio::task::spawn_blocking(move || {
            let mut transport = SidecarTransport::from(client);
            transport
                .inner
                .channel
                .send_request_blocking(
                    &super::super::sidecar_interface::SidecarInterfaceRequest::RegisterLiveness {
                        writer: PlatformHandle::from(writer),
                    },
                )
                .unwrap();
            transport.inner.channel.call_ping().unwrap();
        })
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        let mut fd = libc::pollfd {
            fd: reader.as_raw_fd(),
            events: 0,
            revents: 0,
        };
        // The registration was transferred by SCM_RIGHTS and its connection is gone,
        // but the independent sidecar task still owns the writer.
        // SAFETY: fd points to one initialized pollfd for the duration of the call.
        assert_eq!(unsafe { libc::poll(&mut fd, 1, 0) }, 0);
        drop(reader);
    }

    /// Build a handler backed by a throwaway socketpair connection. These tests call the handler
    /// methods directly and never read the connection, but the handler requires one.
    fn test_handler(server: SidecarServer) -> ConnectionSidecarHandler {
        let (local, peer) = SeqpacketConn::socketpair().expect("socketpair");
        drop(peer);
        let conn = OwnedServerConn::new(local).expect("OwnedServerConn");
        ConnectionSidecarHandler::new(server, conn)
    }

    fn test_application(service_name: &str) -> ApplicationConfig {
        ApplicationConfig {
            service_name: service_name.to_owned(),
            env_name: "none".to_owned(),
            app_version: String::new(),
            global_tags: vec![],
            dynamic_instrumentation_state: DynamicInstrumentationConfigState::NotSet,
        }
    }

    /// Sets the application whose telemetry goes to the client keyed
    /// ("unknown-service", "none").
    fn set_test_application(handler: &mut ConnectionSidecarHandler) {
        handler
            .application
            .modify(|app| *app = Some(ActiveApplication::new(test_application("unknown-service"))));
    }

    fn configure_session(
        handler: &ConnectionSidecarHandler,
        instance_id: InstanceId,
        configure: impl FnOnce(&mut ConnectionSession),
    ) {
        let mut session = ConnectionSession::for_test(instance_id);
        configure(&mut session);
        handler.session.store(session);
    }

    fn set_trace_endpoint(session: &mut ConnectionSession, url: String) {
        let endpoint = Endpoint::from_url(url.parse().unwrap());
        session
            .tracer_config
            .set_endpoint(endpoint.clone())
            .unwrap();
        session.set_default_evp_transport(endpoint, evp_proxy::EVENT_PLATFORM_INTAKE_SUBDOMAIN);
    }

    #[tokio::test(flavor = "current_thread")]
    #[cfg_attr(miri, ignore)]
    async fn stop_releases_client_before_cache_removal() {
        use libdd_telemetry::data::{Configuration, ConfigurationOrigin};
        use std::time::Instant;

        let server = SidecarServer::default();
        let mut handler = test_handler(server.clone());
        configure_session(&handler, InstanceId::new("session", "runtime"), |_| {});
        set_test_application(&mut handler);

        // This batch stays queued on the current-thread runtime until the final await.
        // Both actions must still be delivered after Stop retires the cached client.
        let (stats_tx, stats_rx) = futures::channel::oneshot::channel();
        handler
            .enqueue_actions(vec![
                SidecarAction::Telemetry(TelemetryActions::AddConfig(Configuration {
                    name: "pending-config".to_owned(),
                    value: Some("value".to_owned()),
                    origin: ConfigurationOrigin::Code,
                    config_id: None,
                    seq_id: None,
                })),
                SidecarAction::Telemetry(TelemetryActions::CollectStats(stats_tx)),
            ])
            .await;

        let key = ("unknown-service".to_owned(), "none".to_owned());
        let client = server.telemetry_clients.inner.lock_or_panic()[&key]
            .client
            .clone();
        let retired_entry = {
            let client_guard = client.lock_or_panic();
            let references_before_stop = Arc::strong_count(&client);
            let runtime = tokio::runtime::Handle::current();
            let stop = std::thread::spawn(move || {
                runtime.block_on(handler.enqueue_actions(vec![SidecarAction::Telemetry(
                    TelemetryActions::Lifecycle(LifecycleAction::Stop),
                )]));
            });

            // Wait until Stop has looked up the client, then hold the cache as stats/flush do.
            let deadline = Instant::now() + Duration::from_secs(5);
            while Arc::strong_count(&client) == references_before_stop && Instant::now() < deadline
            {
                std::thread::yield_now();
            }
            let stop_started = Arc::strong_count(&client) > references_before_stop;
            let mut cache_guard = server.telemetry_clients.inner.lock_or_panic();
            drop(client_guard);

            let deadline = Instant::now() + Duration::from_secs(5);
            let retired_before_removal = loop {
                if let Ok(guard) = client.try_lock()
                    && guard.is_none()
                {
                    break true;
                }
                if Instant::now() >= deadline {
                    break false;
                }
                std::thread::yield_now();
            };

            let retired_entry = cache_guard.remove(&key).unwrap();
            // Release the contended lock before asserting, so regressions fail without deadlocking.
            drop(cache_guard);
            stop.join().unwrap();
            assert!(stop_started, "Stop never looked up the cached client");
            assert!(
                retired_before_removal,
                "Stop left the client locked or usable while waiting for the cache"
            );
            assert!(
                !server
                    .telemetry_clients
                    .inner
                    .lock_or_panic()
                    .contains_key(&key)
            );

            retired_entry
        };
        assert!(client.lock_or_panic().is_none());

        // Restore the empty cache entry to deterministically exercise a lookup between
        // retirement and cache removal, before letting the delayed removal run again.
        server
            .telemetry_clients
            .inner
            .lock_or_panic()
            .insert(key.clone(), retired_entry);
        let next_instance = InstanceId::new("session", "next-runtime");
        let replacement = server.telemetry_clients.get_or_create(
            &key.0,
            &key.1,
            &next_instance,
            &RuntimeMetadata::new("php", "8.3", "1.0"),
            Config::default,
            Vec::new(),
        );
        assert!(!Arc::ptr_eq(&client, &replacement));
        assert!(replacement.lock_or_panic().is_some());
        server
            .telemetry_clients
            .remove_telemetry_client(&key.0, &key.1, &client);
        assert!(Arc::ptr_eq(
            &server.telemetry_clients.inner.lock_or_panic()[&key].client,
            &replacement,
        ));

        let mut next_handler = test_handler(server.clone());
        configure_session(&next_handler, next_instance, |_| {});
        set_test_application(&mut next_handler);
        let (next_stats_tx, next_stats_rx) = futures::channel::oneshot::channel();
        next_handler
            .enqueue_actions(vec![
                SidecarAction::Telemetry(TelemetryActions::AddConfig(Configuration {
                    name: "replacement-config".to_owned(),
                    value: Some("value".to_owned()),
                    origin: ConfigurationOrigin::Code,
                    config_id: None,
                    seq_id: None,
                })),
                SidecarAction::Telemetry(TelemetryActions::CollectStats(next_stats_tx)),
            ])
            .await;

        let stats = tokio::time::timeout(Duration::from_secs(5), stats_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stats.configurations_stored, 1);
        let next_stats = tokio::time::timeout(Duration::from_secs(5), next_stats_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next_stats.configurations_stored, 1);
    }

    /// Connections of the same instance (e.g. threads of one process) each hold their own
    /// application, so closing one of them must not drop the application of the others.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn cleanup_keeps_applications_of_other_connections_of_the_instance() {
        let server = SidecarServer::default();
        let instance_id = InstanceId::new("session", "runtime");
        let mut closing = test_handler(server.clone());
        let mut remaining = test_handler(server.clone());
        configure_session(&closing, instance_id.clone(), |_| {});
        configure_session(&remaining, instance_id, |_| {});
        closing
            .set_application(Some(test_application("closing-service")), 0)
            .await;
        remaining
            .set_application(Some(test_application("remaining-service")), 0)
            .await;
        assert_eq!(server.compute_stats().await.active_apps, 2);

        drop(closing);

        assert_eq!(
            remaining
                .application
                .app
                .as_ref()
                .map(|app| app.config.clone()),
            Some(test_application("remaining-service"))
        );
        assert_eq!(server.compute_stats().await.active_apps, 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn new_connection_config_drops_the_application_of_the_previous_session() {
        let mut handler = test_handler(SidecarServer::default());
        configure_session(&handler, InstanceId::new("session", "runtime"), |_| {});
        handler
            .set_application(Some(test_application("service")), 0)
            .await;
        assert!(handler.application.app.is_some());

        handler
            .set_connection_config(
                InstanceId::new("session", "child"),
                SessionConfig::for_test(),
            )
            .await;
        assert!(handler.application.app.is_none());
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn application_without_remote_config_is_kept_until_cleared() {
        let server = SidecarServer::default();
        let (local, _peer) = SeqpacketConn::socketpair().unwrap();
        // A live peer, so that the session has a target for remote config notifications.
        let conn = OwnedServerConn::from_async(
            local.into_async_conn().unwrap(),
            PeerCredentials {
                pid: std::process::id(),
                uid: 0,
                gid: 0,
            },
        );
        let mut handler = ConnectionSidecarHandler::new(server.clone(), conn);
        handler
            .set_connection_config(
                InstanceId::new("session", "runtime"),
                #[cfg(windows)]
                None,
                SessionConfig {
                    remote_config_enabled: false,
                    ..SessionConfig::for_test()
                },
            )
            .await;
        #[cfg(unix)]
        assert!(handler.session.load().unwrap().notify_target().is_some());

        handler
            .set_application(Some(test_application("svc")), 0)
            .await;
        {
            let slot = &handler.application;
            let app = slot.app.as_ref().expect("the application is kept");
            assert_eq!(app.config, test_application("svc"));
            assert!(!app.has_remote_config());
        }
        let stats = server.compute_stats().await;
        assert_eq!(stats.active_apps, 1);
        assert_eq!(stats.remote_config_clients, 0);

        handler.set_application(None, 0).await;
        assert!(handler.application.app.is_none());
        let stats = server.compute_stats().await;
        assert_eq!(stats.active_apps, 0);
        assert_eq!(stats.remote_config_clients, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[cfg_attr(miri, ignore = "requires native IPC sockets")]
    async fn signal_flush_preserves_normal_reply_accounting() {
        use super::super::blocking::SidecarTransport;
        use libdd_ipc::platform::PlatformHandle;
        use std::io::Read;

        let (client, server) = SeqpacketConn::socketpair().unwrap();
        let server = tokio::spawn(SidecarServer::default().accept_connection(server));
        tokio::task::spawn_blocking(move || {
            let mut transport = SidecarTransport::from(client);
            let sender = &mut transport.inner;
            let (mut receiver, completion) = std::io::pipe().unwrap();
            for _ in 0..18 {
                assert!(
                    sender
                        .channel
                        .try_send_set_test_session_token("test".to_owned())
                );
            }
            assert!(sender.channel.try_send_flush_signal(
                SidecarFlushOptions::default(),
                PlatformHandle::from(completion),
            ));
            assert_eq!(receiver.read(&mut [0]).unwrap(), 0);
            sender.channel.call_ping().unwrap();
            assert_eq!(sender.channel.0.outstanding(), 0);
            sender.channel.call_dump().unwrap();
        })
        .await
        .unwrap();
        // Socketpair peer-close detection differs by platform; this test owns the server task.
        server.abort();
        if let Err(error) = server.await {
            assert!(error.is_cancelled());
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[cfg_attr(miri, ignore = "requires native IPC sockets and inline assembly")]
    async fn raw_signal_flush_preserves_normal_reply_accounting() {
        use super::super::{blocking::SidecarTransport, signal_flush::SignalFlush};
        let (client, server) = SeqpacketConn::socketpair().unwrap();
        let server = tokio::spawn(SidecarServer::default().accept_connection(server));
        tokio::task::spawn_blocking(move || {
            let mut transport = SidecarTransport::from(client);
            let flush =
                SignalFlush::prepare(&mut transport, SidecarFlushOptions::default()).unwrap();
            let sender = &mut transport.inner;
            // Leave ordinary ACKs pending on the original connection when the raw request arrives.
            for _ in 0..18 {
                assert!(
                    sender
                        .channel
                        .try_send_set_test_session_token("test".to_owned())
                );
            }
            assert_eq!(unsafe { flush.run() }, 0);
            sender.channel.call_ping().unwrap();
            assert_eq!(sender.channel.0.outstanding(), 0);
            // A typed reply would fail to decode if the emergency request had left a stray ACK.
            sender.channel.call_dump().unwrap();
            drop(flush);
            drop(transport);
        })
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }

    fn ffe_context() -> FfeTelemetryContext {
        FfeTelemetryContext {
            service: "svc".to_owned(),
            env: "prod".to_owned(),
            version: "1".to_owned(),
        }
    }

    fn ffe_exposure(subject_id: &str) -> FfeExposure {
        FfeExposure {
            timestamp_ms: 123,
            flag_key: "flag".to_owned(),
            subject_id: subject_id.to_owned(),
            subject_attributes_json: "{}".to_owned(),
            allocation_key: "alloc".to_owned(),
            variant: "variant".to_owned(),
            serial_id: None,
            features_json: String::new(),
        }
    }

    fn ffe_metric() -> FfeEvaluationMetric {
        FfeEvaluationMetric {
            flag_key: "flag".to_owned(),
            variant: "variant".to_owned(),
            reason: "TARGETING_MATCH".to_owned(),
            error_type: None,
            allocation_key: Some("alloc".to_owned()),
        }
    }

    fn ffe_flag_evaluation_batch() -> FfeFlagEvaluationBatchV2 {
        FfeFlagEvaluationBatch {
            context: ffe_context(),
            flag_evaluations: vec![FfeFlagEvaluationEvent {
                timestamp: 123,
                flag: FlagKey {
                    key: "flag".to_owned(),
                },
                first_evaluation: 100,
                last_evaluation: 123,
                evaluation_count: 1,
                variant: None,
                allocation: None,
                targeting_rule: None,
                targeting_key: None,
                context: None,
                error: None,
                runtime_default_used: false,
                features: None,
                observe_full_evaluation_data: false,
                is_degraded: false,
                field_omissions: Default::default(),
            }],
        }
        .into()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[cfg_attr(miri, ignore)]
    async fn evp_transport_config_reaches_the_session_through_ipc() {
        let (server_connection, client) = SeqpacketConn::socketpair().expect("socketpair");
        let server_connection = OwnedServerConn::new(server_connection).expect("OwnedServerConn");
        let server = SidecarServer::default();
        let mut handler = ConnectionSidecarHandler::new(server.clone(), server_connection);
        let session = handler.session.clone();
        let server_task = tokio::spawn(async move {
            serve_sidecar_interface_connection(&mut handler).await;
        });

        let agent_endpoint = Endpoint::from_url("http://localhost:8126/".parse().unwrap());
        let direct_endpoint = Endpoint::from_url(
            "https://event-platform-intake.datadoghq.com/"
                .parse()
                .unwrap(),
        )
        .with_api_key("test-api-key");
        let mut sender = SidecarSender::new(SidecarInterfaceChannel::new(client));

        let producer = EvpProducerIdentity::new("dd-trace-rb", "3.0.0").unwrap();
        tokio::task::block_in_place(|| {
            sender.set_connection_config(
                InstanceId::new("session", "runtime"),
                #[cfg(windows)]
                None,
                SessionConfig::for_test(),
            );
            sender.set_session_evp_transport(
                EvpTransportConfigWithIdentity::new(
                    EvpTransportConfig::agent_only(
                        agent_endpoint.clone(),
                        evp_proxy::EVENT_PLATFORM_INTAKE_SUBDOMAIN,
                    ),
                    producer.clone(),
                )
                .unwrap(),
            );
            sender.ping().expect("Agent config IPC round trip");
        });
        let agent_transport = session
            .load()
            .expect("connection configured")
            .get_evp_transport(evp_proxy::EVENT_PLATFORM_INTAKE_SUBDOMAIN)
            .expect("Agent transport installed");
        assert_eq!(agent_transport.producer().origin(), "dd-trace-rb");

        let agentless_config = EvpTransportConfigWithIdentity::new(
            EvpTransportConfig {
                mode: EvpTransportMode::PreferLocalThenDirect,
                agent_endpoint,
                direct_endpoint: Some(direct_endpoint),
                intake_subdomain: evp_proxy::EVENT_PLATFORM_INTAKE_SUBDOMAIN.to_owned(),
            },
            producer,
        )
        .unwrap();
        tokio::task::block_in_place(|| {
            sender.max_outstanding = 0;
            sender.set_session_evp_transport(agentless_config.clone());
            sender.set_session_evp_transport(
                EvpTransportConfigWithIdentity::new(
                    EvpTransportConfig::agent_only(Endpoint::default(), "errors-intake"),
                    EvpProducerIdentity::new("dd-trace-rb", "4.0.0").unwrap(),
                )
                .unwrap(),
            );
            sender
                .ping()
                .expect("identity-bearing Agentless config IPC round trip");
        });
        let agentless_transport = session
            .load()
            .expect("connection configured")
            .get_evp_transport(evp_proxy::EVENT_PLATFORM_INTAKE_SUBDOMAIN)
            .expect("Agentless transport installed");
        assert_eq!(agentless_transport.producer().origin(), "dd-trace-rb");
        assert_eq!(agentless_transport.producer().version(), "3.0.0");
        let errors_transport = session
            .load()
            .expect("connection configured")
            .get_evp_transport("errors-intake")
            .expect("second target from the same batch installed");
        assert_eq!(errors_transport.producer().version(), "4.0.0");
        assert!(!agentless_transport.shares_route_state(&errors_transport));

        tokio::task::block_in_place(|| {
            sender.channel.send_request_blocking(
                &crate::service::sidecar_interface::SidecarInterfaceRequest::AddSessionEvpTransports {
                    configs: vec![agentless_config],
                },
            ).unwrap();
            sender.ping().expect("single-target update IPC round trip");
        });
        assert!(
            errors_transport.shares_route_state(
                &session
                    .load()
                    .expect("connection configured")
                    .get_evp_transport("errors-intake")
                    .expect("a batch must not remove targets it does not mention")
            )
        );

        for (runtime, preserve_state) in [("runtime", true), ("fork-child", false)] {
            tokio::task::block_in_place(|| {
                sender.set_connection_config(
                    InstanceId::new("session", runtime),
                    #[cfg(windows)]
                    None,
                    SessionConfig::for_test(),
                );
                sender.ping().expect("reconfiguration IPC round trip");
            });
            let current = session.load().expect("connection configured");
            for (target, previous) in [
                (
                    evp_proxy::EVENT_PLATFORM_INTAKE_SUBDOMAIN,
                    &agentless_transport,
                ),
                ("errors-intake", &errors_transport),
            ] {
                let replayed = current
                    .get_evp_transport(target)
                    .expect("explicit configuration replayed after reconfiguration");
                assert_eq!(replayed.producer(), previous.producer());
                assert_eq!(
                    replayed.shares_route_state(previous),
                    preserve_state,
                    "runtime {runtime}, target {target}"
                );
            }
        }

        // Windows receives inside block_in_place: abort cannot interrupt its
        // blocking pipe read. Close the client first so that read can finish.
        // macOS socketpairs do not report peer closure, so also cancel the
        // idle async server. Graceful completion may race with cancellation.
        drop(sender);
        server_task.abort();
        if let Err(error) = tokio::time::timeout(TokioDuration::from_secs(5), server_task)
            .await
            .expect("IPC server did not terminate after closing its client")
        {
            assert!(error.is_cancelled(), "server task panicked: {error}");
        }
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn flagevaluation_application_identity_is_bounded_before_copying() {
        let mut handler = test_handler(SidecarServer::default());
        for character in ["a", "é"] {
            for (length, attributed) in [(256, true), (257, false)] {
                let value = character.repeat(length);
                for (field, application) in [
                    ("service", test_application(&value)),
                    (
                        "env",
                        ApplicationConfig {
                            env_name: value.clone(),
                            ..test_application("svc")
                        },
                    ),
                    (
                        "version",
                        ApplicationConfig {
                            app_version: value.clone(),
                            ..test_application("svc")
                        },
                    ),
                ] {
                    let case = format!("{field} = {character:?} x {length}");
                    handler.set_application(Some(application.clone()), 0).await;
                    let mut batch = ffe_flag_evaluation_batch();
                    batch.context = FfeTelemetryContext::default();
                    handler.attach_flagevaluation_application(&mut batch);
                    let event_service = batch.flag_evaluations[0]
                        .event
                        .context
                        .as_ref()
                        .and_then(|context| context.dd.as_ref())
                        .map(|dd| dd.service.as_str());
                    if attributed {
                        let expected = FfeTelemetryContext {
                            service: application.service_name.clone(),
                            env: application.env_name.clone(),
                            version: application.app_version.clone(),
                        };
                        assert_eq!(batch.context, expected, "{case}: batch context");
                        assert_eq!(
                            event_service,
                            Some(application.service_name.as_str()),
                            "{case}: event service"
                        );
                    } else {
                        assert_eq!(
                            batch.context,
                            FfeTelemetryContext::default(),
                            "{case}: batch context"
                        );
                        assert!(
                            batch.flag_evaluations[0].event.context.is_none(),
                            "{case}: event context"
                        );
                    }
                }
            }
        }
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn flagevaluation_oversized_identity_preserves_counts_across_batches() {
        let http = MockServer::start_async().await;
        let output = http
            .mock_async(|when, then| {
                when.method(POST).path(EVP_FLAGEVALUATION_PATH).json_body(serde_json::json!({
                "context": {},
                "flagEvaluations": [{"timestamp": 123, "flag": {"key": "flag"},
                    "first_evaluation": 100, "last_evaluation": 123, "evaluation_count": 32}]
            }));
                then.status(202);
            })
            .await;
        let mut handler = test_handler(SidecarServer::default());
        configure_session(&handler, InstanceId::new("session", "runtime"), |session| {
            set_trace_endpoint(session, http.url("/"));
        });
        handler
            .set_application(Some(test_application(&"s".repeat(257))), 0)
            .await;
        let mut batch = ffe_flag_evaluation_batch();
        batch.context = FfeTelemetryContext::default();
        let mut large_batch = batch.clone();
        large_batch.flag_evaluations = vec![batch.flag_evaluations[0].clone(); 16];
        handler
            .enqueue_actions(vec![SidecarAction::FfeFlagEvaluationBatch(large_batch)])
            .await;
        for _ in 0..16 {
            handler
                .enqueue_actions(vec![SidecarAction::FfeFlagEvaluationBatch(batch.clone())])
                .await;
        }
        handler
            .flush(SidecarFlushOptions {
                flag_evaluations: true,
                ..Default::default()
            })
            .await;
        output.assert_calls_async(1).await;
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn flagevaluation_fill_skips_degraded_rows_and_replaces_empty_service() {
        let mut handler = test_handler(SidecarServer::default());
        handler
            .set_application(Some(test_application("checkout")), 0)
            .await;
        let mut batch = ffe_flag_evaluation_batch();
        batch.context = FfeTelemetryContext::default();
        let mut degraded = batch.flag_evaluations[0].clone();
        degraded.event.is_degraded = true;
        batch.flag_evaluations[0].event.context = Some(FlagEvalEventContext {
            evaluation: None,
            dd: Some(ContextDD {
                service: String::new(),
            }),
        });
        batch.flag_evaluations.push(degraded);
        handler.attach_flagevaluation_application(&mut batch);
        // Check before normalization, which also clears degraded context.
        assert!(batch.flag_evaluations[1].event.context.is_none());
        assert_eq!(
            batch.flag_evaluations[0]
                .event
                .context
                .as_ref()
                .unwrap()
                .dd
                .as_ref()
                .unwrap()
                .service,
            "checkout",
        );
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn flagevaluation_empty_application_service_only_attributes_the_batch() {
        let http = MockServer::start_async().await;
        let output = http
            .mock_async(|when, then| {
                when.method(POST)
                    .path(EVP_FLAGEVALUATION_PATH)
                    .json_body(serde_json::json!({
                        "context": {"env": "prod"},
                        "flagEvaluations": [{"timestamp": 123, "flag": {"key": "flag"},
                            "first_evaluation": 100, "last_evaluation": 123, "evaluation_count": 2}]
                    }));
                then.status(202);
            })
            .await;
        let mut handler = test_handler(SidecarServer::default());
        configure_session(&handler, InstanceId::new("session", "runtime"), |session| {
            set_trace_endpoint(session, http.url("/"));
        });
        handler
            .set_application(
                Some(ApplicationConfig {
                    env_name: "prod".into(),
                    ..test_application("")
                }),
                0,
            )
            .await;
        for context in [
            FfeTelemetryContext::default(),
            FfeTelemetryContext {
                env: "prod".into(),
                ..Default::default()
            },
        ] {
            let mut batch = ffe_flag_evaluation_batch();
            batch.context = context;
            handler
                .enqueue_actions(vec![SidecarAction::FfeFlagEvaluationBatch(batch)])
                .await;
        }
        handler
            .flush(SidecarFlushOptions {
                flag_evaluations: true,
                ..Default::default()
            })
            .await;
        output.assert_calls_async(1).await;
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn flagevaluation_keeps_evaluation_time_environment_across_configuration_switch() {
        let http = MockServer::start_async().await;
        let output = http
            .mock_async(|when, then| {
                when.method(POST)
                    .path(EVP_FLAGEVALUATION_PATH)
                    .body_includes(r#""environment":{"id":"env-a","name":"A"}"#)
                    .body_includes(r#""environment":{"id":"env-b","name":"B"}"#);
                then.status(202);
            })
            .await;
        let mut handler = test_handler(SidecarServer::default());
        configure_session(&handler, InstanceId::new("session", "runtime"), |session| {
            set_trace_endpoint(session, http.url("/"));
        });
        // Application attribution rewrites the batch context; it must leave identity alone.
        handler
            .set_application(Some(test_application("checkout")), 0)
            .await;
        for (id, name) in [("env-a", "A"), ("env-b", "B")] {
            let mut batch = ffe_flag_evaluation_batch();
            batch.context = FfeTelemetryContext::default();
            batch.flag_evaluations[0].environment = Some(FlagEvaluationEnvironment {
                id: id.to_owned(),
                name: name.to_owned(),
            });
            handler
                .enqueue_actions(vec![SidecarAction::FfeFlagEvaluationBatch(batch)])
                .await;
        }
        handler
            .flush(SidecarFlushOptions {
                flag_evaluations: true,
                ..Default::default()
            })
            .await;
        output.assert_calls_async(1).await;
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn flagevaluation_for_explicit_service_is_not_attributed_to_the_connection() {
        let http = MockServer::start_async().await;
        let output = http
            .mock_async(|when, then| {
                when.method(POST)
                    .path(EVP_FLAGEVALUATION_PATH)
                    .json_body(serde_json::json!({
                        "context": {},
                        "flagEvaluations": [{"timestamp": 123, "flag": {"key": "flag"},
                            "first_evaluation": 100, "last_evaluation": 123, "evaluation_count": 1}]
                    }));
                then.status(202);
            })
            .await;
        let mut handler = test_handler(SidecarServer::default());
        configure_session(&handler, InstanceId::new("session", "runtime"), |session| {
            set_trace_endpoint(session, http.url("/"));
        });
        handler
            .set_application(Some(test_application("checkout")), 0)
            .await;
        let mut batch = ffe_flag_evaluation_batch();
        batch.context = FfeTelemetryContext::default();
        handler
            .enqueue_actions_for_service(
                "billing".into(),
                "staging".into(),
                vec![SidecarAction::FfeFlagEvaluationBatch(batch)],
            )
            .await;
        handler
            .flush(SidecarFlushOptions {
                flag_evaluations: true,
                ..Default::default()
            })
            .await;
        output.assert_calls_async(1).await;
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn flagevaluation_application_identity_is_snapshotted_before_coalescing() {
        let http = MockServer::start_async().await;
        let identities = [
            ("unknown-service", "none", ""),
            ("checkout", "prod", "1"),
            ("checkout", "staging", "1"),
            ("checkout", "staging", "2"),
            ("another-connection", "prod", "1"),
            ("", "", ""),
        ];
        let mut outputs = Vec::new();
        for (service, env, version) in identities {
            let mut context = serde_json::json!({});
            for (key, value) in [("service", service), ("env", env), ("version", version)] {
                if !value.is_empty() {
                    context[key] = value.into();
                }
            }
            let mut row = serde_json::json!({
                "timestamp": 123, "flag": {"key": "flag"},
                "first_evaluation": 100, "last_evaluation": 123,
                "evaluation_count": if service.is_empty() { 2 } else { 1 },
            });
            if !service.is_empty() {
                row["context"] = serde_json::json!({"dd": {"service": service}});
            }
            outputs.push(
                http.mock_async(|when, then| {
                    when.method(POST).path(EVP_FLAGEVALUATION_PATH).json_body(
                        serde_json::json!({"context": context, "flagEvaluations": [row]}),
                    );
                    then.status(202);
                })
                .await,
            );
        }
        let server = SidecarServer::default();
        let mut handler = test_handler(server.clone());
        let mut other = test_handler(server);
        for (handler, runtime) in [(&handler, "one"), (&other, "two")] {
            configure_session(handler, InstanceId::new("session", runtime), |session| {
                set_trace_endpoint(session, http.url("/"));
            });
        }
        let mut batch = ffe_flag_evaluation_batch();
        batch.context = FfeTelemetryContext::default();
        // Keep evaluations without an application, but never reuse a cleared application.
        handler
            .enqueue_actions(vec![SidecarAction::FfeFlagEvaluationBatch(batch.clone())])
            .await;
        for (service, env, version) in &identities[..4] {
            handler
                .set_application(
                    Some(ApplicationConfig {
                        env_name: (*env).into(),
                        app_version: (*version).into(),
                        ..test_application(service)
                    }),
                    0,
                )
                .await;
            handler
                .enqueue_actions(vec![SidecarAction::FfeFlagEvaluationBatch(batch.clone())])
                .await;
        }
        other
            .set_application(
                Some(ApplicationConfig {
                    env_name: "prod".into(),
                    app_version: "1".into(),
                    ..test_application("another-connection")
                }),
                0,
            )
            .await;
        other
            .enqueue_actions(vec![SidecarAction::FfeFlagEvaluationBatch(batch.clone())])
            .await;
        handler.set_application(None, 0).await;
        handler
            .enqueue_actions(vec![SidecarAction::FfeFlagEvaluationBatch(batch)])
            .await;
        // No awaits above yield to the timer: all applications share one pending coalescer.
        handler
            .flush(SidecarFlushOptions {
                flag_evaluations: true,
                ..SidecarFlushOptions::default()
            })
            .await;
        for output in outputs {
            output.assert_calls_async(1).await;
        }
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn flagevaluation_explicit_context_is_not_filled_or_overwritten() {
        let http = MockServer::start_async().await;
        let mut handler = test_handler(SidecarServer::default());
        configure_session(&handler, InstanceId::new("session", "runtime"), |session| {
            set_trace_endpoint(session, http.url("/"));
        });
        handler
            .set_application(Some(test_application("connection-service")), 0)
            .await;
        for context in [
            ffe_context(),
            FfeTelemetryContext {
                service: "explicit-service".into(),
                ..Default::default()
            },
            FfeTelemetryContext {
                env: "explicit-env".into(),
                ..Default::default()
            },
            FfeTelemetryContext {
                version: "explicit-version".into(),
                ..Default::default()
            },
        ] {
            let mut expected = serde_json::json!({});
            for (key, value) in [
                ("service", &context.service),
                ("env", &context.env),
                ("version", &context.version),
            ] {
                if !value.is_empty() {
                    expected[key] = value.clone().into();
                }
            }
            let output = http
                .mock_async(|when, then| {
                    when.method(POST).path(EVP_FLAGEVALUATION_PATH).json_body(serde_json::json!({
                    "context": expected,
                    "flagEvaluations": [{"timestamp": 123, "flag": {"key": "flag"},
                        "first_evaluation": 100, "last_evaluation": 123, "evaluation_count": 1}]
                }));
                    then.status(202);
                })
                .await;
            let mut batch = ffe_flag_evaluation_batch();
            batch.context = context;
            handler
                .enqueue_actions(vec![SidecarAction::FfeFlagEvaluationBatch(batch)])
                .await;
            handler
                .flush(SidecarFlushOptions {
                    flag_evaluations: true,
                    ..Default::default()
                })
                .await;
            output.assert_calls_async(1).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[cfg_attr(miri, ignore)]
    async fn flagevaluation_uses_pending_application_replayed_after_reconnect() {
        let http = MockServer::start_async().await;
        let output = http
            .mock_async(|when, then| {
                when.method(POST)
                    .path(EVP_FLAGEVALUATION_PATH)
                    .header("DD-EVP-ORIGIN", "dd-trace-php")
                    .header("DD-EVP-ORIGIN-VERSION", "1.0")
                    .json_body(serde_json::json!({
                        "context": {"service": "pending-service", "env": "prod", "version": "2"},
                        "flagEvaluations": [{"timestamp": 123, "flag": {"key": "flag"},
                            "first_evaluation": 100, "last_evaluation": 123, "evaluation_count": 1,
                            "context": {"dd": {"service": "pending-service"}}}]
                    }));
                then.status(202);
            })
            .await;
        let (local, client) = SeqpacketConn::socketpair().unwrap();
        let mut handler = ConnectionSidecarHandler::new(
            SidecarServer::default(),
            OwnedServerConn::new(local).unwrap(),
        );
        let task =
            tokio::spawn(async move { serve_sidecar_interface_connection(&mut handler).await });
        tokio::task::block_in_place(|| {
            let (old_client, _old_peer) = SeqpacketConn::socketpair().unwrap();
            let mut previous = SidecarSender::new(SidecarInterfaceChannel::new(old_client));
            previous.set_connection_config(
                InstanceId::new("session", "runtime"),
                #[cfg(windows)]
                None,
                SessionConfig::for_test(),
            );
            previous.set_session_evp_transport(
                EvpTransportConfigWithIdentity::new(
                    EvpTransportConfig::agent_only(
                        Endpoint::from_url(http.url("/").parse().unwrap()),
                        evp_proxy::EVENT_PLATFORM_INTAKE_SUBDOMAIN,
                    ),
                    EvpProducerIdentity::new("dd-trace-php", "1.0").unwrap(),
                )
                .unwrap(),
            );
            previous.set_application(Some(test_application("old-service")), 0);
            // Hold the application change in the normal sender's pending state.
            previous.max_outstanding = 0;
            previous.set_application(
                Some(ApplicationConfig {
                    env_name: "prod".into(),
                    app_version: "2".into(),
                    ..test_application("pending-service")
                }),
                0,
            );
            let mut sender = SidecarSender::new(SidecarInterfaceChannel::new(client));
            sender.adopt_state(previous);
            sender.max_outstanding = 100;
            let mut batch = ffe_flag_evaluation_batch();
            batch.context = FfeTelemetryContext::default();
            let request =
                crate::service::sidecar_interface::SidecarInterfaceRequest::EnqueueActions {
                    actions: vec![SidecarAction::FfeFlagEvaluationBatch(batch)],
                };
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                match sender.send_actions(&request) {
                    Ok(()) => break,
                    // Windows may still be completing a replayed state message's pipe write.
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && std::time::Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    result => result.expect("evaluation submission after state replay"),
                }
            }
            sender
                .flush(SidecarFlushOptions {
                    flag_evaluations: true,
                    ..Default::default()
                })
                .unwrap();
            sender.ping().unwrap();
        });
        output.assert_calls_async(1).await;
        task.abort();
        if let Err(error) = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
        {
            assert!(error.is_cancelled(), "IPC server task panicked: {error}");
        }
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn ffe_exposure_actions_dispatch_without_registered_application() {
        let http_server = MockServer::start_async().await;
        let exposures_mock = http_server
            .mock_async(|when, then| {
                when.method(POST)
                    .path(ffe_exposures_flusher::EVP_EXPOSURES_PATH);
                then.status(202);
            })
            .await;

        let mut handler = test_handler(SidecarServer::default());
        configure_session(&handler, InstanceId::new("session", "runtime"), |session| {
            set_trace_endpoint(session, http_server.url("/"));
        });

        assert!(handler.application.app.is_none());

        handler
            .enqueue_actions(vec![SidecarAction::FfeExposureBatch(FfeExposureBatch {
                context: ffe_context(),
                exposures: vec![ffe_exposure("user")],
            })])
            .await;

        for _ in 0..100 {
            if exposures_mock.calls_async().await == 1 {
                break;
            }
            sleep(TokioDuration::from_millis(10)).await;
        }

        exposures_mock.assert_async().await;
        assert!(handler.application.app.is_none());
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn ffe_metric_actions_dispatch_without_registered_application() {
        let http_server = MockServer::start_async().await;
        let test_session_token = "ffe/evaluation_metrics_sidecar";
        let metrics_mock = http_server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/v1/metrics")
                    .header("x-datadog-test-session-token", test_session_token);
                then.status(202);
            })
            .await;

        let mut handler = test_handler(SidecarServer::default());
        configure_session(&handler, InstanceId::new("session", "runtime"), |session| {
            let mut otlp_endpoint =
                Endpoint::from_url(http_server.url("/v1/metrics").parse().unwrap());
            otlp_endpoint.set_test_token(Some(test_session_token.into()));
            session.otlp_metrics_endpoint = Some(otlp_endpoint);
        });

        assert!(handler.application.app.is_none());

        handler
            .enqueue_actions(vec![SidecarAction::FfeEvaluationMetrics {
                context: ffe_context(),
                metrics: vec![ffe_metric()],
            }])
            .await;

        for _ in 0..100 {
            if metrics_mock.calls_async().await == 1 {
                break;
            }
            sleep(TokioDuration::from_millis(10)).await;
        }

        metrics_mock.assert_async().await;
        assert!(handler.application.app.is_none());
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn mixed_flag_evaluation_and_telemetry_actions_reach_their_consumers() {
        let http_server = MockServer::start_async().await;
        let evaluations = http_server
            .mock_async(|when, then| {
                when.method(POST).path(EVP_FLAGEVALUATION_PATH);
                then.status(202);
            })
            .await;
        let mut handler = test_handler(SidecarServer::default());
        configure_session(
            &handler,
            InstanceId::new("mixed-ffe-session", "runtime"),
            |session| set_trace_endpoint(session, http_server.url("/")),
        );
        set_test_application(&mut handler);
        let (before_tx, before_rx) = futures::channel::oneshot::channel();
        let (after_tx, after_rx) = futures::channel::oneshot::channel();
        handler
            .enqueue_actions(vec![
                SidecarAction::Telemetry(TelemetryActions::CollectStats(before_tx)),
                SidecarAction::FfeFlagEvaluationBatch(ffe_flag_evaluation_batch()),
                SidecarAction::Telemetry(TelemetryActions::CollectStats(after_tx)),
            ])
            .await;
        // Neither neighboring action may be dropped or routed to the FFE coalescer.
        tokio::time::timeout(TokioDuration::from_secs(5), async {
            before_rx.await.unwrap();
            after_rx.await.unwrap();
        })
        .await
        .unwrap();
        handler
            .flush(SidecarFlushOptions {
                flag_evaluations: true,
                ..SidecarFlushOptions::default()
            })
            .await;
        evaluations.assert_calls_async(1).await;
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn flush_options_control_ffe_flag_evaluations() {
        let http_server = MockServer::start_async().await;
        let flag_evaluations_mock = http_server
            .mock_async(|when, then| {
                when.method(POST).path(EVP_FLAGEVALUATION_PATH);
                then.status(202);
            })
            .await;

        let mut handler = test_handler(SidecarServer::default());
        configure_session(&handler, InstanceId::new("session", "runtime"), |session| {
            set_trace_endpoint(session, http_server.url("/"));
            session.tracer_config.tracer_version = "9.9.9".to_owned();
        });

        handler
            .enqueue_actions(vec![SidecarAction::FfeFlagEvaluationBatch(
                ffe_flag_evaluation_batch(),
            )])
            .await;

        handler.flush(SidecarFlushOptions::default()).await;
        sleep(TokioDuration::from_millis(50)).await;
        assert_eq!(flag_evaluations_mock.calls_async().await, 0);

        handler
            .flush(SidecarFlushOptions {
                flag_evaluations: true,
                ..SidecarFlushOptions::default()
            })
            .await;

        flag_evaluations_mock.assert_calls_async(1).await;
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn explicitly_configured_transport_is_shared_by_both_flag_writers() {
        let http_server = MockServer::start_async().await;
        let discovery = http_server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET).path("/info");
                then.status(200).json_body(serde_json::json!({
                    "endpoints": ["/evp_proxy/v4"],
                    "evp_proxy_allowed_headers": ["DD-EVP-ORIGIN", "DD-EVP-ORIGIN-VERSION"]
                }));
            })
            .await;
        let exposures = http_server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/evp_proxy/v4/api/v2/exposures")
                    .header("DD-EVP-ORIGIN", "dd-trace-rb")
                    .header("DD-EVP-ORIGIN-VERSION", "3.0.0")
                    .header("X-Datadog-EVP-Subdomain", "event-platform-intake")
                    .header_missing("DD-API-KEY");
                then.status(202);
            })
            .await;
        let evaluations = http_server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/evp_proxy/v4/api/v2/flagevaluation")
                    .header("DD-EVP-ORIGIN", "dd-trace-rb")
                    .header("DD-EVP-ORIGIN-VERSION", "3.0.0")
                    .header("X-Datadog-EVP-Subdomain", "event-platform-intake")
                    .header_missing("DD-API-KEY");
                then.status(202);
            })
            .await;

        let mut handler = test_handler(SidecarServer::default());
        let endpoint = Endpoint::from_url(http_server.url("/").parse().unwrap());
        configure_session(&handler, InstanceId::new("session", "runtime"), |session| {
            session
                .tracer_config
                .set_endpoint(endpoint.clone())
                .unwrap();
            // Explicit producer metadata, not the legacy trace metadata, owns both writers.
            session.tracer_config.language = "python".to_owned();
            session.tracer_config.tracer_version = "9.9.9".to_owned();
            session
                .add_evp_transport(
                    EvpTransportConfigWithIdentity::new(
                        EvpTransportConfig::prefer_local_then_direct(
                            endpoint,
                            None,
                            evp_proxy::EVENT_PLATFORM_INTAKE_SUBDOMAIN,
                        ),
                        EvpProducerIdentity::new("dd-trace-rb", "3.0.0").unwrap(),
                    )
                    .unwrap(),
                )
                .unwrap();
        });
        handler
            .enqueue_actions(vec![
                SidecarAction::FfeExposureBatch(FfeExposureBatch {
                    context: ffe_context(),
                    exposures: vec![ffe_exposure("user")],
                }),
                SidecarAction::FfeFlagEvaluationBatch(ffe_flag_evaluation_batch()),
            ])
            .await;
        handler
            .flush(SidecarFlushOptions {
                flag_evaluations: true,
                ..SidecarFlushOptions::default()
            })
            .await;
        for _ in 0..100 {
            if exposures.calls_async().await == 1 {
                break;
            }
            sleep(TokioDuration::from_millis(10)).await;
        }
        exposures.assert_calls_async(1).await;
        evaluations.assert_calls_async(1).await;
        discovery.assert_calls_async(1).await;
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn flag_evaluations_use_originating_tracer_identity() {
        let http_server = MockServer::start_async().await;
        let flag_evaluations_mock = http_server
            .mock_async(|when, then| {
                when.method(POST)
                    .path(EVP_FLAGEVALUATION_PATH)
                    .header("DD-EVP-ORIGIN", "dd-trace-py")
                    .header("DD-EVP-ORIGIN-VERSION", "9.9.9");
                then.status(202);
            })
            .await;

        let mut handler = test_handler(SidecarServer::default());
        configure_session(&handler, InstanceId::new("session", "runtime"), |session| {
            set_trace_endpoint(session, http_server.url("/"));
            session.tracer_config.language = "python".to_owned();
            session.tracer_config.tracer_version = "9.9.9".to_owned();
        });

        handler
            .enqueue_actions(vec![SidecarAction::FfeFlagEvaluationBatch(
                ffe_flag_evaluation_batch(),
            )])
            .await;
        handler
            .flush(SidecarFlushOptions {
                flag_evaluations: true,
                ..SidecarFlushOptions::default()
            })
            .await;

        flag_evaluations_mock.assert_calls_async(1).await;
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn flag_evaluations_omit_origin_when_tracer_language_is_blank() {
        let http_server = MockServer::start_async().await;
        let flag_evaluations_mock = http_server
            .mock_async(|when, then| {
                when.method(POST)
                    .path(EVP_FLAGEVALUATION_PATH)
                    .header_missing("DD-EVP-ORIGIN")
                    .header("DD-EVP-ORIGIN-VERSION", "9.9.9");
                then.status(202);
            })
            .await;

        let mut handler = test_handler(SidecarServer::default());
        configure_session(&handler, InstanceId::new("session", "runtime"), |session| {
            set_trace_endpoint(session, http_server.url("/"));
            session.tracer_config.language = " \t".to_owned();
            session.tracer_config.tracer_version = "9.9.9".to_owned();
        });

        handler
            .enqueue_actions(vec![SidecarAction::FfeFlagEvaluationBatch(
                ffe_flag_evaluation_batch(),
            )])
            .await;
        handler
            .flush(SidecarFlushOptions {
                flag_evaluations: true,
                ..SidecarFlushOptions::default()
            })
            .await;

        flag_evaluations_mock.assert_calls_async(1).await;
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn registered_sdk_without_ffe_actions_does_not_emit_ffe_telemetry() {
        let http_server = MockServer::start_async().await;
        let exposures_mock = http_server
            .mock_async(|when, then| {
                when.method(POST)
                    .path(ffe_exposures_flusher::EVP_EXPOSURES_PATH);
                then.status(202);
            })
            .await;
        let metrics_mock = http_server
            .mock_async(|when, then| {
                when.method(POST).path("/v1/metrics");
                then.status(202);
            })
            .await;

        let mut handler = test_handler(SidecarServer::default());
        configure_session(&handler, InstanceId::new("session", "runtime"), |session| {
            set_trace_endpoint(session, http_server.url("/"));
        });
        set_test_application(&mut handler);

        assert!(handler.application.app.is_some());

        handler.enqueue_actions(Vec::new()).await;

        sleep(TokioDuration::from_millis(50)).await;

        assert_eq!(exposures_mock.calls_async().await, 0);
        assert_eq!(metrics_mock.calls_async().await, 0);
    }

    fn sample_v1_trace_payload_bytes() -> Vec<u8> {
        sample_v1_trace_payload_bytes_with("svc", Default::default())
    }

    fn sample_v1_trace_payload_bytes_with(
        service: &str,
        span_events: libdd_trace_utils::span::v1::ThinVec<
            libdd_trace_utils::span::v1::SpanEventBytes,
        >,
    ) -> Vec<u8> {
        use libdd_tinybytes::BytesString;
        use libdd_trace_utils::msgpack_encoder::v1::to_vec_from_v1;
        use libdd_trace_utils::span::v1::{
            AttributeValue, Span as V1Span, TraceChunkBytes, TracerPayloadBytes,
        };

        fn bs(s: &str) -> BytesString {
            BytesString::from_slice(s.as_bytes()).expect("test string must fit in BytesString")
        }

        let span = V1Span {
            service: bs(service),
            name: bs("GET /users"),
            resource: bs("/users"),
            span_id: 42,
            start: 1_700_000_000_000,
            duration: 1_500,
            // The tracer marks top-level spans itself.
            attributes: vec![(bs("_dd.top_level"), AttributeValue::Float(1.0))].into(),
            span_events,
            ..Default::default()
        };

        let chunk = TraceChunkBytes {
            trace_id: [1u8; 16],
            spans: vec![span],
            ..Default::default()
        };

        let payload = TracerPayloadBytes {
            language_name: bs("rust"),
            language_version: bs("1.87"),
            tracer_version: bs("9.9.9"),
            chunks: vec![chunk],
            ..Default::default()
        };

        to_vec_from_v1(&payload)
    }

    /// Mocks `/info` advertising `endpoints` and returns its agent info, for the session to hold
    /// as `set_connection_config` does. The send path peeks non-blockingly, so the info is resolved
    /// before returning.
    async fn prime_agent_info(
        http_server: &MockServer,
        server: &SidecarServer,
        endpoints: &[&str],
    ) -> AgentInfoGuard {
        prime_agent_info_body(
            http_server,
            server,
            serde_json::json!({ "endpoints": endpoints }),
        )
        .await
    }

    /// [`prime_agent_info`] with a whole `/info` body.
    async fn prime_agent_info_body(
        http_server: &MockServer,
        server: &SidecarServer,
        body: serde_json::Value,
    ) -> AgentInfoGuard {
        let body = body.to_string();
        http_server
            .mock_async(|when, then| {
                when.path("/info");
                then.status(200)
                    .header("content-type", "application/json")
                    .header("datadog-agent-state", "state-hash-1")
                    .body(body);
            })
            .await;
        let endpoint = Endpoint::from_url(http_server.url("/").parse().unwrap());
        let guard = server.agent_infos.query_for(endpoint);
        // Await the initial fetch so the cached future is resolved by the time we send.
        guard.get().await;
        guard
    }

    /// When the agent advertises `/v1.0/traces`, `send_trace_v1_bytes` routes V1 to that endpoint,
    /// and `lang_interpreter`/`lang_vendor` (absent from the V1 payload model) survive as headers
    /// alongside the payload-carried `lang`/`lang_version`/`tracer_version` (see `send_trace_v1`).
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn send_trace_v1_bytes_routes_to_v1_endpoint_when_agent_advertises_v1() {
        let http_server = MockServer::start_async().await;
        let v1_mock = http_server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/v1.0/traces")
                    .header("datadog-meta-lang-interpreter", "cpython")
                    .header("datadog-meta-lang-interpreter-vendor", "cpython-vendor")
                    .header("datadog-meta-lang", "rust")
                    .header("datadog-meta-lang-version", "1.87")
                    .header("datadog-meta-tracer-version", "9.9.9")
                    // Top-level spans are marked with the tracer key on the V1 path.
                    .header("datadog-client-computed-top-level", "true")
                    .body_includes("_dd.top_level")
                    .body_excludes("_top_level");
                then.status(200);
            })
            .await;
        let v04_mock = http_server
            .mock_async(|when, then| {
                when.method(POST).path("/v0.4/traces");
                then.status(200);
            })
            .await;

        let mut handler = test_handler(SidecarServer::default());
        let agent_info = prime_agent_info(
            &http_server,
            &handler.server,
            &["/v0.4/traces", "/v1.0/traces"],
        )
        .await;
        configure_session(&handler, InstanceId::new("session", "runtime"), |session| {
            set_trace_endpoint(session, http_server.url("/"));
            session.set_agent_info(agent_info);
        });

        handler
            .send_trace_v1_bytes(
                sample_v1_trace_payload_bytes(),
                TracerGenericTags {
                    client_computed_top_level: true,
                    ..Default::default()
                },
                "cpython".to_owned(),
                "cpython-vendor".to_owned(),
            )
            .await;

        handler.server.trace_flusher.join().await.unwrap();

        v1_mock.assert_async().await;
        assert_eq!(v04_mock.calls_async().await, 0);
    }

    /// Agentless V1 payloads skip the agent, so the sidecar normalizes them; agent-bound payloads
    /// are left for the agent to normalize.
    #[tokio::test(flavor = "current_thread")]
    #[cfg_attr(miri, ignore)]
    async fn send_trace_v1_bytes_normalizes_only_agentless_payloads() {
        for agentless in [true, false] {
            let http_server = MockServer::start_async().await;
            let path = if agentless {
                "/api/v0.2/traces"
            } else {
                "/v1.0/traces"
            };
            let normalized = http_server
                .mock_async(|when, then| {
                    when.method(POST)
                        .path(path)
                        .body_includes("unnamed-rust-service");
                    then.status(200);
                })
                .await;
            let unnormalized = http_server
                .mock_async(|when, then| {
                    when.method(POST)
                        .path(path)
                        .body_excludes("unnamed-rust-service");
                    then.status(200);
                })
                .await;

            let mut handler = test_handler(SidecarServer::default());
            let agent_info = prime_agent_info(
                &http_server,
                &handler.server,
                &["/v0.4/traces", "/v1.0/traces"],
            )
            .await;
            configure_session(&handler, InstanceId::new("session", "runtime"), |session| {
                let mut endpoint = Endpoint::from_url(http_server.url("/").parse().unwrap());
                endpoint.set_api_key(agentless.then(|| "api-key".into()));
                session.tracer_config.set_endpoint(endpoint).unwrap();
                session.set_agent_info(agent_info);
            });

            handler
                .send_trace_v1_bytes(
                    sample_v1_trace_payload_bytes_with("", Default::default()),
                    TracerGenericTags {
                        client_computed_top_level: true,
                        ..Default::default()
                    },
                    "cpython".to_owned(),
                    "cpython-vendor".to_owned(),
                )
                .await;
            sleep(TokioDuration::from_millis(50)).await;
            handler.server.trace_flusher.join().await.unwrap();

            assert_eq!(normalized.calls_async().await, usize::from(agentless));
            assert_eq!(unnormalized.calls_async().await, usize::from(!agentless));
        }
    }

    /// When the agent does not advertise `/v1.0/traces`, `send_trace_v1_bytes` downgrades to v0.4
    /// and sends to `/v0.4/traces` instead, so old agents keep receiving traces.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn send_trace_v1_bytes_downgrades_to_v04_when_agent_lacks_v1() {
        let http_server = MockServer::start_async().await;
        let v1_mock = http_server
            .mock_async(|when, then| {
                when.method(POST).path("/v1.0/traces");
                then.status(200);
            })
            .await;
        let v04_mock = http_server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/v0.4/traces")
                    .header("datadog-meta-lang-interpreter", "cpython")
                    .header("datadog-meta-lang-interpreter-vendor", "cpython-vendor")
                    .header("datadog-meta-lang", "rust")
                    .header("datadog-meta-lang-version", "1.87")
                    .header("datadog-meta-tracer-version", "9.9.9")
                    // The downgrade keeps the tracer's own top-level marks and header.
                    .header_missing("datadog-client-computed-top-level")
                    .body_includes("_dd.top_level");
                then.status(200);
            })
            .await;

        let mut handler = test_handler(SidecarServer::default());
        let agent_info = prime_agent_info(&http_server, &handler.server, &["/v0.4/traces"]).await;
        configure_session(&handler, InstanceId::new("session", "runtime"), |session| {
            set_trace_endpoint(session, http_server.url("/"));
            session.set_agent_info(agent_info);
        });

        handler
            .send_trace_v1_bytes(
                sample_v1_trace_payload_bytes(),
                TracerGenericTags::default(),
                "cpython".to_owned(),
                "cpython-vendor".to_owned(),
            )
            .await;

        sleep(TokioDuration::from_millis(50)).await;
        handler.server.trace_flusher.join().await.unwrap();

        v04_mock.assert_async().await;
        assert_eq!(v1_mock.calls_async().await, 0);
    }

    /// `force_v04` (`DD_TRACE_AGENT_PROTOCOL_VERSION=0.4`) downgrades even when the agent
    /// advertises `/v1.0/traces`.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn send_trace_v1_bytes_downgrades_to_v04_when_forced() {
        let http_server = MockServer::start_async().await;
        let v1_mock = http_server
            .mock_async(|when, then| {
                when.method(POST).path("/v1.0/traces");
                then.status(200);
            })
            .await;
        let v04_mock = http_server
            .mock_async(|when, then| {
                when.method(POST).path("/v0.4/traces");
                then.status(200);
            })
            .await;

        let mut handler = test_handler(SidecarServer::default());
        let agent_info = prime_agent_info(
            &http_server,
            &handler.server,
            &["/v0.4/traces", "/v1.0/traces"],
        )
        .await;
        configure_session(&handler, InstanceId::new("session", "runtime"), |session| {
            set_trace_endpoint(session, http_server.url("/"));
            session.tracer_config.force_v04 = true;
            session.set_agent_info(agent_info);
        });

        handler
            .send_trace_v1_bytes(
                sample_v1_trace_payload_bytes(),
                TracerGenericTags::default(),
                "cpython".to_owned(),
                "cpython-vendor".to_owned(),
            )
            .await;

        sleep(TokioDuration::from_millis(50)).await;
        handler.server.trace_flusher.join().await.unwrap();

        v04_mock.assert_async().await;
        assert_eq!(v1_mock.calls_async().await, 0);
    }

    /// The first trace after `set_connection_config` goes out as V1 once the session's `/info`
    /// fetch has resolved: the send path reads the session's agent info rather than starting a
    /// separate fetcher keyed by the `/v0.4/traces` endpoint.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn first_send_after_connection_config_uses_v1() {
        let http_server = MockServer::start_async().await;
        let info_mock = http_server
            .mock_async(|when, then| {
                when.path("/info");
                then.status(200)
                    .header("content-type", "application/json")
                    .header("datadog-agent-state", "state-hash-1")
                    .body(r#"{"endpoints":["/v0.4/traces","/v1.0/traces"]}"#);
            })
            .await;
        let v1_mock = http_server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/v1.0/traces")
                    .header("datadog-client-computed-top-level", "true")
                    .body_includes("_dd.top_level")
                    .body_excludes("_top_level");
                then.status(200);
            })
            .await;
        let v04_mock = http_server
            .mock_async(|when, then| {
                when.method(POST).path("/v0.4/traces");
                then.status(200);
            })
            .await;

        let mut handler = test_handler(SidecarServer::default());
        let endpoint = Endpoint::from_url(http_server.url("/").parse().unwrap());
        handler
            .set_connection_config(
                InstanceId::new("session", "runtime"),
                #[cfg(windows)]
                None,
                SessionConfig {
                    endpoint: endpoint.clone(),
                    dogstatsd_endpoint: endpoint,
                    language: "rust".to_owned(),
                    language_version: "1.87".to_owned(),
                    tracer_version: "9.9.9".to_owned(),
                    ..SessionConfig::for_test()
                },
            )
            .await;

        // Wait for the session's `/info` fetch, as the agent answered before the first flush.
        let session_info = handler
            .session
            .load()
            .expect("the connection is configured")
            .agent_info()
            .expect("an agentful session holds an agent info guard")
            .get();
        session_info.await;

        handler
            .send_trace_v1_bytes(
                sample_v1_trace_payload_bytes(),
                TracerGenericTags {
                    client_computed_top_level: true,
                    ..Default::default()
                },
                "cpython".to_owned(),
                "cpython-vendor".to_owned(),
            )
            .await;

        sleep(TokioDuration::from_millis(50)).await;
        handler.server.trace_flusher.join().await.unwrap();

        assert_eq!(v04_mock.calls_async().await, 0);
        v1_mock.assert_async().await;
        // One fetcher per agent: sending must not start a second `/info` poller.
        assert_eq!(info_mock.calls_async().await, 1);
    }

    /// Sends one V1 payload through `handler` and waits for the flusher to send it.
    async fn send_v1_and_flush(handler: &mut ConnectionSidecarHandler, payload: Vec<u8>) {
        handler
            .send_trace_v1_bytes(
                payload,
                TracerGenericTags::default(),
                "cpython".to_owned(),
                "cpython-vendor".to_owned(),
            )
            .await;
        sleep(TokioDuration::from_millis(50)).await;
        handler.server.trace_flusher.join().await.unwrap();
    }

    fn sample_span_event() -> libdd_trace_utils::span::v1::SpanEventBytes {
        libdd_trace_utils::span::v1::SpanEventBytes {
            time_unix_nano: 1_700_000_000_000_000_000,
            name: libdd_tinybytes::BytesString::from_static("exception"),
            ..Default::default()
        }
    }

    /// The downgrade writes native v0.4 `span_events` only when `/info` advertises them, and
    /// falls back to the legacy `events` meta JSON otherwise.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn downgrade_uses_native_span_events_only_when_info_advertises_them() {
        for span_events in [Some(true), None] {
            let http_server = MockServer::start_async().await;
            let native = span_events == Some(true);
            let v04_mock = http_server
                .mock_async(|when, then| {
                    let when = when.method(POST).path("/v0.4/traces");
                    // msgpack strings are unquoted; the JSON in the `events` meta quotes its keys.
                    if native {
                        when.body_includes("span_events")
                            .body_excludes("\"time_unix_nano\"");
                    } else {
                        when.body_excludes("span_events")
                            .body_includes("\"time_unix_nano\"");
                    }
                    then.status(200);
                })
                .await;

            let mut handler = test_handler(SidecarServer::default());
            let agent_info = prime_agent_info_body(
                &http_server,
                &handler.server,
                serde_json::json!({ "endpoints": ["/v0.4/traces"], "span_events": span_events }),
            )
            .await;
            configure_session(&handler, InstanceId::new("session", "runtime"), |session| {
                set_trace_endpoint(session, http_server.url("/"));
                session.set_agent_info(agent_info);
            });

            send_v1_and_flush(
                &mut handler,
                sample_v1_trace_payload_bytes_with(
                    "svc",
                    libdd_trace_utils::span::v1::ThinVec::from_iter([sample_span_event()]),
                ),
            )
            .await;

            v04_mock.assert_async().await;
        }
    }

    /// A 404 from `/v1.0/traces` turns V1 off and re-fetches `/info` right away. The 404'd payload
    /// is not re-sent, the next one goes to v0.4, and V1 comes back once `/info` changes.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn v1_404_falls_back_to_v04_until_info_changes() {
        let http_server = MockServer::start_async().await;
        let info_body = |version: &str| {
            serde_json::json!({
                "version": version,
                "endpoints": ["/v0.4/traces", "/v1.0/traces"],
            })
            .to_string()
        };
        let info_mock = http_server
            .mock_async(|when, then| {
                when.path("/info");
                then.status(200).body(info_body("7.80.0"));
            })
            .await;
        let v1_mock = http_server
            .mock_async(|when, then| {
                when.method(POST).path("/v1.0/traces");
                then.status(404).body("404 page not found");
            })
            .await;
        let v04_mock = http_server
            .mock_async(|when, then| {
                when.method(POST).path("/v0.4/traces");
                then.status(200);
            })
            .await;

        let mut handler = test_handler(SidecarServer::default());
        let endpoint = Endpoint::from_url(http_server.url("/").parse().unwrap());
        let agent_info = handler.server.agent_infos.query_for(endpoint.clone());
        agent_info.get().await;
        // A second guard on the same fetcher, to observe it.
        let probe = handler.server.agent_infos.query_for(endpoint);
        configure_session(&handler, InstanceId::new("session", "runtime"), |session| {
            set_trace_endpoint(session, http_server.url("/"));
            session.set_agent_info(agent_info);
        });

        send_v1_and_flush(&mut handler, sample_v1_trace_payload_bytes()).await;
        assert!(!probe.v1_active());
        let v1_calls = v1_mock.calls_async().await;
        assert!(v1_calls > 0);
        // Re-fetched without waiting for the next poll; unchanged, so V1 stays off.
        for _ in 0..100 {
            if info_mock.calls_async().await >= 2 {
                break;
            }
            sleep(TokioDuration::from_millis(10)).await;
        }
        assert_eq!(info_mock.calls_async().await, 2);

        send_v1_and_flush(&mut handler, sample_v1_trace_payload_bytes()).await;
        v04_mock.assert_calls_async(1).await;
        assert_eq!(v1_mock.calls_async().await, v1_calls);
        assert!(!probe.v1_active());

        // The agent now serves V1 and a changed `/info`.
        info_mock.delete_async().await;
        v1_mock.delete_async().await;
        let info_mock = http_server
            .mock_async(|when, then| {
                when.path("/info");
                then.status(200).body(info_body("7.81.0"));
            })
            .await;
        let v1_mock = http_server
            .mock_async(|when, then| {
                when.method(POST).path("/v1.0/traces");
                then.status(200);
            })
            .await;
        probe.refresh();
        for _ in 0..100 {
            if probe.v1_active() {
                break;
            }
            sleep(TokioDuration::from_millis(10)).await;
        }
        assert!(probe.v1_active());
        info_mock.assert_async().await;

        send_v1_and_flush(&mut handler, sample_v1_trace_payload_bytes()).await;
        v1_mock.assert_async().await;
        v04_mock.assert_calls_async(1).await;
    }

    /// The serve loop hands the receive error that ends a connection to its handler, which reports
    /// the descriptors dropped with a message. The loop itself returns nothing, as it always did.
    #[cfg(all(feature = "tracing", target_os = "linux"))]
    #[tokio::test]
    #[cfg_attr(miri, ignore = "requires native IPC sockets")]
    async fn a_receive_error_ending_a_connection_reaches_its_handler() {
        use std::os::fd::AsRawFd;

        #[derive(Clone, Default)]
        struct LogBuffer(Arc<Mutex<Vec<u8>>>);

        impl std::io::Write for LogBuffer {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let (client, server) = SeqpacketConn::socketpair().unwrap();
        // More than a message takes: MSG_CTRUNC.
        let files: Vec<_> = (0..64)
            .map(|_| std::fs::File::open("/dev/null").unwrap())
            .collect();
        let fds: Vec<_> = files.iter().map(|file| file.as_raw_fd()).collect();
        client.send_raw_blocking(vec![0; 16], &fds).unwrap();
        let mut handler = ConnectionSidecarHandler::new(
            SidecarServer::default(),
            OwnedServerConn::new(server).unwrap(),
        );
        let output = LogBuffer::default();
        let writer = output.clone();
        let _logging = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_max_level(tracing::Level::ERROR)
                .with_writer(move || writer.clone())
                .finish(),
        );
        let () = serve_sidecar_interface_connection(&mut handler).await;
        let output = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
        assert!(
            output.contains("the descriptors passed with a message were dropped"),
            "not reported: {output}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn descriptors_dropped_on_receive_are_told_by_their_error() {
        let error = std::io::Error::from_raw_os_error;
        assert!(drops_passed_descriptors(&error(libc::ENOBUFS)));
        // As `recvmsg_raw` reads XNU's EMSGSIZE for descriptors that do not fit.
        assert_eq!(
            drops_passed_descriptors(&error(libc::EMFILE)),
            cfg!(target_os = "macos")
        );
        assert!(!drops_passed_descriptors(&error(libc::ECONNRESET)));
    }
}

// TODO: APMSP-1079 - Unit tests are sparse for the sidecar server. We should add more.
