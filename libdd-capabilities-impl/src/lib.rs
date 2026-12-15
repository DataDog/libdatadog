// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Native capability implementations for libdatadog.
//!
//! `NativeCapabilities` is the bundle struct that implements all capability
//! traits using platform-native backends (hyper for HTTP, tokio for sleep,
//! etc.). Leaf crates (FFI, benchmarks) pin this type as the generic parameter.

pub mod clock;
pub mod env;
pub mod executor;
pub mod file;
mod http;
pub mod sleep;

use core::future::Future;
use std::time::Duration;

pub use clock::NativeClockCapability;
pub use env::NativeEnvCapability;
pub use executor::{NativeBlockingTaskHandle, NativeExecutorCapability, NativeTaskHandle};
pub use file::NativeFileCapability;
pub use http::{NativeHttpClient, ResponseBodyLimit};
pub use libdd_capabilities::{
    ClockCapability, EnvCapability, EnvError, ExecutorCapability, FileCapability, FileError,
    FileMetadata, HttpClientCapability, LogWriterCapability, SleepCapability,
};
use libdd_capabilities::{
    MaybeSend,
    executor::TaskHandle,
    http::{BodySender, HttpError, ResponseFuture},
};
pub use sleep::NativeSleepCapability;

/// Bundle struct for native platform capabilities.
///
/// Delegates to [`NativeHttpClient`] for HTTP and to unit-struct capabilities
/// for the rest. Task spawning is handled internally by `SharedRuntime`.
///
/// Individual capability traits keep minimal per-function bounds (e.g.
/// functions that only need HTTP require just `H: HttpClientCapability`, not the
/// full bundle) so that native callers like the sidecar can use
/// `NativeHttpClient` directly without pulling in this bundle.
#[derive(Clone, Debug)]
pub struct NativeCapabilities {
    http: NativeHttpClient,
    sleep: NativeSleepCapability,
    env: NativeEnvCapability,
    file: NativeFileCapability,
    clock: NativeClockCapability,
    // Lazily bound to the ambient tokio runtime on first spawn, so the
    // bundle can be constructed outside a runtime context.
    executor: NativeExecutorCapability,
}

impl Default for NativeCapabilities {
    fn default() -> Self {
        Self::new()
    }
}

impl NativeCapabilities {
    pub fn new() -> Self {
        Self {
            http: NativeHttpClient::new_client(),
            sleep: NativeSleepCapability,
            env: NativeEnvCapability,
            file: NativeFileCapability,
            clock: NativeClockCapability,
            executor: NativeExecutorCapability::new(),
        }
    }
}

impl HttpClientCapability for NativeCapabilities {
    fn new_client() -> Self {
        Self::new()
    }

    fn new_periodic() -> Self {
        Self {
            http: NativeHttpClient::new_periodic(),
            sleep: NativeSleepCapability,
            env: NativeEnvCapability,
            file: NativeFileCapability,
            clock: NativeClockCapability,
            executor: NativeExecutorCapability::new(),
        }
    }

    fn request(
        &self,
        req: ::http::Request<bytes::Bytes>,
    ) -> impl Future<Output = Result<::http::Response<bytes::Bytes>, HttpError>> + MaybeSend {
        self.http.request(req)
    }

    fn request_streamed(&self, req: ::http::Request<()>) -> (BodySender, ResponseFuture) {
        self.http.request_streamed(req)
    }
}

impl LogWriterCapability for NativeCapabilities {
    fn write_log_output(&self, bytes: &[u8]) -> std::io::Result<()> {
        use std::io::Write;
        // `Stdout` is internally synchronized; lock once so the whole buffer
        // (one or more newline-terminated JSON lines) is written without
        // interleaving, then flush.
        let mut out = std::io::stdout().lock();
        out.write_all(bytes)?;
        out.flush()
    }
}

impl SleepCapability for NativeCapabilities {
    fn new() -> Self {
        Self::new()
    }

    fn sleep(&self, duration: Duration) -> impl Future<Output = ()> + MaybeSend {
        self.sleep.sleep(duration)
    }
}

impl EnvCapability for NativeCapabilities {
    fn new() -> Self {
        Self::new()
    }

    fn get(&self, name: &str) -> Result<Option<String>, EnvError> {
        self.env.get(name)
    }
}

impl FileCapability for NativeCapabilities {
    fn new() -> Self {
        Self::new()
    }

    fn read(
        &self,
        path: &str,
    ) -> impl Future<Output = Result<bytes::Bytes, FileError>> + MaybeSend {
        self.file.read(path)
    }

    fn write(
        &self,
        path: &str,
        contents: bytes::Bytes,
    ) -> impl Future<Output = Result<(), FileError>> + MaybeSend {
        self.file.write(path, contents)
    }

    fn metadata(
        &self,
        path: &str,
    ) -> impl Future<Output = Result<FileMetadata, FileError>> + MaybeSend {
        self.file.metadata(path)
    }

    fn exists(&self, path: &str) -> impl Future<Output = Result<bool, FileError>> + MaybeSend {
        self.file.exists(path)
    }
}

impl ClockCapability for NativeCapabilities {
    fn new() -> Self {
        Self::new()
    }

    fn now(&self) -> libdd_capabilities::Instant {
        self.clock.now()
    }
}

impl ExecutorCapability for NativeCapabilities {
    type Handle = NativeTaskHandle;

    fn new() -> Self {
        Self::new()
    }

    fn spawn<F>(&self, task: F) -> Self::Handle
    where
        F: Future<Output = ()> + MaybeSend + 'static,
    {
        self.executor.spawn(task)
    }

    fn spawn_blocking<F, T>(
        &self,
        task: F,
    ) -> impl libdd_capabilities::executor::BlockingTaskHandle<T>
    where
        F: FnOnce() -> T + MaybeSend + 'static,
        T: MaybeSend + 'static,
    {
        self.executor.spawn_blocking(task)
    }
}
