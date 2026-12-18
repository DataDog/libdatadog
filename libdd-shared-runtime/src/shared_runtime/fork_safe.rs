// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::worker::Worker;
use futures::stream::{FuturesUnordered, StreamExt};
use libdd_types::MutexExt;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::runtime::{Builder, Runtime};
use tracing::{debug, error};

use super::{
    BlockingRuntime, BoxedWorker, SharedRuntime, SharedRuntimeError, WorkerEntry, WorkerHandle,
    pausable_worker::{PausableWorker, tokio_spawn_fn},
};

fn build_runtime(worker_threads: usize) -> Result<Runtime, io::Error> {
    Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .enable_all()
        .build()
}

/// Owns a tokio runtime and manages `PausableWorker`s on it.
///
/// Supports the full fork protocol ([`before_fork`](Self::before_fork) /
/// [`after_fork_parent`](Self::after_fork_parent) /
/// [`after_fork_child`](Self::after_fork_child)) and synchronous [`shutdown`](Self::shutdown).
#[derive(Debug)]
pub struct ForkSafeRuntime {
    worker_threads: usize,
    // Lock order: `runtime` must be acquired before `workers`.
    runtime: Arc<Mutex<Option<Arc<Runtime>>>>,
    workers: Arc<Mutex<Vec<WorkerEntry>>>,
    next_worker_id: AtomicU64,
}

impl ForkSafeRuntime {
    /// Creates a `ForkSafeRuntime` with the given number of tokio worker threads.
    pub fn with_worker_threads(worker_threads: usize) -> Result<Self, SharedRuntimeError> {
        let runtime = Arc::new(build_runtime(worker_threads)?);
        Ok(Self {
            worker_threads,
            runtime: Arc::new(Mutex::new(Some(runtime))),
            workers: Arc::new(Mutex::new(Vec::new())),
            next_worker_id: AtomicU64::new(1),
        })
    }

    /// Pauses all workers before `fork()`. Worker pause errors are logged, not propagated.
    pub fn before_fork(&self) {
        debug!("before_fork: pausing all workers");
        let mut runtime_lock = self.runtime.lock_or_panic();
        let Some(runtime) = runtime_lock.take() else {
            return;
        };
        let mut workers_lock = self.workers.lock_or_panic();
        runtime.block_on(async {
            let futures: FuturesUnordered<_> = workers_lock
                .iter_mut()
                .map(|worker_entry| async {
                    if let Err(e) = worker_entry.worker.pause().await {
                        error!("Worker failed to pause before fork: {:?}", e);
                    }
                })
                .collect();

            futures.collect::<()>().await;
        });
    }

    /// Pauses all workers before the process closes inherited file descriptors, including the
    /// runtime's own, and keeps running (as daemonizing code does). Follow with
    /// [`after_descriptors_closed`](Self::after_descriptors_closed).
    ///
    /// Unlike [`before_fork`](Self::before_fork), this waits for `block_on` calls in flight on
    /// other threads to finish, so that the runtime is shut down while its descriptors are
    /// still valid. It also never releases the runtime's drivers: worker state preserved for
    /// the restart (timers, for one) can keep them alive, and releasing them once the
    /// descriptors have been closed would close descriptor numbers that the process may have
    /// reused since.
    pub fn before_descriptors_closed(&self) {
        debug!("before_descriptors_closed: pausing all workers");
        let mut runtime_lock = self.runtime.lock_or_panic();
        let Some(mut runtime) = runtime_lock.take() else {
            return;
        };
        std::mem::forget(runtime.handle().clone());
        {
            let mut workers_lock = self.workers.lock_or_panic();
            runtime.block_on(async {
                let futures: FuturesUnordered<_> = workers_lock
                    .iter_mut()
                    .map(|worker_entry| async {
                        if let Err(e) = worker_entry.worker.pause().await {
                            error!("Worker failed to pause before closing descriptors: {:?}", e);
                        }
                    })
                    .collect();

                futures.collect::<()>().await;
            });
        }
        drop(runtime_lock);
        // In-flight block_on calls hold their own reference; the runtime shuts down when the
        // last one is released.
        loop {
            match Arc::try_unwrap(runtime) {
                Ok(runtime) => {
                    drop(runtime);
                    return;
                }
                Err(shared) => {
                    runtime = shared;
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
        }
    }

    /// Restarts the runtime and workers after the descriptors have been closed; worker state
    /// is preserved.
    pub fn after_descriptors_closed(&self) -> Result<(), SharedRuntimeError> {
        debug!("after_descriptors_closed: restarting runtime and workers");
        self.after_fork_parent()
    }

    fn restart_runtime(&self) -> Result<(), SharedRuntimeError> {
        let mut runtime_lock = self.runtime.lock_or_panic();
        if runtime_lock.is_none() {
            *runtime_lock = Some(Arc::new(build_runtime(self.worker_threads)?));
        }
        Ok(())
    }

    /// Restarts the runtime and workers in the parent after forking; worker state is preserved.
    pub fn after_fork_parent(&self) -> Result<(), SharedRuntimeError> {
        debug!("after_fork_parent: restarting runtime and workers");
        self.restart_runtime()?;

        let runtime_lock = self.runtime.lock_or_panic();
        let handle = runtime_lock
            .as_ref()
            .ok_or(SharedRuntimeError::RuntimeUnavailable)?
            .handle()
            .clone();
        drop(runtime_lock);

        let mut workers_lock = self.workers.lock_or_panic();

        for worker_entry in workers_lock.iter_mut() {
            if let Err(e) = worker_entry.worker.start(tokio_spawn_fn(&handle)) {
                error!(
                    worker_id = worker_entry.id,
                    "Worker failed to restart after fork in parent: {:?}", e
                )
            }
        }

        Ok(())
    }

    /// Reinitializes the runtime in the child after forking.
    /// Workers with `restart_on_fork = true` are reset and restarted; others are dropped
    /// without shutdown.
    pub fn after_fork_child(&self) -> Result<(), SharedRuntimeError> {
        debug!("after_fork_child: reinitializing runtime and workers");
        self.restart_runtime()?;

        let runtime_lock = self.runtime.lock_or_panic();
        let handle = runtime_lock
            .as_ref()
            .ok_or(SharedRuntimeError::RuntimeUnavailable)?
            .handle()
            .clone();
        drop(runtime_lock);

        let mut workers_lock = self.workers.lock_or_panic();

        workers_lock.retain(|entry| entry.restart_on_fork);

        for worker_entry in workers_lock.iter_mut() {
            worker_entry.worker.reset();
            if let Err(e) = worker_entry.worker.start(tokio_spawn_fn(&handle)) {
                error!(
                    worker_id = worker_entry.id,
                    "Worker failed to restart after fork in parent: {:?}", e
                )
            }
        }

        Ok(())
    }

    /// Shuts down all workers synchronously. Returns `ShutdownTimedOut` if `timeout` is
    /// exceeded.
    pub fn shutdown(&self, timeout: Option<std::time::Duration>) -> Result<(), SharedRuntimeError> {
        debug!(?timeout, "Shutting down ForkSafeRuntime");
        match self.runtime.lock_or_panic().take() {
            Some(runtime) => {
                if let Some(timeout) = timeout {
                    match runtime.block_on(async {
                        tokio::time::timeout(timeout, <Self as SharedRuntime>::shutdown_async(self))
                            .await
                    }) {
                        Ok(()) => Ok(()),
                        Err(_) => Err(SharedRuntimeError::ShutdownTimedOut(timeout)),
                    }
                } else {
                    runtime.block_on(<Self as SharedRuntime>::shutdown_async(self));
                    Ok(())
                }
            }
            None => Ok(()),
        }
    }

    fn push_worker(
        &self,
        workers_guard: &mut std::sync::MutexGuard<Vec<WorkerEntry>>,
        pausable_worker: PausableWorker<BoxedWorker>,
        restart_on_fork: bool,
    ) -> WorkerHandle {
        let worker_id = self.next_worker_id.fetch_add(1, Ordering::Relaxed);
        workers_guard.push(WorkerEntry {
            id: worker_id,
            restart_on_fork,
            worker: pausable_worker,
        });
        WorkerHandle {
            worker_id,
            workers: self.workers.clone(),
        }
    }
}

impl SharedRuntime for ForkSafeRuntime {
    fn new() -> Result<Self, SharedRuntimeError> {
        Self::with_worker_threads(1)
    }

    fn spawn_worker<T: Worker + 'static>(
        &self,
        worker: T,
        restart_on_fork: bool,
    ) -> Result<WorkerHandle, SharedRuntimeError> {
        let boxed_worker: BoxedWorker = Box::new(worker);
        debug!(?boxed_worker, "Spawning worker on ForkSafeRuntime");
        let mut pausable_worker = PausableWorker::new(boxed_worker);

        // Hold both locks together (runtime → workers, per struct lock order) so
        // before_fork cannot interleave between start and push. If runtime is already
        // None (fork window), skip start; after_fork_* will pick it up.
        let runtime_guard = self.runtime.lock_or_panic();
        let mut workers_guard = self.workers.lock_or_panic();

        if let Some(rt) = runtime_guard.as_ref() {
            pausable_worker.start(tokio_spawn_fn(rt.handle()))?;
        }

        Ok(self.push_worker(&mut workers_guard, pausable_worker, restart_on_fork))
    }

    async fn shutdown_async(&self) {
        debug!("Shutting down all workers asynchronously");
        let workers = {
            let mut workers_lock = self.workers.lock_or_panic();
            std::mem::take(&mut *workers_lock)
        };

        let futures: FuturesUnordered<_> = workers
            .into_iter()
            .map(|mut worker_entry| async move {
                if let Err(e) = worker_entry.worker.pause().await {
                    error!("Worker failed to shutdown: {:?}", e);
                    return;
                }
                worker_entry.worker.shutdown().await;
            })
            .collect();

        futures.collect::<()>().await;
    }
}

impl BlockingRuntime for ForkSafeRuntime {
    /// Falls back to a temporary current-thread runtime in the fork window.
    fn block_on<F: std::future::Future>(&self, f: F) -> Result<F::Output, io::Error> {
        let runtime = match self.runtime.lock_or_panic().as_ref() {
            None => Arc::new(Builder::new_current_thread().enable_all().build()?),
            Some(runtime) => runtime.clone(),
        };
        Ok(runtime.block_on(f))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::time::Duration;
    use tokio::time::sleep;

    #[derive(Debug)]
    struct TestWorker {
        state: i32,
        sender: Sender<i32>,
    }

    /// Value sent by [`TestWorker::flush`].
    const FLUSH_MARKER: i32 = -2;

    /// Waits until the worker reports a flush.
    fn wait_flush_marker(receiver: &Receiver<i32>) {
        loop {
            let v = receiver
                .recv_timeout(Duration::from_secs(2))
                .expect("worker did not flush");
            if v == FLUSH_MARKER {
                return;
            }
        }
    }

    fn make_test_worker() -> (TestWorker, Receiver<i32>) {
        let (sender, receiver) = channel::<i32>();
        (TestWorker { state: 0, sender }, receiver)
    }

    #[async_trait]
    impl Worker for TestWorker {
        async fn run(&mut self) {
            let _ = self.sender.send(self.state);
            self.state += 1;
        }

        async fn trigger(&mut self) {
            sleep(Duration::from_millis(100)).await;
        }

        fn reset(&mut self) {
            self.state = 0;
        }

        async fn flush(&mut self) {
            let _ = self.sender.send(FLUSH_MARKER);
        }

        async fn shutdown(&mut self) {
            self.state = -1;
            let _ = self.sender.send(self.state);
        }
    }

    /// Worker whose `run` never finishes on its own, like a fetch of an agent that accepts
    /// connections but never answers.
    #[derive(Debug)]
    struct HungWorker;

    #[async_trait]
    impl Worker for HungWorker {
        async fn run(&mut self) {
            sleep(Duration::from_secs(60)).await;
        }

        async fn trigger(&mut self) {}

        fn cancellable_run(&self) -> bool {
            true
        }
    }

    // A fork does not wait for a cancellable `run` to finish.
    #[test]
    fn test_before_fork_cancels_cancellable_run() {
        let shared_runtime = ForkSafeRuntime::new().unwrap();
        let _ = shared_runtime.spawn_worker(HungWorker, true).unwrap();
        // Let `run` start.
        std::thread::sleep(Duration::from_millis(50));

        let start = std::time::Instant::now();
        shared_runtime.before_fork();
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(shared_runtime.after_fork_parent().is_ok());
    }

    #[cfg_attr(miri, ignore = "constructs the runtime only; no unsafe in path")]
    #[test]
    fn test_fork_safe_runtime_creation() {
        let shared_runtime = ForkSafeRuntime::new();
        assert!(shared_runtime.is_ok());
    }

    #[test]
    fn test_spawn_worker() {
        let shared_runtime = ForkSafeRuntime::new().unwrap();
        let (worker, receiver) = make_test_worker();

        let result = shared_runtime.spawn_worker(worker, true);
        assert!(result.is_ok());
        assert_eq!(shared_runtime.workers.lock_or_panic().len(), 1);

        assert_eq!(
            receiver
                .recv_timeout(Duration::from_secs(1))
                .expect("worker did not run"),
            0
        );
    }

    #[test]
    fn test_worker_handle_stop() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let shared_runtime = ForkSafeRuntime::new().unwrap();
        let (worker, receiver) = make_test_worker();

        let handle = shared_runtime.spawn_worker(worker, true).unwrap();
        assert_eq!(shared_runtime.workers.lock_or_panic().len(), 1);

        receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("worker did not run");

        rt.block_on(async {
            assert!(handle.stop().await.is_ok());
        });

        assert_eq!(shared_runtime.workers.lock_or_panic().len(), 0);

        let mut last = receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("shutdown did not send a value");
        while let Ok(v) = receiver.try_recv() {
            last = v;
        }
        assert_eq!(last, -1);
    }

    #[test]
    fn test_before_and_after_fork_parent() {
        let shared_runtime = ForkSafeRuntime::new().unwrap();
        let (worker, receiver) = make_test_worker();

        let _ = shared_runtime.spawn_worker(worker, true).unwrap();

        let mut state_before_fork = 0;
        while state_before_fork == 0 {
            state_before_fork = receiver
                .recv_timeout(Duration::from_secs(1))
                .expect("worker did not advance state before fork");
        }

        shared_runtime.before_fork();
        while receiver.try_recv().is_ok() {}

        assert!(shared_runtime.after_fork_parent().is_ok());

        let after_fork_value = receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("worker did not resume after fork");
        assert!(
            after_fork_value > state_before_fork,
            "after_fork_parent should preserve state: got {after_fork_value}, expected > {state_before_fork}"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "leaks the runtime's drivers by design")]
    fn test_before_and_after_descriptors_closed_preserve_state() {
        let shared_runtime = ForkSafeRuntime::new().unwrap();
        let (worker, receiver) = make_test_worker();

        let _ = shared_runtime.spawn_worker(worker, true).unwrap();

        let mut state_before = 0;
        while state_before == 0 {
            state_before = receiver
                .recv_timeout(Duration::from_secs(1))
                .expect("worker did not advance state");
        }

        shared_runtime.before_descriptors_closed();
        while receiver.try_recv().is_ok() {}
        assert!(
            receiver.recv_timeout(Duration::from_millis(300)).is_err(),
            "worker should not run while paused"
        );

        assert!(shared_runtime.after_descriptors_closed().is_ok());

        let after = receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("worker did not resume");
        assert!(
            after > state_before,
            "worker state should be preserved: got {after}, expected > {state_before}"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "leaks the runtime's drivers by design")]
    fn test_before_descriptors_closed_waits_for_block_on() {
        use std::sync::atomic::AtomicBool;

        let shared_runtime = Arc::new(ForkSafeRuntime::new().unwrap());
        let (started_tx, started_rx) = channel::<()>();
        let finished = Arc::new(AtomicBool::new(false));

        let in_flight = {
            let shared_runtime = shared_runtime.clone();
            let finished = finished.clone();
            std::thread::spawn(move || {
                shared_runtime
                    .block_on(async {
                        let _ = started_tx.send(());
                        sleep(Duration::from_millis(300)).await;
                        finished.store(true, Ordering::Release);
                    })
                    .unwrap();
            })
        };

        started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("block_on did not start");
        shared_runtime.before_descriptors_closed();
        assert!(
            finished.load(Ordering::Acquire),
            "the runtime was shut down while a block_on call was still using it"
        );

        in_flight.join().unwrap();
        assert!(shared_runtime.after_descriptors_closed().is_ok());
        assert_eq!(shared_runtime.block_on(async { 42 }).unwrap(), 42);
    }

    #[test]
    fn test_after_fork_child() {
        let shared_runtime = ForkSafeRuntime::new().unwrap();
        let (worker, receiver) = make_test_worker();

        let _ = shared_runtime.spawn_worker(worker, true).unwrap();

        let mut state_before_fork = 0;
        while state_before_fork == 0 {
            state_before_fork = receiver
                .recv_timeout(Duration::from_secs(1))
                .expect("worker did not advance state before fork");
        }

        shared_runtime.before_fork();
        while receiver.try_recv().is_ok() {}

        assert!(shared_runtime.after_fork_child().is_ok());

        let after_fork_value = receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("worker did not resume after fork child");
        assert_eq!(
            after_fork_value, 0,
            "after_fork_child should reset state to 0, got {after_fork_value}"
        );
    }

    #[test]
    fn test_shutdown() {
        let shared_runtime = ForkSafeRuntime::new().unwrap();
        let (worker, receiver) = make_test_worker();

        let _ = shared_runtime.spawn_worker(worker, true).unwrap();

        receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("worker did not run");

        shared_runtime.shutdown(None).unwrap();

        let mut last = receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("shutdown did not send a value");
        while let Ok(v) = receiver.try_recv() {
            last = v;
        }
        assert_eq!(last, -1);
    }

    #[test]
    fn test_after_fork_child_drops_worker_not_restart_on_fork() {
        let shared_runtime = ForkSafeRuntime::new().unwrap();
        let (worker, receiver) = make_test_worker();

        let _ = shared_runtime.spawn_worker(worker, false).unwrap();

        receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("worker did not run");

        shared_runtime.before_fork();
        while receiver.try_recv().is_ok() {}

        assert!(shared_runtime.after_fork_child().is_ok());

        assert_eq!(shared_runtime.workers.lock_or_panic().len(), 0);

        assert!(
            receiver.recv_timeout(Duration::from_millis(200)).is_err(),
            "worker should not run or shut down after fork in child when restart_on_fork is false"
        );
    }

    #[test]
    fn test_set_fork_restart_drops_worker_without_shutdown() {
        let shared_runtime = ForkSafeRuntime::new().unwrap();
        let (worker, receiver) = make_test_worker();

        let handle = shared_runtime.spawn_worker(worker, true).unwrap();

        receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("worker did not run");

        shared_runtime.before_fork();
        while receiver.try_recv().is_ok() {}

        handle.set_fork_restart(false).unwrap();
        assert!(shared_runtime.after_fork_child().is_ok());

        assert_eq!(shared_runtime.workers.lock_or_panic().len(), 0);
        assert!(
            receiver.recv_timeout(Duration::from_millis(200)).is_err(),
            "worker should be dropped without running or shutting down in the fork child"
        );
    }

    /// A single `PausableWorker` in `InvalidState` must
    /// not abort the whole restart loop in `after_fork_parent`
    #[test]
    fn after_fork_parent_skips_invalid_state_workers() {
        let runtime = ForkSafeRuntime::new().unwrap();

        let (good, good_rx) = make_test_worker();
        let _ = runtime.spawn_worker(good, true).unwrap();

        // Second worker — we'll corrupt its entry into InvalidState below,
        // simulating a previously-aborted task.
        let (bad, _bad_rx) = make_test_worker();
        let _ = runtime.spawn_worker(bad, true).unwrap();

        good_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("good worker did not run before fork");

        {
            let mut workers = runtime.workers.lock_or_panic();
            workers[1].worker = PausableWorker::InvalidState;
        }

        runtime.before_fork();

        // Drain good worker queue
        while good_rx.try_recv().is_ok() {}

        let result = runtime.after_fork_parent();

        assert!(
            result.is_ok(),
            "after_fork_parent should not bail on a single InvalidState worker"
        );
        assert!(
            good_rx.recv_timeout(Duration::from_secs(1)).is_ok(),
            "good worker should resume after fork even if a peer is InvalidState"
        );
    }

    // `WorkerHandle::flush` runs the worker flush and its token resolves.
    #[test]
    fn test_worker_handle_flush() {
        let shared_runtime = ForkSafeRuntime::new().unwrap();
        let (worker, receiver) = make_test_worker();
        let handle = shared_runtime.spawn_worker(worker, true).unwrap();
        let token = handle.flush().unwrap();
        shared_runtime
            .block_on_with_timeout(token.wait(), Duration::from_secs(2))
            .unwrap()
            .unwrap();
        wait_flush_marker(&receiver);
    }

    // A flush requested between `before_fork` and `after_fork_parent` runs only after the restart.
    #[test]
    fn test_flush_during_fork_window() {
        let shared_runtime = ForkSafeRuntime::new().unwrap();
        let (worker, receiver) = make_test_worker();
        let handle = shared_runtime.spawn_worker(worker, true).unwrap();
        receiver.recv_timeout(Duration::from_secs(1)).unwrap();

        shared_runtime.before_fork();
        let token = handle.flush().unwrap();
        while let Ok(v) = receiver.try_recv() {
            assert_ne!(v, FLUSH_MARKER, "flush must not run while paused");
        }
        shared_runtime.after_fork_parent().unwrap();

        shared_runtime
            .block_on_with_timeout(token.wait(), Duration::from_secs(2))
            .unwrap()
            .unwrap();
        wait_flush_marker(&receiver);
    }

    // Repeated fork cycles leave the worker running.
    #[test]
    fn test_repeated_fork_cycles_keep_running() {
        let shared_runtime = ForkSafeRuntime::new().unwrap();
        let (worker, receiver) = make_test_worker();
        let _handle = shared_runtime.spawn_worker(worker, true).unwrap();
        receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        for _ in 0..5 {
            shared_runtime.before_fork();
            shared_runtime.after_fork_parent().unwrap();
        }
        while receiver.try_recv().is_ok() {}
        let a = receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        let b = receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(b, a + 1);
    }

    // Flushing a stopped worker returns `AlreadyStopped`.
    #[test]
    fn test_flush_after_stop() {
        let shared_runtime = ForkSafeRuntime::new().unwrap();
        let (worker, _receiver) = make_test_worker();
        let handle = shared_runtime.spawn_worker(worker, true).unwrap();
        let other = handle.clone();
        shared_runtime.block_on(handle.stop()).unwrap().unwrap();
        assert!(matches!(
            other.flush(),
            Err(crate::WorkerHandleError::AlreadyStopped)
        ));
    }
}
