// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use alloc::sync::Arc;
use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use indexmap::IndexMap;
use libdd_regex::full::{Error as RegexError, Regex, RegexBuilder};
use regex_syntax::ast::parse::Parser;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::{
    Error, Layer, Origin, ParsePolicy, Transform, TransformRegistry, Value, ValueKind,
    value::ParseOptions,
};

#[derive(Clone, Debug)]
pub struct ConfigSchema(pub(crate) Arc<Schema>);

#[derive(Debug)]
pub struct Schema {
    pub(crate) policy: ParsePolicy,
    pub(crate) rules: Vec<Rule>,
    pub(crate) names: HashMap<String, Name>,
    pub(crate) programmatic_names: HashMap<String, usize>,
    pub(crate) options: IndexMap<String, usize>,
    deprecations: IndexMap<String, Deprecation>,
}

#[derive(Debug)]
pub struct Rule {
    pub(crate) name: String,
    pub(crate) property: String,
    pub(crate) kind: ValueKind,
    pub(crate) parse_options: ParseOptions,
    pub(crate) default: Option<Value>,
    pub(crate) validate_default: bool,
    pub(crate) allowed: Option<Arc<Regex>>,
    pub(crate) transform: Option<Transform>,
    pub(crate) code_transform: Option<Transform>,
    pub(crate) sensitive: bool,
    pub(crate) aliases: Vec<String>,
    transform_name: Option<String>,
    programmatic_only: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
enum Deprecation {
    Message(String),
    Flag(bool),
}

#[derive(Serialize)]
pub struct DeprecationWarning {
    code: String,
    message: String,
}

#[derive(Serialize)]
pub struct Catalog<'a> {
    settings: IndexMap<&'a str, CatalogSetting<'a>>,
    properties: IndexMap<&'a str, &'a str>,
    options: IndexMap<&'a str, CatalogOption<'a>>,
    env_aliases: IndexMap<&'a str, &'a str>,
    fallbacks: IndexMap<&'a str, &'a str>,
    deprecations: &'a IndexMap<String, Deprecation>,
}

#[derive(Serialize)]
struct CatalogSetting<'a> {
    property: &'a str,
    kind: ValueKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    default: Option<&'a Option<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    transform: Option<&'a str>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    aliases: &'a [String],
    sensitive: bool,
    programmatic_only: bool,
}

#[derive(Default, Serialize)]
struct CatalogOption<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    setting: Option<&'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    children: Vec<&'a str>,
}

#[derive(Clone, Copy, Debug)]
pub struct Name {
    pub(crate) slot: usize,
    pub(crate) alias_rank: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    version: String,
    supported_configurations: IndexMap<String, Vec<Definition>>,
    #[serde(default)]
    programmatic_configurations: IndexMap<String, Vec<Definition>>,
}

impl Manifest {
    fn validate(&self) -> Result<(), Error> {
        if self.version != "2" {
            return Err(Error::UnsupportedManifest(self.version.clone()));
        }
        if let Some(name) = self
            .programmatic_configurations
            .keys()
            .find(|name| self.supported_configurations.contains_key(*name))
        {
            return Err(Error::AmbiguousName(name.clone()));
        }
        Ok(())
    }

    fn retain_input_rules(&mut self, layers: &[Layer]) {
        let mut names = HashSet::new();
        let mut options = HashSet::new();
        for layer in layers {
            let keys = if layer.origin == Origin::Code {
                &mut options
            } else {
                &mut names
            };
            keys.extend(layer.entries.iter().map(|entry| entry.name.as_str()));
        }

        let available_aliases: HashSet<_> = names
            .iter()
            .copied()
            .filter(|name| {
                self.supported_configurations
                    .get(*name)
                    .is_none_or(|definitions| {
                        definitions.iter().all(|definition| definition.alias_only)
                    })
            })
            .collect();
        let code_selected = |definition: &Definition| {
            definition
                .configuration_names
                .iter()
                .any(|option| options.contains(option.as_str()))
        };
        self.supported_configurations.retain(|name, definitions| {
            let selected = names.contains(name.as_str())
                || definitions.iter().any(|definition| {
                    definition
                        .aliases
                        .iter()
                        .any(|alias| available_aliases.contains(alias.as_str()))
                        || code_selected(definition)
                });
            if selected {
                for definition in definitions {
                    definition
                        .aliases
                        .retain(|alias| available_aliases.contains(alias.as_str()));
                }
            }
            selected
        });
        self.programmatic_configurations
            .retain(|_, definitions| definitions.iter().any(&code_selected));
    }

    fn into_definitions(self) -> impl Iterator<Item = (String, Vec<Definition>, bool)> {
        let supported = self
            .supported_configurations
            .into_iter()
            .map(|(name, definitions)| (name, definitions, false));
        let programmatic = self
            .programmatic_configurations
            .into_iter()
            .map(|(name, definitions)| (name, definitions, true));
        supported.chain(programmatic)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Definition {
    #[serde(rename = "type")]
    kind: ValueKind,
    default: Option<Box<RawValue>>,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    configuration_names: Vec<String>,
    internal_property_name: Option<String>,
    namespace: Option<String>,
    transform: Option<String>,
    code_transform: Option<String>,
    deprecated: Option<Deprecation>,
    allowed: Option<Allowed>,
    #[serde(default)]
    sensitive: bool,
    #[serde(default)]
    alias_only: bool,
}

impl Definition {
    fn prepare_tracer_manifest(&mut self) {
        let validate_default = self.transform.is_some();
        if self.transform.as_deref() == Some("iastRequestSampling") {
            self.transform = None;
        }
        self.alias_only |= !self.aliases.is_empty()
            && match &self.deprecated {
                Some(Deprecation::Flag(value)) => *value,
                Some(Deprecation::Message(message)) => !message.is_empty(),
                None => false,
            };
        self.allowed = self.allowed.take().map(|allowed| match allowed {
            Allowed::Pattern(pattern) => Allowed::Options {
                pattern,
                ignore_case: false,
                validate_default,
                syntax: PatternSyntax::EcmaScript,
            },
            allowed @ Allowed::Options { .. } => allowed,
        });
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Allowed {
    Pattern(String),
    Options {
        pattern: String,
        #[serde(default, rename = "ignoreCase")]
        ignore_case: bool,
        #[serde(default, rename = "validateDefault")]
        validate_default: bool,
        #[serde(default)]
        syntax: PatternSyntax,
    },
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PatternSyntax {
    #[default]
    Rust,
    EcmaScript,
}

impl ConfigSchema {
    pub(crate) fn environment_deprecations<'a>(
        &self,
        names: impl Iterator<Item = &'a String>,
    ) -> Vec<DeprecationWarning> {
        if self.0.deprecations.is_empty() {
            return Vec::new();
        }
        names
            .filter_map(|name| {
                let deprecated = self.0.deprecations.get(name)?;
                let message = match self.0.names.get(name) {
                    Some(binding) if binding.alias_rank != 0 => {
                        format!("Please use {} instead.", self.0.rules[binding.slot].name)
                    }
                    _ => match deprecated {
                        Deprecation::Message(message) => message.clone(),
                        Deprecation::Flag(false) => return None,
                        Deprecation::Flag(true) => String::new(),
                    },
                };
                let mut warning = format!("The environment variable {name} is deprecated.");
                if !message.is_empty() {
                    warning.push(' ');
                    warning.push_str(&message);
                }
                Some(DeprecationWarning {
                    code: format!("DATADOG_{name}"),
                    message: warning,
                })
            })
            .collect()
    }

    pub(crate) fn project_environment<'a>(
        &'a self,
        environment: &'a IndexMap<String, bool>,
        internal_only: bool,
    ) -> IndexMap<&'a str, usize> {
        let mut entries = IndexMap::<&str, usize>::new();
        for (index, name) in environment.keys().enumerate() {
            match self.0.names.get(name) {
                Some(binding) => {
                    let rule = &self.0.rules[binding.slot];
                    let canonical = rule.name.as_str();
                    if binding.alias_rank == 0
                        || (!entries
                            .get(canonical)
                            .is_some_and(|index| environment[*index])
                            && rule
                                .aliases
                                .iter()
                                .any(|alias| environment.get(alias) == Some(&true)))
                    {
                        entries.insert(canonical, index);
                    }
                }
                None if !internal_only
                    && !name.starts_with("DD_")
                    && !name.starts_with("OTEL_") =>
                {
                    entries.insert(name.as_str(), index);
                }
                None => {}
            }
        }
        entries
    }

    pub(crate) fn catalog(&self) -> Catalog<'_> {
        let schema = &self.0;
        let mut catalog = Catalog {
            settings: IndexMap::with_capacity(schema.rules.len()),
            properties: IndexMap::new(),
            options: IndexMap::new(),
            env_aliases: IndexMap::new(),
            fallbacks: IndexMap::new(),
            deprecations: &schema.deprecations,
        };
        for rule in &schema.rules {
            let name = rule.name.as_str();
            let property = rule.property.as_str();
            catalog.settings.insert(
                name,
                CatalogSetting {
                    property,
                    kind: rule.kind,
                    default: (!rule.sensitive
                        && rule.transform.is_none()
                        && !rule.validate_default)
                        .then_some(&rule.default),
                    transform: rule.transform_name.as_deref(),
                    aliases: &rule.aliases,
                    sensitive: rule.sensitive,
                    programmatic_only: rule.programmatic_only,
                },
            );
            if property != name {
                catalog.properties.insert(property, name);
            }
            for alias in &rule.aliases {
                if let Some(target) = schema.names.get(alias) {
                    if target.alias_rank == 0 {
                        catalog
                            .fallbacks
                            .insert(property, &schema.rules[target.slot].property);
                    } else {
                        catalog.env_aliases.insert(alias, name);
                    }
                }
            }
        }
        for (option, slot) in &schema.options {
            let mut parts = option.match_indices('.');
            let mut parent = parts.next().map(|(end, _)| end);
            while let Some(end) = parent {
                parent = parts.next().map(|(next, _)| next);
                let child = &option[end + 1..parent.unwrap_or(option.len())];
                let children = &mut catalog.options.entry(&option[..end]).or_default().children;
                if !children.contains(&child) {
                    children.push(child);
                }
            }
            catalog.options.entry(option).or_default().setting = Some(&schema.rules[*slot].name);
        }
        catalog
    }

    /// Read a prepared tracer manifest and bind its configuration rules.
    ///
    /// # Errors
    /// Returns an error if the file cannot be read or its rules cannot be compiled.
    pub fn from_path(
        path: impl AsRef<Path>,
        policy: ParsePolicy,
        transforms: &TransformRegistry,
    ) -> Result<Self, Error> {
        Self::compile_path(path.as_ref(), policy, transforms, None)
    }

    pub(crate) fn compile_path(
        path: &Path,
        policy: ParsePolicy,
        transforms: &TransformRegistry,
        active_layers: Option<&[Layer]>,
    ) -> Result<Self, Error> {
        let bytes = crate::filesystem::read(path).map_err(|source| Error::Read {
            path: path.to_owned(),
            source,
        })?;
        Self::compile_bytes(&bytes, policy, transforms, active_layers)
    }

    /// Compile the same manifest from a packaged or virtual asset.
    ///
    /// # Errors
    /// Returns an error for an invalid schema, regexp, default, or transform binding.
    pub fn from_bytes(
        bytes: &[u8],
        policy: ParsePolicy,
        transforms: &TransformRegistry,
    ) -> Result<Self, Error> {
        Self::compile_bytes(bytes, policy, transforms, None)
    }

    pub(crate) fn compile_bytes(
        bytes: &[u8],
        policy: ParsePolicy,
        transforms: &TransformRegistry,
        active_layers: Option<&[Layer]>,
    ) -> Result<Self, Error> {
        Self::compile_manifest(bytes, policy, transforms, active_layers, false)
    }

    pub(crate) fn compile_tracer_manifest(
        bytes: &[u8],
        policy: ParsePolicy,
    ) -> Result<Self, Error> {
        Self::compile_manifest(
            bytes,
            policy,
            &TransformRegistry::with_builtins(),
            None,
            true,
        )
    }

    fn compile_manifest(
        bytes: &[u8],
        policy: ParsePolicy,
        transforms: &TransformRegistry,
        active_layers: Option<&[Layer]>,
        tracer_manifest: bool,
    ) -> Result<Self, Error> {
        let mut manifest: Manifest = serde_json::from_slice(bytes)?;
        manifest.validate()?;
        if let Some(layers) = active_layers {
            manifest.retain_input_rules(layers);
        }

        let mut rules = Vec::with_capacity(
            manifest.supported_configurations.len() + manifest.programmatic_configurations.len(),
        );
        let mut names = HashMap::with_capacity(manifest.supported_configurations.len());
        let mut programmatic_names =
            HashMap::with_capacity(manifest.programmatic_configurations.len());
        let mut options = IndexMap::new();
        let mut deprecations = IndexMap::new();
        let mut patterns = HashMap::new();
        for (name, definitions, programmatic_only) in manifest.into_definitions() {
            let [mut definition] = <[Definition; 1]>::try_from(definitions)
                .map_err(|_| Error::AmbiguousDefinition(name.clone()))?;
            if tracer_manifest {
                definition.prepare_tracer_manifest();
            }
            definition.validate(&name, programmatic_only)?;
            if let Some(deprecated) = definition.deprecated.take() {
                deprecations.insert(name.clone(), deprecated);
            }
            if definition.alias_only {
                continue;
            }

            let slot = rules.len();
            let property = definition.property(&name);
            let bind = |label: Option<&str>, kind| {
                label
                    .map(|label| transforms.bind(&name, label, kind, tracer_manifest))
                    .transpose()
            };
            let transform = bind(definition.transform.as_deref(), definition.kind)?;
            let code_transform = bind(definition.code_transform.as_deref(), ValueKind::Host)?
                .or_else(|| {
                    (tracer_manifest
                        && (programmatic_only || !definition.configuration_names.is_empty()))
                    .then(|| Transform::host(ValueKind::Host, ValueKind::Host, 0))
                });
            let (allowed, validate_default) = definition
                .allowed
                .map(|allowed| allowed.compile(&name, &mut patterns))
                .transpose()?
                .unzip();
            let parse_options = ParseOptions::for_setting(&name, policy);
            let default = if active_layers.is_none() {
                read_default(
                    &name,
                    definition.default.as_deref(),
                    definition.kind,
                    parse_options,
                    policy,
                )?
            } else {
                None
            };

            for option in definition.configuration_names {
                if options.insert(option.clone(), slot).is_some() {
                    return Err(Error::AmbiguousName(option));
                }
            }
            if programmatic_only {
                programmatic_names.insert(name.clone(), slot);
            } else {
                names.insert(
                    name.clone(),
                    Name {
                        slot,
                        alias_rank: 0,
                    },
                );
            }
            rules.push(Rule {
                name,
                property,
                kind: definition.kind,
                parse_options,
                default,
                validate_default: validate_default.unwrap_or_default(),
                allowed,
                transform,
                code_transform,
                sensitive: definition.sensitive,
                aliases: definition.aliases,
                transform_name: definition.transform,
                programmatic_only,
            });
        }

        register_aliases(&mut names, &rules)?;

        Ok(Self(Arc::new(Schema {
            policy,
            rules,
            names,
            programmatic_names,
            options,
            deprecations,
        })))
    }
}

fn register_aliases(names: &mut HashMap<String, Name>, rules: &[Rule]) -> Result<(), Error> {
    for (slot, rule) in rules.iter().enumerate() {
        for (rank, alias) in rule.aliases.iter().enumerate() {
            if let Some(previous) = names.get(alias) {
                if previous.alias_rank != 0 && previous.slot != slot {
                    return Err(Error::AmbiguousName(alias.clone()));
                }
            } else {
                names.insert(
                    alias.clone(),
                    Name {
                        slot,
                        alias_rank: rank + 1,
                    },
                );
            }
        }
    }
    Ok(())
}

impl Definition {
    fn validate(&self, name: &str, programmatic_only: bool) -> Result<(), Error> {
        if programmatic_only
            && (self.alias_only || self.configuration_names.is_empty() || !self.aliases.is_empty())
        {
            return Err(Error::InvalidProgrammaticDefinition(name.to_owned()));
        }
        if !self.alias_only
            && self.allowed.is_some()
            && !matches!(
                self.kind,
                ValueKind::Boolean | ValueKind::Integer | ValueKind::Decimal | ValueKind::String
            )
        {
            return Err(Error::UnsupportedValidationKind(name.to_owned()));
        }
        Ok(())
    }

    fn property(&self, name: &str) -> String {
        if let Some(namespace) = &self.namespace {
            format!("{namespace}.{name}")
        } else {
            self.internal_property_name
                .as_ref()
                .or_else(|| self.configuration_names.first())
                .map_or_else(|| name.to_owned(), Clone::clone)
        }
    }
}

impl Allowed {
    fn compile(
        self,
        name: &str,
        patterns: &mut HashMap<(String, bool), Arc<Regex>>,
    ) -> Result<(Arc<Regex>, bool), Error> {
        let (pattern, ignore_case, validate_default) = match self {
            Self::Pattern(pattern) => (pattern, false, true),
            Self::Options {
                pattern,
                ignore_case,
                validate_default,
                syntax,
            } => {
                let pattern = match syntax {
                    PatternSyntax::Rust => pattern,
                    PatternSyntax::EcmaScript => {
                        ecma_script_pattern(&pattern).ok_or_else(|| Error::Regex {
                            key: name.to_owned(),
                            source: RegexError::Syntax(
                                "unsupported ECMAScript allowed pattern".to_owned(),
                            ),
                        })?
                    }
                };
                (pattern, ignore_case, validate_default)
            }
        };

        let key = (pattern, ignore_case);
        if let Some(compiled) = patterns.get(&key) {
            return Ok((Arc::clone(compiled), validate_default));
        }

        // Parse before adding anchors so an extended-mode comment cannot swallow the closing group.
        let pattern = Parser::new().parse(&key.0).map_err(|source| Error::Regex {
            key: name.to_owned(),
            source: RegexError::Syntax(source.to_string()),
        })?;
        let anchored = format!(r"\A(?:{pattern})\z");
        let compiled = RegexBuilder::new(&anchored)
            .case_insensitive(ignore_case)
            .build()
            .map_err(|source| Error::Regex {
                key: name.to_owned(),
                source,
            })?;
        let compiled = Arc::new(compiled);
        patterns.insert(key, Arc::clone(&compiled));
        Ok((compiled, validate_default))
    }
}

fn ecma_script_pattern(pattern: &str) -> Option<String> {
    if pattern == ".+" {
        return Some(r"[^\r\n\x{2028}\x{2029}]+".to_owned());
    }
    let bytes = pattern.as_bytes();
    for (index, &character) in bytes.iter().enumerate() {
        let remaining = &bytes[index..];
        if !character.is_ascii_graphic() && character != b' '
            || (character == b'\\' && !matches!(remaining.get(1), Some(b'd' | b'.')))
            || remaining.starts_with(b"[^")
            || (remaining.starts_with(b"(?") && !remaining.starts_with(b"(?:"))
            || (character == b'.' && (index == 0 || bytes[index - 1] != b'\\'))
        {
            return None;
        }
    }
    Some(format!("(?i-u:{pattern})"))
}

fn read_default(
    name: &str,
    raw: Option<&RawValue>,
    kind: ValueKind,
    options: ParseOptions,
    policy: ParsePolicy,
) -> Result<Option<Value>, Error> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let raw = raw.get();
    let value = if raw.starts_with('"') {
        let raw: String = serde_json::from_str(raw)?;
        policy.parse(kind, options, &raw)
    } else if kind == ValueKind::Array && raw.starts_with('[') {
        serde_json::from_str::<Vec<String>>(raw)
            .ok()
            .map(|items| Value::Array(items.into_iter().map(Value::String).collect()))
    } else if kind == ValueKind::Map && raw.starts_with('{') {
        serde_json::from_str(raw).ok().map(Value::Map)
    } else {
        policy.parse(kind, options, raw)
    };
    value
        .map(Some)
        .ok_or_else(|| Error::InvalidDefault(name.to_owned()))
}
