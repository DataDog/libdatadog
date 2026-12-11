// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! C bindings for external observations: exporter measurements returned to the caller
//! instead of being delivered by the native telemetry client.
//!
//! This whole module is the `external-observations` feature.

use crate::error::{ExporterError, ExporterErrorCode as ErrorCode};
use crate::response::ExporterResponse;
use crate::trace_exporter::{TraceExporter, TraceExporterConfig};
use crate::tracer::TracerTraceChunks;
use crate::tracer_v1::TracerTraceChunksV1;
use crate::{catch_panic, gen_error};
use libdd_data_pipeline::trace_exporter::TraceExporterBuilder;
use libdd_data_pipeline::trace_exporter::observations::TraceExporterObservations;
use libdd_shared_runtime::ForkSafeRuntime;
use libdd_trace_utils::span::span_pool::PooledChunks;
use std::ptr::NonNull;
use tokio_util::sync::CancellationToken as TokioCancellationToken;

/// Select external observation delivery and disable native telemetry delivery.
///
/// # Safety
/// `config`, when non-null, must be a live, exclusively borrowed configuration.
#[deprecated(note = "Use ddog_trace_exporter_builder_enable_observations instead")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_trace_exporter_config_enable_observations(
    config: Option<&mut TraceExporterConfig>,
) -> Option<Box<ExporterError>> {
    catch_panic!(
        if let Some(config) = config {
            config.observations = true;
            None
        } else {
            gen_error!(ErrorCode::InvalidArgument)
        },
        gen_error!(ErrorCode::Panic)
    )
}

/// Select external observation delivery and disable native telemetry delivery on a
/// builder. Builder counterpart of `ddog_trace_exporter_config_enable_observations`.
///
/// # Safety
/// `builder`, when non-null, must be a live, exclusively borrowed builder.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_trace_exporter_builder_enable_observations(
    builder: Option<&mut TraceExporterBuilder<ForkSafeRuntime>>,
) -> Option<Box<ExporterError>> {
    catch_panic!(
        if let Some(builder) = builder {
            builder.enable_observations();
            None
        } else {
            gen_error!(ErrorCode::InvalidArgument)
        },
        gen_error!(ErrorCode::Panic)
    )
}

/// Send chunks with caller-owned observations on success, failure, or cancellation.
/// Native telemetry is not submitted for this operation. Both outputs are initialised
/// before validation; invalid input and contained panics leave zero observations.
/// `chunks` is consumed on every return, including invalid arguments and panics.
/// `response_out` may be null, in which case the agent response is dropped. `observations_out`
/// is required: a null pointer returns `InvalidArgument`.
///
/// # Safety
/// Non-null pointers must be valid for their types. Output slots must be writable,
/// unaliased, and contain no live owned response. Free a returned response with
/// `ddog_trace_exporter_response_free`; observations require no cleanup.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_trace_exporter_send_trace_chunks_observed(
    exporter: Option<&TraceExporter>,
    chunks: Option<Box<TracerTraceChunks>>,
    response_out: Option<NonNull<Option<Box<ExporterResponse>>>>,
    observations_out: Option<NonNull<TraceExporterObservations>>,
    cancel: Option<&TokioCancellationToken>,
) -> Option<Box<ExporterError>> {
    if let Some(out) = response_out {
        unsafe {
            out.as_ptr().write(None);
        }
    }
    let Some(mut observations_out) = observations_out else {
        return gen_error!(ErrorCode::InvalidArgument);
    };
    unsafe {
        observations_out
            .as_ptr()
            .write(TraceExporterObservations::default());
    }
    let observations_out = unsafe { observations_out.as_mut() };
    catch_panic!(
        {
            let (Some(exporter), Some(chunks)) = (exporter, chunks) else {
                return gen_error!(ErrorCode::InvalidArgument);
            };
            let (result, report) =
                exporter.send_trace_chunks_observed(PooledChunks::unpooled(chunks.0), cancel);
            *observations_out = report;
            match result {
                Ok(response) => {
                    if let Some(out) = response_out {
                        unsafe {
                            out.as_ptr()
                                .write(Some(Box::new(ExporterResponse::from(response))));
                        }
                    }
                    None
                }
                Err(error) => Some(Box::new(ExporterError::from(error))),
            }
        },
        {
            *observations_out = TraceExporterObservations::default();
            gen_error!(ErrorCode::Panic)
        }
    )
}

/// V1 counterpart of [`ddog_trace_exporter_send_trace_chunks_observed`], sending chunks built
/// with the `ddog_tracer_span_v1_*` and `ddog_tracer_trace_chunks_v1_*` functions. Same output,
/// ownership and safety contract.
/// `response_out` may be null, in which case the agent response is dropped. `observations_out`
/// is required: a null pointer returns `InvalidArgument`.
///
/// # Safety
/// Non-null pointers must be valid for their types. Output slots must be writable,
/// unaliased, and contain no live owned response. Free a returned response with
/// `ddog_trace_exporter_response_free`; observations require no cleanup.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_trace_exporter_send_trace_chunks_v1_observed(
    exporter: Option<&TraceExporter>,
    chunks: Option<Box<TracerTraceChunksV1>>,
    response_out: Option<NonNull<Option<Box<ExporterResponse>>>>,
    observations_out: Option<NonNull<TraceExporterObservations>>,
    cancel: Option<&TokioCancellationToken>,
) -> Option<Box<ExporterError>> {
    if let Some(out) = response_out {
        unsafe {
            out.as_ptr().write(None);
        }
    }
    let Some(mut observations_out) = observations_out else {
        return gen_error!(ErrorCode::InvalidArgument);
    };
    unsafe {
        observations_out
            .as_ptr()
            .write(TraceExporterObservations::default());
    }
    let observations_out = unsafe { observations_out.as_mut() };
    catch_panic!(
        {
            let (Some(exporter), Some(chunks)) = (exporter, chunks) else {
                return gen_error!(ErrorCode::InvalidArgument);
            };
            let (result, report) =
                exporter.send_trace_chunks_observed_v1(chunks.into_pooled(), cancel);
            *observations_out = report;
            match result {
                Ok(response) => {
                    if let Some(out) = response_out {
                        unsafe {
                            out.as_ptr()
                                .write(Some(Box::new(ExporterResponse::from(response))));
                        }
                    }
                    None
                }
                Err(error) => Some(Box::new(ExporterError::from(error))),
            }
        },
        {
            *observations_out = TraceExporterObservations::default();
            gen_error!(ErrorCode::Panic)
        }
    )
}

#[cfg(test)]
#[allow(deprecated)]
mod tests {
    use super::*;
    use crate::trace_exporter::{
        ddog_trace_exporter_config_free, ddog_trace_exporter_config_new,
        ddog_trace_exporter_config_set_url, ddog_trace_exporter_free, ddog_trace_exporter_new,
    };
    use httpmock::prelude::*;
    use libdd_trace_utils::span::v04::SpanBytes;
    use libdd_types_ffi::CharSlice;
    use std::mem::MaybeUninit;

    /// Build an exporter with observations enabled, pointing at `url`.
    unsafe fn observed_exporter(url: &str) -> Box<TraceExporter> {
        unsafe {
            let mut config: MaybeUninit<Box<TraceExporterConfig>> = MaybeUninit::uninit();
            ddog_trace_exporter_config_new(NonNull::new_unchecked(&mut config).cast());
            let mut config = config.assume_init();
            assert!(
                ddog_trace_exporter_config_set_url(Some(config.as_mut()), CharSlice::from(url))
                    .is_none()
            );
            assert!(
                ddog_trace_exporter_config_enable_observations(Some(config.as_mut())).is_none()
            );
            let mut exporter: MaybeUninit<Box<TraceExporter>> = MaybeUninit::uninit();
            let error = ddog_trace_exporter_new(
                NonNull::new_unchecked(&mut exporter).cast(),
                Some(config.as_ref()),
            );
            assert!(error.is_none());
            ddog_trace_exporter_config_free(config);
            exporter.assume_init()
        }
    }

    fn one_span_chunks() -> Option<Box<TracerTraceChunks>> {
        Some(Box::new(TracerTraceChunks(vec![
            vec![SpanBytes::default()],
        ])))
    }

    #[test]
    fn enable_observations_requires_a_config_and_sets_the_flag() {
        unsafe {
            let error = ddog_trace_exporter_config_enable_observations(None);
            assert_eq!(error.unwrap().code, ErrorCode::InvalidArgument);

            let mut config = TraceExporterConfig::default();
            assert!(!config.observations);
            assert!(ddog_trace_exporter_config_enable_observations(Some(&mut config)).is_none());
            assert!(config.observations);
        }
    }

    #[test]
    fn builder_enable_observations_requires_a_builder_and_sets_the_flag() {
        unsafe {
            let error = ddog_trace_exporter_builder_enable_observations(None);
            assert_eq!(error.unwrap().code, ErrorCode::InvalidArgument);

            let mut builder = TraceExporterBuilder::<ForkSafeRuntime>::default();
            let before = format!("{builder:?}");
            assert!(ddog_trace_exporter_builder_enable_observations(Some(&mut builder)).is_none());
            let mut expected = TraceExporterBuilder::<ForkSafeRuntime>::default();
            expected.enable_observations();
            assert_eq!(format!("{builder:?}"), format!("{expected:?}"));
            assert_ne!(format!("{builder:?}"), before);
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn builder_built_exporter_supports_observed_sends() {
        use crate::trace_exporter::builder::{
            ddog_trace_exporter_builder_build, ddog_trace_exporter_builder_new,
            ddog_trace_exporter_builder_set_url,
        };
        unsafe {
            let server = MockServer::start();
            let traces = server.mock(|when, then| {
                when.method(POST).path("/v0.4/traces");
                then.status(200).body("{}");
            });
            let mut builder: MaybeUninit<Box<TraceExporterBuilder<ForkSafeRuntime>>> =
                MaybeUninit::uninit();
            ddog_trace_exporter_builder_new(NonNull::new_unchecked(&mut builder).cast());
            let mut builder = builder.assume_init();
            let url = server.base_url();
            assert!(
                ddog_trace_exporter_builder_set_url(
                    Some(builder.as_mut()),
                    CharSlice::from(url.as_str())
                )
                .is_none()
            );
            assert!(
                ddog_trace_exporter_builder_enable_observations(Some(builder.as_mut())).is_none()
            );
            let mut exporter: MaybeUninit<Box<TraceExporter>> = MaybeUninit::uninit();
            assert!(
                ddog_trace_exporter_builder_build(
                    Some(builder),
                    NonNull::new_unchecked(&mut exporter).cast()
                )
                .is_none()
            );
            let exporter = exporter.assume_init();

            let mut report = MaybeUninit::<TraceExporterObservations>::uninit();
            let error = ddog_trace_exporter_send_trace_chunks_observed(
                Some(exporter.as_ref()),
                one_span_chunks(),
                None,
                NonNull::new(report.as_mut_ptr()),
                None,
            );
            assert!(error.is_none());
            traces.assert_calls(1);
            assert_eq!(report.assume_init().status_code, 200);
            ddog_trace_exporter_free(exporter);
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn observed_send_fills_the_report_and_response_on_success() {
        unsafe {
            let server = MockServer::start();
            let traces = server.mock(|when, then| {
                when.method(POST).path("/v0.4/traces");
                then.status(200).body("{}");
            });
            let exporter = observed_exporter(&server.base_url());

            let mut response = MaybeUninit::<Option<Box<ExporterResponse>>>::uninit();
            let mut report = MaybeUninit::<TraceExporterObservations>::uninit();
            let error = ddog_trace_exporter_send_trace_chunks_observed(
                Some(exporter.as_ref()),
                one_span_chunks(),
                NonNull::new(response.as_mut_ptr()),
                NonNull::new(report.as_mut_ptr()),
                None,
            );
            assert!(error.is_none());
            assert!(response.assume_init().is_some());
            let report = report.assume_init();
            traces.assert_calls(1);
            assert_eq!((report.status_code, report.responses_count), (200, 1));
            assert_eq!(report.requests_count, 1);
            assert_eq!(report.chunks_sent, 1);
            assert_eq!(report.spans_enqueued_for_serialization, 1);
            assert!(report.bytes_sent > 0);
            assert_eq!(report.errors_status_code, 0);
            assert_eq!(report.chunks_dropped_send_failure, 0);

            ddog_trace_exporter_free(exporter);
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn observed_send_fills_the_report_when_the_send_fails() {
        unsafe {
            let server = MockServer::start();
            server.mock(|when, then| {
                when.method(POST).path("/v0.4/traces");
                then.status(503).body("{}");
            });
            let exporter = observed_exporter(&server.base_url());

            let mut response = MaybeUninit::<Option<Box<ExporterResponse>>>::uninit();
            let mut report = MaybeUninit::<TraceExporterObservations>::uninit();
            let error = ddog_trace_exporter_send_trace_chunks_observed(
                Some(exporter.as_ref()),
                one_span_chunks(),
                NonNull::new(response.as_mut_ptr()),
                NonNull::new(report.as_mut_ptr()),
                None,
            );
            assert!(error.is_some());
            assert!(response.assume_init().is_none());
            let report = report.assume_init();
            assert_eq!((report.status_code, report.responses_count), (503, 1));
            assert!(report.requests_count > 1);
            assert_eq!(report.errors_status_code, 1);
            assert_eq!(report.chunks_sent, 0);
            assert_eq!(report.chunks_dropped_send_failure, 1);
            assert_eq!(report.spans_dropped_api_error, 1);
            assert_eq!(report.bytes_sent, 0);

            ddog_trace_exporter_free(exporter);
        }
    }

    #[test]
    fn observation_outputs_are_initialised_on_invalid_arguments() {
        unsafe {
            let mut response = MaybeUninit::<Option<Box<ExporterResponse>>>::uninit();
            let mut report = MaybeUninit::<TraceExporterObservations>::uninit();
            let error = ddog_trace_exporter_send_trace_chunks_observed(
                None,
                None,
                NonNull::new(response.as_mut_ptr()),
                NonNull::new(report.as_mut_ptr()),
                None,
            );
            assert_eq!(error.unwrap().code, ErrorCode::InvalidArgument);
            assert!(response.assume_init().is_none());
            let report = report.assume_init();
            assert_eq!(report.requests_count, 0);
            assert_eq!(report.status_code, 0);
            assert_eq!(report.bytes_sent, 0);
        }
    }
}
