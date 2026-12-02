// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use std::path::PathBuf;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::{
    AliasOrder, ConfigSchema, Entry, Error, InputValue, Layer, Origin, ParsePolicy, Resolution,
    ResolveInputs, ResolvedConfig, SourceEvent, TransformRegistry, TransformRequest,
    TransformResult, Value,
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

impl ResolvedConfig {
    /// Produce telemetry in source order. Sensitive entries are excluded before recording
    /// source events.
    #[must_use]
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
                value: telemetry_value(event),
            })
    }
}

fn telemetry_value(event: &SourceEvent) -> Option<Value> {
    match (event.origin, event.input.as_ref(), event.value.as_ref()) {
        (Origin::Default, _, value) => value.and_then(telemetry_scalar),
        (Origin::Code, Some(InputValue::Typed(value)), _) => telemetry_scalar(value),
        (Origin::Code, Some(InputValue::Raw(raw)), _) => Some(Value::String(raw.clone())),
        (_, Some(InputValue::Raw(raw)), Some(Value::Array(_) | Value::Map(_) | Value::Json(_))) => {
            Some(Value::String(raw.clone()))
        }
        (_, _, Some(Value::Host(_))) => None,
        _ => event
            .parsed
            .as_ref()
            .or(event.value.as_ref())
            .and_then(telemetry_scalar),
    }
}

fn telemetry_scalar(value: &Value) -> Option<Value> {
    match value {
        Value::Boolean(_) | Value::Number(_) | Value::String(_) => Some(value.clone()),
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
        let (inputs, stable_config) = collect_inputs(inputs)?;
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
    let (inputs, stable_config) = collect_inputs(request.inputs)?;
    let schema = request.manifest.compile(
        request.policy,
        transforms,
        inputs.skip_defaults.then_some(inputs.layers.as_slice()),
    )?;
    let resolution = schema.resolve(inputs)?;
    Ok((resolution, stable_config))
}

pub fn startup_layers(
    request: StartupRequest,
    transforms: &TransformRegistry,
) -> Result<(ConfigSchema, [Layer; 4], StableSettings, bool), Error> {
    let report_sources = request.inputs.report_sources;
    let (layers, stable_config) = collect_layers(request.inputs)?;
    let schema = request.manifest.compile(request.policy, transforms, None)?;
    Ok((schema, layers, stable_config, report_sources))
}

fn collect_inputs(inputs: StartupInputs) -> Result<(ResolveInputs, StableSettings), Error> {
    let skip_defaults = inputs.skip_defaults;
    let report_sources = inputs.report_sources;
    let (layers, stable_config) = collect_layers(inputs)?;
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

fn collect_layers(inputs: StartupInputs) -> Result<([Layer; 4], StableSettings), Error> {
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
    for setting in &stable_config.entries {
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
