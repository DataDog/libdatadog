// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Publishes an OTel process context before crashing.
//!
//! The collector reads the process context from the parent's `/proc/<ppid>/mem`
//! (the mapping is `MADV_DONTFORK` so it is not inherited by the fork) and
//! emits the protobuf payload to the receiver, which decodes it into the crash
//! report's `experimental.otel_process_context`.

use crate::modes::behavior::Behavior;
use libdd_crashtracker::CrashtrackerConfiguration;
use std::path::Path;

pub const SERVICE_NAME: &str = "crashtest-service";
pub const SDK_LANGUAGE: &str = "rust";
pub const SDK_VERSION: &str = "0.42.0";
pub const EXTRA_ATTR_KEY: &str = "custom.tag";
pub const EXTRA_ATTR_VALUE: &str = "hello-from-process-ctx";

pub struct Test;

impl Behavior for Test {
    fn setup(
        &self,
        _output_dir: &Path,
        config: &mut CrashtrackerConfiguration,
    ) -> anyhow::Result<()> {
        // Thread collection must be enabled so that the collector opens a
        // ProcMemReader (via ptrace), which is then reused to read the
        // process context mapping.
        config.set_collect_all_threads(true);
        config.set_collect_otel_contexts(true);
        Ok(())
    }

    fn pre(&self, _output_dir: &Path) -> anyhow::Result<()> {
        Ok(())
    }

    fn post(&self, _output_dir: &Path) -> anyhow::Result<()> {
        #[cfg(target_os = "linux")]
        {
            use libdd_trace_protobuf::opentelemetry::proto::common::v1::{
                AnyValue, KeyValue, ProcessContext, any_value,
            };
            use libdd_trace_protobuf::opentelemetry::proto::resource::v1::Resource;

            let context = ProcessContext {
                resource: Some(Resource {
                    attributes: vec![
                        KeyValue {
                            key: "service.name".to_string(),
                            value: Some(AnyValue {
                                value: Some(any_value::Value::StringValue(
                                    SERVICE_NAME.to_string(),
                                )),
                            }),
                            key_ref: 0,
                        },
                        KeyValue {
                            key: "telemetry.sdk.language".to_string(),
                            value: Some(AnyValue {
                                value: Some(any_value::Value::StringValue(
                                    SDK_LANGUAGE.to_string(),
                                )),
                            }),
                            key_ref: 0,
                        },
                        KeyValue {
                            key: "telemetry.sdk.version".to_string(),
                            value: Some(AnyValue {
                                value: Some(any_value::Value::StringValue(SDK_VERSION.to_string())),
                            }),
                            key_ref: 0,
                        },
                    ],
                    dropped_attributes_count: 0,
                    entity_refs: vec![],
                }),
                extra_attributes: vec![KeyValue {
                    key: EXTRA_ATTR_KEY.to_string(),
                    value: Some(AnyValue {
                        value: Some(any_value::Value::StringValue(EXTRA_ATTR_VALUE.to_string())),
                    }),
                    key_ref: 0,
                }],
            };

            libdd_library_config::otel_process_ctx::publish(&context)
                .expect("failed to publish OTel process context");
        }
        Ok(())
    }
}
