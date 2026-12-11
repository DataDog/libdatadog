// Copyright 2024-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#[cfg(feature = "std")]
mod builder;
#[cfg(feature = "cxx")]
pub mod cxx;
mod error_data;
#[cfg(feature = "std")]
mod errors_intake;
#[cfg(feature = "std")]
mod experimental;
mod metadata;
#[cfg(feature = "std")]
mod os_info;
#[cfg(feature = "std")]
mod otel_thread_ctx;
#[cfg(feature = "std")]
mod proc_info;
mod sig_info;
mod spans;
#[cfg(feature = "std")]
mod spans_to_close;
mod stacktrace;
#[cfg(feature = "std")]
mod telemetry;
#[cfg(feature = "std")]
pub(crate) mod test_utils;
mod ucontext;
mod unknown_value;

// This is set compile time
#[cfg(feature = "std")]
pub(crate) const TARGET_TRIPLE: &str = env!("TARGET");

#[cfg(feature = "std")]
pub use builder::*;
pub use error_data::*;
#[cfg(feature = "std")]
pub use errors_intake::*;
#[cfg(feature = "std")]
pub use experimental::*;
pub use metadata::Metadata;
#[cfg(feature = "std")]
pub use os_info::*;
#[cfg(feature = "std")]
pub use otel_thread_ctx::*;
#[cfg(feature = "std")]
pub use proc_info::*;
pub use sig_info::*;
pub use spans::*;
#[cfg(feature = "std")]
pub use spans_to_close::*;
pub use stacktrace::*;
#[cfg(feature = "std")]
pub use telemetry::*;
#[cfg(feature = "std")]
pub use ucontext::*;
pub use unknown_value::*;

#[cfg(feature = "std")]
use anyhow::Context;
#[cfg(feature = "std")]
use schemars::JsonSchema;
#[cfg(feature = "std")]
use serde::{Deserialize, Serialize};
#[cfg(feature = "std")]
use std::{collections::HashMap, fs::File, path::Path};

#[cfg(feature = "std")]
use libdd_types::Endpoint;

#[cfg(feature = "std")]
/// Parses a `key:value` tag iterator into named local `Option<&str>` variables.
/// Each arm supports one or more literal keys (separated by `|`) mapping to a
/// single variable
#[doc(hidden)]
#[macro_export]
macro_rules! parse_tags {
    ($tag_iterator:expr, $($($tag_name:literal)|+ => $var:ident),* $(,)?) => {
        $(
            let mut $var: Option<&str> = None;
        )*
        for tag in $tag_iterator {
            let Some((name, value)) = tag.split_once(':') else {
                continue;
            };
            match name {
                $($($tag_name)|+ => { $var = Some(value); },)*
                _ => {},
            }
        }
    };
}

#[cfg(feature = "std")]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CrashInfo {
    /// Spans the crash ends, from `DD_CRASHTRACK_BEGIN_SPANS_TO_CLOSE` blocks.
    /// The receiver finishes and submits them; never serialized.
    #[serde(skip)]
    #[schemars(skip)]
    pub spans_to_close: Vec<SpansToClose>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub counters: HashMap<String, i64>,
    pub data_schema_version: String,
    pub error: ErrorData,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experimental: Option<Experimental>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub files: HashMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    pub incomplete: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub log_messages: Vec<String>,
    pub metadata: Metadata,
    pub os_info: OsInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proc_info: Option<ProcInfo>, //TODO, update the schema
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sig_info: Option<SigInfo>, //TODO, update the schema
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub span_ids: Vec<Span>,
    pub timestamp: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trace_ids: Vec<Span>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ucontext: Option<Ucontext>,
    pub uuid: String,
}

#[cfg(feature = "std")]
impl CrashInfo {
    pub fn current_schema_version() -> String {
        "1.8".to_string()
    }

    pub fn demangle_names(&mut self) -> anyhow::Result<()> {
        self.error.demangle_names()
    }

    /// The crash's error type, as reported to errors intake and on the spans the crash ended:
    /// the signal name, else the error kind.
    pub(crate) fn error_type(&self) -> String {
        match &self.sig_info {
            Some(sig_info) => format!("{:?}", sig_info.si_signo_human_readable),
            None => format!("{:?}", self.error.kind),
        }
    }

    /// The crash's error message, as reported to errors intake and on the spans the crash ended:
    /// the collector's message, else one naming the signal.
    pub(crate) fn error_message(&self) -> Option<String> {
        self.error.message.clone().or_else(|| {
            self.sig_info.as_ref().map(|sig_info| {
                format!(
                    "Process terminated with {:?} ({:?})",
                    sig_info.si_code_human_readable, sig_info.si_signo_human_readable
                )
            })
        })
    }

    /// Returns a comma-separated ddtags string for this crash report.
    /// The string begins without a leading comma and is safe to use standalone
    /// or appended to an existing tag string with a separating comma.
    pub fn ddtags(&self) -> String {
        use core::fmt::Write;
        let mut tags = format!("data_schema_version:{}", self.data_schema_version);
        if let Some(fp) = &self.fingerprint {
            write!(tags, ",fingerprint:{fp}").ok();
        }
        write!(tags, ",incomplete:{}", self.incomplete).ok();
        write!(tags, ",is_crash:{}", self.error.is_crash).ok();
        write!(tags, ",uuid:{}", self.uuid).ok();
        for (k, v) in &self.counters {
            write!(tags, ",{k}:{v}").ok();
        }
        if let Some(sig) = &self.sig_info {
            sig.append_ddtags(&mut tags);
        }
        write!(tags, ",runtime_platform:{TARGET_TRIPLE}").ok();
        tags
    }
}

#[cfg(all(unix, feature = "std"))]
impl CrashInfo {
    pub fn normalize_ips(&mut self, pid: u32) -> anyhow::Result<()> {
        self.error.normalize_ips(pid)
    }

    pub fn resolve_names(&mut self, pid: u32) -> anyhow::Result<()> {
        self.error.resolve_names(pid)
    }

    pub fn enrich_callstacks(&mut self, pid: u32) -> anyhow::Result<()> {
        let src = ErrorData::create_symbolizer_source(pid);
        let normalizer = ErrorData::create_normalizer();
        let mut symbolizer = blazesym::symbolize::Symbolizer::new();
        let mut elf_resolvers = CachedElfResolvers::new(&mut symbolizer);

        // We must call ips normalization first.
        // This will allow us to feed the symbolizer with the ELF Resolvers
        let rval1 = self
            .error
            .normalize_ips_impl(pid, &normalizer, &mut elf_resolvers);
        let rval2 = self.error.resolve_names_impl(&symbolizer, &src);
        anyhow::ensure!(
            rval1.is_ok() && rval2.is_ok(),
            "normalize_ips: {rval1:?}\tresolve_names: {rval2:?}"
        );
        Ok(())
    }
}

#[cfg(feature = "std")]
impl CrashInfo {
    /// Emit the CrashInfo as structured json in file `path`.
    ///
    /// Apply worker path restrictions to `file://` outputs when enabled by the sidecar.
    pub fn to_file(&self, path: &Path) -> anyhow::Result<()> {
        #[cfg(unix)]
        let file = if libdd_process_utils::unix_utils::worker_file_outputs_restricted() {
            libdd_process_utils::unix_utils::open_regular_for_append(path)
                .with_context(|| format!("Failed to create {}", path.display()))?
        } else {
            File::options()
                .create(true)
                .append(true)
                .open(path)
                .with_context(|| format!("Failed to create {}", path.display()))?
        };
        #[cfg(not(unix))]
        let file = File::options()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("Failed to create {}", path.display()))?;
        serde_json::to_writer_pretty(file, self)
            .with_context(|| format!("Failed to write json to {}", path.display()))?;
        Ok(())
    }

    pub fn upload_to_endpoint(&self, endpoint: &Option<Endpoint>) -> anyhow::Result<()> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;

        rt.block_on(async { self.async_upload_to_endpoint(endpoint).await })
    }

    pub async fn async_upload_to_endpoint(
        &self,
        endpoint: &Option<Endpoint>,
    ) -> anyhow::Result<()> {
        // If we're debugging to a file, dump the actual crashinfo into a json
        if let Some(endpoint) = endpoint
            && Some("file") == endpoint.url().scheme_str()
        {
            let path = libdd_types::decode_uri_path_in_authority(endpoint.url())
                .context("crash output file path was not correctly formatted")?;
            self.to_file(&path)?;
        }

        let telemetry_future = self.upload_to_telemetry(endpoint);
        let errors_intake_future = self.upload_to_errors_intake(endpoint);
        let (_telemetry_result, _errors_intake_result) =
            tokio::join!(telemetry_future, errors_intake_future);
        Ok(())
    }

    async fn upload_to_telemetry(&self, endpoint: &Option<Endpoint>) -> anyhow::Result<()> {
        let uploader = TelemetryCrashUploader::new(&self.metadata, endpoint)?;
        uploader.upload_crash_info(self).await?;
        Ok(())
    }

    async fn upload_to_errors_intake(&self, endpoint: &Option<Endpoint>) -> anyhow::Result<()> {
        let uploader = ErrorsIntakeUploader::new(endpoint)?;
        if uploader.is_enabled() {
            uploader.upload_crash_info(self).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use schemars::schema::RootSchema;
    use std::fs;

    use super::*;
    #[cfg_attr(miri, ignore = "pure schemars/serde schema comparison; no unsafe")]
    #[test]
    fn test_schema_matches_rfc() {
        let rfc_schema_filename = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../docs/RFCs/artifacts/crashtracker-unified-runtime-stack-schema-v1_8.json"
        );
        let schema = schemars::schema_for!(CrashInfo);
        let schema_json = serde_json::to_string_pretty(&schema).expect("Schema to serialize");

        // Try to load the existing RFC schema
        let path = Path::new(rfc_schema_filename);
        let existing_schema_json = fs::read_to_string(path);

        match existing_schema_json {
            Ok(rfc_schema_json) => {
                let rfc_schema: RootSchema =
                    serde_json::from_str(&rfc_schema_json).expect("RFC schema to be valid JSON");
                if rfc_schema != schema {
                    eprintln!(
                        "Schema mismatch — updating file at {} with the latest schema.",
                        rfc_schema_filename
                    );
                    fs::write(path, &schema_json).expect("Failed to write updated schema");
                    panic!("Schema updated. Please commit the new file.");
                }
            }
            Err(_) => {
                eprintln!(
                    "RFC schema file not found — creating new schema file at {}",
                    rfc_schema_filename
                );
                fs::create_dir_all(path.parent().unwrap())
                    .expect("Failed to create parent directories");
                fs::write(path, &schema_json).expect("Failed to write schema file");
                panic!("New schema file created. Please commit it.");
            }
        }
    }

    impl test_utils::TestInstance for CrashInfo {
        fn test_instance(seed: u64) -> Self {
            let mut counters = HashMap::new();
            counters.insert("collecting_sample".to_owned(), 1);
            counters.insert("not_profiling".to_owned(), 0);

            let span_ids = vec![
                Span {
                    id: "42".to_string(),
                    thread_name: Some("thread1".to_string()),
                },
                Span {
                    id: "24".to_string(),
                    thread_name: Some("thread2".to_string()),
                },
            ];

            let trace_ids = vec![
                Span {
                    id: "345".to_string(),
                    thread_name: Some("thread111".to_string()),
                },
                Span {
                    id: "666".to_string(),
                    thread_name: Some("thread222".to_string()),
                },
            ];

            let mut files = HashMap::new();
            files.insert(
                "/proc/self/maps".to_string(),
                vec![
                    "55a1b2c3d000-55a1b2c4e000 r-xp 00000000 08:01 12345 /usr/bin/test".to_string(),
                ],
            );

            Self {
                spans_to_close: vec![],
                counters,
                data_schema_version: CrashInfo::current_schema_version(),
                error: ErrorData::test_instance(seed),
                experimental: Some(Experimental::new().with_additional_tags(vec![
                    "custom_tag:value1".to_string(),
                    "another_tag:value2".to_string(),
                ])),
                files,
                fingerprint: None,
                incomplete: true,
                log_messages: vec![],
                metadata: Metadata::test_instance(seed),
                os_info: ::os_info::get().into(),
                proc_info: Some(ProcInfo::test_instance(seed)),
                sig_info: Some(SigInfo::test_instance(seed)),
                span_ids,
                timestamp: chrono::DateTime::from_timestamp(1568898000 /* Datadog IPO */, 0)
                    .unwrap()
                    .to_string(),
                trace_ids,
                ucontext: Some(Ucontext::test_instance(seed)),
                uuid: uuid::uuid!("1d6b97cb-968c-40c9-af6e-e4b4d71e8781").to_string(),
            }
        }
    }
}
