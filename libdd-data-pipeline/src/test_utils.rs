// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Shared helpers for this crate's tests.

#[cfg(feature = "telemetry")]
use crate::trace_exporter::TelemetryConfig;
use crate::trace_exporter::{
    TraceExporter, TraceExporterBuilder, TraceExporterInputFormat, TraceExporterOutputFormat,
};
use libdd_capabilities_impl::NativeCapabilities;
use libdd_shared_runtime::ForkSafeRuntime;

pub(crate) fn build_test_exporter(
    url: String,
    dogstatsd_url: Option<String>,
    input: TraceExporterInputFormat,
    output: TraceExporterOutputFormat,
    enable_telemetry: bool,
    enable_health_metrics: bool,
) -> TraceExporter<NativeCapabilities, ForkSafeRuntime> {
    let mut builder = TraceExporterBuilder::default();
    builder
        .set_url(&url)
        .set_service("test")
        .set_env("staging")
        .set_tracer_version("v0.1")
        .set_language("nodejs")
        .set_language_version("1.0")
        .set_language_interpreter("v8")
        .set_input_format(input)
        .set_output_format(output);
    if enable_health_metrics {
        builder.enable_health_metrics();
    }
    if let Some(url) = dogstatsd_url {
        builder.set_dogstatsd_url(&url);
    }
    if enable_telemetry {
        #[cfg(feature = "telemetry")]
        builder.enable_telemetry(TelemetryConfig {
            heartbeat: 100,
            ..Default::default()
        });
    }
    builder.build().unwrap()
}
