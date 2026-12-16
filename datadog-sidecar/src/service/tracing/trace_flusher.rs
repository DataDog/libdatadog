// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use super::TraceSendData;
use crate::agent_remote_config::AgentRemoteConfigWriter;
use crate::service::agent_info::AgentInfoGuard;
use futures::future::join_all;
use libdd_capabilities_impl::{HttpClientCapability, NativeCapabilities};
use libdd_ipc::platform::NamedShmHandle;
use libdd_ipc::rate_limiter::LocalLimiter;
use libdd_trace_utils::trace_utils;
use libdd_trace_utils::trace_utils::SendData;
use libdd_trace_utils::trace_utils::SendDataResult;
use libdd_types::Endpoint;
use libdd_types::MutexExt;
use serde::{Deserialize, Serialize};
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::ops::DerefMut;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::select;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::task::{JoinError, JoinHandle};
use tracing::{debug, error, info, warn};

const DEFAULT_MIN_FORCE_FLUSH_SIZE_BYTES: u32 = 1_000_000;

/// The share of the watchdog's memory limit that payloads may hold from receipt until sent: a
/// decoded trace payload measured 3 to 7 times its size in RSS, so an eighth stays below it.
const PAYLOAD_MEMORY_SHARE: usize = 8;

/// At most this many mapped payloads received and not sent yet, each one VMA: an eighth of the
/// default `vm.max_map_count`, 65530, leaves the rest to the process.
const MAX_PAYLOADS: u32 = 8192;

/// Rejections are logged at most this often, each line counting all of them.
const REJECTION_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// The room a payload takes in the budget of [`TraceFlusher::reserve`], until it was sent.
pub(crate) type PayloadPermit = OwnedSemaphorePermit;

/// Work processed in order by the intake task shared by all connections.
enum IntakeMessage {
    Payload(Box<dyn FnOnce(PayloadPermit) + Send>, PayloadPermit),
    Barrier(oneshot::Sender<()>),
}

/// The channel to the task decoding the received payloads, and that task.
type Intake = (mpsc::Sender<IntakeMessage>, JoinHandle<()>);

/// `TraceFlusherStats` holds stats of the trace flusher like the count of allocated shared memory
/// for agent config, agent config writers, last used entries in agent configs, and the size of send
/// data.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct TraceFlusherStats {
    pub(crate) agent_config_allocated_shm: u32,
    pub(crate) agent_config_writers: u32,
    pub(crate) agent_configs_last_used_entries: u32,
    pub(crate) send_data_size: u32,
    /// Bytes reserved by the payloads received and not sent yet.
    pub(crate) payload_bytes_reserved: u32,
    pub(crate) payloads_rejected: u64,
}

struct AgentRemoteConfig {
    writer: AgentRemoteConfigWriter<NamedShmHandle>,
    last_write: Instant,
}

#[derive(Default)]
struct AgentRemoteConfigs {
    writers: HashMap<Endpoint, AgentRemoteConfig>,
    last_used: BTreeMap<Instant, Endpoint>,
}

#[derive(Default)]
struct TraceFlusherData {
    traces: TraceSendData,
    /// Agent info of the V1 sends in `traces`, by target, for a 404 to turn V1 off.
    v1_agent_infos: HashMap<Endpoint, Arc<AgentInfoGuard>>,
    flusher: Option<JoinHandle<()>>,
    /// When the buffered traces must be flushed: the earliest `enqueue` time plus the flush
    /// interval of the session that enqueued them.
    deadline: Option<Instant>,
}

#[derive(Default)]
pub struct TraceFlusherMetrics {
    pub api_requests: u64,
    pub api_responses_count_per_code: HashMap<u16, u64>,
    pub api_errors_timeout: u64,
    pub api_errors_network: u64,
    pub api_errors_status_code: u64,
    pub bytes_sent: u64,
    pub chunks_sent: u64,
    pub chunks_dropped: u64,
    /// Received payloads dropped before decoding, see [`TraceFlusher::reserve_bytes`].
    pub payloads_rejected: u64,
}

impl TraceFlusherMetrics {
    fn update(&mut self, result: &SendDataResult) {
        self.api_requests += result.requests_count;
        self.api_errors_timeout += result.errors_timeout;
        self.api_errors_network += result.errors_network;
        self.api_errors_status_code += result.errors_status_code;
        self.bytes_sent += result.bytes_sent;
        self.chunks_sent += result.chunks_sent;
        self.chunks_dropped += result.chunks_dropped;

        for (status_code, count) in &result.responses_count_per_code {
            *self
                .api_responses_count_per_code
                .entry(*status_code)
                .or_default() += count;
        }
    }
}

/// `TraceFlusher` is a structure that manages the flushing of traces.
/// It contains the traces to be sent, the flusher task, the interval for flushing,
/// the minimum sizes for force flushing and dropping, and the remote configs.
pub(crate) struct TraceFlusher {
    inner: Mutex<TraceFlusherData>,
    /// Wakes the flusher task when `deadline` moved earlier.
    deadline_changed: Notify,
    /// Upper bound on the per-session flush interval; `join` lowers it to 0.
    pub(crate) interval_ms: AtomicU64,
    pub(crate) min_force_flush_size_bytes: AtomicU32,
    pub(crate) min_force_drop_size_bytes: AtomicU32, // put a limit on memory usage
    remote_config: Mutex<AgentRemoteConfigs>,
    pub metrics: Mutex<TraceFlusherMetrics>,
    capabilities: NativeCapabilities,
    /// Bytes of the payloads received and not sent yet, see [`Self::reserve_bytes`].
    payload_budget: Arc<Semaphore>,
    payload_budget_bytes: u32,
    /// The channel to the task decoding received payloads, one for all connections.
    intake: Mutex<Option<Intake>>,
    payloads_rejected: AtomicU64,
    rejection_log: LocalLimiter,
}
impl Default for TraceFlusher {
    fn default() -> Self {
        Self::new(crate::watchdog::DEFAULT_MAX_MEMORY_USAGE_BYTES)
    }
}
impl TraceFlusher {
    /// A flusher whose received payloads hold at most a [`PAYLOAD_MEMORY_SHARE`]th of
    /// `max_memory`, the watchdog's limit.
    pub(crate) fn new(max_memory: usize) -> Self {
        let payload_budget_bytes = u32::try_from(max_memory / PAYLOAD_MEMORY_SHARE)
            .unwrap_or(u32::MAX)
            .max(1);
        Self {
            inner: Mutex::new(TraceFlusherData::default()),
            deadline_changed: Notify::new(),
            interval_ms: AtomicU64::new(u64::MAX),
            min_force_flush_size_bytes: AtomicU32::new(DEFAULT_MIN_FORCE_FLUSH_SIZE_BYTES),
            min_force_drop_size_bytes: AtomicU32::new(trace_utils::MAX_PAYLOAD_SIZE as u32),
            remote_config: Mutex::new(Default::default()),
            metrics: Mutex::new(Default::default()),
            capabilities: NativeCapabilities::new_client(),
            // A u32 fits in a usize on every supported target.
            payload_budget: Arc::new(Semaphore::new(payload_budget_bytes as usize)),
            payload_budget_bytes,
            intake: Mutex::new(None),
            payloads_rejected: AtomicU64::new(0),
            rejection_log: LocalLimiter::default(),
        }
    }

    /// Room for a received `kind` payload of `size` bytes until it was sent or given up on, or
    /// `None` if the payloads received and not sent yet fill the budget, which a slow agent does:
    /// the newest payload is then dropped at once, logged and counted, rather than held.
    pub(crate) fn reserve_bytes(&self, size: usize, kind: &str) -> Option<PayloadPermit> {
        self.reserve(size, 1, kind)
    }

    /// [`Self::reserve_bytes`] for a payload held in a mapping: it costs at least a
    /// [`MAX_PAYLOADS`]th of the budget, so that the mappings are bounded too.
    pub(crate) fn reserve_mapped(&self, size: usize, kind: &str) -> Option<PayloadPermit> {
        self.reserve(size, self.payload_budget_bytes.div_ceil(MAX_PAYLOADS), kind)
    }

    fn reserve(&self, size: usize, min_cost: u32, kind: &str) -> Option<PayloadPermit> {
        let budget = self.payload_budget_bytes;
        let cost = u32::try_from(size)
            .unwrap_or(u32::MAX)
            .clamp(min_cost, budget);
        let permit = self
            .payload_budget
            .clone()
            .try_acquire_many_owned(cost)
            .ok();
        if permit.is_none() {
            self.reject(format_args!(
                "Rejected a {kind} payload of {size} bytes: the payloads received and not sent yet \
                 already reserve {} of {budget} bytes (at most {MAX_PAYLOADS} of them mapped). Is \
                 the agent slow or unreachable?",
                self.payload_bytes_reserved()
            ));
        }
        permit
    }

    /// Counts a payload dropped before decoding, and logs `why` at most every
    /// [`REJECTION_LOG_INTERVAL`].
    fn reject(&self, why: fmt::Arguments) {
        let rejected = self.payloads_rejected.fetch_add(1, Ordering::Relaxed) + 1;
        self.metrics.lock_or_panic().payloads_rejected += 1;
        if self.rejection_log.inc(1, REJECTION_LOG_INTERVAL) {
            error!("{why} {rejected} rejected so far");
        }
    }

    fn payload_bytes_reserved(&self) -> u32 {
        let available = u32::try_from(self.payload_budget.available_permits()).unwrap_or(u32::MAX);
        self.payload_budget_bytes.saturating_sub(available)
    }

    /// Runs `decode` with `permit`, from [`Self::reserve_bytes`], on the task decoding the
    /// received payloads in order: one for all connections, rather than one task per payload.
    pub(crate) fn submit(
        &self,
        permit: PayloadPermit,
        decode: impl FnOnce(PayloadPermit) + Send + 'static,
    ) {
        let mut intake = self.intake.lock_or_panic();
        let (sender, _) = intake.get_or_insert_with(|| {
            // Each queued payload holds a permit: mapped ones cannot fill it, only smaller ones.
            // A u32 fits in a usize on every supported target.
            let (sender, mut receiver) = mpsc::channel(MAX_PAYLOADS as usize);
            let task = tokio::spawn(async move {
                while let Some(message) = receiver.recv().await {
                    match message {
                        IntakeMessage::Payload(decode, permit) => decode(permit),
                        IntakeMessage::Barrier(done) => {
                            let _ = done.send(());
                        }
                    }
                }
            });
            (sender, task)
        });
        match sender.try_send(IntakeMessage::Payload(Box::new(decode), permit)) {
            Ok(()) => {}
            // The task still runs, and `join` must wait for what it queued.
            Err(TrySendError::Full(_)) => self.reject(format_args!(
                "Rejected a trace payload: {MAX_PAYLOADS} payloads received wait to be decoded."
            )),
            // Only a panicking decode ends the task, dropping what it queued and this payload: the
            // next one starts another task.
            Err(TrySendError::Closed(_)) => {
                error!("Dropped a trace payload: the task decoding them ended");
                *intake = None;
            }
        }
    }

    /// Enqueue a `SendData` to the traces and triggers a flush if the size exceeds the minimum
    /// force flush size.
    ///
    /// # Arguments
    ///
    /// * `data` - A `SendData` instance that needs to be added to the traces.
    /// * `flush_interval` - The enqueuing session's flush interval: `data` is sent at the latest
    ///   this long from now. The flusher is shared by all sessions, so each keeps its own interval.
    /// * `v1_agent_info` - For a V1 send, the agent info in which a 404 turns V1 off.
    /// * `permit` - From [`Self::reserve_bytes`], kept until `data` was sent or given up on.
    pub(crate) fn enqueue(
        self: &Arc<Self>,
        data: SendData,
        flush_interval: Duration,
        v1_agent_info: Option<Arc<AgentInfoGuard>>,
        permit: PayloadPermit,
    ) {
        let mut flush_data = self.inner.lock_or_panic();
        let flush_data = flush_data.deref_mut();

        if data.len() > self.min_force_drop_size_bytes.load(Ordering::Relaxed) as usize {
            error!(
                "Error sending trace. Individual trace size of {}B exceeds {}B limit",
                data.len(),
                self.min_force_drop_size_bytes.load(Ordering::Relaxed) as usize
            );
            return;
        }

        if let Some(agent_info) = v1_agent_info {
            flush_data
                .v1_agent_infos
                .insert(data.get_target().clone(), agent_info);
        }
        flush_data.traces.send_data_size += data.len();
        flush_data.traces.send_data.push(data);
        flush_data.traces.permits.push(permit);

        let max_interval = Duration::from_millis(self.interval_ms.load(Ordering::Relaxed));
        // An interval too large to represent never expires (explicit flushes only).
        if let Some(deadline) = Instant::now().checked_add(flush_interval.min(max_interval))
            && flush_data.deadline.is_none_or(|d| deadline < d)
        {
            flush_data.deadline = Some(deadline);
            self.deadline_changed.notify_one();
        }

        if flush_data.flusher.is_none() {
            let (force_flush_tx, force_flush_rx) = oneshot::channel();
            flush_data.flusher = Some(self.clone().start_trace_flusher(force_flush_rx));
            flush_data.traces.force_flush = Some(force_flush_tx);
        }

        if flush_data.traces.send_data_size
            > self.min_force_flush_size_bytes.load(Ordering::Relaxed) as usize
        {
            flush_data.traces.flush();
        }
    }

    /// Join the flusher task and flush the remaining traces.
    ///
    /// # Returns
    ///
    /// * A `Result` which is `Ok` if the flusher task successfully joins, or `Err` if the flusher
    ///   task panics.
    ///
    /// If the flusher task is not running, it returns `Ok`.
    pub(crate) async fn join(&self) -> anyhow::Result<(), JoinError> {
        // Decoded and enqueued first, to be flushed below.
        let intake = self.intake.lock_or_panic().take();
        if let Some((sender, task)) = intake {
            drop(sender);
            task.await?;
        }
        let flusher = {
            let mut flush_data = self.inner.lock_or_panic();
            self.interval_ms.store(0, Ordering::SeqCst);
            flush_data.traces.flush();
            flush_data.deref_mut().flusher.take()
        };
        if let Some(flusher) = flusher {
            flusher.await
        } else {
            Ok(())
        }
    }

    /// Get the statistics of the trace flusher.
    ///
    /// # Returns
    ///
    /// * A `TraceFlusherStats` instance that contains the statistics of the trace flusher.
    ///
    /// This method retrieves the statistics of the trace flusher, including the count of allocated
    /// shared memory for agent config, agent config writers, last used entries in agent
    /// configs, and the size of send data.
    pub(crate) fn stats(&self) -> TraceFlusherStats {
        let rc = self.remote_config.lock_or_panic();
        TraceFlusherStats {
            agent_config_allocated_shm: rc.writers.values().map(|r| r.writer.size() as u32).sum(),
            agent_config_writers: rc.writers.len() as u32,
            agent_configs_last_used_entries: rc.last_used.len() as u32,
            send_data_size: self.inner.lock_or_panic().traces.send_data_size as u32,
            payload_bytes_reserved: self.payload_bytes_reserved(),
            payloads_rejected: self.payloads_rejected.load(Ordering::Relaxed),
        }
    }

    pub fn collect_metrics(&self) -> TraceFlusherMetrics {
        std::mem::take(&mut self.metrics.lock_or_panic())
    }

    fn write_remote_configs(&self, endpoint: Endpoint, contents: Vec<u8>) {
        let configs = &mut *self.remote_config.lock_or_panic();

        let mut entry = configs.writers.entry(endpoint.clone());
        let writer = match entry {
            Entry::Occupied(ref mut entry) => entry.get_mut(),
            Entry::Vacant(entry) => {
                if let Ok(writer) = crate::agent_remote_config::new_writer(&endpoint) {
                    entry.insert(AgentRemoteConfig {
                        writer,
                        last_write: Instant::now(),
                    })
                } else {
                    return;
                }
            }
        };
        writer.writer.write(contents.as_slice());

        let now = Instant::now();
        let last = writer.last_write;
        writer.last_write = now;

        configs.last_used.remove(&last);
        configs.last_used.insert(now, endpoint);

        while let Some((&time, _)) = configs.last_used.iter().next() {
            if time + Duration::new(50, 0) > Instant::now() {
                break;
            }
            #[allow(clippy::unwrap_used)]
            configs
                .writers
                .remove(&configs.last_used.remove(&time).unwrap());
        }
    }

    #[allow(clippy::type_complexity)]
    fn replace_trace_send_data(
        &self,
        force_flush_tx: oneshot::Sender<Option<mpsc::Sender<()>>>,
    ) -> (
        Vec<SendData>,
        HashMap<Endpoint, Arc<AgentInfoGuard>>,
        Vec<PayloadPermit>,
    ) {
        let (trace_buffer, v1_agent_infos, permits) = {
            let mut data = self.inner.lock_or_panic();
            data.deadline = None;
            let traces = std::mem::replace(
                &mut data.traces,
                TraceSendData {
                    send_data: vec![],
                    send_data_size: 0,
                    force_flush: Some(force_flush_tx),
                    permits: vec![],
                },
            );
            (
                traces.send_data,
                std::mem::take(&mut data.v1_agent_infos),
                traces.permits,
            )
        };
        (
            trace_utils::coalesce_send_data_with_chunk_env_version(trace_buffer, |endpoint| {
                // Agentless stays off: only agents 7.87+ are known to read the chunk attributes.
                endpoint.api_key().is_none()
                    && v1_agent_infos
                        .get(endpoint)
                        .is_some_and(|info| info.v1_chunk_env_version())
            })
            .into_iter()
            .collect(),
            v1_agent_infos,
            permits,
        )
    }

    async fn send_and_handle_trace(
        &self,
        send_data: SendData,
        v1_agent_info: Option<Arc<AgentInfoGuard>>,
    ) {
        let endpoint = send_data.get_target().clone();
        let response = send_data.send(&self.capabilities).await;
        self.metrics.lock_or_panic().update(&response);
        match response.last_result {
            Ok(response) if response.status().is_success() => {
                if endpoint.api_key().is_none() {
                    // not when intake
                    self.write_remote_configs(endpoint.clone(), response.into_body().to_vec());
                }
                info!("Successfully flushed traces to {endpoint:?}");
            }
            Ok(response) => {
                // As in the TraceExporter, the 404'd V1 payload is dropped, not re-sent as v0.4.
                if response.status() == http::StatusCode::NOT_FOUND
                    && let Some(agent_info) = v1_agent_info
                    && agent_info.reject_v1()
                {
                    warn!("V1 trace send returned 404; sending v0.4 until the agent info changes");
                }
                error!(
                    "Error sending traces to {endpoint:?}: HTTP status {}",
                    response.status()
                );
            }
            Err(e) => {
                error!("Error sending trace: {e:?}");
            }
        }
    }

    fn start_trace_flusher(
        self: Arc<Self>,
        mut force_flush_rx: oneshot::Receiver<Option<mpsc::Sender<()>>>,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                let mut flush_done_sender = None;
                loop {
                    let deadline = self.inner.lock_or_panic().deadline;
                    select! {
                        _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now).into()),
                            if deadline.is_some() => break,
                        // An earlier deadline was set: re-arm the sleep.
                        _ = self.deadline_changed.notified() => {},
                        result = &mut force_flush_rx => {
                            if let Ok(sender) = result {
                                flush_done_sender = sender;
                            }
                            break;
                        },
                    }
                }

                debug!(
                    "Start flushing {} bytes worth of traces",
                    self.inner.lock_or_panic().traces.send_data_size
                );

                let (new_force_flush_tx, new_force_flush_rx) = oneshot::channel();
                force_flush_rx = new_force_flush_rx;

                let (send_data, v1_agent_infos, permits) =
                    self.replace_trace_send_data(new_force_flush_tx);
                join_all(send_data.into_iter().map(|d| {
                    let v1_agent_info = v1_agent_infos.get(d.get_target()).cloned();
                    self.send_and_handle_trace(d, v1_agent_info)
                }))
                .await;
                // Sent, or the retries were exhausted.
                drop(permits);

                drop(flush_done_sender);

                let mut data = self.inner.lock_or_panic();
                let data = data.deref_mut();
                if data.traces.send_data.is_empty() {
                    data.flusher = None;
                    break;
                }
            }
        })
    }

    /// Flushes immediately, including all payloads submitted before this call.
    pub async fn flush(&self) {
        let intake = self
            .intake
            .lock_or_panic()
            .as_ref()
            .map(|(sender, _)| sender.clone());
        if let Some(intake) = intake {
            let (barrier, done) = oneshot::channel();
            if intake.send(IntakeMessage::Barrier(barrier)).await.is_ok() {
                let _ = done.await;
            }
            // Even if the intake task ended, flush everything it managed to enqueue.
        }
        let flush_done = self.inner.lock_or_panic().traces.await_flush();
        flush_done.await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::agent_info::AgentInfos;
    use httpmock::MockServer;
    use libdd_tinybytes::BytesString;
    use libdd_trace_utils::send_with_retry::{RetryBackoffType, RetryStrategy};
    use libdd_trace_utils::span::v1;
    use libdd_trace_utils::test_utils::{create_send_data, poll_for_mock_hit};
    use libdd_trace_utils::trace_utils::TracerHeaderTags;
    use libdd_trace_utils::tracer_payload::TracerPayloadCollection;
    use std::sync::Arc;

    /// Enqueues `data` with the room it takes.
    fn enqueue(flusher: &Arc<TraceFlusher>, data: SendData, flush_interval: Duration) {
        let permit = flusher.reserve_bytes(data.len(), "trace").unwrap();
        flusher.enqueue(data, flush_interval, None, permit);
    }

    #[cfg_attr(miri, ignore)]
    #[tokio::test]
    // Test scenario: Enqueue two traces with a size less than the minimum force flush size, and
    // observe that a request to the trace agent is not made. Then enqueue a third trace exceeding
    // the min force flush size, and observe that a request to the trace agent is made.
    async fn test_min_flush_size() {
        // Set the interval high enough that it can't cause a false positive
        let trace_flusher = Arc::new(TraceFlusher {
            interval_ms: AtomicU64::new(20_000),
            ..TraceFlusher::default()
        });

        let server = MockServer::start();

        let mut mock = server
            .mock_async(|_when, then| {
                then.status(202)
                    .header("content-type", "application/json")
                    .body(r#"{"status":"ok"}"#);
            })
            .await;

        let size = trace_flusher
            .min_force_flush_size_bytes
            .load(Ordering::Relaxed) as usize
            / 2;

        let target_endpoint =
            Endpoint::from_url(server.url("").to_owned().parse().unwrap()).with_api_key("test-key");

        let send_data_1 = create_send_data(size, &target_endpoint);
        let send_data_2 = create_send_data(size, &target_endpoint);
        let send_data_3 = create_send_data(size, &target_endpoint);

        enqueue(&trace_flusher, send_data_1, Duration::MAX);
        enqueue(&trace_flusher, send_data_2, Duration::MAX);

        assert!(poll_for_mock_hit(&mut mock, 10, 150, 0, false).await);

        // enqueue a trace that exceeds the min force flush size
        enqueue(&trace_flusher, send_data_3, Duration::MAX);

        assert!(poll_for_mock_hit(&mut mock, 25, 100, 1, true).await);
    }

    #[cfg_attr(miri, ignore)]
    #[tokio::test]
    async fn test_flush_on_interval() {
        // Set the interval lower than the default to reduce test time
        let trace_flusher = Arc::new(TraceFlusher {
            interval_ms: AtomicU64::new(250),
            ..TraceFlusher::default()
        });
        let server = MockServer::start();
        let mut mock = server
            .mock_async(|_when, then| {
                then.status(202)
                    .header("content-type", "application/json")
                    .body(r#"{"status":"ok"}"#);
            })
            .await;
        let size = trace_flusher
            .min_force_drop_size_bytes
            .load(Ordering::Relaxed) as usize
            - 1;
        let target_endpoint =
            Endpoint::from_url(server.url("").to_owned().parse().unwrap()).with_api_key("test-key");
        let send_data_1 = create_send_data(size, &target_endpoint);

        enqueue(&trace_flusher, send_data_1, Duration::MAX);

        // Sleep for a duration longer than the flush interval
        tokio::time::sleep(Duration::from_millis(
            trace_flusher.interval_ms.load(Ordering::Relaxed) + 1,
        ))
        .await;
        assert!(poll_for_mock_hit(&mut mock, 25, 100, 1, true).await);
    }

    #[cfg_attr(miri, ignore)]
    #[tokio::test]
    // Test scenario: A session with a very long flush interval enqueues a trace, then a session
    // with a short interval enqueues another. The short interval must wake the already sleeping
    // flusher instead of waiting for the long one.
    async fn test_shorter_session_interval_wakes_flusher() {
        let trace_flusher = Arc::new(TraceFlusher::default());
        let server = MockServer::start();
        let mut mock = server
            .mock_async(|_when, then| {
                then.status(202)
                    .header("content-type", "application/json")
                    .body(r#"{"status":"ok"}"#);
            })
            .await;
        let target_endpoint =
            Endpoint::from_url(server.url("").to_owned().parse().unwrap()).with_api_key("test-key");

        enqueue(
            &trace_flusher,
            create_send_data(100, &target_endpoint),
            Duration::from_secs(3000),
        );
        assert!(poll_for_mock_hit(&mut mock, 5, 50, 0, false).await);

        enqueue(
            &trace_flusher,
            create_send_data(100, &target_endpoint),
            Duration::from_millis(100),
        );
        assert!(poll_for_mock_hit(&mut mock, 25, 100, 1, true).await);
    }

    #[cfg_attr(miri, ignore)]
    #[tokio::test]
    // Test scenario: Enqueue a trace with a size greater than the minimum force drop size, and
    // observe that it is not sent.
    async fn test_drop_size_no_flush() {
        // Set the interval high enough that it can't cause a false positive
        let trace_flusher = Arc::new(TraceFlusher {
            interval_ms: AtomicU64::new(20_000),
            ..TraceFlusher::default()
        });
        let server = MockServer::start();
        let mut mock = server
            .mock_async(|_when, then| {
                then.status(202)
                    .header("content-type", "application/json")
                    .body(r#"{"status":"ok"}"#);
            })
            .await;

        let size = trace_flusher
            .min_force_drop_size_bytes
            .load(Ordering::Relaxed) as usize
            + 1;
        let target_endpoint =
            Endpoint::from_url(server.url("").to_owned().parse().unwrap()).with_api_key("test-key");

        let send_data_1 = create_send_data(size, &target_endpoint);

        enqueue(&trace_flusher, send_data_1, Duration::MAX);

        assert!(poll_for_mock_hit(&mut mock, 5, 250, 0, true).await);
    }

    #[cfg_attr(miri, ignore)]
    #[tokio::test]
    // Test scenario: a budget of three payloads and an agent that never answers. A fourth payload
    // is rejected and counted; once the sends were given up on, payloads are accepted again.
    async fn test_payloads_hold_their_room_until_sent_or_given_up() {
        const SIZE: usize = 1000;
        let trace_flusher = Arc::new(TraceFlusher::new(PAYLOAD_MEMORY_SHARE * 3 * SIZE));
        let agent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let target_endpoint = Endpoint::from_url(
            format!("http://{}/", agent.local_addr().unwrap())
                .parse()
                .unwrap(),
        )
        .with_timeout(100);
        // Accepts connections and never answers them.
        std::thread::spawn(move || agent.incoming().collect::<Vec<_>>());

        let permits: Vec<_> = (0..3)
            .map(|_| trace_flusher.reserve_bytes(SIZE, "trace"))
            .collect();
        assert!(
            trace_flusher.reserve_bytes(SIZE, "trace").is_none(),
            "beyond the budget"
        );
        assert_eq!(trace_flusher.stats().payloads_rejected, 1);
        for permit in permits {
            let mut send_data = create_send_data(SIZE, &target_endpoint);
            send_data.set_retry_strategy(RetryStrategy::new(
                0,
                0,
                RetryBackoffType::Constant,
                None,
            ));
            trace_flusher.enqueue(send_data, Duration::ZERO, None, permit.unwrap());
        }
        assert_eq!(
            trace_flusher.stats().payload_bytes_reserved as usize,
            3 * SIZE
        );

        trace_flusher.join().await.unwrap();
        assert_eq!(trace_flusher.stats().payload_bytes_reserved, 0);
        assert!(
            trace_flusher.reserve_bytes(SIZE, "trace").is_some(),
            "once given up on"
        );
    }

    #[test]
    // Test scenario: whatever the budget, at most MAX_PAYLOADS mapped payloads hold room, as each
    // holds a mapping, here with a budget that is not a multiple of it.
    fn test_mapped_payloads_are_bounded_in_count_whatever_the_budget() {
        const BUDGET: usize = 2 * MAX_PAYLOADS as usize - 1;
        let trace_flusher = TraceFlusher::new(BUDGET * PAYLOAD_MEMORY_SHARE);
        let mapped: Vec<_> = std::iter::from_fn(|| trace_flusher.reserve_mapped(1, "trace"))
            .take(BUDGET)
            .collect();
        assert!(
            mapped.len() <= MAX_PAYLOADS as usize,
            "{} mapped payloads hold room",
            mapped.len()
        );
    }

    #[cfg_attr(
        miri,
        ignore = "pure tokio Semaphore budget accounting over 16*MAX_PAYLOADS permits; no unsafe in path (~472-559s under miri)"
    )]
    #[test]
    // Test scenario: a payload in memory holds no mapping, so it costs its size alone, however
    // small: many more than MAX_PAYLOADS fit.
    fn test_payloads_in_memory_cost_their_size() {
        const BUDGET: usize = 16 * MAX_PAYLOADS as usize;
        let trace_flusher = TraceFlusher::new(BUDGET * PAYLOAD_MEMORY_SHARE);
        let in_memory: Vec<_> = std::iter::from_fn(|| trace_flusher.reserve_bytes(1, "trace"))
            .take(BUDGET)
            .collect();
        assert_eq!(in_memory.len(), BUDGET, "1-byte payloads within the budget");
    }

    #[cfg_attr(miri, ignore)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    // Test scenario: while the decoding task is held up, more payloads arrive than its channel
    // takes. The extra ones are rejected, and `join` still waits for every queued one.
    async fn test_a_full_intake_rejects_payloads_and_keeps_its_task() {
        // Not a multiple of MAX_PAYLOADS.
        let budget = 2 * MAX_PAYLOADS as usize - 1;
        let trace_flusher = TraceFlusher::new(budget * PAYLOAD_MEMORY_SHARE);
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (holding, decoding) = std::sync::mpsc::channel::<()>();
        let permit = trace_flusher.reserve_bytes(1, "trace").unwrap();
        trace_flusher.submit(permit, move |_| {
            holding.send(()).unwrap();
            let _ = held.recv();
        });
        decoding.recv().unwrap();
        let decoded = Arc::new(AtomicU64::new(0));
        let submitted = MAX_PAYLOADS as u64 + 10;
        for _ in 0..submitted {
            let permit = trace_flusher.reserve_bytes(1, "trace").unwrap();
            let decoded = decoded.clone();
            trace_flusher.submit(permit, move |_| {
                decoded.fetch_add(1, Ordering::Relaxed);
            });
        }
        let rejected = trace_flusher.stats().payloads_rejected;
        release.send(()).unwrap();
        trace_flusher.join().await.unwrap();
        let decoded_by_join = decoded.load(Ordering::Relaxed);
        assert_eq!(
            (decoded_by_join, rejected),
            (u64::from(MAX_PAYLOADS), submitted - u64::from(MAX_PAYLOADS)),
            "decoded once joined, and rejected"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(decoded.load(Ordering::Relaxed), decoded_by_join);
    }

    #[cfg_attr(miri, ignore)]
    #[tokio::test]
    async fn test_flush_waits_for_submitted_payloads() {
        let trace_flusher = Arc::new(TraceFlusher::default());
        let server = MockServer::start();
        let mock = server
            .mock_async(|_when, then| {
                then.status(202)
                    .header("content-type", "application/json")
                    .body(r#"{"status":"ok"}"#);
            })
            .await;
        let target_endpoint =
            Endpoint::from_url(server.url("").to_owned().parse().unwrap()).with_api_key("test-key");
        let send_data = create_send_data(100, &target_endpoint);
        let permit = trace_flusher
            .reserve_bytes(send_data.len(), "trace")
            .unwrap();
        let decode_flusher = trace_flusher.clone();

        trace_flusher.submit(permit, move |permit| {
            decode_flusher.enqueue(send_data, Duration::MAX, None, permit);
        });
        trace_flusher.flush().await;

        mock.assert_async().await;
    }

    #[test]
    // Test scenario: a rejected payload is counted for the self-telemetry, once.
    fn test_rejected_payloads_are_counted_in_the_metrics() {
        const SIZE: usize = 1000;
        let trace_flusher = TraceFlusher::new(PAYLOAD_MEMORY_SHARE * SIZE);
        let _held = trace_flusher.reserve_bytes(SIZE, "trace").unwrap();
        assert!(trace_flusher.reserve_bytes(SIZE, "trace").is_none());
        assert_eq!(trace_flusher.collect_metrics().payloads_rejected, 1);
        assert_eq!(trace_flusher.collect_metrics().payloads_rejected, 0);
    }

    #[cfg_attr(miri, ignore)]
    #[tokio::test]
    // Test scenario: V1 payloads differing only in env are sent as one request to an agent 7.87+,
    // but not agentless, even with that agent's info.
    async fn test_v1_env_merge_is_gated_on_the_agent() {
        let trace_flusher = Arc::new(TraceFlusher {
            interval_ms: AtomicU64::new(20_000),
            ..TraceFlusher::default()
        });
        let server = MockServer::start();
        server
            .mock_async(|when, then| {
                when.path("/info");
                then.status(200)
                    .header("content-type", "application/json")
                    .body(r#"{"version":"7.87.0","endpoints":["/v1.0/traces"]}"#);
            })
            .await;
        let agent_mock = server
            .mock_async(|when, then| {
                when.path("/v1.0/traces");
                then.status(200).body("{}");
            })
            .await;
        let agentless_mock = server
            .mock_async(|when, then| {
                when.path("/api/v0.2/traces");
                then.status(202).body("{}");
            })
            .await;
        let agent = Endpoint::from_url(server.url("/v1.0/traces").parse().unwrap());
        let agentless = Endpoint::from_url(server.url("/api/v0.2/traces").parse().unwrap())
            .with_api_key("test-key");
        let agent_info = Arc::new(AgentInfos::default().query_for(agent.clone()));
        agent_info.get().await;
        assert!(agent_info.v1_chunk_env_version());

        for endpoint in [&agent, &agentless] {
            for env in ["prod", "staging"] {
                let payload = v1::TracerPayload {
                    env: BytesString::from_static(env),
                    chunks: vec![v1::TraceChunk {
                        spans: vec![v1::Span::default()],
                        ..Default::default()
                    }],
                    ..Default::default()
                };
                let send_data = SendData::new(
                    100,
                    TracerPayloadCollection::V1(Box::new(payload)),
                    TracerHeaderTags::default(),
                    endpoint,
                );
                let permit = trace_flusher
                    .reserve_bytes(send_data.len(), "trace")
                    .unwrap();
                trace_flusher.enqueue(send_data, Duration::MAX, Some(agent_info.clone()), permit);
            }
        }
        trace_flusher.flush().await;

        agent_mock.assert_calls_async(1).await;
        agentless_mock.assert_calls_async(2).await;
    }

    #[cfg_attr(miri, ignore)]
    #[tokio::test]
    // Test scenario: the agent answers with an error status. Unlike a successful response, its body
    // is not stored as the agent's remote config.
    async fn test_error_response_is_not_stored_as_remote_config() {
        let trace_flusher = Arc::new(TraceFlusher::default());
        let server = MockServer::start();
        let mock = server
            .mock_async(|_when, then| {
                then.status(404).body("404 page not found");
            })
            .await;
        let target_endpoint = Endpoint::from_url(server.url("").to_owned().parse().unwrap());
        let mut send_data = create_send_data(100, &target_endpoint);
        send_data.set_retry_strategy(RetryStrategy::new(0, 0, RetryBackoffType::Constant, None));

        enqueue(&trace_flusher, send_data, Duration::ZERO);
        trace_flusher.join().await.unwrap();

        mock.assert_async().await;
        assert_eq!(trace_flusher.stats().agent_config_writers, 0);
    }
}
