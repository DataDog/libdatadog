// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#![cfg(feature = "stable-config")]
#![allow(clippy::panic_in_result_fn, reason = "Assertions are test failures")]

use std::fs;

use libdd_config_core::{
    Origin, StartupRequest, TransformRegistry, Value, WireResolver, resolve_startup,
};
use serde_json::{Value as Json, json};

type TestResult<T> = Result<T, Box<dyn core::error::Error>>;

fn request() -> TestResult<(tempfile::TempDir, Json)> {
    let directory = tempfile::tempdir()?;
    let manifest = directory.path().join("supported-configurations.json");
    let local = directory.path().join("local.yaml");
    let fleet = directory.path().join("fleet.yaml");
    fs::write(
        &manifest,
        r#"{
          "version": "2",
          "supportedConfigurations": {
            "DD_ENV": [{"type": "string", "default": "default", "configurationNames": ["env"]}],
            "DD_SERVICE": [{"type": "string", "default": "default", "configurationNames": ["service"]}],
            "DD_TRACE_LOG_LEVEL": [{"type": "string", "allowed": "debug|info|warn|error"}]
          }
        }"#,
    )?;
    fs::write(
        &local,
        "config_id: local-policy\napm_configuration_default:\n  DD_TRACE_LOG_LEVEL: invalid\n",
    )?;
    fs::write(
        &fleet,
        "config_id: fleet-policy\napm_configuration_default:\n  DD_SERVICE: fleet\n",
    )?;
    Ok((
        directory,
        json!({
            "version": 1,
            "operation": "resolve_startup",
            "manifest": { "kind": "path", "value": manifest },
            "stable_config": { "local": local, "fleet": fleet },
            "process": { "platform": "darwin", "language": "nodejs" },
            "environment": { "DD_SERVICE": "env-service", "DD_ENV": "before" },
            "options": [{ "name": "env", "value": { "kind": "string", "value": "code" } }],
            "report_sources": true
        }),
    ))
}

#[test]
fn resolves_manifest_environment_code_and_stable_paths() -> TestResult<()> {
    let (_directory, request) = request()?;
    let request: StartupRequest = serde_json::from_value(request)?;
    let result = resolve_startup(request, &TransformRegistry::with_builtins(), |_| {
        panic!("no host transform expected")
    })?;
    let env = result.config.get("DD_ENV").ok_or("missing environment")?;
    let service = result.config.get("DD_SERVICE").ok_or("missing service")?;
    assert_eq!(env.value, Value::String("code".to_owned()));
    assert_eq!(env.origin, Origin::Code);
    assert_eq!(service.value, Value::String("fleet".to_owned()));
    assert_eq!(service.config_id.as_deref(), Some("fleet-policy"));
    assert_eq!(result.config.diagnostics()[0].name, "DD_TRACE_LOG_LEVEL");
    assert_eq!(result.stable_config.entries.len(), 2);
    Ok(())
}

#[test]
fn rejects_fleet_overrides_without_losing_local_values() -> TestResult<()> {
    let (directory, request) = request()?;
    fs::write(
        directory.path().join("local.yaml"),
        "config_id: local-policy\napm_configuration_default:\n  DD_TRACE_LOG_LEVEL: info\n",
    )?;
    fs::write(
        directory.path().join("fleet.yaml"),
        "config_id: fleet-policy\napm_configuration_default:\n  DD_TRACE_LOG_LEVEL: invalid\n",
    )?;
    let request: StartupRequest = serde_json::from_value(request)?;
    let result = resolve_startup(request, &TransformRegistry::with_builtins(), |_| {
        panic!("no host transform expected")
    })?;
    let level = result
        .config
        .get("DD_TRACE_LOG_LEVEL")
        .ok_or("missing log level")?;
    assert_eq!(level.value, Value::String("info".to_owned()));
    assert_eq!(level.origin, Origin::LocalStableConfig);
    assert_eq!(level.config_id.as_deref(), Some("local-policy"));
    assert_eq!(
        result.config.diagnostics()[0].origin,
        Origin::FleetStableConfig
    );
    assert_eq!(result.stable_config.entries.len(), 2);
    Ok(())
}

#[test]
fn observes_local_diagnostics_before_reading_live_environment() -> TestResult<()> {
    let (_directory, mut request) = request()?;
    request["observe"] = json!(true);
    let mut resolver = WireResolver::default();
    let mut send = |request: Json| -> Result<Json, serde_json::Error> {
        serde_json::from_str(&resolver.request_text(request.to_string().as_bytes())?)
    };
    let before_environment = send(request)?;
    assert_eq!(before_environment["phase"], "environment");
    assert_eq!(
        before_environment["diagnostics"][0]["name"],
        "DD_TRACE_LOG_LEVEL"
    );
    let before_options = send(json!({
        "version": 1,
        "operation": "continue_startup",
        "phase": "environment",
        "environment": { "DD_ENV": "after-warning" }
    }))?;
    assert_eq!(before_options["phase"], "options");
    let complete = send(json!({
        "version": 1,
        "operation": "continue_startup",
        "phase": "options",
        "options": []
    }))?;
    assert_eq!(complete["status"], "complete");
    assert_eq!(
        complete["settings"][0]["resolved"]["value"]["value"],
        "after-warning"
    );
    assert_eq!(
        complete["settings"][1]["resolved"]["config_id"],
        "fleet-policy"
    );
    Ok(())
}
