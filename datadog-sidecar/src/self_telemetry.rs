// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0
use crate::config::Config;
use crate::log;
use crate::service::SidecarServer;
use crate::service::ffe_flagevaluation_flusher::{
    FLAG_EVALUATION_DEGRADED_EVALUATIONS_METRIC, FLAG_EVALUATION_DROPPED_EVALUATIONS_METRIC,
    FLAG_EVALUATION_PAYLOAD_SPLITS_METRIC, FLAG_EVALUATION_REASON_CARDINALITY_CAP,
    FLAG_EVALUATION_REASON_DEGRADED_CAP, FLAG_EVALUATION_REASON_PAYLOAD_LIMIT,
};
use crate::watchdog::WatchdogHandle;
use libdd_capabilities_impl::NativeCapabilities;
use libdd_ffe::telemetry::flagevaluation::ContextTruncationReason;
use libdd_telemetry::data::metrics::{MetricNamespace, MetricType};
use libdd_telemetry::metrics::ContextKey;
use libdd_telemetry::worker::{LifecycleAction, TelemetryActions, TelemetryWorkerBuilder};
use libdd_types::{MutexExt, tag, tag::Tag};

/// The sidecar runs the telemetry worker on native, so its handle is pinned to
/// [`NativeCapabilities`].
type TelemetryWorkerHandle = libdd_telemetry::worker::TelemetryWorkerHandle<NativeCapabilities>;
use manual_future::ManualFuture;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::select;
use tokio::task::JoinHandle;

struct MetricData<'a> {
    worker: &'a TelemetryWorkerHandle,
    sidecar_watchdog: &'a WatchdogHandle,
    server: &'a SidecarServer,
    submitted_payloads: ContextKey,
    last_submitted_payloads: AtomicU64,
    active_connections: ContextKey,
    memory_usage: ContextKey,
    logs_created: ContextKey,
    trace_api_requests: ContextKey,
    trace_api_responses: ContextKey,
    trace_api_errors: ContextKey,
    trace_api_bytes: ContextKey,
    trace_chunks_sent: ContextKey,
    trace_chunks_dropped: ContextKey,
    trace_payloads_rejected: ContextKey,
    flagevaluation_evaluations_dropped: ContextKey,
    flagevaluation_evaluations_degraded: ContextKey,
    flagevaluation_payload_splits: ContextKey,
    flagevaluation_context_truncated: ContextKey,
    flagevaluation_targeting_key_omitted: ContextKey,
}
impl MetricData<'_> {
    async fn send(&self, key: ContextKey, value: f64, tags: Vec<Tag>) {
        let _ = self
            .worker
            .send_msg(TelemetryActions::AddPoint((value, key, tags)))
            .await;
    }

    async fn collect_and_send(&self) {
        let trace_metrics = self.server.trace_flusher.collect_metrics();
        let flagevaluation_writer_stats = self
            .server
            .ffe_flagevaluation_coalescer
            .collect_writer_stats();

        let submitted_payloads_delta = {
            let mut counters = self.server.connection_counters.lock_or_panic();
            let mut sum = 0u64;
            counters.retain(|weak| {
                if let Some(counter) = weak.upgrade() {
                    sum += counter.load(Ordering::Relaxed);
                    true
                } else {
                    false
                }
            });
            sum.saturating_sub(self.last_submitted_payloads.swap(sum, Ordering::Relaxed))
        };

        let mut futures = vec![
            self.send(
                self.submitted_payloads,
                submitted_payloads_delta as f64,
                vec![],
            ),
            self.send(
                self.active_connections,
                self.server.active_connection_count() as f64,
                vec![],
            ),
            self.send(
                self.memory_usage,
                self.sidecar_watchdog
                    .mem_usage_bytes
                    .load(Ordering::Relaxed) as f64,
                vec![],
            ),
        ];
        for (level, count) in log::MULTI_LOG_FILTER
            .collect_logs_created_count()
            .into_iter()
        {
            #[allow(clippy::unwrap_used)]
            futures.push(self.send(
                self.logs_created,
                count as f64,
                vec![
                    Tag::new("level", level.as_str().to_lowercase()).unwrap(),
                    tag!("src_library", "libdatadog"),
                ],
            ));
        }
        if trace_metrics.api_requests > 0 {
            #[allow(clippy::unwrap_used)]
            futures.push(self.send(
                self.trace_api_requests,
                trace_metrics.api_requests as f64,
                vec![Tag::new("src_library", "libdatadog").unwrap()],
            ));
        }
        if trace_metrics.api_errors_network > 0 {
            futures.push(self.send(
                self.trace_api_errors,
                trace_metrics.api_errors_network as f64,
                vec![tag!("type", "network"), tag!("src_library", "libdatadog")],
            ));
        }
        if trace_metrics.api_errors_timeout > 0 {
            futures.push(self.send(
                self.trace_api_errors,
                trace_metrics.api_errors_timeout as f64,
                vec![tag!("type", "timeout"), tag!("src_library", "libdatadog")],
            ));
        }
        if trace_metrics.api_errors_status_code > 0 {
            futures.push(self.send(
                self.trace_api_errors,
                trace_metrics.api_errors_status_code as f64,
                vec![
                    tag!("type", "status_code"),
                    tag!("src_library", "libdatadog"),
                ],
            ));
        }
        if trace_metrics.bytes_sent > 0 {
            futures.push(self.send(
                self.trace_api_bytes,
                trace_metrics.bytes_sent as f64,
                vec![tag!("src_library", "libdatadog")],
            ));
        }
        if trace_metrics.chunks_sent > 0 {
            futures.push(self.send(
                self.trace_chunks_sent,
                trace_metrics.chunks_sent as f64,
                vec![tag!("src_library", "libdatadog")],
            ));
        }
        if trace_metrics.chunks_dropped > 0 {
            futures.push(self.send(
                self.trace_chunks_dropped,
                trace_metrics.chunks_dropped as f64,
                vec![tag!("src_library", "libdatadog")],
            ));
        }
        if trace_metrics.payloads_rejected > 0 {
            futures.push(self.send(
                self.trace_payloads_rejected,
                trace_metrics.payloads_rejected as f64,
                vec![tag!("src_library", "libdatadog")],
            ));
        }
        for (status_code, count) in &trace_metrics.api_responses_count_per_code {
            #[allow(clippy::unwrap_used)]
            futures.push(self.send(
                self.trace_api_responses,
                *count as f64,
                vec![
                    Tag::new("status_code", status_code.to_string().as_str()).unwrap(),
                    tag!("src_library", "libdatadog"),
                ],
            ));
        }
        if flagevaluation_writer_stats.rows_dropped_degraded_cap > 0 {
            futures.push(self.send(
                self.flagevaluation_evaluations_dropped,
                flagevaluation_writer_stats.rows_dropped_degraded_cap as f64,
                vec![tag!("reason", FLAG_EVALUATION_REASON_DEGRADED_CAP)],
            ));
        }
        if flagevaluation_writer_stats.rows_dropped_payload_limit > 0 {
            futures.push(self.send(
                self.flagevaluation_evaluations_dropped,
                flagevaluation_writer_stats.rows_dropped_payload_limit as f64,
                vec![tag!("reason", FLAG_EVALUATION_REASON_PAYLOAD_LIMIT)],
            ));
        }
        if flagevaluation_writer_stats.rows_degraded_cardinality_cap > 0 {
            futures.push(self.send(
                self.flagevaluation_evaluations_degraded,
                flagevaluation_writer_stats.rows_degraded_cardinality_cap as f64,
                vec![tag!("reason", FLAG_EVALUATION_REASON_CARDINALITY_CAP)],
            ));
        }
        if flagevaluation_writer_stats.rows_degraded_payload_limit > 0 {
            futures.push(self.send(
                self.flagevaluation_evaluations_degraded,
                flagevaluation_writer_stats.rows_degraded_payload_limit as f64,
                vec![tag!("reason", FLAG_EVALUATION_REASON_PAYLOAD_LIMIT)],
            ));
        }
        if flagevaluation_writer_stats.payload_splits > 0 {
            futures.push(self.send(
                self.flagevaluation_payload_splits,
                flagevaluation_writer_stats.payload_splits as f64,
                vec![],
            ));
        }

        for reason in ContextTruncationReason::iter() {
            let count = flagevaluation_writer_stats.context_truncated[reason as usize];
            if count > 0 {
                // Telemetry counters are f64, matching the existing writer counters above.
                if let Ok(reason_tag) = Tag::new("reason", reason.as_str()) {
                    futures.push(self.send(
                        self.flagevaluation_context_truncated,
                        count as f64,
                        vec![reason_tag],
                    ));
                }
            }
        }
        if flagevaluation_writer_stats.targeting_key_omitted > 0 {
            futures.push(self.send(
                self.flagevaluation_targeting_key_omitted,
                flagevaluation_writer_stats.targeting_key_omitted as f64,
                vec![tag!("reason", "invalid")],
            ));
        }
        futures::future::join_all(futures).await;
    }
}

pub fn self_telemetry(server: SidecarServer, watchdog_handle: WatchdogHandle) -> JoinHandle<()> {
    if !Config::get().self_telemetry {
        return tokio::spawn(async move {
            watchdog_handle.wait_for_shutdown().await;
        });
    }

    let (future, completer) = ManualFuture::new();
    server
        .self_telemetry_config
        .lock_or_panic()
        .replace(completer);

    tokio::spawn(async move {
        let submission_interval = tokio::time::interval(Duration::from_secs(60));

        select! {
            _ = watchdog_handle.wait_for_shutdown() => { },
            config = future => {
                let worker_cfg = SelfTelemetry { submission_interval, watchdog_handle, config, server };
                worker_cfg.spawn_worker().await
            },
        }
    })
}

pub struct SelfTelemetry {
    pub submission_interval: tokio::time::Interval,
    pub watchdog_handle: WatchdogHandle,
    pub config: libdd_telemetry::config::Config,
    pub server: SidecarServer,
}

impl SelfTelemetry {
    /// spawn_worker
    ///
    /// should always succeed
    /// not to bring down other functionality if we fail to initialize the internal telemetry
    pub async fn spawn_worker(mut self) {
        let mut builder = TelemetryWorkerBuilder::new_fetch_host(
            "datadog-ipc-helper".to_string(),
            "php".to_string(),
            "SIDECAR".to_string(),
            crate::sidecar_version!().to_string(),
        );
        builder.config = self.config.clone();
        let (worker, join_handle) = builder.spawn::<NativeCapabilities>();

        let metrics = MetricData {
            worker: &worker,
            server: &self.server,
            sidecar_watchdog: &self.watchdog_handle,
            last_submitted_payloads: AtomicU64::new(0),
            submitted_payloads: worker.register_metric_context(
                "server.submitted_payloads".to_string(),
                vec![],
                MetricType::Count,
                true,
                MetricNamespace::Sidecar,
            ),
            active_connections: worker.register_metric_context(
                "server.active_connections".to_string(),
                vec![],
                MetricType::Gauge,
                true,
                MetricNamespace::Sidecar,
            ),
            memory_usage: worker.register_metric_context(
                "server.memory_usage".to_string(),
                vec![],
                MetricType::Distribution,
                true,
                MetricNamespace::Sidecar,
            ),
            logs_created: worker.register_metric_context(
                "logs_created".to_string(),
                vec![],
                MetricType::Count,
                true,
                MetricNamespace::General,
            ),
            trace_api_requests: worker.register_metric_context(
                "trace_api.requests".to_string(),
                vec![],
                MetricType::Count,
                true,
                MetricNamespace::Tracers,
            ),
            trace_api_responses: worker.register_metric_context(
                "trace_api.responses".to_string(),
                vec![],
                MetricType::Count,
                true,
                MetricNamespace::Tracers,
            ),
            trace_api_errors: worker.register_metric_context(
                "trace_api.errors".to_string(),
                vec![],
                MetricType::Count,
                true,
                MetricNamespace::Tracers,
            ),
            trace_api_bytes: worker.register_metric_context(
                "trace_api.bytes".to_string(),
                vec![],
                MetricType::Distribution,
                true,
                MetricNamespace::Tracers,
            ),
            trace_chunks_sent: worker.register_metric_context(
                "trace_chunks_sent".to_string(),
                vec![],
                MetricType::Count,
                true,
                MetricNamespace::Tracers,
            ),
            trace_chunks_dropped: worker.register_metric_context(
                "trace_chunks_dropped".to_string(),
                vec![],
                MetricType::Count,
                true,
                MetricNamespace::Tracers,
            ),
            trace_payloads_rejected: worker.register_metric_context(
                "server.trace_payloads_rejected".to_string(),
                vec![],
                MetricType::Count,
                true,
                MetricNamespace::Sidecar,
            ),
            flagevaluation_evaluations_dropped: worker.register_metric_context(
                FLAG_EVALUATION_DROPPED_EVALUATIONS_METRIC.to_string(),
                vec![],
                MetricType::Count,
                true,
                MetricNamespace::Tracers,
            ),
            flagevaluation_evaluations_degraded: worker.register_metric_context(
                FLAG_EVALUATION_DEGRADED_EVALUATIONS_METRIC.to_string(),
                vec![],
                MetricType::Count,
                true,
                MetricNamespace::Tracers,
            ),
            flagevaluation_payload_splits: worker.register_metric_context(
                FLAG_EVALUATION_PAYLOAD_SPLITS_METRIC.to_string(),
                vec![],
                MetricType::Count,
                true,
                MetricNamespace::Tracers,
            ),
            flagevaluation_context_truncated: worker.register_metric_context(
                "flagevaluation.context.truncated".to_string(),
                vec![],
                MetricType::Count,
                true,
                MetricNamespace::Tracers,
            ),
            flagevaluation_targeting_key_omitted: worker.register_metric_context(
                "flagevaluation.targeting_key.omitted".to_string(),
                vec![],
                MetricType::Count,
                true,
                MetricNamespace::Tracers,
            ),
        };

        let _ = worker
            .send_msg(TelemetryActions::Lifecycle(LifecycleAction::Start))
            .await;
        loop {
            select! {
                _ = self.submission_interval.tick() => {
                    metrics.collect_and_send().await;
                    let _ = worker.send_msg(TelemetryActions::Lifecycle(LifecycleAction::FlushMetricAggr)).await;
                    let _ = worker.send_msg(TelemetryActions::Lifecycle(LifecycleAction::FlushData)).await;
                },
                _ = self.watchdog_handle.wait_for_shutdown() => {
                    metrics.collect_and_send().await;
                    let _ = worker.send_msg(TelemetryActions::Lifecycle(LifecycleAction::Stop)).await;
                    let _ = join_handle.await;
                    return
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::{
        FfeFlagEvaluationBatch, FfeFlagEvaluationEvent, FfeTelemetryContext, FlagEvalEventContext,
        FlagKey,
    };
    use crate::watchdog::Watchdog;
    use httpmock::{Method::POST, MockServer};
    use libdd_telemetry::config::TelemetryEndpoint;
    use libdd_types::Endpoint;
    use serde_json::{Value, json};

    fn contains_expected_omission_metric(value: &Value) -> bool {
        match value {
            Value::Object(fields)
                if fields.get("metric") == Some(&json!("flagevaluation.context.truncated")) =>
            {
                value["namespace"] == "tracers"
                    && value["type"] == "count"
                    && value["tags"] == json!(["reason:max_value_length"])
                    && value["points"].as_array().is_some_and(|points| {
                        points.len() == 1 && points[0][1].as_f64() == Some(14.0)
                    })
            }
            Value::Object(fields) => fields.values().any(contains_expected_omission_metric),
            Value::Array(values) => values.iter().any(contains_expected_omission_metric),
            _ => false,
        }
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn context_omissions_emit_weighted_metric_with_reason() {
        let http = MockServer::start_async().await;
        let metric = http
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/telemetry/proxy/api/v2/apmtelemetry")
                    .is_true(|request| {
                        serde_json::from_slice::<Value>(request.body_ref())
                            .is_ok_and(|body| contains_expected_omission_metric(&body))
                    });
                then.status(202);
            })
            .await;
        // Also acknowledge unrelated lifecycle and EVP requests from the real workers.
        let _other = http
            .mock_async(|when, then| {
                when.method(POST).is_true(|request| {
                    serde_json::from_slice::<Value>(request.body_ref())
                        .is_ok_and(|body| !contains_expected_omission_metric(&body))
                });
                then.status(202);
            })
            .await;
        let server = SidecarServer::default();
        let row = FfeFlagEvaluationEvent {
            timestamp: 1_760_000_000_000,
            first_evaluation: 1_760_000_000_000,
            last_evaluation: 1_760_000_000_000,
            evaluation_count: 7,
            flag: FlagKey {
                key: "test-flag".into(),
            },
            variant: None,
            allocation: None,
            targeting_rule: None,
            targeting_key: Some("test-user".into()),
            context: Some(FlagEvalEventContext {
                evaluation: Some(json!({"oversized": "x".repeat(257)}).to_string()),
                dd: None,
            }),
            error: None,
            runtime_default_used: false,
            features: None,
            observe_full_evaluation_data: true,
            is_degraded: false,
            field_omissions: Default::default(),
        };
        server.ffe_flagevaluation_coalescer.enqueue(
            NativeCapabilities::new(),
            Endpoint::from_url(
                http.url("/evp_proxy/v2/api/v2/flagevaluation")
                    .parse()
                    .unwrap(),
            ),
            FfeFlagEvaluationBatch {
                context: FfeTelemetryContext {
                    service: "svc".into(),
                    env: "test".into(),
                    version: "1".into(),
                },
                flag_evaluations: vec![row.clone(), row],
            }
            .into(),
            Some("dd-trace-php"),
            "test",
        );
        server
            .ffe_flagevaluation_coalescer
            .flush_now(NativeCapabilities::new())
            .await;
        let (shutdown, receiver) = tokio::sync::mpsc::channel(1);
        let mut watchdog = Watchdog::from_receiver(receiver);
        watchdog.max_memory_usage_bytes = usize::MAX;
        let watchdog_handle = watchdog.spawn_watchdog(server.clone());
        shutdown.send(()).await.unwrap();
        watchdog_handle.wait_for_shutdown().await;
        let mut config = libdd_telemetry::config::Config::default();
        config
            .set_endpoint(TelemetryEndpoint {
                url: Some(http.url("/")),
                ..Default::default()
            })
            .unwrap();
        // The ready shutdown signal drives one final collection and waits for HTTP completion.
        let telemetry = SelfTelemetry {
            submission_interval: tokio::time::interval_at(
                tokio::time::Instant::now() + Duration::from_secs(60),
                Duration::from_secs(60),
            ),
            watchdog_handle,
            config,
            server,
        };
        tokio::time::timeout(Duration::from_secs(10), telemetry.spawn_worker())
            .await
            .unwrap();
        metric.assert_calls_async(1).await;
    }
}
