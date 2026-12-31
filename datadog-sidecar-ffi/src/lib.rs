// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#![cfg_attr(not(test), deny(clippy::panic))]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::expect_used))]
#![cfg_attr(not(test), deny(clippy::todo))]
#![cfg_attr(not(test), deny(clippy::unimplemented))]

mod ffe_submission;
#[cfg(windows)]
pub mod remote_config_notification;
pub use ffe_submission::*;
#[cfg(target_os = "linux")]
pub mod signal_flush;
pub mod span;
pub mod span_v04;

use crate::span::populate_payload_metadata;
use crate::span_v04::TracesBytes;
use datadog_sidecar::agent_remote_config::{AgentRemoteConfigWriter, new_reader, reader_from_shm};
use datadog_sidecar::config;
use datadog_sidecar::config::LogMethod;
use datadog_sidecar::service::agent_info::AgentInfoReader;
use datadog_sidecar::service::{
    AllocationKey, ApplicationConfig, ContextDD, ContextTruncationReason,
    DynamicInstrumentationConfigState, EvalError,
    EvpProducerIdentity as SidecarEvpProducerIdentity, EvpTransportConfig,
    EvpTransportConfigWithIdentity, EvpTransportMode as SidecarEvpTransportMode,
    FfeEvaluationMetric as SidecarFfeEvaluationMetric, FfeExposure as SidecarFfeExposure,
    FfeExposureBatch as SidecarFfeExposureBatch,
    FfeFlagEvaluationBatchV2 as SidecarFfeFlagEvaluationBatch,
    FfeFlagEvaluationEvent as SidecarFfeFlagEvaluationEvent,
    FfeFlagEvaluationEventV2 as SidecarFfeFlagEvaluationEventV2,
    FfeTelemetryContext as SidecarFfeTelemetryContext, FieldOmissions, FlagEvalEventContext,
    FlagEvaluationEnvironment, FlagKey, InstanceId, RuntimeMetadata, SerializedTracerHeaderTags,
    SessionConfig, SidecarAction, SidecarFlushOptions, TargetingRuleKey, VariantKey,
    blocking::{self, SidecarTransport},
    canonical_features_json, prune_context_json,
};
use datadog_sidecar::shm_remote_config::{
    RemoteConfigInvariants, RemoteConfigReader, path_for_remote_config,
};
use libc::c_char;
#[cfg(windows)]
use libdd_crashtracker_ffi::Metadata;
use libdd_dogstatsd_client::DogStatsDActionOwned;
use libdd_ipc::platform::{FileBackedHandle, MappedMem, NamedShmHandle, PlatformHandle, ShmHandle};
use libdd_live_debugger::debugger_defs::DebuggerPayload;
use libdd_remote_config::fetch::ConfigInvariants;
use libdd_remote_config::{RemoteConfigCapabilities, RemoteConfigProduct, Target};
use libdd_telemetry::{
    data::{self, Dependency, Integration},
    worker::{LifecycleAction, TelemetryActions},
};
use libdd_telemetry_ffi::try_c;
use libdd_trace_utils::msgpack_encoder;
use libdd_trace_utils::span::v1::TracerPayloadBytes;
use libdd_trace_utils::trace_utils::TracerGenericTags;
use libdd_types::Endpoint;
use libdd_types::tag::Tag;
use libdd_types_ffi::slice::{AsBytes, CharSlice, Slice};
use libdd_types_ffi::{self as ffi, MaybeError};
use std::ffi::{CStr, CString, c_void};
use std::fs::File;
#[cfg(unix)]
use std::os::unix::prelude::FromRawFd;
#[cfg(windows)]
use std::os::windows::io::{FromRawHandle, RawHandle};
use std::slice;
use std::sync::Arc;
use std::time::Duration;

use datadog_sidecar::setup::{MasterListener, connect_to_master};

fn otlp_metrics_endpoint_with_agent_test_token(
    mut otlp_metrics_endpoint: Option<Endpoint>,
    agent_endpoint: &Endpoint,
) -> Option<Endpoint> {
    if let Some(endpoint) = &mut otlp_metrics_endpoint
        && endpoint.test_token().is_none()
    {
        endpoint.set_test_token(
            agent_endpoint
                .test_token()
                .map(|token| token.to_string().into()),
        );
    }

    otlp_metrics_endpoint
}

#[unsafe(no_mangle)]
#[cfg(windows)]
pub extern "C" fn ddog_setup_crashtracking(
    endpoint: Option<&Endpoint>,
    metadata: Metadata,
) -> bool {
    datadog_sidecar::ddog_setup_crashtracking(endpoint, metadata)
}

#[repr(C)]
pub struct NativeFile {
    pub handle: Box<PlatformHandle<File>>,
}

/// This creates Rust `PlatformHandle<File>` from supplied C std FILE object.
/// This method takes the ownership of the underlying file descriptor.
///
/// # Safety
/// Caller must ensure the file descriptor associated with FILE pointer is open, and valid
/// Caller must not close the FILE associated file descriptor after calling this function
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_ph_file_from(file: *mut libc::FILE) -> NativeFile {
    unsafe {
        #[cfg(unix)]
        let handle = PlatformHandle::from_raw_fd(libc::fileno(file));
        #[cfg(windows)]
        let handle =
            PlatformHandle::from_raw_handle(libc::get_osfhandle(libc::fileno(file)) as RawHandle);

        NativeFile {
            handle: Box::from(handle),
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_ph_file_clone(platform_handle: &NativeFile) -> Box<NativeFile> {
    Box::new(NativeFile {
        handle: platform_handle.handle.clone(),
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_ph_file_drop(ph: NativeFile) {
    drop(ph)
}

pub enum AgentRemoteConfigReader {
    Named(datadog_sidecar::agent_remote_config::AgentRemoteConfigReader<NamedShmHandle>),
    Unnamed(datadog_sidecar::agent_remote_config::AgentRemoteConfigReader<ShmHandle>),
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_alloc_anon_shm_handle(
    size: usize,
    handle: &mut *mut ShmHandle,
) -> MaybeError {
    *handle = Box::into_raw(Box::new(try_c!(ShmHandle::new(size))));

    MaybeError::None
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_alloc_anon_shm_handle_named(
    size: usize,
    handle: &mut *mut ShmHandle,
    name: CharSlice,
) -> MaybeError {
    let name = name.to_utf8_lossy();
    *handle = Box::into_raw(Box::new(try_c!(ShmHandle::new_named(size, name.as_ref()))));

    MaybeError::None
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_map_shm(
    handle: Box<ShmHandle>,
    mapped: &mut *mut MappedMem<ShmHandle>,
    pointer: &mut *mut c_void,
    size: &mut usize,
) -> MaybeError {
    let mut memory_mapped = try_c!(handle.map());
    let slice = memory_mapped.as_slice_mut();
    *pointer = slice as *mut [u8] as *mut c_void;
    *size = slice.len();

    *mapped = Box::into_raw(Box::new(memory_mapped));

    MaybeError::None
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_unmap_shm(mapped: Box<MappedMem<ShmHandle>>) -> Box<ShmHandle> {
    Box::new((*mapped).into())
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_drop_anon_shm_handle(_: Box<ShmHandle>) {}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_create_agent_remote_config_writer(
    writer: &mut *mut AgentRemoteConfigWriter<ShmHandle>,
    handle: &mut *mut ShmHandle,
) -> MaybeError {
    let (new_writer, new_handle) = try_c!(datadog_sidecar::agent_remote_config::create_anon_pair());
    *writer = Box::into_raw(Box::new(new_writer));
    *handle = Box::into_raw(Box::new(new_handle));

    MaybeError::None
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_agent_remote_config_reader_for_endpoint(
    endpoint: &Endpoint,
) -> Box<AgentRemoteConfigReader> {
    Box::new(AgentRemoteConfigReader::Named(new_reader(endpoint)))
}

#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_agent_remote_config_reader_for_anon_shm(
    handle: &ShmHandle,
    reader: &mut *mut AgentRemoteConfigReader,
) -> MaybeError {
    *reader = Box::into_raw(Box::new(AgentRemoteConfigReader::Unnamed(try_c!(
        reader_from_shm(handle.clone())
    ))));

    MaybeError::None
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_agent_remote_config_write(
    writer: &AgentRemoteConfigWriter<ShmHandle>,
    data: ffi::CharSlice,
) {
    writer.write(data.as_bytes());
}

fn ddog_agent_remote_config_read_generic<'a, T>(
    reader: &'a mut datadog_sidecar::agent_remote_config::AgentRemoteConfigReader<T>,
    data: &mut ffi::CharSlice<'a>,
) -> bool
where
    T: FileBackedHandle,
{
    let (new, contents) = reader.read();
    *data = CharSlice::from_bytes(contents);
    new
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_agent_remote_config_read<'a>(
    reader: &'a mut AgentRemoteConfigReader,
    data: &mut ffi::CharSlice<'a>,
) -> bool {
    match reader {
        AgentRemoteConfigReader::Named(reader) => {
            ddog_agent_remote_config_read_generic(reader, data)
        }
        AgentRemoteConfigReader::Unnamed(reader) => {
            ddog_agent_remote_config_read_generic(reader, data)
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_agent_remote_config_reader_drop(_: Box<AgentRemoteConfigReader>) {}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_agent_remote_config_writer_drop(_: Box<AgentRemoteConfigWriter<ShmHandle>>) {
}

#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_remote_config_reader_for_endpoint<'a>(
    language: &ffi::CharSlice<'a>,
    tracer_version: &ffi::CharSlice<'a>,
    endpoint: &Endpoint,
    service_name: ffi::CharSlice,
    env_name: ffi::CharSlice,
    app_version: ffi::CharSlice,
    tags: &libdd_types_ffi::Vec<Tag>,
) -> Box<RemoteConfigReader> {
    Box::new(RemoteConfigReader::new(
        &ConfigInvariants {
            language: language.to_utf8_lossy().into(),
            tracer_version: tracer_version.to_utf8_lossy().into(),
            endpoint: endpoint.clone(),
            agentless: None,
        }
        .into(),
        &Arc::new(Target::new(
            service_name.to_utf8_lossy().to_string(),
            env_name.to_utf8_lossy().to_string(),
            app_version.to_utf8_lossy().to_string(),
            tags.as_slice().iter().map(|t| t.to_string()).collect(),
            vec![],
        )),
    ))
}

/// # Safety
/// Argument should point to a valid C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_remote_config_reader_for_path(
    path: *const c_char,
) -> Box<RemoteConfigReader> {
    unsafe { Box::new(RemoteConfigReader::from_path(CStr::from_ptr(path))) }
}

#[unsafe(no_mangle)]
extern "C" fn ddog_remote_config_path(
    id: *const RemoteConfigInvariants,
    target: *const Arc<Target>,
) -> *mut c_char {
    let id = unsafe { &*id };
    let target = unsafe { &*target };
    path_for_remote_config(id, target).into_raw()
}
#[unsafe(no_mangle)]
unsafe extern "C" fn ddog_remote_config_path_free(path: *mut c_char) {
    unsafe {
        drop(CString::from_raw(path));
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_remote_config_read<'a>(
    reader: &'a mut RemoteConfigReader,
    data: &mut ffi::CharSlice<'a>,
) -> bool {
    let (new, contents) = reader.read();
    *data = CharSlice::from_bytes(contents);
    new
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_remote_config_reader_drop(_: Box<RemoteConfigReader>) {}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_sidecar_transport_drop(_: Box<SidecarTransport>) {}

/// # Safety
/// Caller must ensure the process is safe to fork, at the time when this method is called
#[unsafe(no_mangle)]
pub extern "C" fn ddog_sidecar_connect(connection: &mut *mut SidecarTransport) -> MaybeError {
    let cfg = datadog_sidecar::config::FromEnv::config();

    let stream = Box::new(try_c!(datadog_sidecar::start_or_connect_to_sidecar(cfg)));

    // The daemon process hosts the crashtracker receiver socket. Register its
    // PID so the crash handler can authenticate the socket peer before granting
    // ptrace permission.
    #[cfg(unix)]
    if let Ok(pid) = stream.peer_pid() {
        libdd_crashtracker::set_expected_receiver_pid(pid as i32);
    }

    *connection = Box::into_raw(stream);

    MaybeError::None
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_sidecar_connect_master() -> MaybeError {
    let cfg = datadog_sidecar::config::FromEnv::config();
    try_c!(MasterListener::start(cfg));

    MaybeError::None
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_sidecar_connect_worker(
    pid: i32,
    connection: &mut *mut SidecarTransport,
) -> MaybeError {
    let transport = try_c!(connect_to_master(pid));
    *connection = Box::into_raw(transport);

    MaybeError::None
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_sidecar_shutdown_master_listener() -> MaybeError {
    try_c!(MasterListener::shutdown());

    MaybeError::None
}

/// Remove the master listener's socket and lock file, for SAPIs that exit without running
/// PHP's module shutdown - php-fpm's master calls `exit()` straight from `fpm_pctl_exit()`, so
/// `ddog_sidecar_shutdown_master_listener` never runs there. Safe to call more than once, and a
/// no-op in a process that did not bind them.
#[unsafe(no_mangle)]
pub extern "C" fn ddog_sidecar_reap_master_listener_files() {
    MasterListener::reap_bound_files_at_exit();
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_sidecar_is_master_listener_active() -> bool {
    MasterListener::is_active()
}

/// # Safety
/// On Unix, call in the child after fork, before starting threads. Inherited sidecar
/// tasks and references to their state must not be used afterward.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_sidecar_clear_inherited_listener() -> MaybeError {
    try_c!(unsafe { MasterListener::clear_inherited_state() });

    MaybeError::None
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_sidecar_ping(transport: &mut Box<SidecarTransport>) -> MaybeError {
    try_c!(blocking::ping(transport));

    MaybeError::None
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_sidecar_flush(
    transport: &mut Box<SidecarTransport>,
    options: SidecarFlushOptions,
) -> MaybeError {
    try_c!(blocking::flush(transport, options));

    MaybeError::None
}

#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_instanceId_build(
    session_id: ffi::CharSlice,
    runtime_id: ffi::CharSlice,
) -> Box<InstanceId> {
    Box::from(InstanceId::new(
        session_id.to_utf8_lossy(),
        runtime_id.to_utf8_lossy(),
    ))
}

#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_instanceId_drop(instance_id: Box<InstanceId>) {
    drop(instance_id)
}

#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_runtimeMeta_build(
    language_name: ffi::CharSlice,
    language_version: ffi::CharSlice,
    tracer_version: ffi::CharSlice,
) -> Box<RuntimeMetadata> {
    let inner = RuntimeMetadata::new(
        language_name.to_utf8_lossy(),
        language_version.to_utf8_lossy(),
        tracer_version.to_utf8_lossy(),
    );

    Box::from(inner)
}

#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_runtimeMeta_drop(meta: Box<RuntimeMetadata>) {
    drop(meta)
}

/// Reports the runtime configuration to the telemetry.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_telemetry_enqueueConfig(
    transport: &mut Box<SidecarTransport>,
    config_key: ffi::CharSlice,
    config_value: ffi::CharSlice,
    origin: data::ConfigurationOrigin,
    config_id: ffi::CharSlice,
    seq_id: ffi::Option<u64>,
) -> MaybeError {
    let config_id = if config_id.is_empty() {
        None
    } else {
        Some(config_id.to_utf8_lossy().into_owned())
    };
    let seq_id = seq_id.to_std();
    let config_entry = TelemetryActions::AddConfig(data::Configuration {
        name: config_key.to_utf8_lossy().into_owned(),
        value: Some(config_value.to_utf8_lossy().into_owned()),
        origin,
        config_id,
        seq_id,
    });
    try_c!(blocking::enqueue_actions(
        transport,
        vec![SidecarAction::Telemetry(config_entry)],
    ));
    MaybeError::None
}

/// Reports an endpoint to the telemetry.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_telemetry_addEndpoint(
    transport: &mut Box<SidecarTransport>,
    method: libdd_telemetry::data::Method,
    path: CharSlice,
    operation_name: CharSlice,
    resource_name: CharSlice,
    r#type: CharSlice,
) -> MaybeError {
    let endpoint = TelemetryActions::AddEndpoint(libdd_telemetry::data::Endpoint {
        method: Some(method),
        path: Some(path.to_utf8_lossy().into_owned()),
        operation_name: operation_name.to_utf8_lossy().into_owned(),
        resource_name: resource_name.to_utf8_lossy().into_owned(),
        request_body_type: None,
        response_body_type: None,
        response_code: None,
        r#type: {
            let r#type = r#type.to_utf8_lossy();
            if r#type.is_empty() {
                None
            } else {
                Some(r#type.into_owned())
            }
        },
    });

    try_c!(blocking::enqueue_actions(
        transport,
        vec![SidecarAction::Telemetry(endpoint)],
    ));

    MaybeError::None
}

/// Reports a dependency to the telemetry.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_telemetry_addDependency(
    transport: &mut Box<SidecarTransport>,
    dependency_name: ffi::CharSlice,
    dependency_version: ffi::CharSlice,
) -> MaybeError {
    let version =
        (!dependency_version.is_empty()).then(|| dependency_version.to_utf8_lossy().into_owned());

    let dependency = TelemetryActions::AddDependency(Dependency {
        name: dependency_name.to_utf8_lossy().into_owned(),
        version,
        hash: None,
        metadata: None,
    });

    try_c!(blocking::enqueue_actions(
        transport,
        vec![SidecarAction::Telemetry(dependency)],
    ));

    MaybeError::None
}

/// Reports an integration to the telemetry.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_telemetry_addIntegration(
    transport: &mut Box<SidecarTransport>,
    integration_name: ffi::CharSlice,
    integration_version: ffi::CharSlice,
    integration_enabled: bool,
) -> MaybeError {
    let version =
        (!integration_version.is_empty()).then(|| integration_version.to_utf8_lossy().into_owned());

    let integration = TelemetryActions::AddIntegration(Integration {
        name: integration_name.to_utf8_lossy().into_owned(),
        enabled: integration_enabled,
        version,
        compatible: None,
        auto_enabled: None,
        error: None,
    });

    try_c!(blocking::enqueue_actions(
        transport,
        vec![SidecarAction::Telemetry(integration)],
    ));

    MaybeError::None
}

/// Stops the telemetry of the current application and clears it.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_lifecycle_end(
    transport: &mut Box<SidecarTransport>,
) -> MaybeError {
    try_c!(blocking::enqueue_actions(
        transport,
        vec![SidecarAction::Telemetry(TelemetryActions::Lifecycle(
            LifecycleAction::Stop,
        ))],
    ));
    try_c!(blocking::set_application(transport, None, 0));

    MaybeError::None
}

/// Clears the application of the current request, at request end.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_application_remove(
    transport: &mut Box<SidecarTransport>,
) -> MaybeError {
    try_c!(blocking::set_application(transport, None, 0));

    MaybeError::None
}

/// Flushes the telemetry data.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_telemetry_flush(
    transport: &mut Box<SidecarTransport>,
) -> MaybeError {
    try_c!(blocking::enqueue_actions(
        transport,
        vec![
            SidecarAction::Telemetry(TelemetryActions::Lifecycle(
                LifecycleAction::FlushMetricAggr
            )),
            SidecarAction::Telemetry(TelemetryActions::Lifecycle(LifecycleAction::FlushData)),
        ],
    ));

    MaybeError::None
}

/// Returns whether the sidecar transport is closed or not.
#[unsafe(no_mangle)]
pub extern "C" fn ddog_sidecar_is_closed(transport: &mut Box<SidecarTransport>) -> bool {
    transport.is_closed()
}

/// Opaque registration for a Windows remote configuration callback.
///
/// Create it with `ddog_sidecar_remote_config_notification_new`, pass it to
/// `ddog_sidecar_set_connection_config`, and release it with
/// `ddog_sidecar_remote_config_notification_drop`.
pub struct RemoteConfigNotification {
    #[cfg(windows)]
    inner: datadog_sidecar::windows::remote_config_notification::RemoteConfigNotification,
}

/// Sets the identity and configuration of the connection. It is kept by the transport and
/// replayed after reconnects.
///
/// `default_service_name` is the process-stable service name the tracer resolves when `DD_SERVICE`
/// is not set, reported as `svc.auto:<name>`. Pass an empty `CharSlice` if it is not reported.
///
/// `telemetry_debug_enabled` turns on debug logging of the telemetry worker.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_set_connection_config(
    transport: &mut Box<SidecarTransport>,
    instance_id: &InstanceId,
    agent_endpoint: &Endpoint,
    dogstatsd_endpoint: &Endpoint,
    otlp_metrics_endpoint: *const Endpoint,
    language: ffi::CharSlice,
    language_version: ffi::CharSlice,
    tracer_version: ffi::CharSlice,
    flush_interval_milliseconds: u32,
    retry_interval_milliseconds: u32,
    remote_config_poll_interval_millis: u32,
    telemetry_heartbeat_interval_millis: u32,
    telemetry_extended_heartbeat_interval_millis: u64,
    force_flush_size: usize,
    force_drop_size: usize,
    log_level: ffi::CharSlice,
    log_path: ffi::CharSlice,
    win_remote_config_notification: *const RemoteConfigNotification, // null for non-win
    remote_config_products: *const RemoteConfigProduct,
    remote_config_products_count: usize,
    remote_config_capabilities: *const RemoteConfigCapabilities,
    remote_config_capabilities_count: usize,
    remote_config_enabled: bool,
    process_tags: &libdd_types_ffi::Vec<Tag>,
    default_service_name: ffi::CharSlice,
    hostname: ffi::CharSlice,
    root_service: ffi::CharSlice,
    root_session_id: ffi::CharSlice,
    parent_session_id: ffi::CharSlice,
    force_v04_traces: bool,
    telemetry_debug_enabled: bool,
) -> MaybeError {
    unsafe {
        let otlp_metrics_endpoint: Option<Endpoint> = otlp_metrics_endpoint.as_ref().cloned();
        let otlp_metrics_endpoint =
            otlp_metrics_endpoint_with_agent_test_token(otlp_metrics_endpoint, agent_endpoint);
        let session_config = SessionConfig {
            endpoint: agent_endpoint.clone(),
            dogstatsd_endpoint: dogstatsd_endpoint.clone(),
            otlp_metrics_endpoint,
            language: language.to_utf8_lossy().into(),
            language_version: language_version.to_utf8_lossy().into(),
            tracer_version: tracer_version.to_utf8_lossy().into(),
            flush_interval: Duration::from_millis(flush_interval_milliseconds as u64),
            remote_config_poll_interval: Duration::from_millis(
                remote_config_poll_interval_millis as u64,
            ),
            telemetry_heartbeat_interval: Duration::from_millis(
                telemetry_heartbeat_interval_millis as u64,
            ),
            telemetry_extended_heartbeat_interval: Duration::from_millis(
                telemetry_extended_heartbeat_interval_millis,
            ),
            force_flush_size,
            force_drop_size,
            log_level: log_level.to_utf8_lossy().into(),
            log_file: if log_path.is_empty() {
                config::FromEnv::log_method()
            } else {
                LogMethod::File(String::from(log_path.to_utf8_lossy()).into())
            },
            remote_config_products: ffi::Slice::from_raw_parts(
                remote_config_products,
                remote_config_products_count,
            )
            .as_slice()
            .to_vec(),
            remote_config_capabilities: ffi::Slice::from_raw_parts(
                remote_config_capabilities,
                remote_config_capabilities_count,
            )
            .as_slice()
            .to_vec(),
            remote_config_enabled,
            process_tags: process_tags.to_vec(),
            default_service_name: if default_service_name.is_empty() {
                None
            } else {
                Some(default_service_name.to_utf8_lossy().into())
            },
            peer_tag_keys: vec![],
            span_kinds_stats_computed: vec![],
            hostname: hostname.to_utf8_lossy().into(),
            root_service: root_service.to_utf8_lossy().into(),
            root_session_id: if root_session_id.is_empty() {
                None
            } else {
                Some(root_session_id.to_utf8_lossy().into())
            },
            parent_session_id: if parent_session_id.is_empty() {
                None
            } else {
                Some(parent_session_id.to_utf8_lossy().into())
            },
            retry_interval: Duration::from_millis(retry_interval_milliseconds as u64),
            force_v04_traces,
            telemetry_debug_enabled,
        };
        #[cfg(unix)]
        let _ = win_remote_config_notification;
        #[cfg(unix)]
        try_c!(blocking::set_connection_config(
            transport,
            instance_id.clone(),
            session_config,
        ));
        #[cfg(windows)]
        try_c!(blocking::set_connection_config(
            transport,
            instance_id.clone(),
            win_remote_config_notification
                .as_ref()
                .map(|notification| notification.inner.target()),
            session_config,
        ));

        MaybeError::None
    }
}

/// Updates the process_tags of the connection.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_set_process_tags(
    transport: &mut Box<SidecarTransport>,
    process_tags: &libdd_types_ffi::Vec<Tag>,
) -> MaybeError {
    try_c!(blocking::set_process_tags(transport, process_tags.to_vec()));

    MaybeError::None
}

/// Records whether `DD_SERVICE` is currently set (per-request mutable; refresh
/// on each RINIT). When `true` the sidecar emits `svc.user:true`; when `false`
/// it falls back to the `svc.auto:<name>` of the connection configuration (if any).
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_set_user_service_defined(
    transport: &mut Box<SidecarTransport>,
    is_user_defined: bool,
) -> MaybeError {
    try_c!(blocking::set_user_service_defined(
        transport,
        is_user_defined
    ));

    MaybeError::None
}

#[repr(C)]
pub struct TracerHeaderTags<'a> {
    pub lang: ffi::CharSlice<'a>,
    pub lang_version: ffi::CharSlice<'a>,
    pub lang_interpreter: ffi::CharSlice<'a>,
    pub lang_vendor: ffi::CharSlice<'a>,
    pub tracer_version: ffi::CharSlice<'a>,
    pub container_id: ffi::CharSlice<'a>,
    pub client_computed_top_level: bool,
    pub client_computed_stats: bool,
}

impl<'a> TryInto<SerializedTracerHeaderTags> for &'a TracerHeaderTags<'a> {
    type Error = std::io::Error;

    fn try_into(self) -> Result<SerializedTracerHeaderTags, Self::Error> {
        let tags = libdd_trace_utils::trace_utils::TracerHeaderTags {
            lang: &self.lang.to_utf8_lossy(),
            lang_version: &self.lang_version.to_utf8_lossy(),
            lang_interpreter: &self.lang_interpreter.to_utf8_lossy(),
            lang_vendor: &self.lang_vendor.to_utf8_lossy(),
            tracer_version: &self.tracer_version.to_utf8_lossy(),
            container_id: &self.container_id.to_utf8_lossy(),
            generic: libdd_trace_utils::trace_utils::TracerGenericTags {
                client_computed_top_level: self.client_computed_top_level,
                client_computed_stats: self.client_computed_stats,
                ..Default::default()
            },
        };

        tags.try_into().map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Failed to convert TracerHeaderTags to SerializedTracerHeaderTags",
            )
        })
    }
}

fn char_slice_to_string(slice: CharSlice) -> Result<String, String> {
    slice
        .try_to_string()
        .map_err(|e| format!("Failed to convert CharSlice to String: {e}"))
}

/// Sends a trace to the sidecar via shared memory.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_send_trace_v04_shm(
    transport: &mut Box<SidecarTransport>,
    shm_handle: Box<ShmHandle>,
    len: usize,
    tracer_header_tags: &TracerHeaderTags,
) -> MaybeError {
    let tracer_header_tags = try_c!(tracer_header_tags.try_into());

    try_c!(blocking::send_trace_v04_shm(
        transport,
        *shm_handle,
        len,
        tracer_header_tags,
    ));

    MaybeError::None
}

/// Sends a trace as bytes to the sidecar.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_send_trace_v04_bytes(
    transport: &mut Box<SidecarTransport>,
    data: ffi::CharSlice,
    tracer_header_tags: &TracerHeaderTags,
) -> MaybeError {
    let tracer_header_tags = try_c!(tracer_header_tags.try_into());

    try_c!(blocking::send_trace_v04_bytes(
        transport,
        data.as_bytes().to_vec(),
        tracer_header_tags,
    ));

    MaybeError::None
}

/// Sends a V1-encoded trace to the sidecar via shared memory. The sidecar decodes the V1
/// `TracerPayload`, can inspect it, and re-encodes it as V1 msgpack on the way to the agent's
/// `/v1.0/traces` endpoint.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_send_trace_v1_shm(
    transport: &mut Box<SidecarTransport>,
    shm_handle: Box<ShmHandle>,
    len: usize,
    tracer_header_tags: &TracerHeaderTags,
) -> MaybeError {
    let generic = TracerGenericTags {
        client_computed_top_level: tracer_header_tags.client_computed_top_level,
        client_computed_stats: tracer_header_tags.client_computed_stats,
        ..Default::default()
    };

    try_c!(blocking::send_trace_v1_shm(
        transport,
        *shm_handle,
        len,
        generic,
        tracer_header_tags
            .lang_interpreter
            .to_utf8_lossy()
            .into_owned(),
        tracer_header_tags.lang_vendor.to_utf8_lossy().into_owned(),
    ));

    MaybeError::None
}

/// Sends a V1-encoded trace as bytes to the sidecar. The sidecar decodes the V1 `TracerPayload`,
/// can inspect it, and re-encodes it as V1 msgpack on the way to the agent's `/v1.0/traces`
/// endpoint.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_send_trace_v1_bytes(
    transport: &mut Box<SidecarTransport>,
    data: ffi::CharSlice,
    tracer_header_tags: &TracerHeaderTags,
) -> MaybeError {
    let generic = TracerGenericTags {
        client_computed_top_level: tracer_header_tags.client_computed_top_level,
        client_computed_stats: tracer_header_tags.client_computed_stats,
        ..Default::default()
    };

    try_c!(blocking::send_trace_v1_bytes(
        transport,
        data.as_bytes().to_vec(),
        generic,
        tracer_header_tags
            .lang_interpreter
            .to_utf8_lossy()
            .into_owned(),
        tracer_header_tags.lang_vendor.to_utf8_lossy().into_owned(),
    ));

    MaybeError::None
}

#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
#[allow(improper_ctypes_definitions)] // DebuggerPayload is just a pointer, we hide its internals
pub unsafe extern "C" fn ddog_sidecar_send_debugger_data(
    transport: &mut Box<SidecarTransport>,
    payloads: Vec<DebuggerPayload>,
) -> MaybeError {
    if payloads.is_empty() {
        return MaybeError::None;
    }

    try_c!(blocking::send_debugger_data_shm_vec(transport, payloads));

    MaybeError::None
}

#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
#[allow(improper_ctypes_definitions)] // DebuggerPayload is just a pointer, we hide its internals
pub unsafe extern "C" fn ddog_sidecar_send_debugger_datum(
    transport: &mut Box<SidecarTransport>,
    payload: Box<DebuggerPayload>,
) -> MaybeError {
    unsafe { ddog_sidecar_send_debugger_data(transport, vec![*payload]) }
}

#[repr(C)]
/// C representation of the context attached to Feature Flags telemetry.
pub struct FfeTelemetryContext<'a> {
    pub service: CharSlice<'a>,
    pub env: CharSlice<'a>,
    pub version: CharSlice<'a>,
}

/// Controls whether an EVP client stays fixed to the Agent or opts into local
/// discovery and direct-intake fallback.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EvpTransportMode {
    AgentOnly,
    PreferLocalThenDirect,
}

/// Logical tracer identity attached to EVP requests.
///
/// Both fields must be non-empty, valid HTTP header values no longer than 256
/// bytes. This identifies the producing SDK, not the sidecar transport.
#[repr(C)]
pub struct EvpProducerIdentity<'a> {
    pub origin: CharSlice<'a>,
    pub version: CharSlice<'a>,
}

/// Configure one shared EVP intake target in this connection's sidecar session.
/// `AgentOnly` preserves the historical fixed EVP v2 route.
/// `PreferLocalThenDirect` explicitly opts the client into local discovery and
/// authenticated direct fallback.
///
/// Call after setting the connection configuration. Other intake targets are
/// unaffected. Identical configuration preserves routing and deduplication
/// state; changed configuration replaces this target's transport. The client
/// retains the latest configuration per target across sidecar reconnects and
/// forks. Each new connection or forked instance starts with fresh route state.
///
/// # Safety
/// `direct_endpoint` must be null or point to a valid `Endpoint`, and all
/// string slices must remain valid for the duration of this call.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_session_set_evp_transport(
    transport: &mut Box<SidecarTransport>,
    mode: EvpTransportMode,
    agent_endpoint: &Endpoint,
    direct_endpoint: *const Endpoint,
    intake_subdomain: CharSlice<'_>,
    producer: &EvpProducerIdentity<'_>,
) -> MaybeError {
    let mode = match mode {
        EvpTransportMode::AgentOnly => SidecarEvpTransportMode::AgentOnly,
        EvpTransportMode::PreferLocalThenDirect => SidecarEvpTransportMode::PreferLocalThenDirect,
    };
    let direct_endpoint = match mode {
        SidecarEvpTransportMode::AgentOnly => None,
        SidecarEvpTransportMode::PreferLocalThenDirect => {
            // SAFETY: The public FFI function requires a null pointer or a
            // valid Endpoint for the duration of the call.
            unsafe { direct_endpoint.as_ref() }.cloned()
        }
    };
    let transport_config = EvpTransportConfig {
        mode,
        agent_endpoint: agent_endpoint.clone(),
        direct_endpoint,
        intake_subdomain: try_c!(char_slice_to_string(intake_subdomain)),
    };
    let producer = try_c!(evp_producer_identity_from_ffi(producer));
    // try_c! uses Debug; keep actionable Display text at the C boundary while
    // Rust callers retain the structured configuration error.
    let config = try_c!(
        EvpTransportConfigWithIdentity::new(transport_config, producer)
            .map_err(|error| error.to_string())
    );
    try_c!(blocking::set_session_evp_transport(transport, config));
    MaybeError::None
}

#[repr(C)]
/// C representation of a Feature Flags exposure event.
pub struct FfeExposure<'a> {
    pub timestamp_ms: u64,
    pub flag_key: CharSlice<'a>,
    pub subject_id: CharSlice<'a>,
    /// UTF-8 JSON object. Empty, invalid, or non-object JSON is serialized as
    /// an empty subject attribute object.
    pub subject_attributes_json: CharSlice<'a>,
    pub allocation_key: CharSlice<'a>,
    pub variant: CharSlice<'a>,
    pub serial_id: i32,
    pub has_serial_id: bool,
    /// UTF-8 JSON object of the split features routed to exposures, mapping a
    /// key to a string, number or boolean. Empty, invalid or non-object input
    /// means no features and never rejects the exposure. Input larger than one
    /// IPC packet is ignored. Not part of deduplication.
    pub features_json: CharSlice<'a>,
}

#[repr(C)]
/// C representation of a Feature Flags evaluation metric.
pub struct FfeEvaluationMetric<'a> {
    pub flag_key: CharSlice<'a>,
    pub variant: CharSlice<'a>,
    pub reason: CharSlice<'a>,
    pub error_type: CharSlice<'a>,
    pub allocation_key: CharSlice<'a>,
}

#[repr(C)]
/// C representation of a Feature Flags evaluation event.
pub struct FfeFlagEvaluation<'a> {
    pub timestamp_ms: i64,
    pub flag_key: CharSlice<'a>,
    pub first_evaluation_ms: i64,
    pub last_evaluation_ms: i64,
    pub evaluation_count: u64,
    pub variant: CharSlice<'a>,
    pub allocation_key: CharSlice<'a>,
    pub targeting_rule_key: CharSlice<'a>,
    pub targeting_key: CharSlice<'a>,
    /// UTF-8 JSON object, ignored without consent. Empty, invalid, or non-object
    /// JSON is omitted without rejecting the evaluation. Retained context has
    /// at most 256 leaves, 256-character keys/strings, 256 entries per container,
    /// and depth four. Legacy JSON parsing is not a bounded-cost producer API.
    pub evaluation_context_json: CharSlice<'a>,
    pub error_message: CharSlice<'a>,
    pub runtime_default_used: bool,
    /// Consent captured from the configuration used for this evaluation.
    pub observe_full_evaluation_data: bool,
    /// UTF-8 JSON object of the split features routed to evaluation counts,
    /// mapping a key to a string, number or boolean. Rows with different
    /// features are counted separately. Kept regardless of consent. Empty,
    /// invalid or non-object input means no features and never rejects the
    /// evaluation. Input larger than one IPC packet is ignored.
    pub features_json: CharSlice<'a>,
}

/// Versioned flag-evaluation input carrying feature flag environment identity.
///
/// The original `FfeFlagEvaluation` remains unchanged so binaries built against older headers
/// can continue calling the original submission functions safely.
#[repr(C)]
pub struct FfeFlagEvaluationV2<'a> {
    /// The original event. Append new fields to this struct, never to the embedded
    /// `FfeFlagEvaluation`; use headers and library from the same build.
    pub event: FfeFlagEvaluation<'a>,
    /// Stable ID captured from the configuration used for this evaluation. Empty for legacy
    /// configurations or when no configuration was evaluated.
    pub environment_id: CharSlice<'a>,
    /// Name captured from the same configuration as `environment_id`.
    pub environment_name: CharSlice<'a>,
}

/// Send structured Feature Flags exposure events to the sidecar. The sidecar owns
/// route selection, deduplication, JSON serialization, and EVP delivery. This
/// function is caller-driven; shared libdatadog evaluator calls do not log unless
/// an SDK explicitly sends this action.
///
/// Submission is non-blocking and best-effort. Success means the batch was
/// converted and handed to the transport, not that the sidecar accepted it.
/// The batch is sent as one IPC request, through shared memory when it exceeds
/// the socket buffer. It is dropped without an error when the whole encoded
/// request exceeds `max_message_size()` (4 MiB by default), when the sender
/// sheds load, or when the socket is full or the connection is closed.
///
/// # Safety
/// All slices must reference valid memory under the CharSlice contract. The
/// context and the required exposure fields must be UTF-8. Invalid
/// `features_json` is allowed and only omits the features. Empty `exposures`
/// is a no-op.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_send_ffe_exposure_batch(
    transport: &mut Box<SidecarTransport>,
    context: &FfeTelemetryContext<'_>,
    exposures: Slice<FfeExposure<'_>>,
) -> MaybeError {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        ddog_sidecar_send_ffe_exposure_batch_impl(transport, context, exposures)
    }))
    .unwrap_or_else(|panic| {
        MaybeError::Some(libdd_types_ffi::utils::handle_panic_error(
            panic,
            "ddog_sidecar_send_ffe_exposure_batch",
        ))
    })
}

fn ddog_sidecar_send_ffe_exposure_batch_impl(
    transport: &mut Box<SidecarTransport>,
    context: &FfeTelemetryContext<'_>,
    exposures: Slice<FfeExposure<'_>>,
) -> MaybeError {
    let exposures = try_c!(
        exposures
            .try_as_slice()
            .map_err(|e| format!("Invalid exposure slice: {e}"))
    );

    if exposures.is_empty() {
        return MaybeError::None;
    }

    let context = try_c!(ffe_context_from_ffi(context));
    let exposures = try_c!(
        exposures
            .iter()
            .map(ffe_exposure_from_ffi)
            .collect::<Result<Vec<_>, _>>()
    );

    if exposures.is_empty() {
        return MaybeError::None;
    }

    try_c!(blocking::enqueue_actions(
        transport,
        vec![SidecarAction::FfeExposureBatch(SidecarFfeExposureBatch {
            context,
            exposures,
        })],
    ));
    MaybeError::None
}

/// Send structured Feature Flags evaluation events to the sidecar. The sidecar owns
/// route selection, JSON serialization, and EVP delivery. This function is
/// caller-driven; callers must aggregate and bound event cardinality before passing
/// a batch. Submission is non-blocking and best-effort, with the same size
/// limit and silent drops as `ddog_sidecar_send_ffe_exposure_batch`.
///
/// When all batch `context` fields (service, env and version) are empty, the sidecar
/// fills them from the application set on this transport with
/// `ddog_sidecar_set_application`. If no application is set or any of its identity
/// fields exceeds 256 characters, the batch context stays empty. Explicit batch
/// context is preserved.
///
/// # Safety
/// All slices must reference valid memory under the CharSlice contract. Context
/// metadata and flag keys must be UTF-8. Malformed optional variant, allocation,
/// rule, targeting, context and `features_json` text is omitted; malformed error
/// text becomes GENERAL.
/// A null/zero targeting slice means missing; a non-null empty slice means empty.
/// Empty `flag_evaluations` is a no-op. Use headers and library from the same build.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_send_ffe_flag_evaluation_batch(
    transport: &mut Box<SidecarTransport>,
    context: &FfeTelemetryContext<'_>,
    flag_evaluations: Slice<FfeFlagEvaluation<'_>>,
) -> MaybeError {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        ddog_sidecar_send_ffe_flag_evaluation_batch_impl(transport, context, flag_evaluations)
    }))
    .unwrap_or_else(|panic| {
        MaybeError::Some(libdd_types_ffi::utils::handle_panic_error(
            panic,
            "ddog_sidecar_send_ffe_flag_evaluation_batch",
        ))
    })
}

fn ddog_sidecar_send_ffe_flag_evaluation_batch_impl(
    transport: &mut Box<SidecarTransport>,
    context: &FfeTelemetryContext<'_>,
    flag_evaluations: Slice<FfeFlagEvaluation<'_>>,
) -> MaybeError {
    let flag_evaluations = try_c!(
        flag_evaluations
            .try_as_slice()
            .map_err(|e| format!("Invalid flag evaluation slice: {e}"))
    );

    if flag_evaluations.is_empty() {
        return MaybeError::None;
    }

    let context = try_c!(ffe_context_from_ffi(context));
    let flag_evaluations = try_c!(
        flag_evaluations
            .iter()
            .map(|event| ffe_flag_evaluation_from_ffi_v2(event, &context.service))
            .collect::<Result<Vec<_>, _>>()
    );

    if flag_evaluations.is_empty() {
        return MaybeError::None;
    }

    try_c!(blocking::enqueue_actions(
        transport,
        vec![SidecarAction::FfeFlagEvaluationBatch(
            SidecarFfeFlagEvaluationBatch {
                context,
                flag_evaluations,
            }
        )],
    ));
    MaybeError::None
}

/// Send flag-evaluation events with evaluation-time feature flag environment identity.
///
/// This versioned entry point leaves the original event ABI unchanged. Identity belongs to each
/// event so buffered evaluations from different configurations cannot be relabeled or coalesced.
/// Submission and safety requirements otherwise match
/// `ddog_sidecar_send_ffe_flag_evaluation_batch`.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
// allow(ffi-panic-boundary): datadog-sidecar-ffi is always built with panic=abort.
pub unsafe extern "C" fn ddog_sidecar_send_ffe_flag_evaluation_batch_v2(
    transport: &mut Box<SidecarTransport>,
    context: &FfeTelemetryContext<'_>,
    flag_evaluations: Slice<FfeFlagEvaluationV2<'_>>,
) -> MaybeError {
    ddog_sidecar_send_ffe_flag_evaluation_batch_v2_impl(transport, context, flag_evaluations)
}

fn ddog_sidecar_send_ffe_flag_evaluation_batch_v2_impl(
    transport: &mut Box<SidecarTransport>,
    context: &FfeTelemetryContext<'_>,
    flag_evaluations: Slice<FfeFlagEvaluationV2<'_>>,
) -> MaybeError {
    let flag_evaluations = try_c!(
        flag_evaluations
            .try_as_slice()
            .map_err(|e| format!("Invalid flag evaluation v2 slice: {e}"))
    );
    if flag_evaluations.is_empty() {
        return MaybeError::None;
    }

    let context = try_c!(ffe_context_from_ffi(context));
    let flag_evaluations = try_c!(
        flag_evaluations
            .iter()
            .map(|event| {
                ffe_flag_evaluation_from_ffi_with_environment(
                    &event.event,
                    &context.service,
                    Some((event.environment_id, event.environment_name)),
                )
            })
            .collect::<Result<Vec<_>, _>>()
    );

    try_c!(blocking::enqueue_actions(
        transport,
        vec![SidecarAction::FfeFlagEvaluationBatch(
            SidecarFfeFlagEvaluationBatch {
                context,
                flag_evaluations,
            }
        )],
    ));
    MaybeError::None
}

/// Send structured Feature Flags evaluation metric events to the sidecar. The sidecar
/// owns aggregation, OTLP/protobuf serialization, and OTLP HTTP delivery. This
/// function is caller-driven so SDKs with existing host-language hooks can
/// safely coexist until they explicitly migrate.
///
/// # Safety
/// `context` and every element in `metrics` must contain valid UTF-8
/// `CharSlice` values. Empty `metrics` is a no-op.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_send_ffe_evaluation_metrics(
    transport: &mut Box<SidecarTransport>,
    context: &FfeTelemetryContext<'_>,
    metrics: Slice<FfeEvaluationMetric<'_>>,
) -> MaybeError {
    if metrics.is_empty() {
        return MaybeError::None;
    }

    let context = try_c!(ffe_context_from_ffi(context));
    let metrics = try_c!(
        metrics
            .try_as_slice()
            .map_err(|e| format!("Invalid metric slice: {e}"))
            .and_then(|metrics| metrics
                .iter()
                .map(ffe_metric_from_ffi)
                .collect::<Result<Vec<_>, _>>())
    );

    if metrics.is_empty() {
        return MaybeError::None;
    }

    try_c!(blocking::enqueue_actions(
        transport,
        vec![SidecarAction::FfeEvaluationMetrics { context, metrics }],
    ));
    MaybeError::None
}

fn ffe_context_from_ffi(
    context: &FfeTelemetryContext<'_>,
) -> Result<SidecarFfeTelemetryContext, String> {
    Ok(SidecarFfeTelemetryContext {
        service: char_slice_to_string(context.service)?,
        env: char_slice_to_string(context.env)?,
        version: char_slice_to_string(context.version)?,
    })
}

fn evp_producer_identity_from_ffi(
    producer: &EvpProducerIdentity<'_>,
) -> Result<SidecarEvpProducerIdentity, String> {
    let origin = char_slice_to_string(producer.origin)?;
    let version = char_slice_to_string(producer.version)?;
    SidecarEvpProducerIdentity::new(origin, version).map_err(|error| error.to_string())
}

fn ffe_exposure_from_ffi(exposure: &FfeExposure<'_>) -> Result<SidecarFfeExposure, String> {
    Ok(SidecarFfeExposure {
        timestamp_ms: exposure.timestamp_ms,
        flag_key: char_slice_to_string(exposure.flag_key)?,
        subject_id: char_slice_to_string(exposure.subject_id)?,
        subject_attributes_json: char_slice_to_string(exposure.subject_attributes_json)?,
        allocation_key: char_slice_to_string(exposure.allocation_key)?,
        variant: char_slice_to_string(exposure.variant)?,
        serial_id: exposure.has_serial_id.then_some(exposure.serial_id),
        features_json: ffi_features(exposure.features_json).unwrap_or_default(),
    })
}

// Malformed input must not grow the IPC request past the packet limit, which
// drops the whole batch; only the bounded canonical object crosses IPC.
fn ffi_features(features_json: CharSlice) -> Option<String> {
    if features_json.is_empty() || features_json.len() > libdd_ipc::max_message_size() {
        return None;
    }
    canonical_features_json(features_json.try_to_utf8().ok()?)
}

#[cfg(test)]
fn ffe_flag_evaluation_from_ffi(
    event: &FfeFlagEvaluation<'_>,
    service: &str,
) -> Result<SidecarFfeFlagEvaluationEvent, String> {
    ffe_flag_evaluation_from_ffi_v2(event, service).map(|event| event.event)
}

fn ffe_flag_evaluation_from_ffi_v2(
    event: &FfeFlagEvaluation<'_>,
    service: &str,
) -> Result<SidecarFfeFlagEvaluationEventV2, String> {
    ffe_flag_evaluation_from_ffi_with_environment(event, service, None)
}

fn ffe_flag_evaluation_from_ffi_with_environment(
    event: &FfeFlagEvaluation<'_>,
    service: &str,
    environment: Option<(CharSlice<'_>, CharSlice<'_>)>,
) -> Result<SidecarFfeFlagEvaluationEventV2, String> {
    let environment = environment.and_then(|(id, name)| {
        let id = optional_string_if_valid_utf8(id).unwrap_or_default();
        let name = optional_string_if_valid_utf8(name).unwrap_or_default();
        (!id.is_empty() || !name.is_empty()).then_some(FlagEvaluationEnvironment { id, name })
    });
    let mut field_omissions = FieldOmissions::default();
    let raw_evaluation =
        if event.observe_full_evaluation_data && !event.evaluation_context_json.is_empty() {
            match event.evaluation_context_json.try_to_utf8() {
                Ok(raw) => Some(raw),
                Err(_) => {
                    field_omissions.record_context(ContextTruncationReason::SnapshotError);
                    None
                }
            }
        } else {
            None
        };
    let targeting_key = if event.targeting_key.as_raw_parts().0.is_null() {
        None
    } else {
        match event.targeting_key.try_to_utf8() {
            Ok(key) => Some(key.to_owned()),
            Err(_) => {
                field_omissions.targeting_key_invalid = true;
                None
            }
        }
    };
    let dd = (!service.is_empty()).then(|| ContextDD {
        service: service.to_owned(),
    });
    let context = if raw_evaluation.is_some() || dd.is_some() {
        Some(FlagEvalEventContext {
            evaluation: raw_evaluation
                .and_then(|raw| prune_context_json(raw, &mut field_omissions)),
            dd,
        })
    } else {
        None
    };

    // Build the event from borrowed input, storing only the pruned context.
    // Aggregation and output still apply their independent privacy checks.
    Ok(SidecarFfeFlagEvaluationEventV2 {
        environment,
        event: SidecarFfeFlagEvaluationEvent {
            timestamp: event.timestamp_ms,
            flag: FlagKey {
                key: char_slice_to_string(event.flag_key)?,
            },
            first_evaluation: event.first_evaluation_ms,
            last_evaluation: event.last_evaluation_ms,
            evaluation_count: event.evaluation_count,
            variant: optional_string_if_valid_utf8(event.variant).map(|key| VariantKey { key }),
            allocation: optional_string_if_valid_utf8(event.allocation_key)
                .map(|key| AllocationKey { key }),
            targeting_rule: optional_string_if_valid_utf8(event.targeting_rule_key)
                .map(|key| TargetingRuleKey { key }),
            targeting_key,
            context,
            error: if event.error_message.is_empty() {
                None
            } else {
                EvalError::from_message(event.error_message.try_to_utf8().unwrap_or("GENERAL"))
            },
            runtime_default_used: event.runtime_default_used,
            features: ffi_features(event.features_json),
            observe_full_evaluation_data: event.observe_full_evaluation_data,
            is_degraded: false,
            field_omissions,
        },
    })
}

fn ffe_metric_from_ffi(
    metric: &FfeEvaluationMetric<'_>,
) -> Result<SidecarFfeEvaluationMetric, String> {
    Ok(SidecarFfeEvaluationMetric {
        flag_key: char_slice_to_string(metric.flag_key)?,
        variant: char_slice_to_string(metric.variant)?,
        reason: char_slice_to_string(metric.reason)?,
        error_type: optional_string(metric.error_type)?,
        allocation_key: optional_string(metric.allocation_key)?,
    })
}

// Omit empty or invalid UTF-8 flagevaluation dimensions, keeping the event and
// healthy batch siblings. Unlike optional_string, conversion errors are discarded.
fn optional_string_if_valid_utf8(slice: CharSlice) -> Option<String> {
    optional_string(slice).ok().flatten()
}

// Empty means absent; invalid UTF-8 is an error. Preserve the existing metrics
// path's error handling rather than silently omitting malformed metric fields.
fn optional_string(slice: CharSlice) -> Result<Option<String>, String> {
    if slice.is_empty() {
        Ok(None)
    } else {
        char_slice_to_string(slice).map(Some)
    }
}

#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
#[allow(improper_ctypes_definitions)] // DebuggerPayload is just a pointer, we hide its internals
pub unsafe extern "C" fn ddog_sidecar_send_debugger_diagnostics(
    transport: &mut Box<SidecarTransport>,
    diagnostics_payload: DebuggerPayload,
) -> MaybeError {
    try_c!(blocking::send_debugger_diagnostics(
        transport,
        diagnostics_payload,
    ));

    MaybeError::None
}

/// Sets the application of the request currently processed on this connection. Unchanged
/// applications are not resent.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_set_application(
    transport: &mut Box<SidecarTransport>,
    service_name: ffi::CharSlice,
    env_name: ffi::CharSlice,
    app_version: ffi::CharSlice,
    global_tags: &libdd_types_ffi::Vec<Tag>,
    dynamic_instrumentation_state: DynamicInstrumentationConfigState,
    remote_config_generation: u64,
) -> MaybeError {
    try_c!(blocking::set_application(
        transport,
        Some(ApplicationConfig {
            service_name: service_name.to_utf8_lossy().into(),
            env_name: env_name.to_utf8_lossy().into(),
            app_version: app_version.to_utf8_lossy().into(),
            global_tags: global_tags.to_vec(),
            dynamic_instrumentation_state,
        }),
        remote_config_generation,
    ));

    MaybeError::None
}

/// Updates the dynamic instrumentation state of the current application.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_set_request_config(
    transport: &mut Box<SidecarTransport>,
    dynamic_instrumentation_state: DynamicInstrumentationConfigState,
) -> MaybeError {
    try_c!(blocking::set_dynamic_instrumentation_state(
        transport,
        dynamic_instrumentation_state,
    ));

    MaybeError::None
}

/// Dumps the current state of the sidecar.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_dump(
    transport: &mut Box<SidecarTransport>,
) -> ffi::CharSlice<'_> {
    unsafe {
        let str = match blocking::dump(transport) {
            Ok(dump) => dump,
            Err(e) => format!("{e:?}"),
        };
        let size = str.len();
        let malloced = libc::malloc(size) as *mut u8;
        let buf = slice::from_raw_parts_mut(malloced, size);
        buf.copy_from_slice(str.as_bytes());
        ffi::CharSlice::from_raw_parts(malloced as *mut c_char, size)
    }
}

/// Retrieves the current statistics of the sidecar.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_stats(
    transport: &mut Box<SidecarTransport>,
) -> ffi::CharSlice<'_> {
    unsafe {
        let str = match blocking::stats(transport) {
            Ok(stats) => stats,
            Err(e) => format!("{e:?}"),
        };
        let size = str.len();
        let malloced = libc::malloc(size) as *mut u8;
        let buf = slice::from_raw_parts_mut(malloced, size);
        buf.copy_from_slice(str.as_bytes());
        ffi::CharSlice::from_raw_parts(malloced as *mut c_char, size)
    }
}

/// Send a DogStatsD "count" metric.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_dogstatsd_count(
    transport: &mut Box<SidecarTransport>,
    metric: ffi::CharSlice,
    value: i64,
    tags: Option<&libdd_types_ffi::Vec<Tag>>,
) -> MaybeError {
    try_c!(blocking::send_dogstatsd_actions(
        transport,
        vec![DogStatsDActionOwned::Count(
            metric.to_utf8_lossy().into_owned(),
            value,
            tags.map(|tags| tags.iter().cloned().collect())
                .unwrap_or_default()
        ),],
    ));

    MaybeError::None
}

/// Send a DogStatsD "distribution" metric.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_dogstatsd_distribution(
    transport: &mut Box<SidecarTransport>,
    metric: ffi::CharSlice,
    value: f64,
    tags: Option<&libdd_types_ffi::Vec<Tag>>,
) -> MaybeError {
    try_c!(blocking::send_dogstatsd_actions(
        transport,
        vec![DogStatsDActionOwned::Distribution(
            metric.to_utf8_lossy().into_owned(),
            value,
            tags.map(|tags| tags.iter().cloned().collect())
                .unwrap_or_default()
        ),],
    ));

    MaybeError::None
}

/// Send a DogStatsD "gauge" metric.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_dogstatsd_gauge(
    transport: &mut Box<SidecarTransport>,
    metric: ffi::CharSlice,
    value: f64,
    tags: Option<&libdd_types_ffi::Vec<Tag>>,
) -> MaybeError {
    try_c!(blocking::send_dogstatsd_actions(
        transport,
        vec![DogStatsDActionOwned::Gauge(
            metric.to_utf8_lossy().into_owned(),
            value,
            tags.map(|tags| tags.iter().cloned().collect())
                .unwrap_or_default()
        ),],
    ));

    MaybeError::None
}

/// Send a DogStatsD "histogram" metric.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_dogstatsd_histogram(
    transport: &mut Box<SidecarTransport>,
    metric: ffi::CharSlice,
    value: f64,
    tags: Option<&libdd_types_ffi::Vec<Tag>>,
) -> MaybeError {
    try_c!(blocking::send_dogstatsd_actions(
        transport,
        vec![DogStatsDActionOwned::Histogram(
            metric.to_utf8_lossy().into_owned(),
            value,
            tags.map(|tags| tags.iter().cloned().collect())
                .unwrap_or_default()
        ),],
    ));

    MaybeError::None
}

/// Send a DogStatsD "set" metric.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_dogstatsd_set(
    transport: &mut Box<SidecarTransport>,
    metric: ffi::CharSlice,
    value: i64,
    tags: Option<&libdd_types_ffi::Vec<Tag>>,
) -> MaybeError {
    try_c!(blocking::send_dogstatsd_actions(
        transport,
        vec![DogStatsDActionOwned::Set(
            metric.to_utf8_lossy().into_owned(),
            value,
            tags.map(|tags| tags.iter().cloned().collect())
                .unwrap_or_default()
        ),],
    ));

    MaybeError::None
}

/// Sets x-datadog-test-session-token on all requests of this connection.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_set_test_session_token(
    transport: &mut Box<SidecarTransport>,
    token: ffi::CharSlice,
) -> MaybeError {
    try_c!(blocking::set_test_session_token(
        transport,
        token.to_utf8_lossy().into_owned(),
    ));

    MaybeError::None
}

/// This function creates a new transport using the provided callback function when the current
/// transport is closed.
///
/// # Arguments
///
/// * `transport` - The transport used for communication.
/// * `factory` - A C function that must return a pointer to "ddog_SidecarTransport"
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub extern "C" fn ddog_sidecar_reconnect(
    transport: &mut Box<SidecarTransport>,
    factory: unsafe extern "C" fn() -> Option<Box<SidecarTransport>>,
) {
    transport.reconnect(|| unsafe { factory() });
}

/// Continues on the connection of `connection` as another instance, keeping the state of
/// `transport`. A fork child must do so with the transport it inherited: that connection still
/// works, so `ddog_sidecar_reconnect` would keep it, but it belongs to the parent.
///
/// # Arguments
///
/// * `transport` - The inherited transport, whose connection is not used anymore.
/// * `connection` - A new transport of the child, without configuration.
/// * `instance_id` - The instance id of the child.
/// * `remote_config_generation` - The remote config generation last read by the child.
#[unsafe(no_mangle)]
pub extern "C" fn ddog_sidecar_transport_replace_connection_as(
    transport: &mut Box<SidecarTransport>,
    connection: Box<SidecarTransport>,
    instance_id: &InstanceId,
    remote_config_generation: u64,
) {
    transport.replace_connection_as(connection, instance_id.clone(), remote_config_generation);
}

/// Closes the sockets of a transport inherited by a fork child from a thread which did not
/// survive the fork, so that the sidecar drops the state of that thread.
///
/// # Safety
///
/// The transport must never be used or dropped afterwards, but leaked: the thread may have been
/// in the middle of changing it, and its fd numbers may get reused.
#[cfg(unix)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_sidecar_transport_close_inherited_fds(
    transport: &mut Box<SidecarTransport>,
) {
    unsafe { transport.close_inherited_fds() }
}

/// Gets an agent info reader.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_get_agent_info_reader(endpoint: &Endpoint) -> Box<AgentInfoReader> {
    Box::new(AgentInfoReader::new(endpoint))
}

/// Gets the current agent info environment (or empty if not existing)
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_get_agent_info_env<'a>(
    reader: &'a mut AgentInfoReader,
    changed: &mut bool,
) -> ffi::CharSlice<'a> {
    let (has_changed, info) = reader.read();
    *changed = has_changed;
    let config = if let Some(info) = info {
        info.config.as_ref()
    } else {
        None
    };
    config
        .and_then(|c| c.default_env.as_ref())
        .map(|s| ffi::CharSlice::from(s.as_str()))
        .unwrap_or(ffi::CharSlice::empty())
}

/// Gets the container tags hash from agent info (or empty if not existing)
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_get_agent_info_container_tags_hash<'a>(
    reader: &'a mut AgentInfoReader,
    changed: &mut bool,
) -> ffi::CharSlice<'a> {
    let (has_changed, info) = reader.read();
    *changed = has_changed;

    info.as_ref()
        .and_then(|i| i.container_tags_hash.as_ref())
        .map(|s| ffi::CharSlice::from(s.as_str()))
        .unwrap_or(ffi::CharSlice::empty())
}

#[macro_export]
macro_rules! check {
    ($failable:expr, $msg:expr) => {
        match $failable {
            Ok(o) => o,
            Err(e) => {
                tracing::error!("{}: {}", $msg, e);
                return;
            }
        }
    };
}

#[repr(C)]
#[derive()]
pub struct SenderParameters {
    pub tracer_headers_tags: TracerHeaderTags<'static>,
    pub transport: Box<SidecarTransport>,
    pub limit: usize,
    pub n_requests: i64,
    pub buffer_size: i64,
    pub url: CharSlice<'static>,
}

/// Payload-level tracer metadata for the V1 send path not already carried by the sender's
/// `tracer_headers_tags` (lang, tracer_version, container_id live there and are routed from there).
#[repr(C)]
pub struct TracerMetadataV1 {
    pub runtime_id: CharSlice<'static>,
}

#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_send_traces_to_sidecar(
    traces: &mut TracesBytes,
    parameters: &mut SenderParameters,
) {
    unsafe {
        let size: usize = traces.iter().map(|trace| trace.len()).sum();

        // Check connection to the sidecar
        if parameters.transport.is_closed() {
            tracing::info!(
                "Skipping flushing traces of size {} as connection to sidecar failed",
                size
            );
            return;
        }

        // Create and map shared memory
        let shm = check!(
            ShmHandle::new(parameters.limit),
            "Failed to create shared memory"
        );

        let mut mapped_shm = check!(shm.clone().map(), "Failed to map shared memory");

        for chunk in traces.iter_mut() {
            for span in chunk.iter_mut() {
                span.dedup();
            }
        }

        // Write traces to the shared memory
        let mut shm_slice = mapped_shm.as_slice_mut();
        let shm_slice_len = shm_slice.len();
        let written = match msgpack_encoder::v04::write_to_slice_from_v04(&mut shm_slice, traces) {
            Ok(()) => shm_slice_len - shm_slice.len(),
            Err(_) => {
                tracing::error!("Failed serializing the traces");
                return;
            }
        };

        // Send traces to the sidecar via the shared memory handler: it charges the length sent
        // to its budget of received payloads.
        let send_error = blocking::send_trace_v04_shm(
            &mut parameters.transport,
            shm,
            written,
            check!(
                (&parameters.tracer_headers_tags).try_into(),
                "Failed to convert tracer headers tags"
            ),
        );

        // Retry sending traces via bytes if there was an error
        if send_error.is_err() {
            match blocking::send_trace_v04_bytes(
                &mut parameters.transport,
                msgpack_encoder::v04::to_vec_with_capacity_from_v04(traces, written as u32),
                check!(
                    (&parameters.tracer_headers_tags).try_into(),
                    "Failed to convert tracer headers tags"
                ),
            ) {
                Ok(_) => {}
                Err(_) => tracing::debug!(
                    "Failed sending traces via shm to sidecar: {}",
                    send_error.err().unwrap_unchecked().to_string()
                ),
            };
        }

        tracing::event!(target: "info", tracing::Level::INFO, "Flushing trace of size {} to send-queue for {}", size, parameters.url);
        // tracing::info!(
        //     "Flushing traces of size {} to send-queue for {}",
        //     size,
        //     parameters.url
        // );
    }
}

/// V1 counterpart of `ddog_send_traces_to_sidecar`: sends the [`crate::span`] builder's native V1
/// payload to the agent's `/v1.0/traces`. Consumes `builder`. Payload metadata comes at send time
/// from `parameters.tracer_headers_tags` and `metadata`; lang_interpreter/lang_vendor go as
/// headers.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_send_traces_to_sidecar_v1(
    builder: Box<TracerPayloadBytes>,
    parameters: &mut SenderParameters,
    metadata: &TracerMetadataV1,
) {
    let mut payload = *builder;
    // The one dedup of the send path: the builder's maps may hold overwritten keys.
    payload.dedup();
    let size: usize = payload.chunks.iter().map(|c| c.spans.len()).sum();

    // Check connection to the sidecar
    if parameters.transport.is_closed() {
        tracing::info!(
            "Skipping flushing traces of size {} as connection to sidecar failed",
            size
        );
        return;
    }

    let tags = &parameters.tracer_headers_tags;
    populate_payload_metadata(
        &mut payload,
        &tags.container_id.to_utf8_lossy(),
        &tags.lang.to_utf8_lossy(),
        &tags.lang_version.to_utf8_lossy(),
        &tags.tracer_version.to_utf8_lossy(),
        &metadata.runtime_id.to_utf8_lossy(),
    );

    let lang_interpreter = parameters
        .tracer_headers_tags
        .lang_interpreter
        .to_utf8_lossy()
        .into_owned();
    let lang_vendor = parameters
        .tracer_headers_tags
        .lang_vendor
        .to_utf8_lossy()
        .into_owned();

    // Create and map shared memory
    let shm = check!(
        ShmHandle::new(parameters.limit),
        "Failed to create shared memory"
    );

    let mut mapped_shm = check!(shm.clone().map(), "Failed to map shared memory");

    // Write traces to the shared memory as a native V1 payload
    let mut shm_slice = mapped_shm.as_slice_mut();
    let shm_slice_len = shm_slice.len();
    let written = match msgpack_encoder::v1::write_to_slice_from_v1(&mut shm_slice, &payload) {
        Ok(()) => shm_slice_len - shm_slice.len(),
        Err(_) => {
            tracing::error!("Failed serializing the traces");
            return;
        }
    };

    // Send traces to the sidecar via the shared memory handler: it charges the length sent to its
    // budget of received payloads.
    let send_error = blocking::send_trace_v1_shm(
        &mut parameters.transport,
        shm,
        written,
        TracerGenericTags {
            client_computed_top_level: parameters.tracer_headers_tags.client_computed_top_level,
            client_computed_stats: parameters.tracer_headers_tags.client_computed_stats,
            ..Default::default()
        },
        lang_interpreter,
        lang_vendor,
    );

    // Retry sending traces via bytes if there was an error. `lang_interpreter`/`lang_vendor` were
    // moved into the shm send above, so re-derive them here (only on this rare path).
    if send_error.is_err() {
        match blocking::send_trace_v1_bytes(
            &mut parameters.transport,
            msgpack_encoder::v1::to_vec_with_capacity_from_v1(&payload, written as u32),
            TracerGenericTags {
                client_computed_top_level: parameters.tracer_headers_tags.client_computed_top_level,
                client_computed_stats: parameters.tracer_headers_tags.client_computed_stats,
                ..Default::default()
            },
            parameters
                .tracer_headers_tags
                .lang_interpreter
                .to_utf8_lossy()
                .into_owned(),
            parameters
                .tracer_headers_tags
                .lang_vendor
                .to_utf8_lossy()
                .into_owned(),
        ) {
            Ok(_) => {}
            Err(_) => tracing::debug!(
                "Failed sending traces via shm to sidecar: {}",
                unsafe { send_error.err().unwrap_unchecked() }.to_string()
            ),
        };
    }

    tracing::event!(target: "info", tracing::Level::INFO, "Flushing v1 trace of size {} to send-queue for {}", size, parameters.url);
}

/// Downgrades a native V1 builder to the in-memory v0.4 collection for the in-process `coms.c`
/// sender (DD_TRACE_SIDECAR_TRACE_SENDER=0). Consumes `builder`. Returns the collection (not one
/// whole-payload CharSlice) so `auto_flush` can frame each trace individually; a single CharSlice
/// would drop extra traces of a multi-trace payload. Empty collection on error; free with
/// [`crate::span_v04::ddog_free_traces`]. Pass `native_span_events` when the agent info
/// advertises `span_events`; otherwise span events go to the legacy `events` meta JSON.
#[unsafe(no_mangle)]
pub extern "C" fn ddog_downgrade_v1_builder_to_v04_traces(
    builder: Box<TracerPayloadBytes>,
    native_span_events: bool,
) -> Box<TracesBytes> {
    let mut payload = *builder;
    payload.dedup();
    let opts = msgpack_encoder::v04::V1DowngradeOptions { native_span_events };
    let v04_bytes = msgpack_encoder::v04::to_vec_from_v1_with(&payload, opts);
    match libdd_trace_utils::tracer_payload::decode_to_trace_chunks(
        libdd_tinybytes::Bytes::from(v04_bytes),
        libdd_trace_utils::tracer_payload::TraceEncoding::V04,
    ) {
        Ok((libdd_trace_utils::tracer_payload::TraceChunks::V04(traces), _)) => Box::new(traces),
        _ => Box::default(),
    }
}

/// Drops the agent info reader.
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_drop_agent_info_reader(_: Box<AgentInfoReader>) {}

#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_send_garbage(transport: &mut Box<SidecarTransport>) {
    // This shall fail.
    let _ = transport.send_garbage();
}

/// Raw AppSec response returned by the AppSec message functions.
///
/// When `ptr` is non-null, the response must be freed by calling
/// `ddog_sidecar_appsec_response_drop`.
#[cfg(unix)]
#[repr(C)]
pub struct AppsecCResponse {
    pub ptr: *mut u8,
    pub len: usize,
    pub capacity: usize,
    /// If true, the extension session should be disconnected after this response.
    pub disconnect: bool,
}

/// Sends an AppSec message from the PHP extension through the sidecar to the helper's client of
/// this connection. A client_init message, as told by `client_init`, starts a new client.
///
/// The response is allocated by the sidecar and must be freed with
/// `ddog_sidecar_appsec_response_drop` when the caller is done with it.
///
/// Returns a zeroed `ddog_AppsecCResponse` (null ptr) on transport errors.
#[cfg(unix)]
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_sidecar_send_appsec_message(
    transport: &mut Box<SidecarTransport>,
    data: ffi::CharSlice,
    client_init: bool,
) -> AppsecCResponse {
    appsec_c_response(blocking::send_appsec_message(
        transport,
        data.as_bytes(),
        client_init,
    ))
}

/// Sends an AppSec message once, without reconnecting the sidecar on failure.
///
/// The response is allocated by the sidecar and must be freed with
/// `ddog_sidecar_appsec_response_drop` when the caller is done with it.
///
/// Returns a zeroed `ddog_AppsecCResponse` (null ptr) on transport errors.
#[cfg(unix)]
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn datadog_sidecar_send_appsec_message_without_reconnect(
    transport: &mut Box<SidecarTransport>,
    data: ffi::CharSlice,
    client_init: bool,
) -> AppsecCResponse {
    appsec_c_response(blocking::send_appsec_message_without_reconnect(
        transport,
        data.as_bytes(),
        client_init,
    ))
}

#[cfg(unix)]
fn appsec_c_response(response: std::io::Result<(Vec<u8>, bool)>) -> AppsecCResponse {
    match response {
        Ok((bytes, disconnect)) => {
            let mut bytes = std::mem::ManuallyDrop::new(bytes);
            AppsecCResponse {
                ptr: bytes.as_mut_ptr(),
                len: bytes.len(),
                capacity: bytes.capacity(),
                disconnect,
            }
        }
        Err(_) => AppsecCResponse {
            ptr: std::ptr::null_mut(),
            len: 0,
            capacity: 0,
            disconnect: false,
        },
    }
}

/// Frees an `AppsecCResponse` returned by an AppSec message function.
#[cfg(unix)]
#[unsafe(no_mangle)]
pub extern "C" fn ddog_sidecar_appsec_response_drop(response: AppsecCResponse) {
    if !response.ptr.is_null() {
        // SAFETY: ptr/len/capacity were produced by ManuallyDrop<Vec> in
        // an AppSec message function and use the sidecar's allocator.
        unsafe {
            let _ = Vec::from_raw_parts(response.ptr, response.len, response.capacity);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use datadog_sidecar::service::{MAX_CONTEXT_FIELDS, MAX_FIELD_LENGTH};

    fn ffi_producer_identity<'a>(origin: &'a str, version: &'a str) -> EvpProducerIdentity<'a> {
        EvpProducerIdentity {
            origin: CharSlice::from(origin),
            version: CharSlice::from(version),
        }
    }

    #[cfg_attr(
        miri,
        ignore = "pure native-input string validation; no unsafe in path"
    )]
    #[test]
    fn evp_producer_identity_validates_native_input() {
        let identity =
            evp_producer_identity_from_ffi(&ffi_producer_identity("dd-trace-rb", "3.0.0")).unwrap();
        assert_eq!(identity.origin(), "dd-trace-rb");
        assert_eq!(identity.version(), "3.0.0");

        for identity in [
            ffi_producer_identity("", "3.0.0"),
            ffi_producer_identity("dd-trace-rb", " "),
            ffi_producer_identity("invalid\norigin", "3.0.0"),
        ] {
            assert!(evp_producer_identity_from_ffi(&identity).is_err());
        }
    }

    fn ffi_flag_evaluation<'a>(evaluation_context_json: &'a str) -> FfeFlagEvaluation<'a> {
        FfeFlagEvaluation {
            timestamp_ms: 1_700_000_000_000,
            flag_key: CharSlice::from("flag-a"),
            first_evaluation_ms: 1_699_999_000_000,
            last_evaluation_ms: 1_700_000_000_000,
            evaluation_count: 7,
            variant: CharSlice::empty(),
            allocation_key: CharSlice::empty(),
            targeting_rule_key: CharSlice::empty(),
            targeting_key: CharSlice::empty(),
            evaluation_context_json: CharSlice::from(evaluation_context_json),
            error_message: CharSlice::empty(),
            runtime_default_used: false,
            observe_full_evaluation_data: true,
            features_json: CharSlice::empty(),
        }
    }

    /// The sidecar charges a trace payload the length sent with it: that is the length written,
    /// whatever `n_requests`, or payloads a healthy agent would take are rejected.
    #[test]
    #[cfg(unix)]
    #[cfg_attr(miri, ignore)]
    fn trace_payloads_are_sent_with_the_length_written() {
        use crate::span::{ddog_new_chunk, ddog_new_span, ddog_set_span_name, ddog_v1_new_builder};
        use datadog_sidecar::service::sidecar_interface::SidecarInterfaceRequest;
        use libdd_ipc::SeqpacketConn;

        let builder = || {
            let mut builder = ddog_v1_new_builder();
            // Safety: `chunk` and `span` were just returned and nothing was pushed since.
            let chunk = unsafe { &mut *ddog_new_chunk(&mut builder, 0, 1) };
            let span = unsafe { &mut *ddog_new_span(chunk) };
            ddog_set_span_name(span, CharSlice::from("op"));
            builder
        };
        let (conn, peer) = SeqpacketConn::socketpair().unwrap();
        let mut parameters = SenderParameters {
            tracer_headers_tags: TracerHeaderTags {
                lang: CharSlice::from("php"),
                lang_version: CharSlice::empty(),
                lang_interpreter: CharSlice::empty(),
                lang_vendor: CharSlice::empty(),
                tracer_version: CharSlice::empty(),
                container_id: CharSlice::empty(),
                client_computed_top_level: false,
                client_computed_stats: false,
            },
            transport: Box::new(SidecarTransport::from(conn)),
            limit: 1 << 20,
            // A flush every request: the payloads would have been padded to the whole buffer.
            n_requests: 1,
            buffer_size: 2 << 20,
            url: CharSlice::empty(),
        };
        let sent_length = || {
            let mut buf = vec![0; 1 << 16];
            let (received, _) = peer.try_recv_raw(&mut buf).unwrap();
            match libdd_ipc::codec::decode::<SidecarInterfaceRequest>(&buf[..received]).unwrap() {
                SidecarInterfaceRequest::SendTraceV04Shm { len, .. }
                | SidecarInterfaceRequest::SendTraceV1Shm { len, .. } => len,
                other => panic!("not a trace payload: {other:?}"),
            }
        };

        let mut traces = ddog_downgrade_v1_builder_to_v04_traces(builder(), true);
        // Safety: `traces` and `parameters` are live and exclusively borrowed.
        unsafe { ddog_send_traces_to_sidecar(&mut traces, &mut parameters) };
        let written = msgpack_encoder::v04::to_vec_from_v04(&traces).len();
        assert_eq!(sent_length(), written, "v0.4");
        crate::span_v04::ddog_free_traces(traces);

        let metadata = TracerMetadataV1 {
            runtime_id: CharSlice::empty(),
        };
        // Safety: `parameters` is live and exclusively borrowed; the builder is consumed.
        unsafe { ddog_send_traces_to_sidecar_v1(builder(), &mut parameters, &metadata) };
        let sent = sent_length();
        assert!(sent < 1 << 10, "V1: {sent} bytes sent for one span");
    }

    #[test]
    fn downgrade_v1_builder_to_v04_traces_preserves_all_traces() {
        use crate::span::{
            ddog_new_chunk, ddog_new_span, ddog_set_span_name, ddog_set_span_service,
            ddog_span_set_id, ddog_v1_new_builder,
        };
        use crate::span_v04::{ddog_free_traces, ddog_serialize_trace_into_charslice};

        // Two chunks (traces) with a shared service; the whole-payload CharSlice form drops the
        // second under the coms framing, the TracesBytes form must keep both.
        let mut builder = ddog_v1_new_builder();
        for (id, name) in [(1, "op-one"), (2, "op-two")] {
            // Safety: `chunk` and `span` were just returned and nothing was pushed since.
            let chunk = unsafe { &mut *ddog_new_chunk(&mut builder, 0, id) };
            let span = unsafe { &mut *ddog_new_span(chunk) };
            ddog_set_span_service(span, CharSlice::from("svc-shared"));
            ddog_set_span_name(span, CharSlice::from(name));
            ddog_span_set_id(span, id);
        }

        let mut traces = ddog_downgrade_v1_builder_to_v04_traces(builder, true);
        assert_eq!(traces.len(), 2, "both traces must survive the downgrade");
        assert_eq!(traces[0].len(), 1);
        assert_eq!(traces[1].len(), 1);
        assert_eq!(traces[0][0].service.as_str(), "svc-shared");
        assert_eq!(traces[0][0].name.as_str(), "op-one");
        assert_eq!(traces[1][0].name.as_str(), "op-two");

        // Each trace serializes to a valid, non-empty msgpack array-of-1 for the background sender.
        for i in 0..traces.len() {
            let slice = ddog_serialize_trace_into_charslice(&mut traces[i]);
            assert!(!slice.is_empty());
            // Safety: `slice` is the owned allocation just returned above.
            unsafe { crate::span::ddog_free_charslice(slice) };
        }

        ddog_free_traces(traces);
    }

    #[test]
    fn downgrade_v1_builder_to_v04_traces_gates_native_span_events() {
        use crate::span::{
            ddog_event_set_name, ddog_new_chunk, ddog_new_event, ddog_new_span, ddog_v1_new_builder,
        };
        use crate::span_v04::ddog_free_traces;

        let builder_with_event = || {
            let mut builder = ddog_v1_new_builder();
            // Safety: each pointer was just returned and nothing was pushed since.
            let chunk = unsafe { &mut *ddog_new_chunk(&mut builder, 0, 1) };
            let span = unsafe { &mut *ddog_new_span(chunk) };
            let event = unsafe { &mut *ddog_new_event(span) };
            ddog_event_set_name(event, CharSlice::from("exception"));
            builder
        };

        let traces = ddog_downgrade_v1_builder_to_v04_traces(builder_with_event(), true);
        let span = &traces[0][0];
        assert_eq!(span.span_events.len(), 1);
        assert_eq!(span.span_events[0].name.as_str(), "exception");
        assert!(!span.meta.contains_key("events"));
        ddog_free_traces(traces);

        let traces = ddog_downgrade_v1_builder_to_v04_traces(builder_with_event(), false);
        let span = &traces[0][0];
        assert!(span.span_events.is_empty());
        assert!(
            span.meta
                .get("events")
                .unwrap()
                .as_str()
                .contains("\"exception\"")
        );
        ddog_free_traces(traces);
    }

    #[cfg_attr(miri, ignore = "pure endpoint config logic; no unsafe in path")]
    #[test]
    fn otlp_metrics_endpoint_inherits_agent_test_token_when_missing() {
        let agent_endpoint = Endpoint::default().with_test_token("agent-token");

        let endpoint =
            otlp_metrics_endpoint_with_agent_test_token(Some(Endpoint::default()), &agent_endpoint)
                .expect("expected OTLP metrics endpoint");

        assert_eq!(endpoint.test_token(), Some("agent-token"));
    }

    #[cfg_attr(miri, ignore = "pure endpoint config logic; no unsafe in path")]
    #[test]
    fn otlp_metrics_endpoint_keeps_explicit_test_token() {
        let agent_endpoint = Endpoint::default().with_test_token("agent-token");
        let otlp_metrics_endpoint = Endpoint::default().with_test_token("metrics-token");

        let endpoint = otlp_metrics_endpoint_with_agent_test_token(
            Some(otlp_metrics_endpoint),
            &agent_endpoint,
        )
        .expect("expected OTLP metrics endpoint");

        assert_eq!(endpoint.test_token(), Some("metrics-token"));
    }

    fn ffi_exposure<'a>(serial_id: i32, has_serial_id: bool) -> FfeExposure<'a> {
        FfeExposure {
            timestamp_ms: 1_700_000_000_000,
            flag_key: CharSlice::from("flag-a"),
            subject_id: CharSlice::from("user-1"),
            subject_attributes_json: CharSlice::from("{}"),
            allocation_key: CharSlice::from("alloc-a"),
            variant: CharSlice::from("blue"),
            serial_id,
            has_serial_id,
            features_json: CharSlice::empty(),
        }
    }

    #[test]
    fn ffe_exposure_carries_features_and_tolerates_malformed_input() {
        let mut exposure = ffi_exposure(0, false);
        exposure.features_json = CharSlice::from(r#"{"holdout.key":"h1"}"#);
        let converted = ffe_exposure_from_ffi(&exposure).unwrap();
        assert_eq!(converted.features_json, r#"{"holdout.key":"h1"}"#);

        exposure.features_json = CharSlice::from(r#"{"b":1,"a":"x","n":null}"#);
        let converted = ffe_exposure_from_ffi(&exposure).unwrap();
        assert_eq!(converted.features_json, r#"{"a":"x","b":1.0}"#);

        let invalid = [0xffu8];
        // Valid features padded past the packet limit, so only the size guard drops them.
        let oversized = format!(
            r#"{{"a":"x"{}}}"#,
            " ".repeat(libdd_ipc::max_message_size())
        );
        for features in [
            // SAFETY: the borrowed bytes outlive the conversion.
            unsafe { CharSlice::from_raw_parts(invalid.as_ptr().cast(), 1) },
            CharSlice::from("not json"),
            CharSlice::from(oversized.as_str()),
        ] {
            exposure.features_json = features;
            let converted = ffe_exposure_from_ffi(&exposure).unwrap();
            assert_eq!(converted.features_json, "");
            assert_eq!(converted.flag_key, "flag-a");
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "parses a packet-sized input")]
    fn ffe_exposure_keeps_features_exactly_one_packet_long() {
        let at_limit = format!(
            r#"{{"a":"x"{}}}"#,
            " ".repeat(libdd_ipc::max_message_size() - 9)
        );
        assert_eq!(at_limit.len(), libdd_ipc::max_message_size());
        let mut exposure = ffi_exposure(0, false);
        exposure.features_json = CharSlice::from(at_limit.as_str());
        let converted = ffe_exposure_from_ffi(&exposure).unwrap();
        assert_eq!(converted.features_json, r#"{"a":"x"}"#);
    }

    #[cfg_attr(
        miri,
        ignore = "pure conversion and json pruning logic; no unsafe in path"
    )]
    #[test]
    fn ffe_flag_evaluation_canonicalizes_features_regardless_of_consent() {
        for consent in [false, true] {
            let mut event = ffi_flag_evaluation("");
            event.observe_full_evaluation_data = consent;
            event.features_json = CharSlice::from(r#"{"b":1,"a":"x","n":null}"#);
            let converted = ffe_flag_evaluation_from_ffi(&event, "svc").unwrap();
            assert_eq!(converted.features.as_deref(), Some(r#"{"a":"x","b":1.0}"#));
        }
        // Valid features padded past the packet limit, so only the size guard drops them.
        let oversized = format!(
            r#"{{"a":"x"{}}}"#,
            " ".repeat(libdd_ipc::max_message_size())
        );
        for raw in ["", "not json", "{}", "[1]", oversized.as_str()] {
            let mut event = ffi_flag_evaluation("");
            event.features_json = CharSlice::from(raw);
            let converted = ffe_flag_evaluation_from_ffi(&event, "svc").unwrap();
            assert_eq!(converted.features, None, "{raw}");
            assert_eq!(converted.evaluation_count, 7);
        }
    }

    #[cfg_attr(
        miri,
        ignore = "pure conversion of native input structs; no unsafe in path"
    )]
    #[test]
    fn ffe_exposure_carries_a_present_serial_id() {
        let converted = ffe_exposure_from_ffi(&ffi_exposure(4242, true)).unwrap();

        assert_eq!(converted.serial_id, Some(4242));
    }

    #[cfg_attr(
        miri,
        ignore = "pure conversion of native input structs; no unsafe in path"
    )]
    #[test]
    fn ffe_exposure_carries_a_zero_serial_id() {
        let converted = ffe_exposure_from_ffi(&ffi_exposure(0, true)).unwrap();

        assert_eq!(converted.serial_id, Some(0));
    }

    #[cfg_attr(
        miri,
        ignore = "pure conversion of native input structs; no unsafe in path"
    )]
    #[test]
    fn ffe_exposure_ignores_the_serial_id_value_when_absent() {
        let converted = ffe_exposure_from_ffi(&ffi_exposure(4242, false)).unwrap();

        assert_eq!(converted.serial_id, None);
    }

    #[cfg_attr(
        miri,
        ignore = "pure conversion and json pruning logic; no unsafe in path"
    )]
    #[test]
    fn ffe_flag_evaluation_preserves_service_without_evaluation_context() {
        let event = ffi_flag_evaluation("");

        let converted = ffe_flag_evaluation_from_ffi(&event, "checkout").unwrap();
        let context = converted.context.expect("service attribution must remain");

        assert!(context.evaluation.is_none());
        assert_eq!(
            context.dd.expect("dd context must be present").service,
            "checkout"
        );
    }

    #[cfg_attr(
        miri,
        ignore = "pure conversion and json pruning logic; no unsafe in path"
    )]
    #[test]
    fn ffe_flag_evaluation_v2_captures_current_and_legacy_environment_identity() {
        let event = ffi_flag_evaluation("");
        let current = ffe_flag_evaluation_from_ffi_with_environment(
            &event,
            "checkout",
            Some((
                CharSlice::from("11111111-1111-4111-8111-111111111111"),
                CharSlice::from("Production"),
            )),
        )
        .unwrap();
        assert_eq!(
            current.environment,
            Some(FlagEvaluationEnvironment {
                id: "11111111-1111-4111-8111-111111111111".to_owned(),
                name: "Production".to_owned(),
            })
        );

        let legacy = ffe_flag_evaluation_from_ffi_with_environment(
            &event,
            "checkout",
            Some((CharSlice::empty(), CharSlice::from("Legacy"))),
        )
        .unwrap();
        assert_eq!(
            legacy.environment,
            Some(FlagEvaluationEnvironment {
                id: String::new(),
                name: "Legacy".to_owned(),
            })
        );

        assert!(
            ffe_flag_evaluation_from_ffi_v2(&event, "checkout")
                .unwrap()
                .environment
                .is_none()
        );
    }

    #[test]
    #[cfg(unix)]
    #[cfg_attr(miri, ignore)]
    fn ffe_flag_evaluation_batch_v2_sends_per_event_environment_identity() {
        use datadog_sidecar::service::sidecar_interface::SidecarInterfaceRequest;
        use libdd_ipc::SeqpacketConn;

        let (conn, peer) = SeqpacketConn::socketpair().unwrap();
        let mut transport = Box::new(SidecarTransport::from(conn));
        let context = FfeTelemetryContext {
            service: CharSlice::from("checkout"),
            env: CharSlice::from("prod"),
            version: CharSlice::from("1"),
        };
        let events = [
            FfeFlagEvaluationV2 {
                event: ffi_flag_evaluation(""),
                environment_id: CharSlice::from("env-a"),
                environment_name: CharSlice::from("A"),
            },
            FfeFlagEvaluationV2 {
                event: ffi_flag_evaluation(""),
                environment_id: CharSlice::from("env-b"),
                environment_name: CharSlice::from("B"),
            },
            FfeFlagEvaluationV2 {
                event: ffi_flag_evaluation(""),
                environment_id: CharSlice::empty(),
                environment_name: CharSlice::from("Legacy"),
            },
        ];

        // SAFETY: the transport, context and events are live for the call.
        let result = unsafe {
            ddog_sidecar_send_ffe_flag_evaluation_batch_v2(
                &mut transport,
                &context,
                Slice::from(&events[..]),
            )
        };
        assert!(matches!(result, MaybeError::None));

        let mut buf = vec![0; libdd_ipc::max_message_size()];
        let (len, _) = peer.try_recv_raw(&mut buf).unwrap();
        let SidecarInterfaceRequest::EnqueueActions { actions, .. } =
            libdd_ipc::codec::decode(&buf[..len]).unwrap()
        else {
            panic!("wrong request")
        };
        let [SidecarAction::FfeFlagEvaluationBatch(batch)] = &actions[..] else {
            panic!("wrong actions")
        };
        let environments: Vec<_> = batch
            .flag_evaluations
            .iter()
            .map(|event| event.environment.clone())
            .collect();
        assert_eq!(
            environments,
            [("env-a", "A"), ("env-b", "B"), ("", "Legacy")].map(|(id, name)| Some(
                FlagEvaluationEnvironment {
                    id: id.to_owned(),
                    name: name.to_owned(),
                }
            ))
        );
    }

    #[cfg_attr(
        miri,
        ignore = "pure conversion and json pruning logic; no unsafe in path"
    )]
    #[test]
    fn ffe_flag_evaluation_v2_invalid_environment_field_preserves_sibling() {
        let invalid = [0xffu8];
        // SAFETY: the borrowed bytes outlive every conversion below.
        let malformed = unsafe { CharSlice::from_raw_parts(invalid.as_ptr().cast(), 1) };
        let event = ffi_flag_evaluation("");
        for (id, name, expected) in [
            (
                malformed,
                CharSlice::from("Production"),
                Some(("", "Production")),
            ),
            (CharSlice::from("env-1"), malformed, Some(("env-1", ""))),
            (malformed, malformed, None),
            (CharSlice::empty(), CharSlice::empty(), None),
        ] {
            let converted =
                ffe_flag_evaluation_from_ffi_with_environment(&event, "svc", Some((id, name)))
                    .unwrap();
            assert_eq!(converted.event.evaluation_count, event.evaluation_count);
            assert_eq!(
                converted
                    .environment
                    .as_ref()
                    .map(|env| (env.id.as_str(), env.name.as_str())),
                expected
            );
        }
    }

    #[cfg_attr(
        miri,
        ignore = "pure conversion and json pruning logic; no unsafe in path"
    )]
    #[test]
    fn ffe_flag_evaluation_carries_consent_and_sanitizes_errors() {
        for consent in [false, true] {
            let mut event = ffi_flag_evaluation(r#"{"email":"context-canary"}"#);
            event.observe_full_evaluation_data = consent;
            event.error_message = CharSlice::from("raw-error-canary");
            let converted = ffe_flag_evaluation_from_ffi(&event, "svc").unwrap();
            assert_eq!(converted.observe_full_evaluation_data, consent);
            assert_eq!(converted.error.unwrap().message, "GENERAL");
            assert_eq!(converted.context.unwrap().evaluation.is_some(), consent);
        }
    }

    #[cfg_attr(
        miri,
        ignore = "pure conversion and json pruning logic; no unsafe in path"
    )]
    #[test]
    fn ffe_flag_evaluation_error_codes_preserve_existing_policy() {
        let long_error = "private-error-canary".repeat(4096);
        for (message, expected) in [
            ("", None),
            ("FLAG_NOT_FOUND", Some("FLAG_NOT_FOUND")),
            ("GENERAL", Some("GENERAL")),
            ("flag_not_found", Some("GENERAL")),
            (" FLAG_NOT_FOUND ", Some("GENERAL")),
            (long_error.as_str(), Some("GENERAL")),
        ] {
            let mut event = ffi_flag_evaluation("");
            event.error_message = CharSlice::from(message);
            let converted = ffe_flag_evaluation_from_ffi(&event, "svc").unwrap();
            assert_eq!(
                converted.error.as_ref().map(|error| error.message.as_str()),
                expected
            );
        }
    }

    #[test]
    fn ffe_flag_evaluation_malformed_optional_fields_preserve_siblings() {
        let invalid = [0xffu8];
        // SAFETY: the borrowed bytes outlive every conversion below.
        let malformed = unsafe { CharSlice::from_raw_parts(invalid.as_ptr().cast(), 1) };
        for consent in [false, true] {
            let mut event = ffi_flag_evaluation("");
            event.observe_full_evaluation_data = consent;
            event.targeting_key = malformed;
            event.evaluation_context_json = malformed;
            event.error_message = malformed;
            event.variant = malformed;
            event.allocation_key = malformed;
            event.targeting_rule_key = malformed;
            let mut healthy = ffi_flag_evaluation("{}");
            healthy.variant = CharSlice::from("on");
            healthy.allocation_key = CharSlice::from("allocation");
            healthy.targeting_rule_key = CharSlice::from("rule");
            let events = [event, healthy];
            let converted = events
                .iter()
                .map(|e| ffe_flag_evaluation_from_ffi(e, "svc"))
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(converted.len(), 2);
            assert_eq!(converted[0].evaluation_count, 7);
            assert!(converted[0].variant.is_none());
            assert!(converted[0].allocation.is_none());
            assert!(converted[0].targeting_rule.is_none());
            assert_eq!(converted[1].variant.as_ref().unwrap().key, "on");
            assert_eq!(converted[1].allocation.as_ref().unwrap().key, "allocation");
            assert_eq!(converted[1].targeting_rule.as_ref().unwrap().key, "rule");
            assert_eq!(converted[1].evaluation_count, 7);
            assert!(converted[0].targeting_key.is_none());
            assert!(converted[0].context.as_ref().unwrap().evaluation.is_none());
            assert_eq!(converted[0].error.as_ref().unwrap().message, "GENERAL");
            assert!(converted[0].field_omissions.targeting_key_invalid);
            assert_eq!(
                converted[0]
                    .field_omissions
                    .contains_context(ContextTruncationReason::SnapshotError),
                consent
            );
        }
    }

    #[test]
    fn ffe_flag_evaluation_rejects_malformed_required_flag() {
        let invalid = [0xffu8];
        // SAFETY: the borrowed bytes outlive the conversion below.
        let malformed = unsafe { CharSlice::from_raw_parts(invalid.as_ptr().cast(), 1) };
        let mut event = ffi_flag_evaluation("{}");
        event.flag_key = malformed;
        assert!(ffe_flag_evaluation_from_ffi(&event, "svc").is_err());
    }

    #[test]
    fn ffe_flag_evaluation_distinguishes_empty_missing_and_invalid_identity() {
        let invalid = [0xffu8];
        // SAFETY: the slices borrow live memory, or use the permitted null/zero pair.
        let malformed =
            unsafe { CharSlice::from_raw_parts(invalid.as_ptr().cast(), invalid.len()) };
        let missing = unsafe { CharSlice::from_raw_parts(std::ptr::null(), 0) };
        for (key, expected) in [
            (CharSlice::from(""), Some("")),
            (missing, None),
            (malformed, None),
        ] {
            let mut event = ffi_flag_evaluation("{}");
            event.targeting_key = key;
            let converted = ffe_flag_evaluation_from_ffi(&event, "svc").unwrap();
            assert_eq!(converted.targeting_key.as_deref(), expected);
            assert_eq!(converted.evaluation_count, 7);
        }
    }

    #[cfg_attr(
        miri,
        ignore = "pure conversion and json pruning logic; no unsafe in path"
    )]
    #[test]
    fn ffe_flag_evaluation_context_owns_pruned_output_without_changing_input() {
        let original = serde_json::json!({
            "keep": "value",
            "omit": "x".repeat(257)
        })
        .to_string();
        let mut raw = original.clone();
        let mut converted =
            ffe_flag_evaluation_from_ffi(&ffi_flag_evaluation(&raw), "svc").unwrap();
        assert_eq!(raw, original);
        // The caller can change or release its input as soon as conversion returns.
        raw.clear();
        drop(raw);
        assert_eq!(
            converted.context.as_ref().unwrap().evaluation.as_deref(),
            Some(r#"{"keep":"value"}"#)
        );
        assert_eq!(
            converted
                .context
                .as_ref()
                .unwrap()
                .dd
                .as_ref()
                .unwrap()
                .service,
            "svc"
        );
        assert!(
            converted
                .field_omissions
                .contains_context(ContextTruncationReason::MaxValueLength)
        );
        let before_normalization = converted.clone();
        converted.normalize();
        assert_eq!(converted, before_normalization);
    }

    #[cfg_attr(
        miri,
        ignore = "pure conversion and json pruning logic; no unsafe in path"
    )]
    #[test]
    fn ffe_flag_evaluation_context_preserves_empty_and_invalid_input_policy() {
        for consent in [false, true] {
            for service in ["", "svc"] {
                for raw in ["", "{}", "not-json", "[]"] {
                    let mut event = ffi_flag_evaluation(raw);
                    event.observe_full_evaluation_data = consent;
                    let converted = ffe_flag_evaluation_from_ffi(&event, service).unwrap();
                    assert_eq!(
                        converted.context.is_some(),
                        !service.is_empty() || (consent && !raw.is_empty())
                    );
                    assert_eq!(
                        converted
                            .context
                            .as_ref()
                            .and_then(|context| context.evaluation.as_deref()),
                        (consent && raw == "{}").then_some("{}")
                    );
                    assert_eq!(
                        converted
                            .context
                            .as_ref()
                            .and_then(|context| context.dd.as_ref())
                            .map(|dd| dd.service.as_str()),
                        (!service.is_empty()).then_some(service)
                    );
                    assert_eq!(
                        converted
                            .field_omissions
                            .contains_context(ContextTruncationReason::SnapshotError),
                        consent && matches!(raw, "not-json" | "[]")
                    );
                }
            }
        }
    }

    #[cfg_attr(
        miri,
        ignore = "pure conversion and json pruning logic; no unsafe in path"
    )]
    #[test]
    fn ffe_flag_evaluation_keeps_multibyte_context_at_character_limit() {
        let raw =
            serde_json::json!({"short": "é".repeat(256), "long": "é".repeat(257)}).to_string();
        let converted = ffe_flag_evaluation_from_ffi(&ffi_flag_evaluation(&raw), "svc").unwrap();
        let raw = converted.context.unwrap().evaluation.unwrap();
        let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(value["short"], "é".repeat(256));
        assert!(value.get("long").is_none());
    }

    #[cfg_attr(
        miri,
        ignore = "pure conversion and json pruning logic; no unsafe in path"
    )]
    #[test]
    fn ffe_flag_evaluation_prunes_context_field_count_and_long_strings() {
        let mut attrs = serde_json::Map::new();
        attrs.insert(
            "aaa_long".to_owned(),
            serde_json::Value::String("x".repeat(MAX_FIELD_LENGTH + 1)),
        );
        for index in 0..=MAX_CONTEXT_FIELDS {
            attrs.insert(format!("field_{index:03}"), serde_json::json!(index));
        }
        let raw = serde_json::Value::Object(attrs).to_string();
        let event = ffi_flag_evaluation(&raw);

        let converted = ffe_flag_evaluation_from_ffi(&event, "checkout").unwrap();
        let context = converted.context.expect("context must be present");
        let evaluation = context.evaluation.expect("evaluation context must remain");
        let value: serde_json::Value = serde_json::from_str(&evaluation).unwrap();
        let attrs = value.as_object().unwrap();

        assert_eq!(attrs.len(), MAX_CONTEXT_FIELDS - 1);
        assert!(!attrs.contains_key("aaa_long"));
        assert!(attrs.contains_key("field_000"));
        assert!(attrs.contains_key(&format!("field_{:03}", MAX_CONTEXT_FIELDS - 2)));
        assert!(!attrs.contains_key(&format!("field_{:03}", MAX_CONTEXT_FIELDS - 1)));
        assert!(!attrs.contains_key(&format!("field_{MAX_CONTEXT_FIELDS:03}")));
    }

    #[cfg_attr(
        miri,
        ignore = "pure conversion and json pruning logic; no unsafe in path"
    )]
    #[test]
    fn ffe_flag_evaluation_prunes_context_beyond_depth_four() {
        let raw = serde_json::json!({
            "a": {
                "b": {
                    "c": {
                        "d": "kept",
                        "too_deep": {
                            "e": "dropped"
                        }
                    }
                }
            },
            "top": true
        })
        .to_string();
        let event = ffi_flag_evaluation(&raw);

        let converted = ffe_flag_evaluation_from_ffi(&event, "checkout").unwrap();
        let context = converted.context.expect("context must be present");
        let evaluation = context.evaluation.expect("evaluation context must remain");
        let value: serde_json::Value = serde_json::from_str(&evaluation).unwrap();

        assert_eq!(value["a"]["b"]["c"]["d"], "kept");
        assert!(value["a"]["b"]["c"].get("too_deep").is_none());
        assert_eq!(value["top"], true);
    }
}
