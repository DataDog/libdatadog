// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use ffi::slice::AsBytes;
use libdd_capabilities_impl::NativeCapabilities;
use libdd_common_ffi as ffi;
use libdd_telemetry::{
    config, data,
    worker::{TelemetryWorkerBuilder, TelemetryWorkerFlavor},
};
use std::ptr::NonNull;

/// FFI-facing alias: the C ABI surface is native-only, so the worker handle is
/// always pinned to [`NativeCapabilities`].
type TelemetryWorkerHandle = libdd_telemetry::worker::TelemetryWorkerHandle<NativeCapabilities>;

use ffi::MaybeError;

#[cfg(not(feature = "expanded_builder_macros"))]
mod macros;
#[cfg(not(feature = "expanded_builder_macros"))]
pub use macros::*;

#[cfg(feature = "expanded_builder_macros")]
mod expanded;
#[cfg(feature = "expanded_builder_macros")]
pub use expanded::*;

use crate::try_c;

/// # Safety
/// * builder should be a non null pointer to a null pointer to a builder
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_telemetry_builder_instantiate(
    out_builder: NonNull<Box<TelemetryWorkerBuilder>>,
    service_name: ffi::CharSlice,
    language_name: ffi::CharSlice,
    language_version: ffi::CharSlice,
    tracer_version: ffi::CharSlice,
) -> MaybeError {
    unsafe {
        let mut builder = TelemetryWorkerBuilder::new_fetch_host(
            service_name.to_utf8_lossy().into_owned(),
            language_name.to_utf8_lossy().into_owned(),
            language_version.to_utf8_lossy().into_owned(),
            tracer_version.to_utf8_lossy().into_owned(),
        );
        // Default agent endpoint; override through the endpoint/config setters
        builder.set_default_agent_endpoint();

        let new = Box::new(builder);
        out_builder.as_ptr().write(new);
        MaybeError::None
    }
}

/// # Safety
/// * builder should be a non null pointer to a null pointer to a builder
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_telemetry_builder_instantiate_with_hostname(
    out_builder: NonNull<Box<TelemetryWorkerBuilder>>,
    hostname: ffi::CharSlice,
    service_name: ffi::CharSlice,
    language_name: ffi::CharSlice,
    language_version: ffi::CharSlice,
    tracer_version: ffi::CharSlice,
) -> MaybeError {
    unsafe {
        let mut builder = TelemetryWorkerBuilder::new(
            hostname.to_utf8_lossy().into_owned(),
            service_name.to_utf8_lossy().into_owned(),
            language_name.to_utf8_lossy().into_owned(),
            language_version.to_utf8_lossy().into_owned(),
            tracer_version.to_utf8_lossy().into_owned(),
        );
        // Default agent endpoint; override through the endpoint/config setters
        builder.set_default_agent_endpoint();

        let new = Box::new(builder);
        out_builder.as_ptr().write(new);
        MaybeError::None
    }
}

#[allow(clippy::missing_safety_doc)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_telemetry_builder_with_native_deps(
    builder: &mut TelemetryWorkerBuilder,
    include_native_deps: bool,
) -> MaybeError {
    builder.set_native_deps(include_native_deps);
    MaybeError::None
}

#[allow(clippy::missing_safety_doc)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_telemetry_builder_with_rust_shared_lib_deps(
    builder: &mut TelemetryWorkerBuilder,
    include_rust_shared_lib_deps: bool,
) -> MaybeError {
    builder.set_rust_shared_lib_deps(include_rust_shared_lib_deps);
    MaybeError::None
}

/// Sets the interval between heartbeats, in milliseconds. 0 restores the default (60 seconds).
#[allow(clippy::missing_safety_doc)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_telemetry_builder_with_heartbeat_interval_ms(
    builder: &mut TelemetryWorkerBuilder,
    interval_ms: u64,
) -> MaybeError {
    let interval = if interval_ms == 0 {
        config::DEFAULT_HEARTBEAT_INTERVAL
    } else {
        std::time::Duration::from_millis(interval_ms)
    };
    builder.set_heartbeat_interval(interval);
    MaybeError::None
}

/// Sets the interval between extended heartbeats, in milliseconds. 0 restores the default
/// (24 hours).
#[allow(clippy::missing_safety_doc)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_telemetry_builder_with_extended_heartbeat_interval_ms(
    builder: &mut TelemetryWorkerBuilder,
    interval_ms: u64,
) -> MaybeError {
    let interval = if interval_ms == 0 {
        config::DEFAULT_EXTENDED_HEARTBEAT_INTERVAL
    } else {
        std::time::Duration::from_millis(interval_ms)
    };
    builder.set_extended_heartbeat_interval(interval);
    MaybeError::None
}

/// Sets the maximum number of endpoints serialized into one payload. 0 restores the default
/// (300).
#[allow(clippy::missing_safety_doc)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_telemetry_builder_with_endpoints_message_limit(
    builder: &mut TelemetryWorkerBuilder,
    limit: u32,
) -> MaybeError {
    let limit = if limit == 0 {
        config::DEFAULT_ENDPOINTS_MESSAGE_LIMIT
    } else {
        limit
    };
    builder.set_endpoints_message_limit(limit);
    MaybeError::None
}

/// Enables or disables direct submission to the intake. This rewrites the path of the
/// endpoint, if one is set; an endpoint set afterwards also takes the setting into account.
#[allow(clippy::missing_safety_doc)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_telemetry_builder_with_direct_submission_enabled(
    builder: &mut TelemetryWorkerBuilder,
    enabled: bool,
) -> MaybeError {
    try_c!(builder.set_direct_submission_enabled(enabled));
    MaybeError::None
}

#[allow(clippy::missing_safety_doc)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_telemetry_builder_with_config(
    builder: &mut TelemetryWorkerBuilder,
    name: ffi::CharSlice,
    value: ffi::CharSlice,
    origin: data::ConfigurationOrigin,
    config_id: ffi::CharSlice,
    seq_id: ffi::Option<u64>,
) -> MaybeError {
    let name = name.to_utf8_lossy().into_owned();
    let value = value.to_utf8_lossy().into_owned();
    let config_id = if config_id.is_empty() {
        None
    } else {
        Some(config_id.to_utf8_lossy().into_owned())
    };
    let seq_id = seq_id.to_std();
    builder.add_configuration(data::Configuration {
        name,
        value: Some(value),
        origin,
        config_id,
        seq_id,
    });
    MaybeError::None
}

#[unsafe(no_mangle)]
/// Builds the telemetry worker and return a handle to it
///
/// # Safety
/// * handle should be a non null pointer to a null pointer
pub unsafe extern "C" fn ddog_telemetry_builder_run(
    builder: Box<TelemetryWorkerBuilder>,
    out_handle: NonNull<Box<TelemetryWorkerHandle>>,
) -> MaybeError {
    unsafe {
        out_handle
            .as_ptr()
            .write(Box::new(crate::try_c!(builder.run::<NativeCapabilities>())));
        MaybeError::None
    }
}

#[unsafe(no_mangle)]
/// Builds the telemetry worker and return a handle to it. The worker will only process and send
/// telemetry metrics and telemetry logs. Any lifecyle/dependency/configuration event will be
/// ignored
///
/// # Safety
/// * handle should be a non null pointer to a null pointer
pub unsafe extern "C" fn ddog_telemetry_builder_run_metric_logs(
    mut builder: Box<TelemetryWorkerBuilder>,
    out_handle: NonNull<Box<TelemetryWorkerHandle>>,
) -> MaybeError {
    unsafe {
        builder.set_flavor(TelemetryWorkerFlavor::MetricsLogs);
        out_handle
            .as_ptr()
            .write(Box::new(crate::try_c!(builder.run::<NativeCapabilities>())));
        MaybeError::None
    }
}

/// C-facing companion to [`libdd_telemetry::config::TelemetryEndpoint`]: the same
/// shape, but with caller-owned [`ffi::CharSlice`] strings instead of `String`s,
/// so `libdd_common::Endpoint` stays out of this crate's public API.
///
/// Empty `url`/`api_key`/`test_token` slices are treated as unset (leave the
/// existing value unchanged); a `timeout_ms` of 0 keeps the existing/default
/// timeout. `use_system_resolver` is always applied.
#[repr(C)]
pub struct TelemetryEndpoint<'a> {
    pub url: ffi::CharSlice<'a>,
    pub api_key: ffi::CharSlice<'a>,
    pub timeout_ms: u64,
    pub test_token: ffi::CharSlice<'a>,
    pub use_system_resolver: bool,
}

impl TelemetryEndpoint<'_> {
    /// Copies the caller-owned slices into an owned, `'static`
    /// [`config::TelemetryEndpoint`]. The copy is mandatory: the slices point at
    /// memory the C caller may free, so it cannot be borrowed into the config.
    ///
    /// An inherent method rather than a `From` impl because the orphan rule
    /// forbids implementing `From<Self> for` the foreign `config::TelemetryEndpoint`.
    fn into_config(self) -> config::TelemetryEndpoint {
        fn owned(slice: ffi::CharSlice) -> Option<String> {
            (!slice.is_empty()).then(|| slice.to_utf8_lossy().into_owned())
        }
        config::TelemetryEndpoint {
            url: owned(self.url),
            api_key: owned(self.api_key),
            test_token: owned(self.test_token),
            timeout_ms: self.timeout_ms,
            use_system_resolver: self.use_system_resolver,
        }
    }
}

/// Applies endpoint settings to the builder's telemetry config.
fn set_builder_endpoint(
    telemetry_builder: &mut TelemetryWorkerBuilder,
    endpoint: TelemetryEndpoint,
) -> ffi::MaybeError {
    try_c!(telemetry_builder.set_endpoint(endpoint.into_config()));
    ffi::MaybeError::None
}

#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
/// Sets the telemetry endpoint from its component parts.
///
/// * `api_key` / `test_token`: ignored when empty.
/// * `timeout_ms`: pass 0 to keep the existing/default timeout.
pub unsafe extern "C" fn ddog_telemetry_builder_with_endpoint_config_endpoint(
    telemetry_builder: &mut TelemetryWorkerBuilder,
    url: ffi::CharSlice,
    api_key: ffi::CharSlice,
    timeout_ms: u64,
    test_token: ffi::CharSlice,
    use_system_resolver: bool,
) -> ffi::MaybeError {
    set_builder_endpoint(
        telemetry_builder,
        TelemetryEndpoint {
            url,
            api_key,
            timeout_ms,
            test_token,
            use_system_resolver,
        },
    )
}
#[repr(C)]
#[allow(dead_code)]
pub enum TelemetryWorkerBuilderEndpointProperty {
    ConfigEndpoint,
}

#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
/// Sets the endpoint property from its component parts.
///
/// Available properties:
///
/// * config.endpoint
pub unsafe extern "C" fn ddog_telemetry_builder_with_property_endpoint(
    telemetry_builder: &mut TelemetryWorkerBuilder,
    _property: TelemetryWorkerBuilderEndpointProperty,
    url: ffi::CharSlice,
    api_key: ffi::CharSlice,
    timeout_ms: u64,
    test_token: ffi::CharSlice,
    use_system_resolver: bool,
) -> ffi::MaybeError {
    set_builder_endpoint(
        telemetry_builder,
        TelemetryEndpoint {
            url,
            api_key,
            timeout_ms,
            test_token,
            use_system_resolver,
        },
    )
}
#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
/// Sets a named endpoint property from its component parts.
///
/// Available properties:
///
/// * config.endpoint
pub unsafe extern "C" fn ddog_telemetry_builder_with_endpoint_named_property(
    telemetry_builder: &mut TelemetryWorkerBuilder,
    property: ffi::CharSlice,
    url: ffi::CharSlice,
    api_key: ffi::CharSlice,
    timeout_ms: u64,
    test_token: ffi::CharSlice,
    use_system_resolver: bool,
) -> ffi::MaybeError {
    let property = try_c!(property.try_to_utf8());

    match property {
        "config . endpoint" => set_builder_endpoint(
            telemetry_builder,
            TelemetryEndpoint {
                url,
                api_key,
                timeout_ms,
                test_token,
                use_system_resolver,
            },
        ),
        _ => ffi::MaybeError::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn builder() -> TelemetryWorkerBuilder {
        TelemetryWorkerBuilder::new(
            "host".into(),
            "svc".into(),
            "lang".into(),
            "1".into(),
            "1".into(),
        )
    }

    #[test]
    fn heartbeat_intervals() {
        let mut b = builder();
        {
            assert!(matches!(
                unsafe { ddog_telemetry_builder_with_heartbeat_interval_ms(&mut b, 1500) },
                MaybeError::None
            ));
            assert!(matches!(
                unsafe { ddog_telemetry_builder_with_extended_heartbeat_interval_ms(&mut b, 2500) },
                MaybeError::None
            ));
        }
        assert_eq!(b.heartbeat_interval(), Duration::from_millis(1500));
        assert_eq!(b.extended_heartbeat_interval(), Duration::from_millis(2500));
        {
            assert!(matches!(
                unsafe { ddog_telemetry_builder_with_heartbeat_interval_ms(&mut b, 0) },
                MaybeError::None
            ));
            assert!(matches!(
                unsafe { ddog_telemetry_builder_with_extended_heartbeat_interval_ms(&mut b, 0) },
                MaybeError::None
            ));
        }

        assert_eq!(b.heartbeat_interval(), config::DEFAULT_HEARTBEAT_INTERVAL);
        assert_eq!(
            b.extended_heartbeat_interval(),
            config::DEFAULT_EXTENDED_HEARTBEAT_INTERVAL
        );
    }

    #[test]
    fn endpoints_message_limit() {
        let mut b = builder();
        assert!(matches!(
            unsafe { ddog_telemetry_builder_with_endpoints_message_limit(&mut b, 7) },
            MaybeError::None
        ));
        assert_eq!(b.endpoints_message_limit(), 7);
        assert!(matches!(
            unsafe { ddog_telemetry_builder_with_endpoints_message_limit(&mut b, 0) },
            MaybeError::None
        ));
        assert_eq!(
            b.endpoints_message_limit(),
            config::DEFAULT_ENDPOINTS_MESSAGE_LIMIT
        );
    }

    #[test]
    fn direct_submission_rewrites_path() {
        let mut b = builder();
        b.set_endpoint(config::TelemetryEndpoint {
            url: Some("https://example.org".to_owned()),
            api_key: Some("key".to_owned()),
            ..Default::default()
        })
        .unwrap();
        let url = |b: &TelemetryWorkerBuilder| b.endpoint().unwrap().url.to_string();
        assert!(url(&b).contains("/telemetry/proxy/"));
        assert!(matches!(
            unsafe { ddog_telemetry_builder_with_direct_submission_enabled(&mut b, true) },
            MaybeError::None
        ));
        assert!(!url(&b).contains("/telemetry/proxy/"));
    }
}
