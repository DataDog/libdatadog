// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use alloc::borrow::Cow;
use std::path::PathBuf;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize, Serializer};

use crate::{
    AliasOrder, ConfigSchema, DiagnosticKind, Entry, Error, InputValue, Layer, Number, Origin,
    ParsePolicy, Resolution, ResolveInputs, ResolvedConfig, SourceEvent, TransformRegistry,
    TransformRequest, TransformResult, Value, ValueKind,
};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "value")]
pub enum ManifestSource {
    Path(PathBuf),
    Json(String),
}

impl ManifestSource {
    pub(crate) fn compile(
        self,
        policy: ParsePolicy,
        transforms: &TransformRegistry,
        layers: Option<&[Layer]>,
    ) -> Result<ConfigSchema, Error> {
        match self {
            Self::Path(path) => ConfigSchema::compile_path(&path, policy, transforms, layers),
            Self::Json(json) => {
                ConfigSchema::compile_bytes(json.as_bytes(), policy, transforms, layers)
            }
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ProcessFacts {
    pub platform: String,
    pub language: String,
    pub argv: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StableConfigPaths {
    /// Omit either path to use the platform default for that source.
    pub local: Option<String>,
    pub fleet: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct StartupRequest {
    pub manifest: ManifestSource,
    #[serde(default)]
    pub policy: ParsePolicy,
    #[serde(flatten)]
    pub inputs: StartupInputs,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct StartupInputs {
    pub process: ProcessFacts,
    pub environment: IndexMap<String, String>,
    /// Names use the manifest's programmatic option names.
    pub options: Vec<Entry>,
    /// Set to `None` to skip Stable Config.
    pub stable_config: Option<StableConfigInput>,
    pub report_sources: bool,
    /// Reuse defaults compiled from the same manifest by the caller.
    pub skip_defaults: bool,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum StableConfigInput {
    /// Sources already read by the core for lookups that precede tracer initialization.
    Resolved(StableSettings),
    Paths(StableConfigPaths),
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct StableSettings {
    pub entries: Vec<StableSetting>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct StableSetting {
    pub name: String,
    pub value: String,
    #[serde(rename = "source")]
    pub origin: Origin,
    pub config_id: Option<String>,
}

#[derive(Debug)]
pub struct StartupResult {
    pub config: ResolvedConfig,
    pub stable_config: StableSettings,
}

#[derive(Debug, Serialize)]
pub struct ConfigurationRecord<'a> {
    pub name: &'a str,
    pub origin: Origin,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_id: Option<&'a str>,
    pub seq_id: usize,
    /// Opaque values and values requiring runtime-specific formatting are left to the host.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum ReportValue<'a> {
    Raw(&'a str),
    Typed(&'a Value),
}

impl<'a> From<&'a InputValue> for ReportValue<'a> {
    fn from(value: &'a InputValue) -> Self {
        match value {
            InputValue::Raw(value) => Self::Raw(value),
            InputValue::Typed(value) => Self::Typed(value),
        }
    }
}

#[derive(Serialize)]
pub struct Warning<'a> {
    name: &'a str,
    origin: Origin,
    message: Cow<'a, str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<ReportValue<'a>>,
    #[serde(skip_serializing_if = "core::ops::Not::not")]
    original_option: bool,
}

#[derive(Serialize)]
pub struct TelemetryReport<'a> {
    name: &'a str,
    origin: Origin,
    #[serde(skip_serializing_if = "Option::is_none")]
    config_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    input_name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<TelemetryValue<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    host: Option<&'a SourceEvent>,
}

struct TelemetryValue<'a>(ReportValue<'a>);

impl Serialize for TelemetryValue<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.0 {
            ReportValue::Typed(Value::Boolean(value)) => value.serialize(serializer),
            ReportValue::Typed(Value::String(value)) => value.serialize(serializer),
            ReportValue::Typed(Value::Number(value @ (Number::Integer(_) | Number::Float(_)))) => {
                value.serialize(serializer)
            }
            value => value.serialize(serializer),
        }
    }
}

impl ResolvedConfig {
    /// Produce telemetry in source order. Sensitive entries are excluded before recording
    /// source events.
    #[must_use = "consume the iterator to get configuration telemetry records"]
    pub fn configuration_telemetry(
        &self,
    ) -> impl ExactSizeIterator<Item = ConfigurationRecord<'_>> {
        self.source_events()
            .iter()
            .enumerate()
            .map(|(seq_id, event)| ConfigurationRecord {
                name: event.name.as_str(),
                origin: event.origin,
                config_id: event.config_id.as_deref(),
                seq_id,
                value: telemetry_value(event).map(|value| match value {
                    ReportValue::Raw(raw) => Value::String(raw.to_owned()),
                    ReportValue::Typed(typed) => typed.clone(),
                }),
            })
    }

    pub(crate) fn warnings(
        &self,
        offset: usize,
        lookup: bool,
    ) -> impl Iterator<Item = Warning<'_>> {
        self.diagnostics()[offset..]
            .iter()
            .filter_map(move |diagnostic| {
                let rule = self.rule(&diagnostic.name)?;
                let (message, raw) = match &diagnostic.problem {
                    DiagnosticKind::InvalidValue => {
                        let kind = if rule.kind == ValueKind::Integer {
                            "INT".to_owned()
                        } else {
                            format!("{:?}", rule.kind).to_ascii_uppercase()
                        };
                        (Cow::Owned(format!("Invalid {kind} input")), true)
                    }
                    DiagnosticKind::DisallowedValue => (Cow::Borrowed("Invalid value"), lookup),
                    DiagnosticKind::TransformWarning(message) if !lookup => {
                        (Cow::Borrowed(message.as_str()), false)
                    }
                    _ => return None,
                };
                let event = diagnostic
                    .source_index
                    .map(|slot| &self.source_events()[slot]);
                let value = if rule.sensitive {
                    Some(ReportValue::Raw("<redacted>"))
                } else if raw {
                    event
                        .and_then(|event| event.input.as_ref())
                        .map(ReportValue::from)
                } else {
                    event
                        .and_then(|event| event.parsed.as_ref())
                        .map(ReportValue::Typed)
                };
                Some(Warning {
                    name: diagnostic.input_name.as_deref().unwrap_or(&diagnostic.name),
                    origin: diagnostic.origin,
                    message,
                    value,
                    original_option: raw && diagnostic.origin == Origin::Code && !rule.sensitive,
                })
            })
    }

    pub(crate) fn telemetry_reports(
        &self,
        offset: usize,
    ) -> impl Iterator<Item = TelemetryReport<'_>> {
        self.source_events()[offset..].iter().filter_map(|event| {
            let value = telemetry_value(event);
            let code = event.origin == Origin::Code;
            let host = if !code && value.is_none() {
                if event.value.is_none() && event.parsed.is_none() {
                    return None;
                }
                Some(event)
            } else {
                None
            };
            Some(TelemetryReport {
                name: &event.name,
                origin: event.origin,
                config_id: event.config_id.as_deref(),
                input_name: if code {
                    event.input_name.as_deref()
                } else {
                    None
                },
                value: value.map(TelemetryValue),
                host,
            })
        })
    }
}

fn telemetry_value(event: &SourceEvent) -> Option<ReportValue<'_>> {
    match (event.origin, event.input.as_ref(), event.value.as_ref()) {
        (Origin::Default, _, value) => value.and_then(telemetry_scalar),
        (Origin::Code, Some(InputValue::Typed(value)), _) => telemetry_scalar(value),
        (Origin::Code, Some(InputValue::Raw(raw)), _) => Some(ReportValue::Raw(raw)),
        (_, Some(InputValue::Raw(raw)), Some(Value::Array(_) | Value::Map(_) | Value::Json(_))) => {
            Some(ReportValue::Raw(raw))
        }
        (_, _, Some(Value::Host(_))) => None,
        _ => event
            .parsed
            .as_ref()
            .or(event.value.as_ref())
            .and_then(telemetry_scalar),
    }
}

const fn telemetry_scalar(value: &Value) -> Option<ReportValue<'_>> {
    match value {
        Value::Boolean(_) | Value::Number(_) | Value::String(_) => Some(ReportValue::Typed(value)),
        _ => None,
    }
}

/// Read the manifest and the enabled startup sources and resolve the initial settings.
///
/// The host receives requested transforms in order and returns one result per request.
///
/// # Errors
///
/// Returns an error for an invalid manifest or an incompatible transform result.
pub fn resolve_startup(
    request: StartupRequest,
    transforms: &TransformRegistry,
    apply_transforms: impl FnOnce(&[TransformRequest]) -> Vec<TransformResult>,
) -> Result<StartupResult, Error> {
    let (resolution, stable_config) = prepare_startup(request, transforms)?;
    finish_startup(resolution, stable_config, apply_transforms)
}

impl ConfigSchema {
    /// Resolve startup sources using an already compiled manifest.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid source or incompatible transform result.
    pub fn resolve_startup(
        &self,
        inputs: StartupInputs,
        apply_transforms: impl FnOnce(&[TransformRequest]) -> Vec<TransformResult>,
    ) -> Result<StartupResult, Error> {
        let (inputs, stable_config) = collect_inputs(inputs, None, |_| true)?;
        finish_startup(self.resolve(inputs)?, stable_config, apply_transforms)
    }
}

fn finish_startup(
    resolution: Resolution,
    stable_config: StableSettings,
    apply_transforms: impl FnOnce(&[TransformRequest]) -> Vec<TransformResult>,
) -> Result<StartupResult, Error> {
    let config = match resolution {
        Resolution::Complete(config) => config,
        Resolution::Pending(pending) => {
            let outcomes = apply_transforms(pending.requests());
            pending.resume(outcomes)?
        }
    };
    Ok(StartupResult {
        config,
        stable_config,
    })
}

pub fn prepare_startup(
    request: StartupRequest,
    transforms: &TransformRegistry,
) -> Result<(Resolution, StableSettings), Error> {
    let (inputs, stable_config) = collect_inputs(request.inputs, None, |_| true)?;
    let schema = request.manifest.compile(
        request.policy,
        transforms,
        inputs.skip_defaults.then_some(inputs.layers.as_slice()),
    )?;
    let resolution = schema.resolve(inputs)?;
    Ok((resolution, stable_config))
}

pub fn collect_inputs(
    inputs: StartupInputs,
    retained: Option<&StableSettings>,
    include: impl Fn(&str) -> bool,
) -> Result<(ResolveInputs, StableSettings), Error> {
    let skip_defaults = inputs.skip_defaults;
    let report_sources = inputs.report_sources;
    let (layers, stable_config) = collect_layers(inputs, retained, include)?;
    Ok((
        ResolveInputs {
            layers: layers
                .into_iter()
                .filter(|layer| !layer.entries.is_empty())
                .collect(),
            report_sources,
            skip_defaults,
        },
        stable_config,
    ))
}

pub fn collect_layers(
    inputs: StartupInputs,
    retained: Option<&StableSettings>,
    include: impl Fn(&str) -> bool,
) -> Result<([Layer; 4], StableSettings), Error> {
    let stable_config = match inputs.stable_config {
        Some(StableConfigInput::Resolved(settings)) => settings,
        #[cfg(feature = "stable-config")]
        Some(StableConfigInput::Paths(paths)) => {
            crate::stable::read_startup(&paths, inputs.process, &inputs.environment)
        }
        #[cfg(not(feature = "stable-config"))]
        Some(_) => return Err(Error::StableConfigUnavailable),
        None => StableSettings::default(),
    };

    let mut local = Vec::new();
    let mut fleet = Vec::new();
    for setting in &retained.unwrap_or(&stable_config).entries {
        if !include(&setting.name) {
            continue;
        }
        let entries = match setting.origin {
            Origin::LocalStableConfig => &mut local,
            Origin::FleetStableConfig => &mut fleet,
            _ => return Err(Error::InvalidStableOrigin),
        };
        entries.push(Entry {
            name: setting.name.clone(),
            value: InputValue::Raw(setting.value.clone()),
            config_id: setting.config_id.clone(),
        });
    }
    let layers = [
        (Origin::LocalStableConfig, local),
        (Origin::EnvVar, environment_entries(inputs.environment)),
        (Origin::FleetStableConfig, fleet),
        (Origin::Code, inputs.options),
    ]
    .map(|(origin, entries)| startup_layer(origin, entries));
    Ok((layers, stable_config))
}

pub const fn startup_layer(origin: Origin, entries: Vec<Entry>) -> Layer {
    Layer {
        origin,
        entries,
        skip_empty: false,
        alias_order: AliasOrder::AsProvided,
    }
}

pub fn environment_entries(environment: IndexMap<String, String>) -> Vec<Entry> {
    environment
        .into_iter()
        .map(|(name, value)| Entry {
            name,
            value: InputValue::Raw(value),
            config_id: None,
        })
        .collect()
}
