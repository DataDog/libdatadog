// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use super::TraceSendData;
use crate::agent_remote_config::AgentRemoteConfigWriter;
use crate::service::agent_info::AgentInfoGuard;
use futures::future::join_all;
use libdd_capabilities_impl::{HttpClientCapability, NativeCapabilities};
use libdd_ipc::platform::NamedShmHandle;
use libdd_trace_utils::trace_utils;
use libdd_trace_utils::trace_utils::SendData;
use libdd_trace_utils::trace_utils::SendDataResult;
use libdd_types::Endpoint;
use libdd_types::MutexExt;
use serde::{Deserialize, Serialize};
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::ops::DerefMut;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::select;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::{JoinError, JoinHandle};
use tracing::{debug, error, info, warn};

const DEFAULT_MIN_FORCE_FLUSH_SIZE_BYTES: u32 = 1_000_000;

/// `TraceFlusherStats` holds stats of the trace flusher like the count of allocated shared memory
/// for agent config, agent config writers, last used entries in agent configs, and the size of send
/// data.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct TraceFlusherStats {
    pub(crate) agent_config_allocated_shm: u32,
    pub(crate) agent_config_writers: u32,
    pub(crate) agent_configs_last_used_entries: u32,
    pub(crate) send_data_size: u32,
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
}
impl Default for TraceFlusher {
    fn default() -> Self {
        Self {
            inner: Mutex::new(TraceFlusherData::default()),
            deadline_changed: Notify::new(),
            interval_ms: AtomicU64::new(u64::MAX),
            min_force_flush_size_bytes: AtomicU32::new(DEFAULT_MIN_FORCE_FLUSH_SIZE_BYTES),
            min_force_drop_size_bytes: AtomicU32::new(trace_utils::MAX_PAYLOAD_SIZE as u32),
            remote_config: Mutex::new(Default::default()),
            metrics: Mutex::new(Default::default()),
            capabilities: NativeCapabilities::new_client(),
        }
    }
}
impl TraceFlusher {
    /// Enqueue a `SendData` to the traces and triggers a flush if the size exceeds the minimum
    /// force flush size.
    ///
    /// # Arguments
    ///
    /// * `data` - A `SendData` instance that needs to be added to the traces.
    /// * `flush_interval` - The enqueuing session's flush interval: `data` is sent at the latest
    ///   this long from now. The flusher is shared by all sessions, so each keeps its own interval.
    /// * `v1_agent_info` - For a V1 send, the agent info in which a 404 turns V1 off.
    pub(crate) fn enqueue(
        self: &Arc<Self>,
        data: SendData,
        flush_interval: Duration,
        v1_agent_info: Option<Arc<AgentInfoGuard>>,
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
    ) -> (Vec<SendData>, HashMap<Endpoint, Arc<AgentInfoGuard>>) {
        let (trace_buffer, v1_agent_infos) = {
            let mut data = self.inner.lock_or_panic();
            data.deadline = None;
            let traces = std::mem::replace(
                &mut data.traces,
                TraceSendData {
                    send_data: vec![],
                    send_data_size: 0,
                    force_flush: Some(force_flush_tx),
                },
            );
            (traces.send_data, std::mem::take(&mut data.v1_agent_infos))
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

                let (send_data, v1_agent_infos) = self.replace_trace_send_data(new_force_flush_tx);
                join_all(send_data.into_iter().map(|d| {
                    let v1_agent_info = v1_agent_infos.get(d.get_target()).cloned();
                    self.send_and_handle_trace(d, v1_agent_info)
                }))
                .await;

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

    /// Flushes immediately without delay.
    pub async fn flush(&self) {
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

        trace_flusher.enqueue(send_data_1, Duration::MAX, None);
        trace_flusher.enqueue(send_data_2, Duration::MAX, None);

        assert!(poll_for_mock_hit(&mut mock, 10, 150, 0, false).await);

        // enqueue a trace that exceeds the min force flush size
        trace_flusher.enqueue(send_data_3, Duration::MAX, None);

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

        trace_flusher.enqueue(send_data_1, Duration::MAX, None);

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

        trace_flusher.enqueue(
            create_send_data(100, &target_endpoint),
            Duration::from_secs(3000),
            None,
        );
        assert!(poll_for_mock_hit(&mut mock, 5, 50, 0, false).await);

        trace_flusher.enqueue(
            create_send_data(100, &target_endpoint),
            Duration::from_millis(100),
            None,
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

        trace_flusher.enqueue(send_data_1, Duration::MAX, None);

        assert!(poll_for_mock_hit(&mut mock, 5, 250, 0, true).await);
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
                trace_flusher.enqueue(send_data, Duration::MAX, Some(agent_info.clone()));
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

        trace_flusher.enqueue(send_data, Duration::ZERO, None);
        trace_flusher.join().await.unwrap();

        mock.assert_async().await;
        assert_eq!(trace_flusher.stats().agent_config_writers, 0);
    }
}
