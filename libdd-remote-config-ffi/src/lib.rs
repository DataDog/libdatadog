// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#![cfg_attr(not(test), deny(clippy::panic))]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::expect_used))]
#![cfg_attr(not(test), deny(clippy::todo))]
#![cfg_attr(not(test), deny(clippy::unimplemented))]

//! C bindings for [`libdd_remote_config`]: a blocking remote configuration client.
//!
//! The caller drives the polling: each [`ddog_rc_client_fetch`] call performs one request to the
//! agent, blocking the calling thread, and returns the configurations which changed since the
//! previous call. The contents of added or updated configurations are shared with the caller
//! without being copied: they stay valid until the caller passes their owner to
//! [`ddog_rc_content_drop`].

extern crate alloc;

mod changes;
mod client;
#[cfg(test)]
mod tests;

pub use changes::{
    DDOG_RC_CHANGE_REMOVE, DDOG_RC_CHANGE_UPSERT, RcChange, RcChanges, ddog_rc_changes_drop,
    ddog_rc_content_drop,
};
pub use client::{
    RcClient, RcClientConfig, RcTarget, ddog_rc_client_drop, ddog_rc_client_fetch,
    ddog_rc_client_new, ddog_rc_client_rebind, ddog_rc_client_set_apply_state,
    ddog_rc_client_set_extra_services, ddog_rc_client_set_products, ddog_rc_client_set_tags,
};

#[cfg(all(feature = "catch_panic", panic = "unwind"))]
macro_rules! catch_panic {
    ($f:expr, $err:expr) => {
        match std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| $f)) {
            Ok(ret) => ret,
            Err(info) => {
                if let Some(s) = info.downcast_ref::<String>() {
                    tracing::error!(panic = %s, "panic in libdd-remote-config-ffi");
                } else if let Some(s) = info.downcast_ref::<&str>() {
                    tracing::error!(panic = %s, "panic in libdd-remote-config-ffi");
                } else {
                    tracing::error!(
                        "panic in libdd-remote-config-ffi: unable to retrieve panic context"
                    );
                }
                $err
            }
        }
    };
}

#[cfg(any(not(feature = "catch_panic"), panic = "abort"))]
macro_rules! catch_panic {
    ($f:expr, $err:expr) => {
        $f
    };
}

pub(crate) use catch_panic;
