// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use http::request::Builder as HttpRequestBuilder;
use libdd_common::Endpoint;
use libdd_host_identity::entity_id::EntityHeadersExt;
use libdd_networking::endpoint::EndpointExt;

use tracing::{debug, error};

pub mod header {
    #![allow(clippy::declare_interior_mutable_const)]
    use crate::protocol;
    use http::header::HeaderName;
    pub const REQUEST_TYPE: HeaderName = HeaderName::from_static(protocol::REQUEST_TYPE_HEADER);
    pub const API_VERSION: HeaderName = HeaderName::from_static(protocol::API_VERSION_HEADER);
    pub const LIBRARY_LANGUAGE: HeaderName =
        HeaderName::from_static(protocol::LIBRARY_LANGUAGE_HEADER);
    pub const LIBRARY_VERSION: HeaderName =
        HeaderName::from_static(protocol::LIBRARY_VERSION_HEADER);

    pub const DEBUG_ENABLED: HeaderName = HeaderName::from_static("dd-telemetry-debug-enabled");

    pub const DD_SESSION_ID: HeaderName = HeaderName::from_static("dd-session-id");
    pub const DD_ROOT_SESSION_ID: HeaderName = HeaderName::from_static("dd-root-session-id");
    pub const DD_PARENT_SESSION_ID: HeaderName = HeaderName::from_static("dd-parent-session-id");
}

/// `session_id`, then `parent_session_id`, then `root_session_id` (must match call sites in
/// `build_request`).
pub(crate) fn add_instrumentation_session_headers(
    mut builder: HttpRequestBuilder,
    session_id: Option<&str>,
    parent_session_id: Option<&str>,
    root_session_id: Option<&str>,
) -> HttpRequestBuilder {
    let Some(s) = session_id.filter(|id| !id.is_empty()) else {
        return builder;
    };
    builder = builder.header(header::DD_SESSION_ID, s);
    if let Some(r) = root_session_id
        .filter(|r| !r.is_empty())
        .filter(|r| *r != s)
    {
        builder = builder.header(header::DD_ROOT_SESSION_ID, r);
    }
    if let Some(p) = parent_session_id
        .filter(|p| !p.is_empty())
        .filter(|p| *p != s)
    {
        builder = builder.header(header::DD_PARENT_SESSION_ID, p);
    }
    builder
}

/// Starts a telemetry request towards `endpoint` (with the debug header when `debug_enabled`).
/// `endpoint` is expected to come from [`TelemetryWorkerBuilder::endpoint`].
///
/// [`TelemetryWorkerBuilder::endpoint`]: crate::worker::TelemetryWorkerBuilder::endpoint
pub fn request_builder(
    endpoint: Option<&Endpoint>,
    debug_enabled: bool,
) -> anyhow::Result<HttpRequestBuilder> {
    match endpoint {
        Some(e) => {
            debug!(
                endpoint.url = %e.url,
                endpoint.timeout_ms = e.timeout_ms,
                telemetry.version = env!("CARGO_PKG_VERSION"),
                "Building telemetry request"
            );
            let mut builder = e
                .to_request_builder(concat!("telemetry/", env!("CARGO_PKG_VERSION")))
                .map(|builder| builder.with_entity_headers());
            if debug_enabled {
                debug!(
                    telemetry.debug_enabled = true,
                    "Telemetry debug mode enabled"
                );
                builder = Ok(builder?.header(header::DEBUG_ENABLED, "true"))
            }
            builder
        }
        None => {
            error!("No valid telemetry endpoint found, cannot build request");
            Err(anyhow::Error::msg(
                "no valid endpoint found, can't build the request".to_string(),
            ))
        }
    }
}
