// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::catch_panic;
use ffi::slice::AsBytes;
use function_name::named;
use libdd_capabilities_impl::NativeCapabilities;
use libdd_telemetry::{
    config, data,
    worker::{TelemetryWorkerBuilder, TelemetryWorkerFlavor},
};
use libdd_types::mutable_metadata::MutableMetadataHandle;
use libdd_types_ffi as ffi;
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
use libdd_shared_runtime_ffi::DynWorker;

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
        builder.config = libdd_telemetry::config::Config::with_default_agent();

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
        builder.config = libdd_telemetry::config::Config::with_default_agent();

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
    builder.native_deps = include_native_deps;
    MaybeError::None
}

#[allow(clippy::missing_safety_doc)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_telemetry_builder_with_rust_shared_lib_deps(
    builder: &mut TelemetryWorkerBuilder,
    include_rust_shared_lib_deps: bool,
) -> MaybeError {
    builder.rust_shared_lib_deps = include_rust_shared_lib_deps;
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
        config::Config::default().telemetry_heartbeat_interval
    } else {
        std::time::Duration::from_millis(interval_ms)
    };
    builder.config.set_heartbeat_interval(interval);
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
        config::Config::default().telemetry_extended_heartbeat_interval
    } else {
        std::time::Duration::from_millis(interval_ms)
    };
    builder.config.set_extended_heartbeat_interval(interval);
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
        config::Config::default().endpoints_message_limit
    } else {
        limit
    };
    builder.config.set_endpoints_message_limit(limit);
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
    try_c!(builder.config.set_direct_submission_enabled(enabled));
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
    builder.configurations.insert(data::Configuration {
        name,
        value: Some(value),
        origin,
        config_id,
        seq_id,
    });
    MaybeError::None
}

fn non_empty_owned(slice: ffi::CharSlice) -> Option<String> {
    (!slice.is_empty()).then(|| slice.to_utf8_lossy().into_owned())
}

#[allow(clippy::missing_safety_doc)]
#[unsafe(no_mangle)]
#[named]
/// Sets the install signature reported in the `app-started` event (and the extended heartbeat).
///
/// Any empty slice leaves the corresponding field unset. If all three are empty, no install
/// signature is sent at all.
pub unsafe extern "C" fn ddog_telemetry_builder_with_install_signature(
    builder: &mut TelemetryWorkerBuilder,
    install_id: ffi::CharSlice,
    install_type: ffi::CharSlice,
    install_time: ffi::CharSlice,
) -> MaybeError {
    catch_panic!({
        let install_id = non_empty_owned(install_id);
        let install_type = non_empty_owned(install_type);
        let install_time = non_empty_owned(install_time);
        builder.install_signature =
            if install_id.is_none() && install_type.is_none() && install_time.is_none() {
                None
            } else {
                Some(data::InstallSignature {
                    install_id,
                    install_type,
                    install_time,
                })
            };
        MaybeError::None
    })
}

/// Sets the state of a product reported in the `app-started` event (and the extended heartbeat).
///
/// Call it once per product; a repeated `name` replaces the earlier entry. Unlike
/// `ddog_telemetry_handle_add_product_change`, the product is guaranteed to be part of
/// `app-started` instead of racing with the worker start.
///
/// * `version`: an empty slice means no version.
/// * `error_message`: an empty slice means the product has no error, and `error_code` is ignored.
///
/// # Safety
///
/// * `builder` must be a valid, exclusive reference to a live `TelemetryWorkerBuilder`.
/// * Every `CharSlice` must point to `len` readable bytes (the pointer may be null only when `len`
///   is 0) and must not be mutated during the call. Strings that are not valid UTF-8 return an
///   error.
#[unsafe(no_mangle)]
#[named]
pub unsafe extern "C" fn ddog_telemetry_builder_with_product(
    builder: &mut TelemetryWorkerBuilder,
    name: ffi::CharSlice,
    enabled: bool,
    version: ffi::CharSlice,
    error_code: i64,
    error_message: ffi::CharSlice,
) -> MaybeError {
    catch_panic!({
        let name = try_c!(name.try_to_string());
        let version = try_c!(version.try_to_string_option());
        let error = try_c!(error_message.try_to_string_option()).map(|message| data::Error {
            code: Some(error_code),
            message: Some(message),
        });
        try_c!(
            builder
                .products
                .insert(
                    name,
                    data::ProductState {
                        enabled,
                        version,
                        error
                    }
                )
                .map_err(|(name, _)| format!("unable to store product {name}"))
        );
        MaybeError::None
    })
}

#[unsafe(no_mangle)]
#[named]
/// Shares a mutable metadata handle with the worker.
///
/// The worker reads its identity (runtime id, sessions) from the handle. The builder-level
/// `ddog_telemetry_builder_with_str_runtime_id` is ignored while a handle is set. All clones
/// of the handle share one state: the worker reads the current values when it builds each
/// payload, so later changes made through the `ddog_mutable_metadata_*` functions are
/// visible to it.
///
/// The handle is cloned: the caller keeps ownership and must still free its own handle with
/// `ddog_mutable_metadata_free`.
///
/// # Safety
/// * `telemetry_builder` must be a valid, non-null pointer to a live builder, not dropped during
///   the call. `metadata` is null or a handle that stays alive for the duration of the call.
pub unsafe extern "C" fn ddog_telemetry_builder_set_mutable_metadata(
    telemetry_builder: &mut TelemetryWorkerBuilder,
    metadata: Option<&MutableMetadataHandle>,
) -> MaybeError {
    catch_panic!({
        telemetry_builder.mutable_metadata = metadata.cloned();
        MaybeError::None
    })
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
        builder.flavor = TelemetryWorkerFlavor::MetricsLogs;
        out_handle
            .as_ptr()
            .write(Box::new(crate::try_c!(builder.run::<NativeCapabilities>())));
        MaybeError::None
    }
}

/// Builds the telemetry worker and its handle, without starting a thread or a runtime.
///
/// Returns the worker as a `ddog_DynWorker`, meant to be spawned on a shared runtime with
/// `ddog_shared_runtime_spawn_worker` from the shared-runtime FFI. Until the worker runs,
/// the handle only queues messages. If the worker is never spawned, free it with
/// `ddog_shared_runtime_worker_free` instead.
///
/// Stop the worker through the shared runtime: flush with `ddog_shared_runtime_worker_flush`,
/// stop it with `ddog_shared_runtime_worker_stop` (which runs the final flush), or tear the
/// whole runtime down with `ddog_shared_runtime_shutdown`.
/// `ddog_telemetry_handle_wait_for_shutdown` and `ddog_telemetry_handle_wait_for_shutdown_ms`
/// log an error and return without blocking in this mode.
///
/// # Safety
/// * `out_handle` and `out_worker` must be non-null pointers to uninitialized (or disposable)
///   slots.
#[unsafe(no_mangle)]
#[named]
pub unsafe extern "C" fn ddog_telemetry_builder_build_worker(
    builder: Box<TelemetryWorkerBuilder>,
    out_handle: NonNull<Box<TelemetryWorkerHandle>>,
    out_worker: NonNull<*mut DynWorker>,
) -> MaybeError {
    unsafe {
        catch_panic!({
            let (handle, worker) = builder.build_worker::<NativeCapabilities>();
            out_handle.as_ptr().write(Box::new(handle));
            out_worker
                .as_ptr()
                .write(Box::into_raw(Box::new(DynWorker::new(Box::new(worker)))));
            MaybeError::None
        })
    }
}

/// C-facing companion to [`libdd_telemetry::config::TelemetryEndpoint`]: the same
/// shape, but with caller-owned [`ffi::CharSlice`] strings instead of `String`s,
/// so `libdd_types::Endpoint` stays out of this crate's public API.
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
    try_c!(
        telemetry_builder
            .config
            .set_endpoint(endpoint.into_config())
    );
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
        // Earlier releases matched only the spaced form; keep accepting it for
        // callers that depend on it.
        "config.endpoint" | "config . endpoint" => set_builder_endpoint(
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
        assert_eq!(
            b.config.telemetry_heartbeat_interval,
            Duration::from_millis(1500)
        );
        assert_eq!(
            b.config.telemetry_extended_heartbeat_interval,
            Duration::from_millis(2500)
        );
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
        let default = config::Config::default();
        assert_eq!(
            b.config.telemetry_heartbeat_interval,
            default.telemetry_heartbeat_interval
        );
        assert_eq!(
            b.config.telemetry_extended_heartbeat_interval,
            default.telemetry_extended_heartbeat_interval
        );
    }

    #[test]
    fn endpoints_message_limit() {
        let mut b = builder();
        assert!(matches!(
            unsafe { ddog_telemetry_builder_with_endpoints_message_limit(&mut b, 7) },
            MaybeError::None
        ));
        assert_eq!(b.config.endpoints_message_limit, 7);
        assert!(matches!(
            unsafe { ddog_telemetry_builder_with_endpoints_message_limit(&mut b, 0) },
            MaybeError::None
        ));
        assert_eq!(
            b.config.endpoints_message_limit,
            config::Config::default().endpoints_message_limit
        );
    }

    #[test]
    fn endpoint_named_property_sets_config_endpoint() {
        let url = "http://example.org:1234";
        let api_key = "key";

        let mut typed = builder();
        assert!(matches!(
            unsafe {
                ddog_telemetry_builder_with_endpoint_config_endpoint(
                    &mut typed,
                    ffi::CharSlice::from(url),
                    ffi::CharSlice::from(api_key),
                    0,
                    ffi::CharSlice::empty(),
                    false,
                )
            },
            MaybeError::None
        ));
        let expected = typed.config.endpoint().unwrap().url().to_string();

        for property in ["config.endpoint", "config . endpoint"] {
            let mut named = builder();
            named.config = config::Config::with_default_agent();
            assert!(matches!(
                unsafe {
                    ddog_telemetry_builder_with_endpoint_named_property(
                        &mut named,
                        ffi::CharSlice::from(property),
                        ffi::CharSlice::from(url),
                        ffi::CharSlice::from(api_key),
                        0,
                        ffi::CharSlice::empty(),
                        false,
                    )
                },
                MaybeError::None
            ));
            assert_eq!(
                named.config.endpoint().unwrap().url().to_string(),
                expected,
                "{property}"
            );
        }
    }

    #[test]
    fn direct_submission_rewrites_path() {
        let mut b = builder();
        b.config
            .set_endpoint(config::TelemetryEndpoint {
                url: Some("https://example.org".to_owned()),
                api_key: Some("key".to_owned()),
                ..Default::default()
            })
            .unwrap();
        let url = |b: &TelemetryWorkerBuilder| b.config.endpoint().unwrap().url().to_string();
        assert!(url(&b).contains("/telemetry/proxy/"));
        assert!(matches!(
            unsafe { ddog_telemetry_builder_with_direct_submission_enabled(&mut b, true) },
            MaybeError::None
        ));
        assert!(b.config.direct_submission_enabled);
        assert!(!url(&b).contains("/telemetry/proxy/"));
    }

    fn set(b: &mut TelemetryWorkerBuilder, id: &'static str, ty: &'static str, time: &'static str) {
        let r = unsafe {
            ddog_telemetry_builder_with_install_signature(
                b,
                ffi::CharSlice::from(id),
                ffi::CharSlice::from(ty),
                ffi::CharSlice::from(time),
            )
        };
        assert!(matches!(r, MaybeError::None));
    }

    fn add_product(
        b: &mut TelemetryWorkerBuilder,
        name: &'static [u8],
        enabled: bool,
        version: &'static str,
        code: i64,
        message: &'static str,
    ) -> MaybeError {
        unsafe {
            ddog_telemetry_builder_with_product(
                b,
                ffi::CharSlice::from_raw_parts(name.as_ptr().cast(), name.len()),
                enabled,
                ffi::CharSlice::from(version),
                code,
                ffi::CharSlice::from(message),
            )
        }
    }

    #[test]
    fn product_with_version_and_error() {
        let mut b = builder();
        let r = add_product(&mut b, b"profiler", false, "1.2.3", 1, "unsupported");
        assert!(matches!(r, MaybeError::None));
        let state = b.products.get("profiler").expect("product set");
        assert!(!state.enabled);
        assert_eq!(state.version.as_deref(), Some("1.2.3"));
        let error = state.error.as_ref().expect("error set");
        assert_eq!(error.code, Some(1));
        assert_eq!(error.message.as_deref(), Some("unsupported"));
    }

    #[test]
    fn product_without_version_or_error_ignores_code() {
        let mut b = builder();
        let r = add_product(&mut b, b"appsec", true, "", 42, "");
        assert!(matches!(r, MaybeError::None));
        let state = b.products.get("appsec").expect("product set");
        assert!(state.enabled);
        assert!(state.version.is_none());
        assert!(state.error.is_none());
    }

    #[test]
    fn product_with_same_name_is_replaced() {
        let mut b = builder();
        let _ = add_product(&mut b, b"appsec", false, "", 0, "");
        let _ = add_product(&mut b, b"appsec", true, "2.0", 0, "");
        assert_eq!(b.products.iter().count(), 1);
        let state = b.products.get("appsec").expect("product set");
        assert!(state.enabled);
        assert_eq!(state.version.as_deref(), Some("2.0"));
    }

    #[test]
    fn product_with_invalid_utf8_is_rejected() {
        let mut b = builder();
        let r = add_product(&mut b, &[0xff, 0xfe], true, "", 0, "");
        assert!(matches!(r, MaybeError::Some(_)));
        assert_eq!(b.products.iter().count(), 0);
    }

    #[test]
    fn install_signature_all_fields() {
        let mut b = builder();
        set(&mut b, "id-1", "ssi", "1700000000");
        let sig = b.install_signature.expect("signature set");
        assert_eq!(sig.install_id.as_deref(), Some("id-1"));
        assert_eq!(sig.install_type.as_deref(), Some("ssi"));
        assert_eq!(sig.install_time.as_deref(), Some("1700000000"));
    }

    #[test]
    fn install_signature_partial_fields() {
        let mut b = builder();
        set(&mut b, "id-1", "", "");
        let sig = b.install_signature.expect("signature set");
        assert_eq!(sig.install_id.as_deref(), Some("id-1"));
        assert!(sig.install_type.is_none());
        assert!(sig.install_time.is_none());
    }

    #[test]
    fn install_signature_all_empty_is_none() {
        let mut b = builder();
        set(&mut b, "id-1", "ssi", "1");
        set(&mut b, "", "", "");
        assert!(b.install_signature.is_none());
    }
}
