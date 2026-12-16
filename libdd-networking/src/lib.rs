// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0
#![cfg_attr(not(test), deny(clippy::panic))]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::expect_used))]
#![cfg_attr(not(test), deny(clippy::todo))]
#![cfg_attr(not(test), deny(clippy::unimplemented))]
extern crate alloc;

#[cfg(all(feature = "reqwest", feature = "http-client"))]
pub mod dump_server;
pub mod endpoint;
pub mod http_common;

#[cfg(not(target_arch = "wasm32"))]
pub mod connector;

/// Initializes now every process-wide value this crate otherwise builds lazily on first use:
/// the default `Connector` (which loads the root certificates) and the set of distrusted
/// certificate keys checked during TLS handshakes.
///
/// Call it in the parent right before `fork()` when other threads may be using this crate. Each
/// of these values is guarded by a `Once`. If the fork happens while another thread runs one of
/// their initializers, the child inherits that `Once` in its running state, with no thread left
/// to finish it, and blocks forever the first time it needs the value. This function waits for
/// any initializer already in progress and runs the remaining ones on the calling thread, so
/// none is left half-done for the child to inherit. An initialized value stays initialized, so
/// later threads cannot reopen the window.
///
/// With `tls-core` (including `fips`) and without `https`, install the rustls crypto provider
/// before calling this. Until then, this leaves the default `Connector` uninitialized, as it
/// would otherwise cache a plain-HTTP connector or panic.
///
/// On Linux, when system roots are used, initialization can include synchronous certificate
/// I/O. Neither initialization nor waiting for another thread has a timeout. Once initialization
/// completes, later calls return without blocking.
pub fn prepare_for_fork() {
    #[cfg(not(target_arch = "wasm32"))]
    connector::force_lazy_statics();
}

#[cfg(all(not(target_arch = "wasm32"), feature = "http-client"))]
pub trait Connect:
    hyper_util::client::legacy::connect::Connect + Clone + Send + Sync + 'static
{
}
#[cfg(all(not(target_arch = "wasm32"), feature = "http-client"))]
impl<C: hyper_util::client::legacy::connect::Connect + Clone + Send + Sync + 'static> Connect
    for C
{
}
