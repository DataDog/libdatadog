// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::catch_panic;
use crate::changes::{ChangesBatch, File, RcChanges, SharedBytesParser};
use core::mem::ManuallyDrop;
use core::str::FromStr;
use function_name::named;
use libdd_capabilities_impl::{HttpClientCapability, NativeCapabilities};
use libdd_remote_config::fetch::{
    ConfigApplyState, ConfigInvariants, ConfigOptions, SingleFetcher,
};
use libdd_remote_config::file_change_tracker::{Change, ChangeTracker, FilePath, UpdatedFiles};
use libdd_remote_config::file_storage::RawFileStorage;
use libdd_remote_config::{
    RemoteConfigCapabilities, RemoteConfigPath, RemoteConfigProduct, Target,
};
use libdd_types::Endpoint;
use libdd_types_ffi::handle::{Handle, ToInner};
use libdd_types_ffi::slice::{AsBytes, CharSlice, Slice};
use libdd_types_ffi::{VoidResult, wrap_with_void_ffi_result};
use strum::IntoEnumIterator;

// The name cbindgen sees, see cbindgen.toml
type TokioCancellationToken = tokio_util::sync::CancellationToken;

type Fetcher = SingleFetcher<RawFileStorage<SharedBytesParser>, NativeCapabilities>;

pub struct RcClient {
    /// Shut down without waiting for its blocking tasks (DNS lookups), see the `Drop` impl.
    runtime: ManuallyDrop<tokio::runtime::Runtime>,
    /// Only None while being replaced by a new instance, see [`RcClient::rebind`].
    fetcher: Option<Fetcher>,
    /// Tracks what was delivered to the caller, so it outlives the fetcher instances.
    tracker: ChangeTracker<File>,
    /// The fetcher doesn't expose it, but [`RcClient::set_tags`] passes it back.
    runtime_id: String,
}

// A client may be used from any thread, one at a time
const _: fn() = || {
    const fn assert_send<T: Send>() {}
    assert_send::<RcClient>();
};

fn fetcher_lost() -> anyhow::Error {
    anyhow::anyhow!("The remote config client is unusable after a failed rebind")
}

#[repr(C)]
pub struct RcTarget<'a> {
    pub service: CharSlice<'a>,
    pub env: CharSlice<'a>,
    pub app_version: CharSlice<'a>,
    /// `key:value` formatted tags.
    pub tags: Slice<'a, CharSlice<'a>>,
    /// `key:value` formatted process tags.
    pub process_tags: Slice<'a, CharSlice<'a>>,
}

/// The products and capabilities are set with [`ddog_rc_client_set_products`].
#[repr(C)]
pub struct RcClientConfig<'a> {
    pub language: CharSlice<'a>,
    pub tracer_version: CharSlice<'a>,
    pub runtime_id: CharSlice<'a>,
    pub client_id: CharSlice<'a>,
    pub target: RcTarget<'a>,
}

fn to_string(slice: CharSlice<'_>) -> anyhow::Result<String> {
    Ok(slice.try_to_utf8()?.to_string())
}

fn to_strings(slices: Slice<'_, CharSlice<'_>>) -> anyhow::Result<Vec<String>> {
    slices.iter().map(|s| to_string(*s)).collect()
}

fn to_target(target: &RcTarget<'_>) -> anyhow::Result<Target> {
    Ok(Target::new(
        to_string(target.service)?,
        to_string(target.env)?,
        to_string(target.app_version)?,
        to_strings(target.tags)?,
        to_strings(target.process_tags)?,
    ))
}

/// Unknown products are skipped, and reported as error once the known ones are applied.
fn to_products(
    products: Slice<'_, CharSlice<'_>>,
) -> anyhow::Result<(Vec<RemoteConfigProduct>, Vec<String>)> {
    let mut known = vec![];
    let mut unknown = vec![];
    for product in products.iter() {
        let product = product.try_to_utf8()?;
        match RemoteConfigProduct::from_str(product) {
            Ok(product) => known.push(product),
            Err(_) => unknown.push(product.to_string()),
        }
    }
    Ok((known, unknown))
}

/// Returns the known capabilities, and the bits of the unknown ones.
fn to_capabilities(capabilities: u64) -> (Vec<RemoteConfigCapabilities>, u64) {
    let known: Vec<_> = RemoteConfigCapabilities::iter()
        .filter(|c| (*c as u32) < 64 && capabilities & (1 << (*c as u32)) != 0)
        .collect();
    let known_bits = known.iter().fold(0u64, |bits, c| bits | 1 << (*c as u32));
    (known, capabilities & !known_bits)
}

fn report_unsupported(
    unknown_products: &[String],
    unknown_capabilities: u64,
) -> anyhow::Result<()> {
    let mut unsupported = vec![];
    if !unknown_products.is_empty() {
        unsupported.push(format!("products {}", unknown_products.join(", ")));
    }
    if unknown_capabilities != 0 {
        unsupported.push(format!("capability bits {unknown_capabilities:#x}"));
    }
    if unsupported.is_empty() {
        Ok(())
    } else {
        anyhow::bail!("Unsupported remote config {}", unsupported.join(" and "))
    }
}

impl RcClient {
    fn new(config: &RcClientConfig<'_>, endpoint: &Endpoint) -> anyhow::Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            // Only needed for DNS resolution.
            .max_blocking_threads(1)
            .build()?;
        let runtime_id = to_string(config.runtime_id)?;
        let fetcher = SingleFetcher::new_no_agentless(
            RawFileStorage::default(),
            to_target(&config.target)?,
            runtime_id.clone(),
            ConfigOptions {
                invariants: ConfigInvariants {
                    language: to_string(config.language)?,
                    tracer_version: to_string(config.tracer_version)?,
                    endpoint: endpoint.clone(),
                    agentless: None,
                },
                products: vec![],
                capabilities: vec![],
            },
            NativeCapabilities::new_periodic(),
        )
        .with_client_id(to_string(config.client_id)?);
        Ok(Self {
            runtime: ManuallyDrop::new(runtime),
            fetcher: Some(fetcher),
            tracker: ChangeTracker::default(),
            runtime_id,
        })
    }

    fn fetcher(&mut self) -> anyhow::Result<&mut Fetcher> {
        self.fetcher.as_mut().ok_or_else(fetcher_lost)
    }

    /// Replaces the fetcher with a new instance for `target` and `endpoint` (if any, otherwise the
    /// current one), which takes over the known files of the previous one.
    fn rebind(&mut self, target: Target, endpoint: Option<Endpoint>) -> anyhow::Result<()> {
        let previous = self.fetcher.take().ok_or_else(fetcher_lost)?;
        self.fetcher = Some(self.runtime.block_on(previous.rebind(target, endpoint))?);
        Ok(())
    }

    fn set_tags(&mut self, tags: Vec<String>) -> anyhow::Result<()> {
        let runtime_id = self.runtime_id.clone();
        let fetcher = self.fetcher()?;
        let client_id = fetcher.get_client_id().to_string();
        fetcher.set_identity(client_id, runtime_id, tags);
        Ok(())
    }

    fn fetch(&mut self, cancel: Option<&TokioCancellationToken>) -> anyhow::Result<ChangesBatch> {
        let Self {
            runtime,
            fetcher,
            tracker,
            ..
        } = self;
        let fetcher = fetcher.as_mut().ok_or_else(fetcher_lost)?;
        let files = runtime.block_on(async {
            match cancel {
                Some(cancel) => tokio::select! {
                    biased;
                    () = cancel.cancelled() => anyhow::bail!("The remote config fetch was cancelled"),
                    files = fetcher.fetch_once() => files,
                },
                None => fetcher.fetch_once().await,
            }
        })?;

        let mut batch = ChangesBatch::default();
        let Some(files) = files else {
            return Ok(batch);
        };
        let updated = fetcher.file_storage().updated();
        for change in tracker.get_changes(files, updated) {
            match change {
                Change::Remove(file) => batch.push(file, false),
                Change::Add(file) | Change::Update(file, _) => {
                    fetcher.set_config_state(file.path(), ConfigApplyState::Unacknowledged);
                    batch.push(file, true);
                }
            }
        }
        Ok(batch)
    }
}

impl Drop for RcClient {
    fn drop(&mut self) {
        // Dropping a runtime waits for its blocking tasks, e.g. a slow DNS lookup. Callers may drop
        // the client where they must not hang, e.g. in a finalizer.
        // SAFETY: the runtime is not used anymore, and only taken here.
        unsafe { ManuallyDrop::take(&mut self.runtime) }.shutdown_background();
    }
}

/// Creates a remote config client for the agent at `endpoint` (see `ddog_endpoint_from_url`),
/// which is copied. The client does nothing until [`ddog_rc_client_fetch`] is called.
///
/// # Safety
/// All slices in `config` must be valid.
#[unsafe(no_mangle)]
#[must_use]
#[named]
pub unsafe extern "C" fn ddog_rc_client_new(
    config: &RcClientConfig<'_>,
    endpoint: &Endpoint,
    out_client: &mut *mut RcClient,
) -> VoidResult {
    wrap_with_void_ffi_result!({
        *out_client = Box::into_raw(Box::new(RcClient::new(config, endpoint)?));
    })
}

/// # Safety
/// `client` must be null or come from [`ddog_rc_client_new`], and not be in use by any other
/// thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_rc_client_drop(client: *mut RcClient) {
    catch_panic!(
        if !client.is_null() {
            drop(unsafe { Box::from_raw(client) });
        },
        ()
    );
}

/// Switches to another target (service, env, version, tags) and, if `endpoint` is not null,
/// another agent endpoint (which is copied).
///
/// A new fetcher instance (and client session) takes over the known files. Unchanged files are
/// neither downloaded again nor reported as changed.
///
/// # Safety
/// All slices must be valid.
#[unsafe(no_mangle)]
#[must_use]
#[named]
pub unsafe extern "C" fn ddog_rc_client_rebind(
    client: &mut RcClient,
    target: &RcTarget<'_>,
    endpoint: Option<&Endpoint>,
) -> VoidResult {
    wrap_with_void_ffi_result!({
        client.rebind(to_target(target)?, endpoint.cloned())?;
    })
}

/// Replaces the `key:value` formatted tags sent with each request. Unlike
/// [`ddog_rc_client_rebind`], keeps the client session.
///
/// # Safety
/// All slices must be valid.
#[unsafe(no_mangle)]
#[must_use]
#[named]
pub unsafe extern "C" fn ddog_rc_client_set_tags(
    client: &mut RcClient,
    tags: Slice<'_, CharSlice<'_>>,
) -> VoidResult {
    wrap_with_void_ffi_result!({
        client.set_tags(to_strings(tags)?)?;
    })
}

/// Replaces the subscribed products (names like `ASM_DD`) and the capabilities (bit n set for the
/// capability with index n).
///
/// Unsupported products and capabilities are reported as error, after
/// applying the supported ones.
///
/// # Safety
/// All slices must be valid.
#[unsafe(no_mangle)]
#[must_use]
#[named]
pub unsafe extern "C" fn ddog_rc_client_set_products(
    client: &mut RcClient,
    products: Slice<'_, CharSlice<'_>>,
    capabilities: u64,
) -> VoidResult {
    wrap_with_void_ffi_result!({
        let (products, unknown_products) = to_products(products)?;
        let (capabilities, unknown_capabilities) = to_capabilities(capabilities);
        client
            .fetcher()?
            .set_product_capabilities(products, capabilities);
        report_unsupported(&unknown_products, unknown_capabilities)?;
    })
}

/// Replaces the services discovered at runtime, which are sent to the agent with each request.
///
/// # Safety
/// All slices must be valid.
#[unsafe(no_mangle)]
#[must_use]
#[named]
pub unsafe extern "C" fn ddog_rc_client_set_extra_services(
    client: &mut RcClient,
    services: Slice<'_, CharSlice<'_>>,
) -> VoidResult {
    wrap_with_void_ffi_result!({
        let services = to_strings(services)?;
        client.fetcher()?.set_extra_services(services);
    })
}

/// Polls the agent once, blocking until the response is processed, the request timed out, or
/// `cancel` is cancelled.
///
/// To cancel from another thread, e.g. on shutdown, pass a token from
/// `ddog_CancellationToken_new` here and cancel a clone of it (`ddog_CancellationToken_clone`).
/// On success, `out_changes` must be released with `ddog_rc_changes_drop`.
///
/// # Safety
/// `cancel` must be null or a valid token.
#[unsafe(no_mangle)]
#[must_use]
#[named]
pub unsafe extern "C" fn ddog_rc_client_fetch(
    client: &mut RcClient,
    mut cancel: *mut Handle<TokioCancellationToken>,
    out_changes: &mut RcChanges,
) -> VoidResult {
    wrap_with_void_ffi_result!({
        let cancel = unsafe { cancel.to_inner_mut() }.ok();
        *out_changes = client.fetch(cancel.as_deref())?.into_ffi();
    })
}

/// Sets the apply state reported for a config: 1 = unacknowledged, 2 = acknowledged, 3 = error
/// (with `error` as message).
///
/// # Safety
/// All slices must be valid.
#[unsafe(no_mangle)]
#[must_use]
#[named]
pub unsafe extern "C" fn ddog_rc_client_set_apply_state(
    client: &mut RcClient,
    path: CharSlice<'_>,
    state: u32,
    error: CharSlice<'_>,
) -> VoidResult {
    wrap_with_void_ffi_result!({
        let path = RemoteConfigPath::parse(path.try_to_utf8()?)?;
        let state = match state {
            1 => ConfigApplyState::Unacknowledged,
            2 => ConfigApplyState::Acknowledged,
            3 => ConfigApplyState::Error(to_string(error)?),
            _ => anyhow::bail!("Invalid apply state {state}"),
        };
        client.fetcher()?.set_config_state(&path, state);
    })
}
