// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::data::*;
use alloc::vec::Vec;
use serde::Serialize;

#[derive(Serialize, Debug)]
pub struct Telemetry<'a> {
    pub api_version: ApiVersion,
    pub tracer_time: u64,
    pub runtime_id: &'a str,
    pub seq_id: u64,
    pub application: &'a Application,
    pub host: &'a Host,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<&'a str>,
    #[serde(flatten)]
    pub payload: &'a Payload,
}

#[derive(Serialize, Debug)]
#[serde(tag = "request_type", content = "payload")]
#[serde(rename_all = "kebab-case")]
pub enum Payload {
    AppStarted(AppStarted),
    AppDependenciesLoaded(AppDependenciesLoaded),
    AppIntegrationsChange(AppIntegrationsChange),
    AppProductChange(AppProductChange),
    AppClientConfigurationChange(AppClientConfigurationChange),
    AppEndpoints(AppEndpoints),
    AppHeartbeat(#[serde(skip_serializing)] ()),
    AppClosing(#[serde(skip_serializing)] ()),
    GenerateMetrics(GenerateMetrics),
    Sketches(Distributions),
    Logs(Logs),
    MessageBatch(Vec<Payload>),
    AppExtendedHeartbeat(AppStarted),
}

impl Payload {
    pub fn request_type(&self) -> &'static str {
        use Payload::*;
        match self {
            AppStarted(_) => "app-started",
            AppDependenciesLoaded(_) => "app-dependencies-loaded",
            AppIntegrationsChange(_) => "app-integrations-change",
            AppProductChange(_) => "app-product-change",
            AppClientConfigurationChange(_) => "app-client-configuration-change",
            AppEndpoints(_) => "app-endpoints",
            AppHeartbeat(_) => "app-heartbeat",
            AppClosing(_) => "app-closing",
            GenerateMetrics(_) => "generate-metrics",
            Sketches(_) => "sketches",
            Logs(_) => "logs",
            MessageBatch(_) => "message-batch",
            AppExtendedHeartbeat(_) => "app-extended-heartbeat",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{
        string::{String, ToString},
        vec,
    };
    use serde_json::json;

    #[cfg_attr(miri, ignore = "pure serde serialization; no unsafe in path")]
    #[test]
    fn test_app_started_install_signature_serialization() {
        let payload = Payload::AppStarted(AppStarted {
            configuration: Vec::new(),
            dependencies: Vec::new(),
            integrations: Vec::new(),
            install_signature: Some(InstallSignature {
                install_id: Some("id-1".to_string()),
                install_type: Some("ssi".to_string()),
                install_time: None,
            }),
            products: Default::default(),
            error: None,
        });

        let serialized = serde_json::to_value(&payload).unwrap();

        assert_eq!(
            serialized["payload"]["install_signature"],
            json!({
                "install_id": "id-1",
                "install_type": "ssi",
                "install_time": null
            })
        );
    }

    #[test]
    fn test_app_started_serialization() {
        let payload = Payload::AppStarted(AppStarted {
            configuration: vec![
                Configuration {
                    name: "sampling_rate".to_string(),
                    value: Some("0.5".to_string()),
                    origin: ConfigurationOrigin::EnvVar,
                    config_id: Some("config-123".to_string()),
                    seq_id: Some(42),
                },
                Configuration {
                    name: "log_level".to_string(),
                    value: Some("debug".to_string()),
                    origin: ConfigurationOrigin::Code,
                    config_id: None,
                    seq_id: None,
                },
            ],
            dependencies: Vec::new(),
            integrations: Vec::new(),
            install_signature: None,
            products: Default::default(),
            error: None,
        });

        let serialized = serde_json::to_value(&payload).unwrap();

        let expected = json!({
            "request_type": "app-started",
            "payload": {
                "configuration": [
                    {
                        "name": "sampling_rate",
                        "value": "0.5",
                        "origin": "env_var",
                        "config_id": "config-123",
                        "seq_id": 42
                    },
                    {
                        "name": "log_level",
                        "value": "debug",
                        "origin": "code",
                        "config_id": null,
                        "seq_id": null
                    }
                ],
                "dependencies": [],
                "integrations": []
            }
        });

        assert_eq!(serialized, expected);
    }

    #[cfg_attr(miri, ignore = "pure serde serialization; no unsafe in path")]
    #[test]
    fn test_app_dependencies_loaded_serialization() {
        let payload = Payload::AppDependenciesLoaded(AppDependenciesLoaded {
            dependencies: vec![
                Dependency {
                    name: "tokio".to_string(),
                    version: Some("1.32.0".to_string()),
                    ..Default::default()
                },
                Dependency {
                    name: "serde".to_string(),
                    ..Default::default()
                },
            ],
        });

        let serialized = serde_json::to_value(&payload).unwrap();

        let expected = json!({
            "request_type": "app-dependencies-loaded",
            "payload": {
                "dependencies": [
                    {
                        "name": "tokio",
                        "version": "1.32.0",
                        "hash": null,
                        "metadata": null
                    },
                    {
                        "name": "serde",
                        "version": null,
                        "hash": null,
                        "metadata": null
                    }
                ]
            }
        });

        assert_eq!(serialized, expected);
    }

    #[cfg_attr(miri, ignore = "pure serde serialization; no unsafe in path")]
    #[test]
    fn test_app_integrations_change_serialization() {
        let payload = Payload::AppIntegrationsChange(AppIntegrationsChange {
            integrations: vec![
                Integration {
                    name: "postgres".to_string(),
                    enabled: true,
                    version: Some("0.19.0".to_string()),
                    compatible: Some(true),
                    auto_enabled: Some(false),
                    ..Default::default()
                },
                Integration {
                    name: "redis".to_string(),
                    enabled: false,
                    version: None,
                    compatible: None,
                    auto_enabled: None,
                    error: Some("patch failed: boom".to_string()),
                },
            ],
        });

        let serialized = serde_json::to_value(&payload).unwrap();

        let expected = json!({
            "request_type": "app-integrations-change",
            "payload": {
                "integrations": [
                    {
                        "name": "postgres",
                        "enabled": true,
                        "version": "0.19.0",
                        "compatible": true,
                        "auto_enabled": false,
                        "error": null
                    },
                    {
                        "name": "redis",
                        "enabled": false,
                        "version": null,
                        "compatible": null,
                        "auto_enabled": null,
                        "error": "patch failed: boom"
                    }
                ]
            }
        });

        assert_eq!(serialized, expected);
    }

    #[cfg_attr(miri, ignore = "pure serde serialization; no unsafe in path")]
    #[test]
    fn test_app_client_configuration_change_serialization() {
        let payload = Payload::AppClientConfigurationChange(AppClientConfigurationChange {
            configuration: vec![Configuration {
                name: "timeout".to_string(),
                value: Some("30s".to_string()),
                origin: ConfigurationOrigin::RemoteConfig,
                config_id: Some("remote-1".to_string()),
                seq_id: Some(10),
            }],
        });

        let serialized = serde_json::to_value(&payload).unwrap();

        let expected = json!({
            "request_type": "app-client-configuration-change",
            "payload": {
                "configuration": [
                    {
                        "name": "timeout",
                        "value": "30s",
                        "origin": "remote_config",
                        "config_id": "remote-1",
                        "seq_id": 10
                    }
                ]
            }
        });

        assert_eq!(serialized, expected);
    }

    #[cfg_attr(miri, ignore = "pure serde serialization; no unsafe in path")]
    #[test]
    fn test_app_endpoints_serialization() {
        let payload = Payload::AppEndpoints(AppEndpoints {
            is_first: true,
            endpoints: vec![
                json!({
                    "method": "GET",
                    "path": "/api/users",
                    "operation_name": "get_users",
                    "resource_name": "users"
                }),
                json!({
                    "method": "POST",
                    "path": "/api/users",
                    "operation_name": "create_user",
                    "resource_name": "users"
                }),
            ],
        });

        let serialized = serde_json::to_value(&payload).unwrap();

        let expected = json!({
            "request_type": "app-endpoints",
            "payload": {
                "is_first": true,
                "endpoints": [
                    {
                        "method": "GET",
                        "path": "/api/users",
                        "operation_name": "get_users",
                        "resource_name": "users"
                    },
                    {
                        "method": "POST",
                        "path": "/api/users",
                        "operation_name": "create_user",
                        "resource_name": "users"
                    }
                ]
            }
        });

        assert_eq!(serialized, expected);
    }

    #[cfg_attr(miri, ignore = "pure serde serialization; no unsafe in path")]
    #[test]
    fn test_endpoint_type_serialization() {
        let endpoint_with_type = crate::data::Endpoint {
            r#type: Some(String::from("REST")),
            method: None,
            path: None,
            operation_name: String::from("http.request"),
            resource_name: String::from("GET /users"),
            request_body_type: None,
            response_body_type: None,
            response_code: None,
        };
        let serialized = endpoint_with_type.to_json_value().unwrap();
        assert_eq!(serialized["type"], json!("REST"));

        let endpoint_without_type = crate::data::Endpoint {
            r#type: None,
            ..endpoint_with_type
        };
        let serialized = endpoint_without_type.to_json_value().unwrap();
        assert_eq!(serialized["type"], json!(null));
    }

    #[test]
    fn test_app_heartbeat_serialization() {
        let payload = Payload::AppHeartbeat(());

        let serialized = serde_json::to_value(&payload).unwrap();

        let expected = json!({
            "request_type": "app-heartbeat"
        });

        assert_eq!(serialized, expected);
    }

    #[cfg_attr(miri, ignore = "pure serde serialization; no unsafe in path")]
    #[test]
    fn test_app_closing_serialization() {
        let payload = Payload::AppClosing(());

        let serialized = serde_json::to_value(&payload).unwrap();

        let expected = json!({
            "request_type": "app-closing"
        });

        assert_eq!(serialized, expected);
    }

    #[cfg_attr(miri, ignore = "pure serde serialization; no unsafe in path")]
    #[test]
    fn test_generate_metrics_serialization() {
        let payload = Payload::GenerateMetrics(GenerateMetrics {
            series: vec![
                metrics::Serie {
                    namespace: metrics::MetricNamespace::Tracers,
                    metric: "spans_created".to_string(),
                    points: vec![(1234567890, 42.0), (1234567900, 43.0)],
                    tags: vec![],
                    common: true,
                    _type: metrics::MetricType::Count,
                    interval: 10,
                },
                metrics::Serie {
                    namespace: metrics::MetricNamespace::Profilers,
                    metric: "cpu_time".to_string(),
                    points: vec![(1234567890, 0.75)],
                    tags: vec![],
                    common: false,
                    _type: metrics::MetricType::Gauge,
                    interval: 60,
                },
            ],
        });

        let serialized = serde_json::to_value(&payload).unwrap();

        let expected = json!({
            "request_type": "generate-metrics",
            "payload": {
                "series": [
                    {
                        "namespace": "tracers",
                        "metric": "spans_created",
                        "points": [[1234567890, 42.0], [1234567900, 43.0]],
                        "tags": [],
                        "common": true,
                        "type": "count",
                        "interval": 10
                    },
                    {
                        "namespace": "profilers",
                        "metric": "cpu_time",
                        "points": [[1234567890, 0.75]],
                        "tags": [],
                        "common": false,
                        "type": "gauge",
                        "interval": 60
                    }
                ]
            }
        });

        assert_eq!(serialized, expected);
    }

    #[cfg_attr(miri, ignore = "pure serde serialization; no unsafe in path")]
    #[test]
    fn test_sketches_serialization() {
        let payload = Payload::Sketches(Distributions {
            series: vec![metrics::Distribution {
                namespace: metrics::MetricNamespace::Tracers,
                metric: "request_duration".to_string(),
                tags: vec![],
                sketch: metrics::SerializedSketch::B64 {
                    sketch_b64: "base64encodeddata".to_string(),
                },
                common: true,
                interval: 10,
                _type: metrics::MetricType::Distribution,
            }],
        });

        let serialized = serde_json::to_value(&payload).unwrap();

        let expected = json!({
            "request_type": "sketches",
            "payload": {
                "series": [
                    {
                        "namespace": "tracers",
                        "metric": "request_duration",
                        "tags": [],
                        "sketch_b64": "base64encodeddata",
                        "common": true,
                        "interval": 10,
                        "type": "distribution"
                    }
                ]
            }
        });

        assert_eq!(serialized, expected);
    }

    #[cfg_attr(miri, ignore = "pure serde serialization; no unsafe in path")]
    #[test]
    fn test_logs_serialization() {
        let payload = Payload::Logs(Logs {
            logs: vec![
                Log {
                    message: "Connection error".to_string(),
                    level: LogLevel::Error,
                    count: 1,
                    stack_trace: Some("at main.rs:42".to_string()),
                    tags: "env:prod".to_string(),
                    is_sensitive: false,
                    is_crash: false,
                },
                Log {
                    message: "Deprecated function used".to_string(),
                    level: LogLevel::Warn,
                    count: 5,
                    stack_trace: None,
                    tags: String::new(),
                    is_sensitive: false,
                    is_crash: false,
                },
            ],
        });

        let serialized = serde_json::to_value(&payload).unwrap();

        let expected = json!({
            "request_type": "logs",
            "payload": {
                "logs": [
                    {
                        "message": "Connection error",
                        "level": "ERROR",
                        "count": 1,
                        "stack_trace": "at main.rs:42",
                        "tags": "env:prod",
                        "is_sensitive": false,
                        "is_crash": false
                    },
                    {
                        "message": "Deprecated function used",
                        "level": "WARN",
                        "count": 5,
                        "stack_trace": null,
                        "tags": "",
                        "is_sensitive": false,
                        "is_crash": false
                    }
                ]
            }
        });

        assert_eq!(serialized, expected);
    }

    #[cfg_attr(miri, ignore = "pure serde serialization; no unsafe in path")]
    #[test]
    fn test_message_batch_serialization() {
        let payload = Payload::MessageBatch(vec![
            Payload::AppHeartbeat(()),
            Payload::Logs(Logs {
                logs: vec![Log {
                    message: "Test log".to_string(),
                    level: LogLevel::Debug,
                    count: 1,
                    stack_trace: None,
                    tags: String::new(),
                    is_sensitive: false,
                    is_crash: false,
                }],
            }),
        ]);

        let serialized = serde_json::to_value(&payload).unwrap();

        let expected = json!({
            "request_type": "message-batch",
            "payload": [
                {
                    "request_type": "app-heartbeat"
                },
                {
                    "request_type": "logs",
                    "payload": {
                        "logs": [
                            {
                                "message": "Test log",
                                "level": "DEBUG",
                                "count": 1,
                                "stack_trace": null,
                                "tags": "",
                                "is_sensitive": false,
                                "is_crash": false
                            }
                        ]
                    }
                }
            ]
        });

        assert_eq!(serialized, expected);
    }

    #[cfg_attr(miri, ignore = "pure serde serialization; no unsafe in path")]
    #[test]
    fn test_app_product_change_serialization() {
        let products = Products::new(vec![(
            "appsec".to_string(),
            ProductState {
                enabled: true,
                version: Some("1.2.3".to_string()),
                error: None,
            },
        )]);
        let payload = Payload::AppProductChange(AppProductChange { products });

        let serialized = serde_json::to_value(&payload).unwrap();

        let expected = json!({
            "request_type": "app-product-change",
            "payload": {
                "products": {
                    "appsec": {
                        "enabled": true,
                        "version": "1.2.3",
                        "error": null
                    }
                }
            }
        });

        assert_eq!(serialized, expected);
    }

    #[cfg_attr(miri, ignore = "pure serde serialization; no unsafe in path")]
    #[test]
    fn test_dependency_metadata_serialization() {
        let plain = Payload::AppDependenciesLoaded(AppDependenciesLoaded {
            dependencies: vec![Dependency {
                name: "requests".to_string(),
                version: Some("2.0".to_string()),
                ..Default::default()
            }],
        });
        assert_eq!(
            serde_json::to_value(&plain).unwrap(),
            json!({
                "request_type": "app-dependencies-loaded",
                "payload": { "dependencies": [{
                    "name": "requests", "version": "2.0", "hash": null, "metadata": null
                }] }
            })
        );

        // With SCA metadata: per the telemetry schema, `type` names the metadata kind and
        // `value` is an opaque stringified-JSON payload that consumers must parse.
        let with_sca = Payload::AppDependenciesLoaded(AppDependenciesLoaded {
            dependencies: vec![Dependency {
                name: "requests".to_string(),
                version: Some("2.0".to_string()),
                metadata: Some(vec![DependencyMetadata {
                    r#type: "reachability".to_string(),
                    value: "{\"id\":\"CVE-2024-1\",\"reached\":true}".to_string(),
                }]),
                ..Default::default()
            }],
        });
        assert_eq!(
            serde_json::to_value(&with_sca).unwrap(),
            json!({
                "request_type": "app-dependencies-loaded",
                "payload": { "dependencies": [{
                    "name": "requests",
                    "version": "2.0",
                    "hash": null,
                    "metadata": [{
                        "type": "reachability",
                        "value": "{\"id\":\"CVE-2024-1\",\"reached\":true}"
                    }]
                }] }
            })
        );

        // SCA enabled with no findings: `metadata` is present-but-empty (distinct from omitted).
        let empty_meta = Payload::AppDependenciesLoaded(AppDependenciesLoaded {
            dependencies: vec![Dependency {
                name: "requests".to_string(),
                version: Some("2.0".to_string()),
                metadata: Some(vec![]),
                ..Default::default()
            }],
        });
        assert_eq!(
            serde_json::to_value(&empty_meta).unwrap(),
            json!({
                "request_type": "app-dependencies-loaded",
                "payload": { "dependencies": [{
                    "name": "requests", "version": "2.0", "hash": null, "metadata": []
                }] }
            })
        );
    }

    #[cfg_attr(miri, ignore = "pure serde serialization; no unsafe in path")]
    #[test]
    fn test_app_extended_heartbeat_serialization() {
        let payload = Payload::AppExtendedHeartbeat(AppStarted {
            configuration: vec![Configuration {
                name: "feature_flag".to_string(),
                value: Some("enabled".to_string()),
                origin: ConfigurationOrigin::Default,
                config_id: None,
                seq_id: None,
            }],
            dependencies: Vec::new(),
            integrations: Vec::new(),
            install_signature: None,
            products: Default::default(),
            error: None,
        });

        let serialized = serde_json::to_value(&payload).unwrap();

        let expected = json!({
            "request_type": "app-extended-heartbeat",
            "payload": {
                "configuration": [
                    {
                        "name": "feature_flag",
                        "value": "enabled",
                        "origin": "default",
                        "config_id": null,
                        "seq_id": null
                    }
                ],
                "dependencies": [],
                "integrations": []
            }
        });

        assert_eq!(serialized, expected);
    }
}
