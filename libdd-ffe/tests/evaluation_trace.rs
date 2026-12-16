// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! A separate test binary isolates trace capture from the telemetry unit-test subscriber.

use std::sync::Mutex;

use chrono::Utc;
use libdd_ffe::rules_based::{
    Attribute, Configuration, EvaluationContext, EvaluationOptions, ExpectedFlagType,
    ExperimentationOptOutMode, UniversalFlagConfig,
};
use serde_json::{Value, json};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata};

static TRACES: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
static DIAGNOSTICS: Mutex<Vec<(Level, String)>> = Mutex::new(Vec::new());

#[derive(Default)]
struct Fields {
    message: String,
    flag_key: Option<String>,
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "flag_key" => self.flag_key = Some(value.to_owned()),
            "message" => self.message = value.to_owned(),
            _ => {}
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        }
    }
}

struct TraceSubscriber;

impl tracing::Subscriber for TraceSubscriber {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.target() == "libdd_ffe::rules_based::eval::eval_assignment"
    }

    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let level = *event.metadata().level();
        if level != Level::TRACE {
            DIAGNOSTICS.lock().unwrap().push((level, fields.message));
            return;
        }
        TRACES
            .lock()
            .unwrap()
            .push((fields.message, fields.flag_key.unwrap()));
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

fn assert_one_log(flag_key: &str, succeeded: bool) {
    let messages = std::mem::take(&mut *TRACES.lock().unwrap());
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert_eq!(messages[0].1, flag_key);
    let prefix = if succeeded {
        "evaluated a flag"
    } else {
        "returning default assignment because of:"
    };
    assert!(messages[0].0.starts_with(prefix), "{messages:?}");
}

fn flag(conditions: Vec<Value>) -> Value {
    json!({
        "key": "ignored", "enabled": true, "variationType": "BOOLEAN",
        "variations": {"on": {"key": "on", "value": true}},
        "allocations": [{
            "key": "allocation", "doLog": true,
            "rules": [{"conditions": conditions}],
            "splits": [{"variationKey": "on", "shards": []}]
        }]
    })
}

#[cfg_attr(miri, ignore = "no unsafe in path; evaluation and log tracing logic")]
#[test]
fn trace_and_assignment_apis_log_each_root_once_including_early_errors() {
    tracing::subscriber::set_global_default(TraceSubscriber).unwrap();
    let dependency =
        |key: &str| json!({"flagEvaluation": {"key": key}, "operator": "ONE_OF", "value": ["on"]});
    let config = Configuration::from_server_response(
        UniversalFlagConfig::from_json(
            serde_json::to_vec(&json!({
                "createdAt": "2026-10-28T00:00:00Z",
                "environment": {"name": "test"},
                "flags": {
                    "independent": flag(vec![]),
                    "dependent": flag(vec![dependency("independent")]),
                    "failed-dependency": flag(vec![dependency("missing")])
                }
            }))
            .unwrap(),
        )
        .unwrap(),
    );
    let context = EvaluationContext::new(Some("subject".into()), Default::default());
    for (key, succeeded) in [
        ("independent", true),
        ("dependent", true),
        ("missing", false),
        ("failed-dependency", false),
    ] {
        let trace = config.eval_flag_with_trace(
            key,
            &context,
            ExpectedFlagType::Boolean,
            Utc::now(),
            EvaluationOptions::default(),
        );
        assert_eq!(trace.result.is_ok(), succeeded);
        assert_one_log(key, succeeded);

        let assignment = config.eval_flag_with_options(
            key,
            &context,
            ExpectedFlagType::Boolean,
            Utc::now(),
            EvaluationOptions::default(),
        );
        assert_eq!(assignment.is_ok(), succeeded);
        assert_one_log(key, succeeded);
    }

    let invalid_context = EvaluationContext::new(
        Some("subject".into()),
        std::sync::Arc::new(
            [(
                "dd_experimentation_opt_out_at".into(),
                Attribute::from(true),
            )]
            .into_iter()
            .collect(),
        ),
    );
    let trace = config.eval_flag_with_trace(
        "independent",
        &invalid_context,
        ExpectedFlagType::Boolean,
        Utc::now(),
        EvaluationOptions {
            experimentation_opt_out_mode: ExperimentationOptOutMode::Immediate,
        },
    );
    assert!(trace.result.is_err());
    assert_one_log("independent", false);
    assert!(DIAGNOSTICS.lock().unwrap().is_empty());

    for limit in [json!(256), json!("10"), json!(null)] {
        let mut flags = serde_json::Map::new();
        flags.insert("leaf".into(), flag(vec![]));
        for n in (0..10).rev() {
            let key = format!("f{n}");
            let parent = if n == 9 {
                "leaf".into()
            } else {
                format!("f{}", n + 1)
            };
            flags.insert(key, flag(vec![dependency(&parent)]));
        }
        let config = Configuration::from_server_response(
            UniversalFlagConfig::from_json(
                serde_json::to_vec(&json!({
                    "createdAt": "2026-10-28T00:00:00Z",
                    "environment": {"name": "test"},
                    "evaluatorParams": {"maxDependencyDepth": limit},
                    "flags": flags,
                }))
                .unwrap(),
            )
            .unwrap(),
        );
        for _ in 0..2 {
            assert!(
                config
                    .eval_flag("f0", &context, ExpectedFlagType::Boolean, Utc::now())
                    .is_ok()
            );
            assert_one_log("f0", true);
            assert_eq!(
                std::mem::take(&mut *DIAGNOSTICS.lock().unwrap()),
                [(
                    Level::DEBUG,
                    "Invalid evaluatorParams.maxDependencyDepth; using default of 10".into()
                )]
            );
        }
    }
}
