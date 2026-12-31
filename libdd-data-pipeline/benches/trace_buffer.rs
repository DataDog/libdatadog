// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use std::hint::spin_loop;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{JoinHandle, Thread};
use std::time::{Duration, Instant};

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use libdd_data_pipeline::trace_buffer::{BufferSpan, Export, TraceBuffer, TraceBufferConfig};
use libdd_data_pipeline::trace_exporter::{
    agent_response::AgentResponse, error::TraceExporterError,
};
use libdd_shared_runtime::{ForkSafeRuntime, SharedRuntime};
use libdd_tinybytes::BytesString;
use libdd_trace_utils::span::v04::SpanBytes;
use libdd_trace_utils::span::vec_map::VecMap;

// Number of chunks each sender thread sends per benchmark iteration.
const CHUNKS_PER_SENDER: usize = 900;

struct CompletionGuard<'a> {
    state: &'a PoolState,
    num_senders: usize,
    notify_coordinator: bool,
}

impl Drop for CompletionGuard<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.state.panicked.store(true, Ordering::Release);
        }
        let prev = self.state.done.fetch_add(1, Ordering::Release);
        if self.notify_coordinator && prev + 1 == self.num_senders {
            self.state.coordinator.unpark();
        }
    }
}

/// Returns the CPUs allowed for this process (honoring `taskset` and cgroups) so persistent
/// sender threads can be pinned to distinct CPUs without hardcoding runner topology.
#[cfg(target_os = "linux")]
fn available_worker_cpus() -> Vec<usize> {
    let mut allowed = Vec::new();
    // SAFETY: `cpu_set_t` is a plain C bitmask; `sched_getaffinity(0, ...)` writes the calling
    // thread's mask into `set`.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) == 0 {
            for cpu in 0..usize::try_from(libc::CPU_SETSIZE).unwrap_or(0) {
                if libc::CPU_ISSET(cpu, &set) {
                    allowed.push(cpu);
                }
            }
        }
    }
    allowed
}

#[cfg(not(target_os = "linux"))]
fn available_worker_cpus() -> Vec<usize> {
    Vec::new()
}

#[cfg(target_os = "linux")]
fn pin_current_thread(cpu: usize) {
    // SAFETY: `cpu_set_t` is initialized via `CPU_ZERO`/`CPU_SET` before `sched_setaffinity`.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        libc::CPU_SET(cpu, &mut set);
        // Best-effort pinning; ignore errors on restricted containers or kernels.
        let _ = libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
    }
}

#[cfg(not(target_os = "linux"))]
fn pin_current_thread(_cpu: usize) {}

/// Spin until `delay` passes. Using `thread::sleep()` here adds ~50 us of Linux timer slack,
/// which is much larger than a 1 us or 10 us delay.
fn busy_wait(delay: Duration) {
    let deadline = Instant::now() + delay;
    while Instant::now() < deadline {
        spin_loop();
    }
}

struct PoolState {
    prepare_round: AtomicUsize,
    start_round: AtomicUsize,
    ready: AtomicUsize,
    done: AtomicUsize,
    panicked: AtomicBool,
    shutdown: AtomicBool,
    coordinator: Thread,
    inputs: Vec<Mutex<Option<Vec<Vec<SpanBytes>>>>>,
    send_elapsed_ns: Vec<AtomicU64>,
}

/// Persistent worker pool reused across all iterations of a `trace_buffer` scenario so
/// thread creation and cross-socket OS thread placement do not pollute measurements.
struct SenderPool {
    state: Arc<PoolState>,
    handles: Vec<JoinHandle<()>>,
    round: usize,
    delay: Option<Duration>,
}

impl SenderPool {
    fn new(
        num_senders: usize,
        sender: Arc<TraceBuffer<Vec<SpanBytes>>>,
        delay: Option<Duration>,
    ) -> Self {
        let cpus = available_worker_cpus();
        let state = Arc::new(PoolState {
            prepare_round: AtomicUsize::new(0),
            start_round: AtomicUsize::new(0),
            ready: AtomicUsize::new(0),
            done: AtomicUsize::new(0),
            panicked: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            coordinator: std::thread::current(),
            inputs: (0..num_senders).map(|_| Mutex::new(None)).collect(),
            send_elapsed_ns: (0..num_senders).map(|_| AtomicU64::new(0)).collect(),
        });

        let mut handles = Vec::with_capacity(num_senders);
        for worker_idx in 0..num_senders {
            let state = Arc::clone(&state);
            let sender = Arc::clone(&sender);
            // Offset by 1 so the coordinator/runtime can stay on `cpus[0]` when > 1 core exists.
            let target_cpu = (!cpus.is_empty()).then(|| cpus[(worker_idx + 1) % cpus.len()]);

            handles.push(std::thread::spawn(move || {
                if let Some(cpu) = target_cpu {
                    pin_current_thread(cpu);
                }

                let mut my_round = 0usize;
                loop {
                    while state.prepare_round.load(Ordering::Acquire) == my_round {
                        if state.shutdown.load(Ordering::Acquire) {
                            return;
                        }
                        std::thread::park();
                    }
                    if state.shutdown.load(Ordering::Acquire) {
                        return;
                    }
                    my_round += 1;

                    let sender_spans = state.inputs[worker_idx]
                        .lock()
                        .expect("worker input slot poisoned")
                        .take()
                        .expect("worker input missing");

                    let _completion = CompletionGuard {
                        state: &state,
                        num_senders,
                        notify_coordinator: delay.is_some(),
                    };
                    state.ready.fetch_add(1, Ordering::Release);
                    while state.start_round.load(Ordering::Acquire) != my_round {
                        spin_loop();
                    }

                    if let Some(delay) = delay {
                        // Time only the `send_chunk()` call, not the `busy_wait()` pause between
                        // chunks. Using wall-clock `Instant::now()` keeps mutex contention in the
                        // measurement (adds ~15-20 us across 900 calls on Linux).
                        let mut send_elapsed = Duration::ZERO;
                        let total = sender_spans.len();
                        for (idx, spans) in sender_spans.into_iter().enumerate() {
                            let t0 = Instant::now();
                            sender
                                .send_chunk(spans)
                                .expect("iteration fits in the configured buffer");
                            send_elapsed += t0.elapsed();
                            if idx + 1 < total {
                                busy_wait(delay);
                            }
                        }
                        let elapsed_ns = u64::try_from(send_elapsed.as_nanos()).unwrap_or(u64::MAX);
                        state.send_elapsed_ns[worker_idx].store(elapsed_ns, Ordering::Relaxed);
                    } else {
                        for spans in sender_spans {
                            sender
                                .send_chunk(spans)
                                .expect("iteration fits in the configured buffer");
                        }
                    }
                }
            }));
        }

        Self {
            state,
            handles,
            round: 0,
            delay,
        }
    }

    fn run_round(&mut self, input: Vec<Vec<Vec<SpanBytes>>>) -> Duration {
        assert!(
            !self.state.panicked.load(Ordering::Acquire),
            "trace_buffer worker thread panicked in a prior round"
        );
        let num_senders = self.handles.len();
        debug_assert_eq!(input.len(), num_senders);

        for (slot, sender_spans) in self.state.inputs.iter().zip(input) {
            *slot.lock().expect("worker input slot poisoned") = Some(sender_spans);
        }

        self.round += 1;
        self.state.ready.store(0, Ordering::Relaxed);
        self.state.done.store(0, Ordering::Relaxed);
        self.state
            .prepare_round
            .store(self.round, Ordering::Release);
        for handle in &self.handles {
            handle.thread().unpark();
        }

        while self.state.ready.load(Ordering::Acquire) != num_senders {
            assert!(
                !self.state.panicked.load(Ordering::Acquire),
                "trace_buffer worker thread panicked before start"
            );
            spin_loop();
        }

        let start_time = Instant::now();
        self.state.start_round.store(self.round, Ordering::Release);
        if self.delay.is_some() {
            // Wait for the worker threads to finish instead of spinning here, so this thread does
            // not burn a CPU core during 1-10 ms rounds.
            while self.state.done.load(Ordering::Acquire) != num_senders {
                std::thread::park();
            }
        } else {
            while self.state.done.load(Ordering::Acquire) != num_senders {
                spin_loop();
            }
        }
        let wall_elapsed = start_time.elapsed();
        assert!(
            !self.state.panicked.load(Ordering::Acquire),
            "trace_buffer worker thread panicked during round"
        );

        if self.delay.is_some() {
            // Return the slowest sender's total `send_chunk()` time. This matches `no_delay`
            // (wall time until all senders finish) without counting the wait between sends.
            let max_ns = self
                .state
                .send_elapsed_ns
                .iter()
                .map(|ns| ns.load(Ordering::Relaxed))
                .max()
                .unwrap_or(0);
            Duration::from_nanos(max_ns)
        } else {
            wall_elapsed
        }
    }
}

impl Drop for SenderPool {
    fn drop(&mut self) {
        self.state.shutdown.store(true, Ordering::Release);
        for handle in &self.handles {
            handle.thread().unpark();
        }
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

fn bs(s: &'static str) -> BytesString {
    BytesString::from_static(s)
}

fn make_span() -> SpanBytes {
    SpanBytes {
        service: bs("my-web-service"),
        name: bs("http.request"),
        resource: bs("GET /api/v1/users"),
        r#type: bs("web"),
        trace_id: 1_234_567_890_123_456_789_u128,
        span_id: 987_654_321_u64,
        parent_id: 0,
        start: 1_700_000_000_000_000_000_i64,
        duration: 5_000_000_i64,
        error: 0,
        meta: vec![
            (bs("env"), bs("prod")),
            (bs("version"), bs("1.0.0")),
            (bs("http.method"), bs("GET")),
            (bs("http.url"), bs("/api/v1/users")),
            (bs("peer.service"), bs("users-service")),
        ]
        .into(),
        metrics: vec![
            (bs("_sampling_priority_v1"), 1.0_f64),
            (bs("_dd.agent_psr"), 1.0_f64),
        ]
        .into(),
        meta_struct: VecMap::new(),
        span_links: vec![],
        span_events: vec![],
    }
}

// Export happens after the custom timer, so extra work here only slows benchmark cleanup.
#[derive(Debug)]
struct NoopExport;

impl Export<Vec<SpanBytes>> for NoopExport {
    fn export_trace_chunks(
        &mut self,
        _trace_chunks: Vec<Vec<SpanBytes>>,
        _force_flush: bool,
    ) -> Pin<
        Box<
            dyn std::future::Future<Output = Result<AgentResponse, TraceExporterError>> + Send + '_,
        >,
    > {
        Box::pin(async { Ok(AgentResponse::Unchanged) })
    }
}

fn setup_buffer(
    max_buffered_bytes: usize,
) -> (Arc<ForkSafeRuntime>, Arc<TraceBuffer<Vec<SpanBytes>>>) {
    let rt = Arc::new(ForkSafeRuntime::new().expect("ForkSafeRuntime::new"));
    let cfg = TraceBufferConfig::new()
        .max_buffered_bytes(max_buffered_bytes)
        .flush_threshold_bytes(max_buffered_bytes)
        .max_flush_interval(Duration::from_secs(2));
    let (buf, worker) = TraceBuffer::new(cfg, Box::new(|_| {}), Box::new(NoopExport));
    let _ = rt.spawn_worker(worker, true).expect("spawn_worker");
    (rt, Arc::new(buf))
}

fn bench_trace_buffer(c: &mut Criterion) {
    // Keep the historical group name for pairwise CI comparisons; the custom timer isolates sender
    // enqueue work.
    let mut group = c.benchmark_group("trace_buffer");

    // Criterion plans iteration counts from measured time (`send_chunk()` only, ~0.3-5 ms), not
    // total wall time (which also includes the ~1-9 ms wait on delay variants and the post-round
    // buffer flush). With Criterion's default 5 s measurement time, that multiplies unmeasured wall
    // time to 10-100+ s per benchmark, so we override to 50 samples and 1 s below.
    group.sample_size(50);
    group.measurement_time(Duration::from_secs(1));

    // (label, inter-send delay)
    let workloads: &[(&str, Option<Duration>)] = &[
        ("no_delay", None),
        ("1us_delay", Some(Duration::from_micros(1))),
        ("10us_delay", Some(Duration::from_micros(10))),
    ];

    for &(delay_label, delay) in workloads {
        for num_senders in [1_usize, 2, 4, 8] {
            let span = make_span();
            let max_buffered_bytes = span.byte_size() * num_senders * CHUNKS_PER_SENDER;
            let (rt, sender) = setup_buffer(max_buffered_bytes);
            let mut pool = SenderPool::new(num_senders, Arc::clone(&sender), delay);

            group.throughput(Throughput::Elements(
                (num_senders * CHUNKS_PER_SENDER) as u64,
            ));

            group.bench_function(
                BenchmarkId::new(format!("{}_senders", num_senders), delay_label),
                |b| {
                    b.iter_custom(|iterations| {
                        let mut elapsed = Duration::ZERO;

                        for _ in 0..iterations {
                            let input =
                                vec![vec![vec![span.clone()]; CHUNKS_PER_SENDER]; num_senders];
                            elapsed += pool.run_round(input);

                            sender
                                .flush_and_wait(Some(Duration::from_secs(1)))
                                .expect("flush after benchmark iteration");
                        }

                        elapsed
                    });
                },
            );

            drop(pool);
            rt.shutdown(None).expect("runtime shutdown");
        }
    }

    group.finish();
}

criterion_group!(benches, bench_trace_buffer);
criterion_main!(benches);
