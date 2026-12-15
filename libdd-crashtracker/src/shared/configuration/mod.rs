// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0
//
mod builder;
pub use builder::CrashtrackerConfigurationBuilder;
use core::time::Duration;
use libdd_types::Endpoint;
use serde::{Deserialize, Serialize};

/// Stacktrace collection occurs in the context of a crashing process.
/// If the stack is sufficiently corruputed, it is possible (but unlikely),
/// for stack trace collection itself to crash.
/// We recommend fully enabling stacktrace collection, but having an environment
/// variable to allow downgrading the collector.
#[repr(C)]
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum StacktraceCollection {
    #[default]
    Disabled,
    WithoutSymbols,
    /// This option uses `backtrace::resolve_frame_unsynchronized()` to gather symbol information
    /// and also unwind inlined functions. Enabling this feature will not only provide symbolic
    /// details, but may also yield additional or less stack frames compared to other
    /// configurations.
    EnabledWithInprocessSymbols,
    EnabledWithSymbolsInReceiver,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrashtrackerConfiguration {
    // Paths to any additional files to track, if any
    additional_files: Vec<String>,
    #[serde(default)]
    collect_all_threads: bool,
    /// Read OTel thread-level contexts from all threads at crash time and
    /// include them in the crash report. Requires `collect_all_threads` and
    /// the `otel-ctx` feature.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    collect_otel_thread_contexts: bool,
    /// Read the OTel process-level context at crash time and include it in the
    /// crash report. Does not require `collect_all_threads`. Requires the
    /// `otel-ctx` feature.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    collect_otel_process_context: bool,
    create_alt_stack: bool,
    // Whether to demangle symbol names in stack traces
    demangle_names: bool,
    endpoint: Option<Endpoint>,
    #[serde(default = "default_max_threads")]
    max_threads: usize,
    resolve_frames: StacktraceCollection,
    signals: Vec<i32>,
    timeout: Duration,
    unix_socket_path: Option<String>,
    #[serde(skip, default = "default_unix_socket_connector_value")]
    unix_socket_connector: fn(&str) -> std::os::fd::RawFd,
    use_alt_stack: bool,
    /// Seed the crashing thread's remote unwind from the saved ucontext and use
    /// it as the error stack. Requires `collect_all_threads` and
    /// `EnabledWithSymbolsInReceiver`; other modes retain the collector stack.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unwind_from_ucontext: bool,
    /// For software-generated signals, drop leading signal-delivery libc frames
    /// from the crashing stack. Normally identifies frames by function name;
    /// for thread-directed signals on musl, also recognizes the misnamed raise
    /// path. Requires `EnabledWithSymbolsInReceiver`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    trim_signal_delivery_frames: bool,
    /// Name frames that symbolization could not resolve as `module+offset`.
    /// Requires `EnabledWithSymbolsInReceiver`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    name_unresolved_frames: bool,
}

impl PartialEq for CrashtrackerConfiguration {
    fn eq(&self, other: &Self) -> bool {
        self.additional_files == other.additional_files
            && self.collect_all_threads == other.collect_all_threads
            && self.collect_otel_thread_contexts == other.collect_otel_thread_contexts
            && self.collect_otel_process_context == other.collect_otel_process_context
            && self.create_alt_stack == other.create_alt_stack
            && self.demangle_names == other.demangle_names
            && self.endpoint == other.endpoint
            && self.max_threads == other.max_threads
            && self.resolve_frames == other.resolve_frames
            && self.signals == other.signals
            && self.timeout == other.timeout
            && self.unix_socket_path == other.unix_socket_path
            && self.use_alt_stack == other.use_alt_stack
            && self.unwind_from_ucontext == other.unwind_from_ucontext
            && self.trim_signal_delivery_frames == other.trim_signal_delivery_frames
            && self.name_unresolved_frames == other.name_unresolved_frames
    }
}

pub const fn default_max_threads() -> usize {
    256
}

pub fn default_unix_socket_connector(unix_socket_path: &str) -> std::os::fd::RawFd {
    use std::os::fd::IntoRawFd;
    use std::os::unix::net::UnixStream;
    #[cfg(target_os = "linux")]
    let stream = if unix_socket_path.starts_with(['.', '/']) {
        UnixStream::connect(unix_socket_path)
    } else {
        use std::os::linux::net::SocketAddrExt;
        match std::os::unix::net::SocketAddr::from_abstract_name(unix_socket_path) {
            Ok(addr) => UnixStream::connect_addr(&addr),
            Err(e) => Err(e),
        }
    };
    #[cfg(not(target_os = "linux"))]
    let stream = UnixStream::connect(unix_socket_path);
    match stream {
        Ok(s) => s.into_raw_fd(),
        Err(_) => -1,
    }
}

fn default_unix_socket_connector_value() -> fn(&str) -> std::os::fd::RawFd {
    default_unix_socket_connector
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct CrashtrackerReceiverConfig {
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub path_to_receiver_binary: String,
    pub stderr_filename: Option<String>,
    pub stdout_filename: Option<String>,
}

impl CrashtrackerReceiverConfig {
    pub fn new(
        args: Vec<String>,
        env: Vec<(String, String)>,
        path_to_receiver_binary: String,
        stderr_filename: Option<String>,
        stdout_filename: Option<String>,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            stderr_filename.is_none() && stdout_filename.is_none()
                || stderr_filename != stdout_filename,
            "Can't give the same filename for stderr ({stderr_filename:?})
        and stdout ({stdout_filename:?}), they will conflict with each other"
        );

        Ok(Self {
            args,
            env,
            path_to_receiver_binary,
            stderr_filename,
            stdout_filename,
        })
    }
}

impl CrashtrackerConfiguration {
    pub fn builder() -> CrashtrackerConfigurationBuilder {
        CrashtrackerConfigurationBuilder::default()
    }

    pub fn additional_files(&self) -> &Vec<String> {
        &self.additional_files
    }

    pub fn collect_all_threads(&self) -> bool {
        self.collect_all_threads
    }

    pub fn collect_otel_thread_contexts(&self) -> bool {
        self.collect_otel_thread_contexts
    }

    pub fn collect_otel_process_context(&self) -> bool {
        self.collect_otel_process_context
    }

    pub fn create_alt_stack(&self) -> bool {
        self.create_alt_stack
    }

    pub fn max_threads(&self) -> usize {
        self.max_threads
    }

    pub fn use_alt_stack(&self) -> bool {
        self.use_alt_stack
    }

    pub(crate) fn endpoint(&self) -> &Option<Endpoint> {
        &self.endpoint
    }

    pub fn resolve_frames(&self) -> StacktraceCollection {
        self.resolve_frames
    }

    pub fn signals(&self) -> &Vec<i32> {
        &self.signals
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    pub fn unix_socket_path(&self) -> &Option<String> {
        &self.unix_socket_path
    }

    pub fn unix_socket_connector(&self) -> fn(&str) -> std::os::fd::RawFd {
        self.unix_socket_connector
    }

    pub fn demangle_names(&self) -> bool {
        self.demangle_names
    }

    pub fn unwind_from_ucontext(&self) -> bool {
        self.unwind_from_ucontext
    }

    pub fn trim_signal_delivery_frames(&self) -> bool {
        self.trim_signal_delivery_frames
    }

    pub fn name_unresolved_frames(&self) -> bool {
        self.name_unresolved_frames
    }

    pub fn set_collect_all_threads(&mut self, collect: bool) {
        self.collect_all_threads = collect;
    }

    pub fn set_collect_otel_thread_contexts(&mut self, collect: bool) {
        self.collect_otel_thread_contexts = collect;
    }

    pub fn set_collect_otel_process_context(&mut self, collect: bool) {
        self.collect_otel_process_context = collect;
    }

    pub fn set_max_threads(&mut self, max: usize) {
        self.max_threads = max;
    }

    pub fn set_create_alt_stack(&mut self, create_alt_stack: bool) -> anyhow::Result<()> {
        anyhow::ensure!(
            !create_alt_stack || self.use_alt_stack,
            "Cannot create an altstack without using it"
        );
        self.create_alt_stack = create_alt_stack;
        Ok(())
    }

    pub fn set_use_alt_stack(&mut self, use_alt_stack: bool) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.create_alt_stack || use_alt_stack,
            "Cannot create an altstack without using it"
        );
        self.use_alt_stack = use_alt_stack;
        Ok(())
    }

    pub fn set_unix_socket_path(&mut self, path: String) {
        self.unix_socket_path = Some(path);
    }

    pub fn set_unix_socket_connector(&mut self, connector: fn(&str) -> std::os::fd::RawFd) {
        self.unix_socket_connector = connector;
    }
}

#[cfg(test)]
mod tests {
    use super::CrashtrackerReceiverConfig;

    #[cfg_attr(miri, ignore = "config struct construction; no unsafe in path")]
    #[test]
    fn test_receiver_config_new() -> anyhow::Result<()> {
        let args = vec!["foo".to_string()];
        let env = vec![
            ("bar".to_string(), "baz".to_string()),
            ("apple".to_string(), "banana".to_string()),
        ];
        let path_to_receiver_binary = "/tmp/crashtracker-receiver-binary".to_string();
        let stderr_filename = None;
        let stdout_filename = None;

        let config = CrashtrackerReceiverConfig::new(
            args.clone(),
            env.clone(),
            path_to_receiver_binary.clone(),
            stderr_filename.clone(),
            stdout_filename.clone(),
        )?;
        assert_eq!(config.args, args);
        assert_eq!(config.env, env);
        assert_eq!(config.path_to_receiver_binary, path_to_receiver_binary);
        assert_eq!(config.stderr_filename, stderr_filename);
        assert_eq!(config.stdout_filename, stdout_filename);

        let stderr_filename = None;
        let stdout_filename = Some("/tmp/stdout.txt".to_string());
        let config = CrashtrackerReceiverConfig::new(
            args.clone(),
            env.clone(),
            path_to_receiver_binary.clone(),
            stderr_filename.clone(),
            stdout_filename.clone(),
        )?;
        assert_eq!(config.args, args);
        assert_eq!(config.env, env);
        assert_eq!(config.path_to_receiver_binary, path_to_receiver_binary);
        assert_eq!(config.stderr_filename, stderr_filename);
        assert_eq!(config.stdout_filename, stdout_filename);

        let stderr_filename = Some("/tmp/stderr.txt".to_string());
        let stdout_filename = None;
        let config = CrashtrackerReceiverConfig::new(
            args.clone(),
            env.clone(),
            path_to_receiver_binary.clone(),
            stderr_filename.clone(),
            stdout_filename.clone(),
        )?;
        assert_eq!(config.args, args);
        assert_eq!(config.env, env);
        assert_eq!(config.path_to_receiver_binary, path_to_receiver_binary);
        assert_eq!(config.stderr_filename, stderr_filename);
        assert_eq!(config.stdout_filename, stdout_filename);

        let stderr_filename = Some("/tmp/stderr.txt".to_string());
        let stdout_filename = Some("/tmp/stdout.txt".to_string());
        let config = CrashtrackerReceiverConfig::new(
            args.clone(),
            env.clone(),
            path_to_receiver_binary.clone(),
            stderr_filename.clone(),
            stdout_filename.clone(),
        )?;
        assert_eq!(config.args, args);
        assert_eq!(config.env, env);
        assert_eq!(config.path_to_receiver_binary, path_to_receiver_binary);
        assert_eq!(config.stderr_filename, stderr_filename);
        assert_eq!(config.stdout_filename, stdout_filename);

        let stderr_filename = Some("/tmp/shared.txt".to_string());
        let stdout_filename = Some("/tmp/shared.txt".to_string());
        CrashtrackerReceiverConfig::new(
            args.clone(),
            env.clone(),
            path_to_receiver_binary.clone(),
            stderr_filename.clone(),
            stdout_filename.clone(),
        )
        .unwrap_err();
        Ok(())
    }
}
