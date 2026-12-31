// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::service::exception_hash_rate_limiter::ManagedExceptionHashRateLimiter;
use crossbeam_utils::atomic::AtomicCell;
use http::uri::PathAndQuery;
use libdd_ipc::rate_limiter::{LocalLimiter, ShmLimiterMemory, ShmSafe};
use libdd_trace_utils::config_utils::trace_intake_url_prefixed;
use libdd_types::Endpoint;
use std::borrow::Cow;
use std::ffi::CString;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::error;

/// The per-probe state that a live debugging config's limiter slot shares between processes,
/// alongside the slot's own limiter of the probe's snapshots.
#[repr(C)]
#[derive(Default)]
pub struct ProbeLimiterData {
    /// The limiter of the probe's evaluation-error snapshots.
    pub evaluation_errors: LocalLimiter,
}

impl ProbeLimiterData {
    /// Clear the state that a recycled slot carries over from the probe that held it before.
    pub fn reset(&self) {
        self.evaluation_errors.reset();
    }
}

// SAFETY: `#[repr(C)]` and made of `ShmSafe` fields only.
unsafe impl ShmSafe for ProbeLimiterData {}

/// The arena of the live debugging configs' limiter slots.
pub type ProbeLimiterMemory = ShmLimiterMemory<ProbeLimiterData>;

/// The version of the slot layout of [`ProbeLimiterMemory`], which the arena name and the names
/// of the sidecar's IPC endpoints carry.
macro_rules! probe_limiter_layout_version {
    () => {
        "2"
    };
}
pub(crate) use probe_limiter_layout_version;

pub(crate) struct ShmLimiters {
    pub probes: Option<Arc<Mutex<ProbeLimiterMemory>>>,
    pub exceptions: Option<Arc<Mutex<ManagedExceptionHashRateLimiter>>>,
}

// PHP-FPM can exit without shutting the listener down.
static EXIT_LIMITERS: AtomicCell<Option<Arc<ShmLimiters>>> = AtomicCell::new(None);

impl ShmLimiters {
    pub fn create() -> Arc<Self> {
        let probes = match ProbeLimiterMemory::create(shm_limiter_path()) {
            Ok(memory) => Some(Arc::new(Mutex::new(memory))),
            Err(e) => {
                error!(
                    "Could not create the shared rate limiter: {e}. Continuing without rate limiting."
                );
                None
            }
        };
        let exceptions = match ManagedExceptionHashRateLimiter::create() {
            Ok(limiter) => Some(limiter),
            Err(e) => {
                error!(
                    "Could not create the exception hash rate limiter: {e}. Continuing without rate limiting."
                );
                None
            }
        };
        let limiters = Arc::new(Self { probes, exceptions });
        EXIT_LIMITERS.store(Some(limiters.clone()));
        unsafe { libc::atexit(unlink_shm_limiters) };
        limiters
    }
}

#[cfg(unix)]
pub(crate) fn clear_inherited_state() {
    EXIT_LIMITERS.store(None);
}

extern "C" fn unlink_shm_limiters() {
    if let Some(limiters) = EXIT_LIMITERS.swap(None) {
        if let Some(probes) = &limiters.probes {
            probes.lock().unwrap_or_else(|e| e.into_inner()).unlink();
        }
        if let Some(exceptions) = &limiters.exceptions {
            exceptions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .unlink();
        }
    }
}

#[derive(Default, Clone)]
pub struct Config {
    /// Endpoint for the V0.4 trace path: agentful sessions are normalized to `/v0.4/traces`;
    /// agentless sessions point at the intake URL, which is encoding-agnostic.
    pub endpoint: Option<Endpoint>,
    /// Endpoint for the V1 trace path: agentful sessions are normalized to `/v1.0/traces`
    /// instead; agentless sessions share the same intake URL as `endpoint`.
    pub endpoint_v1: Option<Endpoint>,
    pub language: String,
    pub language_version: String,
    pub tracer_version: String,
    pub retry_interval: u64,
    /// Longest time the session's traces wait in the shared trace flusher before being sent.
    pub flush_interval: Duration,
    /// Downgrade V1 payloads to v0.4 regardless of the agent's `/info`.
    pub force_v04: bool,
}

impl Config {
    pub fn set_endpoint(&mut self, endpoint: Endpoint) -> anyhow::Result<()> {
        let (url, url_v1) = if endpoint.api_key().is_some() {
            let url = http::Uri::from_str(&trace_intake_url_prefixed(&endpoint.url().to_string()))?;
            (url.clone(), url)
        } else {
            let mut parts = endpoint.url().clone().into_parts();
            parts.path_and_query = Some(PathAndQuery::from_static("/v0.4/traces"));
            let url = http::Uri::from_parts(parts)?;

            let mut parts_v1 = endpoint.url().clone().into_parts();
            parts_v1.path_and_query = Some(PathAndQuery::from_static("/v1.0/traces"));
            let url_v1 = http::Uri::from_parts(parts_v1)?;

            (url, url_v1)
        };
        let mut endpoint_v1 = endpoint.clone();
        endpoint_v1.set_url(url_v1);
        self.endpoint_v1 = Some(endpoint_v1);
        let mut endpoint = endpoint;
        endpoint.set_url(url);
        self.endpoint = Some(endpoint);
        Ok(())
    }

    pub fn set_endpoint_test_token<T: Into<Cow<'static, str>> + Clone>(
        &mut self,
        test_token: Option<T>,
    ) {
        if let Some(endpoint) = &mut self.endpoint {
            endpoint.set_test_token(test_token.clone().map(Into::into));
        }
        if let Some(endpoint) = &mut self.endpoint_v1 {
            endpoint.set_test_token(test_token.map(Into::into));
        }
    }
}

pub fn shm_limiter_path() -> CString {
    // Readers open the arena by name, and a sidecar of another layout version must not hand
    // them slots of a different size.
    #[allow(clippy::unwrap_used)]
    CString::new(format!(
        concat!("/ddlimiters", probe_limiter_layout_version!(), "-{}"),
        crate::shm_namespace()
    ))
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::get_product_endpoint;
    use http::uri::{Authority, Parts};
    use libdd_trace_utils::config_utils::PROD_INTAKE_SUBDOMAIN;

    #[cfg_attr(miri, ignore = "url building; no unsafe in path")]
    #[test]
    fn agentless_trace_intake_url() {
        for site in ["datadoghq.com", "datadoghq.eu"] {
            // Built like `ddog_endpoint_from_api_key_and_site`.
            let mut parts = Parts::default();
            parts.authority = Some(Authority::from_static(site));
            let endpoint =
                Endpoint::from_url(http::Uri::from_parts(parts).unwrap()).with_api_key("api-key");
            let mut config = Config::default();
            config
                .set_endpoint(get_product_endpoint(PROD_INTAKE_SUBDOMAIN, &endpoint))
                .unwrap();

            let expected = format!("https://trace.agent.{site}/api/v0.2/traces");
            assert_eq!(config.endpoint.unwrap().url().to_string(), expected);
            assert_eq!(config.endpoint_v1.unwrap().url().to_string(), expected);
        }
    }
}
