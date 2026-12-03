// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use alloc::{sync::Arc, vec::IntoIter};
use core::cell::{Cell, RefCell};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize, Serializer, de::DeserializeOwned, ser::SerializeSeq};

#[cfg(feature = "stable-config")]
use crate::stable::StableRequest;
use crate::startup::{TelemetryReport, Warning, collect_inputs, prepare_startup};
use crate::{
    ConfigSchema, ConfigurationRecord, Diagnostic, Entry, Error, ManifestSource, Origin,
    ParsePolicy, PendingResolution, Resolution, ResolveInputs, ResolvedConfig, SourceEvent,
    StableSettings, StartupInputs, StartupRequest, Transform, TransformRegistry, TransformRequest,
    TransformResult, ValueKind,
};

#[derive(Default)]
pub struct WireResolver {
    fixed_policy: Option<ParsePolicy>,
    schema: Option<ConfigSchema>,
    pending: Option<PendingReply>,
    stable_config: Option<Arc<StableSettings>>,
}

/// Runs a configuration request to completion with synchronous host callbacks.
/// Nested runs use the published schema and Stable Config in an independent resolver.
#[derive(Default)]
pub struct WireDriver {
    resolver: RefCell<WireResolver>,
    running: Cell<bool>,
}

struct RunGuard<'a> {
    running: &'a Cell<bool>,
    nested: bool,
}

impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        self.running.set(self.nested);
    }
}

struct PendingReply {
    resolution: PendingResolution,
    projection: Projection,
    stable_config: Option<StableSettings>,
    lookup: Option<Lookup>,
}

struct Lookup {
    schema: ConfigSchema,
    slot: usize,
    entries: IntoIter<(Origin, Entry)>,
    report_sources: bool,
}

#[derive(Deserialize)]
struct Request {
    version: u32,
    #[serde(flatten)]
    projection: Projection,
    #[serde(flatten)]
    operation: Operation,
}

#[derive(Clone, Copy, Deserialize)]
struct Projection {
    #[serde(default)]
    resolved_only: bool,
    #[serde(default)]
    settings_by_property: bool,
    #[serde(default)]
    report_to_host: bool,
    #[serde(skip)]
    startup: bool,
    #[serde(skip)]
    lookup: bool,
}

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
enum Operation {
    Compile(ManifestRequest),
    LoadTracerManifest {
        manifest: ManifestSource,
    },
    Initialize(ManifestRequest),
    ResolveOnce(ManifestRequest),
    ResolveStartup(StartupManifestRequest),
    Resolve {
        inputs: ResolveInputs,
        lookup: Option<String>,
    },
    Resume {
        outcomes: Vec<TransformResult>,
    },
    Cancel,
    #[cfg(feature = "stable-config")]
    ReadStableConfig {
        #[serde(flatten)]
        process: StableRequest,
        #[serde(default)]
        retain: bool,
    },
    ProjectEnvironment(EnvironmentRequest),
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
    lookup: Option<String>,
}

#[derive(Deserialize)]
struct StartupManifestRequest {
    manifest: Option<ManifestSource>,
    lookup: Option<String>,
    #[serde(default)]
    policy: ParsePolicy,
    #[serde(flatten)]
    inputs: StartupInputs,
    #[serde(default)]
    host_transforms: Vec<HostTransform>,
    #[serde(default)]
    retain_schema: bool,
    #[serde(default)]
    use_stable_config: bool,
    #[serde(default)]
    raw_lookup: bool,
}

#[derive(Deserialize)]
struct EnvironmentRequest {
    manifest: Option<ManifestSource>,
    #[serde(default)]
    policy: ParsePolicy,
    #[serde(default)]
    host_transforms: Vec<HostTransform>,
    names: IndexMap<String, bool>,
    internal_only: bool,
}

#[derive(Deserialize)]
struct HostTransform {
    name: String,
    input: ValueKind,
    output: ValueKind,
    slot: u32,
    #[serde(default)]
    fallback: bool,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Reply<'a> {
    Schema {
        catalog: &'a crate::schema::Catalog<'a>,
    },
    ManifestMissing,
    Complete {
        settings: Settings<'a>,
        #[serde(flatten)]
        report: Report<'a>,
        #[serde(skip_serializing_if = "Option::is_none")]
        stable_config: Option<&'a StableSettings>,
    },
    Pending {
        requests: &'a [TransformRequest],
    },
    Cancelled,
    #[cfg(feature = "stable-config")]
    StableConfig {
        #[serde(flatten)]
        settings: StableSettings,
    },
    #[cfg(feature = "stable-config")]
    StableConfigReady {
        names: indexmap::IndexSet<&'a str>,
        warnings: &'a [String],
    },
    RawLookup {
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        value: Option<String>,
    },
    Environment {
        entries: IndexMap<&'a str, usize>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        deprecations: Vec<crate::schema::DeprecationWarning>,
    },
    Error {
        message: String,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
enum Report<'a> {
    Detailed {
        diagnostics: &'a [Diagnostic],
        sources: &'a [SourceEvent],
        #[serde(skip_serializing_if = "Vec::is_empty")]
        telemetry: Vec<ConfigurationRecord<'a>>,
    },
    Host {
        #[serde(skip_serializing_if = "Vec::is_empty")]
        warnings: Vec<Warning<'a>>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        telemetry: Vec<TelemetryReport<'a>>,
    },
}

impl Projection {
    fn report(self, snapshot: &ResolvedConfig, include_telemetry: bool) -> Report<'_> {
        if self.report_to_host {
            return Report::Host {
                warnings: snapshot.warnings(self.lookup).collect(),
                telemetry: if include_telemetry {
                    snapshot.telemetry_reports().collect()
                } else {
                    Vec::new()
                },
            };
        }
        Report::Detailed {
            diagnostics: snapshot.diagnostics(),
            sources: snapshot.source_events(),
            telemetry: if include_telemetry {
                snapshot.configuration_telemetry().collect()
            } else {
                Vec::new()
            },
        }
    }
}

struct Settings<'a> {
    snapshot: &'a ResolvedConfig,
    projection: Projection,
}

impl Serialize for Settings<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.projection.settings_by_property {
            let winners = self.snapshot.properties_in_write_order();
            let mut sequence = serializer.serialize_seq(Some(winners.len()))?;
            for (_, setting) in winners {
                sequence.serialize_element(&setting)?;
            }
            return sequence.end();
        }
        let settings = self.snapshot.settings();
        let count = (!self.projection.resolved_only).then(|| settings.len());
        let mut sequence = serializer.serialize_seq(count)?;
        for setting in settings {
            if !self.projection.resolved_only || setting.resolved.is_some() {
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
    #[error(transparent)]
    Configuration(#[from] Error),
}

fn error_reply(error: &WireError) -> Result<String, serde_json::Error> {
    serde_json::to_string(&Reply::Error {
        message: error.to_string(),
    })
}

impl WireDriver {
    /// Use the core's portable parsing policy for every request.
    #[must_use]
    pub fn portable() -> Self {
        Self {
            resolver: RefCell::new(WireResolver::portable()),
            running: Cell::new(false),
        }
    }

    /// Send one version 1 request, leaving any continuation to the caller.
    ///
    /// # Errors
    /// Returns an error if the reply cannot be serialized.
    pub fn request_text(&self, request: &[u8]) -> Result<String, serde_json::Error> {
        if self.running.get() {
            return error_reply(&WireError::Busy);
        }
        let Ok(mut resolver) = self.resolver.try_borrow_mut() else {
            return error_reply(&WireError::Busy);
        };
        resolver.request_text(request)
    }

    /// Resolve a request, asking the host for transform results when needed.
    /// The callback receives a `pending` reply and returns a JSON array of transform results.
    /// Returning `None` aborts the request and produces a JSON null reply.
    ///
    /// # Errors
    /// Returns an error if the reply cannot be serialized.
    pub fn run_text(
        &self,
        request: &[u8],
        host: impl FnMut(&[u8]) -> Option<Vec<u8>>,
    ) -> Result<String, serde_json::Error> {
        let mut frame = {
            let Ok(resolver) = self.resolver.try_borrow() else {
                return error_reply(&WireError::Busy);
            };
            if resolver.pending.is_some() {
                return error_reply(&WireError::Busy);
            }
            resolver.fork()
        };
        let guard = RunGuard {
            running: &self.running,
            nested: self.running.replace(true),
        };
        match frame.drive(request, host) {
            Ok(Some(reply)) => {
                if !guard.nested {
                    self.resolver.replace(frame);
                }
                Ok(reply)
            }
            Ok(None) => Ok("null".to_owned()),
            Err(error) => error_reply(&error),
        }
    }
}

impl WireResolver {
    /// A resolver whose parsing policy is selected by the core for every request.
    #[must_use]
    pub fn portable() -> Self {
        Self {
            fixed_policy: Some(ParsePolicy::PORTABLE),
            ..Self::default()
        }
    }

    fn parse_policy(&self, requested: ParsePolicy) -> ParsePolicy {
        self.fixed_policy.unwrap_or(requested)
    }

    /// Send a version 1 request and receive one JSON reply.
    ///
    /// # Errors
    /// Returns an error if the reply cannot be serialized.
    pub fn request(&mut self, request: &[u8]) -> Result<Vec<u8>, serde_json::Error> {
        self.request_text(request).map(String::into_bytes)
    }

    /// Send a version 1 request and receive the reply as UTF-8 JSON text.
    ///
    /// `load_tracer_manifest` reads a manifest from `manifest` and retains the compiled schema.
    /// Bare `allowed` patterns use ECMAScript syntax. Built-in transforms run in the core,
    /// and the host handles other named transforms and opaque programmatic values.
    ///
    /// # Errors
    /// Returns an error if the reply cannot be serialized.
    pub fn request_text(&mut self, request: &[u8]) -> Result<String, serde_json::Error> {
        match self.handle(request) {
            Ok(response) => Ok(response),
            Err(error) => error_reply(&error),
        }
    }

    fn fork(&self) -> Self {
        Self {
            fixed_policy: self.fixed_policy,
            schema: self.schema.clone(),
            stable_config: self.stable_config.clone(),
            ..Self::default()
        }
    }

    fn drive(
        &mut self,
        input: &[u8],
        mut host: impl FnMut(&[u8]) -> Option<Vec<u8>>,
    ) -> Result<Option<String>, WireError> {
        let portable = self.fixed_policy.is_some();
        let mut reply = self.handle(input)?;
        while self.pending.is_some() {
            let Some(response) = host(reply.as_bytes()) else {
                return Ok(None);
            };
            reply = self.resume(parse_input(&response, portable)?)?;
        }
        Ok(Some(reply))
    }

    fn handle(&mut self, request: &[u8]) -> Result<String, WireError> {
        let request: Request = parse_input(request, self.fixed_policy.is_some())?;
        if request.version != 1 {
            return Err(WireError::Version(request.version));
        }
        self.dispatch(request)
    }

    fn dispatch(&mut self, request: Request) -> Result<String, WireError> {
        if self.pending.is_some()
            && !matches!(
                request.operation,
                Operation::Resume { .. } | Operation::Cancel
            )
        {
            return Err(WireError::Busy);
        }

        match request.operation {
            Operation::Compile(manifest) => {
                let transforms = registry(manifest.host_transforms)?;
                let schema = manifest.manifest.compile(
                    self.parse_policy(manifest.policy),
                    &transforms,
                    None,
                )?;
                self.retain_schema(schema)
            }
            Operation::LoadTracerManifest { manifest } => self.load_tracer_manifest(manifest),
            Operation::Initialize(manifest) => {
                self.resolve_manifest(manifest, true, request.projection)
            }
            Operation::ResolveOnce(manifest) => {
                self.resolve_manifest(manifest, false, request.projection)
            }
            Operation::ResolveStartup(mut startup) => {
                if self.fixed_policy.is_some() {
                    coerce_option_strings(&mut startup.inputs.options);
                }
                self.resolve_startup(startup, request.projection)
            }
            Operation::Resolve { mut inputs, lookup } => {
                if self.fixed_policy.is_some() {
                    for layer in &mut inputs.layers {
                        if layer.origin == Origin::Code {
                            coerce_option_strings(&mut layer.entries);
                        }
                    }
                }
                let schema = self.schema.clone().ok_or(WireError::MissingSchema)?;
                self.resolve_inputs(schema, inputs, lookup.as_deref(), request.projection)
            }
            Operation::Resume { outcomes } => self.resume(outcomes),
            Operation::Cancel => {
                self.pending = None;
                Ok(serde_json::to_string(&Reply::Cancelled)?)
            }
            #[cfg(feature = "stable-config")]
            Operation::ReadStableConfig { process, retain } => {
                Ok(self.read_stable_config(process, retain)?)
            }
            Operation::ProjectEnvironment(request) => self.project_environment(request),
        }
    }

    fn resume(&mut self, outcomes: Vec<TransformResult>) -> Result<String, WireError> {
        let pending = self.pending.take().ok_or(WireError::MissingPending)?;
        let snapshot = pending.resolution.resume(outcomes)?;
        if let Some(lookup) = pending.lookup {
            return self.continue_lookup(lookup, Some(snapshot), pending.projection);
        }
        Ok(snapshot_reply(
            &snapshot,
            pending.projection,
            pending.stable_config.as_ref(),
        )?)
    }

    fn load_tracer_manifest(&mut self, manifest: ManifestSource) -> Result<String, WireError> {
        let bytes = match manifest {
            ManifestSource::Json(json) => json.into_bytes(),
            ManifestSource::Path(path) => match crate::filesystem::read(&path) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(serde_json::to_string(&Reply::ManifestMissing)?);
                }
                Err(source) => return Err(Error::Read { path, source }.into()),
            },
        };
        let schema = ConfigSchema::compile_tracer_manifest(
            &bytes,
            self.parse_policy(ParsePolicy::PORTABLE),
        )?;
        self.retain_schema(schema)
    }

    fn retain_schema(&mut self, schema: ConfigSchema) -> Result<String, WireError> {
        let response = serde_json::to_string(&Reply::Schema {
            catalog: &schema.catalog(),
        })?;
        self.schema = Some(schema);
        Ok(response)
    }

    #[cfg(feature = "stable-config")]
    fn read_stable_config(
        &mut self,
        request: StableRequest,
        retain: bool,
    ) -> Result<String, serde_json::Error> {
        let settings = request.read();
        if !retain {
            return serde_json::to_string(&Reply::StableConfig { settings });
        }
        let reply = serde_json::to_string(&Reply::StableConfigReady {
            names: settings
                .entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect(),
            warnings: &settings.warnings,
        })?;
        self.stable_config = Some(Arc::new(settings));
        Ok(reply)
    }

    fn project_environment(&mut self, request: EnvironmentRequest) -> Result<String, WireError> {
        let schema = if let Some(manifest) = request.manifest {
            manifest.compile(
                self.parse_policy(request.policy),
                &registry(request.host_transforms)?,
                None,
            )?
        } else {
            self.schema.clone().ok_or(WireError::MissingSchema)?
        };
        let reply = serde_json::to_string(&Reply::Environment {
            entries: schema.project_environment(&request.names, request.internal_only),
            deprecations: schema.environment_deprecations(request.names.keys()),
        })?;
        self.schema = Some(schema);
        Ok(reply)
    }

    fn resolve_startup(
        &mut self,
        startup: StartupManifestRequest,
        projection: Projection,
    ) -> Result<String, WireError> {
        let projection = Projection {
            startup: startup.lookup.is_none(),
            ..projection
        };
        let schema = if let Some(manifest) = startup.manifest {
            let transforms = registry(startup.host_transforms)?;
            let policy = self.parse_policy(startup.policy);
            if !startup.retain_schema
                && startup.lookup.is_none()
                && !startup.use_stable_config
                && !projection.report_to_host
            {
                let request = StartupRequest {
                    manifest,
                    policy,
                    inputs: startup.inputs,
                };
                let (resolution, stable) = prepare_startup(request, &transforms)?;
                return Ok(self.reply(resolution, projection, Some(stable), None)?);
            }
            manifest.compile(policy, &transforms, None)?
        } else {
            self.schema.clone().ok_or(WireError::MissingSchema)?
        };
        let retained = startup
            .use_stable_config
            .then_some(self.stable_config.as_deref())
            .flatten();
        let response = if let Some(name) = startup.lookup {
            let (inputs, _) = collect_inputs(startup.inputs, retained, |candidate| {
                schema.lookup_rank(&name, candidate).is_some()
            })?;
            if startup.raw_lookup {
                let (_, entries) = schema.lookup_entries(&name, inputs.layers);
                let name_and_value = entries.into_iter().next().and_then(|(_, entry)| {
                    if let crate::InputValue::Raw(value) = entry.value {
                        Some((entry.name, value))
                    } else {
                        None
                    }
                });
                let (name, value) = name_and_value.unzip();
                serde_json::to_string(&Reply::RawLookup { name, value })?
            } else {
                self.resolve_inputs(schema.clone(), inputs, Some(&name), projection)?
            }
        } else {
            let deprecations = if projection.report_to_host {
                schema.environment_deprecations(startup.inputs.environment.keys())
            } else {
                Vec::new()
            };
            let (inputs, stable) = collect_inputs(startup.inputs, retained, |_| true)?;
            let retained = startup.use_stable_config;
            let response = self.reply(
                schema.resolve(inputs)?,
                projection,
                (!retained).then_some(stable),
                None,
            )?;
            report_deprecations(response, &deprecations)?
        };
        if startup.retain_schema {
            self.schema = Some(schema);
        }
        Ok(response)
    }

    fn resolve_manifest(
        &mut self,
        request: ManifestRequest,
        retain_schema: bool,
        projection: Projection,
    ) -> Result<String, WireError> {
        let ManifestRequest {
            manifest,
            policy,
            host_transforms,
            inputs,
            lookup,
        } = request;
        let transforms = registry(host_transforms)?;
        let active_layers = (!retain_schema && inputs.skip_defaults && lookup.is_none())
            .then_some(inputs.layers.as_slice());
        let schema = manifest.compile(self.parse_policy(policy), &transforms, active_layers)?;
        let response =
            self.resolve_inputs(schema.clone(), inputs, lookup.as_deref(), projection)?;
        if retain_schema {
            self.schema = Some(schema);
        }
        Ok(response)
    }

    fn resolve_inputs(
        &mut self,
        schema: ConfigSchema,
        inputs: ResolveInputs,
        lookup: Option<&str>,
        projection: Projection,
    ) -> Result<String, WireError> {
        let Some(name) = lookup else {
            return Ok(self.reply(schema.resolve(inputs)?, projection, None, None)?);
        };
        let projection = Projection {
            lookup: true,
            ..projection
        };
        let (slot, entries) = schema.lookup_entries(name, inputs.layers);
        let Some(slot) = slot else {
            let resolution = schema.resolve_lookup_entry(None, None, inputs.report_sources)?;
            return Ok(self.reply(resolution, projection, None, None)?);
        };
        self.continue_lookup(
            Lookup {
                schema,
                slot,
                entries: entries.into_iter(),
                report_sources: inputs.report_sources,
            },
            None,
            projection,
        )
    }

    fn continue_lookup(
        &mut self,
        mut lookup: Lookup,
        mut previous: Option<ResolvedConfig>,
        projection: Projection,
    ) -> Result<String, WireError> {
        loop {
            if let Some(snapshot) = previous.as_ref()
                && snapshot.has_value_at(lookup.slot)
            {
                return Ok(snapshot_reply(snapshot, projection, None)?);
            }
            let entry = lookup
                .entries
                .next()
                .map(|(origin, entry)| (lookup.slot, origin, entry));
            let resolution =
                lookup
                    .schema
                    .resolve_lookup_entry(entry, previous, lookup.report_sources)?;
            match resolution {
                Resolution::Complete(snapshot) if lookup.entries.len() > 0 => {
                    previous = Some(snapshot);
                }
                Resolution::Complete(snapshot) => {
                    return Ok(snapshot_reply(&snapshot, projection, None)?);
                }
                pending @ Resolution::Pending(_) => {
                    return Ok(self.reply(pending, projection, None, Some(lookup))?);
                }
            }
        }
    }

    fn reply(
        &mut self,
        resolution: Resolution,
        projection: Projection,
        stable_config: Option<StableSettings>,
        lookup: Option<Lookup>,
    ) -> Result<String, serde_json::Error> {
        match resolution {
            Resolution::Complete(snapshot) => {
                snapshot_reply(&snapshot, projection, stable_config.as_ref())
            }
            Resolution::Pending(pending) => {
                let response = serde_json::to_string(&Reply::Pending {
                    requests: pending.requests(),
                })?;
                self.pending = Some(PendingReply {
                    resolution: pending,
                    projection,
                    stable_config,
                    lookup,
                });
                Ok(response)
            }
        }
    }
}

fn coerce_option_strings(options: &mut [Entry]) {
    for option in options {
        if let crate::InputValue::Raw(value) = &mut option.value {
            option.value = crate::InputValue::Typed(crate::Value::String(core::mem::take(value)));
        }
    }
}

fn parse_input<T: DeserializeOwned>(bytes: &[u8], portable: bool) -> Result<T, serde_json::Error> {
    match serde_json::from_slice(bytes) {
        Ok(request) => Ok(request),
        Err(error) => {
            if portable && let Some(normalized) = replace_unpaired_surrogates(bytes) {
                return serde_json::from_slice(&normalized);
            }
            Err(error)
        }
    }
}

fn replace_unpaired_surrogates(bytes: &[u8]) -> Option<Vec<u8>> {
    fn surrogate(bytes: &[u8]) -> Option<u16> {
        let hex = core::str::from_utf8(bytes.strip_prefix(b"\\u")?.get(..4)?).ok()?;
        let code = u16::from_str_radix(hex, 16).ok()?;
        (0xd800..=0xdfff).contains(&code).then_some(code)
    }

    let mut result = Vec::new();
    let mut copied = 0;
    let mut offset = 0;
    while let Some(distance) = bytes[offset..].iter().position(|byte| *byte == b'\\') {
        offset += distance;
        let Some(code) = surrogate(&bytes[offset..]) else {
            // Skip escaped backslashes as well as other escapes.
            offset = (offset + 2).min(bytes.len());
            continue;
        };
        let end = offset + 6;
        if code < 0xdc00 && surrogate(&bytes[end..]).is_some_and(|code| code >= 0xdc00) {
            offset = end + 6;
            continue;
        }
        result.extend_from_slice(&bytes[copied..offset]);
        result.extend_from_slice("�".as_bytes());
        copied = end;
        offset = end;
    }
    if copied == 0 {
        return None;
    }
    result.extend_from_slice(&bytes[copied..]);
    Some(result)
}

fn report_deprecations(
    reply: String,
    deprecations: &[crate::schema::DeprecationWarning],
) -> Result<String, serde_json::Error> {
    if deprecations.is_empty() {
        return Ok(reply);
    }
    let mut reply: IndexMap<String, Box<serde_json::value::RawValue>> =
        serde_json::from_str(&reply)?;
    reply.insert(
        "deprecations".to_owned(),
        serde_json::value::to_raw_value(deprecations)?,
    );
    serde_json::to_string(&reply)
}

fn registry(bindings: Vec<HostTransform>) -> Result<TransformRegistry, Error> {
    let mut transforms = TransformRegistry::with_builtins();
    for binding in bindings {
        if binding.fallback && transforms.builtin(&binding.name, binding.input).is_some() {
            continue;
        }
        transforms.register(
            binding.name,
            Transform::host(binding.input, binding.output, binding.slot),
        )?;
    }
    Ok(transforms)
}

fn snapshot_reply(
    snapshot: &ResolvedConfig,
    projection: Projection,
    stable_config: Option<&StableSettings>,
) -> Result<String, serde_json::Error> {
    serde_json::to_string(&Reply::Complete {
        settings: Settings {
            snapshot,
            projection,
        },
        report: projection.report(
            snapshot,
            projection.startup || projection.settings_by_property,
        ),
        stable_config,
    })
}
