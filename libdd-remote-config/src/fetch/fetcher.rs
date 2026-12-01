// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#[cfg(feature = "agentless-custom-transport")]
use super::agentless;
#[cfg(not(target_arch = "wasm32"))]
use super::shared::RefcountedFile;
use libdd_host_identity::entity_id::EntityHeadersExt;
use libdd_networking::endpoint::EndpointExt;

use crate::targets::{Root, TargetsList};
use crate::{RemoteConfigCapabilities, RemoteConfigPath, RemoteConfigProduct, Target};
use base64::Engine;
use hashbrown::HashMap;
use http::StatusCode;
use http::uri::PathAndQuery;
use libdd_capabilities::{HttpClientCapability, SleepCapability};
use libdd_common::Endpoint;
use libdd_common::MutexExt;
use libdd_trace_protobuf::remoteconfig::{
    Client, ClientGetConfigsRequest, ClientGetConfigsResponse, ClientState, ClientTracer,
    ConfigState, ConfigStatus, TargetFileHash, TargetFileMeta,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256, Sha512};
use std::collections::HashSet;
use std::io;
use std::marker::PhantomData;
use std::num::NonZeroU64;
use std::ops::Add;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::MutexGuard;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{debug, trace, warn};

/// Manages config files.
/// Presents store() and update() operations.
/// It is recommended to minimize the overhead of these operations as they will be invoked while
/// a lock across all ConfigFetchers referencing the same ConfigFetcherState is held.
pub trait FileStorage {
    type StoredFile;

    /// Whether a sole consumer may update a stored file in place.
    fn update_in_place(&self) -> bool {
        true
    }

    /// Whether files are acknowledged on receipt rather than after application.
    fn acknowledge_on_receipt(&self) -> bool {
        true
    }

    /// A file was received for which the fetcher holds no stored file to update.
    ///
    /// When the fetcher state is shared between targets (as with `RefcountingStorage`), this is
    /// also how a new version of a known path is received: targets which haven't fetched it yet
    /// keep the previous stored file of that path alive. Implementations must therefore not
    /// assume a path has a single live stored file, e.g. by keying backing resources by path
    /// alone.
    fn store(
        &self,
        version: u64,
        path: Arc<RemoteConfigPath>,
        contents: Vec<u8>,
    ) -> anyhow::Result<Arc<Self::StoredFile>>;

    /// A file at a given path was updated (new contents).
    ///
    /// Only called when the fetcher is the sole user of its files, i.e. not when the fetcher
    /// state is shared between targets (see [`FileStorage::store`]).
    fn update(
        &self,
        file: &Arc<Self::StoredFile>,
        version: u64,
        contents: Vec<u8>,
    ) -> anyhow::Result<()>;

    /// Creates a new immutable revision of already verified bytes.
    /// Storage that treats identical payloads as unchanged can keep the default.
    fn reissue_cached(&self, _: &Arc<Self::StoredFile>, _: u64) -> Option<Arc<Self::StoredFile>> {
        None
    }
}

/// Fundamental configuration of the RC client, which always must be set.
#[derive(Clone, Hash, Eq, PartialEq, Debug)]
pub struct ConfigInvariants {
    pub language: String,
    pub tracer_version: String,
    pub endpoint: Endpoint,
    #[cfg(feature = "agentless-custom-transport")]
    /// Enables and configures agentless mode. If some the fetcher will
    /// talk directly to the RC backend
    pub agentless: Option<agentless::AgentlessConfig>,
    #[cfg(not(feature = "agentless-custom-transport"))]
    pub agentless: Option<std::convert::Infallible>,
}

impl ConfigInvariants {
    pub fn agentless_enabled(&self) -> bool {
        self.agentless.is_some()
    }
}

pub(crate) struct StoredTargetFile<S> {
    pub(crate) hash: String,
    pub(crate) handle: Arc<S>,
    pub(crate) state: ConfigState,
    pub(crate) meta: TargetFileMeta,
    pub(crate) expiring: bool,
}

impl<S> StoredTargetFile<S> {
    pub(super) fn reissue<Storage: FileStorage<StoredFile = S>>(
        &mut self,
        storage: &Storage,
        version: u64,
        hashes: impl IntoIterator<Item = TargetFileHash>,
    ) {
        if self.state.version != version
            && let Some(handle) = storage.reissue_cached(&self.handle, version)
        {
            self.handle = handle;
            self.state.version = version;
            set_apply_state(&mut self.state, Some(ConfigApplyState::Unacknowledged));
            self.meta.hashes = hashes.into_iter().collect();
        }
    }
}

pub enum ConfigApplyState {
    Unacknowledged,
    Acknowledged,
    Error(String),
}

#[derive(Debug, Clone)]
pub struct ConfigProductCapabilities {
    products: Vec<RemoteConfigProduct>,
    capabilities: Vec<RemoteConfigCapabilities>,
    encoded_capabilities: Vec<u8>,
}

impl ConfigProductCapabilities {
    pub fn new(
        products: Vec<RemoteConfigProduct>,
        capabilities: Vec<RemoteConfigCapabilities>,
    ) -> Self {
        ConfigProductCapabilities {
            encoded_capabilities: Self::encode_capatibilites(&capabilities),
            products,
            capabilities,
        }
    }

    fn encode_capatibilites(capabilities: &[RemoteConfigCapabilities]) -> Vec<u8> {
        let capability_len = capabilities
            .iter()
            .map(|c| *c as usize / 8 + 1)
            .max()
            .unwrap_or(0);
        let mut encoded_capabilities = vec![0; capability_len];
        for capability in capabilities.iter().map(|c| *c as usize) {
            encoded_capabilities[capability_len - (capability >> 3) - 1] |= 1 << (capability & 7);
        }
        encoded_capabilities
    }

    pub fn into_parts(self) -> (Vec<RemoteConfigProduct>, Vec<RemoteConfigCapabilities>) {
        (self.products, self.capabilities)
    }
}

pub struct ConfigFetcherState<S, C: HttpClientCapability + SleepCapability> {
    pub(in crate::fetch) target_files_by_path:
        Mutex<HashMap<Arc<RemoteConfigPath>, StoredTargetFile<S>>>,
    pub invariants: ConfigInvariants,
    endpoint: Endpoint,
    pub expire_unused_files: bool,
    pub(super) http_client: C,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ConfigFetcherStateStats {
    pub active_files: u32,
}

impl Add for ConfigFetcherStateStats {
    type Output = Self;

    fn add(self, rhs: Self) -> Self::Output {
        ConfigFetcherStateStats {
            active_files: self.active_files + rhs.active_files,
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub struct ConfigFetcherFilesLock<'a, S> {
    inner: MutexGuard<'a, HashMap<Arc<RemoteConfigPath>, StoredTargetFile<S>>>,
}

// A path's entry may already hold a newer version than the file being expired: these only act on
// the entry if it still holds that very file.
#[cfg(not(target_arch = "wasm32"))]
impl<S: RefcountedFile> ConfigFetcherFilesLock<'_, S> {
    /// Actually remove the file from the known files.
    /// It may only be expired if already marked as expiring.
    pub fn expire_file(&mut self, file: &Arc<S>) {
        let path = &file.refcount().path;
        if let Some(target_file) = self.inner.get(path)
            && target_file.expiring
            && Arc::ptr_eq(&target_file.handle, file)
        {
            self.inner.remove(path);
        }
    }

    /// Stop advertising the file as known. It's the predecessor to expire_file().
    pub fn mark_expiring(&mut self, file: &Arc<S>) {
        if let Some(target_file) = self.inner.get_mut(&file.refcount().path)
            && Arc::ptr_eq(&target_file.handle, file)
        {
            target_file.expiring = true;
        }
    }
}

impl<S, C: HttpClientCapability + SleepCapability> ConfigFetcherState<S, C> {
    pub fn with_client(invariants: ConfigInvariants, http_client: C) -> Self {
        Self::with_agent_path_prefix(invariants, http_client, false)
    }

    pub(super) fn with_agent_path_prefix(
        invariants: ConfigInvariants,
        http_client: C,
        preserve_agent_path_prefix: bool,
    ) -> Self {
        let (endpoint, agentless) = match &invariants.agentless {
            Some(agentless_cfg) => {
                #[cfg(feature = "agentless-custom-transport")]
                {
                    (
                        agentless_cfg.agentless_endpoint().clone(),
                        Some(agentless_cfg.clone()),
                    )
                }

                #[cfg(not(feature = "agentless-custom-transport"))]
                match *agentless_cfg {}
            }
            None => (
                make_agent_configs_endpoint(&invariants.endpoint, preserve_agent_path_prefix),
                None,
            ),
        };
        ConfigFetcherState {
            target_files_by_path: Default::default(),
            endpoint,
            invariants: ConfigInvariants {
                agentless,
                ..invariants
            },
            expire_unused_files: true,
            http_client,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// To remove unused remote files manually. Must not be called when auto expiration is active.
    /// Note: careful attention must be paid when using this API in order to not deadlock:
    /// - This files_lock() must always be called prior to locking any data structure locked within
    ///   FileStorage::store().
    /// - Also, files_lock() must not be called from within FileStorage::store().
    pub fn files_lock(&self) -> ConfigFetcherFilesLock<'_, S> {
        assert!(!self.expire_unused_files);
        ConfigFetcherFilesLock {
            inner: self.target_files_by_path.lock_or_panic(),
        }
    }

    /// Sets the apply state on a stored file.
    pub fn set_config_state(&self, file: &RemoteConfigPath, state: ConfigApplyState) {
        if let Some(target_file) = self.target_files_by_path.lock_or_panic().get_mut(file) {
            set_apply_state(&mut target_file.state, Some(state));
        }
    }

    /// Sets the apply state of `file`, unless its path has already moved on to a newer version,
    /// in which case the state is dropped. See `RefcountingStorage::set_config_state` for the
    /// known bugs of this.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn set_file_config_state(&self, file: &S, state: ConfigApplyState)
    where
        S: RefcountedFile,
    {
        if let Some(target_file) = self
            .target_files_by_path
            .lock_or_panic()
            .get_mut(&file.refcount().path)
            && std::ptr::eq(Arc::as_ptr(&target_file.handle), file)
        {
            set_apply_state(&mut target_file.state, Some(state));
        }
    }

    pub fn stats(&self) -> ConfigFetcherStateStats {
        ConfigFetcherStateStats {
            active_files: self.target_files_by_path.lock_or_panic().len() as u32,
        }
    }
}

const MAX_PROCESSING_DIAGNOSTIC_BYTES: usize = 4096;

fn bounded_processing_diagnostic(message: String) -> String {
    if message.len() <= MAX_PROCESSING_DIAGNOSTIC_BYTES {
        return message;
    }
    message[..message.floor_char_boundary(MAX_PROCESSING_DIAGNOSTIC_BYTES)].to_owned()
}

fn bounded_request_diagnostics(messages: [Option<&str>; 3]) -> Option<String> {
    let count = messages.iter().flatten().count();
    if count == 0 {
        return None;
    }
    let separators = count - 1;
    let budget = MAX_PROCESSING_DIAGNOSTIC_BYTES - separators;
    let mut lengths = messages.map(|message| message.map_or(0, str::len));
    let total = lengths.iter().sum::<usize>();
    let limit = if total > budget {
        lengths.sort_unstable();
        let mut remaining = budget;
        let mut pending = lengths.len();
        for length in lengths.into_iter().take(lengths.len() - 1) {
            if length > remaining / pending {
                break;
            }
            remaining -= length;
            pending -= 1;
        }
        remaining / pending
    } else {
        budget
    };
    let mut error = String::with_capacity(total.min(budget) + separators);
    for (index, message) in messages.into_iter().flatten().enumerate() {
        if index != 0 {
            error.push('\n');
        }
        error.push_str(&message[..message.floor_char_boundary(limit)]);
    }
    Some(error)
}

pub(super) fn omit_request_diagnostics(client: &mut Client) -> bool {
    let Some(state) = client.state.as_mut() else {
        return false;
    };
    let mut changed = !state.error.is_empty();
    state.error.clear();
    for config in &mut state.config_states {
        changed |= !config.apply_error.is_empty();
        config.apply_error.clear();
    }
    changed
}

struct BoundedJsonRequest {
    bytes: Vec<u8>,
    written: usize,
    limit: usize,
}

impl BoundedJsonRequest {
    fn encode(self, request: &ClientGetConfigsRequest) -> (Self, serde_json::Result<()>) {
        let mut serializer = serde_json::Serializer::new(self);
        let result = request.serialize(&mut serializer);
        (serializer.into_inner(), result)
    }

    #[cold]
    fn grow(&mut self, required: usize) -> io::Result<()> {
        if required > self.limit {
            return Err(io::Error::other(
                "remote config request body exceeds transport limit",
            ));
        }
        let capacity = self
            .bytes
            .len()
            .saturating_mul(2)
            .max(required)
            .min(self.limit);
        self.bytes.resize(capacity, 0);
        Ok(())
    }
}

impl io::Write for BoundedJsonRequest {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.write_all(bytes)?;
        Ok(bytes.len())
    }

    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        let end = self.written + bytes.len();
        if end > self.bytes.len() {
            self.grow(end)?;
        }
        self.bytes[self.written..end].copy_from_slice(bytes);
        self.written = end;
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encode_agent_request(
    mut request: ClientGetConfigsRequest,
    limit: Option<usize>,
) -> anyhow::Result<bytes::Bytes> {
    let Some(limit) = limit else {
        return Ok(bytes::Bytes::from(serde_json::to_vec(&request)?));
    };
    let limit = limit.min(isize::MAX as usize);
    let output = BoundedJsonRequest {
        bytes: vec![0; 128.min(limit)],
        written: 0,
        limit,
    };
    let (mut output, result) = output.encode(&request);
    match result {
        Err(error)
            if error.is_io()
                && request
                    .client
                    .as_mut()
                    .is_some_and(omit_request_diagnostics) =>
        {
            output.written = 0;
            let (retry, result) = output.encode(&request);
            result?;
            output = retry;
        }
        result => result?,
    }
    output.bytes.truncate(output.written);
    Ok(bytes::Bytes::from(output.bytes))
}

fn set_apply_state(target: &mut ConfigState, state: Option<ConfigApplyState>) {
    match state {
        None => {
            target.apply_state = 0;
            target.apply_error = String::new();
        }
        Some(ConfigApplyState::Unacknowledged) => {
            target.apply_state = 1;
            target.apply_error = "".to_string();
        }
        Some(ConfigApplyState::Acknowledged) => {
            target.apply_state = 2;
            target.apply_error = "".to_string();
        }
        Some(ConfigApplyState::Error(error)) => {
            target.apply_state = 3;
            target.apply_error = error;
        }
    }
}

#[allow(clippy::large_enum_variant)]
enum FetcherMode<C: HttpClientCapability + SleepCapability> {
    Agent(PhantomData<C>),
    #[cfg(feature = "agentless-custom-transport")]
    Agentless(agentless::AgentlessFetcher<C>),
}

pub struct ConfigFetcher<S: FileStorage, C: HttpClientCapability + SleepCapability> {
    pub file_storage: S,
    state: Arc<ConfigFetcherState<S::StoredFile, C>>,
    mode: FetcherMode<C>,
    retain_agent_assignment: bool,
}

#[derive(Default)]
struct AssignmentApplication {
    sequence: u64,
    pending: Option<NonZeroU64>,
    targets_version: u64,
    refresh_required: bool,
    processing_error: Option<String>,
    assignment_error: Option<String>,
    replay_error: Option<String>,
}

pub struct ConfigClientState {
    opaque_backend_state: Vec<u8>,
    last_config_paths: HashSet<RemoteConfigPath>,
    confirmed_agent_products: Vec<RemoteConfigProduct>,
    targets_version: u64,
    root_version: u64,
    last_error: Option<String>,
    application: Option<Box<AssignmentApplication>>,
    /// Services discovered at runtime. Sent to the agent on each poll so it can route configs
    /// targeting those services to this client. Updated out-of-band by the consumer
    pub(super) extra_services: Vec<String>,
    /// Server-recommended interval between consecutive polls.
    refresh_interval: Option<Duration>,
}

impl Default for ConfigClientState {
    fn default() -> Self {
        ConfigClientState {
            opaque_backend_state: vec![],
            last_config_paths: Default::default(),
            confirmed_agent_products: vec![],
            targets_version: 0,
            root_version: 1,
            last_error: None,
            application: None,
            extra_services: vec![],
            refresh_interval: None,
        }
    }
}

impl ConfigClientState {
    pub(super) fn assignment_completion_deferred(&self) -> bool {
        self.application.is_some()
    }

    pub(super) fn defer_assignment_completion(&mut self) {
        self.application.get_or_insert_with(Box::default);
    }

    pub(super) fn stage_assignment(&mut self) -> anyhow::Result<Option<NonZeroU64>> {
        let Some(application) = &mut self.application else {
            return Ok(None);
        };
        application.sequence = application
            .sequence
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("assignment completion sequence exhausted"))?;
        application.pending = NonZeroU64::new(application.sequence);
        Ok(application.pending)
    }

    pub(super) fn set_replay_failure(&mut self, error: Option<&str>) {
        if let Some(application) = &mut self.application {
            application.replay_error =
                error.map(|message| bounded_processing_diagnostic(message.to_owned()));
        }
    }

    pub(super) fn complete_assignment(
        &mut self,
        token: NonZeroU64,
        retained: bool,
        error: Option<&str>,
    ) -> bool {
        let Some(application) = self
            .application
            .as_mut()
            .filter(|application| application.pending == Some(token))
        else {
            return false;
        };
        if !retained {
            application.pending = None;
            application.processing_error = self.last_error.take();
            application.assignment_error =
                error.map(|message| bounded_processing_diagnostic(message.to_owned()));
            if application.processing_error.is_none() && application.assignment_error.is_none() {
                application.targets_version = self.targets_version;
                if self.targets_version != 0 {
                    application.refresh_required = false;
                }
            }
        }
        true
    }

    pub fn set_extra_services(&mut self, services: Vec<String>) {
        self.extra_services = services;
    }

    pub fn server_recommended_refresh_interval(&self) -> Option<Duration> {
        self.refresh_interval
    }
}

impl<S: FileStorage, C: HttpClientCapability + SleepCapability> ConfigFetcher<S, C> {
    /// Create a new config fetcher in agent mode.
    /// Use this when you know agentless mode is disabled and you need a sync constructor.
    pub fn new_no_agentless(
        file_storage: S,
        state: Arc<ConfigFetcherState<S::StoredFile, C>>,
    ) -> Self {
        ConfigFetcher {
            file_storage,
            state,
            mode: FetcherMode::Agent(PhantomData),
            retain_agent_assignment: false,
        }
    }

    /// Create a new config fetcher.
    pub async fn new(
        file_storage: S,
        state: Arc<ConfigFetcherState<S::StoredFile, C>>,
    ) -> anyhow::Result<Self> {
        #[cfg(feature = "agentless-custom-transport")]
        let mode: FetcherMode<C> = match &state.invariants.agentless {
            Some(agentless_cfg) => FetcherMode::Agentless(
                agentless::AgentlessFetcher::new(
                    agentless_cfg.clone(),
                    state.endpoint.clone(),
                    state.http_client.clone(),
                )
                .await?,
            ),
            None => FetcherMode::Agent(PhantomData),
        };
        #[cfg(not(feature = "agentless-custom-transport"))]
        let mode: FetcherMode<C> = FetcherMode::Agent(PhantomData);

        Ok(ConfigFetcher {
            file_storage,
            state,
            mode,
            retain_agent_assignment: false,
        })
    }

    pub(super) fn retain_agent_assignment(&mut self) {
        self.retain_agent_assignment = true;
    }

    pub(super) fn is_agent(&self) -> bool {
        matches!(self.mode, FetcherMode::Agent(_))
    }

    /// Sets the apply state on a stored file.
    pub fn set_config_state(&self, file: &RemoteConfigPath, state: ConfigApplyState) {
        self.state.set_config_state(file, state)
    }

    pub(super) fn file_hashes(&self, path: &RemoteConfigPath) -> Option<Vec<TargetFileHash>> {
        self.state
            .target_files_by_path
            .lock_or_panic()
            .get(path)
            .map(|file| file.meta.hashes.clone())
    }

    pub(super) fn complete_file(
        &self,
        path: &RemoteConfigPath,
        revision: &Arc<S::StoredFile>,
        state: Option<ConfigApplyState>,
    ) -> bool {
        let mut files = self.state.target_files_by_path.lock_or_panic();
        if let Some(file) = files.get_mut(path)
            && Arc::ptr_eq(&file.handle, revision)
        {
            set_apply_state(&mut file.state, state);
            return true;
        }
        false
    }

    pub(super) fn restart_assignment(&mut self, client_state: &mut ConfigClientState) {
        #[cfg(feature = "agentless-custom-transport")]
        if let FetcherMode::Agentless(fetcher) = &mut self.mode {
            fetcher.restart_assignment();
        }
        client_state.last_config_paths.clear();
        client_state.targets_version = 0;
        client_state.opaque_backend_state.clear();
        client_state.last_error = None;
        if let Some(application) = &mut client_state.application {
            application.pending = None;
            application.targets_version = 0;
            application.refresh_required = false;
            application.processing_error = None;
            application.assignment_error = None;
            application.replay_error = None;
        }
        for file in self.state.target_files_by_path.lock_or_panic().values_mut() {
            set_apply_state(&mut file.state, Some(ConfigApplyState::Unacknowledged));
        }
    }

    /// Destructures the fetcher into its file storage and state.
    pub fn into_parts(self) -> (S, Arc<ConfigFetcherState<S::StoredFile, C>>) {
        (self.file_storage, self.state)
    }

    fn build_config_request(
        &self,
        runtime_id: &str,
        target: &Target,
        product_capabilities: &ConfigProductCapabilities,
        client_id: &str,
        client_state: &ConfigClientState,
        targets_version: u64,
    ) -> ClientGetConfigsRequest {
        let Target {
            service,
            env,
            app_version,
            tags,
            process_tags,
        } = (*target).clone();

        let mut cached_target_files = vec![];
        let mut config_states = vec![];

        {
            let target_files = self.state.target_files_by_path.lock_or_panic();
            for StoredTargetFile { meta, expiring, .. } in target_files.values() {
                if !expiring {
                    cached_target_files.push(meta.clone());
                }
            }

            for config in client_state.last_config_paths.iter() {
                if let Some(StoredTargetFile { state, .. }) = target_files.get(config) {
                    config_states.push(state.clone());
                }
            }
        }
        let extra_services = client_state.extra_services.clone();
        let application = client_state.application.as_deref();
        let processing_error = client_state.last_error.as_deref().or_else(|| {
            application.and_then(|application| application.processing_error.as_deref())
        });
        let assignment_error =
            application.and_then(|application| application.assignment_error.as_deref());
        let replay_error = application.and_then(|application| application.replay_error.as_deref());
        let error = bounded_request_diagnostics([processing_error, assignment_error, replay_error]);

        ClientGetConfigsRequest {
            client: Some(libdd_trace_protobuf::remoteconfig::Client {
                state: Some(ClientState {
                    root_version: client_state.root_version,
                    targets_version,
                    config_states,
                    has_error: error.is_some(),
                    error: error.unwrap_or_default(),
                    backend_client_state: client_state.opaque_backend_state.clone(),
                }),
                id: client_id.into(),
                products: product_capabilities
                    .products
                    .iter()
                    .map(|p| p.to_string())
                    .collect(),
                is_tracer: true,
                client_tracer: Some(ClientTracer {
                    runtime_id: runtime_id.to_string(),
                    language: self.state.invariants.language.to_string(),
                    tracer_version: self.state.invariants.tracer_version.clone(),
                    service,
                    extra_services,
                    env,
                    app_version,
                    tags,
                    process_tags,
                    container_tags: vec![],
                }),
                is_agent: false,
                client_agent: None,
                last_seen: 0,
                capabilities: product_capabilities.encoded_capabilities.clone(),
                is_updater: false,
                client_updater: None,
            }),
            cached_target_files,
        }
    }

    async fn fetch_agent(
        &mut self,
        config_req: ClientGetConfigsRequest,
        target: &Target,
        client_state: &mut ConfigClientState,
    ) -> anyhow::Result<Option<Vec<Arc<S::StoredFile>>>> {
        trace!("Submitting remote config request");
        let req = self
            .state
            .endpoint
            .to_request_builder(concat!("Libdatadog/", env!("CARGO_PKG_VERSION")))?
            .with_entity_headers()
            .method(http::Method::POST)
            .header(
                http::header::CONTENT_TYPE,
                libdd_common::header::APPLICATION_JSON,
            )
            .body(encode_agent_request(
                config_req,
                self.state.http_client.max_request_body_bytes(),
            )?)?;
        let response = tokio::select! {
            biased;
            result = self.state.http_client.request(req) => result
                .map_err(|e| anyhow::Error::msg(e).context(format!("Url: {:?}", self.state.endpoint)))?,
            _ = self.state.http_client.sleep(Duration::from_millis(self.state.endpoint.timeout_ms)) => {
                anyhow::bail!(
                    "Remote config request timed out after {}ms. Url: {:?}",
                    self.state.endpoint.timeout_ms,
                    self.state.endpoint
                )
            }
        };
        let status = response.status();
        let body_bytes = response.into_body();
        if status != StatusCode::OK {
            if self.retain_agent_assignment
                && matches!(status, StatusCode::NO_CONTENT | StatusCode::NOT_FOUND)
            {
                if status == StatusCode::NO_CONTENT {
                    client_state.last_error = None;
                    client_state.set_replay_failure(None);
                }
                return Ok(None);
            }

            // Not active
            if status == StatusCode::NOT_FOUND {
                trace!("Requested remote config and but remote config not active");
                if self.state.expire_unused_files {
                    self.state.target_files_by_path.lock_or_panic().clear();
                }
                client_state.last_config_paths.clear();
                client_state.targets_version = 0;
                client_state.opaque_backend_state.clear();
                return Ok(Some(vec![]));
            }

            let response_body = String::from_utf8_lossy(&body_bytes);
            anyhow::bail!("Server did not accept remote config request: {response_body}");
        }
        client_state.last_error = None;

        let result = self.process_agent_response(&body_bytes, target, client_state);
        match &result {
            Ok(_) => client_state.set_replay_failure(None),
            Err(error) => {
                // Unlike transport errors, processing failures are reported in the next request.
                client_state.last_error = Some(bounded_processing_diagnostic(format!("{error:#}")));
            }
        }
        result
    }

    fn process_agent_response(
        &mut self,
        body_bytes: &[u8],
        target: &Target,
        client_state: &mut ConfigClientState,
    ) -> anyhow::Result<Option<Vec<Arc<S::StoredFile>>>> {
        // Nothing changed
        if body_bytes.len() <= 3 {
            trace!("Requested remote config and got an empty reply");
            return Ok(None);
        }

        let response: ClientGetConfigsResponse = serde_json::from_slice(body_bytes)?;

        if response.config_status == ConfigStatus::Expired as i32 {
            debug!(
                "Agent served remote config from an expired cache for target {target:?}, \
                 reporting all configurations as removed"
            );
            if self.state.expire_unused_files {
                self.state.target_files_by_path.lock_or_panic().clear();
            }
            client_state.last_config_paths.clear();
            client_state.targets_version = 0;
            if let Some(application) = &mut client_state.application {
                application.refresh_required = true;
            }
            return Ok(Some(vec![]));
        }

        let decoded_targets =
            base64::engine::general_purpose::STANDARD.decode(response.targets.as_slice())?;
        let targets_list = TargetsList::try_parse(decoded_targets.as_slice())
            .map_err(|error| anyhow::Error::msg(error).context("Invalid targets metadata"))?;

        let root_version = response.roots.iter().try_fold(
            client_state.root_version,
            |max, cur| -> anyhow::Result<_> {
                let decoded_root =
                    base64::engine::general_purpose::STANDARD.decode(cur.as_slice())?;
                let root = Root::try_parse(decoded_root.as_slice())
                    .map_err(|error| anyhow::Error::msg(error).context("Invalid roots metadata"))?;
                Ok(std::cmp::max(max, root.signed.version))
            },
        )?;

        let opaque_backend_state = targets_list.signed.custom.opaque_backend_state.as_bytes();
        let update_in_place = self.file_storage.update_in_place();
        let acknowledge_on_receipt = self.file_storage.acknowledge_on_receipt();
        if update_in_place {
            client_state.root_version = root_version;
            client_state.opaque_backend_state = opaque_backend_state.to_vec();
        }

        debug!(
            "Received remote config of length {}, containing {:?} paths for target {:?}",
            body_bytes.len(),
            targets_list.signed.targets.keys().collect::<Vec<_>>(),
            target
        );

        let incoming_files: HashMap<_, _> = response
            .target_files
            .iter()
            .map(|f| (f.path.as_str(), f.raw.as_slice()))
            .collect();

        // This lock must be held continuously at least between the existence check
        // (target_files.get()) and the insertion later on. Makes more sense to just hold it
        // continuously
        let mut target_files = self.state.target_files_by_path.lock_or_panic();

        let mut config_paths: HashSet<RemoteConfigPath> = HashSet::new();
        let mut assignment_order = Vec::with_capacity(response.client_configs.len());
        for path in response.client_configs.iter() {
            match RemoteConfigPath::try_parse(path) {
                Ok(parsed) => {
                    if config_paths.insert(parsed.into()) {
                        assignment_order.push(path.as_str());
                    }
                }
                Err(e) => warn!("Failed parsing remote config path: {path} - {e:?}"),
            }
        }

        if update_in_place && self.state.expire_unused_files {
            target_files.retain(|k, _| config_paths.contains(k.as_ref()));
        }

        // Errors of individual files don't prevent applying the other files: they are reported to
        // the agent, and retried with the next response.
        let mut errors = vec![];
        let mut failed_paths = HashSet::new();
        let mut cached_reissues = HashMap::new();
        let mut replacements = HashMap::new();
        fn agent_hashes(
            hashes: std::collections::HashMap<&str, &str>,
        ) -> impl Iterator<Item = TargetFileHash> {
            hashes.into_iter().map(|(algorithm, hash)| TargetFileHash {
                algorithm: algorithm.to_owned(),
                hash: hash.to_owned(),
            })
        }
        for (path, target_file) in targets_list.signed.targets {
            fn hash_sha256(v: &[u8]) -> String {
                format!("{:x}", Sha256::digest(v))
            }
            fn hash_sha512(v: &[u8]) -> String {
                format!("{:x}", Sha512::digest(v))
            }
            let (hasher, hash) = if let Some(sha256) = target_file.hashes.get("sha256") {
                (hash_sha256 as fn(&[u8]) -> String, *sha256)
            } else if let Some(sha512) = target_file.hashes.get("sha512") {
                (hash_sha512 as fn(&[u8]) -> String, *sha512)
            } else {
                warn!("Found a target file without hashes at path {path}");
                continue;
            };
            let parsed_path = match RemoteConfigPath::try_parse(path) {
                Ok(parsed_path) => parsed_path,
                Err(e) => {
                    warn!("Failed parsing remote config path: {path} - {e:?}");
                    continue;
                }
            };
            let handle = if let Some(StoredTargetFile {
                hash: old_hash,
                handle,
                state,
                ..
            }) = target_files.get(&parsed_path)
            {
                if old_hash == hash {
                    if !acknowledge_on_receipt
                        && let Some(version) = target_file.try_parse_version()
                        && version != state.version
                    {
                        cached_reissues.insert(path, (version, target_file.hashes));
                    }
                    continue;
                }
                Some(handle.clone())
            } else {
                None
            };
            let Some(raw_file) = incoming_files.get(path) else {
                // If the file isn't there, it's not meant for us.
                continue;
            };
            let mut fail = |error: String| {
                warn!("{error}");
                errors.push(error);
                failed_paths.insert(path);
            };
            let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(raw_file) else {
                fail(format!("Failed base64 decoding config for path {path}"));
                continue;
            };
            let length = decoded.len() as i64;
            let target_length = i64::from(target_file.length);
            if length != target_length {
                fail(format!(
                    "Decoded length {length} did not match target length {target_length} for path {path}"
                ));
                continue;
            }
            let computed_hash = hasher(decoded.as_slice());
            if hash != computed_hash {
                fail(format!(
                    "Computed hash of file {computed_hash} did not match remote config targets \
                    file hash {hash} for path {path}"
                ));
                continue;
            }
            let Some(version) = target_file.try_parse_version() else {
                fail(format!(
                    "Failed parsing version from remote config path {path}"
                ));
                continue;
            };
            debug!("Fetched new remote config file at path {path} targeting {target:?}");

            let parsed_path: Arc<RemoteConfigPath> = Arc::new(parsed_path.into());
            let stored = match handle {
                // Only this fetcher's target uses the file: replace its contents.
                Some(handle) if self.state.expire_unused_files && update_in_place => self
                    .file_storage
                    .update(&handle, version, decoded)
                    .map(|()| handle),
                // With shared state, other targets may still list the previous version until
                // their own next fetch. Store the new version as a new file; the previous one
                // expires once no target holds it anymore.
                _ => self
                    .file_storage
                    .store(version, parsed_path.clone(), decoded),
            };
            let handle = match stored {
                Ok(handle) => handle,
                Err(e) => {
                    fail(format!("Failed storing remote config {path}: {e:#}"));
                    continue;
                }
            };
            let file = StoredTargetFile {
                hash: computed_hash,
                state: ConfigState {
                    id: parsed_path.config_id().to_string(),
                    version,
                    product: parsed_path.product().to_string(),
                    apply_state: if acknowledge_on_receipt { 2 } else { 1 },
                    apply_error: "".to_string(),
                },
                meta: TargetFileMeta {
                    path: path.to_string(),
                    length,
                    hashes: agent_hashes(target_file.hashes).collect(),
                },
                handle,
                expiring: false,
            };
            if update_in_place {
                target_files.insert(parsed_path, file);
            } else {
                replacements.insert(parsed_path, file);
            }
        }

        let mut configs = Vec::with_capacity(config_paths.len());
        let mut reissues = Vec::new();
        for path in assignment_order {
            let Some(config) = config_paths.get(path) else {
                continue;
            };
            let target_file = replacements.get(config).or_else(|| {
                target_files.get_mut(config).map(|file| {
                    if update_in_place {
                        file.expiring = false;
                    }
                    &*file
                })
            });
            if let Some(target_file) = target_file {
                if let Some((version, hashes)) = cached_reissues.remove(path) {
                    reissues.push((config, configs.len(), version, hashes));
                }
                configs.push(target_file.handle.clone());
            } else if !failed_paths.contains(config.as_str()) {
                anyhow::bail!("Found {config} in client_configs response, but it isn't stored.");
            }
        }

        if !update_in_place {
            if self.state.expire_unused_files {
                target_files.retain(|path, _| config_paths.contains(path.as_ref()));
            } else {
                for path in &config_paths {
                    if let Some(file) = target_files.get_mut(path) {
                        file.expiring = false;
                    }
                }
            }
            target_files.extend(replacements);
            client_state.root_version = root_version;
            client_state.opaque_backend_state = opaque_backend_state.to_vec();
        }

        for (path, index, version, hashes) in reissues {
            if let Some(file) = target_files.get_mut(path) {
                file.reissue(&self.file_storage, version, agent_hashes(hashes));
                configs[index] = file.handle.clone();
            }
        }

        if !errors.is_empty() {
            client_state.last_error = Some(bounded_processing_diagnostic(errors.join("\n")));
        }
        client_state.targets_version = targets_list.signed.version as u64;
        client_state.last_config_paths = config_paths;
        Ok(Some(configs))
    }

    /// Quite generic fetching implementation:
    ///  - runs a request against the Remote Config Server,
    ///  - validates the data,
    ///  - removes unused files
    ///  - checks if the files are already known,
    ///  - stores new files,
    ///  - returns all currently active files.
    ///
    /// It also makes sure that old files are dropped before new files are inserted.
    ///
    /// Returns None if nothing changed. Otherwise Some(active configs).
    pub async fn fetch_once(
        &mut self,
        runtime_id: &str,
        target: &Target,
        product_capabilities: &ConfigProductCapabilities,
        client_id: &str,
        client_state: &mut ConfigClientState,
    ) -> anyhow::Result<Option<Vec<Arc<S::StoredFile>>>> {
        let products = &product_capabilities.products;
        let confirmed = &client_state.confirmed_agent_products;
        let refresh_agent_assignment = matches!(self.mode, FetcherMode::Agent(_))
            && products != confirmed
            && (products.iter().any(|product| !confirmed.contains(product))
                || confirmed.iter().any(|product| !products.contains(product)));
        // The Agent checks the advertised version before it computes the matching assignment.
        let targets_version = match &mut client_state.application {
            Some(application) => {
                application.pending = None;
                application.refresh_required |= refresh_agent_assignment;
                if application.refresh_required {
                    0
                } else {
                    application.targets_version
                }
            }
            None if refresh_agent_assignment => 0,
            None => client_state.targets_version,
        };
        let config_req = self.build_config_request(
            runtime_id,
            target,
            product_capabilities,
            client_id,
            &*client_state,
            targets_version,
        );
        match &mut self.mode {
            FetcherMode::Agent(_) => {
                let result = self.fetch_agent(config_req, target, client_state).await;
                if refresh_agent_assignment && matches!(&result, Ok(Some(_))) {
                    client_state.confirmed_agent_products.clone_from(products);
                }
                result
            }
            #[cfg(feature = "agentless-custom-transport")]
            FetcherMode::Agentless(agentless_fetcher) => {
                #[allow(clippy::expect_used)]
                let client = config_req.client.expect(
                    "RC ConfigFetcher::build_config_request should always return a `Some` client",
                );

                let cache = agentless::TargetCache::new(&self.state, &self.file_storage);
                let res = match agentless_fetcher.fetch_config(client, &cache).await {
                    Ok(Some(response)) => response,
                    Ok(None) => {
                        client_state.last_error = None;
                        return Ok(None);
                    }
                    Err(e) => {
                        client_state.last_error =
                            Some(bounded_processing_diagnostic(format!("{e:#}")));
                        // Surface the recommended backoff to the consumer of
                        // `ConfigClientState::server_recommended_refresh_interval`
                        // so it waits before the next attempt. `None` means
                        // "no extra backoff, use the regular interval".
                        if let Some(backoff) = agentless_fetcher.next_backoff() {
                            client_state.refresh_interval = Some(backoff);
                        }
                        return Err(e);
                    }
                };

                client_state.root_version = res.root_version;
                client_state.targets_version = res.target_version;
                client_state.refresh_interval = Some(res.refresh_interval);
                if res.opaque_backend_state != client_state.opaque_backend_state {
                    client_state.opaque_backend_state = res.opaque_backend_state.clone();
                }
                client_state.last_error = None;

                let config_paths: HashSet<RemoteConfigPath> = res
                    .targets
                    .iter()
                    .map(|target_ref| target_ref.path.clone())
                    .collect();

                let configs = cache.lock().collect_handles(&res.targets)?;

                client_state.last_config_paths = config_paths;
                Ok(Some(configs))
            }
        }
    }
}

fn make_agent_configs_endpoint(endpoint: &Endpoint, preserve_path_prefix: bool) -> Endpoint {
    const CONFIG_PATH: &str = "/v0.7/config";
    let mut parts = endpoint.url.clone().into_parts();
    let prefix = endpoint.url.path().trim_end_matches('/');
    // The prefix comes from an already validated URI path.
    #[allow(clippy::unwrap_used)]
    let url = {
        parts.path_and_query = Some(
            if preserve_path_prefix
                && !prefix.is_empty()
                && matches!(endpoint.url.scheme_str(), Some("http" | "https"))
            {
                PathAndQuery::try_from(format!("{prefix}{CONFIG_PATH}")).unwrap()
            } else {
                PathAndQuery::from_static(CONFIG_PATH)
            },
        );
        http::Uri::from_parts(parts).unwrap()
    };
    Endpoint {
        url,
        // Nullify the api key since we talk only to the agent
        api_key: None,
        test_token: endpoint.test_token.clone(),
        ..*endpoint
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::fetch::test_server::RemoteConfigServer;
    use http::Response;
    use libdd_capabilities_impl::NativeCapabilities;
    use libdd_networking::http_common;
    use std::mem::transmute;
    use std::sync::LazyLock;

    #[test]
    fn agent_configs_endpoint_preserves_http_prefix() {
        for (base, expected) in [
            ("http://agent.example", "/v0.7/config"),
            ("http://agent.example/prefix", "/prefix/v0.7/config"),
            (
                "https://agent.example/prefix%2Ftenant/?unused=1",
                "/prefix%2Ftenant/v0.7/config",
            ),
            ("unix://socket/transport-path", "/v0.7/config"),
        ] {
            let endpoint = Endpoint {
                url: base.parse().unwrap(),
                ..Default::default()
            };
            let config_endpoint = make_agent_configs_endpoint(&endpoint, true);
            assert_eq!(config_endpoint.url.path_and_query().unwrap(), expected);
            assert_eq!(config_endpoint.url.authority(), endpoint.url.authority());
        }
    }

    #[test]
    fn existing_agent_fetchers_use_the_root_config_route() {
        for url in [
            "http://agent.example/v0.7/config",
            "https://agent.example/prefix/?unused=1",
            "unix://socket/transport-path",
        ] {
            let invariants = ConfigInvariants {
                language: "rust".into(),
                tracer_version: "1".into(),
                endpoint: Endpoint {
                    url: url.parse().unwrap(),
                    ..Default::default()
                },
                agentless: None,
            };
            let state = ConfigFetcherState::<(), _>::with_client(
                invariants,
                NativeCapabilities::new_periodic(),
            );
            assert_eq!(state.endpoint.url.path_and_query().unwrap(), "/v0.7/config");
        }
    }

    pub(crate) static PATH_FIRST: LazyLock<RemoteConfigPath> = LazyLock::new(|| {
        RemoteConfigPath::parse("employee/APM_TRACING/1234/config")
            .expect("PATH_FIRST is a valid remote config path")
    });

    pub(crate) static PATH_SECOND: LazyLock<RemoteConfigPath> = LazyLock::new(|| {
        RemoteConfigPath::parse("employee/APM_TRACING/9876/config")
            .expect("PATH_SECOND is a valid remote config path")
    });

    pub(crate) static DUMMY_TARGET: LazyLock<Arc<Target>> = LazyLock::new(|| {
        Arc::new(Target::new(
            "service".to_string(),
            "env".to_string(),
            "1.3.5".to_string(),
            vec![],
            vec![],
        ))
    });
    pub(crate) static DUMMY_TARGET_WITH_PROCESS_TAGS: LazyLock<Arc<Target>> = LazyLock::new(|| {
        Arc::new(Target::new(
            "service".to_string(),
            "env".to_string(),
            "1.3.5".to_string(),
            vec![],
            vec![
                "entrypoint.workdir:libdd-remote-config".to_string(),
                "entrypoint.type:script".to_string(),
            ],
        ))
    });

    static DUMMY_RUNTIME_ID: &str = "3b43524b-a70c-45dc-921d-34504e50c5eb";

    #[derive(Default)]
    pub struct Storage {
        pub files: Mutex<HashMap<Arc<RemoteConfigPath>, Arc<Mutex<DataStore>>>>,
    }

    pub struct PathStore {
        path: Arc<RemoteConfigPath>,
        storage: Arc<Storage>,
        pub data: Arc<Mutex<DataStore>>,
    }

    #[derive(Debug, Eq, PartialEq)]
    pub struct DataStore {
        pub version: u64,
        pub contents: String,
    }

    impl Drop for PathStore {
        fn drop(&mut self) {
            let mut files = self.storage.files.lock().unwrap();
            // A newer version of the path may have been stored while this one was alive.
            if files
                .get(&self.path)
                .is_some_and(|data| Arc::ptr_eq(data, &self.data))
            {
                files.remove(&self.path);
            }
        }
    }

    impl FileStorage for Arc<Storage> {
        type StoredFile = PathStore;

        fn store(
            &self,
            version: u64,
            path: Arc<RemoteConfigPath>,
            contents: Vec<u8>,
        ) -> anyhow::Result<Arc<Self::StoredFile>> {
            let data = Arc::new(Mutex::new(DataStore {
                version,
                contents: String::from_utf8(contents).unwrap(),
            }));
            // A previous version may still be alive, held by targets that haven't fetched
            // the new one yet; the map tracks the latest version of each path.
            self.files
                .lock()
                .unwrap()
                .insert(path.clone(), data.clone());
            Ok(Arc::new(PathStore {
                path: path.clone(),
                storage: self.clone(),
                data,
            }))
        }

        fn update(
            &self,
            file: &Arc<Self::StoredFile>,
            version: u64,
            contents: Vec<u8>,
        ) -> anyhow::Result<()> {
            *file.data.lock().unwrap() = DataStore {
                version,
                contents: String::from_utf8(contents).unwrap(),
            };
            Ok(())
        }
    }

    #[test]
    fn storage_works_through_a_trait_object() {
        let storage = Arc::new(Storage::default());
        let storage: &dyn FileStorage<StoredFile = PathStore> = &storage;
        let stored = storage
            .store(1, Arc::new(PATH_FIRST.clone()), b"initial".to_vec())
            .unwrap();
        storage.update(&stored, 2, b"updated".to_vec()).unwrap();
        assert_eq!(
            *stored.data.lock().unwrap(),
            DataStore {
                version: 2,
                contents: "updated".to_owned(),
            }
        );
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn test_inactive() {
        let server = RemoteConfigServer::spawn();
        let storage = Arc::new(Storage::default());
        let mut fetcher = ConfigFetcher::new(
            storage.clone(),
            Arc::new(ConfigFetcherState::with_client(
                server.dummy_options().invariants,
                NativeCapabilities::new_periodic(),
            )),
        )
        .await
        .unwrap();
        let mut opaque_state = ConfigClientState::default();

        let mut response = http_common::empty_response(Response::builder()).unwrap();
        *response.status_mut() = StatusCode::NOT_FOUND;
        *server.next_response.lock().unwrap() = Some(response);

        let fetched = fetcher
            .fetch_once(
                DUMMY_RUNTIME_ID,
                &DUMMY_TARGET,
                &server.dummy_product_capabilities(),
                "foo",
                &mut opaque_state,
            )
            .await
            .unwrap()
            .unwrap();

        assert!(fetched.is_empty());
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn test_expired_config_status_drops_all_configs() {
        let server = RemoteConfigServer::spawn();
        server.files.lock().unwrap().insert(
            PATH_FIRST.clone(),
            (vec![DUMMY_TARGET.clone()], 1, "v1".to_string()),
        );

        let storage = Arc::new(Storage::default());
        let mut fetcher = ConfigFetcher::new(
            storage.clone(),
            Arc::new(ConfigFetcherState::with_client(
                server.dummy_options().invariants,
                NativeCapabilities::new_periodic(),
            )),
        )
        .await
        .unwrap();
        let mut opaque_state = ConfigClientState::default();

        let capabilities = server.dummy_product_capabilities();

        // Each fetch is scoped so the returned handles are dropped, mirroring a consumer that
        // releases the previous generation of configs.
        {
            // The config applies normally while the agent is healthy.
            let fetched = fetcher
                .fetch_once(
                    DUMMY_RUNTIME_ID,
                    &DUMMY_TARGET,
                    &capabilities,
                    "foo",
                    &mut opaque_state,
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(fetched.len(), 1);
            assert_eq!(storage.files.lock().unwrap().len(), 1);
        }

        {
            // The agent starts serving from an expired cache: everything must be reported gone.
            *server.config_status.lock().unwrap() = ConfigStatus::Expired;
            let fetched = fetcher
                .fetch_once(
                    DUMMY_RUNTIME_ID,
                    &DUMMY_TARGET,
                    &capabilities,
                    "foo",
                    &mut opaque_state,
                )
                .await
                .unwrap()
                .unwrap();
            assert!(
                fetched.is_empty(),
                "expired configuration must be treated as removed"
            );
            assert!(
                storage.files.lock().unwrap().is_empty(),
                "expired configuration must be dropped from storage"
            );
        }

        {
            // The agent recovers: the configuration must be fetched and applied anew. It is no
            // longer advertised as cached or applied, so the agent re-sends its contents.
            *server.config_status.lock().unwrap() = ConfigStatus::Ok;
            let fetched = fetcher
                .fetch_once(
                    DUMMY_RUNTIME_ID,
                    &DUMMY_TARGET,
                    &capabilities,
                    "foo",
                    &mut opaque_state,
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(fetched.len(), 1);
            assert_eq!(fetched[0].data.lock().unwrap().contents, "v1");

            let req = server.last_request.lock().unwrap();
            let req = req.as_ref().unwrap();
            assert!(
                req.cached_target_files.is_empty(),
                "dropped configs must not be advertised as cached"
            );
            assert!(
                req.client
                    .as_ref()
                    .unwrap()
                    .state
                    .as_ref()
                    .unwrap()
                    .config_states
                    .is_empty(),
                "dropped configs must not be reported as applied"
            );
        }
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn test_fetch_cache() {
        let server = RemoteConfigServer::spawn();

        server.files.lock().unwrap().insert(
            PATH_FIRST.clone(),
            (vec![DUMMY_TARGET.clone()], 1, "v1".to_string()),
        );

        let storage = Arc::new(Storage::default());

        let invariants = ConfigInvariants {
            language: "php".to_string(),
            tracer_version: "1.2.3".to_string(),
            endpoint: server.endpoint.clone(),
            agentless: None,
        };
        let product_capabilities = ConfigProductCapabilities::new(
            vec![
                RemoteConfigProduct::ApmTracing,
                RemoteConfigProduct::AgentConfig,
            ],
            vec![RemoteConfigCapabilities::ApmTracingCustomTags],
        );

        let mut fetcher = ConfigFetcher::new(
            storage.clone(),
            Arc::new(ConfigFetcherState::with_client(
                invariants,
                NativeCapabilities::new_periodic(),
            )),
        )
        .await
        .unwrap();

        let mut opaque_state = ConfigClientState::default();

        {
            opaque_state.last_error = Some("test".to_string());
            let fetched = fetcher
                .fetch_once(
                    DUMMY_RUNTIME_ID,
                    &DUMMY_TARGET,
                    &product_capabilities,
                    "foo",
                    &mut opaque_state,
                )
                .await
                .unwrap()
                .unwrap();

            let req = server.last_request.lock().unwrap();

            let req = req.as_ref().unwrap();
            assert!(req.cached_target_files.is_empty());

            let client = req.client.as_ref().unwrap();
            assert_eq!(client.capabilities, &[128, 0]);
            assert_eq!(client.products, &["APM_TRACING", "AGENT_CONFIG"]);
            assert!(client.is_tracer);
            assert!(!client.is_agent);
            assert_eq!(client.id, "foo");

            let state = client.state.as_ref().unwrap();
            assert_eq!(state.error, "test");
            assert!(state.has_error);
            assert!(state.config_states.is_empty());
            assert!(state.backend_client_state.is_empty());

            let tracer = client.client_tracer.as_ref().unwrap();
            assert_eq!(tracer.service, DUMMY_TARGET.service);
            assert_eq!(tracer.env, DUMMY_TARGET.env);
            assert_eq!(tracer.app_version, DUMMY_TARGET.app_version);
            assert_eq!(tracer.runtime_id, DUMMY_RUNTIME_ID);
            assert_eq!(tracer.language, "php");
            assert_eq!(tracer.tracer_version, "1.2.3");

            assert_eq!(
                String::from_utf8_lossy(&opaque_state.opaque_backend_state),
                "some state"
            );
            assert_eq!(fetched.len(), 1);
            assert_eq!(storage.files.lock().unwrap().len(), 1);

            assert!(Arc::ptr_eq(
                &fetched[0].data,
                storage.files.lock().unwrap().get(&*PATH_FIRST).unwrap()
            ));
            assert_eq!(fetched[0].data.lock().unwrap().contents, "v1");
            assert_eq!(fetched[0].data.lock().unwrap().version, 1);
        }

        {
            let fetched = fetcher
                .fetch_once(
                    DUMMY_RUNTIME_ID,
                    &DUMMY_TARGET,
                    &product_capabilities,
                    "foo",
                    &mut opaque_state,
                )
                .await
                .unwrap();
            assert!(fetched.is_none()); // no change

            let req = server.last_request.lock().unwrap();
            let req = req.as_ref().unwrap();
            assert_eq!(req.cached_target_files.len(), 1);

            let client = req.client.as_ref().unwrap();
            assert_eq!(client.capabilities, &[128, 0]);
            assert_eq!(client.products, &["APM_TRACING", "AGENT_CONFIG"]);
            assert!(client.is_tracer);
            assert!(!client.is_agent);
            assert_eq!(client.id, "foo");

            let state = client.state.as_ref().unwrap();
            assert!(!state.has_error);
            assert!(!state.config_states.is_empty());
            assert!(!state.backend_client_state.is_empty());

            let cached = &req.cached_target_files[0];
            assert_eq!(cached.path, &*PATH_FIRST.to_string());
            assert_eq!(cached.length, 2);
            assert_eq!(cached.hashes.len(), 1);
        }

        server.files.lock().unwrap().insert(
            PATH_FIRST.clone(),
            (vec![DUMMY_TARGET.clone()], 2, "v2".to_string()),
        );
        server.files.lock().unwrap().insert(
            PATH_SECOND.clone(),
            (vec![DUMMY_TARGET.clone()], 1, "X".to_string()),
        );

        {
            let fetched = fetcher
                .fetch_once(
                    DUMMY_RUNTIME_ID,
                    &DUMMY_TARGET,
                    &product_capabilities,
                    "foo",
                    &mut opaque_state,
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(fetched.len(), 2);
            assert_eq!(storage.files.lock().unwrap().len(), 2);

            let (first, second) = if fetched[0].data.lock().unwrap().version == 2 {
                (0, 1)
            } else {
                (1, 0)
            };

            assert!(Arc::ptr_eq(
                &fetched[first].data,
                storage.files.lock().unwrap().get(&*PATH_FIRST).unwrap()
            ));
            assert_eq!(fetched[first].data.lock().unwrap().contents, "v2");
            assert_eq!(fetched[first].data.lock().unwrap().version, 2);

            assert!(Arc::ptr_eq(
                &fetched[second].data,
                storage.files.lock().unwrap().get(&*PATH_SECOND).unwrap()
            ));
            assert_eq!(fetched[second].data.lock().unwrap().contents, "X");
            assert_eq!(fetched[second].data.lock().unwrap().version, 1);
        }

        {
            let fetched = fetcher
                .fetch_once(
                    DUMMY_RUNTIME_ID,
                    &DUMMY_TARGET,
                    &product_capabilities,
                    "foo",
                    &mut opaque_state,
                )
                .await
                .unwrap();
            assert!(fetched.is_none()); // no change
        }

        server.files.lock().unwrap().remove(&*PATH_FIRST);

        {
            let fetched = fetcher
                .fetch_once(
                    DUMMY_RUNTIME_ID,
                    &DUMMY_TARGET,
                    &product_capabilities,
                    "foo",
                    &mut opaque_state,
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(fetched.len(), 1);
            assert_eq!(storage.files.lock().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn test_extra_services_forwarded_in_client_tracer() {
        let server: Arc<RemoteConfigServer> = RemoteConfigServer::spawn();
        server.files.lock().unwrap().insert(
            PATH_FIRST.clone(),
            (vec![DUMMY_TARGET.clone()], 1, "v1".to_string()),
        );

        let storage = Arc::new(Storage::default());
        let mut fetcher = ConfigFetcher::new(
            storage,
            Arc::new(ConfigFetcherState::with_client(
                server.dummy_options().invariants,
                NativeCapabilities::new_periodic(),
            )),
        )
        .await
        .unwrap();

        let mut opaque_state = ConfigClientState::default();

        // Default: nothing set, agent receives an empty list.
        fetcher
            .fetch_once(
                DUMMY_RUNTIME_ID,
                &DUMMY_TARGET,
                &server.dummy_product_capabilities(),
                "foo",
                &mut opaque_state,
            )
            .await
            .unwrap();
        {
            let req = server.last_request.lock().unwrap();
            let tracer = req
                .as_ref()
                .unwrap()
                .client
                .as_ref()
                .unwrap()
                .client_tracer
                .as_ref()
                .unwrap();
            assert!(tracer.extra_services.is_empty());
        }

        // After set_extra_services, the next poll forwards them to the agent.
        opaque_state.set_extra_services(vec!["svc-a".to_string(), "svc-b".to_string()]);
        fetcher
            .fetch_once(
                DUMMY_RUNTIME_ID,
                &DUMMY_TARGET,
                &server.dummy_product_capabilities(),
                "foo",
                &mut opaque_state,
            )
            .await
            .unwrap();
        {
            let req = server.last_request.lock().unwrap();
            let tracer = req
                .as_ref()
                .unwrap()
                .client
                .as_ref()
                .unwrap()
                .client_tracer
                .as_ref()
                .unwrap();
            assert_eq!(tracer.extra_services, &["svc-a", "svc-b"]);
        }

        // Replace-semantics: a subsequent set fully overrides the previous list.
        opaque_state.set_extra_services(vec!["svc-c".to_string()]);
        fetcher
            .fetch_once(
                DUMMY_RUNTIME_ID,
                &DUMMY_TARGET,
                &server.dummy_product_capabilities(),
                "foo",
                &mut opaque_state,
            )
            .await
            .unwrap();
        {
            let req = server.last_request.lock().unwrap();
            let tracer = req
                .as_ref()
                .unwrap()
                .client
                .as_ref()
                .unwrap()
                .client_tracer
                .as_ref()
                .unwrap();
            assert_eq!(tracer.extra_services, &["svc-c"]);
        }
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn test_process_tags_forwarded_in_client_tracer() {
        let server: Arc<RemoteConfigServer> = RemoteConfigServer::spawn();
        server.files.lock().unwrap().insert(
            PATH_FIRST.clone(),
            (
                vec![DUMMY_TARGET_WITH_PROCESS_TAGS.clone()],
                1,
                "v1".to_string(),
            ),
        );

        let storage = Arc::new(Storage::default());
        let mut fetcher = ConfigFetcher::new(
            storage,
            Arc::new(ConfigFetcherState::with_client(
                server.dummy_options().invariants,
                NativeCapabilities::new_periodic(),
            )),
        )
        .await
        .unwrap();

        let mut opaque_state = ConfigClientState::default();

        let fetched = fetcher
            .fetch_once(
                DUMMY_RUNTIME_ID,
                &DUMMY_TARGET_WITH_PROCESS_TAGS,
                &server.dummy_product_capabilities(),
                "foo",
                &mut opaque_state,
            )
            .await
            .unwrap()
            .unwrap();

        assert_eq!(fetched.len(), 1);

        let req = server.last_request.lock().unwrap();
        let req = req.as_ref().unwrap();
        let tracer = req.client.as_ref().unwrap().client_tracer.as_ref().unwrap();
        assert_eq!(
            tracer.process_tags,
            &[
                "entrypoint.workdir:libdd-remote-config",
                "entrypoint.type:script"
            ]
        );
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_capability_encoding() {
        let state = ConfigProductCapabilities::new(vec![], unsafe {
            vec![
                transmute::<u32, RemoteConfigCapabilities>(1u32),
                transmute::<u32, RemoteConfigCapabilities>(24u32),
                transmute::<u32, RemoteConfigCapabilities>(31u32),
            ]
        });
        assert_eq!(state.encoded_capabilities.len(), 4);
        assert_eq!(
            state.encoded_capabilities,
            (2u32 | (1 << 24) | (1 << 31)).to_be_bytes()
        );
    }

    #[test]
    fn test_dependent_flag_capability_encoding() {
        let legacy = ConfigProductCapabilities::new(
            vec![RemoteConfigProduct::FfeFlags],
            vec![RemoteConfigCapabilities::FfeFlagConfigurationRules],
        );
        assert_eq!(legacy.encoded_capabilities, [0x40, 0, 0, 0, 0, 0]);

        let capable = ConfigProductCapabilities::new(
            vec![RemoteConfigProduct::FfeFlags],
            vec![
                RemoteConfigCapabilities::FfeFlagConfigurationRules,
                RemoteConfigCapabilities::FfeFlagDependentFlagVariantKeyV1,
            ],
        );
        assert_eq!(capable.encoded_capabilities, [0x04, 0x40, 0, 0, 0, 0, 0]);
        assert_eq!(
            serde_json::to_string(&RemoteConfigCapabilities::FfeFlagDependentFlagVariantKeyV1)
                .unwrap(),
            r#""FFE_FLAG_DEPENDENT_FLAG_VARIANT_KEY_V1""#,
        );
    }
}
