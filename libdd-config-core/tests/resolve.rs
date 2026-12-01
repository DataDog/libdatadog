// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use libdd_config_core::{
    AliasOrder, ConfigSchema, DiagnosticKind, Entry, Error, InputValue, Layer, Number,
    NumberSyntax, Origin, ParsePolicy, Resolution, ResolveInputs, Transform, TransformContext,
    TransformRegistry, TransformResult, Value, ValueKind,
};

fn layer(origin: Origin, entries: &[(&str, &str)]) -> Layer {
    let config_id = match origin {
        Origin::LocalStableConfig => Some("local-match"),
        Origin::FleetStableConfig => Some("fleet-match"),
        _ => None,
    };
    Layer {
        origin,
        entries: entries
            .iter()
            .map(|&(name, raw)| Entry {
                name: name.to_owned(),
                value: InputValue::Raw(raw.to_owned()),
                config_id: config_id.map(str::to_owned),
            })
            .collect(),
        skip_empty: false,
        alias_order: AliasOrder::AsProvided,
    }
}

fn normalized_mode(value: Value, _: TransformContext<'_>) -> TransformResult {
    let Value::String(value) = value else {
        return TransformResult::Reject {
            diagnostic: Some("fixture expects a string".to_owned()),
        };
    };
    TransformResult::accept(Value::String(value.to_ascii_lowercase()))
}

#[test]
fn looks_up_programmatic_settings_by_canonical_name() {
    let schema = ConfigSchema::from_bytes(
        br#"{"version":"2","supportedConfigurations":{
            "DD_TRACE_SAMPLE_RATE":[{"type":"decimal","default":"0.75",
                "aliases":["sampleRate","OLD_SAMPLE_RATE"]}]
        },"programmaticConfigurations":{
            "sampleRate":[{"type":"decimal","default":"1",
                "configurationNames":["ingestion.sampleRate"]}],
            "loggerMode":[{"type":"string","default":"info","configurationNames":["logging.mode"]}]
        }}"#,
        ParsePolicy::default(),
        &TransformRegistry::default(),
    )
    .unwrap();
    let resolve = |inputs| {
        let Resolution::Complete(config) = schema.resolve(inputs).unwrap() else {
            panic!("the manifest has no host transforms");
        };
        config
    };

    let defaults = resolve(ResolveInputs::default());
    let code_default = defaults.get("sampleRate").unwrap();
    assert_eq!(code_default.value, Value::Number(Number::Float(1.0)));
    assert_eq!(code_default.origin, Origin::Default);
    assert_eq!(
        defaults.get("loggerMode").unwrap().value.as_str(),
        Some("info")
    );

    let environment = || layer(Origin::EnvVar, &[("sampleRate", "0.25")]);
    let configured = resolve(ResolveInputs {
        layers: vec![
            environment(),
            Layer {
                origin: Origin::Code,
                entries: vec![Entry {
                    name: "ingestion.sampleRate".into(),
                    value: InputValue::Typed(Value::Number(Number::Float(0.5))),
                    config_id: None,
                }],
                skip_empty: false,
                alias_order: AliasOrder::AsProvided,
            },
        ],
        ..ResolveInputs::default()
    });
    let code = configured.get("sampleRate").unwrap();
    assert_eq!(code.value, Value::Number(Number::Float(0.5)));
    assert_eq!(code.origin, Origin::Code);
    let rule = configured.get("DD_TRACE_SAMPLE_RATE").unwrap();
    assert_eq!(rule.value, Value::Number(Number::Float(0.25)));
    assert_eq!(rule.origin, Origin::EnvVar);
    assert_eq!(configured.get("OLD_SAMPLE_RATE"), Some(rule));

    let raw_only = resolve(ResolveInputs {
        layers: vec![environment()],
        skip_defaults: true,
        ..ResolveInputs::default()
    });
    assert!(raw_only.get("sampleRate").is_none());
    assert_eq!(raw_only.get("DD_TRACE_SAMPLE_RATE"), Some(rule));
}

#[test]
fn selects_and_validates_one_name_per_source() {
    let mut transforms = TransformRegistry::with_builtins();
    transforms
        .register(
            "fixture.normalize_mode",
            Transform::new(ValueKind::String, ValueKind::String, normalized_mode),
        )
        .unwrap();
    let schema = ConfigSchema::from_bytes(
        br#"{"version":"2","supportedConfigurations":{
            "DD_MODE":[{"type":"string","default":"INFO","aliases":["OLD_MODE"],
            "configurationNames":["logMode"],
            "allowed":{"pattern":"info|debug","ignoreCase":true,"validateDefault":true},
            "transform":"fixture.normalize_mode"}],
            "DD_SECRET":[{"type":"string","default":null,"sensitive":true}]
        }}"#,
        ParsePolicy::default(),
        &transforms,
    )
    .unwrap();

    let inputs = ResolveInputs {
        layers: vec![
            layer(
                Origin::LocalStableConfig,
                &[("OLD_MODE", "DEBUG"), ("DD_SECRET", "private")],
            ),
            layer(
                Origin::EnvVar,
                &[("OLD_MODE", "INFO"), ("DD_MODE", "invalid")],
            ),
            layer(Origin::FleetStableConfig, &[("DD_MODE", "bad")]),
        ],
        report_sources: true,
        ..ResolveInputs::default()
    };
    let Resolution::Complete(config) = schema.resolve(inputs).unwrap() else {
        panic!("all transforms are bound in Rust");
    };
    let mode = config.get("DD_MODE").unwrap();
    assert_eq!(mode.value.as_str(), Some("debug"));
    assert_eq!(mode.origin, Origin::LocalStableConfig);
    assert_eq!(mode.input_name.as_deref(), Some("OLD_MODE"));
    assert_eq!(mode.config_id.as_deref(), Some("local-match"));
    assert_eq!(config.get("OLD_MODE"), Some(mode));
    assert_eq!(config.settings().next().unwrap().property, "logMode");
    assert_eq!(
        config.get("DD_SECRET").unwrap().value.as_str(),
        Some("private")
    );
    assert_eq!(config.diagnostics().len(), 2);
    assert_eq!(config.diagnostics()[0].origin, Origin::EnvVar);
    assert_eq!(
        config.diagnostics()[0].problem,
        DiagnosticKind::DisallowedValue
    );
    assert_eq!(config.source_events().len(), 4);
    let events = config.source_events();
    assert_eq!(
        events
            .iter()
            .map(|event| event.config_id.as_deref())
            .collect::<Vec<_>>(),
        [None, Some("local-match"), None, Some("fleet-match")]
    );
    assert_eq!(
        events[0].parsed.as_ref().and_then(Value::as_str),
        Some("INFO")
    );
    assert_eq!(
        events[1].parsed.as_ref().and_then(Value::as_str),
        Some("DEBUG")
    );
    assert_eq!(
        events[2].parsed.as_ref().and_then(Value::as_str),
        Some("invalid")
    );
    assert_eq!(events[2].value, None);
    assert!(
        !config
            .source_events()
            .iter()
            .any(|event| event.name == "DD_SECRET")
    );
}

#[test]
fn registers_another_input_kind_under_a_builtin_name() {
    let name = "toLowerCase";
    let custom_string = Transform::host(ValueKind::String, ValueKind::String, 5);
    TransformRegistry::default()
        .register(name, custom_string)
        .unwrap();

    let mut transforms = TransformRegistry::with_builtins();
    assert!(matches!(
        transforms.register(name, custom_string),
        Err(Error::DuplicateTransform(duplicate)) if duplicate == name
    ));
    let custom_bool = Transform::host(ValueKind::Boolean, ValueKind::Boolean, 9);
    transforms.register(name, custom_bool).unwrap();
    transforms
        .register(
            name,
            Transform::host(ValueKind::Decimal, ValueKind::Decimal, 12),
        )
        .unwrap();
    assert!(matches!(
        transforms.register(name, custom_bool),
        Err(Error::DuplicateTransform(duplicate)) if duplicate == name
    ));

    let schema = ConfigSchema::from_bytes(
        br#"{"version":"2","supportedConfigurations":{
            "DD_MODE":[{"type":"string","default":"INFO","transform":"toLowerCase"}],
            "DD_DEBUG":[{"type":"boolean","transform":"toLowerCase"}],
            "DD_RATIO":[{"type":"decimal","transform":"toLowerCase"}]
        }}"#,
        ParsePolicy::default(),
        &transforms,
    )
    .unwrap();
    let Resolution::Pending(pending) = schema
        .resolve(ResolveInputs {
            layers: vec![layer(
                Origin::EnvVar,
                &[("DD_DEBUG", "true"), ("DD_RATIO", "0.25")],
            )],
            ..ResolveInputs::default()
        })
        .unwrap()
    else {
        panic!("the custom Boolean transform requires a host reply");
    };
    let [request, ratio] = pending.requests() else {
        panic!("the built-in string transform runs in Rust");
    };
    assert_eq!(request.slot, 9);
    assert_eq!(request.key, "DD_DEBUG");
    assert_eq!(request.value.as_bool(), Some(true));

    assert_eq!(ratio.slot, 12);
    assert_eq!(ratio.key, "DD_RATIO");
    assert_eq!(ratio.value, Value::Number(Number::Float(0.25)));

    let outcomes = vec![
        TransformResult::accept(request.value.clone()),
        TransformResult::accept(ratio.value.clone()),
    ];
    let snapshot = pending.resume(outcomes).unwrap();
    assert_eq!(
        snapshot.get("DD_RATIO").unwrap().value,
        Value::Number(Number::Float(0.25))
    );
    assert_eq!(
        snapshot.get("DD_MODE").unwrap().value.as_str(),
        Some("info")
    );
    assert_eq!(
        snapshot.get("DD_DEBUG").unwrap().value.as_bool(),
        Some(true)
    );
}

#[test]
fn batches_host_values_and_resumes_in_source_order() {
    let mut transforms = TransformRegistry::default();
    transforms
        .register(
            "fixture.read",
            Transform::host(ValueKind::String, ValueKind::String, 9),
        )
        .unwrap();
    let schema = ConfigSchema::from_bytes(
        br#"{"version":"2","supportedConfigurations":{
            "DD_FILE":[{"type":"string","configurationNames":["path"],"default":null,
                "allowed":"/[^/]+","transform":"fixture.read"}],
            "DD_DEBUG":[{"type":"boolean","default":"false"}]
        }}"#,
        ParsePolicy::default(),
        &transforms,
    )
    .unwrap();
    let inputs = ResolveInputs {
        layers: vec![
            layer(Origin::LocalStableConfig, &[("DD_FILE", "/local")]),
            layer(
                Origin::EnvVar,
                &[("DD_FILE", "/missing"), ("DD_DEBUG", "1")],
            ),
            layer(Origin::FleetStableConfig, &[("DD_FILE", "denied")]),
        ],
        report_sources: true,
        ..ResolveInputs::default()
    };
    let Resolution::Pending(pending) = schema.resolve(inputs).unwrap() else {
        panic!("file reads require the caller");
    };
    let [first, second] = pending.requests() else {
        panic!("the disallowed path never reaches the transformer");
    };
    assert_eq!(first.slot, 9);
    assert_eq!(first.key, "DD_FILE");
    assert_eq!(first.value.as_str(), Some("/local"));
    assert_eq!(second.origin, Origin::EnvVar);
    assert_eq!(second.value.as_str(), Some("/missing"));

    let config = pending
        .resume(vec![
            TransformResult::accept(Value::String("contents".to_owned())),
            TransformResult::Reject {
                diagnostic: Some("missing".to_owned()),
            },
        ])
        .unwrap();
    let file = config.get("DD_FILE").unwrap();
    assert_eq!(file.value.as_str(), Some("contents"));
    assert_eq!(file.origin, Origin::LocalStableConfig);
    assert_eq!(config.get("DD_DEBUG").unwrap().value.as_bool(), Some(true));
    assert_eq!(
        config.diagnostics()[0].problem,
        DiagnosticKind::TransformRejected(Some("missing".to_owned()))
    );
    assert_eq!(
        config.diagnostics()[1].problem,
        DiagnosticKind::DisallowedValue
    );
}

#[test]
fn anchors_extended_regex_with_trailing_comment() {
    let schema = ConfigSchema::from_bytes(
        br#"{"version":"2","supportedConfigurations":{"DD_KEY":[
            {"type":"string","allowed":"(?x) f o o | foo\\ bar # trailing comment","default":"foo bar"}
        ]}}"#,
        ParsePolicy::default(),
        &TransformRegistry::default(),
    )
    .unwrap();

    let inputs = ResolveInputs {
        layers: vec![layer(Origin::EnvVar, &[("DD_KEY", "prefix foo bar")])],
        ..ResolveInputs::default()
    };
    let Resolution::Complete(config) = schema.resolve(inputs).unwrap() else {
        panic!("no host transforms");
    };
    assert_eq!(
        config.get("DD_KEY").unwrap().value.as_str(),
        Some("foo bar")
    );
    assert_eq!(
        config.diagnostics()[0].problem,
        DiagnosticKind::DisallowedValue
    );
}

#[test]
fn schema_rejects_unknown_transform_and_invalid_regexp() {
    let transforms = TransformRegistry::default();
    let unbound = br#"{"version":"2","supportedConfigurations":{"DD_KEY":[
        {"type":"string","transform":"missing"}
    ]}}"#;
    let malformed_pattern = br#"{"version":"2","supportedConfigurations":{"DD_KEY":[
        {"type":"string","allowed":"["}
    ]}}"#;
    let unmatched_group = br#"{"version":"2","supportedConfigurations":{"DD_KEY":[
        {"type":"string","allowed":")(?:"}
    ]}}"#;
    assert!(matches!(
        ConfigSchema::from_bytes(unbound, ParsePolicy::default(), &transforms),
        Err(Error::UnboundTransform { key, name }) if key == "DD_KEY" && name == "missing"
    ));
    for pattern in [malformed_pattern.as_slice(), unmatched_group.as_slice()] {
        assert!(matches!(
            ConfigSchema::from_bytes(pattern, ParsePolicy::default(), &transforms),
            Err(Error::Regex { key, .. }) if key == "DD_KEY"
        ));
    }
}

#[test]
fn preserves_parsed_numbers_and_warns_on_adjustment() {
    let schema = ConfigSchema::from_bytes(
        br#"{"version":"2","supportedConfigurations":{
            "DD_RATE":[{"type":"decimal","default":"0.5","transform":"sampleRate",
                        "configurationNames":["rate"]}],
            "DD_LIMIT":[{"type":"int","default":"30","allowed":"[0-9]+"}]
        }}"#,
        ParsePolicy {
            numbers: NumberSyntax::EcmaScript,
            coerce_code: true,
            ..ParsePolicy::default()
        },
        &TransformRegistry::with_builtins(),
    )
    .unwrap();
    let Resolution::Complete(config) = schema
        .resolve(ResolveInputs {
            layers: vec![
                layer(
                    Origin::EnvVar,
                    &[("DD_LIMIT", "0x3e"), ("DD_RATE", "-0.75")],
                ),
                layer(Origin::Code, &[("rate", "Infinity")]),
            ],
            ..ResolveInputs::default()
        })
        .unwrap()
    else {
        panic!("sample rate is a built-in");
    };
    assert_eq!(
        config.get("DD_LIMIT").unwrap().value,
        Value::Number(Number::Float(62.0))
    );
    assert_eq!(
        config.get("DD_RATE").unwrap().value,
        Value::Number(Number::Float(1.0))
    );
    assert_eq!(config.get("DD_RATE").unwrap().origin, Origin::Code);
    assert_eq!(config.diagnostics().len(), 2);
    assert!(matches!(
        config.diagnostics()[0].problem,
        DiagnosticKind::TransformWarning(_)
    ));
    assert!(config.source_events().is_empty());
}

#[test]
fn can_choose_aliases_by_declaration_or_input_order() {
    let schema = ConfigSchema::from_bytes(
        br#"{"version":"2","supportedConfigurations":{
            "DD_MODE":[{"type":"string","aliases":["FIRST","SECOND","ROOT_MODE"]}],
            "ROOT_MODE":[{"type":"string","default":"fallback"}]
        }}"#,
        ParsePolicy::default(),
        &TransformRegistry::default(),
    )
    .unwrap();
    for (alias_order, expected) in [
        (AliasOrder::AsProvided, "two"),
        (AliasOrder::AsDeclared, "one"),
    ] {
        let mut environment = layer(
            Origin::EnvVar,
            &[
                ("SECOND", "two"),
                ("ROOT_MODE", "configured"),
                ("FIRST", "one"),
            ],
        );
        environment.alias_order = alias_order;
        let Resolution::Complete(config) = schema
            .resolve(ResolveInputs {
                layers: vec![environment],
                ..ResolveInputs::default()
            })
            .unwrap()
        else {
            panic!("no host transforms");
        };
        assert_eq!(
            config.get("DD_MODE").unwrap().value.as_str(),
            Some(expected)
        );
        assert_eq!(
            config.get("ROOT_MODE").unwrap().value.as_str(),
            Some("configured")
        );
    }
}

#[test]
fn checks_integer_transform_results() {
    let mut transforms = TransformRegistry::default();
    transforms
        .register(
            "fixture.count",
            Transform::host(ValueKind::Integer, ValueKind::Integer, 4),
        )
        .unwrap();
    let schema = ConfigSchema::from_bytes(
        br#"{"version":"2","supportedConfigurations":{
            "DD_COUNT":[{"type":"int","transform":"fixture.count"}]
        }}"#,
        ParsePolicy::default(),
        &transforms,
    )
    .unwrap();
    for (number, expected) in [(1.5, false), (2.0, true), (f64::NAN, false)] {
        let Resolution::Pending(pending) = schema
            .resolve(ResolveInputs {
                layers: vec![layer(Origin::EnvVar, &[("DD_COUNT", "2")])],
                ..ResolveInputs::default()
            })
            .unwrap()
        else {
            panic!("this transform is supplied by the host");
        };
        let result = pending.resume(vec![TransformResult::accept(Value::Number(Number::Float(
            number,
        )))]);
        if expected {
            assert_eq!(
                result.unwrap().get("DD_COUNT").unwrap().value,
                Value::Number(Number::Float(number))
            );
        } else {
            assert!(matches!(result, Err(Error::InvalidTransformResult(key)) if key == "DD_COUNT"));
        }
    }
}

#[test]
fn rejects_ambiguous_binding_names() {
    let registry = TransformRegistry::default();
    for (key, scope) in [("alias", "aliases"), ("option", "configurationNames")] {
        let manifest = serde_json::json!({
            "version": "2",
            "supportedConfigurations": {
                "DD_FIRST": [{ "type": "string", (scope): [key] }],
                "DD_SECOND": [{ "type": "string", (scope): [key] }],
            }
        });
        assert!(matches!(
            ConfigSchema::from_bytes(manifest.to_string().as_bytes(), ParsePolicy::default(), &registry),
            Err(Error::AmbiguousName(name)) if name == key
        ));
    }
}

#[test]
fn validates_the_allowed_regexp_input_type() {
    let config = br#"{"version":"2","supportedConfigurations":{
        "DD_ITEMS":[{"type":"array","default":["a","b"],"allowed":"a,b"}]
    }}"#;
    assert!(matches!(
        ConfigSchema::from_bytes(config, ParsePolicy::default(), &TransformRegistry::default()),
        Err(Error::UnsupportedValidationKind(key)) if key == "DD_ITEMS"
    ));
}

#[test]
fn parses_space_separated_tags_and_preserves_values_when_comma_separated() {
    let schema = ConfigSchema::from_bytes(
        br#"{"version":"2","supportedConfigurations":{
            "DD_TAGS":[{"type":"map","parse":{"mapSyntax":"colon_or_space_separated"}}],
            "DD_MODE":[{"type":"string","default":"test","transform":"toUpperCase"}]
        }}"#,
        ParsePolicy::default(),
        &TransformRegistry::with_builtins(),
    )
    .unwrap();
    for (supplied, expected) in [
        ("env:test service:Demo", "test"),
        ("env:test env,service:Demo", "test env"),
    ] {
        let Resolution::Complete(config) = schema
            .resolve(ResolveInputs {
                layers: vec![layer(Origin::EnvVar, &[("DD_TAGS", supplied)])],
                ..ResolveInputs::default()
            })
            .unwrap()
        else {
            panic!("upper case has a native binding");
        };
        let Value::Map(tags) = &config.get("DD_TAGS").unwrap().value else {
            panic!("tags are a map");
        };
        assert_eq!(tags.get("env").map(String::as_str), Some(expected));
        assert_eq!(tags.get("service").map(String::as_str), Some("Demo"));
        assert_eq!(config.get("DD_MODE").unwrap().value.as_str(), Some("TEST"));
    }
}

#[test]
fn resolves_layers_over_caller_owned_defaults() {
    let mut transforms = TransformRegistry::default();
    transforms
        .register(
            "fixture.lookup",
            Transform::host(ValueKind::String, ValueKind::String, 5),
        )
        .unwrap();
    let schema = ConfigSchema::from_bytes(
        br#"{"version":"2","supportedConfigurations":{
            "DD_LOOKUP":[{"type":"string","default":"test","transform":"fixture.lookup"}],
            "DD_DEBUG":[{"type":"boolean","default":"false"}]
        }}"#,
        ParsePolicy::default(),
        &transforms,
    )
    .unwrap();
    let Resolution::Complete(snapshot) = schema
        .resolve(ResolveInputs {
            layers: vec![layer(Origin::EnvVar, &[("DD_DEBUG", "true")])],
            skip_defaults: true,
            report_sources: true,
        })
        .unwrap()
    else {
        panic!("the default transformer was skipped");
    };
    assert!(snapshot.get("DD_LOOKUP").is_none());
    assert_eq!(
        snapshot.get("DD_DEBUG").unwrap().value.as_bool(),
        Some(true)
    );
    let [debug] = snapshot.source_events() else {
        panic!("only the explicit environment setting was read");
    };
    assert!(debug.parsed.is_none());
    assert_eq!(debug.origin, Origin::EnvVar);
}
