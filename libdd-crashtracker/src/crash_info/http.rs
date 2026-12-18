// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! HTTP plumbing for crash uploads, which honor the proxy environment
//! variables (read once, on first use).

use std::sync::LazyLock;

use libdd_capabilities_impl::{NativeCapabilities, NativeHttpClient};
use libdd_networking::connector::{Connector, Matcher};

static UPLOAD_CONNECTOR: LazyLock<Connector> =
    LazyLock::new(|| Connector::with_proxy(Matcher::from_env()));

/// The connector routing crash uploads through the proxy environment.
pub(crate) fn connector() -> Connector {
    UPLOAD_CONNECTOR.clone()
}

/// HTTP capabilities over [`connector`].
pub(crate) fn capabilities() -> NativeCapabilities {
    NativeCapabilities::with_http(NativeHttpClient::with_connector(connector(), false))
}
