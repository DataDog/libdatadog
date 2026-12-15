// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Native executor implementation backed by the ambient tokio runtime.
//!
//! [`NativeExecutorCapability`] binds to a [`tokio::runtime::Handle`] and
//! delegates [`ExecutorCapability::spawn`] to [`Handle::spawn`] and
//! [`ExecutorCapability::spawn_blocking`] to [`Handle::spawn_blocking`], so
//! async tasks run on the runtime's workers and blocking tasks run on the
//! runtime's blocking pool.
//!
//! The handle is captured lazily on first spawn (via [`Handle::current`])
//! rather than at construction, so a bundle of capabilities can be built
//! before a runtime is entered. Calling [`ExecutorCapability::new`] and then
//! spawning from outside any tokio context panics inside tokio; prefer
//! [`NativeExecutorCapability::from_handle`] to bind an explicit runtime.

use std::future::Future;
use std::sync::{Arc, OnceLock};

use tokio::runtime::Handle;
use tokio::task::JoinHandle as TokioJoinHandle;

use libdd_capabilities::executor::{BlockingTaskHandle, ExecutorCapability, TaskHandle};
use libdd_capabilities::maybe_send::MaybeSend;
use libdd_capabilities::spawn::SpawnError;

/// Native executor bound to the ambient tokio runtime.
#[derive(Clone, Debug)]
pub struct NativeExecutorCapability {
    /// Lazily-captured runtime handle, shared across clones so that the
    /// first spawn binds every clone to the same runtime.
    handle: Arc<OnceLock<Handle>>,
}

impl NativeExecutorCapability {
    /// Bind to an explicit tokio runtime handle.
    pub fn from_handle(handle: Handle) -> Self {
        let cell = OnceLock::new();
        // `set` cannot fail on a fresh cell.
        cell.set(handle).ok();
        Self {
            handle: Arc::new(cell),
        }
    }

    /// The runtime handle, capturing the ambient runtime on first use.
    fn runtime(&self) -> &Handle {
        self.handle.get_or_init(Handle::current)
    }
}

/// [`TaskHandle`] backed by a [`tokio::task::JoinHandle`].
///
/// Aborts the task when dropped or when [`TaskHandle::abort`] is called.
pub struct NativeTaskHandle {
    inner: Option<TokioJoinHandle<()>>,
}

impl NativeTaskHandle {
    /// Abort the wrapped task, if any remains.
    fn abort_inner(&self) {
        if let Some(inner) = &self.inner {
            inner.abort();
        }
    }
}

impl Drop for NativeTaskHandle {
    fn drop(&mut self) {
        self.abort_inner();
    }
}

impl TaskHandle for NativeTaskHandle {
    fn abort(&self) {
        self.abort_inner();
    }

    async fn join(mut self) -> Result<(), SpawnError> {
        // Take the join handle out of the abort-on-drop wrapper: once the
        // caller explicitly joins, dropping the wrapper must not abort.
        match self.inner.take() {
            Some(inner) => match inner.await {
                Ok(()) => Ok(()),
                Err(e) => Err(SpawnError::new(e.to_string())),
            },
            None => Err(SpawnError::new("task handle already joined")),
        }
    }
}

/// [`BlockingTaskHandle`] backed by a [`tokio::task::JoinHandle`].
///
/// Aborts the task when dropped or when [`BlockingTaskHandle::abort`] is
/// called. Note that tokio cannot interrupt a closure that is already
/// running on a blocking thread; abort is observed by the task machinery
/// around the closure, not inside it.
pub struct NativeBlockingTaskHandle<T> {
    inner: Option<TokioJoinHandle<T>>,
}

impl<T> NativeBlockingTaskHandle<T> {
    /// Abort the wrapped task, if any remains.
    fn abort_inner(&self) {
        if let Some(inner) = &self.inner {
            inner.abort();
        }
    }
}

impl<T> Drop for NativeBlockingTaskHandle<T> {
    fn drop(&mut self) {
        self.abort_inner();
    }
}

impl<T: MaybeSend + 'static> BlockingTaskHandle<T> for NativeBlockingTaskHandle<T> {
    fn abort(&self) {
        self.abort_inner();
    }

    async fn join(mut self) -> Result<T, SpawnError> {
        // Take the join handle out of the abort-on-drop wrapper: once the
        // caller explicitly joins, dropping the wrapper must not abort.
        match self.inner.take() {
            Some(inner) => match inner.await {
                Ok(v) => Ok(v),
                Err(e) => Err(SpawnError::new(e.to_string())),
            },
            None => Err(SpawnError::new("task handle already joined")),
        }
    }
}

impl ExecutorCapability for NativeExecutorCapability {
    type Handle = NativeTaskHandle;

    fn new() -> Self {
        Self {
            handle: Arc::new(OnceLock::new()),
        }
    }

    fn spawn<F>(&self, task: F) -> Self::Handle
    where
        F: Future<Output = ()> + MaybeSend + 'static,
    {
        NativeTaskHandle {
            inner: Some(self.runtime().spawn(task)),
        }
    }

    fn spawn_blocking<F, T>(&self, task: F) -> impl BlockingTaskHandle<T>
    where
        F: FnOnce() -> T + MaybeSend + 'static,
        T: MaybeSend + 'static,
    {
        NativeBlockingTaskHandle {
            inner: Some(self.runtime().spawn_blocking(task)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use crate::NativeSleepCapability;
    use libdd_capabilities::sleep::SleepCapability;

    use super::*;

    #[tokio::test]
    async fn spawned_task_joins_with_result() {
        let exec = NativeExecutorCapability::new();
        let handle = exec.spawn(async {});
        handle.join().await.expect("task should join cleanly");
    }

    #[tokio::test]
    async fn spawn_blocking_returns_value() {
        let exec = NativeExecutorCapability::new();
        let handle = exec.spawn_blocking(|| 41 + 1);
        assert_eq!(handle.join().await.expect("task should join cleanly"), 42);
    }

    #[tokio::test]
    async fn task_panic_is_reported_as_spawn_error() {
        let exec = NativeExecutorCapability::new();
        let handle = exec.spawn(async {
            panic!("boom");
        });
        let err = handle
            .join()
            .await
            .expect_err("panicking task should fail the join");
        assert!(err.to_string().contains("boom"));
    }

    #[tokio::test]
    async fn dropping_the_handle_aborts_the_task() {
        // A flag shared with the task so the test can observe the abort.
        let flag = Arc::new(AtomicBool::new(false));
        let task_flag = Arc::clone(&flag);

        let exec = NativeExecutorCapability::new();
        {
            let _handle = exec.spawn(async move {
                // A slow sleep: the abort should land long before it ends.
                NativeSleepCapability.sleep(Duration::from_secs(600)).await;
                task_flag.store(true, Ordering::SeqCst);
            });
            // Give the runtime a chance to start the task, then drop the
            // handle (abort-on-drop) without joining.
            NativeSleepCapability.sleep(Duration::from_millis(50)).await;
        }

        NativeSleepCapability.sleep(Duration::from_millis(50)).await;
        assert!(
            !flag.load(Ordering::SeqCst),
            "aborted task must not run to completion"
        );
    }

    #[test]
    fn from_handle_binds_explicit_runtime() {
        // Bind to a separate current-thread runtime (there is no ambient one
        // in this test, which is also what a leaf crate outside any runtime
        // sees), then drive that runtime with `block_on` while the join runs
        // inside it (a current-thread runtime only makes progress while it is
        // being driven).
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("test runtime");
        let exec = NativeExecutorCapability::from_handle(rt.handle().clone());
        rt.block_on(async move {
            let handle = exec.spawn(async {});
            handle.join().await.expect("task should join cleanly");
        });
        rt.shutdown_timeout(Duration::from_secs(5));
    }
}
