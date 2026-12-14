// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Publishes an OTel process context and thread context before crashing.

use crate::modes::behavior::Behavior;
use libdd_crashtracker::CrashtrackerConfiguration;
use std::path::Path;

pub const SERVICE_NAME: &str = "crashtest-service";
pub const SDK_LANGUAGE: &str = "rust";
pub const SDK_VERSION: &str = "0.42.0";
pub const EXTRA_ATTR_KEY: &str = "custom.tag";
pub const EXTRA_ATTR_VALUE: &str = "hello-from-process-ctx";
pub const INT_ATTR_KEY: &str = "process.pid";
pub const INT_ATTR_VALUE: i64 = 42;
pub const DOUBLE_ATTR_KEY: &str = "sampling.rate";
pub const DOUBLE_ATTR_VALUE: f64 = 0.75;
pub const BOOL_ATTR_KEY: &str = "telemetry.auto_configured";
pub const BOOL_ATTR_VALUE: bool = true;
pub const ARRAY_ATTR_KEY: &str = "service.tags";
pub const ARRAY_ATTR_VALUE: &[&str] = &["env:staging", "version:1.2.3"];

pub struct Test;

impl Behavior for Test {
    fn setup(
        &self,
        _output_dir: &Path,
        config: &mut CrashtrackerConfiguration,
    ) -> anyhow::Result<()> {
        config.set_collect_all_threads(true);
        config.set_collect_otel_thread_contexts(true);
        config.set_collect_otel_process_context(true);
        Ok(())
    }

    fn pre(&self, _output_dir: &Path) -> anyhow::Result<()> {
        Ok(())
    }

    fn post(&self, _output_dir: &Path) -> anyhow::Result<()> {
        #[cfg(target_os = "linux")]
        {
            use libdd_trace_protobuf::opentelemetry::proto::common::v1::{
                AnyValue, ArrayValue, KeyValue, ProcessContext, any_value,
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
                        KeyValue {
                            key: INT_ATTR_KEY.to_string(),
                            value: Some(AnyValue {
                                value: Some(any_value::Value::IntValue(INT_ATTR_VALUE)),
                            }),
                            key_ref: 0,
                        },
                        KeyValue {
                            key: DOUBLE_ATTR_KEY.to_string(),
                            value: Some(AnyValue {
                                value: Some(any_value::Value::DoubleValue(DOUBLE_ATTR_VALUE)),
                            }),
                            key_ref: 0,
                        },
                        KeyValue {
                            key: BOOL_ATTR_KEY.to_string(),
                            value: Some(AnyValue {
                                value: Some(any_value::Value::BoolValue(BOOL_ATTR_VALUE)),
                            }),
                            key_ref: 0,
                        },
                        KeyValue {
                            key: ARRAY_ATTR_KEY.to_string(),
                            value: Some(AnyValue {
                                value: Some(any_value::Value::ArrayValue(ArrayValue {
                                    values: ARRAY_ATTR_VALUE
                                        .iter()
                                        .map(|s| AnyValue {
                                            value: Some(any_value::Value::StringValue(
                                                s.to_string(),
                                            )),
                                        })
                                        .collect(),
                                })),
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
