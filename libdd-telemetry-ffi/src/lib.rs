// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0
#![cfg_attr(not(test), deny(clippy::panic))]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::expect_used))]
#![cfg_attr(not(test), deny(clippy::todo))]
#![cfg_attr(not(test), deny(clippy::unimplemented))]

pub mod builder;
pub mod worker_handle;

#[allow(unused_macros)]
macro_rules! c_setters {
    (
        object_name => $object_name:ident,
        object_type => $object_ty:ty,
        property_type => $property_type:ty,
        property_type_name_snakecase => $property_type_name_snakecase:ident,
        property_type_name_camel_case => $property_type_name_camel_case:ident,
        convert_fn => $convert_fn:expr,
        SETTERS { $($path:ident $(. $path_rest:ident)*),+ $(,)? }
    ) => {
        paste::paste! {
            $(
                #[unsafe(no_mangle)]
                #[allow(clippy::missing_safety_doc)]
                pub unsafe extern "C" fn [<ddog_ $object_name _with_ $property_type_name_snakecase _ $path $(_ $path_rest)* >](
                    $object_name: &mut $object_ty,
                    param: $property_type,
                ) -> ffi::MaybeError {
                    $object_name . $path $(.  $path_rest)* = crate::try_c!($convert_fn (param));
                    ffi::MaybeError::None
                }
            )+

            #[repr(C)]
            #[allow(dead_code)]
            pub enum [<$object_ty $property_type_name_camel_case Property >] {
                $([< $path:camel $($path_rest:camel)* >],)+
            }

            #[unsafe(no_mangle)]
            #[allow(clippy::missing_safety_doc)]
            #[doc=concat!(
                "\n Sets a property from it's string value.\n\n",
                " Available properties:\n\n",
                $(" * ", stringify!($path $(. $path_rest)*) , "\n\n",)+
            )]
            pub unsafe extern "C" fn [<ddog_ $object_name _with_property_ $property_type_name_snakecase>](
                $object_name: &mut $object_ty,
                property: [<$object_ty $property_type_name_camel_case Property >],
                param: $property_type,
            ) -> ffi::MaybeError {
                use [<$object_ty $property_type_name_camel_case Property >] ::*;
                match property {
                    $(
                        [< $path:camel $($path_rest:camel)* >] => {
                            $object_name . $path $(.  $path_rest)* = crate::try_c!($convert_fn (param));
                        }
                    )+
                }
                ffi::MaybeError::None
            }

            #[unsafe(no_mangle)]
            #[allow(clippy::missing_safety_doc)]
            #[doc=concat!(
                "\n Sets a property from it's string value.\n\n",
                " Available properties:\n\n",
                $(
                    " * ", stringify!($path $(. $path_rest)*) , "\n\n",
                )+
            )]
            pub unsafe extern "C" fn [<ddog_ $object_name _with_ $property_type_name_snakecase _named_property>](
                $object_name: &mut $object_ty,
                property: ffi::CharSlice,
                param: $property_type,
            ) -> ffi::MaybeError {
                let property = crate::try_c!(property.try_to_utf8());
                match property {
                    $(
                        stringify!($path $(. $path_rest)*) => {
                            $object_name . $path $(.  $path_rest)* = crate::try_c!($convert_fn (param));
                        }
                    )+
                    // TODO this is an error
                    _ => return ffi::MaybeError::None,
                }
                ffi::MaybeError::None
            }
        }

    };
}

#[macro_export]
macro_rules! try_c {
    ($failable:expr) => {
        match $failable {
            Ok(o) => o,
            Err(e) => return ffi::MaybeError::Some(libdd_types_ffi::Error::from(format!("{e:?}"))),
        }
    };
}

/// Runs `$body` (which evaluates to a `MaybeError`) and turns a panic into an error return,
/// so it never unwinds across the FFI boundary.
///
/// Differs from the `catch_panic!` in `libdd-data-pipeline-ffi`, which takes an explicit error
/// value, only logs the panic message through `tracing`, and is a no-op without its
/// `catch_panic` feature. This one always catches, and returns the panic message to the caller in
/// the `MaybeError`. `wrap_with_void_ffi_result!` from `libdd-types-ffi` isn't used because it
/// returns a `VoidResult`, while the telemetry handle API returns `MaybeError`.
macro_rules! catch_panic {
    ($body:block) => {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> ffi::MaybeError {
            $body
        })) {
            Ok(ret) => ret,
            Err(info) => {
                let msg = if let Some(s) = info.downcast_ref::<String>() {
                    s.as_str()
                } else if let Some(s) = info.downcast_ref::<&str>() {
                    s
                } else {
                    "unable to retrieve panic context"
                };
                ffi::MaybeError::Some(libdd_types_ffi::Error::from(format!(
                    "{} panicked: {msg}",
                    function_name!()
                )))
            }
        }
    };
}

#[allow(unused_imports)]
pub(crate) use c_setters;
pub(crate) use catch_panic;

#[cfg(test)]
mod tests {
    use crate::{builder::*, worker_handle::*};
    use ffi::MaybeError;
    use ffi::tags::{PushTagResult, ddog_Vec_Tag_new, ddog_Vec_Tag_push};
    use libdd_capabilities_impl::NativeCapabilities;
    use libdd_telemetry::{
        data::metrics::{MetricNamespace, MetricType},
        worker::TelemetryWorkerBuilder,
    };
    use libdd_types_ffi as ffi;
    use std::{mem::MaybeUninit, ptr::NonNull};

    /// Test-side alias: matches the FFI surface, which pins `C` to
    /// [`NativeCapabilities`].
    type TelemetryWorkerHandle = libdd_telemetry::worker::TelemetryWorkerHandle<NativeCapabilities>;

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_set_builder_str_param() {
        unsafe {
            let mut builder: MaybeUninit<Box<TelemetryWorkerBuilder>> = MaybeUninit::uninit();
            assert_eq!(
                ddog_telemetry_builder_instantiate(
                    NonNull::new(&mut builder).unwrap().cast(),
                    ffi::CharSlice::from("service_name"),
                    ffi::CharSlice::from("language_name"),
                    ffi::CharSlice::from("language_version"),
                    ffi::CharSlice::from("tracer_version"),
                ),
                MaybeError::None
            );
            let mut builder = builder.assume_init();

            assert_eq!(
                ddog_telemetry_builder_with_str_named_property(
                    &mut builder,
                    ffi::CharSlice::from("runtime_id"),
                    ffi::CharSlice::from("abcd")
                ),
                MaybeError::None,
            );
            assert_eq!(builder.runtime_id.as_deref(), Some("abcd"));

            assert_eq!(
                ddog_telemetry_builder_with_str_named_property(
                    &mut builder,
                    ffi::CharSlice::from("application.runtime_name"),
                    ffi::CharSlice::from("rust")
                ),
                MaybeError::None,
            );
            assert_eq!(builder.application.runtime_name.as_deref(), Some("rust"));

            assert_eq!(
                ddog_telemetry_builder_with_str_named_property(
                    &mut builder,
                    ffi::CharSlice::from("host.kernel_version"),
                    ffi::CharSlice::from("ダタドグ")
                ),
                MaybeError::None,
            );
            assert_eq!(builder.host.kernel_version.as_deref(), Some("ダタドグ"));

            assert!(
                ddog_telemetry_builder_with_str_named_property(
                    &mut builder,
                    ffi::CharSlice::from("doesnt exist"),
                    ffi::CharSlice::from("abc")
                )
                .to_std()
                .is_none(),
            );
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_set_builder_enum_param() {
        let mut builder: MaybeUninit<Box<TelemetryWorkerBuilder>> = MaybeUninit::uninit();
        unsafe {
            assert_eq!(
                ddog_telemetry_builder_instantiate(
                    NonNull::new(&mut builder).unwrap().cast(),
                    ffi::CharSlice::from("service_name"),
                    ffi::CharSlice::from("language_name"),
                    ffi::CharSlice::from("language_version"),
                    ffi::CharSlice::from("tracer_version"),
                ),
                MaybeError::None,
            );
            let mut builder = builder.assume_init();

            assert_eq!(
                ddog_telemetry_builder_with_property_str(
                    &mut builder,
                    TelemetryWorkerBuilderStrProperty::RuntimeId,
                    ffi::CharSlice::from("abcd")
                ),
                MaybeError::None,
            );
            assert_eq!(builder.runtime_id.as_deref(), Some("abcd"));

            assert_eq!(
                ddog_telemetry_builder_with_property_str(
                    &mut builder,
                    TelemetryWorkerBuilderStrProperty::SessionId,
                    ffi::CharSlice::from("sess-1")
                ),
                MaybeError::None,
            );
            assert_eq!(builder.config.session_id.as_deref(), Some("sess-1"));
            assert_eq!(
                ddog_telemetry_builder_with_property_str(
                    &mut builder,
                    TelemetryWorkerBuilderStrProperty::RootSessionId,
                    ffi::CharSlice::from("root-9")
                ),
                MaybeError::None,
            );
            assert_eq!(builder.config.root_session_id.as_deref(), Some("root-9"));
            assert_eq!(
                ddog_telemetry_builder_with_property_str(
                    &mut builder,
                    TelemetryWorkerBuilderStrProperty::ParentSessionId,
                    ffi::CharSlice::from("parent-2")
                ),
                MaybeError::None,
            );
            assert_eq!(
                builder.config.parent_session_id.as_deref(),
                Some("parent-2")
            );

            assert_eq!(
                ddog_telemetry_builder_with_property_str(
                    &mut builder,
                    TelemetryWorkerBuilderStrProperty::ApplicationRuntimeName,
                    ffi::CharSlice::from("rust")
                ),
                MaybeError::None,
            );
            assert_eq!(builder.application.runtime_name.as_deref(), Some("rust"));

            assert_eq!(
                ddog_telemetry_builder_with_property_str(
                    &mut builder,
                    TelemetryWorkerBuilderStrProperty::HostKernelVersion,
                    ffi::CharSlice::from("ダタドグ")
                ),
                MaybeError::None,
            );
            assert_eq!(builder.host.kernel_version.as_deref(), Some("ダタドグ"));
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_worker_run() {
        unsafe {
            let mut builder: MaybeUninit<Box<TelemetryWorkerBuilder>> = MaybeUninit::uninit();
            assert_eq!(
                ddog_telemetry_builder_instantiate(
                    NonNull::new(&mut builder).unwrap().cast(),
                    ffi::CharSlice::from("service_name"),
                    ffi::CharSlice::from("language_name"),
                    ffi::CharSlice::from("language_version"),
                    ffi::CharSlice::from("tracer_version"),
                ),
                MaybeError::None
            );
            let mut builder = builder.assume_init();

            let f = tempfile::NamedTempFile::new().unwrap();
            let url = format!("file://{}", f.path().as_os_str().to_str().unwrap());
            assert_eq!(
                ddog_telemetry_builder_with_endpoint_config_endpoint(
                    &mut builder,
                    ffi::CharSlice::from(url.as_str()),
                    ffi::CharSlice::from(""),
                    0,
                    ffi::CharSlice::from(""),
                    false,
                ),
                MaybeError::None
            );
            ddog_telemetry_builder_with_bool_config_telemetry_debug_logging_enabled(
                &mut builder,
                true,
            )
            .unwrap_none();

            let mut handle: MaybeUninit<Box<TelemetryWorkerHandle>> = MaybeUninit::uninit();
            ddog_telemetry_builder_run(builder, NonNull::new(&mut handle).unwrap().cast())
                .unwrap_none();
            let handle = handle.assume_init();

            ddog_telemetry_handle_start(&handle).unwrap_none();
            ddog_telemetry_handle_stop(&handle).unwrap_none();
            ddog_telemetry_handle_wait_for_shutdown(handle);
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_metrics_worker_run() {
        unsafe {
            let mut builder: MaybeUninit<Box<TelemetryWorkerBuilder>> = MaybeUninit::uninit();
            assert_eq!(
                ddog_telemetry_builder_instantiate(
                    NonNull::new(&mut builder).unwrap().cast(),
                    ffi::CharSlice::from("service_name"),
                    ffi::CharSlice::from("language_name"),
                    ffi::CharSlice::from("language_version"),
                    ffi::CharSlice::from("tracer_version"),
                ),
                MaybeError::None
            );
            let mut builder = builder.assume_init();

            let f = tempfile::NamedTempFile::new().unwrap();
            let url = format!("file://{}", f.path().as_os_str().to_str().unwrap());
            assert_eq!(
                ddog_telemetry_builder_with_endpoint_config_endpoint(
                    &mut builder,
                    ffi::CharSlice::from(url.as_str()),
                    ffi::CharSlice::from(""),
                    0,
                    ffi::CharSlice::from(""),
                    false,
                ),
                MaybeError::None
            );
            ddog_telemetry_builder_with_bool_config_telemetry_debug_logging_enabled(
                &mut builder,
                true,
            )
            .unwrap_none();

            let mut handle: MaybeUninit<Box<TelemetryWorkerHandle>> = MaybeUninit::uninit();
            ddog_telemetry_builder_run_metric_logs(
                builder,
                NonNull::new(&mut handle).unwrap().cast(),
            )
            .unwrap_none();
            let handle = handle.assume_init();

            assert!(matches!(
                ddog_telemetry_handle_start(&handle),
                MaybeError::None
            ));

            let mut tags = ddog_Vec_Tag_new();
            assert!(matches!(
                ddog_Vec_Tag_push(
                    &mut tags,
                    ffi::CharSlice::from("foo"),
                    ffi::CharSlice::from("bar"),
                ),
                PushTagResult::Ok
            ));

            let context_key = ddog_telemetry_handle_register_metric_context(
                &handle,
                ffi::CharSlice::from("test_metric"),
                MetricType::Count,
                tags,
                true,
                MetricNamespace::Apm,
            );
            ddog_telemetry_handle_add_point(&handle, &context_key, 1.0).unwrap_none();

            assert_eq!(ddog_telemetry_handle_stop(&handle), MaybeError::None);
            ddog_telemetry_handle_wait_for_shutdown(handle);
        }
    }

    /// Builds a worker through the telemetry FFI, spawns it through the shared-runtime FFI,
    /// and drives it through the telemetry handle: the full C flow without a dedicated thread.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_worker_run_on_shared_runtime() {
        use libdd_shared_runtime::{BlockingRuntime, ForkSafeRuntime, SharedRuntime, WorkerHandle};
        use libdd_shared_runtime_ffi::{
            DynWorker, ddog_shared_runtime_shutdown, ddog_shared_runtime_spawn_worker,
            ddog_shared_runtime_worker_stop,
        };

        unsafe {
            let mut builder: MaybeUninit<Box<TelemetryWorkerBuilder>> = MaybeUninit::uninit();
            assert_eq!(
                ddog_telemetry_builder_instantiate(
                    NonNull::new(&mut builder).unwrap().cast(),
                    ffi::CharSlice::from("service_name"),
                    ffi::CharSlice::from("language_name"),
                    ffi::CharSlice::from("language_version"),
                    ffi::CharSlice::from("tracer_version"),
                ),
                MaybeError::None
            );
            let mut builder = builder.assume_init();

            let f = tempfile::NamedTempFile::new().unwrap();
            let url = format!("file://{}", f.path().as_os_str().to_str().unwrap());
            assert_eq!(
                ddog_telemetry_builder_with_endpoint_config_endpoint(
                    &mut builder,
                    ffi::CharSlice::from(url.as_str()),
                    ffi::CharSlice::from(""),
                    0,
                    ffi::CharSlice::from(""),
                    false,
                ),
                MaybeError::None
            );

            let runtime = ForkSafeRuntime::new().unwrap();
            let mut handle: MaybeUninit<Box<TelemetryWorkerHandle>> = MaybeUninit::uninit();
            let mut worker: MaybeUninit<*mut DynWorker> = MaybeUninit::uninit();
            ddog_telemetry_builder_build_worker(
                builder,
                NonNull::new(&mut handle).unwrap().cast(),
                NonNull::new(&mut worker).unwrap().cast(),
            )
            .unwrap_none();
            let handle = handle.assume_init();
            let worker = worker.assume_init();

            let mut worker_handle: MaybeUninit<*mut WorkerHandle> = MaybeUninit::uninit();
            if let Some(err) = ddog_shared_runtime_spawn_worker(
                Some(&runtime),
                Some(Box::from_raw(worker)),
                NonNull::new_unchecked(worker_handle.as_mut_ptr()),
            ) {
                panic!("spawn failed: {:?}", err.code);
            }
            let worker_handle = worker_handle.assume_init();

            ddog_telemetry_handle_start(&handle).unwrap_none();
            // A stats round-trip proves the worker processes actions on the shared runtime.
            runtime.block_on(handle.stats().unwrap()).unwrap().unwrap();

            ddog_telemetry_handle_stop(&handle).unwrap_none();
            // Stats again: the mailbox is ordered, so receiving it proves Stop was processed.
            runtime.block_on(handle.stats().unwrap()).unwrap().unwrap();

            // The handle has no runtime in this mode: waiting returns instead of blocking
            // forever. The call also consumes the handle.
            ddog_telemetry_handle_wait_for_shutdown(handle);
            // Stop the worker through the shared runtime: it pauses the worker, runs the
            // shutdown flush, and unregisters it.
            if let Some(err) = ddog_shared_runtime_worker_stop(
                Some(&runtime),
                Some(Box::from_raw(worker_handle)),
                10_000,
            ) {
                panic!("stop failed: {:?}", err.code);
            }
            let err = ddog_shared_runtime_shutdown(Some(&runtime), 10_000);
            assert!(err.is_none(), "{:?}", err.map(|e| e.code));
        }
    }

    /// Builds a worker around a shared mutable metadata handle set through its own FFI, and
    /// proves the handle drives the worker identity: the runtime id set on the metadata shows
    /// up in the telemetry payloads.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_worker_shares_mutable_metadata() {
        use libdd_types_ffi::mutable_metadata::{
            ddog_mutable_metadata_free, ddog_mutable_metadata_new,
            ddog_mutable_metadata_set_runtime_id,
        };

        unsafe {
            // A handle created and updated through the mutable metadata FFI.
            let mut metadata: MaybeUninit<
                Box<libdd_types::mutable_metadata::MutableMetadataHandle>,
            > = MaybeUninit::uninit();
            ddog_mutable_metadata_new(NonNull::new_unchecked(metadata.as_mut_ptr().cast()));
            let metadata = metadata.assume_init();
            let rt_id = "meta-shared-rt-id";
            assert!(matches!(
                ddog_mutable_metadata_set_runtime_id(Some(&metadata), ffi::CharSlice::from(rt_id)),
                ffi::VoidResult::Ok
            ));

            let mut builder: MaybeUninit<Box<TelemetryWorkerBuilder>> = MaybeUninit::uninit();
            assert_eq!(
                ddog_telemetry_builder_instantiate(
                    NonNull::new(&mut builder).unwrap().cast(),
                    ffi::CharSlice::from("service_name"),
                    ffi::CharSlice::from("language_name"),
                    ffi::CharSlice::from("language_version"),
                    ffi::CharSlice::from("tracer_version"),
                ),
                MaybeError::None
            );
            let mut builder = builder.assume_init();

            // A builder-level runtime id that the metadata handle overrides.
            assert_eq!(
                ddog_telemetry_builder_with_str_runtime_id(
                    &mut builder,
                    ffi::CharSlice::from("builder-ignored-id")
                ),
                MaybeError::None
            );
            ddog_telemetry_builder_set_mutable_metadata(&mut builder, Some(&metadata))
                .unwrap_none();

            let f = tempfile::NamedTempFile::new().unwrap();
            let url = format!("file://{}", f.path().as_os_str().to_str().unwrap());
            assert_eq!(
                ddog_telemetry_builder_with_endpoint_config_endpoint(
                    &mut builder,
                    ffi::CharSlice::from(url.as_str()),
                    ffi::CharSlice::from(""),
                    0,
                    ffi::CharSlice::from(""),
                    false,
                ),
                MaybeError::None
            );

            // Build and run the worker through the thread mode: the stop flush makes the
            // output deterministic.
            let mut handle: MaybeUninit<Box<TelemetryWorkerHandle>> = MaybeUninit::uninit();
            ddog_telemetry_builder_run(builder, NonNull::new(&mut handle).unwrap().cast())
                .unwrap_none();
            let handle = handle.assume_init();
            ddog_telemetry_handle_start(&handle).unwrap_none();
            ddog_telemetry_handle_stop(&handle).unwrap_none();
            ddog_telemetry_handle_wait_for_shutdown(handle);

            let output = std::fs::read_to_string(f.path()).unwrap();
            assert!(
                output.contains(&format!("\"runtime_id\":\"{rt_id}\"")),
                "payloads must carry the metadata runtime id, got: {output}"
            );

            ddog_mutable_metadata_free(metadata);
        }
    }
}
