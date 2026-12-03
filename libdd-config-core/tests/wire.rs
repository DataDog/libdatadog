// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use libdd_config_core::{ConfigSchema, ParsePolicy, TransformRegistry, WireDriver, WireResolver};
use serde_json::{Value, json};

fn initialize(
    manifest: &str,
    inputs: &Value,
    host_transforms: &Value,
) -> serde_json::Result<Value> {
    let mut resolver = WireResolver::default();
    invoke(
        &mut resolver,
        json!({
            "operation": "initialize",
            "manifest": {"kind": "json", "value": manifest},
            "policy": {"booleans": "go"},
            "inputs": inputs,
            "host_transforms": host_transforms,
        }),
    )
}

fn invoke(resolver: &mut WireResolver, mut request: Value) -> serde_json::Result<Value> {
    request["version"] = 1.into();
    let bytes = serde_json::to_vec(&request)?;
    serde_json::from_slice(&resolver.request(&bytes)?)
}

#[test]
fn drives_startup_and_keeps_nested_abort_local() {
    let driver = WireDriver::portable();
    let manifest = json!({"version":"2","supportedConfigurations":{
        "DD_MODE":[{"type":"string","configurationNames":["mode"]}],
        "DD_PATH":[{"type":"string","transform":"readPath"}]
    }});
    let load = json!({
        "version":1,"operation":"load_tracer_manifest",
        "manifest":{"kind":"json","value":manifest.to_string()}
    });
    let compiled = driver
        .run_text(load.to_string().as_bytes(), |_| None)
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&compiled).unwrap()["status"],
        "schema"
    );
    let startup = br#"{"version":1,"operation":"resolve_startup","skip_defaults":true,
        "resolved_only":true,"environment":{"DD_PATH":"a.json","DD_MODE":"environment"}}"#;
    let mut transforms = 0;
    let reply = driver
        .run_text(startup, |effect| {
            let effect: Value = serde_json::from_slice(effect).unwrap();
            transforms += 1;
            assert_eq!(effect["status"], "pending");
            assert_eq!(effect["requests"][0]["value"]["value"], "a.json");
            let nested = br#"{"version":1,"operation":"resolve_startup","lookup":"DD_MODE",
                "environment":{"DD_MODE":"nested"}}"#;
            let value = driver.run_text(nested, |_| None).unwrap();
            let value: Value = serde_json::from_str(&value).unwrap();
            assert_eq!(value["settings"][0]["resolved"]["value"]["value"], "nested");
            assert_eq!(driver.run_text(startup, |_| None).unwrap(), "null");
            let input = json!([{"status":"accept","value":{"kind":"host","value":0}}]);
            Some(serde_json::to_vec(&input).unwrap())
        })
        .unwrap();
    let reply: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(transforms, 1);
    assert_eq!(
        reply["settings"][0]["resolved"]["value"]["value"],
        "environment"
    );
    assert_eq!(driver.run_text(startup, |_| None).unwrap(), "null");
    let ready = br#"{"version":1,"operation":"resolve_startup","lookup":"DD_MODE",
        "environment":{"DD_MODE":"after-abort"}}"#;
    let ready: Value = serde_json::from_str(&driver.run_text(ready, |_| None).unwrap()).unwrap();
    assert_eq!(
        ready["settings"][0]["resolved"]["value"]["value"],
        "after-abort"
    );
}

#[test]
fn loads_a_tracer_manifest_with_implicit_host_transforms() {
    let mut resolver = WireResolver::portable();
    let directory = tempfile::tempdir().expect("manifest directory");
    let path = directory.path().join("supported-configurations.json");
    let load = json!({
        "operation": "load_tracer_manifest",
        "manifest": {"kind": "path", "value": path},
    });
    assert_eq!(
        invoke(&mut resolver, load.clone()).unwrap()["status"],
        "manifest_missing"
    );
    std::fs::write(
        &path,
        br#"{
        "version":"2",
        "supportedConfigurations":{
            "DD_MODE":[{"type":"string","aliases":["DD_LEGACY_MODE"],"transform":"toLowerCase"}],
            "DD_LEGACY_MODE":[{"type":"string","aliases":["DD_MODE"],"deprecated":true}],
            "DD_LIMIT":[{"type":"int","allowed":"\\d+","transform":"convert"}],
            "DD_STATIC":[{"type":"boolean","default":"false"}]
        },
        "programmaticConfigurations":{
            "callback":[{"type":"host","configurationNames":["callback"]}]
        }
    }"#,
    )
    .expect("write manifest");
    let catalog = invoke(&mut resolver, load).unwrap();
    assert_eq!(catalog["status"], "schema");
    assert_eq!(
        catalog["catalog"]["env_aliases"]["DD_LEGACY_MODE"],
        "DD_MODE"
    );
    let settings = &catalog["catalog"]["settings"];
    assert_eq!(
        settings["DD_STATIC"]["default"],
        json!({"kind":"boolean","value":false})
    );
    assert!(settings["DD_LIMIT"].get("default").is_none());

    let pending = invoke(
        &mut resolver,
        json!({
            "operation": "resolve_startup",
            "environment": {"DD_LEGACY_MODE": "DEBUG", "DD_LIMIT": "12"},
            "options": [{"name": "callback", "value": {"kind": "host", "value": 7}}],
            "resolved_only": true,
        }),
    )
    .unwrap();
    let requests = pending["requests"].as_array().expect("host transforms");
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["key"], "DD_LIMIT");
    assert_eq!(requests[1]["key"], "callback");
    let result = invoke(
        &mut resolver,
        json!({
            "operation": "resume",
            "outcomes": [
                {"status": "accept", "value": {"kind": "host", "value": 1}},
                {"status": "accept", "value": {"kind": "host", "value": 7}}
            ],
        }),
    )
    .unwrap();
    assert_eq!(result["status"], "complete");
    assert_eq!(result["settings"][0]["resolved"]["value"]["value"], "debug");
}

#[test]
fn envier_boolean_policy_preserves_descriptor_coercion() {
    let mut resolver = WireResolver::default();
    let manifest = r#"{"version":"2","supportedConfigurations":{
        "DD_SWITCH":[{"type":"boolean","default":"false"}]
    }}"#;
    for (input, expected) in [
        ("1", true),
        ("TrUe", true),
        ("YeS", true),
        ("On", true),
        ("0", false),
        ("false", false),
        ("no", false),
        ("off", false),
        ("y", false),
        ("t", false),
        (" yes", false),
        ("on\t", false),
        ("\u{a0}true", false),
        ("tr\0ue", false),
        ("", false),
    ] {
        let reply = invoke(
            &mut resolver,
            json!({
                "operation": "resolve_once",
                "manifest": {"kind": "json", "value": manifest},
                "policy": {"booleans": "envier"},
                "inputs": {"layers": [
                    {"origin": "env_var", "entries": [{"name": "DD_SWITCH", "value": input}]}
                ]},
            }),
        )
        .unwrap();
        assert_eq!(reply["status"], "complete", "{input:?}: {reply}");
        let setting = &reply["settings"][0]["resolved"];
        assert_eq!(setting["origin"], "env_var", "{input:?}");
        assert_eq!(setting["value"]["value"], expected, "{input:?}");
        assert_eq!(reply["diagnostics"], json!([]), "{input:?}");
    }
}

#[test]
fn ruby_boolean_policy_preserves_ruby_startup_coercion() {
    let mut resolver = WireResolver::default();
    let manifest = r#"{"version":"2","supportedConfigurations":{
        "DD_SWITCH":[{"type":"boolean","default":"true","configurationNames":["switchOn"]}]
    }}"#;
    let initialized = invoke(
        &mut resolver,
        json!({
            "operation": "initialize",
            "manifest": {"kind": "json", "value": manifest},
            "policy": {"booleans": "ruby"},
        }),
    )
    .unwrap();
    assert_eq!(initialized["status"], "complete");
    assert_eq!(
        initialized["settings"][0]["resolved"]["value"]["value"],
        true
    );

    for (input, expected) in [
        ("TrUe", true),
        ("1", true),
        ("\0\t\n\u{b}\u{c}\r true \r\u{c}\u{b}\n\t\0", true),
        ("\u{a0}true", false),
        ("\u{85}true", false),
        ("\u{7}true", false),
        ("tr\0ue", false),
        ("0", false),
        ("FALSE", false),
        ("t", false),
        ("garbage", false),
        ("", false),
    ] {
        let reply = invoke(
            &mut resolver,
            json!({
                "operation": "resolve",
                "inputs": {"layers": [
                    {"origin": "env_var", "entries": [{"name": "DD_SWITCH", "value": input}]}
                ]},
            }),
        )
        .unwrap();
        let setting = &reply["settings"][0]["resolved"];
        assert_eq!(setting["origin"], "env_var", "{input:?}");
        assert_eq!(setting["value"]["value"], expected, "{input:?}");
        assert_eq!(reply["diagnostics"], json!([]), "{input:?}");
    }

    let code = invoke(
        &mut resolver,
        json!({
            "operation": "resolve",
            "inputs": {"layers": [
                {"origin": "code", "entries": [
                    {"name": "switchOn", "value": {"kind": "boolean", "value": false}}
                ]}
            ]},
        }),
    )
    .unwrap();
    let setting = &code["settings"][0]["resolved"];
    assert_eq!(setting["origin"], "code");
    assert_eq!(setting["value"]["value"], false);
}

#[test]
fn ruby_integer_policy_preserves_ruby_startup_coercion() {
    let mut resolver = WireResolver::default();
    let manifest = r#"{"version":"2","supportedConfigurations":{
        "DD_LIMIT":[{"type":"int","default":"3","configurationNames":["limit"]}]
    }}"#;
    let initialized = invoke(
        &mut resolver,
        json!({
            "operation": "initialize",
            "manifest": {"kind": "json", "value": manifest},
            "policy": {"numbers": "ruby_integer"},
        }),
    )
    .unwrap();
    assert_eq!(initialized["status"], "complete");
    assert_eq!(initialized["settings"][0]["resolved"]["value"]["value"], 3);

    for (input, expected) in [
        ("+17", Some(17)),
        ("010", Some(10)),
        ("\t -0D1_203\n\u{b}\u{c}\r ", Some(-1203)),
        ("0d1_2_3", Some(123)),
        ("-0", Some(0)),
        ("9223372036854775807", Some(i64::MAX)),
        ("-9_223_372_036_854_775_808", Some(i64::MIN)),
        ("", None),
        ("+", None),
        ("-0d", None),
        ("0x10", None),
        ("0b10", None),
        ("\u{a0}12", None),
        ("12\0", None),
        ("1_2\0trailing", None),
        ("0d_1", None),
        ("1__2", None),
        ("1_", None),
        ("1.2", None),
        ("9223372036854775808", None),
        ("-9_223_372_036_854_775_809", None),
    ] {
        let reply = invoke(
            &mut resolver,
            json!({
                "operation": "resolve",
                "inputs": {"layers": [
                    {"origin": "env_var", "entries": [{"name": "DD_LIMIT", "value": input}]}
                ]},
            }),
        )
        .unwrap();
        let setting = &reply["settings"][0]["resolved"];
        if let Some(expected) = expected {
            assert_eq!(setting["origin"], "env_var", "{input:?}");
            assert_eq!(setting["value"]["value"], expected, "{input:?}");
            assert_eq!(reply["diagnostics"], json!([]), "{input:?}");
        } else {
            assert_eq!(setting["origin"], "default", "{input:?}");
            assert_eq!(setting["value"]["value"], 3, "{input:?}");
            assert_eq!(
                reply["diagnostics"][0]["problem"]["kind"], "invalid_value",
                "{input:?}"
            );
        }
    }

    let code = invoke(
        &mut resolver,
        json!({
            "operation": "resolve",
            "inputs": {"layers": [
                {"origin": "code", "entries": [
                    {"name": "limit", "value": {"kind": "number", "value": i64::MAX}}
                ]}
            ]},
        }),
    )
    .unwrap();
    let setting = &code["settings"][0]["resolved"];
    assert_eq!(setting["origin"], "code");
    assert_eq!(setting["value"]["value"], i64::MAX);
}

#[test]
fn python_policy_resolves_raw_scalars() {
    let mut resolver = WireResolver::default();
    let manifest = r#"{"version":"2","supportedConfigurations":{
        "DD_FLAG":[{"type":"boolean"}],
        "DD_LIMIT":[{"type":"int"}],
        "DD_RATIO":[{"type":"decimal"}]
    }}"#;
    let initialized = invoke(
        &mut resolver,
        json!({
            "operation": "initialize",
            "manifest": {"kind": "json", "value": manifest},
            "policy": {"booleans": "python", "numbers": "python"},
        }),
    )
    .unwrap();
    assert_eq!(initialized["status"], "complete");

    let accepted_length = "0".repeat(640);
    let host_length = "0".repeat(641);
    for (name, raw, expected) in [
        ("DD_FLAG", "TrUe", json!(true)),
        ("DD_FLAG", "1", json!(true)),
        ("DD_FLAG", " true ", json!(false)),
        ("DD_FLAG", "true\0", json!(false)),
        ("DD_FLAG", "0", json!(false)),
        ("DD_FLAG", "something else", json!(false)),
        ("DD_LIMIT", "\t -1_203\r\u{b}", json!(-1203)),
        ("DD_LIMIT", "+9223372036854775807", json!(i64::MAX)),
        ("DD_LIMIT", "-9_223_372_036_854_775_808", json!(i64::MIN)),
        ("DD_LIMIT", &accepted_length, json!(0)),
        ("DD_LIMIT", &host_length, Value::Null),
        ("DD_LIMIT", "9223372036854775808", Value::Null),
        ("DD_LIMIT", "0d1", Value::Null),
        ("DD_LIMIT", "1__2", Value::Null),
        ("DD_LIMIT", "12\0", Value::Null),
        ("DD_LIMIT", "\u{a0}12", Value::Null),
        ("DD_LIMIT", "１２", Value::Null),
        ("DD_RATIO", " +1_2.3_4e-1_0 ", json!(1.234e-9)),
        ("DD_RATIO", "-0", json!(-0.0)),
        ("DD_RATIO", "\t.125\u{b}", json!(0.125)),
        ("DD_RATIO", "2e9999", json!("Infinity")),
        ("DD_RATIO", "-iNf", json!("-Infinity")),
        ("DD_RATIO", "NaN", Value::Null),
        ("DD_RATIO", "1_.2", Value::Null),
        ("DD_RATIO", "1e_2", Value::Null),
        ("DD_RATIO", "1_2_", Value::Null),
        ("DD_RATIO", "0x1p2", Value::Null),
        ("DD_RATIO", "1\u{a0}", Value::Null),
    ] {
        let reply = invoke(
            &mut resolver,
            json!({
                "operation": "resolve",
                "resolved_only": true,
                "inputs": {"skip_defaults": true, "layers": [
                    {"origin": "env_var", "entries": [{"name": name, "value": raw}]}
                ]},
            }),
        )
        .unwrap();
        assert_eq!(reply["status"], "complete", "{name} {raw:?}");
        if expected.is_null() {
            assert_eq!(reply["settings"], json!([]), "{name} {raw:?}");
            assert_eq!(
                reply["diagnostics"][0]["problem"]["kind"], "invalid_value",
                "{name} {raw:?}"
            );
        } else {
            let setting = &reply["settings"][0]["resolved"];
            assert_eq!(setting["origin"], "env_var", "{name} {raw:?}");
            assert_eq!(
                setting["value"]["value"].to_string(),
                expected.to_string(),
                "{name} {raw:?}"
            );
            assert_eq!(reply["diagnostics"], json!([]), "{name} {raw:?}");
        }
    }
}

#[test]
fn host_report_carries_warning_values_and_only_reportable_telemetry() {
    let mut resolver = WireResolver::default();
    let manifest = r#"{"version":"2","supportedConfigurations":{
        "DD_MODE":[{"type":"string","allowed":"red|green","aliases":["DD_OLD_MODE"]}],
        "DD_PORT":[{"type":"int"}],
        "DD_SECRET":[{"type":"int","sensitive":true}],
        "DD_TAGS":[{"type":"map"}]
    }}"#;
    let reply = invoke(
        &mut resolver,
        json!({
            "operation":"resolve_startup",
            "manifest":{"kind":"json","value":manifest},
            "report_sources":true,
            "report_to_host":true,
            "settings_by_property":true,
            "environment":{
                "DD_OLD_MODE":"blue", "DD_PORT":"missing", "DD_SECRET":"never send this",
                "DD_TAGS":"team:tracing"
            }
        }),
    )
    .unwrap();
    assert_eq!(reply["status"], "complete");
    assert!(reply.get("sources").is_none());
    assert!(reply.get("diagnostics").is_none());
    let warnings = reply["warnings"].as_array().unwrap();
    assert!(warnings.contains(&json!({
        "name":"DD_OLD_MODE","origin":"env_var","message":"Invalid value",
        "value":{"kind":"string","value":"blue"}
    })));
    assert!(warnings.contains(&json!({
        "name":"DD_PORT","origin":"env_var","message":"Invalid INT input","value":"missing"
    })));
    assert!(warnings.contains(&json!({
        "name":"DD_SECRET","origin":"env_var","message":"Invalid INT input","value":"<redacted>"
    })));
    let telemetry = reply["telemetry"].as_array().unwrap();
    assert_eq!(telemetry.len(), 2);
    assert!(telemetry.contains(&json!({
        "name":"DD_TAGS","origin":"env_var","value":"team:tracing"
    })));
    assert!(!reply.to_string().contains("never send this"));
}

#[test]
fn startup_reports_telemetry_with_retained_stable_config() {
    let manifest = r#"{"version":"2","supportedConfigurations":{"DD_MODE":[{"type":"string"}]}}"#;
    for report_to_host in [false, true] {
        let reply = invoke(
            &mut WireResolver::default(),
            json!({
                "operation":"resolve_startup",
                "manifest":{"kind":"json","value":manifest},
                "use_stable_config":true,
                "skip_defaults":true,
                "report_sources":true,
                "report_to_host":report_to_host,
                "environment":{"DD_MODE":"debug"}
            }),
        )
        .unwrap();
        assert!(reply.get("stable_config").is_none());
        let record = &reply["telemetry"][0];
        assert_eq!(record["name"], "DD_MODE");
        assert_eq!(record["origin"], "env_var");
        assert_eq!(
            record["value"],
            if report_to_host {
                json!("debug")
            } else {
                json!({"kind":"string","value":"debug"})
            }
        );
    }
}

#[test]
fn host_transform_warnings_report_the_input_even_when_the_value_is_unchanged() {
    let manifest = r#"{"version":"2","supportedConfigurations":{
        "DD_MODE":[{"type":"string","transform":"mode"}]
    }}"#;
    for output in ["debug", "info"] {
        let mut resolver = WireResolver::default();
        let pending = invoke(
            &mut resolver,
            json!({
                "operation":"resolve_startup",
                "manifest":{"kind":"json","value":manifest},
                "report_sources":true,
                "report_to_host":true,
                "host_transforms":[{"name":"mode","input":"string","output":"string","slot":0}],
                "environment":{"DD_MODE":"debug"}
            }),
        )
        .unwrap();
        assert_eq!(pending["status"], "pending");
        let complete = invoke(
            &mut resolver,
            json!({"operation":"resume","outcomes":[
                {"status":"accept","value":{"kind":"string","value":output},"warning":"Using supplied value"}
            ]}),
        )
        .unwrap();
        assert_eq!(
            complete["settings"][0]["resolved"]["value"]["value"],
            output
        );
        assert_eq!(
            complete["warnings"][0],
            json!({
                "name":"DD_MODE","origin":"env_var","message":"Using supplied value",
                "value":{"kind":"string","value":"debug"}
            })
        );
    }
}

#[test]
fn compiled_schema_supplies_option_layout_and_startup_property_winners() {
    let mut resolver = WireResolver::default();
    let manifest = r#"{"version":"2","supportedConfigurations":{
        "DD_MODE":[{"type":"string","internalPropertyName":"mode","aliases":["DD_OLD","DD_FALLBACK"],
            "configurationNames":["runtime.mode","mode"]}],
        "DD_FALLBACK":[{"type":"string","internalPropertyName":"fallback"}],
        "DD_ALTERNATE":[{"type":"string","internalPropertyName":"mode","configurationNames":["runtime.alternate"]}],
        "DD_FEATURE":[{"type":"boolean","configurationNames":["feature"]}],
        "DD_OLD":[{"type":"string","aliasOnly":true,"deprecated":"Use DD_MODE."}]
    }}"#;
    let compile = invoke(
        &mut resolver,
        json!({"operation":"compile","manifest":{"kind":"json","value":manifest}}),
    )
    .unwrap();
    assert_eq!(compile["status"], "schema");
    let catalog = &compile["catalog"];
    assert_eq!(catalog["env_aliases"]["DD_OLD"], "DD_MODE");
    assert_eq!(catalog["deprecations"]["DD_OLD"], "Use DD_MODE.");
    assert_eq!(catalog["fallbacks"]["mode"], "fallback");
    assert_eq!(catalog["properties"]["mode"], "DD_ALTERNATE");
    assert_eq!(
        catalog["options"]["runtime"]["children"],
        json!(["mode", "alternate"])
    );
    assert_eq!(catalog["options"]["runtime.mode"]["setting"], "DD_MODE");

    let config = invoke(
        &mut resolver,
        json!({
            "operation":"resolve_startup",
            "settings_by_property":true,
            "report_sources":true,
            "options":[
                {"name":"runtime.alternate","value":"earlier"},
                {"name":"feature","value":"true"},
                {"name":"runtime.mode","value":"winner"}
            ]
        }),
    )
    .unwrap();
    assert_eq!(config["status"], "complete");
    let [feature, mode] = config["settings"].as_array().unwrap().as_slice() else {
        panic!("one winning setting per property");
    };
    assert_eq!(feature["property"], "feature");
    assert_eq!(mode["name"], "DD_MODE");
    assert_eq!(mode["resolved"]["value"]["value"], "winner");
    assert_eq!(
        config["telemetry"].as_array().unwrap().last().unwrap()["name"],
        "DD_MODE"
    );
}

#[test]
fn lookup_stops_at_the_first_valid_source_and_preserves_its_alias() {
    let mut resolver = WireResolver::default();
    let manifest = r#"{"version":"2","supportedConfigurations":{
        "DD_MODE":[{"type":"string","aliases":["DD_PRIMARY","DD_SECONDARY"],"transform":"fixture.mode"}],
        "DD_PRIMARY":[{"type":"string"}]
    }}"#;
    let pending = invoke(
        &mut resolver,
        json!({
            "operation": "initialize",
            "resolved_only": true,
            "lookup": "DD_MODE",
            "manifest": {"kind": "json", "value": manifest},
            "host_transforms": [{"name":"fixture.mode","input":"string","output":"string","slot":4}],
            "inputs": {"report_sources":true,"layers":[
                {"origin":"env_var","entries":[
                    {"name":"DD_SECONDARY","value":"secondary"},
                    {"name":"DD_PRIMARY","value":"environment"}
                ]},
                {"origin":"local_stable_config","entries":[{"name":"DD_MODE","value":"local"}]},
                {"origin":"fleet_stable_config","entries":[{"name":"DD_MODE","value":"fleet","config_id":"fleet-1"}]}
            ]}
        }),
    )
    .unwrap();
    assert_eq!(pending["status"], "pending");
    assert_eq!(pending["requests"].as_array().unwrap().len(), 1);
    assert_eq!(pending["requests"][0]["origin"], "fleet_stable_config");

    let pending = invoke(
        &mut resolver,
        json!({"operation":"resume","outcomes":[{"status":"reject"}]}),
    )
    .unwrap();
    assert_eq!(pending["status"], "pending");
    assert_eq!(pending["requests"].as_array().unwrap().len(), 1);
    assert_eq!(pending["requests"][0]["origin"], "env_var");
    assert_eq!(pending["requests"][0]["value"]["value"], "environment");

    let complete = invoke(
        &mut resolver,
        json!({"operation":"resume","outcomes":[
            {"status":"accept","value":{"kind":"string","value":"environment"}}
        ]}),
    )
    .unwrap();
    assert_eq!(complete["status"], "complete");
    assert_eq!(complete["settings"].as_array().unwrap().len(), 1);
    assert_eq!(
        complete["settings"][0]["resolved"]["input_name"],
        "DD_PRIMARY"
    );
    assert_eq!(complete["settings"][0]["resolved"]["origin"], "env_var");
    let [fleet, env] = complete["sources"].as_array().unwrap().as_slice() else {
        panic!("expected only the attempted sources");
    };
    assert_eq!(fleet["config_id"], "fleet-1");
    assert_eq!(env["input_name"], "DD_PRIMARY");
    assert_eq!(complete["diagnostics"][0]["origin"], "fleet_stable_config");
}

#[test]
fn retained_schema_projects_resolved_settings_across_host_resume() {
    let mut resolver = WireResolver::default();
    let initialized = invoke(
        &mut resolver,
        json!({
            "operation": "initialize",
            "resolved_only": true,
            "manifest": {"kind": "json", "value": r#"{"version":"2","supportedConfigurations":{
                "DD_OTHER":[{"type":"int","default":"1"}],
                "DD_MODE":[{"type":"string","allowed":"debug","transform":"fixture.mode"}]
            }}"#},
            "host_transforms": [{"name": "fixture.mode", "input": "string", "output": "string", "slot": 4}],
            "inputs": {"skip_defaults": true},
        }),
    )
    .unwrap();
    assert_eq!(initialized["status"], "complete");
    assert_eq!(initialized["settings"], json!([]));

    let mut command = json!({
        "operation": "resolve",
        "resolved_only": true,
        "inputs": {"skip_defaults": true, "report_sources": true, "layers": [
            {"origin": "fleet_stable_config", "entries": [
                {"name": "DD_MODE", "value": "info", "config_id": "policy-1"}
            ]}
        ]},
    });
    let rejected = invoke(&mut resolver, command.clone()).unwrap();
    assert_eq!(rejected["settings"], json!([]));
    assert_eq!(rejected["sources"][0]["config_id"], "policy-1");
    assert_eq!(
        rejected["diagnostics"][0]["problem"]["kind"],
        "disallowed_value"
    );

    command["inputs"]["layers"][0]["entries"][0]["value"] = "debug".into();
    let pending = invoke(&mut resolver, command).unwrap();
    assert_eq!(pending["status"], "pending");
    let finished = invoke(
        &mut resolver,
        json!({
            "operation": "resume",
            "outcomes": [{"status": "accept", "value": {"kind": "string", "value": "DEBUG"}}],
        }),
    )
    .unwrap();
    let settings = finished["settings"].as_array().expect("resolved settings");
    assert_eq!(settings.len(), 1);
    assert_eq!(settings[0]["name"], "DD_MODE");
    assert_eq!(settings[0]["resolved"]["value"]["value"], "DEBUG");
    assert_eq!(finished["sources"][0]["config_id"], "policy-1");

    let defaults = invoke(&mut resolver, json!({"operation": "resolve", "inputs": {}})).unwrap();
    assert_eq!(
        defaults["settings"].as_array().expect("all settings").len(),
        2
    );
}

#[test]
fn resolves_a_manifest_once_using_active_rules_and_preserves_the_installed_schema() {
    let mut resolver = WireResolver::default();
    let previous = invoke(
        &mut resolver,
        json!({
            "operation": "initialize",
            "manifest": {"kind": "json", "value": r#"{"version":"2","supportedConfigurations":{
                "DD_PREVIOUS":[{"type":"string","default":"previous"}]
            }}"#},
        }),
    )
    .unwrap();
    assert_eq!(previous["status"], "complete");

    let mut request = json!({
        "operation": "resolve_once",
        "manifest": {"kind": "json", "value": r#"{"version":"2","supportedConfigurations":{
            "DD_CANONICAL":[{"type":"string","aliases":["DD_ALIAS"],"configurationNames":["name"]}],
                "DD_ALIAS":[{"type":"string","aliasOnly":true}],
            "DD_CODE":[{"type":"int","configurationNames":["limit"],"default":"invalid"}],
            "DD_DORMANT":[{"type":"string","allowed":"["}]
        }}"#},
        "inputs": {
            "skip_defaults": true,
            "layers": [
                {"origin": "env_var", "entries": [{"name": "DD_ALIAS", "value": "env"}]},
                {"origin": "code", "entries": [
                    {"name": "limit", "value": {"kind": "number", "value": 5}}
                ]}
            ],
        },
    });
    let snapshot = invoke(&mut resolver, request.clone()).unwrap();
    assert_eq!(snapshot["status"], "complete", "{snapshot}");
    let settings = snapshot["settings"].as_array().unwrap();
    assert_eq!(settings.len(), 2);
    assert_eq!(settings[0]["resolved"]["input_name"], "DD_ALIAS");
    assert_eq!(settings[0]["resolved"]["value"]["value"], "env");
    assert_eq!(settings[1]["resolved"]["value"]["value"], 5);

    request["inputs"]["skip_defaults"] = false.into();
    let invalid = invoke(&mut resolver, request).unwrap();
    assert_eq!(invalid["status"], "error");
    assert!(invalid["message"].as_str().unwrap().contains("DD_CODE"));

    let saved = invoke(&mut resolver, json!({"operation": "resolve", "inputs": {}})).unwrap();
    assert_eq!(saved, previous);
}

#[test]
fn one_shot_skips_aliases_shadowed_by_the_supplied_canonical_name() {
    let mut resolver = WireResolver::default();
    let result = invoke(
        &mut resolver,
        json!({
            "operation": "resolve_once",
            "manifest": {"kind": "json", "value": r#"{"version":"2","supportedConfigurations":{
                "DD_MODE":[{"type":"string"}],
                "DD_MODE_EXTRACT":[{"type":"string","aliases":["DD_MODE"],"transform":"fixture.unbound"}]
            }}"#},
            "inputs": {
                "skip_defaults": true,
                "layers": [{"origin":"env_var","entries":[{"name":"DD_MODE","value":"test"}]}],
            },
        }),
    )
    .unwrap();
    assert_eq!(result["status"], "complete", "{result}");
    let settings = result["settings"].as_array().unwrap();
    assert_eq!(settings.len(), 1);
    assert_eq!(settings[0]["name"], "DD_MODE");
    assert_eq!(settings[0]["resolved"]["value"]["value"], "test");
}

#[test]
fn one_shot_drops_unrequested_aliases_shadowed_in_the_full_schema() {
    let mut resolver = WireResolver::default();
    let mut request = json!({
        "operation": "initialize",
        "manifest": {"kind": "json", "value": r#"{"version":"2","supportedConfigurations":{
            "DD_STYLE":[{"type":"string"}],
            "DD_STYLE_EXTRACT":[{"type":"string","aliases":["DD_STYLE"]}],
            "DD_STYLE_INJECT":[{"type":"string","aliases":["DD_STYLE"]}]
        }}"#},
        "inputs": {
            "skip_defaults": true,
            "layers": [{"origin":"env_var","entries":[
                {"name":"DD_STYLE_EXTRACT","value":"datadog"},
                {"name":"DD_STYLE_INJECT","value":"tracecontext"}
            ]}],
        },
    });
    let full = invoke(&mut resolver, request.clone()).unwrap();
    assert_eq!(full["status"], "complete", "{full}");

    request["operation"] = "resolve_once".into();
    let selected = invoke(&mut resolver, request).unwrap();
    assert_eq!(selected["status"], "complete", "{selected}");
    assert_eq!(
        selected["settings"],
        json!(full["settings"].as_array().unwrap()[1..])
    );
}

#[test]
fn programmatic_only_settings_reject_raw_input() {
    let manifest = r#"{"version":"2","supportedConfigurations":{},"programmaticConfigurations":{
        "sampleRate":[{"type":"decimal","configurationNames":["sampleRate","ingestion.sampleRate"],
            "default":"1"}]
    }}"#;
    for origin in ["env_var", "local_stable_config", "fleet_stable_config"] {
        for operation in ["initialize", "resolve_once"] {
            let mut resolver = WireResolver::default();
            let result = invoke(
                &mut resolver,
                json!({
                    "operation": operation,
                    "manifest": {"kind": "json", "value": manifest},
                    "inputs": {
                        "skip_defaults": operation == "resolve_once",
                        "layers": [{"origin": origin, "entries": [{"name": "sampleRate", "value": "0.25"}]}]
                    },
                }),
            )
            .unwrap();
            assert_eq!(result["status"], "complete", "{result}");
            if operation == "initialize" {
                assert_eq!(
                    result["settings"][0]["resolved"]["origin"], "default",
                    "{origin}"
                );
                assert_eq!(result["settings"][0]["resolved"]["value"]["value"], 1.0);
            } else {
                assert_eq!(result["settings"], json!([]), "{origin}");
            }
        }
    }
}

#[test]
fn programmatic_only_settings_do_not_shadow_raw_aliases() {
    let manifest = r#"{"version":"2","supportedConfigurations":{
        "DD_TRACE_SAMPLE_RATE":[{"type":"decimal","aliases":["sampleRate"]}]
    },"programmaticConfigurations":{
        "sampleRate":[{"type":"decimal","configurationNames":["sampleRate","ingestion.sampleRate"],
            "default":"1"}]
    }}"#;
    for name in ["sampleRate", "ingestion.sampleRate"] {
        for operation in ["initialize", "resolve_once"] {
            let mut resolver = WireResolver::default();
            let result = invoke(
                &mut resolver,
                json!({
                    "operation": operation,
                    "manifest": {"kind": "json", "value": manifest},
                    "inputs": {
                        "skip_defaults": operation == "resolve_once",
                        "layers": [
                            {"origin": "env_var", "entries": [{"name": "sampleRate", "value": "0.75"}]},
                            {"origin": "code", "entries": [
                                {"name": name, "value": {"kind":"number", "value": 0.5}}
                            ]}
                        ]
                    },
                }),
            )
            .unwrap();
            assert_eq!(result["status"], "complete", "{result}");
            let [rule, code] = result["settings"].as_array().unwrap().as_slice() else {
                panic!("expected both sampler settings");
            };
            assert_eq!(rule["name"], "DD_TRACE_SAMPLE_RATE");
            assert_eq!(rule["resolved"]["origin"], "env_var", "{operation}, {name}");
            assert_eq!(rule["resolved"]["value"]["value"], 0.75);
            assert_eq!(code["name"], "sampleRate");
            assert_eq!(code["resolved"]["origin"], "code");
            assert_eq!(code["resolved"]["input_name"], name);
            assert_eq!(code["resolved"]["value"]["value"], 0.5);
        }
    }
}

#[test]
fn programmatic_only_settings_require_code_names_without_raw_aliases() {
    for definition in [
        r#"{"type":"string"}"#,
        r#"{"type":"string","configurationNames":["mode"],"aliases":["DD_MODE"]}"#,
        r#"{"type":"string","configurationNames":["mode"],"aliasOnly":true}"#,
    ] {
        let manifest = format!(
            r#"{{"version":"2","supportedConfigurations":{{}},"programmaticConfigurations":{{"mode":[{definition}]}}}}"#
        );
        let result = initialize(&manifest, &json!({}), &json!([])).unwrap();
        assert_eq!(result["status"], "error", "{definition}");
        assert!(
            result["message"]
                .as_str()
                .unwrap()
                .contains("programmatic-only setting mode")
        );
    }
}

#[test]
fn rejects_the_same_setting_in_both_catalogs() {
    let manifest = r#"{"version":"2","supportedConfigurations":{
        "mode":[{"type":"string"}]
    },"programmaticConfigurations":{
        "mode":[{"type":"string","configurationNames":["mode"]}]
    }}"#;
    for operation in ["initialize", "resolve_once"] {
        let result = invoke(
            &mut WireResolver::default(),
            json!({
                "operation": operation,
                "manifest": {"kind": "json", "value": manifest},
                "inputs": {"skip_defaults": operation == "resolve_once"},
            }),
        )
        .unwrap();
        assert_eq!(result["status"], "error", "{operation}");
        assert_eq!(result["message"], "ambiguous configuration name mode");
    }
}

#[test]
fn python_map_policy_preserves_tag_parsing() {
    let manifest = r#"{"version":"2","supportedConfigurations":{
        "DD_TAGS":[{"type":"map","configurationNames":["tags"]}]
    }}"#;
    for (raw, expected) in [
        (
            "a:\tb:1 c:\u{0085}value\u{0085} plain",
            json!({"a":"b:1","c":"value","plain":""}),
        ),
        (
            "\u{001c}key\u{001f}: value with space\u{0085},\u{feff}bom:\u{feff}value, :ignored,dup:old,dup:new,,,",
            json!({"key":"value with space","\u{feff}bom":"\u{feff}value","dup":"new"}),
        ),
        ("\u{001c}\u{0085}:\u{0085}", json!({})),
        ("", json!({})),
    ] {
        let reply = invoke(
            &mut WireResolver::default(),
            json!({
                "operation":"initialize",
                "manifest":{"kind":"json","value":manifest},
                "policy":{"arrays":"python","booleans":"python","numbers":"python"},
                "inputs":{"layers":[{"origin":"env_var","entries":[{"name":"DD_TAGS","value":raw}]}]}
            }),
        )
        .unwrap();
        assert_eq!(reply["status"], "complete", "{reply}");
        assert_eq!(
            reply["settings"][0]["resolved"]["value"],
            json!({"kind":"map","value":expected}),
            "{raw:?}"
        );
        assert_eq!(reply["diagnostics"], json!([]));
    }
}

#[test]
fn ruby_collection_policies_preserve_types_and_tag_precedence() {
    let mut resolver = WireResolver::default();
    let manifest = r#"{"version":"2","supportedConfigurations":{
        "DD_LIST":[{"type":"array"}],
        "DD_TRACE_PEER_SERVICE_MAPPING":[{"type":"map"}],
        "DD_TAGS":[{"type":"map"}]
    }}"#;
    let reply = invoke(
        &mut resolver,
        json!({"operation":"initialize","manifest":{"kind":"json","value":manifest},
            "policy":{"arrays":"ruby"},"inputs":{"layers":[{"origin":"env_var","entries":[
            {"name":"DD_LIST","value":" \u{000b}one , \u{feff}two,\u{00a0}three, , "},
            {"name":"DD_TRACE_PEER_SERVICE_MAPPING","value":" first : second , :empty-key,blank:,\u{00a0}key:\u{00a0}value"},
            {"name":"DD_TAGS","value":"service.name:old,service:middle,SERVICE.NAME=last,DEPLOYMENT.ENVIRONMENT:old,deployment.environment.name=prod,deployment.environment:ignored,service.version:2,bare"}
        ]}]}}),
    )
    .unwrap();
    assert_eq!(reply["status"], "complete", "{reply}");
    let settings = reply["settings"].as_array().unwrap();
    assert_eq!(
        settings[0]["resolved"]["value"],
        json!({"kind":"array","value":[
            {"kind":"string","value":"one"},
            {"kind":"string","value":"\u{feff}two"},
            {"kind":"string","value":"\u{00a0}three"}
        ]})
    );
    assert_eq!(
        settings[1]["resolved"]["value"],
        json!({"kind":"map","value":{"first ":" second","":"empty-key","blank":"","\u{00a0}key":"\u{00a0}value"}})
    );
    assert_eq!(
        settings[2]["resolved"]["value"],
        json!({"kind":"map","value":{"service":"last","env":"prod","version":"2","bare":""}})
    );
    assert_eq!(reply["diagnostics"], json!([]));

    let reply = invoke(
        &mut resolver,
        json!({"operation":"resolve","inputs":{"layers":[{"origin":"local_stable_config","entries":[
            {"name":"DD_TRACE_PEER_SERVICE_MAPPING","value":"bare"},
            {"name":"DD_TAGS","value":" key:value\u{000b}other=one\u{0085}two\tservice.name:api"}
        ]}]}}),
    )
    .unwrap();
    assert_eq!(reply["status"], "complete", "{reply}");
    assert!(reply["settings"][1]["resolved"].is_null());
    assert_eq!(
        reply["diagnostics"][0]["name"],
        "DD_TRACE_PEER_SERVICE_MAPPING"
    );
    assert_eq!(
        reply["settings"][2]["resolved"]["value"],
        json!({"kind":"map","value":{"key":"value","other":"one\u{0085}two","service":"api"}})
    );
}

#[test]
fn applies_parser_policy_on_raw_and_typed_inputs() {
    let result = initialize(
        r#"{"version":"2","supportedConfigurations":{
            "DD_BOOL":[{"type":"boolean","default":"false"}],
            "DD_CIVISIBILITY_DYNAMIC_ATR_BUCKETS":[{"type":"array"}],
            "OTEL_TEST_HEADERS":[{"type":"map"}],
            "DD_JSON":[{"type":"json","default":"{}"}],
            "DD_LIMIT":[{"type":"int","configurationNames":["limit"]}],
            "DD_LITERAL_MAP":[{"type":"map"}]
        }}"#,
        &json!({"layers":[
            {"origin":"env_var","entries":[
                {"name":"DD_BOOL","value":"t"},
                {"name":"DD_CIVISIBILITY_DYNAMIC_ATR_BUCKETS","value":"first, ,last,"},
                {"name":"OTEL_TEST_HEADERS","value":"first%20key=a%2Fb,tag=on"},
                {"name":"DD_JSON","value":"[\"kept\"]"},
                {"name":"DD_LITERAL_MAP","value":"first%20key:a%2Fb"}
            ]},
            {"origin":"fleet_stable_config","skip_empty":true,"entries":[
                {"name":"DD_BOOL","value":""},{"name":"DD_JSON","value":"{"}
            ]},
            {"origin":"code","entries":[{"name":"limit","value":{"kind":"number","value":2.5}}]}
        ]}),
        &json!([]),
    )
    .unwrap();
    assert_eq!(result["status"], "complete");
    let settings = result["settings"].as_array().unwrap();
    assert_eq!(settings[0]["resolved"]["value"]["value"], true);
    assert_eq!(
        settings[1]["resolved"]["value"]["value"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["value"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["first", "", "last", ""],
    );
    assert_eq!(
        settings[2]["resolved"]["value"]["value"]["first key"],
        "a/b"
    );
    assert_eq!(settings[3]["resolved"]["value"]["value"], "[\"kept\"]");
    assert_eq!(settings[4]["resolved"]["value"]["value"], 2.0);
    assert_eq!(settings[4]["resolved"]["origin"], "code");
    assert_eq!(
        settings[5]["resolved"]["value"]["value"],
        json!({"first%20key":"a%2Fb"})
    );
    assert_eq!(result["diagnostics"].as_array().unwrap().len(), 1);
    assert_eq!(result["diagnostics"][0]["name"], "DD_JSON");
}

#[test]
fn reports_the_supplied_spelling_for_each_programmatic_attempt() {
    let result = initialize(
        r#"{"version":"2","supportedConfigurations":{
            "DD_TRACE_SAMPLE_RATE":[{"type":"decimal","transform":"sampleRate",
                "configurationNames":["sampleRate","ingestion.sampleRate"]}]
        }}"#,
        &json!({"skip_defaults":true,"report_sources":true,"layers":[
            {"origin":"env_var","entries":[{"name":"DD_TRACE_SAMPLE_RATE","value":"invalid"}]},
            {"origin":"code","entries":[
                {"name":"sampleRate","value":{"kind":"number","value":1.2}},
                {"name":"ingestion.sampleRate","value":{"kind":"number","value":-0.5}}
            ]}
        ]}),
        &json!([]),
    )
    .unwrap();
    assert_eq!(result["status"], "complete");
    let [canonical, first, second] = result["sources"].as_array().unwrap().as_slice() else {
        panic!("all attempts must be reported");
    };
    assert_eq!(canonical["name"], "DD_TRACE_SAMPLE_RATE");
    assert!(canonical.get("input_name").is_none());
    assert_eq!(first["name"], "DD_TRACE_SAMPLE_RATE");
    assert_eq!(first["input_name"], "sampleRate");
    assert_eq!(first["parsed"]["value"], 1.2);
    assert_eq!(first["value"]["value"], 1.0);
    assert_eq!(second["name"], "DD_TRACE_SAMPLE_RATE");
    assert_eq!(second["input_name"], "ingestion.sampleRate");
    assert_eq!(second["parsed"]["value"], -0.5);
    assert_eq!(second["value"]["value"], 0.0);
    let [canonical, first, second] = result["diagnostics"].as_array().unwrap().as_slice() else {
        panic!("all attempts must have a diagnostic");
    };
    assert!(canonical.get("input_name").is_none());
    assert_eq!(canonical["problem"]["kind"], "invalid_value");
    assert_eq!(first["input_name"], "sampleRate");
    assert_eq!(
        first["problem"]["message"],
        "Sample rate out of range between 0 and 1"
    );
    assert_eq!(second["input_name"], "ingestion.sampleRate");
    assert_eq!(
        result["settings"][0]["resolved"]["input_name"],
        "ingestion.sampleRate"
    );
}

#[test]
fn reports_configuration_ids_for_overridden_and_rejected_attempts() {
    let result = initialize(
        r#"{"version":"2","supportedConfigurations":{
            "DD_MODE":[{"type":"string","default":"info","allowed":"info|debug",
                "configurationNames":["logMode"]}]
        }}"#,
        &json!({"report_sources":true,"layers":[
            {"origin":"local_stable_config","entries":[
                {"name":"DD_MODE","value":"debug","config_id":"local-policy"}
            ]},
            {"origin":"fleet_stable_config","entries":[
                {"name":"DD_MODE","value":"invalid","config_id":"fleet-policy"}
            ]},
            {"origin":"code","entries":[
                {"name":"logMode","value":{"kind":"string","value":"info"}}
            ]}
        ]}),
        &json!([]),
    )
    .unwrap();
    assert_eq!(result["status"], "complete");
    let [default, local, fleet, code] = result["sources"].as_array().unwrap().as_slice() else {
        panic!("all attempts must be reported");
    };
    assert_eq!(local["config_id"], "local-policy");
    assert_eq!(local["value"]["value"], "debug");
    assert_eq!(fleet["config_id"], "fleet-policy");
    assert!(fleet["value"].is_null());
    assert!(default.get("config_id").is_none());
    assert!(code.get("config_id").is_none());
    let winner = &result["settings"][0]["resolved"];
    assert_eq!(winner["origin"], "code");
    assert!(winner.get("config_id").is_none());
}

#[test]
fn formats_ecmascript_numbers_for_string_coercion_and_allowed_patterns() {
    let mut resolver = WireResolver::default();
    let midpoint = 1_571_277_825_824_000.0 + 0.25;
    let result = invoke(
        &mut resolver,
        json!({
            "operation": "initialize",
            "manifest": {"kind": "json", "value": r#"{"version":"2","supportedConfigurations":{
                "DD_TEXT":[{"type":"string","configurationNames":["text"]}],
                "DD_DECIMAL":[{"type":"decimal","allowed":"1571277825824000\\.2"}]
            }}"#},
            "policy": {"numbers": "ecma_script", "coerce_code": true},
            "inputs": {"layers": [{"origin": "env_var", "entries": [
                {"name": "DD_DECIMAL", "value": "1571277825824000.25"}
            ]}]},
        }),
    )
    .unwrap();
    assert_eq!(
        result["settings"][1]["resolved"]["value"]["value"],
        midpoint
    );
    assert_eq!(result["diagnostics"], json!([]));

    for (number, expected) in [
        (midpoint, "1571277825824000.2"),
        (-midpoint, "-1571277825824000.2"),
        (-0.0, "0"),
        (1e-7, "1e-7"),
        (1e-6, "0.000001"),
        (1e20, "100000000000000000000"),
        (1e21, "1e+21"),
    ] {
        let result = invoke(
            &mut resolver,
            json!({
                "operation": "resolve",
                "inputs": {"layers": [{"origin": "code", "entries": [
                    {"name": "text", "value": {"kind": "number", "value": number}}
                ]}]},
            }),
        )
        .unwrap();
        assert_eq!(
            result["settings"][0]["resolved"]["value"]["value"],
            expected
        );
    }
}

#[test]
fn resolves_python_lists_with_python_whitespace() {
    let mut resolver = WireResolver::default();
    let input = "\u{001c}TrAcEcOnTeXt\u{0085}, \u{feff}b3, ,baggage";
    let result = invoke(
        &mut resolver,
        json!({
            "operation": "initialize",
            "manifest": {"kind": "json", "value": r#"{"version":"2","supportedConfigurations":{
                "DD_TRACE_PROPAGATION_STYLE_EXTRACT":[{
                    "type":"array","configurationNames":["tracePropagationStyle.extract"]
                }]
            }}"#},
            "policy": {"arrays": "python"},
            "inputs": {"report_sources": true, "skip_defaults": true, "layers": [{"origin": "fleet_stable_config", "entries": [
                {"name": "DD_TRACE_PROPAGATION_STYLE_EXTRACT", "value": input, "config_id": "propagation-policy"}
            ]}]},
        }),
    )
    .unwrap();
    assert_eq!(result["status"], "complete", "{result}");
    let setting = &result["settings"][0];
    assert_eq!(setting["property"], "tracePropagationStyle.extract");
    assert_eq!(setting["resolved"]["origin"], "fleet_stable_config");
    assert_eq!(setting["resolved"]["config_id"], "propagation-policy");
    assert_eq!(
        setting["resolved"]["value"]["value"],
        json!([
            {"kind": "string", "value": "TrAcEcOnTeXt"},
            {"kind": "string", "value": "\u{feff}b3"},
            {"kind": "string", "value": "baggage"},
        ])
    );
    assert_eq!(result["sources"][0]["input"], input);
}

#[test]
fn reports_later_unknown_options_after_pending_diagnostics() {
    let mut resolver = WireResolver::default();
    let pending = invoke(
        &mut resolver,
        json!({
            "operation":"initialize",
            "manifest":{"kind":"json","value":r#"{"version":"2","supportedConfigurations":{
            "DD_SECRET":[{"type":"string","sensitive":true,"transform":"fixture.secret"}]
        }}"#},
            "host_transforms":[{"name":"fixture.secret","input":"string","output":"string","slot":6}],
            "inputs":{"report_sources":true,"layers":[
                {"origin":"env_var","entries":[{"name":"DD_SECRET","value":"private"}]},
                {"origin":"code","entries":[{"name":"typo","value":"extra"}]}
            ]}
        }),
    );
    let pending = pending.unwrap();
    assert_eq!(pending["status"], "pending");
    assert_eq!(pending["requests"][0]["slot"], 6);
    let reply = invoke(
        &mut resolver,
        json!({
            "operation":"resume",
            "outcomes":[{"status":"reject","diagnostic":"contains private input"}]
        }),
    );
    let reply = reply.unwrap();
    assert_eq!(reply["status"], "complete");
    assert_eq!(reply["diagnostics"][0]["name"], "DD_SECRET");
    assert_eq!(
        reply["diagnostics"][0]["problem"]["kind"],
        "transform_rejected"
    );
    assert!(reply["diagnostics"][0]["problem"]["message"].is_null());
    assert_eq!(reply["diagnostics"][1]["problem"]["kind"], "unknown_option");
    assert!(reply["diagnostics"][1].get("input_name").is_none());
    assert_eq!(reply["sources"], json!([]));
    assert!(reply["settings"][0]["resolved"].is_null());
}

#[test]
fn accepts_prepared_manifest_from_path() {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/supported-configurations.json");
    let mut registry = TransformRegistry::with_builtins();
    registry
        .register(
            "fixture.read",
            libdd_config_core::Transform::host(
                libdd_config_core::ValueKind::String,
                libdd_config_core::ValueKind::String,
                1,
            ),
        )
        .unwrap();
    assert!(ConfigSchema::from_path(manifest, ParsePolicy::default(), &registry).is_ok());
}

#[test]
fn rejects_malformed_json_supplied_as_a_typed_value() {
    let reply = initialize(
        r#"{"version":"2","supportedConfigurations":{
            "DD_JSON":[{"type":"json","default":"{}"}],
            "DD_ARRAY":[{"type":"array","default":"original"}]
        }}"#,
        &json!({"layers":[{"origin":"env_var","entries":[
            {"name":"DD_JSON","value":{"kind":"json","value":"{"}},
            {"name":"DD_ARRAY","value":{"kind":"array","value":[{"kind":"json","value":"{"}]}}
        ]}]}),
        &json!([]),
    )
    .unwrap();
    assert_eq!(reply["status"], "complete");
    assert_eq!(reply["settings"][0]["resolved"]["origin"], "default");
    assert_eq!(reply["settings"][0]["resolved"]["value"]["value"], "{}");
    assert_eq!(reply["settings"][1]["resolved"]["origin"], "default");
    assert_eq!(reply["diagnostics"].as_array().unwrap().len(), 2);
}

#[test]
fn rejects_malformed_json_returned_by_a_host_transform() {
    let mut resolver = WireResolver::default();
    let pending = invoke(&mut resolver, json!({
        "operation":"initialize",
        "manifest":{"kind":"json","value":r#"{"version":"2","supportedConfigurations":{
            "DD_JSON":[{"type":"string","transform":"fixture.json"}]
        }}"#},
        "host_transforms":[{"name":"fixture.json","input":"string","output":"json","slot":3}],
        "inputs":{"layers":[{"origin":"env_var","entries":[{"name":"DD_JSON","value":"value"}]}]}
    })).unwrap();
    assert_eq!(pending["status"], "pending");
    let reply = invoke(
        &mut resolver,
        json!({
            "operation":"resume",
            "outcomes":[{"status":"accept","value":{"kind":"json","value":"{"}}]
        }),
    )
    .unwrap();
    assert_eq!(reply["status"], "error");
    assert_eq!(
        reply["message"],
        "transform returned an incompatible value for DD_JSON"
    );
}

#[test]
fn rejects_invalid_resume_and_allows_a_fresh_startup() {
    let mut resolver = WireResolver::default();
    let startup = json!({
        "operation": "resolve_startup",
        "manifest": {"kind":"json","value":r#"{"version":"2","supportedConfigurations":{
            "DD_TEST":[{"type":"string","default":"input","transform":"fixture.parse"}]
        }}"#},
        "host_transforms":[{"name":"fixture.parse","input":"string","output":"string","slot":3}]
    });
    let pending = invoke(&mut resolver, startup.clone()).unwrap();
    assert_eq!(pending["status"], "pending");
    let rejected = invoke(&mut resolver, json!({"operation":"resume","outcomes":[]})).unwrap();
    assert_eq!(rejected["status"], "error");
    let restarted = invoke(&mut resolver, startup).unwrap();
    assert_eq!(restarted["status"], "pending");
}
