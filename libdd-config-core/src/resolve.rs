// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use core::{borrow::Borrow, mem};

use indexmap::{IndexMap, map::Entry as MapEntry};
use serde::{Deserialize, Serialize};

use crate::{
    ConfigSchema, Error, Transform, TransformContext, TransformResult, Value, ValueKind,
    schema::Rule, transforms::Binding,
};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    Default,
    LocalStableConfig,
    EnvVar,
    OtelEnvVar,
    FleetStableConfig,
    Code,
    RemoteConfig,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum InputValue {
    Raw(String),
    Typed(#[serde(deserialize_with = "deserialize_input_value")] Value),
}

fn deserialize_input_value<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Value, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Input {
        Tagged(Value),
        Boolean(bool),
        Number(crate::Number),
        Null(()),
    }

    Ok(match Input::deserialize(deserializer)? {
        Input::Tagged(value) => value,
        Input::Boolean(value) => Value::Boolean(value),
        Input::Number(value) => Value::Number(value),
        Input::Null(()) => Value::Json("null".to_owned()),
    })
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Entry {
    pub name: String,
    pub value: InputValue,
    #[serde(default)]
    pub config_id: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Layer {
    pub origin: Origin,
    pub entries: Vec<Entry>,
    #[serde(default)]
    pub skip_empty: bool,
    #[serde(default)]
    pub alias_order: AliasOrder,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AliasOrder {
    #[default]
    AsProvided,
    AsDeclared,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ResolveInputs {
    /// Sources are applied from lowest to highest precedence.
    pub layers: Vec<Layer>,
    /// Record attempts for telemetry, including overridden sources.
    pub report_sources: bool,
    /// Resolve only the supplied layers, for callers that already have defaults.
    pub skip_defaults: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ResolvedValue {
    pub value: Value,
    pub origin: Origin,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Setting<'a> {
    pub name: &'a str,
    pub property: &'a str,
    pub resolved: Option<&'a ResolvedValue>,
}

#[derive(Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", content = "message", rename_all = "snake_case")]
pub enum DiagnosticKind {
    UnknownOption,
    InvalidValue,
    DisallowedValue,
    TransformRejected(Option<String>),
    TransformWarning(String),
}

#[derive(Debug, Serialize)]
pub struct Diagnostic {
    pub name: String,
    /// The supplied name when it differs from the canonical name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_name: Option<String>,
    pub origin: Origin,
    pub problem: DiagnosticKind,
    #[serde(skip)]
    pub(crate) source_index: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct SourceEvent {
    pub name: String,
    /// The supplied name when it differs from the canonical name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_name: Option<String>,
    pub origin: Origin,
    /// The configuration ID supplied for this attempt, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_id: Option<String>,
    pub input: Option<InputValue>,
    /// The parsed input when validation or transformation changed or rejected it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parsed: Option<Value>,
    pub value: Option<Value>,
}

#[derive(Debug)]
pub struct ResolvedConfig {
    schema: ConfigSchema,
    values: Vec<Option<WrittenValue>>,
    writes: usize,
    diagnostics: Vec<Diagnostic>,
    sources: Vec<SourceEvent>,
}

#[derive(Clone, Debug)]
struct WrittenValue {
    value: ResolvedValue,
    order: usize,
}

impl ResolvedConfig {
    pub(crate) fn has_value_at(&self, slot: usize) -> bool {
        self.values[slot].is_some()
    }

    /// Return the value for a canonical setting name or raw alias.
    ///
    /// Canonical programmatic names take precedence over raw aliases.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&ResolvedValue> {
        self.values[self.setting_slot(name)?]
            .as_ref()
            .map(|entry| &entry.value)
    }

    pub(crate) fn rule(&self, name: &str) -> Option<&Rule> {
        self.setting_slot(name)
            .map(|slot| &self.schema.0.rules[slot])
    }

    fn setting_slot(&self, name: &str) -> Option<usize> {
        let schema = &self.schema.0;
        schema
            .programmatic_names
            .get(name)
            .copied()
            .or_else(|| schema.names.get(name).map(|binding| binding.slot))
    }

    #[must_use = "iterate over the settings to read the resolved values"]
    pub fn settings(&self) -> impl ExactSizeIterator<Item = Setting<'_>> {
        self.schema
            .0
            .rules
            .iter()
            .zip(&self.values)
            .map(|(rule, value)| Setting {
                name: &rule.name,
                property: &rule.property,
                resolved: value.as_ref().map(|entry| &entry.value),
            })
    }

    pub(crate) fn properties_in_write_order(&self) -> Vec<(usize, Setting<'_>)> {
        let mut properties = IndexMap::<&str, (usize, Setting<'_>)>::new();
        for (rule, value) in self.schema.0.rules.iter().zip(&self.values) {
            let Some(value) = value else { continue };
            let setting = Setting {
                name: &rule.name,
                property: &rule.property,
                resolved: Some(&value.value),
            };
            match properties.entry(&rule.property) {
                MapEntry::Vacant(entry) => {
                    entry.insert((value.order, setting));
                }
                MapEntry::Occupied(mut entry) if entry.get().0 < value.order => {
                    entry.insert((value.order, setting));
                }
                MapEntry::Occupied(_) => {}
            }
        }
        let mut winners: Vec<_> = properties.into_values().collect();
        winners.sort_unstable_by_key(|(order, _)| *order);
        winners
    }

    pub(crate) fn sensitive_settings(&self) -> impl Iterator<Item = Setting<'_>> {
        self.schema
            .0
            .rules
            .iter()
            .zip(&self.values)
            .filter_map(|(rule, value)| {
                if !rule.sensitive {
                    return None;
                }
                Some(Setting {
                    name: &rule.name,
                    property: &rule.property,
                    resolved: Some(&value.as_ref()?.value),
                })
            })
    }

    #[must_use]
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    #[must_use]
    pub fn source_events(&self) -> &[SourceEvent] {
        &self.sources
    }
}

#[derive(Debug, Serialize)]
pub struct TransformRequest {
    pub slot: u32,
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_name: Option<String>,
    pub origin: Origin,
    pub value: Value,
}

#[derive(Debug)]
pub enum Resolution {
    Complete(ResolvedConfig),
    Pending(PendingResolution),
}

#[derive(Debug)]
pub struct PendingResolution {
    snapshot: ResolvedConfig,
    requests: Vec<TransformRequest>,
    deferred: Vec<Deferred>,
    report_sources: bool,
}

#[derive(Debug)]
enum Deferred {
    Ready(Write, Decision),
    Host(Write, ValueKind),
    Diagnostic(Diagnostic),
}

#[derive(Debug)]
struct Write {
    slot: usize,
    origin: Origin,
    input_name: Option<String>,
    config_id: Option<String>,
    input: Option<InputValue>,
    parsed: Option<Value>,
}

#[derive(Debug)]
enum Outcome {
    Ready(Decision),
    Host(ValueKind),
}

#[derive(Debug)]
struct Decision {
    value: Option<Value>,
    diagnostic: Option<DiagnosticKind>,
}

impl PendingResolution {
    fn new(schema: &ConfigSchema, previous: Option<ResolvedConfig>, report_sources: bool) -> Self {
        Self {
            snapshot: previous.unwrap_or_else(|| ResolvedConfig {
                schema: schema.clone(),
                values: vec![None; schema.0.rules.len()],
                writes: 0,
                diagnostics: Vec::new(),
                sources: Vec::new(),
            }),
            requests: Vec::new(),
            deferred: Vec::new(),
            report_sources,
        }
    }

    fn finish(self) -> Resolution {
        if self.requests.is_empty() {
            Resolution::Complete(self.snapshot)
        } else {
            Resolution::Pending(self)
        }
    }

    #[must_use]
    pub fn requests(&self) -> &[TransformRequest] {
        &self.requests
    }

    /// Feed outcomes back in request order.
    ///
    /// # Errors
    /// Returns an error if the host supplies an incorrect count or an incompatible value.
    pub fn resume(mut self, outcomes: Vec<TransformResult>) -> Result<ResolvedConfig, Error> {
        if outcomes.len() != self.requests.len() {
            return Err(Error::TransformCount {
                expected: self.requests.len(),
                actual: outcomes.len(),
            });
        }

        let mut outcomes = outcomes.into_iter();
        for deferred in mem::take(&mut self.deferred) {
            match deferred {
                Deferred::Ready(write, decision) => self.apply(write, decision),
                Deferred::Host(write, kind) => {
                    let rule = &self.snapshot.schema.0.rules[write.slot];
                    let result = outcomes.next().ok_or(Error::TransformCount {
                        expected: self.requests.len(),
                        actual: 0,
                    })?;
                    let decision = validate_transform(rule, kind, result)?;
                    self.apply(write, decision);
                }
                Deferred::Diagnostic(diagnostic) => self.snapshot.diagnostics.push(diagnostic),
            }
        }
        Ok(self.snapshot)
    }

    fn add(&mut self, write: Write, outcome: Outcome) {
        match outcome {
            Outcome::Ready(decision) if self.requests.is_empty() => self.apply(write, decision),
            Outcome::Ready(decision) => self.deferred.push(Deferred::Ready(write, decision)),
            Outcome::Host(kind) => self.deferred.push(Deferred::Host(write, kind)),
        }
    }

    fn add_diagnostic(&mut self, diagnostic: Diagnostic) {
        if self.requests.is_empty() {
            self.snapshot.diagnostics.push(diagnostic);
        } else {
            self.deferred.push(Deferred::Diagnostic(diagnostic));
        }
    }

    fn apply(&mut self, write: Write, Decision { value, diagnostic }: Decision) {
        let rule = &self.snapshot.schema.0.rules[write.slot];
        let input_name = write.input_name.as_ref().filter(|name| **name != rule.name);
        let has_diagnostic = diagnostic.is_some();
        if let Some(problem) = diagnostic {
            self.snapshot.diagnostics.push(Diagnostic {
                name: rule.name.clone(),
                input_name: input_name.cloned(),
                origin: write.origin,
                problem,
                source_index: (self.report_sources && !rule.sensitive)
                    .then_some(self.snapshot.sources.len()),
            });
        }

        if self.report_sources && !rule.sensitive {
            self.snapshot.sources.push(SourceEvent {
                name: rule.name.clone(),
                input_name: input_name.cloned(),
                origin: write.origin,
                config_id: write.config_id.clone(),
                input: write.input,
                parsed: write
                    .parsed
                    .filter(|parsed| has_diagnostic || Some(parsed) != value.as_ref()),
                value: value.clone(),
            });
        }

        if let Some(value) = value {
            self.snapshot.values[write.slot] = Some(WrittenValue {
                value: ResolvedValue {
                    value,
                    origin: write.origin,
                    input_name: write.input_name,
                    config_id: write.config_id,
                },
                order: self.snapshot.writes,
            });
            self.snapshot.writes += 1;
        }
    }
}

impl ConfigSchema {
    /// Resolve one configuration snapshot using the sources captured by the caller.
    ///
    /// # Errors
    /// Returns an error if a transform returns a value outside its declared output kind.
    pub fn resolve(&self, inputs: ResolveInputs) -> Result<Resolution, Error> {
        self.resolve_with(inputs, None)
    }

    pub(crate) fn resolve_with(
        &self,
        inputs: ResolveInputs,
        previous: Option<ResolvedConfig>,
    ) -> Result<Resolution, Error> {
        let mut pending = PendingResolution::new(self, previous, inputs.report_sources);

        if !inputs.skip_defaults {
            for (slot, rule) in self.0.rules.iter().enumerate() {
                if rule.kind == ValueKind::Host && rule.default.is_none() {
                    continue;
                }
                let origin = Origin::Default;
                let outcome = match &rule.default {
                    Some(value) => {
                        self.evaluate(rule, value.clone(), origin, None, &mut pending)?
                    }
                    None => Outcome::ready(None),
                };
                pending.add(
                    Write {
                        slot,
                        origin,
                        input_name: None,
                        config_id: None,
                        input: None,
                        parsed: rule
                            .parsed_for_source(rule.default.as_ref(), inputs.report_sources),
                    },
                    outcome,
                );
            }
        }

        for layer in inputs.layers {
            let origin = layer.origin;
            if origin == Origin::Code {
                for entry in layer.entries {
                    if let Some(&slot) = self.0.options.get(&entry.name) {
                        self.resolve_entry(slot, layer.origin, entry, &mut pending)?;
                    } else {
                        pending.add_diagnostic(Diagnostic {
                            name: entry.name,
                            input_name: None,
                            origin: layer.origin,
                            problem: DiagnosticKind::UnknownOption,
                            source_index: None,
                        });
                    }
                }
            } else {
                for (slot, (_, entry)) in self.select_environment_entries(
                    layer.entries,
                    layer.skip_empty,
                    layer.alias_order,
                ) {
                    self.resolve_entry(slot, origin, entry, &mut pending)?;
                }
            }
        }

        Ok(pending.finish())
    }

    pub(crate) fn lookup_entries(
        &self,
        name: &str,
        layers: Vec<Layer>,
    ) -> (Option<usize>, Vec<(Origin, Entry)>) {
        let slot = self.0.names.get(name).map(|binding| binding.slot);
        let mut entries = Vec::new();
        for layer in layers {
            if !matches!(
                layer.origin,
                Origin::FleetStableConfig | Origin::EnvVar | Origin::LocalStableConfig
            ) {
                continue;
            }
            let entry = layer
                .entries
                .into_iter()
                .filter_map(|entry| {
                    if layer.skip_empty
                        && matches!(&entry.value, InputValue::Raw(value) if value.is_empty())
                    {
                        return None;
                    }
                    let rank = self.lookup_rank(name, &entry.name)?;
                    Some((rank, entry))
                })
                .min_by_key(|(rank, _)| *rank);
            if let Some((_, entry)) = entry {
                entries.push((layer.origin, entry));
            }
        }
        entries.sort_by_key(|(origin, _)| match origin {
            Origin::FleetStableConfig => 0,
            Origin::EnvVar => 1,
            _ => 2,
        });
        (slot, entries)
    }

    pub(crate) fn lookup_rank(&self, name: &str, candidate: &str) -> Option<usize> {
        if name == candidate {
            return Some(0);
        }
        let binding = self.0.names.get(name)?;
        if binding.alias_rank != 0 {
            return None;
        }
        self.0.rules[binding.slot]
            .aliases
            .iter()
            .position(|alias| alias == candidate)
            .map(|rank| rank + 1)
    }

    pub(crate) fn resolve_lookup_entry(
        &self,
        entry: Option<(usize, Origin, Entry)>,
        previous: Option<ResolvedConfig>,
        report_sources: bool,
    ) -> Result<Resolution, Error> {
        let mut pending = PendingResolution::new(self, previous, report_sources);
        if let Some((slot, origin, entry)) = entry {
            self.resolve_entry(slot, origin, entry, &mut pending)?;
        }
        Ok(pending.finish())
    }

    pub(crate) fn select_environment_entries<E: Borrow<Entry>>(
        &self,
        entries: impl IntoIterator<Item = E>,
        skip_empty: bool,
        alias_order: AliasOrder,
    ) -> IndexMap<usize, (usize, E)> {
        let mut selected = IndexMap::new();
        for entry in entries {
            if skip_empty
                && matches!(&entry.borrow().value, InputValue::Raw(value) if value.is_empty())
            {
                continue;
            }
            if let Some(name) = self.0.names.get(&entry.borrow().name) {
                let rank = name.alias_rank;
                match selected.entry(name.slot) {
                    MapEntry::Vacant(position) => {
                        position.insert((rank, entry));
                    }
                    MapEntry::Occupied(mut position) => {
                        if rank == 0
                            || (alias_order == AliasOrder::AsDeclared && rank < position.get().0)
                        {
                            position.insert((rank, entry));
                        }
                    }
                }
            }
        }
        selected
    }

    fn resolve_entry(
        &self,
        slot: usize,
        origin: Origin,
        entry: Entry,
        pending: &mut PendingResolution,
    ) -> Result<(), Error> {
        let rule = &self.0.rules[slot];
        let input = (pending.report_sources && !rule.sensitive).then(|| entry.value.clone());
        if origin == Origin::Code
            && let Some(transform) = rule.code_transform
            && let InputValue::Typed(value @ Value::Host(_)) = &entry.value
        {
            let outcome = invoke_transform(
                rule,
                transform,
                value.clone(),
                origin,
                Some(&entry.name),
                pending,
            )?;
            pending.add(
                Write {
                    slot,
                    origin,
                    input_name: Some(entry.name),
                    config_id: entry.config_id,
                    input,
                    parsed: None,
                },
                outcome,
            );
            return Ok(());
        }
        let parsed = match entry.value {
            InputValue::Raw(raw) => self.0.policy.parse(rule.kind, rule.parse_options, &raw),
            InputValue::Typed(passed) => {
                self.0.policy.coerce(rule.kind, rule.parse_options, passed)
            }
        };
        let parsed_for_source = rule.parsed_for_source(parsed.as_ref(), pending.report_sources);
        let outcome = match parsed {
            Some(value) => self.evaluate(rule, value, origin, Some(&entry.name), pending)?,
            None => Outcome::rejected(DiagnosticKind::InvalidValue),
        };
        pending.add(
            Write {
                slot,
                origin,
                input_name: Some(entry.name),
                config_id: entry.config_id,
                input,
                parsed: parsed_for_source,
            },
            outcome,
        );
        Ok(())
    }

    fn evaluate(
        &self,
        rule: &Rule,
        value: Value,
        origin: Origin,
        input_name: Option<&str>,
        pending: &mut PendingResolution,
    ) -> Result<Outcome, Error> {
        if (origin != Origin::Default || rule.validate_default)
            && let Some(pattern) = &rule.allowed
            && !self.0.policy.pattern_matches(pattern, &value)
        {
            return Ok(Outcome::rejected(DiagnosticKind::DisallowedValue));
        }

        let Some(transform) = rule.transform else {
            return Ok(Outcome::ready(Some(value)));
        };
        invoke_transform(rule, transform, value, origin, input_name, pending)
    }
}

fn invoke_transform(
    rule: &Rule,
    transform: Transform,
    value: Value,
    origin: Origin,
    input_name: Option<&str>,
    pending: &mut PendingResolution,
) -> Result<Outcome, Error> {
    let context = TransformContext {
        key: &rule.name,
        origin,
    };
    match transform.binding {
        Binding::Function(function) => {
            validate_transform(rule, transform.output, function(value, context)).map(Outcome::Ready)
        }
        Binding::Host(slot) => {
            pending.requests.push(TransformRequest {
                slot,
                key: rule.name.clone(),
                input_name: input_name
                    .filter(|_| origin == Origin::Code)
                    .map(str::to_owned),
                origin,
                value,
            });
            Ok(Outcome::Host(transform.output))
        }
    }
}

impl Rule {
    fn parsed_for_source(&self, value: Option<&Value>, report_sources: bool) -> Option<Value> {
        if report_sources && !self.sensitive && (self.transform.is_some() || self.allowed.is_some())
        {
            value.cloned()
        } else {
            None
        }
    }
}

impl Outcome {
    const fn ready(value: Option<Value>) -> Self {
        Self::Ready(Decision {
            value,
            diagnostic: None,
        })
    }

    const fn rejected(diagnostic: DiagnosticKind) -> Self {
        Self::Ready(Decision {
            value: None,
            diagnostic: Some(diagnostic),
        })
    }
}

fn validate_transform(
    rule: &Rule,
    kind: ValueKind,
    result: TransformResult,
) -> Result<Decision, Error> {
    match result {
        TransformResult::Accept { value, warning } if value.matches(kind) => Ok(Decision {
            value: Some(value),
            diagnostic: warning
                .filter(|_| !rule.sensitive)
                .map(DiagnosticKind::TransformWarning),
        }),
        TransformResult::Accept { .. } => Err(Error::InvalidTransformResult(rule.name.clone())),
        TransformResult::Reject { diagnostic } => Ok(Decision {
            value: None,
            diagnostic: Some(DiagnosticKind::TransformRejected(
                diagnostic.filter(|_| !rule.sensitive),
            )),
        }),
    }
}
