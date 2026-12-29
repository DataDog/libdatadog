// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

pub mod http_client;
pub mod metric_ring;
mod scheduler;
pub mod store;

use crate::{
    config::Config,
    data::{
        self, Application, Dependency, Endpoint, Host, Integration, Log, Payload, ProductState,
        Telemetry,
    },
    metrics::{ContextKey, MetricBuckets, MetricContexts},
};

use crate::worker::metric_ring::MetricRing;

use async_trait::async_trait;
use bytes::Bytes;
use libdd_capabilities::{HttpClientCapability, HttpError, MaybeSend, SleepCapability};
use libdd_shared_runtime::Worker;
use libdd_types::tag::Tag;

use std::iter::Sum;
use std::marker::PhantomData;
use std::ops::Add;
use std::{collections::HashSet, fmt::Debug, time::Duration};
use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    ops::ControlFlow,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
// `web_time` re-exports `std::time::Instant`/`SystemTime` on native and
// provides Performance.now()/Date.now()-backed shims on wasm32. We use
// `time::Instant` and `time::SystemTime` through this module-local alias so
// the wasm runtime doesn't hit `time not implemented on this platform`.
use web_time as time;

#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Condvar, Mutex};

use crate::metrics::MetricBucketStats;
use futures::channel::oneshot;
use http::{HeaderValue, header};
use libdd_types::mutable_metadata::{MutableMetadata, MutableMetadataHandle};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
#[cfg(not(target_arch = "wasm32"))]
use tokio::{runtime, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::debug;

const CONTINUE: ControlFlow<()> = ControlFlow::Continue(());
const BREAK: ControlFlow<()> = ControlFlow::Break(());

fn time_now() -> f64 {
    time::SystemTime::UNIX_EPOCH
        .elapsed()
        .unwrap_or_default()
        .as_secs_f64()
}

macro_rules! telemetry_worker_log {
    ($worker:expr , ERROR , $fmt_str:tt, $($arg:tt)*) => {
        {
            debug!(
                worker.runtime_id = %$worker.mutable_metadata.load().runtime_id,
                worker.debug_logging = $worker.config.telemetry_debug_logging_enabled,
                $fmt_str,
                $($arg)*
            );
            if $worker.config.telemetry_debug_logging_enabled {
                eprintln!(concat!("{}: Telemetry worker ERROR: ", $fmt_str), time_now(), $($arg)*);
            }
        }
    };
    ($worker:expr , DEBUG , $fmt_str:tt, $($arg:tt)*) => {
        {
            debug!(
                worker.runtime_id = %$worker.mutable_metadata.load().runtime_id,
                worker.debug_logging = $worker.config.telemetry_debug_logging_enabled,
                $fmt_str,
                $($arg)*
            );
            if $worker.config.telemetry_debug_logging_enabled {
                eprintln!(concat!("{}: Telemetry worker DEBUG: ", $fmt_str), time_now(), $($arg)*);
            }
        }
    };
}

#[derive(Debug, Serialize, Deserialize)]
pub enum TelemetryActions {
    AddPoint((f64, ContextKey, Vec<Tag>)),
    AddConfig(data::Configuration),
    AddDependency(Dependency),
    AddIntegration(Integration),
    AddProductChange((String, ProductState)),
    AddLog((LogIdentifier, Log)),
    AddEndpoint(Endpoint),
    Lifecycle(LifecycleAction),
    #[serde(skip)]
    CollectStats(oneshot::Sender<TelemetryWorkerStats>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LifecycleAction {
    Start,
    Stop,
    FlushMetricAggr,
    FlushData,
    ExtendedHeartbeat,
}

/// Identifies a logging location uniquely
///
/// The identifier is a single 64 bit integer to save space an memory
/// and to be able to generic on the way different languages handle
#[derive(Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LogIdentifier {
    // Collisions? Never heard of them
    pub identifier: u64,
}

// Holds the current state of the telemetry worker
#[derive(Debug)]
struct TelemetryWorkerData {
    started: bool,
    dependencies: store::Store<data::Dependency, data::DependencyKey>,
    configurations: store::Store<data::Configuration>,
    integrations: store::Store<data::Integration>,
    endpoints: store::Store<data::Endpoint>,
    endpoints_is_first: bool,
    products: data::Products,
    products_pending: HashSet<String>,
    logs: store::QueueHashMap<LogIdentifier, Log>,
    metric_contexts: MetricContexts,
    metric_buckets: MetricBuckets,
    host: Host,
    app: Application,
    install_signature: Option<data::InstallSignature>,
}

/// `C` is the capability bundle. Leaf crates pin it to a concrete type
/// (`NativeCapabilities` on native, `WasmCapabilities` on wasm).
pub struct TelemetryWorker<C: HttpClientCapability + SleepCapability + MaybeSend + Sync + 'static> {
    flavor: TelemetryWorkerFlavor,
    config: Config,
    mailbox: mpsc::Receiver<TelemetryActions>,
    cancellation_token: CancellationToken,
    seq_id: AtomicU64,
    mutable_metadata: MutableMetadataHandle,
    capabilities: C,
    metrics_flush_interval: Duration,
    deadlines: scheduler::Scheduler<LifecycleAction>,
    data: TelemetryWorkerData,
    next_action: Option<TelemetryActions>,
    stopped: bool,
    /// Shared with the handle: producers publish metric points here instead of the mailbox, and
    /// this worker batch-drains them into `data.metric_buckets` (see `metric_ring`).
    metric_ring: Arc<MetricRing>,
}

impl<C: HttpClientCapability + SleepCapability + MaybeSend + Sync + 'static> Debug
    for TelemetryWorker<C>
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelemetryWorker")
            .field("flavor", &self.flavor)
            .field("config", &self.config)
            .field("mailbox", &self.mailbox)
            .field("cancellation_token", &self.cancellation_token)
            .field("seq_id", &self.seq_id)
            .field("mutable_metadata", &self.mutable_metadata)
            .field("metrics_flush_interval", &self.metrics_flush_interval)
            .field("deadlines", &self.deadlines)
            .field("data", &self.data)
            .finish()
    }
}

#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
impl<C: HttpClientCapability + SleepCapability + MaybeSend + Sync + 'static> Worker
    for TelemetryWorker<C>
{
    async fn trigger(&mut self) {
        if self.next_action.is_some() {
            // An action is already available and hasn't been executed
            return;
        }
        if self.stopped {
            // Channel is closed and Stop has already been dispatched. Park forever to avoid
            // a hot loop re-emitting Lifecycle::Stop on every iteration; the runtime will
            // tear the worker down via the handle.
            debug!(
                worker.runtime_id = %self.mutable_metadata.load().runtime_id,
                "Telemetry worker mailbox closed; parking until shutdown"
            );
            std::future::pending::<()>().await;
        }
        // Wait for the next action and store it
        let action = self.recv_next_action().await;
        self.next_action = Some(action);
    }

    // Processes a single action from the state machine
    async fn run(&mut self) {
        // Take the action that was stored by trigger()
        if let Some(action) = self.next_action.take() {
            debug!(
                worker.runtime_id = %self.mutable_metadata.load().runtime_id,
                action = ?action,
                "Received telemetry action"
            );

            // When running as a [libdd_shared_runtime::Worker] Shutdown is handled by stopping the
            // Worker from the handle and not by sending stop action
            let _action_result = match self.flavor {
                TelemetryWorkerFlavor::Full => self.dispatch_action(action).await,
                TelemetryWorkerFlavor::MetricsLogs => {
                    self.dispatch_metrics_logs_action(action).await
                }
            };
        }
    }

    /// Reset the worker state in the child process after a fork.
    ///
    /// Discards inherited observations and dedupe history without sending anything. Metrics/logs
    /// workers preserve the final requested lifecycle state from staged and queued control actions.
    /// The child's sequence starts at one; the host must install its new identity before restarting
    /// the worker.
    ///
    /// If a producer thread did not survive the fork, the child cannot drain past a metric slot
    /// that thread reserved but did not publish. Pausing the worker alone does not pause producers.
    fn reset(&mut self) {
        self.seq_id.store(1, Ordering::Relaxed);
        let mut started = self.data.started;
        // Apply staged control before queued control, without flushing inherited data on Stop.
        let staged = self.next_action.take();
        let queued = std::iter::from_fn(|| self.mailbox.try_recv().ok());
        for action in staged.into_iter().chain(queued) {
            match action {
                TelemetryActions::Lifecycle(LifecycleAction::Start) => started = true,
                TelemetryActions::Lifecycle(LifecycleAction::Stop) => started = false,
                _ => {}
            }
        }

        // A queued Start or staged flush must not leave the child's metrics worker dormant.
        if matches!(self.flavor, TelemetryWorkerFlavor::MetricsLogs) {
            self.data.started = started;
            self.deadlines.clear_pending();
            if started {
                let _ = self
                    .deadlines
                    .schedule_event(LifecycleAction::FlushMetricAggr);
                let _ = self.deadlines.schedule_event(LifecycleAction::FlushData);
            }
        }

        // Forked children must not send app-started, and app-closing only ends the lifecycle
        // app-started opened, so a worker kept across fork emits neither in the child.
        self.config.emit_app_lifecycle = false;

        // Clear all unbuffered telemetry data; the child must not send pre-fork data.
        self.data.logs = store::QueueHashMap::default();
        self.data.metric_buckets = MetricBuckets::default();
        // Discard points published to the ring buffer before the fork (single-threaded here).
        self.metric_ring.drain(|_, _, _| {});
        self.data.dependencies.clear();
        self.data.integrations.clear();
        self.data.configurations.clear();
        self.data.endpoints.clear();
        self.data.endpoints_is_first = true;
        self.data.products.clear();
        self.data.products_pending.clear();
    }

    async fn shutdown(&mut self) {
        // Drain queued actions before Stop so the final flush includes anything
        // enqueued between the last runloop tick and shutdown.
        for _ in 0..self.mailbox.len() {
            if let Ok(action) = self.mailbox.try_recv() {
                let _ = match self.flavor {
                    TelemetryWorkerFlavor::Full => self.dispatch_action(action).await,
                    TelemetryWorkerFlavor::MetricsLogs => {
                        self.dispatch_metrics_logs_action(action).await
                    }
                };
            }
        }

        let stop_action = TelemetryActions::Lifecycle(LifecycleAction::Stop);
        let _action_result = match self.flavor {
            TelemetryWorkerFlavor::Full => self.dispatch_action(stop_action).await,
            TelemetryWorkerFlavor::MetricsLogs => {
                self.dispatch_metrics_logs_action(stop_action).await
            }
        };
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct TelemetryWorkerStats {
    pub dependencies_stored: u32,
    pub dependencies_unflushed: u32,
    pub configurations_stored: u32,
    pub configurations_unflushed: u32,
    pub integrations_stored: u32,
    pub integrations_unflushed: u32,
    pub logs: u32,
    pub metric_contexts: u32,
    pub metric_buckets: MetricBucketStats,
}

impl Add for TelemetryWorkerStats {
    type Output = Self;

    fn add(self, rhs: Self) -> Self::Output {
        TelemetryWorkerStats {
            dependencies_stored: self.dependencies_stored + rhs.dependencies_stored,
            dependencies_unflushed: self.dependencies_unflushed + rhs.dependencies_unflushed,
            configurations_stored: self.configurations_stored + rhs.configurations_stored,
            configurations_unflushed: self.configurations_unflushed + rhs.configurations_unflushed,
            integrations_stored: self.integrations_stored + rhs.integrations_stored,
            integrations_unflushed: self.integrations_unflushed + rhs.integrations_unflushed,
            logs: self.logs + rhs.logs,
            metric_contexts: self.metric_contexts + rhs.metric_contexts,
            metric_buckets: MetricBucketStats {
                buckets: self.metric_buckets.buckets + rhs.metric_buckets.buckets,
                series: self.metric_buckets.series + rhs.metric_buckets.series,
                series_points: self.metric_buckets.series_points + rhs.metric_buckets.series_points,
                distributions: self.metric_buckets.distributions + rhs.metric_buckets.distributions,
                distributions_points: self.metric_buckets.distributions_points
                    + rhs.metric_buckets.distributions_points,
            },
        }
    }
}

impl Sum for TelemetryWorkerStats {
    fn sum<I: Iterator<Item = Self>>(iter: I) -> Self {
        iter.fold(Self::default(), |a, b| a + b)
    }
}

mod serialize {
    use crate::data;
    use http::HeaderValue;
    #[allow(clippy::declare_interior_mutable_const)]
    pub const CONTENT_TYPE_VALUE: HeaderValue = libdd_types::header::APPLICATION_JSON;
    pub fn serialize(telemetry: &data::Telemetry) -> anyhow::Result<Vec<u8>> {
        Ok(serde_json::to_vec(telemetry)?)
    }
}

impl<C: HttpClientCapability + SleepCapability + MaybeSend + Sync + 'static> TelemetryWorker<C> {
    fn log_err(&self, err: &anyhow::Error) {
        telemetry_worker_log!(self, ERROR, "{}", err);
    }

    /// Queues a log, or bumps the count of the identical queued one.
    ///
    /// Logs stay queued until a send succeeds, so the queue is capped at [`MAX_ITEMS`]: a new log
    /// evicts the oldest one when it is full.
    fn add_log(&mut self, identifier: LogIdentifier, log: Log) {
        let logs = &mut self.data.logs;
        // The extra lookup only runs once the queue is full.
        if logs.len() >= MAX_ITEMS && logs.get(&identifier).is_none() {
            logs.pop_front();
        }
        let (l, new) = logs.get_mut_or_insert(identifier, log);
        if !new {
            l.count += 1;
        }
    }

    /// Fold one batch of published metric points into the aggregation buckets.
    fn drain_metric_ring(&mut self) {
        // Clone the Arc so the drain closure can mutably borrow `data.metric_buckets` without also
        // borrowing `self.metric_ring`.
        let ring = self.metric_ring.clone();
        let buckets = &mut self.data.metric_buckets;
        ring.drain(|value, key, extra_tags| buckets.add_point(key, value, extra_tags));
    }

    /// Drain any ring-buffered points, then roll the aggregation buckets into series/distributions.
    fn flush_metric_aggregates(&mut self) {
        self.drain_metric_ring();
        self.data.metric_buckets.flush_aggregates();
    }

    async fn recv_next_action(&mut self) -> TelemetryActions {
        let action = loop {
            // Fold any points published to the ring buffer into the aggregates before we wait.
            self.drain_metric_ring();

            if let Some((deadline, deadline_action)) = self.deadlines.next_deadline() {
                let deadline_action = *deadline_action;
                // If deadline passed, service any already-queued mailbox action first, then
                // return the associated action.
                // This avoids pathological cases with a very short heartbeat, which would hang a
                // synchronous flush()/stop() (whose FlushData/CollectStats never get processed).
                let Some(remaining) = deadline.checked_duration_since(time::Instant::now()) else {
                    if let Ok(mailbox_action) = self.mailbox.try_recv() {
                        return mailbox_action;
                    }
                    return TelemetryActions::Lifecycle(deadline_action);
                };

                let sleeper = <C as SleepCapability>::new();
                tokio::select! {
                    biased;
                    mailbox_action = self.mailbox.recv() => break mailbox_action,
                    _ = sleeper.sleep(remaining) => return TelemetryActions::Lifecycle(deadline_action),
                    _ = self.metric_ring.notified() => (),
                }
            } else {
                tokio::select! {
                    biased;
                    mailbox_action = self.mailbox.recv() => break mailbox_action,
                    _ = self.metric_ring.notified() => (),
                }
            }
            // `Notify::notified()` resolves immediately without consuming tokio coop budget when a
            // permit is already stored. Yield here so the outer `PausableWorker` select can poll
            // for pause or flush commands and other tasks on the shared runtime can run.
            tokio::task::yield_now().await;
        };

        action.unwrap_or_else(|| {
            // the worker handle no longer lives - remove restartable here to avoid leaks
            self.config.restartable = false;
            self.stopped = true;
            TelemetryActions::Lifecycle(LifecycleAction::Stop)
        })
    }

    async fn dispatch_metrics_logs_action(&mut self, action: TelemetryActions) -> ControlFlow<()> {
        telemetry_worker_log!(self, DEBUG, "Handling metric action {:?}", action);
        use LifecycleAction::*;
        use TelemetryActions::*;
        match action {
            Lifecycle(Start) => {
                if !self.data.started {
                    #[allow(clippy::unwrap_used)]
                    self.deadlines
                        .schedule_event(LifecycleAction::FlushMetricAggr)
                        .unwrap();

                    #[allow(clippy::unwrap_used)]
                    self.deadlines
                        .schedule_event(LifecycleAction::FlushData)
                        .unwrap();
                    self.data.started = true;
                }
            }
            AddLog((identifier, log)) => self.add_log(identifier, log),
            AddPoint((point, key, extra_tags)) => {
                self.data.metric_buckets.add_point(key, point, extra_tags)
            }
            Lifecycle(FlushMetricAggr) => {
                self.flush_metric_aggregates();

                #[allow(clippy::unwrap_used)]
                self.deadlines
                    .schedule_event(LifecycleAction::FlushMetricAggr)
                    .unwrap();
            }
            Lifecycle(FlushData) => {
                if !(self.data.started || self.config.restartable) {
                    return CONTINUE;
                }

                #[allow(clippy::unwrap_used)]
                self.deadlines
                    .schedule_event(LifecycleAction::FlushData)
                    .unwrap();

                let batch = self.build_observability_batch();
                if !batch.is_empty() {
                    let payload = data::Payload::MessageBatch(batch);
                    match self.send_payload(&payload).await {
                        Ok(()) => self.payload_sent_success(&payload),
                        Err(e) => self.log_err(&e),
                    }
                }
            }
            AddConfig(_)
            | AddDependency(_)
            | AddIntegration(_)
            | AddProductChange(_)
            | AddEndpoint(_)
            | Lifecycle(ExtendedHeartbeat) => {}
            Lifecycle(Stop) => {
                if !self.data.started {
                    return BREAK;
                }
                self.flush_metric_aggregates();

                let batch = self.build_observability_batch();
                if !batch.is_empty() {
                    let payload = data::Payload::MessageBatch(batch);
                    match self.send_payload(&payload).await {
                        Ok(()) => {
                            if self.config.restartable {
                                self.payload_sent_success(&payload)
                            }
                        }
                        Err(e) => self.log_err(&e),
                    }
                }

                self.data.started = false;
                if !self.config.restartable {
                    self.deadlines.clear_pending();
                }
                return BREAK;
            }
            CollectStats(stats_sender) => {
                stats_sender.send(self.stats()).ok();
            }
        };
        CONTINUE
    }

    async fn dispatch_action(&mut self, action: TelemetryActions) -> ControlFlow<()> {
        telemetry_worker_log!(self, DEBUG, "Handling action {:?}", action);

        use LifecycleAction::*;
        use TelemetryActions::*;
        match action {
            Lifecycle(Start) => {
                if !self.data.started {
                    if self.config.emit_app_lifecycle {
                        let app_started = data::Payload::AppStarted(self.build_app_started());
                        match self.send_payload(&app_started).await {
                            Ok(()) => self.payload_sent_success(&app_started),
                            Err(err) => self.log_err(&err),
                        }
                    }

                    #[allow(clippy::unwrap_used)]
                    self.deadlines
                        .schedule_event(LifecycleAction::FlushMetricAggr)
                        .unwrap();

                    #[allow(clippy::unwrap_used)]
                    // flush data should be last to previously flushed metrics are sent
                    self.deadlines
                        .schedule_event(LifecycleAction::FlushData)
                        .unwrap();

                    #[allow(clippy::unwrap_used)]
                    self.deadlines
                        .schedule_event(LifecycleAction::ExtendedHeartbeat)
                        .unwrap();
                    self.data.started = true;
                }
            }
            AddDependency(dep) => self.data.dependencies.insert(dep),
            AddIntegration(integration) => self.data.integrations.insert(integration),
            AddProductChange((name, state)) => {
                // `Vec` storage never runs out of capacity.
                let _ = self.data.products.insert(name.clone(), state);
                self.data.products_pending.insert(name);
            }
            AddConfig(cfg) => self.data.configurations.insert(cfg),
            AddEndpoint(endpoint) => {
                self.data.endpoints.insert(endpoint);
            }
            AddLog((identifier, log)) => self.add_log(identifier, log),
            AddPoint((point, key, extra_tags)) => {
                self.data.metric_buckets.add_point(key, point, extra_tags)
            }
            Lifecycle(FlushMetricAggr) => {
                self.flush_metric_aggregates();

                #[allow(clippy::unwrap_used)]
                self.deadlines
                    .schedule_event(LifecycleAction::FlushMetricAggr)
                    .unwrap();
            }
            Lifecycle(FlushData) => {
                if !(self.data.started || self.config.restartable) {
                    return CONTINUE;
                }

                #[allow(clippy::unwrap_used)]
                self.deadlines
                    .schedule_event(LifecycleAction::FlushData)
                    .unwrap();

                let mut batch = self.build_app_events_batch();
                let payload = if batch.is_empty() {
                    data::Payload::AppHeartbeat(())
                } else {
                    batch.push(data::Payload::AppHeartbeat(()));
                    data::Payload::MessageBatch(batch)
                };
                match self.send_payload(&payload).await {
                    Ok(()) => self.payload_sent_success(&payload),
                    Err(err) => self.log_err(&err),
                }

                let batch = self.build_observability_batch();
                if !batch.is_empty() {
                    let payload = data::Payload::MessageBatch(batch);
                    match self.send_payload(&payload).await {
                        Ok(()) => self.payload_sent_success(&payload),
                        Err(err) => self.log_err(&err),
                    }
                }
            }
            Lifecycle(ExtendedHeartbeat) => {
                // Flush the data before submitting a heartbeat to ensure completeness.
                let delta = self.build_app_events_batch();
                if !delta.is_empty() {
                    let payload = data::Payload::MessageBatch(delta);
                    match self.send_payload(&payload).await {
                        Ok(()) => self.payload_sent_success(&payload),
                        Err(err) => self.log_err(&err),
                    }
                }

                self.data.dependencies.unflush_stored();
                self.data.integrations.unflush_stored();
                self.data.configurations.unflush_stored();

                let extended_hb =
                    data::Payload::AppExtendedHeartbeat(self.build_extended_heartbeat());
                match self.send_payload(&extended_hb).await {
                    Ok(()) => self.payload_sent_success(&extended_hb),
                    Err(err) => self.log_err(&err),
                }

                if !self.data.products.is_empty() {
                    let products = self
                        .data
                        .products
                        .iter()
                        .map(|(name, state)| (name.clone(), state.clone()))
                        .collect();
                    let product_change =
                        data::Payload::AppProductChange(data::AppProductChange { products });
                    match self.send_payload(&product_change).await {
                        Ok(()) => self.payload_sent_success(&product_change),
                        Err(err) => self.log_err(&err),
                    }
                }
                // Only re-schedule self. Resetting `FlushData` here would replace its
                // existing deadline with `now + heartbeat_interval`, starving FlushData
                // when `extended_heartbeat_interval < heartbeat_interval` because each
                // ExtendedHeartbeat firing pushes FlushData out before it can fire.
                #[allow(clippy::unwrap_used)]
                self.deadlines
                    .schedule_event(LifecycleAction::ExtendedHeartbeat)
                    .unwrap();
            }
            Lifecycle(Stop) => {
                if !self.data.started {
                    return BREAK;
                }
                self.flush_metric_aggregates();

                let mut app_events = self.build_app_events_batch();
                app_events.extend(self.build_observability_batch());
                if self.config.emit_app_lifecycle {
                    app_events.push(data::Payload::AppClosing(()));
                }

                let payload = data::Payload::MessageBatch(app_events);
                match self.send_payload(&payload).await {
                    Ok(()) => self.payload_sent_success(&payload),
                    Err(err) => self.log_err(&err),
                }

                self.data.started = false;
                if !self.config.restartable {
                    self.deadlines.clear_pending();
                }

                return BREAK;
            }
            CollectStats(stats_sender) => {
                stats_sender.send(self.stats()).ok();
            }
        }

        CONTINUE
    }

    // Builds telemetry payloads containing lifecycle events
    fn build_app_events_batch(&mut self) -> Vec<Payload> {
        let mut payloads = Vec::new();

        if self.data.dependencies.flush_not_empty() {
            payloads.push(data::Payload::AppDependenciesLoaded(
                data::AppDependenciesLoaded {
                    dependencies: self.data.dependencies.unflushed().cloned().collect(),
                },
            ))
        }
        if self.data.integrations.flush_not_empty() {
            payloads.push(data::Payload::AppIntegrationsChange(
                data::AppIntegrationsChange {
                    integrations: self.data.integrations.unflushed().cloned().collect(),
                },
            ))
        }
        if !self.data.products_pending.is_empty() {
            let products = self
                .data
                .products_pending
                .iter()
                .filter_map(|name| {
                    self.data
                        .products
                        .get(name)
                        .map(|state| (name.clone(), state.clone()))
                })
                .collect();
            payloads.push(data::Payload::AppProductChange(data::AppProductChange {
                products,
            }))
        }
        if self.data.configurations.flush_not_empty() {
            payloads.push(data::Payload::AppClientConfigurationChange(
                data::AppClientConfigurationChange {
                    configuration: self.data.configurations.unflushed().cloned().collect(),
                },
            ))
        }
        if self.data.endpoints.flush_not_empty() {
            payloads.push(data::Payload::AppEndpoints(data::AppEndpoints {
                is_first: self.data.endpoints_is_first,
                // Only the first `endpoints_message_limit` of the queue: the rest is left
                // unflushed and picked up by the next payload.
                endpoints: self
                    .data
                    .endpoints
                    .unflushed()
                    .take(self.config.endpoints_message_limit as usize)
                    .map(|e| e.to_json_value().unwrap_or_default())
                    .filter(|e| e.is_object())
                    .collect(),
            }));
        }
        payloads
    }

    // Builds telemetry payloads containing logs, metrics and distributions
    //
    // Metric series and sketches are drained from the buckets here, so a metrics payload whose
    // send fails is not retried; logs stay queued until a send succeeds.
    fn build_observability_batch(&mut self) -> Vec<Payload> {
        let mut payloads = Vec::new();

        let logs = self.build_logs();
        if !logs.logs.is_empty() {
            payloads.push(data::Payload::Logs(logs));
        }
        let metrics = self.build_metrics_series();
        if !metrics.series.is_empty() {
            payloads.push(data::Payload::GenerateMetrics(metrics))
        }
        let distributions = self.build_metrics_distributions();
        if !distributions.series.is_empty() {
            payloads.push(data::Payload::Sketches(distributions))
        }
        payloads
    }

    fn build_metrics_distributions(&mut self) -> data::Distributions {
        let mut series = Vec::new();
        let context_guard = self.data.metric_contexts.lock();
        for (context_key, extra_tags, points) in self.data.metric_buckets.flush_distributions() {
            let Some(context) = context_guard.read(context_key) else {
                telemetry_worker_log!(self, ERROR, "Context not found for key {:?}", context_key);
                continue;
            };
            let mut tags = extra_tags;
            tags.extend(context.tags.iter().cloned());
            series.push(data::metrics::Distribution {
                namespace: context.namespace,
                metric: context.name.clone(),
                tags,
                sketch: data::metrics::SerializedSketch::B64 {
                    sketch_b64: base64::Engine::encode(
                        &base64::engine::general_purpose::STANDARD,
                        points.encode_to_vec(),
                    ),
                },
                common: context.common,
                _type: context.metric_type,
                interval: self.metrics_flush_interval.as_secs(),
            });
        }
        data::Distributions { series }
    }

    fn build_metrics_series(&mut self) -> data::GenerateMetrics {
        let mut series = Vec::new();
        let context_guard = self.data.metric_contexts.lock();
        for (context_key, extra_tags, points) in self.data.metric_buckets.flush_series() {
            let Some(context) = context_guard.read(context_key) else {
                telemetry_worker_log!(self, ERROR, "Context not found for key {:?}", context_key);
                continue;
            };

            let mut tags = extra_tags;
            tags.extend(context.tags.iter().cloned());
            series.push(data::metrics::Serie {
                namespace: context.namespace,
                metric: context.name.clone(),
                tags,
                points,
                common: context.common,
                _type: context.metric_type,
                interval: self.metrics_flush_interval.as_secs(),
            });
        }

        data::GenerateMetrics { series }
    }

    fn build_app_started(&mut self) -> data::AppStarted {
        // This needs to be distinct from heartbeat:
        // the backend fully rejects AppStarted payloads with contained integrations or dependencies
        data::AppStarted {
            configuration: self.data.configurations.unflushed().cloned().collect(),
            dependencies: Vec::new(),
            integrations: Vec::new(),
            install_signature: self.data.install_signature.clone(),
            products: self.data.products.clone(),
            error: None,
        }
    }

    fn build_extended_heartbeat(&mut self) -> data::AppStarted {
        data::AppStarted {
            configuration: self.data.configurations.unflushed().cloned().collect(),
            dependencies: self.data.dependencies.unflushed().cloned().collect(),
            integrations: self.data.integrations.unflushed().cloned().collect(),
            install_signature: self.data.install_signature.clone(),
            products: self.data.products.clone(),
            error: None,
        }
    }

    fn app_started_sent_success(&mut self, p: &data::AppStarted) {
        self.data
            .configurations
            .removed_flushed(p.configuration.len());
        self.data.dependencies.removed_flushed(p.dependencies.len());
        self.data.integrations.removed_flushed(p.integrations.len());
        self.data.products_pending.clear();
    }

    fn payload_sent_success(&mut self, payload: &data::Payload) {
        use data::Payload::*;
        match payload {
            AppStarted(p) => self.app_started_sent_success(p),
            AppExtendedHeartbeat(p) => self.app_started_sent_success(p),
            AppDependenciesLoaded(p) => {
                self.data.dependencies.removed_flushed(p.dependencies.len())
            }
            AppIntegrationsChange(p) => {
                self.data.integrations.removed_flushed(p.integrations.len())
            }
            AppProductChange(p) => {
                for name in p.products.keys() {
                    self.data.products_pending.remove(name);
                }
            }
            AppClientConfigurationChange(p) => self
                .data
                .configurations
                .removed_flushed(p.configuration.len()),
            AppEndpoints(p) => {
                // Drops exactly the endpoints this payload carried, so anything the message limit
                // held back is still queued for the next one.
                self.data.endpoints.removed_flushed(p.endpoints.len());
                self.data.endpoints_is_first = false;
            }
            MessageBatch(batch) => {
                for p in batch {
                    self.payload_sent_success(p);
                }
            }
            Logs(p) => {
                for _ in &p.logs {
                    self.data.logs.pop_front();
                }
            }
            AppHeartbeat(()) | AppClosing(()) => {}
            GenerateMetrics(_) | Sketches(_) => {}
        }
    }

    fn build_logs(&self) -> data::Logs {
        // TODO: change the data model to take a &[Log] so don't have to clone data here
        let logs = self.data.logs.iter().map(|(_, l)| l.clone()).collect();
        data::Logs { logs }
    }

    fn next_seq_id(&self) -> u64 {
        self.seq_id.fetch_add(1, Ordering::Release)
    }

    /// Sends `payload` and reports whether it left the queue.
    ///
    /// `Ok` means the agent took the payload, or answered with a status that will not change on
    /// retry (e.g. 400), so callers drop it with [`Self::payload_sent_success`]. `Err` means it
    /// did not arrive (transport error, timeout, cancellation) or the agent asked for a retry
    /// (5xx, 408, 429), so callers keep it for the next flush.
    async fn send_payload(&self, payload: &data::Payload) -> anyhow::Result<()> {
        debug!(
            worker.runtime_id = %self.mutable_metadata.load().runtime_id,
            payload.type = payload.request_type(),
            seq_id = self.seq_id.load(Ordering::Acquire),
            "Sending telemetry payload"
        );
        let req = self.build_request(payload)?;
        match self.send_request(req).await {
            Ok(resp) if is_retryable_status(resp.status()) => {
                debug!(
                    worker.runtime_id = %self.mutable_metadata.load().runtime_id,
                    payload.type = payload.request_type(),
                    response.status = resp.status().as_u16(),
                    "Telemetry payload got a retryable status, keeping it queued"
                );
                Err(SendPayloadError::RetryableStatus(resp.status()).into())
            }
            Ok(resp) if !resp.status().is_success() => {
                debug!(
                    worker.runtime_id = %self.mutable_metadata.load().runtime_id,
                    payload.type = payload.request_type(),
                    response.status = resp.status().as_u16(),
                    "Telemetry payload rejected, dropping it"
                );
                Ok(())
            }
            Ok(resp) => {
                debug!(
                    worker.runtime_id = %self.mutable_metadata.load().runtime_id,
                    payload.type = payload.request_type(),
                    response.status = resp.status().as_u16(),
                    "Successfully sent telemetry payload"
                );
                Ok(())
            }
            Err(e) => {
                debug!(
                    worker.runtime_id = %self.mutable_metadata.load().runtime_id,
                    payload.type = payload.request_type(),
                    error = ?e,
                    "Failed to send telemetry payload"
                );
                Err(SendPayloadError::Transport(e).into())
            }
        }
    }

    fn build_request(&self, payload: &data::Payload) -> anyhow::Result<http::Request<Bytes>> {
        let seq_id = self.next_seq_id();
        let metadata = self.mutable_metadata.load();
        let tel = Telemetry {
            api_version: data::ApiVersion::V2,
            tracer_time: time::SystemTime::UNIX_EPOCH
                .elapsed()
                .map_or(0, |d| d.as_secs()),
            runtime_id: &metadata.runtime_id,
            seq_id,
            host: &self.data.host,
            origin: None,
            application: &self.data.app,
            payload,
        };

        telemetry_worker_log!(self, DEBUG, "Prepared payload: {:?}", tel);

        let req = http_client::request_builder(&self.config)?
            .method(http::Method::POST)
            .header(header::CONTENT_TYPE, serialize::CONTENT_TYPE_VALUE)
            .header(
                http_client::header::REQUEST_TYPE,
                HeaderValue::from_static(payload.request_type()),
            )
            .header(
                http_client::header::API_VERSION,
                HeaderValue::from_static(data::ApiVersion::V2.to_str()),
            )
            .header(
                http_client::header::LIBRARY_LANGUAGE,
                tel.application.language_name.clone(),
            )
            .header(
                http_client::header::LIBRARY_VERSION,
                tel.application.tracer_version.clone(),
            );
        let req = http_client::add_instrumentation_session_headers(
            req,
            metadata
                .session
                .as_ref()
                .map(|s| s.id.as_str())
                .or(self.config.session_id.as_deref()),
            metadata
                .session
                .as_ref()
                .map(|s| s.parent_id.as_str())
                .or(self.config.parent_session_id.as_deref()),
            metadata
                .session
                .as_ref()
                .map(|s| s.root_id.as_str())
                .or(self.config.root_session_id.as_deref()),
        );

        let body = Bytes::from(serialize::serialize(&tel)?);
        Ok(req.body(body)?)
    }

    async fn send_request(
        &self,
        req: http::Request<Bytes>,
    ) -> Result<http::Response<Bytes>, HttpError> {
        let timeout_ms = if let Some(endpoint) = self.config.endpoint.as_ref() {
            endpoint.timeout_ms()
        } else {
            libdd_types::Endpoint::DEFAULT_TIMEOUT
        };
        let timeout = time::Duration::from_millis(timeout_ms);

        debug!(
            worker.runtime_id = %self.mutable_metadata.load().runtime_id,
            http.timeout_ms = timeout_ms,
            "Sending HTTP request"
        );

        let sleeper = <C as SleepCapability>::new();
        tokio::select! {
            _ = self.cancellation_token.cancelled() => {
                debug!(
                    worker.runtime_id = %self.mutable_metadata.load().runtime_id,
                    "Telemetry request cancelled"
                );
                Err(HttpError::Other(anyhow::anyhow!("Request cancelled")))
            },
            _ = sleeper.sleep(timeout) => {
                debug!(
                    worker.runtime_id = %self.mutable_metadata.load().runtime_id,
                    http.timeout_ms = timeout_ms,
                    "Telemetry request timed out"
                );
                Err(HttpError::Other(anyhow::anyhow!("Request timed out")))
            },
            r = self.capabilities.request(req) => r,
        }
    }

    fn stats(&self) -> TelemetryWorkerStats {
        TelemetryWorkerStats {
            dependencies_stored: self.data.dependencies.len_stored() as u32,
            dependencies_unflushed: self.data.dependencies.len_unflushed() as u32,
            configurations_stored: self.data.configurations.len_stored() as u32,
            configurations_unflushed: self.data.configurations.len_unflushed() as u32,
            integrations_stored: self.data.integrations.len_stored() as u32,
            integrations_unflushed: self.data.integrations.len_unflushed() as u32,
            logs: self.data.logs.len() as u32,
            metric_contexts: self.data.metric_contexts.lock().len() as u32,
            metric_buckets: self.data.metric_buckets.stats(),
        }
    }

    // Runs a state machine that waits for actions, either from the worker's
    // mailbox, or scheduled actions from the worker's deadline object.
    async fn run_loop(mut self) {
        debug!(
            worker.flavor = ?self.flavor,
            worker.runtime_id = %self.mutable_metadata.load().runtime_id,
            "Starting telemetry worker"
        );

        loop {
            if self.cancellation_token.is_cancelled() {
                debug!(
                    worker.runtime_id = %self.mutable_metadata.load().runtime_id,
                    "Telemetry worker cancelled, shutting down"
                );
                return;
            }

            let action = self.recv_next_action().await;
            debug!(
                worker.runtime_id = %self.mutable_metadata.load().runtime_id,
                action = ?action,
                "Received telemetry action"
            );

            let action_result = match self.flavor {
                TelemetryWorkerFlavor::Full => self.dispatch_action(action).await,
                TelemetryWorkerFlavor::MetricsLogs => {
                    self.dispatch_metrics_logs_action(action).await
                }
            };

            match action_result {
                ControlFlow::Continue(()) => {}
                ControlFlow::Break(()) => {
                    debug!(
                        worker.runtime_id = %self.mutable_metadata.load().runtime_id,
                        worker.restartable = self.config.restartable,
                        "Telemetry worker received break signal"
                    );
                    if !self.config.restartable {
                        break;
                    }
                }
            };
        }

        debug!(
            worker.runtime_id = %self.mutable_metadata.load().runtime_id,
            "Telemetry worker stopped"
        );
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
struct InnerTelemetryShutdown {
    is_shutdown: Mutex<bool>,
    condvar: Condvar,
}

#[cfg(not(target_arch = "wasm32"))]
impl InnerTelemetryShutdown {
    fn wait_for_shutdown(&self) {
        drop(
            #[allow(clippy::unwrap_used)]
            self.condvar
                .wait_while(self.is_shutdown.lock().unwrap(), |is_shutdown| {
                    !*is_shutdown
                })
                .unwrap(),
        )
    }

    #[allow(clippy::unwrap_used)]
    fn shutdown_finished(&self) {
        *self.is_shutdown.lock().unwrap() = true;
        self.condvar.notify_all();
    }
}

/// TelemetryWorkerHandle is a handle which allows interactions with the telemetry worker.
/// The handle is safe to use across threads.
///
/// The worker won't send data to the agent until you call `TelemetryWorkerHandle::send_start`
///
/// To stop the worker, call `TelemetryWorkerHandle::send_stop` which trigger flush asynchronously
/// then `TelemetryWorkerHandle::wait_for_shutdown` (native only — wasm callers rely on the
/// SharedRuntime worker JoinHandle instead).
pub struct TelemetryWorkerHandle<
    C: HttpClientCapability + SleepCapability + MaybeSend + Sync + 'static,
> {
    sender: mpsc::Sender<TelemetryActions>,
    #[cfg(not(target_arch = "wasm32"))]
    shutdown: Arc<InnerTelemetryShutdown>,
    cancellation_token: CancellationToken,
    #[cfg(not(target_arch = "wasm32"))]
    runtime: Option<runtime::Handle>,
    contexts: MetricContexts,
    /// Shared with the worker: `add_point` publishes here (see `metric_ring`).
    metric_ring: Arc<MetricRing>,
    _phantom: PhantomData<fn() -> C>,
}

impl<C: HttpClientCapability + SleepCapability + MaybeSend + Sync + 'static> Clone
    for TelemetryWorkerHandle<C>
{
    fn clone(&self) -> Self {
        Self {
            sender: self.sender.clone(),
            #[cfg(not(target_arch = "wasm32"))]
            shutdown: self.shutdown.clone(),
            cancellation_token: self.cancellation_token.clone(),
            #[cfg(not(target_arch = "wasm32"))]
            runtime: self.runtime.clone(),
            contexts: self.contexts.clone(),
            metric_ring: self.metric_ring.clone(),
            _phantom: PhantomData,
        }
    }
}

impl<C: HttpClientCapability + SleepCapability + MaybeSend + Sync + 'static> Debug
    for TelemetryWorkerHandle<C>
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelemetryWorkerHandle")
            .field("sender", &self.sender)
            .field("cancellation_token", &self.cancellation_token)
            .finish()
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn schedule_deferred_cancel<F>(runtime: Option<&runtime::Handle>, future: F)
where
    F: core::future::Future<Output = ()> + Send + 'static,
{
    let Some(rt) = runtime else {
        tracing::error!("Cannot schedule cancellation deadline: no runtime handle available");
        return;
    };
    rt.spawn(future);
}

impl<C: HttpClientCapability + SleepCapability + MaybeSend + Sync + 'static>
    TelemetryWorkerHandle<C>
{
    pub fn register_metric_context(
        &self,
        name: String,
        tags: Vec<Tag>,
        metric_type: data::metrics::MetricType,
        common: bool,
        namespace: data::metrics::MetricNamespace,
    ) -> ContextKey {
        self.contexts
            .register_metric_context(name, tags, metric_type, common, namespace)
    }

    pub fn try_send_msg(&self, msg: TelemetryActions) -> anyhow::Result<()> {
        Ok(self.sender.try_send(msg)?)
    }

    pub async fn send_msg(&self, msg: TelemetryActions) -> anyhow::Result<()> {
        Ok(self.sender.send(msg).await?)
    }

    pub async fn send_msgs<T>(&self, msgs: T) -> anyhow::Result<()>
    where
        T: IntoIterator<Item = TelemetryActions>,
    {
        for msg in msgs {
            self.sender.send(msg).await?;
        }

        Ok(())
    }

    pub async fn send_msg_timeout(
        &self,
        msg: TelemetryActions,
        timeout: time::Duration,
    ) -> anyhow::Result<()> {
        Ok(self.sender.send_timeout(msg, timeout).await?)
    }

    pub fn send_start(&self) -> anyhow::Result<()> {
        Ok(self
            .sender
            .try_send(TelemetryActions::Lifecycle(LifecycleAction::Start))?)
    }

    pub fn send_stop(&self) -> anyhow::Result<()> {
        Ok(self
            .sender
            .try_send(TelemetryActions::Lifecycle(LifecycleAction::Stop))?)
    }

    /// Schedule a deferred `CancellationToken::cancel()` to fire after `deadline`.
    ///
    /// Logs an error and does nothing when the worker runs on a `SharedRuntime`.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn cancel_requests_with_deadline(&self, deadline: time::Instant) {
        let token = self.cancellation_token.clone();
        let remaining = deadline.saturating_duration_since(time::Instant::now());
        let sleeper = <C as SleepCapability>::new();
        let future = async move {
            sleeper.sleep(remaining).await;
            token.cancel();
        };
        schedule_deferred_cancel(self.runtime.as_ref(), future);
    }

    /// Sync wrapper: schedule a cancellation deadline and block the current
    /// thread until shutdown finishes.
    ///
    /// Logs an error and returns without blocking when the worker runs on a `SharedRuntime`.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn wait_for_shutdown_deadline(&self, deadline: time::Instant) {
        self.cancel_requests_with_deadline(deadline);
        self.wait_for_shutdown()
    }

    pub fn add_dependency(
        &self,
        name: String,
        version: Option<String>,
        metadata: Option<Vec<data::DependencyMetadata>>,
    ) -> anyhow::Result<()> {
        self.sender
            .try_send(TelemetryActions::AddDependency(Dependency {
                name,
                version,
                hash: None,
                metadata,
            }))?;
        Ok(())
    }

    pub fn add_product_change(
        &self,
        product: String,
        enabled: bool,
        version: Option<String>,
    ) -> anyhow::Result<()> {
        self.sender.try_send(TelemetryActions::AddProductChange((
            product,
            ProductState {
                enabled,
                version,
                error: None,
            },
        )))?;
        Ok(())
    }

    pub fn add_integration(
        &self,
        name: String,
        enabled: bool,
        version: Option<String>,
        compatible: Option<bool>,
        auto_enabled: Option<bool>,
        error: Option<String>,
    ) -> anyhow::Result<()> {
        self.sender
            .try_send(TelemetryActions::AddIntegration(Integration {
                name,
                version,
                compatible,
                enabled,
                auto_enabled,
                error,
            }))?;
        Ok(())
    }

    pub fn add_log<T: Hash>(
        &self,
        identifier: T,
        message: String,
        level: data::LogLevel,
        stack_trace: Option<String>,
    ) -> anyhow::Result<()> {
        let mut hasher = DefaultHasher::new();
        identifier.hash(&mut hasher);
        self.sender.try_send(TelemetryActions::AddLog((
            LogIdentifier {
                identifier: hasher.finish(),
            },
            data::Log {
                message,
                level,
                stack_trace,
                count: 1,
                tags: String::new(),
                is_sensitive: false,
                is_crash: false,
            },
        )))?;
        Ok(())
    }

    /// Enqueue a metric point without waiting for space.
    ///
    /// The point is dropped when the buffer appears full. This method returns `Ok(())` even when
    /// the point is dropped. Use [`Self::try_add_point`] to detect drops.
    pub fn add_point(
        &self,
        value: f64,
        context: &ContextKey,
        extra_tags: Vec<Tag>,
    ) -> anyhow::Result<()> {
        let _ = self.try_add_point(value, context, extra_tags);
        Ok(())
    }

    /// Attempt to enqueue a metric point without waiting for space.
    ///
    /// Returns `false` if the point was dropped.
    #[must_use = "a `false` result means that the point was dropped"]
    pub fn try_add_point(&self, value: f64, context: &ContextKey, extra_tags: Vec<Tag>) -> bool {
        // The worker does not drain the ring while it waits for a telemetry response.
        self.metric_ring.try_push(value, *context, extra_tags)
    }

    /// Block the current thread until the worker shuts down.
    ///
    /// Logs an error and returns without blocking when the worker runs on a `SharedRuntime`,
    /// since it would never be notified.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn wait_for_shutdown(&self) {
        if self.runtime.is_none() {
            tracing::error!(
                "Cannot wait for telemetry worker shutdown: it runs on a shared runtime, stop it \
                 through its worker handle"
            );
            return;
        }
        self.shutdown.wait_for_shutdown();
    }

    pub fn stats(&self) -> anyhow::Result<oneshot::Receiver<TelemetryWorkerStats>> {
        let (sender, receiver) = oneshot::channel();
        self.sender
            .try_send(TelemetryActions::CollectStats(sender))?;
        Ok(receiver)
    }
}

/// How many dependencies/integrations/configs/logs we keep in memory at most
pub const MAX_ITEMS: usize = 5000;

/// Why a payload was not delivered and stays queued for the next flush.
#[derive(Debug, thiserror::Error)]
enum SendPayloadError {
    #[error("failed to send telemetry payload: {0}")]
    Transport(HttpError),
    #[error("telemetry payload got retryable status {0}")]
    RetryableStatus(http::StatusCode),
}

/// Statuses that mean the agent did not take the payload but may take it later: server errors,
/// request timeout and rate limiting. Any other status is final, so retrying cannot help.
fn is_retryable_status(status: http::StatusCode) -> bool {
    status.is_server_error()
        || status == http::StatusCode::REQUEST_TIMEOUT
        || status == http::StatusCode::TOO_MANY_REQUESTS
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

pub struct TelemetryWorkerBuilder {
    pub host: Host,
    pub application: Application,
    pub runtime_id: Option<String>,
    /// When provided, overrides `runtime_id`.
    pub mutable_metadata: Option<MutableMetadataHandle>,
    pub dependencies: store::Store<data::Dependency, data::DependencyKey>,
    pub integrations: store::Store<data::Integration>,
    pub configurations: store::Store<data::Configuration>,
    pub endpoints: store::Store<data::Endpoint>,
    pub native_deps: bool,
    pub rust_shared_lib_deps: bool,
    pub config: Config,
    pub flavor: TelemetryWorkerFlavor,
    pub install_signature: Option<data::InstallSignature>,
    /// Products reported in the `app-started` event (and the extended heartbeat). Seeding them
    /// here guarantees they are part of `app-started`, once app_started is sent they will be
    /// cleared and [`TelemetryWorkerHandle::add_product_change`] will be sent.
    pub products: data::Products,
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
            config: Config::default(),
            flavor: TelemetryWorkerFlavor::default(),
            install_signature: None,
            products: data::Products::default(),
        }
    }

    /// Build the corresponding worker and its handle.
    pub fn build_worker<C: HttpClientCapability + SleepCapability + MaybeSend + Sync + 'static>(
        self,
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
                // Seeded products are pending until app-started is delivered.
                products_pending: self.products.keys().cloned().collect(),
                products: self.products,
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
                runtime: None,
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

        let (mut worker_handle, worker) = self.build_worker::<C>();
        // Attach the runtime so the handle can schedule cancellation deadlines.
        worker_handle.runtime = Some(tokio_runtime.clone());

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
        let (mut handle, worker) = self.build_worker::<C>();
        // Attach the runtime so the handle can schedule cancellation deadlines.
        handle.runtime = Some(runtime.handle().clone());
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
    use crate::config::TelemetryEndpoint;
    use crate::data::Payload;
    use crate::worker::http_client::header::{
        DD_PARENT_SESSION_ID, DD_ROOT_SESSION_ID, DD_SESSION_ID,
    };
    use crate::worker::{
        LifecycleAction, TelemetryActions, TelemetryWorker, TelemetryWorkerBuilder,
        TelemetryWorkerFlavor, TelemetryWorkerHandle,
    };
    use libdd_capabilities_impl::NativeCapabilities;
    use libdd_types::mutable_metadata::MutableMetadataHandle;

    fn is_send<T: Send>(_: T) {}
    fn is_sync<T: Sync>(_: T) {}

    #[cfg_attr(miri, ignore = "static send/sync assert; no unsafe in path")]
    #[test]
    fn test_handle_sync_send() {
        #[allow(clippy::redundant_closure)]
        let _ = |h: TelemetryWorkerHandle<NativeCapabilities>| is_send(h);
        #[allow(clippy::redundant_closure)]
        let _ = |h: TelemetryWorkerHandle<NativeCapabilities>| is_sync(h);
    }

    fn test_worker(
        session_id: Option<String>,
        root_session_id: Option<String>,
        parent_session_id: Option<String>,
    ) -> TelemetryWorker<NativeCapabilities> {
        let mut b = TelemetryWorkerBuilder::new(
            "h".into(),
            "svc".into(),
            "lang".into(),
            "1".into(),
            "tv".into(),
        );
        b.config
            .set_endpoint(TelemetryEndpoint {
                url: Some("http://127.0.0.1:1".to_owned()),
                ..Default::default()
            })
            .unwrap();
        b.runtime_id = Some("rid".into());
        b.config.session_id = session_id;
        b.config.parent_session_id = parent_session_id;
        b.config.root_session_id = root_session_id;
        b.build_worker::<NativeCapabilities>().1
    }

    #[cfg_attr(miri, ignore)] // reqwest in build_worker
    #[test]
    fn telemetry_requests_observe_shared_runtime_id_updates() {
        let metadata = MutableMetadataHandle::default();
        metadata.set_runtime_id("initial".into());
        let mut builder = TelemetryWorkerBuilder::new(
            "host".into(),
            "service".into(),
            "rust".into(),
            "1".into(),
            "1".into(),
        );
        builder
            .config
            .set_endpoint(TelemetryEndpoint {
                url: Some("http://127.0.0.1:1".into()),
                ..Default::default()
            })
            .unwrap();
        builder.runtime_id = Some("ignored".into());
        builder.mutable_metadata = Some(metadata.clone());
        let (_, worker) = builder.build_worker::<NativeCapabilities>();
        let first = worker.build_request(&Payload::AppHeartbeat(())).unwrap();
        let first: serde_json::Value = serde_json::from_slice(first.body()).unwrap();
        assert_eq!(first["runtime_id"], "initial");
        metadata.set_runtime_id("updated".into());
        let second = worker.build_request(&Payload::AppHeartbeat(())).unwrap();
        let second: serde_json::Value = serde_json::from_slice(second.body()).unwrap();
        assert_eq!(second["runtime_id"], "updated");
        assert_eq!(first["runtime_id"], "initial");
        assert_eq!(second["seq_id"], first["seq_id"].as_u64().unwrap() + 1);
    }

    #[cfg_attr(miri, ignore)] // reqwest in build_worker
    #[test]
    fn mutable_identity_overrides_static_headers_atomically() {
        use libdd_types::mutable_metadata::InstrumentationSession;

        let worker = test_worker(Some("static".into()), Some("static-root".into()), None);
        let parent = worker.build_request(&Payload::AppHeartbeat(())).unwrap();
        worker.mutable_metadata.set_identity(
            "child".into(),
            InstrumentationSession {
                id: "child-session".into(),
                root_id: "root-session".into(),
                parent_id: "parent-session".into(),
            },
        );
        let child = worker.build_request(&Payload::AppHeartbeat(())).unwrap();
        let body: serde_json::Value = serde_json::from_slice(child.body()).unwrap();
        assert_eq!(body["runtime_id"], "child");
        assert_eq!(child.headers()["dd-session-id"], "child-session");
        assert_eq!(child.headers()["dd-root-session-id"], "root-session");
        assert_eq!(child.headers()["dd-parent-session-id"], "parent-session");
        assert_eq!(parent.headers()["dd-session-id"], "static");

        worker
            .mutable_metadata
            .set_identity("no-headers".into(), InstrumentationSession::default());
        let empty = worker.build_request(&Payload::AppHeartbeat(())).unwrap();
        assert!(!empty.headers().contains_key("dd-session-id"));
        assert!(!empty.headers().contains_key("dd-root-session-id"));
        assert!(!empty.headers().contains_key("dd-parent-session-id"));
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn telemetry_http_includes_dd_session_id() {
        let req = test_worker(Some("sess".into()), None, None)
            .build_request(&Payload::AppHeartbeat(()))
            .unwrap();
        assert_eq!(
            req.headers().get(DD_SESSION_ID).unwrap().to_str().unwrap(),
            "sess"
        );
        assert!(req.headers().get(DD_ROOT_SESSION_ID).is_none());
        assert!(req.headers().get(DD_PARENT_SESSION_ID).is_none());
    }

    #[cfg_attr(miri, ignore)] // reqwest in build_worker
    #[test]
    fn telemetry_http_omits_root_session_id_when_same_as_session_id() {
        let req = test_worker(
            Some("sess-id".into()),
            Some("sess-id".into()),
            Some("parent".into()),
        )
        .build_request(&Payload::AppHeartbeat(()))
        .unwrap();
        assert_eq!(
            req.headers().get(DD_SESSION_ID).unwrap().to_str().unwrap(),
            "sess-id"
        );
        assert!(req.headers().get(DD_ROOT_SESSION_ID).is_none());
        assert_eq!(
            req.headers()
                .get(DD_PARENT_SESSION_ID)
                .unwrap()
                .to_str()
                .unwrap(),
            "parent"
        );
    }

    #[cfg_attr(miri, ignore)] // reqwest in build_worker
    #[test]
    fn telemetry_http_omits_parent_session_id_when_same_as_session_id() {
        let req = test_worker(
            Some("sess-id".into()),
            Some("root".into()),
            Some("sess-id".into()),
        )
        .build_request(&Payload::AppHeartbeat(()))
        .unwrap();
        assert_eq!(
            req.headers().get(DD_SESSION_ID).unwrap().to_str().unwrap(),
            "sess-id"
        );
        assert_eq!(
            req.headers()
                .get(DD_ROOT_SESSION_ID)
                .unwrap()
                .to_str()
                .unwrap(),
            "root"
        );
        assert!(req.headers().get(DD_PARENT_SESSION_ID).is_none());
    }

    #[cfg_attr(miri, ignore)] // reqwest in build_worker
    #[test]
    fn telemetry_http_omits_session_family_without_valid_session_id() {
        let assert_no_session_headers = |req: &http::Request<bytes::Bytes>| {
            assert!(req.headers().get(DD_SESSION_ID).is_none());
            assert!(req.headers().get(DD_ROOT_SESSION_ID).is_none());
            assert!(req.headers().get(DD_PARENT_SESSION_ID).is_none());
        };

        let req = test_worker(None, Some("root".into()), Some("parent".into()))
            .build_request(&Payload::AppHeartbeat(()))
            .unwrap();
        assert_no_session_headers(&req);

        let req = test_worker(
            Some(String::new()),
            Some("root".into()),
            Some("parent".into()),
        )
        .build_request(&Payload::AppHeartbeat(()))
        .unwrap();
        assert_no_session_headers(&req);
    }

    #[cfg_attr(miri, ignore)] // reqwest in build_worker
    #[test]
    fn telemetry_http_includes_dd_session_root_and_parent_session_ids() {
        let req = test_worker(
            Some("sess".into()),
            Some("root".into()),
            Some("parent".into()),
        )
        .build_request(&Payload::AppHeartbeat(()))
        .unwrap();
        assert_eq!(
            req.headers().get(DD_SESSION_ID).unwrap().to_str().unwrap(),
            "sess"
        );
        assert_eq!(
            req.headers()
                .get(DD_ROOT_SESSION_ID)
                .unwrap()
                .to_str()
                .unwrap(),
            "root"
        );
        assert_eq!(
            req.headers()
                .get(DD_PARENT_SESSION_ID)
                .unwrap()
                .to_str()
                .unwrap(),
            "parent"
        );
    }

    fn build_test_worker_with_flavor(
        flavor: TelemetryWorkerFlavor,
    ) -> TelemetryWorker<NativeCapabilities> {
        let mut b = TelemetryWorkerBuilder::new(
            "h".into(),
            "svc".into(),
            "lang".into(),
            "1".into(),
            "tv".into(),
        );
        b.config
            .set_endpoint(TelemetryEndpoint {
                url: Some("http://127.0.0.1:1".to_owned()),
                ..Default::default()
            })
            .unwrap();
        b.runtime_id = Some("rid".into());
        b.flavor = flavor;
        b.build_worker::<NativeCapabilities>().1
    }

    /// `endpoints_message_limit` caps one payload, it does not discard the rest: the overflow has
    /// to come back in later payloads, and only the very first of them may set `is_first` (the
    /// backend replaces its endpoint set on a first payload and merges on the others).
    #[tokio::test]
    #[cfg_attr(miri, ignore)] // reqwest in build_worker
    async fn endpoints_message_limit_chunks_payloads_and_flags_only_the_first() {
        let mut worker = build_test_worker_with_flavor(TelemetryWorkerFlavor::Full);
        worker.config.endpoints_message_limit = 2;

        for i in 0..5 {
            worker.data.endpoints.insert(crate::data::Endpoint {
                operation_name: "http.request".to_string(),
                resource_name: format!("GET /r{i}"),
                ..Default::default()
            });
        }

        let mut chunks = Vec::new();
        // Each round: build the payload the flush would send, then account for a successful send.
        while worker.data.endpoints.flush_not_empty() {
            let payloads = worker.build_app_events_batch();
            let endpoints = payloads
                .iter()
                .find_map(|p| match p {
                    crate::data::Payload::AppEndpoints(e) => Some(e),
                    _ => None,
                })
                .expect("an app-endpoints payload while endpoints are queued");
            chunks.push((endpoints.is_first, endpoints.endpoints.len()));
            let sent = crate::data::Payload::AppEndpoints(crate::data::AppEndpoints {
                is_first: endpoints.is_first,
                endpoints: endpoints.endpoints.clone(),
            });
            worker.payload_sent_success(&sent);
        }

        assert_eq!(
            chunks,
            vec![(true, 2), (false, 2), (false, 1)],
            "5 endpoints at a limit of 2 should be 2+2+1 with is_first only on the first payload"
        );
    }

    /// Every event with a delay must be scheduled on Start; otherwise it sits in
    /// `delays` forever and its handler never fires. Walking `delays` (rather than
    /// enumerating variants) guards against future periodic actions regressing.
    #[tokio::test]
    #[cfg_attr(miri, ignore)] // reqwest in dispatch_action
    async fn full_flavor_start_schedules_every_periodic_action() {
        let mut worker = build_test_worker_with_flavor(TelemetryWorkerFlavor::Full);

        let _ = worker
            .dispatch_action(TelemetryActions::Lifecycle(LifecycleAction::Start))
            .await;

        let delays: Vec<LifecycleAction> =
            worker.deadlines.delays.iter().map(|(_, k)| *k).collect();
        let scheduled: Vec<LifecycleAction> =
            worker.deadlines.deadlines.iter().map(|(_, k)| *k).collect();

        assert!(!delays.is_empty(), "scheduler should have periodic actions");
        for ev in &delays {
            assert!(
                scheduled.contains(ev),
                "{ev:?} has a delay but was not scheduled on Start; scheduled={scheduled:?}",
            );
        }
    }

    /// `MetricsLogs` flavor intentionally excludes lifecycle events. Negative guard
    /// so any future change emitting them from this flavor has to update the test.
    #[tokio::test]
    #[cfg_attr(miri, ignore)] // reqwest in build_worker
    async fn metrics_logs_flavor_start_does_not_schedule_extended_heartbeat() {
        let mut worker = build_test_worker_with_flavor(TelemetryWorkerFlavor::MetricsLogs);

        let _ = worker
            .dispatch_metrics_logs_action(TelemetryActions::Lifecycle(LifecycleAction::Start))
            .await;

        let scheduled: Vec<LifecycleAction> =
            worker.deadlines.deadlines.iter().map(|(_, k)| *k).collect();

        assert!(scheduled.contains(&LifecycleAction::FlushMetricAggr));
        assert!(scheduled.contains(&LifecycleAction::FlushData));
        assert!(
            !scheduled.contains(&LifecycleAction::ExtendedHeartbeat),
            "MetricsLogs should not schedule ExtendedHeartbeat; scheduled={scheduled:?}",
        );
    }

    /// Regression: when `extended_heartbeat_interval < heartbeat_interval`, the
    /// ExtendedHeartbeat handler must not reset FlushData's deadline. If it did, each
    /// firing would push FlushData to `now + heartbeat_interval` and the next
    /// (sooner) ExtendedHeartbeat would push it again — starving FlushData forever.
    #[tokio::test]
    #[cfg_attr(miri, ignore)] // reqwest in dispatch_action
    async fn extended_heartbeat_does_not_reset_flush_data() {
        let mut worker = build_test_worker_with_flavor(TelemetryWorkerFlavor::Full);

        let _ = worker
            .dispatch_action(TelemetryActions::Lifecycle(LifecycleAction::Start))
            .await;

        let flush_data_before = worker
            .deadlines
            .deadlines
            .iter()
            .find(|(_, k)| *k == LifecycleAction::FlushData)
            .map(|(d, _)| *d)
            .expect("FlushData scheduled on Start");

        let _ = worker
            .dispatch_action(TelemetryActions::Lifecycle(
                LifecycleAction::ExtendedHeartbeat,
            ))
            .await;

        let flush_data_after = worker
            .deadlines
            .deadlines
            .iter()
            .find(|(_, k)| *k == LifecycleAction::FlushData)
            .map(|(d, _)| *d)
            .expect("FlushData should still be scheduled after ExtendedHeartbeat fires");

        assert_eq!(
            flush_data_before, flush_data_after,
            "ExtendedHeartbeat must not reset FlushData's deadline",
        );
    }

    // A worker built for a SharedRuntime has no runtime on its handle: the shutdown helpers
    // must return instead of blocking forever.
    #[cfg_attr(miri, ignore)] // reqwest in build_worker
    #[test]
    fn shutdown_helpers_return_without_runtime() {
        let (handle, _worker) = TelemetryWorkerBuilder::new(
            "h".into(),
            "svc".into(),
            "lang".into(),
            "1".into(),
            "tv".into(),
        )
        .build_worker::<NativeCapabilities>();
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(10);

        handle.cancel_requests_with_deadline(deadline);
        handle.wait_for_shutdown_deadline(deadline);
        handle.wait_for_shutdown();
    }

    #[cfg_attr(miri, ignore)]
    #[tokio::test]
    async fn builder_products_are_reported_in_app_started() {
        let mut b = TelemetryWorkerBuilder::new(
            "h".into(),
            "svc".into(),
            "lang".into(),
            "1".into(),
            "tv".into(),
        );
        b.config
            .set_endpoint(TelemetryEndpoint {
                url: Some("http://127.0.0.1:1".to_owned()),
                ..Default::default()
            })
            .unwrap();
        b.runtime_id = Some("rid".into());
        let profiler = crate::data::ProductState {
            enabled: false,
            version: Some("1.2.3".into()),
            error: Some(crate::data::Error {
                code: Some(1),
                message: Some("unsupported".into()),
            }),
        };
        let _ = b.products.insert("profiler".into(), profiler.clone());
        let mut worker = b.build_worker::<NativeCapabilities>().1;

        let app_started = worker.build_app_started();
        assert_eq!(app_started.products.get("profiler"), Some(&profiler));
        assert_eq!(
            worker.build_extended_heartbeat().products.get("profiler"),
            Some(&profiler)
        );

        // Until app-started is delivered, seeded products stay pending so a failed
        // initial send is retried through app-product-change.
        let batch = worker.build_app_events_batch();
        assert!(
            batch
                .iter()
                .any(|p| matches!(p, crate::data::Payload::AppProductChange(_))),
            "undelivered seeded products must be pending, got {batch:?}",
        );

        // Once app-started is delivered, nothing is re-sent.
        worker.payload_sent_success(&crate::data::Payload::AppStarted(app_started));
        let batch = worker.build_app_events_batch();
        assert!(
            !batch
                .iter()
                .any(|p| matches!(p, crate::data::Payload::AppProductChange(_))),
            "seeded products must not be re-sent after app-started, got {batch:?}",
        );
    }

    /// On api v2 the intake rejects an entire `app-started` payload whose `dependencies` or
    /// `integrations` is non-empty ("v2 no longer accepts this field in app-started"), while
    /// `app-extended-heartbeat` is validated with the v1 rules and is expected to carry both.
    /// Both events are built from the same `data::AppStarted` shape, so it is easy to regress one
    /// into the other.
    #[cfg_attr(miri, ignore)]
    #[tokio::test]
    async fn app_started_omits_dependencies_and_integrations() {
        let mut worker = build_test_worker_with_flavor(TelemetryWorkerFlavor::Full);

        let _ = worker
            .dispatch_action(TelemetryActions::AddDependency(crate::data::Dependency {
                name: "monolog/monolog".into(),
                version: Some("3.5.0".into()),
                ..Default::default()
            }))
            .await;
        let _ = worker
            .dispatch_action(TelemetryActions::AddIntegration(crate::data::Integration {
                name: "curl".into(),
                enabled: true,
                ..Default::default()
            }))
            .await;

        let app_started = worker.build_app_started();
        assert!(
            app_started.dependencies.is_empty(),
            "app-started must not carry dependencies; the intake rejects the whole payload",
        );
        assert!(
            app_started.integrations.is_empty(),
            "app-started must not carry integrations; the intake rejects the whole payload",
        );

        // The data is not lost: it stays unflushed and goes out as its own events.
        let batch = worker.build_app_events_batch();
        assert!(
            batch.iter().any(|p| matches!(
                p,
                crate::data::Payload::AppDependenciesLoaded(d) if !d.dependencies.is_empty()
            )),
            "dependencies registered before Start must still be reported via \
             app-dependencies-loaded, got {batch:?}",
        );
        assert!(
            batch.iter().any(|p| matches!(
                p,
                crate::data::Payload::AppIntegrationsChange(i) if !i.integrations.is_empty()
            )),
            "integrations registered before Start must still be reported via \
             app-integrations-change, got {batch:?}",
        );
    }

    /// The counterpart to the above: the extended heartbeat re-states the full accumulated
    /// application state, dependencies and integrations included.
    #[cfg_attr(miri, ignore)]
    #[tokio::test]
    async fn extended_heartbeat_carries_dependencies_and_integrations() {
        let mut worker = build_test_worker_with_flavor(TelemetryWorkerFlavor::Full);

        let _ = worker
            .dispatch_action(TelemetryActions::AddDependency(crate::data::Dependency {
                name: "monolog/monolog".into(),
                version: Some("3.5.0".into()),
                ..Default::default()
            }))
            .await;
        let _ = worker
            .dispatch_action(TelemetryActions::AddIntegration(crate::data::Integration {
                name: "curl".into(),
                enabled: true,
                ..Default::default()
            }))
            .await;

        let hb = worker.build_extended_heartbeat();
        assert_eq!(1, hb.dependencies.len(), "{hb:?}");
        assert_eq!(1, hb.integrations.len(), "{hb:?}");
    }

    mod reset {
        use super::super::*;
        use crate::data::{
            Configuration, ConfigurationOrigin, Dependency, Endpoint, Integration, Log, LogLevel,
            metrics::{MetricNamespace, MetricType},
        };
        use libdd_capabilities_impl::NativeCapabilities;
        use libdd_shared_runtime::Worker;

        fn build_test_worker() -> (
            TelemetryWorkerHandle<NativeCapabilities>,
            TelemetryWorker<NativeCapabilities>,
        ) {
            let builder = TelemetryWorkerBuilder::new(
                "hostname".to_string(),
                "test-service".to_string(),
                "rust".to_string(),
                "1.0.0".to_string(),
                "1.0.0".to_string(),
            );
            builder.build_worker::<NativeCapabilities>()
        }

        fn make_log(id: u64, message: &str) -> (LogIdentifier, Log) {
            (
                LogIdentifier { identifier: id },
                Log {
                    message: message.to_string(),
                    level: LogLevel::Warn,
                    stack_trace: None,
                    count: 1,
                    tags: String::new(),
                    is_sensitive: false,
                    is_crash: false,
                },
            )
        }

        #[cfg_attr(miri, ignore)]
        #[test]
        fn fork_child_starts_a_new_sequence_without_resetting_the_parent() {
            use crate::config::TelemetryEndpoint;
            use httpmock::prelude::*;
            use libdd_shared_runtime::{BlockingRuntime, ForkSafeRuntime, SharedRuntime};
            use libdd_types::mutable_metadata::InstrumentationSession;

            let server = MockServer::start();
            let runtime = ForkSafeRuntime::new().unwrap();
            let metadata = MutableMetadataHandle::default();
            metadata.set_identity(
                "parent".into(),
                InstrumentationSession {
                    id: "parent".into(),
                    ..Default::default()
                },
            );
            let mut builder = TelemetryWorkerBuilder::new(
                "host".into(),
                "service".into(),
                "ruby".into(),
                "1".into(),
                "1".into(),
            );
            builder.flavor = TelemetryWorkerFlavor::MetricsLogs;
            builder.mutable_metadata = Some(metadata.clone());
            builder.config.telemetry_heartbeat_interval = Duration::from_secs(3600);
            builder
                .config
                .set_endpoint(TelemetryEndpoint {
                    url: Some(server.url("/")),
                    ..Default::default()
                })
                .unwrap();
            let (handle, worker) = builder.build_worker::<NativeCapabilities>();
            let _worker = runtime.spawn_worker(worker, true).unwrap();
            handle.send_start().unwrap();

            let mut log_id = 0;
            let mut flush = |id: &str, seq: u64| {
                let mock = server.mock(|when, then| {
                    when.method(POST)
                        .header("dd-session-id", id)
                        .body_includes(format!(r#""runtime_id":"{id}""#))
                        .body_includes(format!(r#""seq_id":{seq},"#));
                    then.status(202);
                });
                log_id += 1;
                handle
                    .try_send_msg(TelemetryActions::AddLog(make_log(log_id, "observation")))
                    .unwrap();
                handle
                    .try_send_msg(TelemetryActions::Lifecycle(LifecycleAction::FlushData))
                    .unwrap();
                runtime.block_on(handle.stats().unwrap()).unwrap().unwrap();
                assert_eq!(mock.calls(), 1, "runtime {id}, sequence {seq}");
            };

            flush("parent", 1);
            flush("parent", 2);
            // Successful and failed forks both use the parent-resume path.
            for seq in [3, 4] {
                runtime.before_fork();
                runtime.after_fork_parent().unwrap();
                flush("parent", seq);
            }

            for (id, parent) in [("child", "parent"), ("grandchild", "child")] {
                runtime.before_fork();
                metadata.set_identity(
                    id.into(),
                    InstrumentationSession {
                        id: id.into(),
                        root_id: "parent".into(),
                        parent_id: parent.into(),
                    },
                );
                runtime.after_fork_child().unwrap();
                flush(id, 1);
                flush(id, 2);
            }
            runtime.shutdown(None).unwrap();
        }

        /// After reset(), pending buffered telemetry and dedupe history is cleared.
        #[cfg_attr(miri, ignore)] // reqwest in build_worker
        #[tokio::test]
        async fn test_reset_clears_buffered_data() {
            let (handle, mut worker) = build_test_worker();

            // Populate every data field that reset() should clear.
            worker.data.dependencies.insert(Dependency {
                name: "dep".to_string(),
                ..Default::default()
            });
            worker.data.integrations.insert(Integration {
                name: "integration".to_string(),
                version: None,
                enabled: true,
                compatible: None,
                auto_enabled: None,
                ..Default::default()
            });
            worker.data.configurations.insert(Configuration {
                name: "cfg".to_string(),
                value: Some("true".to_string()),
                origin: ConfigurationOrigin::Code,
                config_id: None,
                seq_id: None,
            });
            worker.data.endpoints.insert(Endpoint {
                operation_name: "GET /health".to_string(),
                resource_name: "/health".to_string(),
                ..Default::default()
            });
            let (id, log) = make_log(42, "msg");
            worker.data.logs.get_mut_or_insert(id, log);

            // Register a metric context and add a data point.
            let key = handle.register_metric_context(
                "test.metric".to_string(),
                vec![],
                MetricType::Count,
                false,
                MetricNamespace::Tracers,
            );
            worker.data.metric_buckets.add_point(key, 1.0, vec![]);

            worker.reset();

            let stats = worker.stats();
            assert_eq!(
                stats.dependencies_stored, 0,
                "dependency dedupe history should be cleared"
            );
            assert_eq!(
                stats.dependencies_unflushed, 0,
                "dependency pending queue should be cleared"
            );
            assert_eq!(
                stats.integrations_stored, 0,
                "integration dedupe history should be cleared"
            );
            assert_eq!(
                stats.integrations_unflushed, 0,
                "integration pending queue should be cleared"
            );
            assert_eq!(
                stats.configurations_stored, 0,
                "configuration dedupe history should be cleared"
            );
            assert_eq!(
                stats.configurations_unflushed, 0,
                "configuration pending queue should be cleared"
            );
            assert_eq!(stats.logs, 0, "logs should be cleared");
            assert_eq!(
                stats.metric_buckets.buckets, 0,
                "metric buckets should be cleared"
            );
            assert_eq!(
                stats.metric_buckets.series, 0,
                "metric series should be cleared"
            );
            assert_eq!(
                worker.data.endpoints.len_stored(),
                0,
                "endpoints should be cleared"
            );
            assert!(
                worker.data.endpoints_is_first,
                "the child's first app-endpoints payload is a first one again"
            );
            assert!(worker.next_action.is_none(), "next_action should be None");
        }

        /// After reset(), actions queued in the mailbox before the fork are discarded.
        #[cfg_attr(miri, ignore)] // reqwest in build_worker
        #[tokio::test]
        async fn test_reset_drains_mailbox() {
            let (handle, mut worker) = build_test_worker();

            // Enqueue several actions that should be discarded.
            handle
                .try_send_msg(TelemetryActions::AddDependency(Dependency {
                    name: "dep".to_string(),
                    ..Default::default()
                }))
                .unwrap();
            let (id, log) = make_log(1, "pre-fork log");
            handle
                .try_send_msg(TelemetryActions::AddLog((id, log)))
                .unwrap();

            // Stage one action as if trigger() had already stored it.
            worker.next_action = Some(TelemetryActions::Lifecycle(LifecycleAction::Start));

            worker.reset();

            // The mailbox must be empty and next_action cleared.
            assert!(
                worker.mailbox.try_recv().is_err(),
                "mailbox should be empty"
            );
            assert!(worker.next_action.is_none(), "next_action should be None");
            // None of the queued actions should have been applied to pending state.
            let stats = worker.stats();
            assert_eq!(
                stats.dependencies_stored, 0,
                "queued AddDependency must not be applied"
            );
            assert_eq!(
                stats.dependencies_unflushed, 0,
                "queued AddDependency must not be pending"
            );
            assert_eq!(stats.logs, 0, "queued AddLog must be discarded");
        }

        #[cfg_attr(miri, ignore)]
        #[tokio::test]
        async fn metrics_reset_keeps_queued_start_and_staged_flush_alive() {
            let (handle, mut worker) = build_test_worker();
            worker.flavor = TelemetryWorkerFlavor::MetricsLogs;
            handle.send_start().unwrap();
            worker.reset();
            assert!(worker.data.started);
            assert!(worker.mailbox.try_recv().is_err());
            for action in [LifecycleAction::FlushMetricAggr, LifecycleAction::FlushData] {
                worker.deadlines.clear_pending();
                worker.next_action = Some(TelemetryActions::Lifecycle(action));
                worker.reset();
                assert!(worker.next_action.is_none());
                for expected in [LifecycleAction::FlushMetricAggr, LifecycleAction::FlushData] {
                    assert!(
                        worker
                            .deadlines
                            .deadlines
                            .iter()
                            .any(|(_, action)| *action == expected)
                    );
                }
            }
        }

        #[cfg_attr(miri, ignore)]
        #[tokio::test]
        async fn metrics_reset_preserves_ordered_lifecycle_state() {
            use LifecycleAction::*;

            for restartable in [false, true] {
                for (initial, staged, queued, expected) in [
                    (false, None, &[Start, Stop][..], false),
                    (true, None, &[Stop][..], false),
                    (true, Some(Stop), &[][..], false),
                    (false, Some(Start), &[Stop][..], false),
                    (true, Some(Stop), &[Start][..], true),
                    (false, None, &[Stop, Start][..], true),
                    (false, Some(Stop), &[Start, Stop][..], false),
                    (true, Some(FlushData), &[Stop][..], false),
                    (true, Some(FlushMetricAggr), &[Stop][..], false),
                    (false, None, &[Start, Stop, Start][..], true),
                    (false, None, &[][..], false),
                    (true, None, &[][..], true),
                ] {
                    let (handle, mut worker) = build_test_worker();
                    worker.flavor = TelemetryWorkerFlavor::MetricsLogs;
                    worker.config.restartable = restartable;
                    if initial {
                        handle.send_start().unwrap();
                        worker.trigger().await;
                        worker.run().await;
                    }
                    worker.next_action = staged.map(TelemetryActions::Lifecycle);
                    handle
                        .try_send_msg(TelemetryActions::AddLog(make_log(1, "parent")))
                        .unwrap();
                    for action in queued {
                        handle
                            .try_send_msg(TelemetryActions::Lifecycle(*action))
                            .unwrap();
                    }

                    worker.reset();

                    assert_eq!(
                        worker.data.started, expected,
                        "restartable={restartable}, initial={initial}, staged={staged:?}, queued={queued:?}"
                    );
                    assert_eq!(
                        worker.deadlines.deadlines.len(),
                        if expected { 2 } else { 0 }
                    );
                    assert!(worker.mailbox.try_recv().is_err());
                    assert!(worker.next_action.is_none());
                    assert_eq!(worker.stats().logs, 0);

                    handle.send_start().unwrap();
                    worker.trigger().await;
                    worker.run().await;
                    assert!(worker.data.started);
                    assert_eq!(worker.deadlines.deadlines.len(), 2);
                }
            }
        }

        /// After reset(), the worker accepts new telemetry and processes it normally.
        #[cfg_attr(miri, ignore)] // reqwest in build_worker
        #[tokio::test]
        async fn test_worker_accepts_new_data_after_reset() {
            let (handle, mut worker) = build_test_worker();
            worker.flavor = TelemetryWorkerFlavor::MetricsLogs;

            // Populate state before reset – this data must not survive.
            let (id, log) = make_log(99, "pre-fork");
            worker.data.logs.get_mut_or_insert(id, log);

            worker.reset();

            // Send a new log from the child side.
            let (id2, log2) = make_log(1, "post-fork");
            handle
                .try_send_msg(TelemetryActions::AddLog((id2, log2)))
                .unwrap();

            // Simulate one trigger() + run() cycle.
            worker.trigger().await;
            worker.run().await;

            let stats = worker.stats();
            // Only the new post-fork log should be buffered.
            assert_eq!(stats.logs, 1, "only post-fork log should be present");
        }

        /// After reset(), lifecycle state needed to keep periodic flushing alive is preserved.
        #[cfg_attr(miri, ignore)] // reqwest in build_worker
        #[tokio::test]
        async fn test_reset_preserves_started_and_deadlines() {
            let (_handle, mut worker) = build_test_worker();

            worker.data.started = true;
            worker
                .deadlines
                .schedule_event(LifecycleAction::FlushMetricAggr)
                .unwrap();
            worker
                .deadlines
                .schedule_event(LifecycleAction::FlushData)
                .unwrap();

            let deadlines_before = worker.deadlines.deadlines.clone();

            worker.reset();

            assert!(worker.data.started, "started flag should be preserved");
            assert_eq!(
                worker.deadlines.deadlines.len(),
                deadlines_before.len(),
                "scheduled deadlines should be preserved"
            );
            for ((_, actual), (_, expected)) in worker
                .deadlines
                .deadlines
                .iter()
                .zip(deadlines_before.iter())
            {
                assert_eq!(
                    actual, expected,
                    "deadline kinds should be preserved across reset"
                );
            }
        }
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn test_channel_close_flushes_and_parks_via_shared_runtime() {
        use httpmock::prelude::*;
        use libdd_shared_runtime::{ForkSafeRuntime, SharedRuntime};
        use std::time::Duration;

        const TELEMETRY_PATH: &str = "/telemetry/proxy/api/v2/apmtelemetry";

        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST).path(TELEMETRY_PATH);
            then.status(202).body("");
        });

        let mut builder = TelemetryWorkerBuilder::new(
            "host".into(),
            "svc".into(),
            "lang".into(),
            "1".into(),
            "tv".into(),
        );
        builder
            .config
            .set_endpoint(TelemetryEndpoint {
                url: Some(server.url("/")),
                ..Default::default()
            })
            .unwrap();
        builder.runtime_id = Some("rid".into());

        let shared_runtime = ForkSafeRuntime::new().expect("ForkSafeRuntime::new");
        let (telemetry_handle, worker) = builder.build_worker::<NativeCapabilities>();

        let _worker_handle = shared_runtime
            .spawn_worker(worker, false)
            .expect("spawn_worker");

        // Drive the worker into the started state so Stop has work to flush.
        telemetry_handle.send_start().expect("send_start");

        // Wait for the AppStarted batch so we know the worker reached started == true
        // before we close the channel.
        for _ in 0..50 {
            if mock.calls() >= 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            mock.calls() >= 1,
            "worker should POST at least once after Start"
        );

        // Close the mailbox by dropping the handle.
        let hits_before_close = mock.calls();
        drop(telemetry_handle);

        // The worker must dispatch Lifecycle::Stop, which flushes a final batch, then park.
        for _ in 0..50 {
            if mock.calls() > hits_before_close {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            mock.calls() > hits_before_close,
            "worker should flush a final batch after the channel is closed"
        );

        // Once parked, the worker must stop POSTing. Sample for a while and require the
        // hit count to stabilise (proves no Stop-emit loop).
        let stable_hits = mock.calls();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            mock.calls(),
            stable_hits,
            "worker must stop POSTing after parking; observed {} extra hits",
            mock.calls().saturating_sub(stable_hits),
        );
    }

    /// An action enqueued into the mailbox but not yet processed by the runloop
    /// must still be reflected in the final Stop flush. Drives `shutdown()`
    /// directly (no `run_loop`) so the assertion is deterministic.
    #[cfg_attr(miri, ignore)]
    #[tokio::test]
    async fn shutdown_drains_pending_actions_before_stop() {
        use crate::data::metrics::{MetricNamespace, MetricType};
        use httpmock::prelude::*;

        const TELEMETRY_PATH: &str = "/telemetry/proxy/api/v2/apmtelemetry";
        const METRIC_NAME: &str = "regression.drain_before_stop";

        let server = MockServer::start();
        let metric_mock = server.mock(|when, then| {
            when.method(POST)
                .path(TELEMETRY_PATH)
                .body_includes(format!(r#""metric":"{METRIC_NAME}""#));
            then.status(202).body("");
        });
        // Absorb the AppStarted / AppClosing payloads that don't carry the metric.
        let _lifecycle = server.mock(|when, then| {
            when.method(POST).path(TELEMETRY_PATH);
            then.status(202).body("");
        });

        let mut builder = TelemetryWorkerBuilder::new(
            "host".into(),
            "svc".into(),
            "lang".into(),
            "1".into(),
            "tv".into(),
        );
        builder
            .config
            .set_endpoint(TelemetryEndpoint {
                url: Some(server.url("/")),
                ..Default::default()
            })
            .unwrap();
        builder.runtime_id = Some("rid".into());
        let (handle, mut worker) = builder.build_worker::<NativeCapabilities>();

        let context = handle.register_metric_context(
            METRIC_NAME.into(),
            Vec::new(),
            MetricType::Count,
            false,
            MetricNamespace::Tracers,
        );

        // Get the worker into `started == true` so Stop performs the flush.
        let _ = worker
            .dispatch_action(TelemetryActions::Lifecycle(LifecycleAction::Start))
            .await;

        handle
            .add_point(1.0, &context, Vec::new())
            .expect("add_point");

        <TelemetryWorker<_> as libdd_shared_runtime::Worker>::shutdown(&mut worker).await;

        metric_mock.assert_calls(1);
    }

    mod fork_lifecycle {
        use super::super::*;
        use crate::config::TelemetryEndpoint;
        use crate::data::{Configuration, ConfigurationOrigin};
        use httpmock::prelude::*;
        use libdd_capabilities_impl::NativeCapabilities;
        use libdd_shared_runtime::{BlockingRuntime, ForkSafeRuntime, SharedRuntime};
        use libdd_types::mutable_metadata::InstrumentationSession;

        const TELEMETRY_PATH: &str = "/telemetry/proxy/api/v2/apmtelemetry";

        fn by_type<'a>(
            server: &'a MockServer,
            runtime_id: &str,
            request_type: &str,
        ) -> httpmock::Mock<'a> {
            let rid = format!(r#""runtime_id":"{runtime_id}""#);
            let rt = format!(r#""request_type":"{request_type}""#);
            server.mock(move |when, then| {
                when.method(POST)
                    .path(TELEMETRY_PATH)
                    .body_includes(rid)
                    .body_includes(rt);
                then.status(202).body("");
            })
        }

        fn config_change(name: &str) -> TelemetryActions {
            TelemetryActions::AddConfig(Configuration {
                name: name.into(),
                value: Some("1".into()),
                origin: ConfigurationOrigin::Default,
                config_id: None,
                seq_id: None,
            })
        }

        struct Fixture {
            server: MockServer,
            runtime: ForkSafeRuntime,
            metadata: MutableMetadataHandle,
            handle: TelemetryWorkerHandle<NativeCapabilities>,
            _worker: libdd_shared_runtime::WorkerHandle,
        }

        impl Fixture {
            fn new(emit_app_lifecycle: bool) -> Self {
                let server = MockServer::start();
                let runtime = ForkSafeRuntime::new().unwrap();
                let metadata = MutableMetadataHandle::default();
                metadata.set_identity(
                    "parent".into(),
                    InstrumentationSession {
                        id: "parent".into(),
                        ..Default::default()
                    },
                );
                let mut builder = TelemetryWorkerBuilder::new(
                    "host".into(),
                    "svc".into(),
                    "lang".into(),
                    "1".into(),
                    "tv".into(),
                );
                builder.flavor = TelemetryWorkerFlavor::Full;
                builder.mutable_metadata = Some(metadata.clone());
                builder.config.emit_app_lifecycle = emit_app_lifecycle;
                builder.config.telemetry_heartbeat_interval = Duration::from_secs(3600);
                builder
                    .config
                    .set_endpoint(TelemetryEndpoint {
                        url: Some(server.url("/")),
                        ..Default::default()
                    })
                    .unwrap();
                let (handle, worker) = builder.build_worker::<NativeCapabilities>();
                let _worker = runtime.spawn_worker(worker, true).unwrap();
                Fixture {
                    server,
                    runtime,
                    metadata,
                    handle,
                    _worker,
                }
            }

            fn sync(&self) {
                self.runtime
                    .block_on(self.handle.stats().unwrap())
                    .unwrap()
                    .unwrap();
            }

            fn fork_child(&self) {
                self.runtime.before_fork();
                self.metadata.set_identity(
                    "child".into(),
                    InstrumentationSession {
                        id: "child".into(),
                        root_id: "parent".into(),
                        parent_id: "parent".into(),
                    },
                );
                self.runtime.after_fork_child().unwrap();
            }

            fn flush(&self) {
                self.handle
                    .try_send_msg(TelemetryActions::Lifecycle(LifecycleAction::FlushData))
                    .unwrap();
                self.sync();
            }
        }

        /// A started worker kept across fork sends neither lifecycle event in the child, but
        /// still heartbeats and flushes its data on shutdown.
        #[cfg_attr(miri, ignore)]
        #[test]
        fn kept_root_worker_child_skips_lifecycle_events() {
            let f = Fixture::new(true);
            let parent_started = by_type(&f.server, "parent", "app-started");
            let child_started = by_type(&f.server, "child", "app-started");
            let child_closing = by_type(&f.server, "child", "app-closing");
            let child_heartbeat = by_type(&f.server, "child", "app-heartbeat");
            let child_config = f.server.mock(|when, then| {
                when.method(POST)
                    .path(TELEMETRY_PATH)
                    .body_includes(r#""runtime_id":"child""#)
                    .body_includes(r#""name":"fork.child.config""#);
                then.status(202).body("");
            });
            let _any = f.server.mock(|when, then| {
                when.method(POST).path(TELEMETRY_PATH);
                then.status(202).body("");
            });

            f.handle.send_start().unwrap();
            f.sync();
            parent_started.assert_calls(1);

            f.fork_child();
            f.flush();
            child_heartbeat.assert_calls(1);
            f.handle
                .try_send_msg(config_change("fork.child.config"))
                .unwrap();
            f.runtime.shutdown(None).unwrap();

            child_started.assert_calls(0);
            child_closing.assert_calls(0);
            child_config.assert_calls(1);
        }

        /// If the parent never started its worker, the child's later start sends no
        /// app-started but schedules heartbeats.
        #[cfg_attr(miri, ignore)]
        #[test]
        fn unstarted_parent_child_start_skips_app_started() {
            let f = Fixture::new(true);
            let started = f.server.mock(|when, then| {
                when.method(POST)
                    .path(TELEMETRY_PATH)
                    .body_includes(r#""request_type":"app-started""#);
                then.status(202).body("");
            });
            let child_closing = by_type(&f.server, "child", "app-closing");
            let child_heartbeat = by_type(&f.server, "child", "app-heartbeat");
            let _any = f.server.mock(|when, then| {
                when.method(POST).path(TELEMETRY_PATH);
                then.status(202).body("");
            });

            f.fork_child();
            f.handle.send_start().unwrap();
            f.flush();
            f.runtime.shutdown(None).unwrap();

            started.assert_calls(0);
            child_closing.assert_calls(0);
            child_heartbeat.assert_calls(1);
        }

        /// Fork preparation followed by parent resume does not reset the worker, so the parent
        /// still sends app-closing.
        #[cfg_attr(miri, ignore)]
        #[test]
        fn parent_after_fork_keeps_app_closing() {
            let f = Fixture::new(true);
            let closing = by_type(&f.server, "parent", "app-closing");
            let _any = f.server.mock(|when, then| {
                when.method(POST).path(TELEMETRY_PATH);
                then.status(202).body("");
            });

            f.handle.send_start().unwrap();
            f.sync();
            f.runtime.before_fork();
            f.runtime.after_fork_parent().unwrap();
            f.flush();
            f.runtime.shutdown(None).unwrap();

            closing.assert_calls(1);
        }

        /// A worker built with lifecycle events off (e.g. in an exec'd child) is unchanged: it
        /// heartbeats without app-started or app-closing.
        #[cfg_attr(miri, ignore)]
        #[test]
        fn lifecycle_disabled_at_build_sends_neither_event() {
            let f = Fixture::new(false);
            let started = by_type(&f.server, "parent", "app-started");
            let closing = by_type(&f.server, "parent", "app-closing");
            let heartbeat = by_type(&f.server, "parent", "app-heartbeat");
            let _any = f.server.mock(|when, then| {
                when.method(POST).path(TELEMETRY_PATH);
                then.status(202).body("");
            });

            f.handle.send_start().unwrap();
            f.flush();
            f.runtime.shutdown(None).unwrap();

            started.assert_calls(0);
            closing.assert_calls(0);
            heartbeat.assert_calls(1);
        }
    }

    #[cfg_attr(miri, ignore)]
    #[tokio::test]
    async fn add_point_finishes_before_the_agent_replies() {
        use crate::data::metrics::{MetricNamespace, MetricType};
        use crate::worker::metric_ring::RING_SIZE;
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::time::timeout;

        const DEADLINE: Duration = Duration::from_secs(10);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut builder = TelemetryWorkerBuilder::new(
            "host".into(),
            "svc".into(),
            "lang".into(),
            "1".into(),
            "tv".into(),
        );
        builder
            .config
            .set_endpoint(TelemetryEndpoint {
                url: Some(format!("http://{}", listener.local_addr().unwrap())),
                timeout_ms: 60_000,
                ..Default::default()
            })
            .unwrap();
        let (handle, mut worker) = builder.build_worker::<NativeCapabilities>();
        let context = handle.register_metric_context(
            "regression.full_metric_buffer".into(),
            Vec::new(),
            MetricType::Count,
            false,
            MetricNamespace::Tracers,
        );

        let start = tokio::spawn(async move {
            let _ = worker
                .dispatch_action(TelemetryActions::Lifecycle(LifecycleAction::Start))
                .await;
            worker
        });
        let mut agent = timeout(DEADLINE, async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut method = [0; 5];
            socket.read_exact(&mut method).await.unwrap();
            assert_eq!(&method, b"POST ");
            socket
        })
        .await
        .expect("the worker did not send its startup request");

        let (finished, burst) = tokio::sync::oneshot::channel();
        let producer = std::thread::spawn({
            let handle = handle.clone();
            move || {
                let result =
                    (0..=RING_SIZE).try_for_each(|_| handle.add_point(1.0, &context, Vec::new()));
                let _ = finished.send(result);
            }
        });
        let before_reply = timeout(DEADLINE, burst).await;
        assert!(
            !start.is_finished(),
            "the HTTP request ended before the agent replied"
        );
        agent
            .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        let mut worker = timeout(DEADLINE, start).await.unwrap().unwrap();

        worker.flush_metric_aggregates();
        before_reply
            .expect("add_point waited for the agent")
            .unwrap()
            .unwrap();
        producer.join().unwrap();
        let series: Vec<_> = worker.data.metric_buckets.flush_series().collect();
        assert_eq!(series.len(), 1);
        assert_eq!(series[0].0, context);
        assert_eq!(series[0].2[0].1, RING_SIZE as f64);
        let tag = crate::Tag::new("phase", "after_burst").unwrap();
        handle.add_point(2.0, &context, vec![tag.clone()]).unwrap();
        worker.flush_metric_aggregates();
        let (_, tags, points) = worker.data.metric_buckets.flush_series().next().unwrap();
        assert_eq!(tags, vec![tag]);
        assert_eq!(points[0].1, 2.0);
    }

    /// Whether the agent took a payload decides if it leaves the queue: transport failures and
    /// retryable statuses keep it for the next flush, other statuses drop it.
    mod delivery_ack {
        use super::super::*;
        use crate::config::TelemetryEndpoint;
        use crate::data::LogLevel;
        use std::cell::RefCell;
        use std::collections::VecDeque;

        #[derive(Debug, Clone, Copy)]
        enum Reply {
            Status(u16),
            NetworkError,
        }

        thread_local! {
            /// Replies for the next requests, in order; an empty script answers 202.
            static SCRIPT: RefCell<VecDeque<Reply>> = const { RefCell::new(VecDeque::new()) };
            /// Every request body the worker sent, paired with the reply it got.
            static SENT: RefCell<Vec<(Reply, String)>> = const { RefCell::new(Vec::new()) };
        }

        fn reply_next(replies: &[Reply]) {
            SCRIPT.with(|s| s.borrow_mut().extend(replies.iter().copied()));
        }

        fn take_sent() -> Vec<(Reply, String)> {
            SENT.with(|s| std::mem::take(&mut *s.borrow_mut()))
        }

        /// Fake agent: answers each request from `SCRIPT`. Timers never fire, so every
        /// lifecycle action is driven by the test.
        #[derive(Debug, Clone, Copy)]
        struct ScriptedAgent;

        impl HttpClientCapability for ScriptedAgent {
            fn new_client() -> Self {
                ScriptedAgent
            }
            fn new_periodic() -> Self {
                ScriptedAgent
            }
            fn request(
                &self,
                req: http::Request<Bytes>,
            ) -> impl Future<Output = Result<http::Response<Bytes>, HttpError>> + MaybeSend
            {
                let reply = SCRIPT
                    .with(|s| s.borrow_mut().pop_front())
                    .unwrap_or(Reply::Status(202));
                let body = String::from_utf8_lossy(req.body()).into_owned();
                SENT.with(|s| s.borrow_mut().push((reply, body)));
                async move {
                    match reply {
                        Reply::Status(code) => Ok(http::Response::builder()
                            .status(code)
                            .body(Bytes::new())
                            .unwrap()),
                        Reply::NetworkError => {
                            Err(HttpError::Network(anyhow::anyhow!("connection refused")))
                        }
                    }
                }
            }
        }

        impl SleepCapability for ScriptedAgent {
            fn new() -> Self {
                ScriptedAgent
            }
            fn sleep(&self, _duration: Duration) -> impl Future<Output = ()> + MaybeSend {
                std::future::pending()
            }
        }

        fn build_scripted_worker(flavor: TelemetryWorkerFlavor) -> TelemetryWorker<ScriptedAgent> {
            let mut b = TelemetryWorkerBuilder::new(
                "h".into(),
                "svc".into(),
                "lang".into(),
                "1".into(),
                "tv".into(),
            );
            b.config
                .set_endpoint(TelemetryEndpoint {
                    url: Some("http://localhost:8126".to_owned()),
                    ..Default::default()
                })
                .unwrap();
            b.runtime_id = Some("rid".into());
            b.flavor = flavor;
            b.build_worker::<ScriptedAgent>().1
        }

        async fn dispatch(worker: &mut TelemetryWorker<ScriptedAgent>, action: TelemetryActions) {
            let _ = match worker.flavor {
                TelemetryWorkerFlavor::Full => worker.dispatch_action(action).await,
                TelemetryWorkerFlavor::MetricsLogs => {
                    worker.dispatch_metrics_logs_action(action).await
                }
            };
        }

        async fn started_worker(flavor: TelemetryWorkerFlavor) -> TelemetryWorker<ScriptedAgent> {
            let mut worker = build_scripted_worker(flavor);
            dispatch(
                &mut worker,
                TelemetryActions::Lifecycle(LifecycleAction::Start),
            )
            .await;
            take_sent();
            worker
        }

        fn flush() -> TelemetryActions {
            TelemetryActions::Lifecycle(LifecycleAction::FlushData)
        }

        fn serde_dep() -> TelemetryActions {
            TelemetryActions::AddDependency(Dependency {
                name: "serde".into(),
                version: None,
                hash: None,
                metadata: None,
            })
        }

        fn make_log(id: u64) -> (LogIdentifier, Log) {
            (
                LogIdentifier { identifier: id },
                Log {
                    message: format!("log-{id}"),
                    level: LogLevel::Warn,
                    stack_trace: None,
                    count: 1,
                    tags: String::new(),
                    is_sensitive: false,
                    is_crash: false,
                },
            )
        }

        /// Bodies the agent accepted (2xx).
        fn delivered(sent: &[(Reply, String)]) -> Vec<&str> {
            sent.iter()
                .filter(|(r, _)| matches!(r, Reply::Status(c) if (200..300).contains(c)))
                .map(|(_, b)| b.as_str())
                .collect()
        }

        #[cfg_attr(miri, ignore)]
        #[tokio::test]
        async fn dependency_survives_network_error_until_next_flush() {
            let mut worker = started_worker(TelemetryWorkerFlavor::Full).await;
            dispatch(&mut worker, serde_dep()).await;

            reply_next(&[Reply::NetworkError]);
            dispatch(&mut worker, flush()).await;
            dispatch(&mut worker, flush()).await;

            let sent = take_sent();
            assert!(
                delivered(&sent)
                    .iter()
                    .any(|b| b.contains(r#""name":"serde""#)),
                "the dependency was dropped after a network error: {sent:?}"
            );
        }

        #[cfg_attr(miri, ignore)]
        #[tokio::test]
        async fn dependency_survives_retryable_status_until_next_flush() {
            for status in [500, 503, 408, 429] {
                let mut worker = started_worker(TelemetryWorkerFlavor::Full).await;
                dispatch(&mut worker, serde_dep()).await;

                reply_next(&[Reply::Status(status)]);
                dispatch(&mut worker, flush()).await;
                dispatch(&mut worker, flush()).await;

                let sent = take_sent();
                assert!(
                    delivered(&sent)
                        .iter()
                        .any(|b| b.contains(r#""name":"serde""#)),
                    "the dependency was dropped after a {status}: {sent:?}"
                );
            }
        }

        /// A permanent rejection must not loop forever: the payload counts as handled.
        #[cfg_attr(miri, ignore)]
        #[tokio::test]
        async fn client_error_status_is_not_retried() {
            for status in [400, 404, 413] {
                let mut worker = started_worker(TelemetryWorkerFlavor::Full).await;
                dispatch(&mut worker, serde_dep()).await;

                reply_next(&[Reply::Status(status)]);
                dispatch(&mut worker, flush()).await;
                dispatch(&mut worker, flush()).await;

                let sent = take_sent();
                assert_eq!(sent.len(), 2, "{sent:?}");
                assert!(sent[0].1.contains(r#""name":"serde""#), "{sent:?}");
                assert!(
                    !sent[1].1.contains(r#""name":"serde""#),
                    "a payload rejected with {status} was sent again: {sent:?}"
                );
                assert_eq!(worker.data.dependencies.len_unflushed(), 0);
            }
        }

        #[cfg_attr(miri, ignore)]
        #[tokio::test]
        async fn failed_first_endpoints_send_keeps_is_first() {
            let mut worker = started_worker(TelemetryWorkerFlavor::Full).await;
            dispatch(
                &mut worker,
                TelemetryActions::AddEndpoint(Endpoint {
                    operation_name: "http.request".into(),
                    resource_name: "GET /a".into(),
                    ..Default::default()
                }),
            )
            .await;

            reply_next(&[Reply::NetworkError]);
            dispatch(&mut worker, flush()).await;
            assert!(
                worker.data.endpoints_is_first,
                "a failed send flipped endpoints_is_first"
            );

            dispatch(&mut worker, flush()).await;
            let sent = take_sent();
            let delivered = delivered(&sent);
            assert!(
                delivered
                    .iter()
                    .any(|b| b.contains("GET /a") && b.contains(r#""is_first":true"#)),
                "the first endpoints payload was not delivered with is_first: {sent:?}"
            );
            assert!(!worker.data.endpoints_is_first);
        }

        /// The MetricsLogs flavor (data-pipeline) has no extended heartbeat, so a failed flush
        /// must keep its logs for the next one.
        #[cfg_attr(miri, ignore)]
        #[tokio::test]
        async fn metrics_logs_logs_survive_failed_flush() {
            let mut worker = started_worker(TelemetryWorkerFlavor::MetricsLogs).await;
            dispatch(&mut worker, TelemetryActions::AddLog(make_log(7))).await;

            reply_next(&[Reply::Status(503)]);
            dispatch(&mut worker, flush()).await;
            dispatch(&mut worker, flush()).await;

            let sent = take_sent();
            assert!(
                delivered(&sent).iter().any(|b| b.contains("log-7")),
                "the log was dropped after a failed send: {sent:?}"
            );
            assert!(worker.data.logs.is_empty());
        }

        /// Logs stay queued while sends fail, so the queue is capped at `MAX_ITEMS`: a new log
        /// evicts the oldest, and a repeat of a queued log only bumps its count.
        #[cfg_attr(miri, ignore)]
        #[tokio::test]
        async fn logs_queue_is_bounded() {
            for flavor in [
                TelemetryWorkerFlavor::Full,
                TelemetryWorkerFlavor::MetricsLogs,
            ] {
                let mut worker = started_worker(flavor).await;
                let total = u64::try_from(MAX_ITEMS).unwrap() + 10;
                for id in 0..total {
                    dispatch(&mut worker, TelemetryActions::AddLog(make_log(id))).await;
                }
                assert_eq!(worker.data.logs.len(), MAX_ITEMS, "{flavor:?}");
                let ids: Vec<u64> = worker.data.logs.iter().map(|(k, _)| k.identifier).collect();
                assert_eq!(
                    ids.first(),
                    Some(&10),
                    "{flavor:?}: oldest logs evicted first"
                );
                assert_eq!(ids.last(), Some(&(total - 1)), "{flavor:?}");

                // A repeat of a queued log at capacity bumps the count and evicts nothing.
                dispatch(&mut worker, TelemetryActions::AddLog(make_log(10))).await;
                assert_eq!(worker.data.logs.len(), MAX_ITEMS, "{flavor:?}");
                assert_eq!(
                    worker
                        .data
                        .logs
                        .get(&LogIdentifier { identifier: 10 })
                        .map(|l| l.count),
                    Some(2),
                    "{flavor:?}"
                );
            }
        }
    }
}
