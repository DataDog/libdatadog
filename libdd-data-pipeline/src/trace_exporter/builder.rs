// Copyright 2024-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::agent_info::AgentInfoFetcher;
use crate::agentless::config::{AgentlessTraceConfig, DEFAULT_AGENTLESS_TIMEOUT};
use crate::otlp::config::{DEFAULT_OTLP_TIMEOUT, OtlpProtocol};
#[cfg(not(target_arch = "wasm32"))]
use crate::otlp::{OtlpGrpcTraceConfig, build_grpc_transport};
use crate::otlp::{OtlpMetricsConfig, OtlpResourceInfo, OtlpTraceConfig};
#[cfg(feature = "telemetry")]
use crate::telemetry::TelemetryClientBuilder;
#[cfg(feature = "telemetry")]
use crate::trace_exporter::TelemetryConfig;
#[cfg(feature = "telemetry")]
use crate::trace_exporter::TelemetryInstrumentationSessions;
use crate::trace_exporter::TraceExporterWorkers;
use crate::trace_exporter::agent_response::AgentResponsePayloadVersion;
use crate::trace_exporter::error::BuilderErrorKind;
use crate::trace_exporter::log_writer::DEFAULT_LOG_MAX_LINE_SIZE;
use crate::trace_exporter::{
    INFO_ENDPOINT, OtlpExportMode, StatsComputationStatus, TraceEndpoints, TraceExporter,
    TraceExporterError, TraceExporterInputFormat, TraceExporterOutputFormat, TraceSerializer,
    TracerMetadata, add_path,
};
use arc_swap::ArcSwap;
#[cfg(feature = "telemetry")]
use arc_swap::ArcSwapOption;
use libdd_capabilities::{HttpClientCapability, LogWriterCapability, MaybeSend, SleepCapability};
use libdd_dogstatsd_client::DogStatsDClient;
use libdd_shared_runtime::SharedRuntime;
#[cfg(not(target_arch = "wasm32"))]
use libdd_shared_runtime::{BlockingRuntime, ForkSafeRuntime};
use libdd_trace_obfuscation::obfuscation_config::ObfuscationConfig;
use libdd_trace_stats::span_concentrator::CardinalityLimitConfig;
#[cfg(feature = "stats-obfuscation")]
use libdd_trace_stats::stats_exporter::AgentlessStatsTarget;
use libdd_trace_utils::trace_filter::TraceFilterer;
use libdd_types::mutable_metadata::{MutableMetadata, MutableMetadataHandle};
use libdd_types::tag;
use libdd_types::{Endpoint, parse_uri};
use std::sync::Arc;
use std::time::Duration;
use tracing::debug;

const DEFAULT_AGENT_URL: &str = "http://127.0.0.1:8126";

/// Build an [`http::HeaderMap`] from key/value pairs, skipping malformed entries.
fn build_otlp_header_map(headers: Vec<(String, String)>) -> http::HeaderMap {
    let mut out = http::HeaderMap::new();
    for (k, v) in headers {
        match (
            http::HeaderName::from_bytes(k.as_bytes()),
            http::HeaderValue::from_str(&v),
        ) {
            (Ok(n), Ok(vv)) => {
                out.insert(n, vv);
            }
            _ => tracing::warn!("Skipping invalid OTLP header: {:?}={:?}", k, v),
        }
    }
    out
}

#[allow(missing_docs)]
#[derive(Debug)]
pub struct TraceExporterBuilder<R: SharedRuntime> {
    url: Option<String>,
    hostname: String,
    env: String,
    app_version: String,
    service: String,
    tracer_version: String,
    language: String,
    language_version: String,
    language_interpreter: String,
    language_interpreter_vendor: String,
    instrumentation_scope_name: String,
    instrumentation_scope_version: String,
    git_commit_sha: String,
    tracer_tags: Vec<String>,
    container_id: String,
    input_format: TraceExporterInputFormat,
    output_format: TraceExporterOutputFormat,
    dogstatsd_url: Option<String>,
    client_computed_stats: bool,
    client_computed_top_level: bool,
    // Stats specific fields
    /// A Some value enables stats-computation, None if it is disabled
    stats_bucket_size: Option<Duration>,
    peer_tags_aggregation: bool,
    peer_tags: Vec<String>,
    additional_metric_tag_keys: Vec<String>,
    stats_cardinality_limits: Option<CardinalityLimitConfig>,
    #[cfg(feature = "stats-obfuscation")]
    client_side_stats_obfuscation_enabled: bool,
    /// Span obfuscation configuration applied on the agentless export path
    span_obfuscation_config: ObfuscationConfig,
    #[cfg(feature = "telemetry")]
    telemetry: Option<TelemetryConfig>,
    #[cfg(feature = "external-observations")]
    observations: bool,
    #[cfg(feature = "telemetry")]
    telemetry_instrumentation_sessions: TelemetryInstrumentationSessions,
    shared_runtime: Option<Arc<R>>,
    health_metrics_enabled: bool,
    test_session_token: Option<String>,
    agent_rates_payload_version_enabled: bool,
    connection_timeout: Option<u64>,
    otlp_endpoint: Option<String>,
    otlp_headers: Vec<(String, String)>,
    agentless_endpoint: Option<String>,
    agentless_api_key: Option<String>,
    agentless_timeout: Option<Duration>,
    agentless_stats_endpoint: Option<String>,
    otlp_protocol: OtlpProtocol,
    otlp_metrics_endpoint: Option<String>,
    otlp_metrics_headers: Vec<(String, String)>,
    otel_trace_semantics_enabled: bool,
    mutable_metadata: Option<MutableMetadataHandle>,
    /// When true, traces are written as newline-delimited JSON to stdout (the
    /// Datadog Forwarder "log exporter" path) instead of being sent to an agent.
    output_to_log: bool,
    /// Optional override for the maximum size of a single emitted log line.
    log_max_line_size: Option<usize>,
    /// Whether background workers spawned should be
    /// restarted in the child after a `fork()`. Defaults to `true`.
    restart_after_fork: bool,
}

/// Default is impl'd for `R = ForkSafeRuntime` only so that bare
/// `TraceExporterBuilder::default()` resolves unambiguously to the fork-safe variant on
/// native. Builders parameterized with another runtime construct via
/// [`TraceExporterBuilder::new`] explicitly.
#[cfg(not(target_arch = "wasm32"))]
impl Default for TraceExporterBuilder<ForkSafeRuntime> {
    fn default() -> Self {
        Self::new()
    }
}

impl<R: SharedRuntime> TraceExporterBuilder<R> {
    /// Construct a builder with all fields at their initial / `None` state.
    ///
    /// On native, `TraceExporterBuilder::<ForkSafeRuntime>::new()` and
    /// `TraceExporterBuilder::default()` are equivalent; for other runtimes (e.g.
    /// `BasicRuntime`, `LocalRuntime`) callers must use `new` directly.
    pub fn new() -> Self {
        Self {
            url: None,
            hostname: String::new(),
            env: String::new(),
            app_version: String::new(),
            service: String::new(),
            tracer_version: String::new(),
            language: String::new(),
            language_version: String::new(),
            language_interpreter: String::new(),
            language_interpreter_vendor: String::new(),
            instrumentation_scope_name: String::new(),
            instrumentation_scope_version: String::new(),
            git_commit_sha: String::new(),
            tracer_tags: Vec::new(),
            container_id: String::new(),
            input_format: TraceExporterInputFormat::default(),
            output_format: TraceExporterOutputFormat::default(),
            dogstatsd_url: None,
            client_computed_stats: false,
            client_computed_top_level: false,
            stats_bucket_size: None,
            peer_tags_aggregation: true,
            peer_tags: Vec::new(),
            additional_metric_tag_keys: Vec::new(),
            stats_cardinality_limits: None,
            #[cfg(feature = "stats-obfuscation")]
            client_side_stats_obfuscation_enabled: false,
            span_obfuscation_config: ObfuscationConfig::default(),
            #[cfg(feature = "telemetry")]
            telemetry: None,
            #[cfg(feature = "external-observations")]
            observations: false,
            #[cfg(feature = "telemetry")]
            telemetry_instrumentation_sessions: TelemetryInstrumentationSessions::default(),
            shared_runtime: None,
            health_metrics_enabled: false,
            test_session_token: None,
            agent_rates_payload_version_enabled: false,
            connection_timeout: None,
            otlp_endpoint: None,
            otlp_headers: Vec::new(),
            otlp_protocol: OtlpProtocol::default(),
            otlp_metrics_endpoint: None,
            otlp_metrics_headers: Vec::new(),
            otel_trace_semantics_enabled: false,
            mutable_metadata: None,
            agentless_endpoint: None,
            agentless_api_key: None,
            agentless_timeout: None,
            agentless_stats_endpoint: None,
            output_to_log: false,
            log_max_line_size: None,
            restart_after_fork: true,
        }
    }
}

impl<R: SharedRuntime> TraceExporterBuilder<R> {
    /// Sets the URL of the agent.
    ///
    /// The agent supports the following URL schemes:
    ///
    /// - **TCP:** `http://<host>:<port>`
    ///   - Example: `set_url("http://localhost:8126")`
    ///
    /// - **UDS (Unix Domain Socket):** `unix://<path>`
    ///   - Example: `set_url("unix://var/run/datadog/apm.socket")`
    ///
    /// - **Windows Named Pipe:** `windows:\\.\pipe\<name>`
    ///   - Example: `set_url(r"windows:\\.\pipe\datadog-apm")`
    ///
    /// The scheme is required: [`Self::build`] fails with [`BuilderErrorKind::InvalidUri`] for a
    /// URL such as `localhost:8126`.
    pub fn set_url(&mut self, url: &str) -> &mut Self {
        self.url = Some(url.to_owned());
        self
    }

    /// Set the URL to communicate with a dogstatsd server
    pub fn set_dogstatsd_url(&mut self, url: &str) -> &mut Self {
        self.dogstatsd_url = Some(url.to_owned());
        self
    }

    /// Set the hostname used for stats payload
    /// Only used when client-side stats is enabled
    pub fn set_hostname(&mut self, hostname: &str) -> &mut Self {
        hostname.clone_into(&mut self.hostname);
        self
    }

    /// Set the env used for stats payloads
    /// Only used when client-side stats is enabled
    pub fn set_env(&mut self, env: &str) -> &mut Self {
        env.clone_into(&mut self.env);
        self
    }

    /// Set the app version which corresponds to the `version` meta tag
    /// Only used when client-side stats is enabled
    pub fn set_app_version(&mut self, app_version: &str) -> &mut Self {
        app_version.clone_into(&mut self.app_version);
        self
    }

    /// Set the service name used for stats payloads.
    /// Only used when client-side stats is enabled
    pub fn set_service(&mut self, service: &str) -> &mut Self {
        service.clone_into(&mut self.service);
        self
    }

    /// Set the `git_commit_sha` corresponding to the `_dd.git.commit.sha` meta tag
    /// Only used when client-side stats is enabled
    pub fn set_git_commit_sha(&mut self, git_commit_sha: &str) -> &mut Self {
        git_commit_sha.clone_into(&mut self.git_commit_sha);
        self
    }

    /// Set process tags formatted as a comma-separated key:value list.
    ///
    /// This shouldn't be used when `set_mutable_metadata` is used as it will update the handle
    /// value.
    pub fn set_process_tags(&mut self, process_tags: &str) -> &mut Self {
        self.mutable_metadata
            .get_or_insert_default()
            .set_process_tags(process_tags.to_string());
        self
    }

    pub fn set_tracer_tags(&mut self, tracer_tags: Vec<String>) -> &mut Self {
        self.tracer_tags = tracer_tags;
        self
    }

    /// Set the `Datadog-Container-Id` header
    pub fn set_container_id(&mut self, container_id: &str) -> &mut Self {
        container_id.clone_into(&mut self.container_id);
        self
    }

    /// Set OTLP trace instrumentation scope metadata.
    pub fn set_otlp_instrumentation_scope(&mut self, name: &str, version: &str) -> &mut Self {
        name.clone_into(&mut self.instrumentation_scope_name);
        version.clone_into(&mut self.instrumentation_scope_version);
        self
    }

    /// Set the `Datadog-Meta-Tracer-Version` header
    pub fn set_tracer_version(&mut self, tracer_version: &str) -> &mut Self {
        tracer_version.clone_into(&mut self.tracer_version);
        self
    }

    /// Set the `Datadog-Meta-Lang` header
    pub fn set_language(&mut self, lang: &str) -> &mut Self {
        lang.clone_into(&mut self.language);
        self
    }

    /// Set the `Datadog-Meta-Lang-Version` header
    pub fn set_language_version(&mut self, lang_version: &str) -> &mut Self {
        lang_version.clone_into(&mut self.language_version);
        self
    }

    /// Set the `Datadog-Meta-Lang-Interpreter` header
    pub fn set_language_interpreter(&mut self, lang_interpreter: &str) -> &mut Self {
        lang_interpreter.clone_into(&mut self.language_interpreter);
        self
    }

    /// Set the `Datadog-Meta-Lang-Interpreter-Vendor` header
    pub fn set_language_interpreter_vendor(&mut self, lang_interpreter_vendor: &str) -> &mut Self {
        lang_interpreter_vendor.clone_into(&mut self.language_interpreter_vendor);
        self
    }

    #[allow(missing_docs)]
    pub fn set_input_format(&mut self, input_format: TraceExporterInputFormat) -> &mut Self {
        self.input_format = input_format;
        self
    }

    #[allow(missing_docs)]
    pub fn set_output_format(&mut self, output_format: TraceExporterOutputFormat) -> &mut Self {
        self.output_format = output_format;
        self
    }

    /// Opt in to the V1 trace protocol.
    ///
    /// V1 is only used after runtime negotiation with the agent via `/info`. When the agent does
    /// not advertise the `/v1.0/traces` endpoint, the exporter falls back to V0.4 transparently.
    /// V1 is only compatible with V0.4 input.
    pub fn enable_v1_protocol(&mut self) -> &mut Self {
        self.output_format = TraceExporterOutputFormat::V1;
        self
    }

    /// Set the header indicating the tracer has computed the top-level tag
    pub fn set_client_computed_top_level(&mut self) -> &mut Self {
        self.client_computed_top_level = true;
        self
    }

    /// Set the header indicating the tracer has already computed stats.
    /// This should not be used when stats computation is enabled.
    pub fn set_client_computed_stats(&mut self) -> &mut Self {
        self.client_computed_stats = true;
        self
    }

    /// Set the `X-Datadog-Test-Session-Token` header. Only used for testing with the test agent.
    pub fn set_test_session_token(&mut self, test_session_token: &str) -> &mut Self {
        self.test_session_token = Some(test_session_token.to_string());
        self
    }

    /// Enable stats computation on traces sent through this exporter
    pub fn enable_stats(&mut self, bucket_size: Duration) -> &mut Self {
        self.stats_bucket_size = Some(bucket_size);
        self
    }

    /// Enable or disable peer tags aggregation in the stats computed by this exporter (default
    /// `true`). When disabled, those stats have no peer tags, including the ones from
    /// `set_peer_tags` and the Agent's `/info`. Stats computed by the Agent itself are not
    /// affected.
    pub fn set_peer_tags_aggregation(&mut self, enabled: bool) -> &mut Self {
        self.peer_tags_aggregation = enabled;
        self
    }

    /// Add peer tag keys for peer tags aggregation in stats computation (requires stats
    /// computation to be enabled).
    ///
    /// When exporting through a Datadog Agent, this list is not used (`/info` is the sole source
    /// of peer tags). In agentless and OTLP metrics modes, these keys are added to the default
    /// peer tags from the trace semantics registry, so this list cannot be used to restrict peer
    /// tags; use [`Self::set_peer_tags_aggregation`] to disable peer tags.
    pub fn set_peer_tags(&mut self, peer_tags: Vec<String>) -> &mut Self {
        self.peer_tags = peer_tags;
        self
    }

    pub fn set_additional_metric_tag_keys(&mut self, tag_keys: Vec<String>) -> &mut Self {
        self.additional_metric_tag_keys = tag_keys;
        self
    }

    /// Sets the cardinality limit for client-side stats computation.
    ///
    /// When the number of distinct stats groups exceeds `limit`, additional groups are
    /// aggregated into a sentinel key instead of being tracked individually.
    /// This bounds memory usage when the trace population has very high cardinality.
    ///
    /// Has no effect unless stats computation is enabled.
    pub fn set_stats_cardinality_limit(
        &mut self,
        cardinality_limits: CardinalityLimitConfig,
    ) -> &mut Self {
        self.stats_cardinality_limits = Some(cardinality_limits);
        self
    }

    /// Sets whether background workers spawned by this exporter  are restarted in the child after
    /// the process `fork()`s. Defaults to `true`.
    ///
    /// Set to `false` if the trace exporter is recreated after the fork to avoid restarting workers
    /// which are going to be discarded anyway.
    ///
    /// TODO(APMSP-3846): Remove once python no longer recreates the exporter on forks.
    pub fn set_restart_after_fork(&mut self, restart_after_fork: bool) -> &mut Self {
        self.restart_after_fork = restart_after_fork;
        self
    }

    /// Enable client-side stats obfuscation. Disabled by default.
    ///
    /// Final activation also requires the agent to advertise a supported
    /// `obfuscation_version` via the `/info` endpoint. When disabled, no
    /// `datadog-obfuscation-version` header is sent on stats payloads.
    #[cfg(feature = "stats-obfuscation")]
    pub fn enable_client_side_stats_obfuscation(&mut self) -> &mut Self {
        self.client_side_stats_obfuscation_enabled = true;
        self
    }

    /// Replace the span obfuscation configuration. The builder starts from
    /// [`ObfuscationConfig::default`] (which mirrors the Datadog Agent defaults)
    ///
    /// Only applied in the agentless export path.
    pub fn set_span_obfuscation_config(&mut self, config: ObfuscationConfig) -> &mut Self {
        self.span_obfuscation_config = config;
        self
    }

    /// Select external observation delivery. Native telemetry workers are not constructed,
    /// including when `enable_telemetry` was also called. Consume send reports with
    /// `send_trace_chunks_observed`.
    #[cfg(feature = "external-observations")]
    pub fn enable_observations(&mut self) -> &mut Self {
        self.observations = true;
        self
    }

    #[cfg(feature = "telemetry")]
    /// Enables sending telemetry metrics.
    pub fn enable_telemetry(&mut self, cfg: TelemetryConfig) -> &mut Self {
        self.telemetry = Some(cfg);
        self
    }

    #[cfg(feature = "telemetry")]
    /// Sets optional instrumentation session headers on telemetry requests (`dd-session-id`, etc.).
    pub fn set_telemetry_instrumentation_sessions(
        &mut self,
        sessions: TelemetryInstrumentationSessions,
    ) -> &mut Self {
        self.telemetry_instrumentation_sessions = sessions;
        self
    }

    /// Set a shared runtime used by the exporter for background workers.
    ///
    /// See [`libdd_shared_runtime::SharedRuntime`] for guidance on choosing an implementation.
    pub fn set_shared_runtime(&mut self, shared_runtime: Arc<R>) -> &mut Self {
        self.shared_runtime = Some(shared_runtime);
        self
    }

    /// Enables health metrics emission.
    pub fn enable_health_metrics(&mut self) -> &mut Self {
        self.health_metrics_enabled = true;
        self
    }

    /// Enables storing and checking the agent payload
    pub fn enable_agent_rates_payload_version(&mut self) -> &mut Self {
        self.agent_rates_payload_version_enabled = true;
        self
    }

    /// Sets the agent's connection timeout.
    pub fn set_connection_timeout(&mut self, timeout_ms: Option<u64>) -> &mut Self {
        self.connection_timeout = timeout_ms;
        self
    }

    /// Enables OTLP trace export and sets the endpoint URL.
    ///
    /// When set, traces are sent to this endpoint using the protocol selected by
    /// [`Self::set_otlp_protocol`] instead of the Datadog agent. The host language is responsible
    /// for resolving the endpoint from its configuration (e.g.
    /// `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`) before calling this method.
    ///
    /// OTLP trace export is mutually exclusive with agentless trace export
    /// ([`Self::set_agentless_endpoint`]); configuring both causes
    /// [`Self::build`]/[`Self::build_async`] to return
    /// [`BuilderErrorKind::InvalidConfiguration`]. Setting an agent URL via
    /// [`Self::set_url`] alongside OTLP is allowed; the agent URL is still used for
    /// auxiliary endpoints (e.g. agent info / stats).
    ///
    /// On Unix, all protocols also support `unix:///absolute/path/to/socket`.
    /// HTTP sends to `/v1/traces` on that socket; the socket path is not a request path.
    ///
    /// Example: `set_otlp_endpoint("http://localhost:4318/v1/traces")`
    pub fn set_otlp_endpoint(&mut self, url: &str) -> &mut Self {
        self.otlp_endpoint = Some(url.to_owned());
        self
    }

    /// Selects the OTLP export protocol: [`OtlpProtocol::HttpJson`] (default),
    /// [`OtlpProtocol::HttpProtobuf`], or [`OtlpProtocol::Grpc`]. The host language resolves this
    /// from `OTEL_EXPORTER_OTLP_TRACES_PROTOCOL` / `OTEL_EXPORTER_OTLP_PROTOCOL`; all three OTel
    /// protocol strings (`http/json`, `http/protobuf`, `grpc`) parse into [`OtlpProtocol`]. gRPC
    /// export accepts plaintext `http://` endpoints and `unix:///absolute/socket/path` on Unix.
    /// An `https://` gRPC endpoint is rejected at
    /// [`build`](Self::build) time, and gRPC is not supported on wasm32 targets (also rejected at
    /// build time).
    pub fn set_otlp_protocol(&mut self, protocol: OtlpProtocol) -> &mut Self {
        self.otlp_protocol = protocol;
        self
    }

    /// Sets additional headers or gRPC metadata to include in OTLP trace export requests.
    ///
    /// Headers should be provided as key-value pairs. The host language is responsible for
    /// resolving headers from its configuration (e.g. `OTEL_EXPORTER_OTLP_TRACES_HEADERS`)
    /// before calling this method.
    pub fn set_otlp_headers(&mut self, headers: Vec<(String, String)>) -> &mut Self {
        self.otlp_headers = headers;
        self
    }

    /// Enables agentless APM trace export and sets the intake URL and API key.
    ///
    /// When set, APM trace spans are sent directly to the Datadog HTTP intake in JSON format
    /// (`POST /v1/input`) instead of through the Datadog Agent. The host language is responsible
    /// for resolving the endpoint URL (default
    /// `https://public-trace-http-intake.logs.{DD_SITE}` or a custom override) and the API key
    /// from its configuration. This crate does not read environment variables.
    ///
    /// Agentless trace export is mutually exclusive with both OTLP trace export
    /// ([`Self::set_otlp_endpoint`]) and a configured agent URL ([`Self::set_url`]);
    /// combining either with this method causes [`Self::build`]/[`Self::build_async`]
    /// to return [`BuilderErrorKind::InvalidConfiguration`].
    /// the output format is ignored in agentless mode; payloads are always
    /// JSON
    ///
    /// Example: `set_agentless_endpoint("https://public-trace-http-intake.logs.datadoghq.com/v1/input", "<api-key>")`
    pub fn set_agentless_endpoint(&mut self, url: &str, api_key: &str) -> &mut Self {
        self.agentless_endpoint = Some(url.to_owned());
        self.agentless_api_key = Some(api_key.to_owned());
        self
    }

    /// Sets the request timeout used by the agentless intake transport.
    ///
    /// Defaults to 15 seconds when not set. Calling this method without also calling
    /// [`Self::set_agentless_endpoint`] causes [`Self::build`]/[`Self::build_async`] to
    /// return [`BuilderErrorKind::InvalidConfiguration`].
    pub fn set_agentless_timeout(&mut self, timeout: Duration) -> &mut Self {
        self.agentless_timeout = Some(timeout);
        self
    }

    /// Enables agentless stats export to the Datadog intake and sets the exact
    /// stats endpoint URL.
    ///
    /// When both this and stats computation ([`Self::enable_stats`]) are set,
    /// the computed stats are sent directly to the intake at `url` (e.g.
    /// `https://trace.agent.{DD_SITE}/api/v0.2/stats`) instead of to the local
    /// Agent's `/v0.6/stats`. The URL must be the full stats endpoint URL.
    ///
    /// **Constraints** (enforced in [`Self::build`]/[`Self::build_async`]):
    /// - [`Self::set_agentless_endpoint`] must also be called. Agentless stats cannot be enabled
    ///   without agentless trace export.
    /// - [`Self::set_otlp_metrics_endpoint`] must not be set. OTLP stats and agentless stats cannot
    ///   both be enabled.
    /// - The `stats-obfuscation` crate feature must be enabled. Unlike the agent-assisted path
    ///   (where the Agent obfuscates SQL/Redis resources before forwarding stats), the agentless
    ///   path sends stats directly to the intake with no downstream obfuscation.
    /// - `url` must be a fully-qualified URL with an `http`/`https` scheme and a host/authority
    ///   (e.g. `https://trace.agent.{DD_SITE}/api/v0.2/stats`). A relative path is rejected at
    ///   build time because the background worker cannot route a request to it.
    ///
    /// Authentication reuses the agentless API key configured via
    /// [`Self::set_agentless_endpoint`].
    #[cfg(feature = "stats-obfuscation")]
    pub fn set_agentless_stats_endpoint(&mut self, url: &str) -> &mut Self {
        self.agentless_stats_endpoint = Some(url.to_owned());
        self
    }

    /// Enable OTLP HTTP/JSON trace-metrics export to `url` (e.g. `.../v1/metrics`).
    pub fn set_otlp_metrics_endpoint(&mut self, url: &str) -> &mut Self {
        self.otlp_metrics_endpoint = Some(url.to_owned());
        self
    }

    /// Additional HTTP headers for OTLP trace-metrics requests.
    pub fn set_otlp_metrics_headers(&mut self, headers: Vec<(String, String)>) -> &mut Self {
        self.otlp_metrics_headers = headers;
        self
    }

    /// Enables OTel trace semantics for trace export, which does not add DD-specific per-span
    /// attributes
    /// (`service.name`, `operation.name`, `resource.name`, `span.type`, `error.msg`,
    ///  `error.message`, `span.kind`) to the OTLP payload.
    /// Also sets the `datadog.sdk.semantics` OTLP resource attribute to `"otel"` (it is
    /// `"datadog"` otherwise).
    /// OTLP trace metrics are unaffected and always include available Datadog attributes.
    pub fn enable_otel_trace_semantics(&mut self) -> &mut Self {
        self.otel_trace_semantics_enabled = true;
        self
    }

    /// Set the runtime identifier supplied by the language tracer.
    ///
    /// This shouldn't be used when `set_mutable_metadata` is used as it will update the handle
    /// value.
    ///
    /// If not set, a fresh UUID is generated.
    pub fn set_runtime_id(&mut self, id: &str) -> &mut Self {
        self.mutable_metadata
            .get_or_insert_default()
            .set_runtime_id(id.to_string());
        self
    }

    /// Provide a shared, updatable [`MutableMetadataHandle`].
    pub fn set_mutable_metadata(&mut self, handle: MutableMetadataHandle) -> &mut Self {
        self.mutable_metadata = Some(handle);
        self
    }
    /// Configure the exporter to write traces as newline-delimited JSON to stdout
    /// (the Datadog Forwarder "log exporter" path) instead of sending them to a
    /// Datadog agent. This is the transport used in serverless environments (e.g.
    /// AWS Lambda) when no agent is reachable.
    ///
    /// `max_line_size` overrides the per-line byte cap; `None` (or `Some(0)`,
    /// which is coerced to the default) uses the default of 256 KiB, the AWS
    /// CloudWatch Logs per-event limit. When this is set, agent-specific behavior
    /// (agent-info polling, client-side stats, V1 negotiation) is bypassed.
    ///
    /// In this mode each span's `meta` is serialized to process stdout (and thus
    /// captured by CloudWatch Logs in Lambda); `meta_struct` is excluded because
    /// it holds raw msgpack the log intake cannot interpret. Writes are
    /// synchronous/blocking, so this mode targets single-threaded serverless
    /// runtimes where blocking stdout writes do not stall a shared async reactor.
    ///
    /// Takes precedence over an OTLP endpoint: if both this and `set_otlp_endpoint`
    /// are configured, traces are written to the log output and not sent via OTLP.
    pub fn set_output_to_log(&mut self, max_line_size: Option<usize>) -> &mut Self {
        self.output_to_log = true;
        // Treat `Some(0)` as "use the default" (a 0 cap would drop every span);
        // keeps parity with the FFI setter's 0-sentinel.
        self.log_max_line_size = max_line_size.filter(|&n| n != 0);
        self
    }

    /// Build the [`TraceExporter`] synchronously.
    ///
    /// Sync facade over [`Self::build_async`]; panics inside an existing tokio context.
    /// Requires `R: BlockingRuntime` so the builder can drive setup on the runtime. Not
    /// available on wasm — use [`Self::build_async`] there.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn build<
        C: HttpClientCapability + SleepCapability + LogWriterCapability + MaybeSend + Sync + 'static,
    >(
        mut self,
    ) -> Result<TraceExporter<C, R>, TraceExporterError>
    where
        R: BlockingRuntime,
    {
        let shared_runtime = match self.shared_runtime.as_ref() {
            Some(rt) => rt.clone(),
            None => {
                let rt = Arc::new(R::new().map_err(|e| {
                    TraceExporterError::Builder(BuilderErrorKind::InvalidConfiguration(
                        e.to_string(),
                    ))
                })?);
                self.shared_runtime = Some(rt.clone());
                rt
            }
        };
        shared_runtime.block_on(self.build_async::<C>())?
    }

    /// Build the [`TraceExporter`] asynchronously.
    ///
    /// Awaits all async setup (e.g. telemetry start-up). Safe to drive from any async
    /// context. If [`set_shared_runtime`](Self::set_shared_runtime) was not called, a new
    /// runtime is constructed via [`SharedRuntime::new`].
    pub async fn build_async<
        C: HttpClientCapability + SleepCapability + LogWriterCapability + MaybeSend + Sync + 'static,
    >(
        self,
    ) -> Result<TraceExporter<C, R>, TraceExporterError> {
        if !Self::is_inputs_outputs_formats_compatible(self.input_format, self.output_format) {
            return Err(TraceExporterError::Builder(
                BuilderErrorKind::InvalidConfiguration(
                    "Combination of input and output formats not allowed".to_string(),
                ),
            ));
        }

        self.validate_export_targets()?;

        let otlp_timeout = self
            .connection_timeout
            .map(Duration::from_millis)
            .unwrap_or(DEFAULT_OTLP_TIMEOUT);
        #[cfg(not(target_arch = "wasm32"))]
        let grpc_transport = match self.otlp_endpoint.as_deref() {
            Some(url) if self.otlp_protocol == OtlpProtocol::Grpc => Some(build_grpc_transport(
                url,
                OtlpGrpcTraceConfig {
                    headers: self.otlp_headers.clone(),
                    timeout: otlp_timeout,
                    otel_trace_semantics_enabled: self.otel_trace_semantics_enabled,
                },
            )?),
            _ => None,
        };
        #[cfg(target_arch = "wasm32")]
        if self.otlp_endpoint.is_some() && self.otlp_protocol == OtlpProtocol::Grpc {
            return Err(TraceExporterError::Builder(
                BuilderErrorKind::InvalidConfiguration(
                    "OTLP gRPC export is not supported on wasm32 targets".to_string(),
                ),
            ));
        }

        let shared_runtime = match self.shared_runtime {
            Some(rt) => rt,
            None => Arc::new(R::new().map_err(|e| {
                TraceExporterError::Builder(BuilderErrorKind::InvalidConfiguration(e.to_string()))
            })?),
        };

        let (dogstatsd, dogstatsd_handle) = self
            .dogstatsd_url
            .and_then(|u| {
                DogStatsDClient::new_with_shared_runtime(Endpoint::from_slice(&u), &*shared_runtime)
                    .ok()
            })
            .unzip();

        let base_url = self.url.as_deref().unwrap_or(DEFAULT_AGENT_URL);

        let agent_url: http::Uri = parse_uri(base_url).map_err(|e: anyhow::Error| {
            TraceExporterError::Builder(BuilderErrorKind::InvalidUri(e.to_string()))
        })?;
        // A scheme-less URL (`localhost:8126`, `*`) parses as a bare authority or path that
        // cannot be turned into an endpoint; reject it here rather than at send time.
        if agent_url.scheme().is_none() {
            return Err(TraceExporterError::Builder(BuilderErrorKind::InvalidUri(
                format!("{base_url}: missing scheme"),
            )));
        }

        let libdatadog_version = tag!("libdatadog_version", env!("CARGO_PKG_VERSION"));

        let capabilities = C::new_client();

        // --- Platform-specific worker setup ---
        // The blocks below spawn background workers via `SharedRuntime`. On
        // native, workers run on the tokio runtime; on wasm, they run on the JS
        // event loop via `spawn_local`. Telemetry remains native-only for now.

        #[cfg(feature = "stats-obfuscation")]
        use libdd_trace_stats::span_concentrator::StatsComputationObfuscationConfig;

        use crate::trace_exporter::stats::StatsComputationConfig;

        // Agentless mode has no Datadog Agent to poll, so we skip
        // starting the `/info` fetcher
        let agentless_enabled = self.agentless_endpoint.is_some();
        let info_endpoint = Endpoint::from_url(add_path(&agent_url, INFO_ENDPOINT)?);
        let (info_fetcher, info_response_observer) =
            AgentInfoFetcher::<C>::new(info_endpoint, Duration::from_secs(5 * 60));
        // TODO(APMSP-3609): consolidate per-mode worker gating (info-fetcher, telemetry,
        // stats concentrator) off the selected export destination in one place.
        // In log-export mode there is no agent to poll; skip spawning the worker
        // entirely so we don't make repeated failing `/info` calls (e.g. in Lambda).
        let info_fetcher_handle = if self.output_to_log || agentless_enabled {
            None
        } else {
            Some(
                shared_runtime
                    .spawn_worker(info_fetcher, self.restart_after_fork)
                    .map_err(|e| {
                        TraceExporterError::Builder(BuilderErrorKind::InvalidConfiguration(
                            e.to_string(),
                        ))
                    })?,
            )
        };
        // The handle is stored in TraceExporterWorkers on both native and wasm so
        // that shutdown_async can stop the worker symmetrically on both targets.

        let mut stats = StatsComputationStatus::Disabled;
        if let Some(bucket_size) = self.stats_bucket_size {
            stats = StatsComputationStatus::DisabledByAgent { bucket_size };
        }

        let mutable_metadata = self.mutable_metadata.unwrap_or_else(|| {
            let mut metadata = MutableMetadata::default();
            debug!("No runtime_id provided to the TraceExporter, generating a new one");
            metadata.runtime_id = uuid::Uuid::new_v4().to_string();
            metadata.into()
        });

        #[cfg(feature = "telemetry")]
        let (telemetry_client, telemetry_handle) = {
            let sessions = self.telemetry_instrumentation_sessions;
            // Telemetry talks to the agent; disable it in agentless and log-export modes, and
            // when the caller collects observations for its own telemetry client.
            #[cfg(feature = "external-observations")]
            let observations_enabled = self.observations;
            #[cfg(not(feature = "external-observations"))]
            let observations_enabled = false;
            let telemetry = self
                .telemetry
                .filter(|_| !(agentless_enabled || self.output_to_log || observations_enabled))
                .map(|telemetry_config| -> Result<_, TraceExporterError> {
                    let mut tb = TelemetryClientBuilder::default()
                        .set_language(&self.language)
                        .set_language_version(&self.language_version)
                        .set_service_name(&self.service)
                        .set_service_version(&self.app_version)
                        .set_env(&self.env)
                        .set_tracer_version(&self.tracer_version)
                        .set_heartbeat(telemetry_config.heartbeat)
                        .set_url(base_url)
                        .set_debug_enabled(telemetry_config.debug_enabled)
                        .set_mutable_metadata(mutable_metadata.clone());
                    if let Some(ref id) = sessions.session_id {
                        tb = tb.set_session_id(id);
                    }
                    if let Some(ref id) = sessions.root_session_id {
                        tb = tb.set_root_session_id(id);
                    }
                    if let Some(ref id) = sessions.parent_session_id {
                        tb = tb.set_parent_session_id(id);
                    }
                    tb.build::<C>().map_err(|e| {
                        TraceExporterError::Builder(BuilderErrorKind::InvalidConfiguration(
                            e.to_string(),
                        ))
                    })
                })
                .transpose()?;
            match telemetry {
                Some((client_tel, worker)) => {
                    let handle = shared_runtime
                        .spawn_worker(worker, self.restart_after_fork)
                        .map_err(|e| {
                            TraceExporterError::Builder(BuilderErrorKind::InvalidConfiguration(
                                e.to_string(),
                            ))
                        })?;
                    if let Err(e) = client_tel.start() {
                        tracing::warn!("Failed to start telemetry: {e}");
                    }
                    (Some(client_tel), Some(handle))
                }
                None => (None, None),
            }
        };

        // Transport selection: agentless is mutually exclusive with both OTLP and a
        // user-supplied agent URL; OTLP and the agent URL may coexist. All exclusion
        // rules are enforced by `validate_export_targets` above, so we can just move the
        // fields out here.
        let otlp_endpoint = self.otlp_endpoint;
        let agentless_endpoint = self.agentless_endpoint;
        let agentless_api_key = self.agentless_api_key;

        let agentless_config = match (agentless_endpoint, agentless_api_key) {
            (Some(url), Some(api_key)) => Some(AgentlessTraceConfig {
                endpoint_url: url,
                api_key,
                timeout: self.agentless_timeout.unwrap_or(DEFAULT_AGENTLESS_TIMEOUT),
                obfuscation_config: self.span_obfuscation_config,
            }),
            _ => None,
        };

        let otlp_headers = self.otlp_headers;
        let instrumentation_scope_name = self.instrumentation_scope_name;
        let instrumentation_scope_version = self.instrumentation_scope_version;

        let otlp = match otlp_endpoint {
            #[cfg(not(target_arch = "wasm32"))]
            Some(_) if self.otlp_protocol == OtlpProtocol::Grpc => {
                let transport = grpc_transport.ok_or_else(|| {
                    TraceExporterError::Builder(BuilderErrorKind::InvalidConfiguration(
                        "OTLP gRPC transport was not initialized".to_string(),
                    ))
                })?;
                Some(OtlpExportMode::Grpc(transport))
            }
            Some(url) => Some(OtlpExportMode::Http(OtlpTraceConfig {
                endpoint_url: url,
                headers: build_otlp_header_map(otlp_headers),
                timeout: otlp_timeout,
                protocol: self.otlp_protocol,
                instrumentation_scope_name: instrumentation_scope_name.clone(),
                instrumentation_scope_version: instrumentation_scope_version.clone(),
                otel_trace_semantics_enabled: self.otel_trace_semantics_enabled,
            })),
            None => None,
        };

        let otlp_metrics_config = self.otlp_metrics_endpoint.map(|url| OtlpMetricsConfig {
            endpoint_url: url,
            headers: build_otlp_header_map(self.otlp_metrics_headers),
            timeout: otlp_timeout,
            protocol: OtlpProtocol::HttpJson,
            otel_trace_semantics_enabled: self.otel_trace_semantics_enabled,
        });

        #[cfg(feature = "stats-obfuscation")]
        let stats_obfuscation_config =
            Arc::new(ArcSwap::from_pointee(StatsComputationObfuscationConfig {
                enabled: otlp_metrics_config.is_some()
                    && self.stats_bucket_size.is_some()
                    && self.client_side_stats_obfuscation_enabled,
                ..Default::default()
            }));

        let metadata = TracerMetadata {
            tracer_version: self.tracer_version,
            language_version: self.language_version,
            language_interpreter: self.language_interpreter,
            language_interpreter_vendor: self.language_interpreter_vendor,
            language: self.language,
            git_commit_sha: self.git_commit_sha,
            mutable_metadata,
            client_computed_stats: self.client_computed_stats,
            client_computed_top_level: self.client_computed_top_level,
            hostname: self.hostname,
            env: self.env,
            app_version: self.app_version,
            service: self.service,
            container_id: self.container_id,
        };

        let base_otlp_resource = || {
            let mut r = OtlpResourceInfo::default();
            r.service = metadata.service.clone();
            r.env = metadata.env.clone();
            r.app_version = metadata.app_version.clone();
            r.language = metadata.language.clone();
            r.tracer_version = metadata.tracer_version.clone();
            r.mutable_metadata = metadata.mutable_metadata.clone();
            r
        };

        // OTLP metrics + stats bucket size: start the concentrator unconditionally (bypass the
        // agent gate) so `check_agent_info` cannot later disable stats.
        let mut otlp_stats_enabled = false;
        if let (Some(metrics_config), Some(bucket_size)) =
            (otlp_metrics_config.clone(), self.stats_bucket_size)
        {
            use crate::otlp::{OtlpStatsExporter, SharedOtlpStatsExporter};
            use libdd_trace_stats::span_concentrator::SpanConcentrator;
            use std::sync::Mutex;
            let span_kinds = crate::trace_exporter::stats::default_stats_eligible_span_kinds();
            let concentrator = Arc::new(Mutex::new(SpanConcentrator::new(
                bucket_size,
                web_time::SystemTime::now(),
                span_kinds,
                libdd_data_pipeline_core::merged_default_peer_tags(
                    &self.peer_tags,
                    self.peer_tags_aggregation,
                ),
                self.stats_cardinality_limits,
                self.additional_metric_tag_keys.clone(),
                #[cfg(feature = "stats-obfuscation")]
                Some(stats_obfuscation_config.clone()),
            )));
            let mut resource = base_otlp_resource();
            resource.hostname = metadata.hostname.clone();
            resource.tracer_tags = self.tracer_tags.clone();
            let worker = OtlpStatsExporter {
                flush_interval: bucket_size,
                concentrator: concentrator.clone(),
                config: metrics_config,
                resource,
                test_token: self.test_session_token.clone(),
                capabilities: capabilities.clone(),
            };
            let (shared, flush_handle) = SharedOtlpStatsExporter::wrap(worker);
            let worker_handle = shared_runtime
                .spawn_worker(shared, self.restart_after_fork)
                .map_err(|e| {
                    TraceExporterError::Builder(BuilderErrorKind::InvalidConfiguration(
                        e.to_string(),
                    ))
                })?;
            stats = StatsComputationStatus::Enabled {
                stats_concentrator: concentrator,
                worker_handle,
                flush_handle,
            };
            otlp_stats_enabled = true;
        }

        // Agentless stats: when a stats intake endpoint and stats computation are both
        // configured, start the concentrator unconditionally (bypass the agent gate, which is
        // never reached in agentless mode) and send the top-level `StatsPayload` directly to the
        // intake. Mutually exclusive with OTLP stats above (both set `stats` to `Enabled`).
        #[cfg(feature = "stats-obfuscation")]
        if let (Some(stats_url), Some(bucket_size)) = (
            self.agentless_stats_endpoint.as_ref(),
            self.stats_bucket_size,
        ) {
            use libdd_trace_stats::stats_exporter::{
                SharedStatsExporter, StatsExporter, StatsMetadata, create_agentless_concentrator,
            };
            use std::sync::Mutex;

            // Agentless stats authenticate with the agentless API key (from
            // `set_agentless_endpoint`).
            let api_key = agentless_config
                .as_ref()
                .map(|c| c.api_key.clone())
                .ok_or_else(|| {
                    TraceExporterError::Builder(BuilderErrorKind::InvalidConfiguration(
                        "Agentless stats export requires an API key; call set_agentless_endpoint \
                         before set_agentless_stats_endpoint"
                            .to_string(),
                    ))
                })?;

            let stats_uri = parse_uri(stats_url).map_err(|e: anyhow::Error| {
                TraceExporterError::Builder(BuilderErrorKind::InvalidUri(e.to_string()))
            })?;
            let mut stats_endpoint = Endpoint::from_url(stats_uri).with_api_key(api_key);
            stats_endpoint.set_timeout_ms(
                u64::try_from(
                    self.agentless_timeout
                        .unwrap_or(DEFAULT_AGENTLESS_TIMEOUT)
                        .as_millis(),
                )
                .unwrap_or(u64::MAX),
            );
            let target = AgentlessStatsTarget {
                endpoint: stats_endpoint,
                version: crate::agentless::stats::agentless_stats_version(
                    &metadata.tracer_version,
                    &metadata.language,
                ),
            };

            let concentrator = Arc::new(Mutex::new(
                create_agentless_concentrator(
                    bucket_size,
                    libdd_data_pipeline_core::merged_default_peer_tags(
                        &self.peer_tags,
                        self.peer_tags_aggregation,
                    ),
                    self.stats_cardinality_limits,
                    self.additional_metric_tag_keys.clone(),
                )
                .map_err(|error| {
                    TraceExporterError::Builder(BuilderErrorKind::InvalidConfiguration(
                        error.to_string(),
                    ))
                })?,
            ));

            // TODO(agentless-stats): the Datadog Agent's stats writer emits the following
            // `datadog.trace_agent.stats_writer.*` metrics via statsd/dogstatsd (not
            // instrumentation-telemetry) in `pkg/trace/writer/stats.go`; port them through the
            // exporter's DogStatsDClient: `client_payloads`, `payloads`, `stats_buckets`,
            // `stats_entries`, `bytes`, `retries`, `splits`, `errors` (counts); `encode_ms`,
            // `flush_duration` (timings); `connection_fill`, `queue_fill` (histograms);
            // `dropped`, `dropped_bytes` (queue-full counts).
            let stats_exporter = StatsExporter::<C, _>::new_agentless(
                bucket_size,
                concentrator.clone(),
                StatsMetadata::from(metadata.clone()),
                target,
                capabilities.clone(),
                #[cfg(feature = "telemetry")]
                None,
                if self.health_metrics_enabled {
                    dogstatsd.clone()
                } else {
                    None
                },
            );
            let (shared, flush_handle) = SharedStatsExporter::wrap(stats_exporter);
            let worker_handle = shared_runtime
                .spawn_worker(shared, self.restart_after_fork)
                .map_err(|e| {
                    TraceExporterError::Builder(BuilderErrorKind::InvalidConfiguration(
                        e.to_string(),
                    ))
                })?;
            stats = StatsComputationStatus::Enabled {
                stats_concentrator: concentrator,
                worker_handle,
                flush_handle,
            };
        }

        let otlp_resource_info = if let Some(mode) = otlp.as_ref() {
            let mut r = base_otlp_resource();
            r.client_computed_stats = metadata.client_computed_stats || otlp_stats_enabled;
            match mode {
                OtlpExportMode::Http(config) => {
                    r.instrumentation_scope_name = config.instrumentation_scope_name.clone();
                    r.instrumentation_scope_version = config.instrumentation_scope_version.clone();
                }
                #[cfg(not(target_arch = "wasm32"))]
                OtlpExportMode::Grpc(_) => {
                    r.instrumentation_scope_name = instrumentation_scope_name;
                    r.instrumentation_scope_version = instrumentation_scope_version;
                }
            }
            r
        } else {
            OtlpResourceInfo::default()
        };

        let log_output = self
            .output_to_log
            .then(|| self.log_max_line_size.unwrap_or(DEFAULT_LOG_MAX_LINE_SIZE));

        let endpoint = {
            let mut endpoint = Endpoint::from_url(agent_url);
            endpoint.set_test_token(self.test_session_token.map(|token| token.into()));
            endpoint.set_timeout_ms(self.connection_timeout.unwrap_or(Endpoint::DEFAULT_TIMEOUT));
            endpoint
        };
        let trace_endpoints = TraceEndpoints::new(&endpoint)?;

        Ok(TraceExporter {
            #[cfg(feature = "external-observations")]
            observations: self.observations,
            endpoint,
            trace_endpoints,
            metadata,
            input_format: self.input_format,
            output_format: self.output_format,
            v1_active: std::sync::atomic::AtomicBool::new(false),
            v1_unavailable_logged: std::sync::Once::new(),
            serializer: TraceSerializer::new(),
            client_computed_top_level: self.client_computed_top_level,
            shared_runtime,
            dogstatsd,
            common_stats_tags: vec![libdatadog_version],
            client_side_stats: StatsComputationConfig {
                status: ArcSwap::new(stats.into()),
                peer_tags_aggregation: self.peer_tags_aggregation,
                stats_cardinality_limits: self.stats_cardinality_limits,
                additional_metric_tag_keys: self.additional_metric_tag_keys,
                #[cfg(feature = "stats-obfuscation")]
                obfuscation_config: stats_obfuscation_config,
                #[cfg(feature = "stats-obfuscation")]
                obfuscation_enabled: self.client_side_stats_obfuscation_enabled,
            },
            previous_info_state: arc_swap::ArcSwapOption::new(None),
            info_response_observer,
            #[cfg(feature = "telemetry")]
            telemetry: ArcSwapOption::from(telemetry_client.map(Arc::new)),
            health_metrics_enabled: self.health_metrics_enabled,
            capabilities,
            workers: TraceExporterWorkers {
                dogstatsd: dogstatsd_handle,
                info_fetcher: info_fetcher_handle,
                #[cfg(feature = "telemetry")]
                telemetry: telemetry_handle,
            },
            agent_payload_response_version: self
                .agent_rates_payload_version_enabled
                .then(AgentResponsePayloadVersion::new),
            otlp,
            otlp_resource_info: ArcSwap::from_pointee(otlp_resource_info),
            agentless_config,
            trace_filterer: ArcSwap::from_pointee(TraceFilterer::with_empty_conf()),
            otlp_stats_enabled,
            log_output,
            restart_after_fork: self.restart_after_fork,
        })
    }

    /// Reject configurations that combine mutually exclusive trace export targets.
    fn validate_export_targets(&self) -> Result<(), TraceExporterError> {
        let otlp_set = self.otlp_endpoint.is_some();
        let agentless_set = self.agentless_endpoint.is_some();
        let agent_url_set = self.url.is_some();
        let log_output_set = self.output_to_log;

        if otlp_set && agentless_set {
            return Err(TraceExporterError::Builder(
                BuilderErrorKind::InvalidConfiguration(
                    "OTLP and agentless trace export cannot both be enabled".to_string(),
                ),
            ));
        }

        if agentless_set && agent_url_set {
            return Err(TraceExporterError::Builder(
                BuilderErrorKind::InvalidConfiguration(
                    "trace agent URL cannot be set when agentless trace export is enabled"
                        .to_string(),
                ),
            ));
        }

        if log_output_set && otlp_set {
            return Err(TraceExporterError::Builder(
                BuilderErrorKind::InvalidConfiguration(
                    "log trace export cannot be combined with OTLP trace export".to_string(),
                ),
            ));
        }

        if log_output_set && agentless_set {
            return Err(TraceExporterError::Builder(
                BuilderErrorKind::InvalidConfiguration(
                    "log trace export cannot be combined with agentless trace export".to_string(),
                ),
            ));
        }

        if !agentless_set && self.agentless_timeout.is_some() {
            return Err(TraceExporterError::Builder(
                BuilderErrorKind::InvalidConfiguration(
                    "agentless timeout was set but no agentless trace endpoint is configured"
                        .to_string(),
                ),
            ));
        }

        if self.agentless_stats_endpoint.is_some() && !agentless_set {
            return Err(TraceExporterError::Builder(
                BuilderErrorKind::InvalidConfiguration(
                    "agentless stats export requires agentless trace export; \
                     call set_agentless_endpoint before set_agentless_stats_endpoint"
                        .to_string(),
                ),
            ));
        }

        if self.agentless_stats_endpoint.is_some() && self.otlp_metrics_endpoint.is_some() {
            return Err(TraceExporterError::Builder(
                BuilderErrorKind::InvalidConfiguration(
                    "agentless stats export and OTLP stats export cannot both be enabled"
                        .to_string(),
                ),
            ));
        }

        // The agentless stats endpoint must be a fully-qualified URL: an `http`/`https`
        // scheme plus a host/authority. A relative path such as `/api/v0.2/stats` parses
        // successfully here, but the background stats worker cannot issue a request
        // against it and would discard the resulting send error in `Worker::run`,
        // silently losing every flush. Fail fast at build time instead.
        if let Some(endpoint) = self.agentless_stats_endpoint.as_deref() {
            let uri = parse_uri(endpoint).map_err(|e: anyhow::Error| {
                TraceExporterError::Builder(BuilderErrorKind::InvalidUri(e.to_string()))
            })?;
            let scheme = uri.scheme_str().ok_or_else(|| {
                TraceExporterError::Builder(BuilderErrorKind::InvalidConfiguration(format!(
                    "agentless stats endpoint {endpoint:?} must include an http(s) scheme"
                )))
            })?;
            if !matches!(scheme, "http" | "https") {
                return Err(TraceExporterError::Builder(
                    BuilderErrorKind::InvalidConfiguration(format!(
                        "agentless stats endpoint {endpoint:?} must use http or https, got {scheme}"
                    )),
                ));
            }
            if uri.host().is_none() {
                return Err(TraceExporterError::Builder(
                    BuilderErrorKind::InvalidConfiguration(format!(
                        "agentless stats endpoint {endpoint:?} must include a host/authority"
                    )),
                ));
            }
        }

        Ok(())
    }

    fn is_inputs_outputs_formats_compatible(
        input: TraceExporterInputFormat,
        output: TraceExporterOutputFormat,
    ) -> bool {
        match input {
            TraceExporterInputFormat::V04 => matches!(
                output,
                TraceExporterOutputFormat::V04
                    | TraceExporterOutputFormat::V05
                    | TraceExporterOutputFormat::V1
            ),
            TraceExporterInputFormat::V05 => matches!(output, TraceExporterOutputFormat::V05),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_info;
    use crate::trace_exporter::error::BuilderErrorKind;
    use httpmock::prelude::*;
    use libdd_capabilities_impl::NativeCapabilities;
    use libdd_shared_runtime::ForkSafeRuntime;

    #[cfg_attr(miri, ignore)]
    #[test]
    fn test_log_output_mode() {
        let mut builder = TraceExporterBuilder::default();
        builder
            .set_service("test")
            .set_input_format(TraceExporterInputFormat::V04)
            .set_output_to_log(None);
        let exporter = builder.build::<NativeCapabilities>().unwrap();
        // Log-output mode is enabled and the agent-info worker is not spawned.
        // (End-to-end send -> bytes is covered by the capability-injecting test in
        // `mod.rs` and the `log_writer` unit tests.)
        assert!(
            exporter.log_output.is_some(),
            "log_output should be set in log-output mode"
        );
        assert!(
            exporter.workers.info_fetcher.is_none(),
            "no agent-info worker should be spawned in log mode"
        );
    }

    #[cfg_attr(miri, ignore = "pure builder/config logic; no unsafe in path")]
    #[test]
    fn set_output_to_log_some_zero_uses_default() {
        // `Some(0)` is coerced to "use the default cap" (a 0 cap would drop every
        // span), which is represented as `None` on the builder field.
        let mut builder = TraceExporterBuilder::default();
        builder.set_output_to_log(Some(0));
        assert!(builder.output_to_log);
        assert_eq!(builder.log_max_line_size, None);
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn test_new() {
        let mut builder = TraceExporterBuilder::default();
        builder
            .set_url("http://192.168.1.1:8127/")
            .set_tracer_version("v0.1")
            .set_language("nodejs")
            .set_language_version("1.0")
            .set_language_interpreter("v8")
            .set_language_interpreter_vendor("node")
            .set_git_commit_sha("797e9ea")
            .set_otlp_endpoint("http://localhost:4318/v1/traces")
            .set_otlp_instrumentation_scope("dd-trace-js", "7.0.0-pre")
            .set_input_format(TraceExporterInputFormat::V04)
            .set_output_format(TraceExporterOutputFormat::V04)
            .set_client_computed_stats()
            .set_restart_after_fork(false);
        #[cfg(feature = "telemetry")]
        builder.enable_telemetry(TelemetryConfig {
            heartbeat: 1000,
            debug_enabled: false,
        });
        let exporter = builder.build::<NativeCapabilities>().unwrap();

        assert_eq!(
            exporter
                .trace_endpoints
                .get(exporter.output_format)
                .url()
                .to_string(),
            "http://192.168.1.1:8127/v0.4/traces"
        );
        assert_eq!(exporter.input_format, TraceExporterInputFormat::V04);
        assert_eq!(exporter.metadata.tracer_version, "v0.1");
        assert_eq!(exporter.metadata.language, "nodejs");
        assert_eq!(exporter.metadata.language_version, "1.0");
        assert_eq!(exporter.metadata.language_interpreter, "v8");
        assert_eq!(exporter.metadata.language_interpreter_vendor, "node");
        assert_eq!(exporter.metadata.git_commit_sha, "797e9ea");
        assert!(exporter.metadata.client_computed_stats);
        #[cfg(not(target_arch = "wasm32"))]
        let otlp_config = match exporter.otlp.as_ref().unwrap() {
            OtlpExportMode::Http(c) => c,
            OtlpExportMode::Grpc(_) => panic!("expected HTTP OTLP mode"),
        };
        #[cfg(target_arch = "wasm32")]
        let OtlpExportMode::Http(otlp_config) = exporter.otlp.as_ref().unwrap();
        assert_eq!(otlp_config.instrumentation_scope_name, "dd-trace-js");
        assert_eq!(otlp_config.instrumentation_scope_version, "7.0.0-pre");
        assert!(!exporter.restart_after_fork);
        #[cfg(feature = "telemetry")]
        assert!(exporter.telemetry.load().is_some());
    }

    #[cfg(feature = "telemetry")]
    #[cfg_attr(miri, ignore)]
    #[test]
    fn mutable_metadata_fallback() {
        // Without a shared handle, `set_runtime_id` and `set_process_tags` seed
        // the exporter's own metadata handle.
        let mut builder = TraceExporterBuilder::default();
        builder
            .set_runtime_id("tracer-id")
            .set_process_tags("key1:val1,key2:val2")
            .enable_telemetry(TelemetryConfig::default());
        let exporter = builder.build::<NativeCapabilities>().unwrap();
        let snapshot = exporter.metadata.mutable_metadata.load();
        assert_eq!(snapshot.runtime_id, "tracer-id");
        assert_eq!(snapshot.process_tags, "key1:val1,key2:val2");

        // With a shared handle, the builder-level setters are ignored: the
        // exporter uses the handle's current values.
        let mut shared = MutableMetadata::default();
        shared.runtime_id = "shared-id".into();
        shared.process_tags = "shared:tag".into();
        let shared: MutableMetadataHandle = shared.into();

        let mut builder = TraceExporterBuilder::default();
        builder
            .set_runtime_id("ignored-id")
            .set_process_tags("ignored:tag")
            .set_mutable_metadata(shared.clone())
            .enable_telemetry(TelemetryConfig::default());
        let exporter = builder.build::<NativeCapabilities>().unwrap();
        let snapshot = exporter.metadata.mutable_metadata.load();
        assert_eq!(snapshot.runtime_id, "shared-id");
        assert_eq!(snapshot.process_tags, "shared:tag");

        // The exporter shares the handle and receives updates
        shared.set_runtime_id("updated-id".into());
        let snapshot = exporter.metadata.mutable_metadata.load();
        assert_eq!(snapshot.runtime_id, "updated-id");
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn test_new_defaults() {
        let builder = TraceExporterBuilder::default();
        let exporter = builder.build::<NativeCapabilities>().unwrap();

        assert_eq!(
            exporter
                .trace_endpoints
                .get(exporter.output_format)
                .url()
                .to_string(),
            "http://127.0.0.1:8126/v0.4/traces"
        );
        assert_eq!(exporter.input_format, TraceExporterInputFormat::V04);
        assert_eq!(exporter.metadata.tracer_version, "");
        assert_eq!(exporter.metadata.language, "");
        assert_eq!(exporter.metadata.language_version, "");
        assert_eq!(exporter.metadata.language_interpreter, "");
        assert!(!exporter.metadata.client_computed_stats);
        assert!(exporter.restart_after_fork);
        #[cfg(feature = "telemetry")]
        assert!(exporter.telemetry.load().is_none());
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn test_set_shared_runtime() {
        let mut builder = TraceExporterBuilder::default();
        let shared_runtime = Arc::new(ForkSafeRuntime::new().unwrap());
        builder.set_shared_runtime(shared_runtime.clone());

        let exporter = builder.build::<NativeCapabilities>().unwrap();

        assert!(Arc::ptr_eq(&exporter.shared_runtime, &shared_runtime));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_builder_error() {
        let mut builder = TraceExporterBuilder::default();
        builder
            .set_url("")
            .set_service("foo")
            .set_env("foo-env")
            .set_tracer_version("v0.1")
            .set_language("nodejs")
            .set_language_version("1.0")
            .set_language_interpreter("v8");

        let exporter = builder.build::<NativeCapabilities>();

        assert!(exporter.is_err());

        let err = match exporter {
            Err(TraceExporterError::Builder(e)) => Some(e),
            _ => None,
        };

        assert_eq!(
            err.unwrap(),
            BuilderErrorKind::InvalidUri("empty string".to_string())
        );
    }

    fn build_with_url(url: &str) -> Result<(), TraceExporterError> {
        let mut builder = TraceExporterBuilder::default();
        builder
            .set_url(url)
            .set_service("foo")
            .set_language("nodejs")
            .set_language_version("1.0");
        builder.build::<NativeCapabilities>().map(|_| ())
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn build_rejects_agent_url_that_cannot_carry_a_path() {
        for url in [
            "localhost:8126",
            "127.0.0.1:8126",
            "[::1]:8126",
            "localhost",
            "example.com",
            ":8126",
            "localhost:abc",
            "*",
        ] {
            let result = std::panic::catch_unwind(|| build_with_url(url));
            assert!(
                matches!(
                    result,
                    Ok(Err(TraceExporterError::Builder(
                        BuilderErrorKind::InvalidUri(_)
                    )))
                ),
                "url {url:?}: expected Err(InvalidUri), got {result:?}"
            );
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn build_accepts_agent_url_with_scheme() {
        for url in [
            "http://localhost:8126",
            "unix:///tmp/apm.socket",
            r"windows:\\.\pipe\datadog-apm",
        ] {
            assert!(build_with_url(url).is_ok(), "url {url:?} should build");
        }
    }

    #[cfg_attr(miri, ignore = "pure builder/config logic; no unsafe in path")]
    #[test]
    fn test_enable_v1_protocol_sets_output_format() {
        let mut builder = TraceExporterBuilder::default();
        builder.enable_v1_protocol();
        assert!(matches!(
            builder.output_format,
            TraceExporterOutputFormat::V1
        ));
    }

    #[cfg_attr(miri, ignore = "pure builder/config logic; no unsafe in path")]
    #[test]
    fn test_v1_input_v05_incompatible() {
        let mut builder = TraceExporterBuilder::default();
        builder
            .set_input_format(TraceExporterInputFormat::V05)
            .set_output_format(TraceExporterOutputFormat::V1);
        let result = builder.build::<NativeCapabilities>();
        assert!(matches!(
            result,
            Err(TraceExporterError::Builder(
                BuilderErrorKind::InvalidConfiguration(_)
            ))
        ));
    }

    fn assert_invalid_config(
        result: Result<TraceExporter<NativeCapabilities, ForkSafeRuntime>, TraceExporterError>,
    ) -> String {
        match result {
            Err(TraceExporterError::Builder(BuilderErrorKind::InvalidConfiguration(msg))) => msg,
            Err(other) => panic!("expected InvalidConfiguration, got {other:?}"),
            Ok(_) => panic!("expected InvalidConfiguration, got Ok"),
        }
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn test_otlp_and_agentless_rejected() {
        let mut builder = TraceExporterBuilder::default();
        builder
            .set_otlp_endpoint("http://localhost:4318/v1/traces")
            .set_agentless_endpoint(
                "https://public-trace-http-intake.logs.datadoghq.com/v1/input",
                "api-key",
            );
        let msg = assert_invalid_config(builder.build::<NativeCapabilities>());
        assert!(
            msg.contains("OTLP") && msg.contains("agentless"),
            "unexpected error message: {msg}"
        );
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn test_agentless_and_agent_url_rejected() {
        let mut builder = TraceExporterBuilder::default();
        builder
            .set_url("http://localhost:8126")
            .set_agentless_endpoint(
                "https://public-trace-http-intake.logs.datadoghq.com/v1/input",
                "api-key",
            );
        let msg = assert_invalid_config(builder.build::<NativeCapabilities>());
        assert!(
            msg.contains("agent URL") && msg.contains("agentless"),
            "unexpected error message: {msg}"
        );
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn test_agentless_timeout_without_endpoint_rejected() {
        let mut builder = TraceExporterBuilder::default();
        builder.set_agentless_timeout(Duration::from_secs(5));
        let msg = assert_invalid_config(builder.build::<NativeCapabilities>());
        assert!(
            msg.contains("agentless timeout"),
            "unexpected error message: {msg}"
        );
    }

    #[cfg(feature = "telemetry")]
    #[cfg_attr(miri, ignore)]
    #[test]
    fn test_agentless_skips_info_fetcher_and_telemetry() {
        let mut builder = TraceExporterBuilder::default();
        builder
            .set_agentless_endpoint(
                "https://public-trace-http-intake.logs.datadoghq.com/v1/input",
                "api-key",
            )
            .enable_telemetry(TelemetryConfig {
                heartbeat: 1000,
                debug_enabled: false,
            });
        let exporter = builder.build::<NativeCapabilities>().unwrap();

        // No `/info` poller is started when there is no agent to poll.
        assert!(exporter.workers.info_fetcher.is_none());
        // Telemetry talks to the agent base URL and is also skipped.
        assert!(exporter.workers.telemetry.is_none());
        assert!(exporter.telemetry.load().is_none());
        // Sanity: the agentless transport is actually configured.
        assert!(exporter.agentless_config.is_some());
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    #[cfg(feature = "stats-obfuscation")]
    fn test_agentless_stats_without_agentless_traces_rejected() {
        let mut builder = TraceExporterBuilder::default();
        builder.set_agentless_stats_endpoint("https://trace.agent.datadoghq.com/api/v0.2/stats");
        let msg = assert_invalid_config(builder.build::<NativeCapabilities>());
        assert!(
            msg.contains("agentless stats") && msg.contains("agentless trace"),
            "unexpected error message: {msg}"
        );
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    #[cfg(feature = "stats-obfuscation")]
    fn test_agentless_stats_with_zero_bucket_size_rejected() {
        let mut builder = TraceExporterBuilder::default();
        builder
            .set_agentless_endpoint(
                "https://public-trace-http-intake.logs.datadoghq.com/v1/input",
                "api-key",
            )
            .set_agentless_stats_endpoint("https://trace.agent.datadoghq.com/api/v0.2/stats")
            .enable_stats(Duration::ZERO);
        let msg = assert_invalid_config(builder.build::<NativeCapabilities>());
        assert!(
            msg.contains("stats bucket size") && msg.contains("greater than zero"),
            "unexpected error message: {msg}"
        );
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    #[cfg(feature = "stats-obfuscation")]
    fn test_agentless_stats_with_otlp_stats_rejected() {
        let mut builder = TraceExporterBuilder::default();
        builder
            .set_agentless_endpoint(
                "https://public-trace-http-intake.logs.datadoghq.com/v1/input",
                "api-key",
            )
            .set_agentless_stats_endpoint("https://trace.agent.datadoghq.com/api/v0.2/stats")
            .set_otlp_metrics_endpoint("http://localhost:4318/v1/metrics");
        let msg = assert_invalid_config(builder.build::<NativeCapabilities>());
        assert!(
            msg.contains("agentless stats") && msg.contains("OTLP"),
            "unexpected error message: {msg}"
        );
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn test_otlp_with_agent_url_allowed() {
        // OTLP + agent URL must coexist (only agentless conflicts with the agent URL).
        let mut builder = TraceExporterBuilder::default();
        builder
            .set_url("http://localhost:8126")
            .set_otlp_endpoint("http://localhost:4318/v1/traces");
        assert!(builder.build::<NativeCapabilities>().is_ok());
    }

    #[cfg(feature = "stats-obfuscation")]
    #[cfg_attr(miri, ignore)]
    #[test]
    fn test_otlp_stats_receive_obfuscation_flag() {
        use libdd_trace_utils::span::v04::SpanBytes;

        fn aggregated_resource(opt_in: bool) -> String {
            let mut builder = TraceExporterBuilder::default();
            builder
                .enable_stats(Duration::from_secs(3600))
                .set_otlp_metrics_endpoint("http://localhost:4318/v1/metrics");
            if opt_in {
                builder.enable_client_side_stats_obfuscation();
            }
            let exporter = builder.build::<NativeCapabilities>().unwrap();
            let status = exporter.client_side_stats.status.load_full();
            let StatsComputationStatus::Enabled {
                stats_concentrator, ..
            } = &*status
            else {
                panic!("OTLP stats concentrator was not enabled");
            };
            let stats_concentrator = stats_concentrator.clone();
            drop(status);

            let span = SpanBytes {
                service: "test-service".into(),
                name: "postgres.query".into(),
                resource: "SELECT * FROM users WHERE id = 42".into(),
                r#type: "sql".into(),
                duration: 1,
                metrics: vec![("_top_level".into(), 1.0)].into(),
                ..Default::default()
            };
            let resource = {
                let mut concentrator = stats_concentrator.lock().unwrap();
                let chunk =
                    libdd_trace_utils::span::RootSpanChunk::new(std::slice::from_ref(&span));
                concentrator.add_span(&libdd_trace_stats::span_concentrator::ChunkSpanView {
                    span: &span,
                    chunk: &chunk,
                });
                let buckets = concentrator.flush_with_otlp_exact(web_time::SystemTime::now(), true);
                buckets[0].bucket.stats[0].resource.clone()
            };
            exporter.shutdown(None).unwrap();
            resource
        }

        assert_eq!(
            aggregated_resource(false),
            "SELECT * FROM users WHERE id = 42"
        );
        assert_eq!(
            aggregated_resource(true),
            "SELECT * FROM users WHERE id = ?"
        );
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn build_with_grpc_protocol_and_endpoint_succeeds() {
        let mut builder = TraceExporterBuilder::default();
        builder
            .set_otlp_endpoint("http://localhost:4317")
            .set_otlp_protocol(OtlpProtocol::Grpc)
            .set_otlp_instrumentation_scope("dd-trace-js", "7.0.0-pre");
        let exporter = builder.build::<NativeCapabilities>().unwrap();
        assert!(matches!(exporter.otlp, Some(OtlpExportMode::Grpc(_))));
        let resource = exporter.otlp_resource_info.load();
        assert_eq!(resource.instrumentation_scope_name, "dd-trace-js");
        assert_eq!(resource.instrumentation_scope_version, "7.0.0-pre");
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn invalid_grpc_endpoint_does_not_start_info_worker() {
        agent_info::clear_cache_for_test();
        let server = MockServer::start();
        let info = server.mock(|when, then| {
            when.method(GET).path("/info");
            then.status(200).body("{}");
        });
        let shared_runtime = Arc::new(ForkSafeRuntime::new().unwrap());
        let mut builder = TraceExporterBuilder::default();
        builder
            .set_shared_runtime(shared_runtime.clone())
            .set_url(&server.base_url())
            .set_otlp_endpoint("https://localhost:4317")
            .set_otlp_protocol(OtlpProtocol::Grpc);

        assert!(builder.build::<NativeCapabilities>().is_err());
        for _ in 0..50 {
            if info.calls() > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(info.calls(), 0);
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn build_with_grpc_protocol_no_endpoint_uses_agent_path() {
        let mut builder = TraceExporterBuilder::default();
        builder.set_otlp_protocol(OtlpProtocol::Grpc);
        let exporter = builder.build::<NativeCapabilities>().unwrap();
        assert!(exporter.otlp.is_none());
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn build_with_grpc_https_endpoint_rejected() {
        let mut builder = TraceExporterBuilder::default();
        builder
            .set_otlp_endpoint("https://localhost:4317")
            .set_otlp_protocol(OtlpProtocol::Grpc);
        assert!(builder.build::<NativeCapabilities>().is_err());
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn test_build_with_v1_starts_inactive() {
        let mut builder = TraceExporterBuilder::default();
        builder
            .set_input_format(TraceExporterInputFormat::V04)
            .enable_v1_protocol();
        let exporter = builder.build::<NativeCapabilities>().unwrap();

        assert!(matches!(
            exporter.output_format,
            TraceExporterOutputFormat::V1
        ));
        assert!(
            !exporter
                .v1_active
                .load(std::sync::atomic::Ordering::Relaxed)
        );
        assert_eq!(
            exporter
                .trace_endpoints
                .get(exporter.effective_output_format())
                .url()
                .to_string(),
            "http://127.0.0.1:8126/v0.4/traces"
        );
    }
}
