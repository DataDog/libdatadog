// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Executor capability trait.
//!
//! Abstracts task spawning so that native code can use a tokio runtime (async
//! tasks plus a blocking pool) while a single-threaded wasm implementation
//! can schedule everything onto the host event loop
//! (`wasm_bindgen_futures::spawn_local`).
//!
//! `SpawnError` (from [`crate::spawn`]) reports aborted or panicking tasks.

use core::future::Future;

use crate::maybe_send::{MaybeSend, MaybeSync};
use crate::spawn::SpawnError;

/// Handle to a spawned async task.
///
/// Dropping the handle aborts the task (abort-on-drop semantics), matching
/// supervision patterns where losing track of a task should stop it.
pub trait TaskHandle: MaybeSend {
    /// Abort the task at the executor's next scheduling opportunity.
    fn abort(&self);

    /// Wait for the task to finish.
    ///
    /// Returns [`SpawnError`] if the task panicked or was cancelled.
    fn join(self) -> impl Future<Output = Result<(), SpawnError>> + MaybeSend;
}

/// Handle to a spawned blocking task and its return value.
///
/// Dropping the handle aborts the task. Note that implementations backed by
/// OS threads cannot interrupt a closure that is already running; abort is
/// observed between blocking invocations only.
pub trait BlockingTaskHandle<T>: MaybeSend {
    /// Abort the task at the executor's next scheduling opportunity.
    fn abort(&self);

    /// Wait for the task to finish and take its return value.
    ///
    /// Returns [`SpawnError`] if the task panicked or was cancelled.
    fn join(self) -> impl Future<Output = Result<T, SpawnError>> + MaybeSend;
}

/// Capability for spawning tasks onto a platform executor.
pub trait ExecutorCapability: Clone + MaybeSend + MaybeSync + std::fmt::Debug {
    /// The handle type returned by [`ExecutorCapability::spawn`].
    type Handle: TaskHandle;

    /// Construct a new handle to the executor.
    ///
    /// Native implementations typically bind to the ambient runtime of the
    /// calling context, and must be used from within (or on behalf of) that
    /// runtime; single-threaded implementations are usually unit structs.
    fn new() -> Self;

    /// Spawn an async task, returning a handle with abort-on-drop semantics.
    fn spawn<F>(&self, task: F) -> Self::Handle
    where
        F: Future<Output = ()> + MaybeSend + 'static;

    /// Spawn a synchronous task on a blocking-capable executor, returning a
    /// handle with abort-on-drop semantics.
    ///
    /// On native this runs on a blocking thread pool, so the closure may
    /// block. Single-threaded (wasm) implementations run it on the event
    /// loop, which is only correct for closures that return promptly;
    /// callers that may block must respect the host's non-blocking contract.
    fn spawn_blocking<F, T>(&self, task: F) -> impl BlockingTaskHandle<T>
    where
        F: FnOnce() -> T + MaybeSend + 'static,
        T: MaybeSend + 'static;
}
