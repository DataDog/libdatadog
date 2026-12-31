// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use http::{Uri, uri::PathAndQuery};
use libdd_types::{Endpoint, parse_uri};
use std::{borrow::Cow, time::Duration};

pub const DEFAULT_DD_SITE: &str = "datadoghq.com";
pub const PROD_INTAKE_SUBDOMAIN: &str = "instrumentation-telemetry-intake";

const DIRECT_TELEMETRY_URL_PATH: &str = "/api/v2/apmtelemetry";
const AGENT_TELEMETRY_URL_PATH: &str = "/telemetry/proxy/api/v2/apmtelemetry";

#[cfg(unix)]
const TRACE_SOCKET_PATH: &str = "/var/run/datadog/apm.socket";

const DEFAULT_AGENT_HOST: &str = "localhost";
const DEFAULT_AGENT_PORT: u16 = 8126;

const DEFAULT_HEARTBEAT_INTERVAL: u64 = 60; // seconds
const DEFAULT_HEARTBEAT_EXTENDED_INTERVAL: u64 =
    DEFAULT_HEARTBEAT_INTERVAL * DEFAULT_HEARTBEAT_INTERVAL * 24;

/// The heartbeat interval rule: a zero interval selects `default`, any other interval is kept.
///
/// A zero interval would leave the worker's deadlines permanently overdue, making it send
/// heartbeats nonstop. Small positive intervals are legitimate (tracer tests use sub-second
/// heartbeats) and are not rejected.
const fn heartbeat_interval_or_default(interval: Duration, default: Duration) -> Duration {
    if interval.is_zero() {
        default
    } else {
        interval
    }
}

/// Partial endpoint configuration applied through [`Config::set_endpoint`].
///
/// A `None` (or, for `timeout_ms`, `0`) field leaves the corresponding endpoint
/// value untouched, so the struct doubles as a patch. `use_system_resolver` is
/// always applied.
#[derive(Debug, Default)]
pub struct TelemetryEndpoint {
    pub url: Option<String>,
    pub api_key: Option<String>,
    pub timeout_ms: u64,
    /// Sets X-Datadog-Test-Session-Token header on any request
    pub test_token: Option<String>,
    /// Use the system DNS resolver when building the HTTP client. If false, the default
    /// in-process resolver is used.
    pub use_system_resolver: bool,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Config {
    /// Endpoint to send the data to
    /// This is private and should be interacted with through the set_endpoint function
    /// to ensure the url path is properly set
    pub(crate) endpoint: Option<Endpoint>,
    /// Enables debug logging
    pub telemetry_debug_logging_enabled: bool,
    /// Interval between heartbeats. Zero selects the default (60 seconds); see
    /// [`Config::set_heartbeat_interval`].
    pub telemetry_heartbeat_interval: Duration,
    /// Interval between extended heartbeats. Zero selects the default (24 hours); see
    /// [`Config::set_extended_heartbeat_interval`].
    pub telemetry_extended_heartbeat_interval: Duration,
    pub direct_submission_enabled: bool,
    /// Prevents LifecycleAction::Stop from terminating the worker (except if the WorkerHandle is
    /// dropped)
    pub restartable: bool,

    pub debug_enabled: bool,

    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub parent_session_id: Option<String>,
    #[serde(default)]
    pub root_session_id: Option<String>,

    /// Whether to emit the `app-started`/`app-closing` lifecycle payloads.
    /// Forked processes may not be required to emit these. A worker reset after fork
    /// (`Worker::reset` in the child) turns this off, so a worker kept across fork
    /// emits neither event in the child.
    #[serde(default = "default_true")]
    pub emit_app_lifecycle: bool,

    /// Maximum number of endpoints serialized into one payload
    /// (`DD_API_SECURITY_ENDPOINT_COLLECTION_MESSAGE_LIMIT` in the tracers).
    /// Endpoints sending is batched per heartbeat interval.
    #[serde(default = "default_endpoints_message_limit")]
    pub endpoints_message_limit: u32,
}

fn default_true() -> bool {
    true
}

fn default_endpoints_message_limit() -> u32 {
    300
}

fn endpoint_with_telemetry_path(
    mut endpoint: Endpoint,
    direct_submission_enabled: bool,
) -> anyhow::Result<Endpoint> {
    let mut uri_parts = endpoint.url().clone().into_parts();
    if uri_parts
        .scheme
        .as_ref()
        .is_some_and(|scheme| scheme.as_str() != "file")
    {
        uri_parts.path_and_query = Some(PathAndQuery::from_static(
            if endpoint.api_key().is_some() && direct_submission_enabled {
                DIRECT_TELEMETRY_URL_PATH
            } else {
                AGENT_TELEMETRY_URL_PATH
            },
        ));
    }

    endpoint.set_url(Uri::from_parts(uri_parts)?);
    Ok(endpoint)
}

/// Explicit settings used to derive a [`Config`] through [`Config::from_settings`].
///
/// This crate never reads the process environment: callers fill in these fields
/// (for instance from their own configuration or environment variables).
/// `agent_uds_socket_found` can be filled with [`Settings::detect_agent_uds_socket`].
#[derive(Debug)]
pub struct Settings {
    pub agent_host: Option<String>,
    pub trace_agent_port: Option<u16>,
    pub trace_agent_url: Option<String>,
    pub trace_pipe_name: Option<String>,
    pub direct_submission_enabled: bool,
    pub api_key: Option<String>,
    pub site: Option<String>,
    pub telemetry_dd_url: Option<String>,
    pub telemetry_heartbeat_interval: Duration,
    pub telemetry_extended_heartbeat_interval: Duration,
    pub endpoints_message_limit: u32,
    pub shared_lib_debug: bool,

    // Filesystem check
    pub agent_uds_socket_found: bool,
}

impl Settings {
    /// Checks on the filesystem whether the agent's default Unix socket exists.
    /// Always `false` on non-Unix platforms.
    pub fn detect_agent_uds_socket() -> bool {
        #[cfg(unix)]
        return std::fs::metadata(TRACE_SOCKET_PATH).is_ok();
        #[cfg(not(unix))]
        return false;
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            agent_host: None,
            trace_agent_port: None,
            trace_agent_url: None,
            trace_pipe_name: None,
            direct_submission_enabled: false,
            api_key: None,
            site: None,
            telemetry_dd_url: None,
            telemetry_heartbeat_interval: Duration::from_secs(DEFAULT_HEARTBEAT_INTERVAL),
            telemetry_extended_heartbeat_interval: Duration::from_secs(
                DEFAULT_HEARTBEAT_EXTENDED_INTERVAL,
            ),
            endpoints_message_limit: default_endpoints_message_limit(),
            shared_lib_debug: false,

            agent_uds_socket_found: false,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            endpoint: None,
            telemetry_debug_logging_enabled: false,
            telemetry_heartbeat_interval: Duration::from_secs(DEFAULT_HEARTBEAT_INTERVAL),
            telemetry_extended_heartbeat_interval: Duration::from_secs(
                DEFAULT_HEARTBEAT_EXTENDED_INTERVAL,
            ),
            direct_submission_enabled: false,
            restartable: false,
            debug_enabled: false,
            session_id: None,
            parent_session_id: None,
            root_session_id: None,
            emit_app_lifecycle: true,
            endpoints_message_limit: default_endpoints_message_limit(),
        }
    }
}

impl Config {
    /// Config targeting the default local agent: the APM Unix socket if it
    /// exists, otherwise `http://localhost:8126`.
    ///
    /// Unlike [`Config::default`], the endpoint is already set. This never
    /// reads environment variables; its only side effect is one filesystem
    /// probe for the agent socket ([`Settings::detect_agent_uds_socket`]).
    pub fn with_default_agent() -> Self {
        Self::from_settings(&Settings {
            agent_uds_socket_found: Settings::detect_agent_uds_socket(),
            ..Default::default()
        })
    }

    // Implemented following
    // https://github.com/DataDog/architecture/blob/master/rfcs/apm/integrations/trace-autodetect-agent-config/rfc.md
    fn trace_agent_url_from_setting(settings: &Settings) -> String {
        None.or_else(|| {
            settings
                .trace_agent_url
                .as_deref()
                .filter(|u| {
                    u.starts_with("unix://")
                        || u.starts_with("http://")
                        || u.starts_with("https://")
                })
                .map(ToString::to_string)
        })
        .or_else(|| {
            #[cfg(windows)]
            return settings
                .trace_pipe_name
                .as_ref()
                .map(|pipe_name| format!("windows:{pipe_name}"));
            #[cfg(not(windows))]
            return None;
        })
        .or_else(|| match (&settings.agent_host, settings.trace_agent_port) {
            (None, None) => None,
            _ => Some(format!(
                "http://{}:{}",
                settings.agent_host.as_deref().unwrap_or(DEFAULT_AGENT_HOST),
                settings.trace_agent_port.unwrap_or(DEFAULT_AGENT_PORT),
            )),
        })
        .or_else(|| {
            #[cfg(unix)]
            return settings
                .agent_uds_socket_found
                .then(|| format!("unix://{TRACE_SOCKET_PATH}"));
            #[cfg(not(unix))]
            return None;
        })
        .unwrap_or_else(|| format!("http://{DEFAULT_AGENT_HOST}:{DEFAULT_AGENT_PORT}"))
    }

    fn api_key_from_settings(settings: &Settings) -> Option<Cow<'static, str>> {
        if !settings.direct_submission_enabled {
            return None;
        }
        settings.api_key.clone().map(Cow::Owned)
    }

    pub fn endpoint(&self) -> Option<&Endpoint> {
        self.endpoint.as_ref()
    }

    /// Rewrites the endpoint path to the telemetry path appropriate for the
    /// current scheme, API key and direct-submission setting. Called by
    /// [`Config::set_endpoint`] after the endpoint fields have been updated.
    fn apply_telemetry_path(&mut self, direct_submission_enabled: bool) -> anyhow::Result<()> {
        if let Some(endpoint) = &self.endpoint {
            // Rewrite a copy so a failure leaves `self.endpoint` intact.
            self.endpoint = Some(endpoint_with_telemetry_path(
                endpoint.clone(),
                direct_submission_enabled,
            )?);
        }
        Ok(())
    }

    /// Applies a [`TelemetryEndpoint`] patch to the endpoint, then rewrites the
    /// path to the telemetry path appropriate for the resulting scheme and API
    /// key. This accepts original, human-facing URL strings; callers that
    /// already hold a parsed [`Uri`] must use [`Config::set_endpoint_uri`] to
    /// avoid re-parsing encoded `file`, `unix`, or `windows` URIs.
    pub fn set_endpoint(&mut self, endpoint: TelemetryEndpoint) -> anyhow::Result<()> {
        // Parse the URL before touching `self.endpoint` so a parse error leaves
        // the existing endpoint untouched.
        let url = endpoint.url.as_deref().map(parse_uri).transpose()?;

        let inner = self.endpoint.get_or_insert_with(Endpoint::default);
        if let Some(url) = url {
            inner.set_url(url);
        }

        if let Some(api_key) = endpoint.api_key {
            inner.set_api_key(Some(Cow::from(api_key)));
        }

        if let Some(test_token) = endpoint.test_token {
            inner.set_test_token(Some(Cow::from(test_token)));
        }

        if endpoint.timeout_ms != 0 {
            inner.set_timeout_ms(endpoint.timeout_ms);
        }

        inner.set_use_system_resolver(endpoint.use_system_resolver);

        self.apply_telemetry_path(self.direct_submission_enabled)
    }

    /// Sets the endpoint URL from an already-parsed [`Uri`].
    ///
    /// This is the non-stringifying counterpart to the `url` field in
    /// [`TelemetryEndpoint`]. It is intended for integrations that already hold
    /// a parsed URI and therefore must not pass its string representation back
    /// through [`parse_uri`]. Other endpoint properties remain unchanged.
    pub fn set_endpoint_uri(&mut self, uri: Uri) -> anyhow::Result<()> {
        self.endpoint
            .get_or_insert_with(Endpoint::default)
            .set_url(uri);
        self.apply_telemetry_path(self.direct_submission_enabled)
    }

    /// Sets (or, with `None`, clears) the `X-Datadog-Test-Session-Token` header
    /// sent with requests. Unlike [`Config::set_endpoint`], `None` clears the
    /// token rather than leaving it unchanged, and an absent endpoint is left
    /// absent (no default is inserted).
    pub fn set_endpoint_test_token<T: Into<Cow<'static, str>>>(&mut self, test_token: Option<T>) {
        if let Some(endpoint) = &mut self.endpoint {
            endpoint.set_test_token(test_token.map(|token| token.into()));
        }
    }

    pub fn from_settings(settings: &Settings) -> Self {
        let api_key = Self::api_key_from_settings(settings);

        let url = if settings.direct_submission_enabled && settings.api_key.is_some() {
            if let Some(ref telemetry_dd_url) = settings.telemetry_dd_url {
                telemetry_dd_url.clone()
            } else {
                let site = settings.site.as_deref().unwrap_or(DEFAULT_DD_SITE);
                format!("https://{}.{}", PROD_INTAKE_SUBDOMAIN, site)
            }
        } else {
            Self::trace_agent_url_from_setting(settings)
        };

        let mut this = Self {
            endpoint: None,
            telemetry_debug_logging_enabled: settings.shared_lib_debug,
            telemetry_heartbeat_interval: settings.telemetry_heartbeat_interval,
            telemetry_extended_heartbeat_interval: settings.telemetry_extended_heartbeat_interval,
            direct_submission_enabled: settings.direct_submission_enabled,
            restartable: false,
            debug_enabled: false,
            session_id: None,
            parent_session_id: None,
            root_session_id: None,
            emit_app_lifecycle: true,
            endpoints_message_limit: settings.endpoints_message_limit,
        };

        _ = this.set_endpoint(TelemetryEndpoint {
            url: Some(url),
            api_key: api_key.map(Cow::into_owned),
            ..Default::default()
        });
        this
    }

    /// Sets the interval between heartbeats. A zero interval selects the default (60 seconds).
    ///
    /// The same rule applies to a zero written directly to
    /// [`Config::telemetry_heartbeat_interval`]: the worker builder resolves it when it builds
    /// the worker.
    pub fn set_heartbeat_interval(&mut self, interval: Duration) -> &mut Self {
        self.telemetry_heartbeat_interval = heartbeat_interval_or_default(
            interval,
            Duration::from_secs(DEFAULT_HEARTBEAT_INTERVAL),
        );
        self
    }

    /// Sets the interval between extended heartbeats. A zero interval selects the default
    /// (24 hours).
    ///
    /// The same rule applies to a zero written directly to
    /// [`Config::telemetry_extended_heartbeat_interval`]: the worker builder resolves it when it
    /// builds the worker.
    pub fn set_extended_heartbeat_interval(&mut self, interval: Duration) -> &mut Self {
        self.telemetry_extended_heartbeat_interval = heartbeat_interval_or_default(
            interval,
            Duration::from_secs(DEFAULT_HEARTBEAT_EXTENDED_INTERVAL),
        );
        self
    }

    /// Applies the zero-means-default rule of [`Config::set_heartbeat_interval`] and
    /// [`Config::set_extended_heartbeat_interval`] to the public interval fields, which callers
    /// may have assigned directly.
    pub(crate) fn resolve_heartbeat_intervals(&mut self) {
        let heartbeat = self.telemetry_heartbeat_interval;
        let extended_heartbeat = self.telemetry_extended_heartbeat_interval;
        self.set_heartbeat_interval(heartbeat)
            .set_extended_heartbeat_interval(extended_heartbeat);
    }

    /// Sets the maximum number of endpoints serialized into one payload.
    pub fn set_endpoints_message_limit(&mut self, limit: u32) -> &mut Self {
        self.endpoints_message_limit = limit;
        self
    }

    /// Enables or disables the telemetry debug logging.
    pub fn set_debug_logging_enabled(&mut self, enabled: bool) -> &mut Self {
        self.telemetry_debug_logging_enabled = enabled;
        self
    }

    /// Enables or disables direct submission to the intake. The endpoint path is
    /// rewritten accordingly.
    pub fn set_direct_submission_enabled(&mut self, enabled: bool) -> anyhow::Result<()> {
        self.apply_telemetry_path(enabled)?;
        self.direct_submission_enabled = enabled;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    #[cfg(unix)]
    use libdd_networking::connector::uds;

    use libdd_networking::connector::named_pipe;

    use super::*;

    #[test]
    fn with_default_agent_sets_endpoint() {
        let cfg = Config::with_default_agent();
        assert!(cfg.endpoint().is_some());
        assert!(!cfg.direct_submission_enabled);
    }

    /// Test helper mirroring the old `set_host_from_url`: set only the URL and
    /// let `set_endpoint` resolve the telemetry path.
    fn set_host_from_url(cfg: &mut Config, host_url: &str) -> anyhow::Result<()> {
        cfg.set_endpoint(TelemetryEndpoint {
            url: Some(host_url.to_owned()),
            ..Default::default()
        })
    }

    #[cfg_attr(miri, ignore = "pure url/env config parsing; no unsafe in path")]
    #[test]
    fn test_agent_host_detection_trace_agent_url_should_take_precedence() {
        let cases = [
            (
                "http://localhost:1234",
                "http://localhost:1234/telemetry/proxy/api/v2/apmtelemetry",
            ),
            (
                "unix://./here",
                "unix://2e2f68657265/telemetry/proxy/api/v2/apmtelemetry",
            ),
        ];
        for (trace_agent_url, expected) in cases {
            let settings = Settings {
                trace_agent_url: Some(trace_agent_url.to_owned()),
                agent_host: Some("example.org".to_owned()),
                trace_agent_port: Some(1),
                trace_pipe_name: Some("C:\\foo".to_owned()),
                agent_uds_socket_found: true,
                ..Default::default()
            };
            let cfg = Config::from_settings(&settings);
            assert_eq!(cfg.endpoint.unwrap().url().to_string(), expected);
        }
    }

    #[cfg_attr(miri, ignore = "pure url/env config parsing; no unsafe in path")]
    #[test]
    fn test_agent_host_detection_agent_host_and_port() {
        let cases = [
            (
                Some("example.org"),
                Some(1),
                "http://example.org:1/telemetry/proxy/api/v2/apmtelemetry",
            ),
            (
                Some("example.org"),
                None,
                "http://example.org:8126/telemetry/proxy/api/v2/apmtelemetry",
            ),
            (
                None,
                Some(1),
                "http://localhost:1/telemetry/proxy/api/v2/apmtelemetry",
            ),
        ];
        for (agent_host, trace_agent_port, expected) in cases {
            let settings = Settings {
                trace_agent_url: None,
                agent_host: agent_host.map(ToString::to_string),
                trace_agent_port,
                trace_pipe_name: None,
                agent_uds_socket_found: true,
                ..Default::default()
            };
            let cfg = Config::from_settings(&settings);
            assert_eq!(cfg.endpoint.unwrap().url().to_string(), expected);
        }
    }

    #[cfg_attr(miri, ignore = "pure url/env config parsing; no unsafe in path")]
    #[test]
    #[cfg(unix)]
    fn test_agent_host_detection_socket_found() {
        let settings = Settings {
            trace_agent_url: None,
            agent_host: None,
            trace_agent_port: None,
            trace_pipe_name: None,
            agent_uds_socket_found: true,
            ..Default::default()
        };
        let cfg = Config::from_settings(&settings);
        assert_eq!(
            cfg.endpoint.unwrap().url().to_string(),
            "unix://2f7661722f72756e2f64617461646f672f61706d2e736f636b6574/telemetry/proxy/api/v2/apmtelemetry"
        );
    }

    #[cfg_attr(miri, ignore = "pure url/env config parsing; no unsafe in path")]
    #[test]
    fn test_agent_host_detection_fallback() {
        let settings = Settings {
            trace_agent_url: None,
            agent_host: None,
            trace_agent_port: None,
            trace_pipe_name: None,
            agent_uds_socket_found: false,
            ..Default::default()
        };

        let cfg = Config::from_settings(&settings);
        assert_eq!(
            cfg.endpoint.unwrap().url().to_string(),
            "http://localhost:8126/telemetry/proxy/api/v2/apmtelemetry"
        );
    }

    #[cfg_attr(miri, ignore = "pure url/env config parsing; no unsafe in path")]
    #[test]
    fn test_config_set_url() {
        let mut cfg = Config::default();

        set_host_from_url(&mut cfg, "http://example.com/any_path_will_be_ignored").unwrap();

        assert_eq!(
            "http://example.com/telemetry/proxy/api/v2/apmtelemetry",
            cfg.clone().endpoint.unwrap().url().to_string()
        );
    }

    #[cfg_attr(miri, ignore = "pure url/env config parsing; no unsafe in path")]
    #[test]
    fn test_config_set_url_file() {
        let cases = [
            ("file:///absolute/path", "/absolute/path"),
            ("file://./relative/path", "./relative/path"),
            ("file://relative/path", "relative/path"),
            (
                "file://c://temp//with space\\foo.json",
                "c://temp//with space\\foo.json",
            ),
        ];

        for (input, expected) in cases {
            let mut cfg = Config::default();
            set_host_from_url(&mut cfg, input).unwrap();

            assert_eq!(
                "file",
                cfg.clone()
                    .endpoint
                    .unwrap()
                    .url()
                    .scheme()
                    .unwrap()
                    .to_string()
            );
            assert_eq!(
                Path::new(expected),
                libdd_types::decode_uri_path_in_authority(cfg.endpoint.unwrap().url()).unwrap(),
            );
        }
    }

    #[cfg_attr(miri, ignore = "pure url/env config parsing; no unsafe in path")]
    #[test]
    fn test_config_set_parsed_file_uri_does_not_reencode_path() {
        let mut cfg = Config::default();
        let uri = libdd_types::parse_uri("file:///absolute/path").unwrap();

        cfg.set_endpoint_uri(uri).unwrap();

        let endpoint = cfg.endpoint().unwrap();
        assert_eq!(
            Path::new("/absolute/path"),
            libdd_types::decode_uri_path_in_authority(endpoint.url()).unwrap()
        );
    }

    #[cfg_attr(miri, ignore = "pure url/env config parsing; no unsafe in path")]
    #[test]
    #[cfg(unix)]
    fn test_config_set_url_unix_socket() {
        let mut cfg = Config::default();

        set_host_from_url(&mut cfg, "unix:///compatiliby/path").unwrap();
        assert_eq!(
            "unix://2f636f6d706174696c6962792f70617468/telemetry/proxy/api/v2/apmtelemetry",
            cfg.clone().endpoint.unwrap().url().to_string()
        );
        assert_eq!(
            "/compatiliby/path",
            uds::socket_path_from_uri(cfg.clone().endpoint.unwrap().url())
                .unwrap()
                .to_string_lossy()
        );
    }

    #[cfg_attr(miri, ignore = "pure url/env config parsing; no unsafe in path")]
    #[test]
    fn test_config_set_url_windows_pipe() {
        let mut cfg = Config::default();

        set_host_from_url(&mut cfg, "windows:C:\\system32\\foo").unwrap();
        assert_eq!(
            "windows://433a5c73797374656d33325c666f6f/telemetry/proxy/api/v2/apmtelemetry",
            cfg.clone().endpoint.unwrap().url().to_string()
        );
        assert_eq!(
            "C:\\system32\\foo",
            named_pipe::named_pipe_path_from_uri(cfg.clone().endpoint.unwrap().url())
                .unwrap()
                .to_string_lossy()
        );
    }

    #[cfg_attr(miri, ignore = "pure url/env config parsing; no unsafe in path")]
    #[test]
    fn test_from_settings_propagates_extended_heartbeat_interval() {
        use std::time::Duration;

        let custom_interval = Duration::from_secs(120);
        let settings = Settings {
            telemetry_extended_heartbeat_interval: custom_interval,
            ..Default::default()
        };
        let cfg = Config::from_settings(&settings);
        assert_eq!(cfg.telemetry_extended_heartbeat_interval, custom_interval);
    }

    #[cfg_attr(miri, ignore = "pure url/env config parsing; no unsafe in path")]
    #[test]
    fn test_from_settings_default_extended_heartbeat_interval() {
        use std::time::Duration;

        let settings = Settings::default();
        let cfg = Config::from_settings(&settings);
        assert_eq!(
            cfg.telemetry_extended_heartbeat_interval,
            Duration::from_secs(DEFAULT_HEARTBEAT_EXTENDED_INTERVAL)
        );
    }

    #[cfg_attr(miri, ignore = "pure url/env config parsing; no unsafe in path")]
    #[test]
    fn test_setters() {
        use std::time::Duration;

        let mut cfg = Config::default();
        cfg.set_heartbeat_interval(Duration::from_secs(1))
            .set_extended_heartbeat_interval(Duration::from_secs(2))
            .set_endpoints_message_limit(3)
            .set_debug_logging_enabled(true);
        assert_eq!(cfg.telemetry_heartbeat_interval, Duration::from_secs(1));
        assert_eq!(
            cfg.telemetry_extended_heartbeat_interval,
            Duration::from_secs(2)
        );
        assert_eq!(cfg.endpoints_message_limit, 3);
        assert!(cfg.telemetry_debug_logging_enabled);
    }

    #[cfg_attr(miri, ignore = "pure config setters; no unsafe in path")]
    #[test]
    fn zero_heartbeat_intervals_select_the_defaults() {
        let default = Config::default();
        let mut cfg = Config::default();
        cfg.set_heartbeat_interval(Duration::from_secs(1))
            .set_extended_heartbeat_interval(Duration::from_secs(2));
        cfg.set_heartbeat_interval(Duration::ZERO)
            .set_extended_heartbeat_interval(Duration::ZERO);

        assert_eq!(
            cfg.telemetry_heartbeat_interval,
            default.telemetry_heartbeat_interval
        );
        assert_eq!(
            cfg.telemetry_extended_heartbeat_interval,
            default.telemetry_extended_heartbeat_interval
        );
    }

    #[test]
    fn test_set_direct_submission_enabled_rewrites_path() {
        let mut cfg = Config::default();
        cfg.set_endpoint(TelemetryEndpoint {
            url: Some("https://example.org".to_owned()),
            api_key: Some("key".to_owned()),
            ..Default::default()
        })
        .unwrap();
        assert!(
            cfg.endpoint()
                .unwrap()
                .url()
                .to_string()
                .ends_with("/telemetry/proxy/api/v2/apmtelemetry")
        );
        cfg.set_direct_submission_enabled(true).unwrap();
        assert!(
            cfg.endpoint()
                .unwrap()
                .url()
                .to_string()
                .ends_with("/api/v2/apmtelemetry")
        );
        assert!(
            !cfg.endpoint()
                .unwrap()
                .url()
                .to_string()
                .contains("telemetry/proxy")
        );
    }
}
