// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use core::cell::RefCell;

use indexmap::IndexMap;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use libdd_library_config::StdConfigRead;
use libdd_library_config::{
    ConfigRead, Configurator, LibraryConfigSource, ProcessInfo, Target, io,
};
use serde::Deserialize;

use crate::{Origin, ProcessFacts, StableConfigPaths, StableSetting, StableSettings};

#[derive(Deserialize)]
pub struct StableRequest {
    platform: String,
    argv: Vec<String>,
    environment: IndexMap<String, String>,
}

impl StableRequest {
    pub(crate) fn read(self) -> StableSettings {
        let local = self.environment.get("DD_TEST_LOCAL_CONFIG_PATH").cloned();
        let fleet = self
            .environment
            .get("DD_TEST_FLEET_CONFIG_PATH")
            .cloned()
            .or_else(|| {
                (self.platform == "darwin").then(|| {
                    "/opt/datadog-agent/etc/managed/datadog-agent/stable/application_monitoring.yaml"
                        .to_owned()
                })
            });
        read_startup(
            &StableConfigPaths { local, fleet },
            ProcessFacts {
                platform: self.platform,
                language: "nodejs".to_owned(),
                argv: self.argv,
            },
            &self.environment,
        )
    }
}

pub fn read_startup(
    paths: &StableConfigPaths,
    process: ProcessFacts,
    environment: &IndexMap<String, String>,
) -> StableSettings {
    let target = || match process.platform.as_str() {
        "darwin" | "macos" => Target::Macos,
        "win32" | "windows" => Target::Windows,
        _ => Target::Linux,
    };
    let local = paths
        .local
        .as_deref()
        .unwrap_or_else(|| Configurator::local_stable_configuration_path(target()));
    let fleet = paths
        .fleet
        .as_deref()
        .unwrap_or_else(|| Configurator::fleet_stable_configuration_path(target()));
    let process_info = ProcessInfo {
        args: process.argv.into_iter().map(String::into_bytes).collect(),
        envp: environment
            .iter()
            .map(|(key, value)| format!("{key}={value}").into_bytes())
            .collect(),
        language: process.language.into_bytes(),
    };
    let reader = StableReader::default();
    let configurator = Configurator::new(false);
    let mut entries = Vec::new();
    let mut parse_warnings = Vec::new();
    // The merged library result would discard a local value before the tracer's
    // schema can reject an invalid fleet override.
    for (local, fleet) in [(local, ""), ("", fleet)] {
        match configurator
            .get_config_from_reader(&reader, local, fleet, &process_info)
            .data()
        {
            Ok(source) => entries.extend(source.into_iter().map(|entry| StableSetting {
                name: entry.name,
                value: entry.value,
                origin: match entry.source {
                    LibraryConfigSource::LocalStableConfig => Origin::LocalStableConfig,
                    LibraryConfigSource::FleetStableConfig => Origin::FleetStableConfig,
                },
                config_id: entry.config_id,
            })),
            Err(error) => {
                parse_warnings.push(format!("Error parsing configuration from file: {error}"));
            }
        }
    }
    let mut warnings = reader.warnings.into_inner();
    warnings.extend(parse_warnings);
    StableSettings { entries, warnings }
}

// Preserve the other Stable Config source when one file cannot be read.
#[derive(Default)]
struct StableReader {
    warnings: RefCell<Vec<String>>,
}

impl ConfigRead for StableReader {
    fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        if path.is_empty() {
            return Err(io::ErrorKind::NotFound.into());
        }
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        let result = StdConfigRead.read(path);
        #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
        let result = crate::filesystem::read_limited(
            std::path::Path::new(path),
            libdd_library_config::MAX_CONFIG_FILE_SIZE,
        )
        .map_err(io::Error::from);
        match result {
            Ok(bytes) if bytes.is_empty() => Err(io::ErrorKind::NotFound.into()),
            Ok(bytes) => match String::from_utf8(bytes) {
                Ok(text) => Ok(text.into_bytes()),
                Err(error) => Ok(String::from_utf8_lossy(error.as_bytes())
                    .into_owned()
                    .into_bytes()),
            },
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::FileTooLarge
                ) =>
            {
                Err(error)
            }
            Err(error) => {
                self.warnings
                    .borrow_mut()
                    .push(format!("Error reading config file at {path}. {error}"));
                Err(io::ErrorKind::NotFound.into())
            }
        }
    }
}
