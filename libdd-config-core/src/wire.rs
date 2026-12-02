// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use alloc::collections::VecDeque;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize, Serializer, ser::SerializeSeq};

#[cfg(feature = "stable-config")]
use crate::stable::StableRequest;
use crate::startup::{environment_entries, prepare_startup, startup_layer, startup_layers};
use crate::{
    ConfigSchema, ConfigurationRecord, Diagnostic, Entry, Error, Layer, ManifestSource, Origin,
    ParsePolicy, PendingResolution, Resolution, ResolveInputs, ResolvedConfig, SourceEvent,
    StableSettings, StartupRequest, Transform, TransformRegistry, TransformRequest,
    TransformResult, ValueKind,
};

#[derive(Default)]
pub struct WireResolver {
    schema: Option<ConfigSchema>,
    pending: Option<PendingReply>,
    startup: Option<ObservedStartup>,
}

struct ObservedStartup {
    schema: ConfigSchema,
    stable_config: StableSettings,
    fleet: Option<Layer>,
    snapshot: Option<ResolvedConfig>,
    phase: Option<StartupPhase>,
    waiting: Option<StartupPhase>,
    entries: VecDeque<(Origin, Entry)>,
    diagnostics: usize,
    sources: usize,
    resolved_only: bool,
    report_sources: bool,
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum StartupPhase {
    Environment,
    Options,
    Diagnostics,
}

struct PendingReply {
    resolution: PendingResolution,
    resolved_only: bool,
    stable_config: Option<StableSettings>,
}

#[derive(Deserialize)]
struct Request {
    version: u32,
    #[serde(default)]
    resolved_only: bool,
    #[serde(flatten)]
    operation: Operation,
}

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
enum Operation {
    Initialize(ManifestRequest),
    ResolveOnce(ManifestRequest),
    ResolveStartup(StartupManifestRequest),
    ContinueStartup(StartupContinuation),
    Resolve {
        inputs: ResolveInputs,
    },
    Resume {
        outcomes: Vec<TransformResult>,
    },
    Cancel,
    #[cfg(feature = "stable-config")]
    ReadStableConfig(StableRequest),
}

#[derive(Deserialize)]
struct ManifestRequest {
    manifest: ManifestSource,
    #[serde(default)]
    policy: ParsePolicy,
    #[serde(default)]
    host_transforms: Vec<HostTransform>,
    #[serde(default)]
    inputs: ResolveInputs,
}

#[derive(Deserialize)]
struct StartupManifestRequest {
    #[serde(flatten)]
    startup: StartupRequest,
    #[serde(default)]
    host_transforms: Vec<HostTransform>,
    #[serde(default)]
    observe: bool,
}

#[derive(Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
enum StartupContinuation {
    Diagnostics,
    Environment {
        environment: IndexMap<String, String>,
    },
    Options {
        options: Vec<Entry>,
        #[serde(default)]
        more: bool,
    },
}

#[derive(Deserialize)]
struct HostTransform {
    name: String,
    input: ValueKind,
    output: ValueKind,
    slot: u32,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Reply<'a> {
    Complete {
        settings: Settings<'a>,
        diagnostics: &'a [Diagnostic],
        sources: &'a [SourceEvent],
        #[serde(skip_serializing_if = "Option::is_none")]
        stable_config: Option<&'a StableSettings>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        telemetry: Vec<ConfigurationRecord<'a>>,
    },
    Pending {
        requests: &'a [TransformRequest],
    },
    ObserveStartup {
        phase: StartupPhase,
        diagnostics: &'a [Diagnostic],
        sources: &'a [SourceEvent],
        #[serde(skip_serializing_if = "Vec::is_empty")]
        sensitive_settings: Vec<crate::Setting<'a>>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        telemetry: Vec<ConfigurationRecord<'a>>,
    },
    Cancelled,
    #[cfg(feature = "stable-config")]
    StableConfig {
        #[serde(flatten)]
        settings: StableSettings,
    },
    Error {
        message: String,
    },
}

struct Settings<'a> {
    snapshot: &'a ResolvedConfig,
    resolved_only: bool,
}

impl Serialize for Settings<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let settings = self.snapshot.settings();
        let count = (!self.resolved_only).then(|| settings.len());
        let mut sequence = serializer.serialize_seq(count)?;
        for setting in settings {
            if !self.resolved_only || setting.resolved.is_some() {
                sequence.serialize_element(&setting)?;
            }
        }
        sequence.end()
    }
}

#[derive(Debug, thiserror::Error)]
enum WireError {
    #[error("invalid configuration request")]
    InvalidRequest(#[from] serde_json::Error),
    #[error("unsupported configuration protocol version {0}")]
    Version(u32),
    #[error("start by initializing a configuration manifest")]
    MissingSchema,
    #[error("there is no pending configuration")]
    MissingPending,
    #[error("resume or cancel the pending configuration first")]
    Busy,
    #[error("startup is waiting for a different input")]
    StartupPhase,
    #[error(transparent)]
    Configuration(#[from] Error),
}

impl WireResolver {
    /// Send a version 1 request and receive one JSON reply.
    ///
    /// # Errors
    /// Returns an error if the reply cannot be serialized.
    pub fn request(&mut self, request: &[u8]) -> Result<Vec<u8>, serde_json::Error> {
        self.request_text(request).map(String::into_bytes)
    }

    /// Send a version 1 request and receive the reply as UTF-8 JSON text.
    ///
    /// # Errors
    /// Returns an error if the reply cannot be serialized.
    pub fn request_text(&mut self, request: &[u8]) -> Result<String, serde_json::Error> {
        match self.handle(request) {
            Ok(response) => Ok(response),
            Err(error) => serde_json::to_string(&Reply::Error {
                message: error.to_string(),
            }),
        }
    }

    fn handle(&mut self, request: &[u8]) -> Result<String, WireError> {
        let request: Request = serde_json::from_slice(request)?;
        if request.version != 1 {
            return Err(WireError::Version(request.version));
        }
        if (self.pending.is_some() || self.startup.is_some())
            && !matches!(
                request.operation,
                Operation::Resume { .. } | Operation::ContinueStartup(_) | Operation::Cancel
            )
        {
            return Err(WireError::Busy);
        }

        match request.operation {
            Operation::Initialize(manifest) => {
                self.resolve_manifest(manifest, true, request.resolved_only)
            }
            Operation::ResolveOnce(manifest) => {
                self.resolve_manifest(manifest, false, request.resolved_only)
            }
            Operation::ResolveStartup(startup) => {
                let transforms = registry(startup.host_transforms)?;
                if startup.observe {
                    self.begin_observed(startup.startup, &transforms, request.resolved_only)
                } else {
                    let (resolution, stable) = prepare_startup(startup.startup, &transforms)?;
                    Ok(self.reply(resolution, request.resolved_only, Some(stable))?)
                }
            }
            Operation::ContinueStartup(continuation) => self.continue_startup(continuation),
            Operation::Resolve { inputs } => {
                let schema = self.schema.as_ref().ok_or(WireError::MissingSchema)?;
                self.reply(schema.resolve(inputs)?, request.resolved_only, None)
                    .map_err(WireError::from)
            }
            Operation::Resume { outcomes } => {
                let pending = self.pending.take().ok_or(WireError::MissingPending)?;
                let snapshot = match pending.resolution.resume(outcomes) {
                    Ok(snapshot) => snapshot,
                    Err(error) => {
                        self.startup = None;
                        return Err(error.into());
                    }
                };
                if self.startup.is_some() {
                    return self.observed_reply(Resolution::Complete(snapshot));
                }
                Ok(snapshot_reply(
                    &snapshot,
                    pending.resolved_only,
                    pending.stable_config.as_ref(),
                )?)
            }
            Operation::Cancel => {
                self.pending = None;
                self.startup = None;
                Ok(serde_json::to_string(&Reply::Cancelled)?)
            }
            #[cfg(feature = "stable-config")]
            Operation::ReadStableConfig(request) => {
                Ok(serde_json::to_string(&Reply::StableConfig {
                    settings: request.read(),
                })?)
            }
        }
    }

    fn begin_observed(
        &mut self,
        request: StartupRequest,
        transforms: &TransformRegistry,
        resolved_only: bool,
    ) -> Result<String, WireError> {
        let skip_defaults = request.inputs.skip_defaults;
        let (schema, [local, _, fleet, _], stable_config, report_sources) =
            startup_layers(request, transforms)?;
        let resolution = schema.resolve(ResolveInputs {
            layers: Vec::new(),
            report_sources,
            skip_defaults,
        })?;
        let mut startup = ObservedStartup {
            schema,
            stable_config,
            fleet: Some(fleet),
            snapshot: None,
            phase: Some(StartupPhase::Environment),
            waiting: None,
            entries: VecDeque::new(),
            diagnostics: 0,
            sources: 0,
            resolved_only,
            report_sources,
        };
        startup.add_layer(local);
        self.startup = Some(startup);
        self.observed_reply(resolution)
    }

    fn continue_startup(&mut self, input: StartupContinuation) -> Result<String, WireError> {
        let startup = self.startup.as_mut().ok_or(WireError::StartupPhase)?;
        let phase = match &input {
            StartupContinuation::Environment { .. } => StartupPhase::Environment,
            StartupContinuation::Options { .. } => StartupPhase::Options,
            StartupContinuation::Diagnostics => StartupPhase::Diagnostics,
        };
        if startup.waiting != Some(phase) || self.pending.is_some() {
            return Err(WireError::StartupPhase);
        }
        let previous = startup.snapshot.take().ok_or(WireError::StartupPhase)?;
        startup.waiting = None;
        match input {
            StartupContinuation::Environment { environment } => {
                startup.phase = Some(StartupPhase::Options);
                startup.add_layer(startup_layer(
                    Origin::EnvVar,
                    environment_entries(environment),
                ));
                let fleet = startup.fleet.take().ok_or(WireError::StartupPhase)?;
                startup.add_layer(fleet);
            }
            StartupContinuation::Options { options, more } => {
                startup.phase = more.then_some(StartupPhase::Options);
                startup.add_layer(startup_layer(Origin::Code, options));
            }
            StartupContinuation::Diagnostics => {}
        }
        self.observed_reply(Resolution::Complete(previous))
    }

    fn observed_reply(&mut self, mut resolution: Resolution) -> Result<String, WireError> {
        loop {
            let startup = self.startup.as_mut().ok_or(WireError::StartupPhase)?;
            let Resolution::Complete(snapshot) = resolution else {
                let resolved_only = startup.resolved_only;
                return Ok(self.reply(resolution, resolved_only, None)?);
            };
            let phase = if startup.entries.is_empty() {
                startup.phase
            } else if snapshot.diagnostics().len() > startup.diagnostics {
                Some(StartupPhase::Diagnostics)
            } else {
                let (origin, entry) = startup.entries.pop_front().ok_or(WireError::StartupPhase)?;
                resolution = startup.schema.resolve_with(
                    ResolveInputs {
                        layers: vec![startup_layer(origin, vec![entry])],
                        report_sources: startup.report_sources,
                        skip_defaults: true,
                    },
                    Some(snapshot),
                )?;
                continue;
            };
            if let Some(phase) = phase {
                let output = serde_json::to_string(&Reply::ObserveStartup {
                    phase,
                    diagnostics: &snapshot.diagnostics()[startup.diagnostics..],
                    sources: &snapshot.source_events()[startup.sources..],
                    sensitive_settings: snapshot.sensitive_settings().collect(),
                    telemetry: snapshot
                        .configuration_telemetry()
                        .skip(startup.sources)
                        .collect(),
                })?;
                startup.waiting = Some(phase);
                startup.diagnostics = snapshot.diagnostics().len();
                startup.sources = snapshot.source_events().len();
                startup.snapshot = Some(snapshot);
                return Ok(output);
            }

            let startup = self.startup.take().ok_or(WireError::StartupPhase)?;
            return Ok(snapshot_reply(
                &snapshot,
                startup.resolved_only,
                Some(&startup.stable_config),
            )?);
        }
    }

    fn resolve_manifest(
        &mut self,
        request: ManifestRequest,
        retain_schema: bool,
        resolved_only: bool,
    ) -> Result<String, WireError> {
        let ManifestRequest {
            manifest,
            policy,
            host_transforms,
            inputs,
        } = request;
        let transforms = registry(host_transforms)?;
        let active_layers =
            (!retain_schema && inputs.skip_defaults).then_some(inputs.layers.as_slice());
        let schema = manifest.compile(policy, &transforms, active_layers)?;
        let response = self.reply(schema.resolve(inputs)?, resolved_only, None)?;
        if retain_schema {
            self.schema = Some(schema);
        }
        Ok(response)
    }

    fn reply(
        &mut self,
        resolution: Resolution,
        resolved_only: bool,
        stable_config: Option<StableSettings>,
    ) -> Result<String, serde_json::Error> {
        match resolution {
            Resolution::Complete(snapshot) => {
                snapshot_reply(&snapshot, resolved_only, stable_config.as_ref())
            }
            Resolution::Pending(pending) => {
                let response = serde_json::to_string(&Reply::Pending {
                    requests: pending.requests(),
                })?;
                self.pending = Some(PendingReply {
                    resolution: pending,
                    resolved_only,
                    stable_config,
                });
                Ok(response)
            }
        }
    }
}

impl ObservedStartup {
    fn add_layer(&mut self, layer: Layer) {
        let origin = layer.origin;
        if origin == Origin::Code {
            self.entries
                .extend(layer.entries.into_iter().map(|entry| (origin, entry)));
        } else {
            self.entries.extend(
                self.schema
                    .select_environment_entries(layer)
                    .into_values()
                    .map(|(_, entry)| (origin, entry)),
            );
        }
    }
}

fn registry(bindings: Vec<HostTransform>) -> Result<TransformRegistry, Error> {
    let mut transforms = TransformRegistry::with_builtins();
    for binding in bindings {
        transforms.register(
            binding.name,
            Transform::host(binding.input, binding.output, binding.slot),
        )?;
    }
    Ok(transforms)
}

fn snapshot_reply(
    snapshot: &ResolvedConfig,
    resolved_only: bool,
    stable_config: Option<&StableSettings>,
) -> Result<String, serde_json::Error> {
    serde_json::to_string(&Reply::Complete {
        settings: Settings {
            snapshot,
            resolved_only,
        },
        diagnostics: snapshot.diagnostics(),
        sources: snapshot.source_events(),
        stable_config,
        telemetry: if stable_config.is_some() {
            snapshot.configuration_telemetry().collect()
        } else {
            Vec::new()
        },
    })
}
