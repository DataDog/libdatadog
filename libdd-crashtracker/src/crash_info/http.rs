// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! HTTP plumbing for crash uploads, which honor the proxy environment
//! variables (read once, on first use).

use libdd_capabilities_impl::{NativeCapabilities, NativeHttpClient};
use libdd_networking::connector::{Connector, Matcher};
use once_cell::race::OnceBox;

// A `OnceBox`, not a `LazyLock`: building the connector loads the root certificates, which a
// `fork()` can land in, and a `LazyLock` would leave the child blocked on it.
static UPLOAD_CONNECTOR: OnceBox<Connector> = OnceBox::new();

/// The connector routing crash uploads through the proxy environment.
pub(crate) fn connector() -> Connector {
    UPLOAD_CONNECTOR
        .get_or_init(|| Box::new(Connector::with_proxy(Matcher::from_env())))
        .clone()
}

/// HTTP capabilities over [`connector`].
pub(crate) fn capabilities() -> NativeCapabilities {
    NativeCapabilities::with_http(NativeHttpClient::with_connector(connector(), false))
}
