// Unless explicitly stated otherwise all files in this repository are licensed under the Apache
// License Version 2.0. This product includes software developed at Datadog (https://www.datadoghq.com/). Copyright 2021-Present Datadog, Inc.

mod limiter_handoff;
mod live_debugging_limiter;
#[cfg(all(test, feature = "tracing"))]
mod log_capture;
pub(crate) mod publication;
use limiter_handoff::LimiterHandoff;
use live_debugging_limiter::{LiveDebuggingLimiters, VersionLimiter};
pub use publication::CdnRegistration;
use publication::{PublicationStore, publish_directory};

use crate::service::{DynamicInstrumentationConfigState, InstanceId};
use crate::shm_path::keyed_shm_path;
use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use libdd_capabilities_impl::{HttpClientCapability, NativeCapabilities};
use libdd_ipc::one_way_shared_memory::{OneWayShmReader, OneWayShmWriter, open_named_shm};
use libdd_ipc::platform::{FileBackedHandle, NamedShmHandle};
use libdd_ipc::rate_limiter::{ShmLimiter, ShmLimiterMemory};
use libdd_live_debugger::LiveDebuggingData;
use libdd_remote_config::config::dynamic::{Configs, parse_json};
use libdd_remote_config::fetch::{
    ConfigInvariants, FileRefcountData, FileStorage, MultiTargetFetcher, MultiTargetHandlers,
    MultiTargetStats, NotifyTarget, ProductCapabilities, RefcountedFile,
};
use libdd_remote_config::{
    ParserRegistry, RemoteConfigPath, RemoteConfigProduct, RemoteConfigValue, Target,
    default_registry,
};
use libdd_types::{MutexExt, tag::Tag};
use priority_queue::PriorityQueue;
use sha2::{Digest, Sha224};
use std::cmp::Reverse;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::default::Default;
use std::ffi::{CStr, CString};
use std::io;
#[cfg(windows)]
use std::io::Write;
use std::marker::PhantomData;
use std::str::FromStr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;
use tracing::{debug, error, trace, warn};

pub struct RemoteConfigWriter {
    writer: OneWayShmWriter<NamedShmHandle>,
    /// The state of dynamic instrumentation as per apm_config.
    /// We have to do some config merging with the actual config on the extension side here, as we
    /// may not do so on the extension side, due to the lifetime mismatch of both sides. (PHP
    /// request times may be in millisecond range, far too short for the extension to react and
    /// propagate information about the config.) We also make use of the fact that the multitarget
    /// fetcher only applies changes to the fetched config when any runtime is active, avoiding
    /// unnecessary flips of the products.
    dynamic_instrumentation: Option<bool>,
}
pub struct RemoteConfigReader(OneWayShmReader<NamedShmHandle, CString>);

/// Identifies a sidecar RC publication independently of its server configuration.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct RemoteConfigInvariants {
    /// Local namespace for a selected configuration source; never sent to the RC service.
    pub publication_scope: Option<String>,
    pub config: ConfigInvariants,
}

impl From<ConfigInvariants> for RemoteConfigInvariants {
    fn from(config: ConfigInvariants) -> Self {
        Self {
            publication_scope: None,
            config,
        }
    }
}

/// Function to dump the invariants and target, and the corresponding path.
/// This is useful for debugging purposes.
///
/// # Safety
/// Pointers should be valid and non-null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn debug_dump_inv_tar(
    id: *const RemoteConfigInvariants,
    target: *const Arc<Target>,
) {
    unsafe {
        let id = &*id;
        let target = &*target;
        debug!("ConfigInvariants: {:#?}", id);
        debug!("Target: {:#?}", target);
        debug!(
            "Shared memory path: {:?}",
            path_for_remote_config(id, target)
        );
    }
}

type InProcNotifyFn = extern "C" fn(*const RemoteConfigInvariants, *const Arc<Target>);
static mut IN_PROC_NOTIFY_FUN: Option<InProcNotifyFn> = None;

/// # Safety
/// This function modifies a global without synchronization.
/// It is designed to be called by the main thread before other threads are spawned.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_set_rc_notify_fn(notify_fn: Option<InProcNotifyFn>) {
    unsafe {
        IN_PROC_NOTIFY_FUN = notify_fn;
    }
}

pub fn path_for_remote_config(id: &RemoteConfigInvariants, target: &Arc<Target>) -> CString {
    match &id.publication_scope {
        None => keyed_shm_path("ddrc", &(&id.config, target)),
        Some(_) => keyed_shm_path("ddrc", &("scoped", id, target)),
    }
}

impl RemoteConfigReader {
    pub fn new(id: &RemoteConfigInvariants, target: &Arc<Target>) -> RemoteConfigReader {
        let path = path_for_remote_config(id, target);
        RemoteConfigReader(OneWayShmReader::new_with_opener(
            open_named_shm(&path).ok(),
            path,
            |path| open_named_shm(path).ok(),
        ))
    }

    pub fn from_path(path: &CStr) -> Self {
        #[allow(clippy::unwrap_used)]
        RemoteConfigReader(OneWayShmReader::new_with_opener(
            open_named_shm(path).ok(),
            CString::new(path.to_bytes()).unwrap(),
            |path| open_named_shm(path).ok(),
        ))
    }

    pub fn get_path(&self) -> &CStr {
        &self.0.extra
    }

    pub fn read(&mut self) -> (bool, &[u8]) {
        self.0.read()
    }

    fn reconnect(&mut self, path: CString) {
        if self.0.extra != path {
            self.0.reconnect(&path);
            self.0.extra = path;
        }
    }

    /// See [`OneWayShmReader::take_replaced`].
    pub fn take_replaced(&mut self) -> bool {
        self.0.take_replaced()
    }
}

impl RemoteConfigWriter {
    pub fn new(
        id: &RemoteConfigInvariants,
        target: &Arc<Target>,
    ) -> io::Result<RemoteConfigWriter> {
        Ok(RemoteConfigWriter {
            writer: OneWayShmWriter::<NamedShmHandle>::new(path_for_remote_config(id, target))?,
            dynamic_instrumentation: None,
        })
    }

    /// Returns `false` if the segment could not be grown to hold `contents`, in which case
    /// nothing was published and the previous payload stays current.
    pub fn write(&self, contents: &[u8]) -> bool {
        self.writer.write(contents)
    }

    pub fn current_generation(&self) -> u64 {
        self.writer.current_generation()
    }
}

#[derive(Default)]
struct TargetInfo {
    preferred_dynamic_instrumentation: u32,
    allowed_dynamic_instrumentation: u32,
}

#[derive(Clone)]
struct ConfigFileStorage<N: NotifyTarget + 'static> {
    invariants: RemoteConfigInvariants,
    limiter: Option<Arc<Mutex<ShmLimiterMemory<()>>>>,
    /// All writers
    writers: Arc<Mutex<HashMap<Arc<Target>, RemoteConfigWriter>>>,
    targets: Arc<Mutex<HashMap<Arc<Target>, TargetInfo>>>,
    #[allow(clippy::type_complexity)]
    on_dead: Arc<Mutex<Option<Box<dyn Fn() + Sync + Send>>>>,
    publications: PublicationStore,
    live_debugging_limiters: LiveDebuggingLimiters,
    _phantom: PhantomData<N>,
}

struct StoredShmFile {
    /// The stored config version, whose handle and rate limiter slot are replaced together.
    contents: Mutex<StoredContents>,
    refcount: FileRefcountData,
}

/// A config version stored in shared memory.
struct StoredContents {
    handle: Option<NamedShmHandle>, // just an option to use the handle under lock
    /// The rate limiter slot of a live debugging config, absent for other products and while no
    /// slot could be allocated.
    limiter: Option<Arc<VersionLimiter>>,
}

impl StoredShmFile {
    /// Append the directory entry of the stored version: its shared-memory path, its rate limiter
    /// slot index, or 0 without a slot, and its config path.
    fn write_directory_entry(&self, directory: &mut Vec<u8>) {
        let contents = self.contents.lock_or_panic();
        // SAFETY: no concurrent unlink() on this handle.
        #[allow(clippy::unwrap_used)]
        let shm_path = unsafe { contents.handle.as_ref().unwrap().get_path() };
        directory.extend_from_slice(shm_path);
        directory.push(b':');
        if let Some(limiter) = &contents.limiter {
            directory.extend_from_slice(limiter.limiter().index().to_string().as_bytes());
        } else {
            directory.push(b'0');
        }
        directory.push(b':');
        directory.extend_from_slice(
            BASE64_URL_SAFE_NO_PAD
                .encode(self.refcount.path.to_string())
                .as_bytes(),
        );
        directory.push(b'\n');
    }
}

impl RefcountedFile for StoredShmFile {
    fn refcount(&self) -> &FileRefcountData {
        &self.refcount
    }
}

impl<N: NotifyTarget + 'static> ConfigFileStorage<N> {
    /// Allocate a rate limiter slot for the live debugging config at `path`.
    ///
    /// No slot is returned when the segment could not be created, which is already reported where
    /// it happened, or when no slot is available right now, which is logged with
    /// `unavailable_consequence`.
    fn alloc_live_debugging_limiter(
        &self,
        path: &RemoteConfigPath,
        unavailable_consequence: &str,
    ) -> Option<ShmLimiter<()>> {
        let limiter = self.limiter.as_ref()?;
        let allocated = limiter.lock_or_panic().alloc();
        if allocated.is_none() {
            warn!(
                "No rate limiter slot available for live debugging config {path}; \
                 {unavailable_consequence}"
            );
        }
        allocated
    }

    /// Store a version of the config at `path` in shared memory, with a rate limiter slot for a
    /// live debugging config.
    fn store_contents(
        &self,
        version: u64,
        path: &Arc<RemoteConfigPath>,
        contents: Vec<u8>,
    ) -> anyhow::Result<StoredContents> {
        let is_live_debugging = path.product() == RemoteConfigProduct::LiveDebugging;
        let snapshot_rate = is_live_debugging
            .then(|| live_debugging_limiter::snapshot_rate(path, &contents))
            .flatten();
        let handle = store_shm(version, path, contents)?;
        let limiter = if is_live_debugging {
            self.live_debugging_limiters.limiter_for_version(
                path,
                version,
                snapshot_rate,
                |consequence| self.alloc_live_debugging_limiter(path, consequence),
            )
        } else {
            None
        };
        Ok(StoredContents {
            handle: Some(handle),
            limiter,
        })
    }
}

impl<N: NotifyTarget + 'static> FileStorage for ConfigFileStorage<N> {
    type StoredFile = StoredShmFile;

    fn store(
        &self,
        version: u64,
        path: Arc<RemoteConfigPath>,
        file: Vec<u8>,
    ) -> anyhow::Result<Arc<StoredShmFile>> {
        Ok(Arc::new(StoredShmFile {
            contents: Mutex::new(self.store_contents(version, &path, file)?),
            refcount: FileRefcountData::new(version, path),
        }))
    }

    fn update(
        &self,
        file: &Arc<Self::StoredFile>,
        version: u64,
        contents: Vec<u8>,
    ) -> anyhow::Result<()> {
        let stored = self.store_contents(version, &file.refcount.path, contents)?;
        *file.contents.lock_or_panic() = stored;
        Ok(())
    }
}

fn store_shm(
    version: u64,
    path: &RemoteConfigPath,
    file: Vec<u8>,
) -> anyhow::Result<NamedShmHandle> {
    let name = format!("ddrc{}-{}", crate::shm_namespace(), version,);
    // as much signal as possible to be collision free
    let hashed_path = BASE64_URL_SAFE_NO_PAD.encode(Sha224::digest(path.to_string()));
    #[cfg(target_os = "macos")]
    let sliced_path = &hashed_path[..30usize.saturating_sub(name.len()).min(hashed_path.len())];
    #[cfg(not(target_os = "macos"))]
    let sliced_path = &hashed_path;
    let name = format!("/{name}-{sliced_path}");
    let len = file.len();
    #[cfg(windows)]
    let len = len + 4;
    let mut handle = NamedShmHandle::create(CString::new(name)?, len)?.map()?;

    #[allow(unused_mut)]
    let mut target_slice = handle.as_slice_mut();
    #[cfg(windows)]
    {
        target_slice.write_all(&(file.len() as u32).to_ne_bytes())?;
    }
    target_slice.copy_from_slice(file.as_slice());

    Ok(handle.into())
}

fn dynamic_instrumentation_is_enabled(apm_config: Option<bool>, info: &TargetInfo) -> bool {
    match apm_config {
        Some(true) => {
            info.allowed_dynamic_instrumentation > 0 || info.preferred_dynamic_instrumentation > 0
        }
        None => info.preferred_dynamic_instrumentation > 0,
        Some(false) => false,
    }
}

impl<N: NotifyTarget + 'static> MultiTargetHandlers<N, Self, NativeCapabilities>
    for ConfigFileStorage<N>
{
    fn fetched(
        &self,
        fetcher: &Arc<MultiTargetFetcher<N, Self, NativeCapabilities>>,
        runtime_id: &Arc<String>,
        target: &Arc<Target>,
        files: &[Arc<StoredShmFile>],
    ) -> bool {
        let mut writers = self.writers.lock_or_panic();
        let writer = match writers.entry(target.clone()) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => e.insert(match RemoteConfigWriter::new(&self.invariants, target) {
                Ok(w) => w,
                Err(e) => {
                    let msg = format!("Failed acquiring a remote config shm writer: {e:?}");
                    error!(msg);
                    return false;
                }
            }),
        };

        let old_dynamic_instrumentation = writer.dynamic_instrumentation.take();

        let mut serialized = vec![];
        serialized.extend_from_slice(runtime_id.as_bytes());
        serialized.push(b'\n');
        for file in files.iter() {
            file.write_directory_entry(&mut serialized);

            if file.refcount.path.product() == RemoteConfigProduct::ApmTracing {
                let mut contents = file.contents.lock_or_panic();
                let handle = &mut contents.handle;
                #[allow(clippy::unwrap_used)]
                let shm = handle.take().unwrap();
                #[allow(clippy::unwrap_used)]
                // if mapping our own memory fails, it's already broken
                let mapped = shm.map().unwrap();
                if let Ok(config) = parse_json(mapped.as_slice()) {
                    let configs: Vec<Configs> = config.lib_config.into();
                    for config in configs {
                        if let Configs::DynamicInstrumentationEnabled(enabled) = config {
                            writer.dynamic_instrumentation = Some(enabled);
                        }
                    }
                }
                *handle = Some(mapped.into());
            }
        }

        if old_dynamic_instrumentation != writer.dynamic_instrumentation
            && let Some(info) = self.targets.lock_or_panic().get(target)
        {
            let was_enabled = dynamic_instrumentation_is_enabled(old_dynamic_instrumentation, info);
            let now_enabled =
                dynamic_instrumentation_is_enabled(writer.dynamic_instrumentation, info);
            if was_enabled && !now_enabled {
                fetcher.unforce_product(target, RemoteConfigProduct::LiveDebugging);
            } else if !was_enabled && now_enabled {
                fetcher.force_product(target, RemoteConfigProduct::LiveDebugging);
            }
        }

        self.publications
            .agent_changed(&self.invariants.config, target, &serialized, files);
        if publish_directory(writer, &self.invariants, target, &serialized).unwrap_or_else(
            |error| {
                warn!("Could not publish remote configuration: {error}");
                false
            },
        ) {
            debug!(
                "Active configuration files are: {}",
                String::from_utf8_lossy(&serialized)
            );

            true
        } else {
            false
        }
    }

    fn expired(&self, target: &Arc<Target>) {
        self.publications
            .expire_agent(&self.invariants.config, target);
        if let Some(writer) = self.writers.lock_or_panic().remove(target) {
            // clear to signal it's no longer being fetched
            writer.write(&[]);
        }
    }

    fn dead(&self) {
        #[allow(clippy::expect_used)]
        self.on_dead
            .lock_or_panic()
            .as_ref()
            .expect("The MultiTargetHandler must not be used anymore once on_dead is called")(
        );
    }
}

pub struct ShmRemoteConfigsGuard<N: NotifyTarget + 'static> {
    target: Arc<Target>,
    runtime_id: String,
    session_id: String,
    remote_configs: ShmRemoteConfigs<N>,
    dynamic_instrumentation_state: DynamicInstrumentationConfigState,
}

impl<N: NotifyTarget + 'static> Drop for ShmRemoteConfigsGuard<N> {
    fn drop(&mut self) {
        let fetcher = &self.remote_configs.0;
        fetcher.delete_runtime(&self.runtime_id, &self.session_id, &self.target);
        if fetcher.invariants().endpoint.test_token().is_some() && fetcher.active_runtimes() == 0 {
            self.remote_configs.shutdown()
        }

        if self.dynamic_instrumentation_state != DynamicInstrumentationConfigState::Disabled {
            let writers = fetcher.storage.storage.writers.lock_or_panic();
            if let Entry::Occupied(mut entry) = fetcher
                .storage
                .storage
                .targets
                .lock_or_panic()
                .entry(self.target.clone())
            {
                let remove = {
                    let info = entry.get_mut();
                    let apm_config_dynamic_instrumentation = writers
                        .get(&self.target)
                        .and_then(|c| c.dynamic_instrumentation);
                    let mut freshly_disabled = false;
                    if self.dynamic_instrumentation_state
                        == DynamicInstrumentationConfigState::Enabled
                    {
                        info.preferred_dynamic_instrumentation -= 1;
                        freshly_disabled = apm_config_dynamic_instrumentation.is_none()
                            && info.preferred_dynamic_instrumentation == 0;
                    } else {
                        info.allowed_dynamic_instrumentation -= 1;
                    }
                    let remove = info.preferred_dynamic_instrumentation == 0
                        && info.allowed_dynamic_instrumentation == 0;
                    if remove && apm_config_dynamic_instrumentation.is_some() {
                        freshly_disabled = true;
                    }
                    if Some(false) != apm_config_dynamic_instrumentation && freshly_disabled {
                        fetcher.unforce_product(&self.target, RemoteConfigProduct::LiveDebugging);
                    }
                    remove
                };
                if remove {
                    entry.remove();
                }
            }
        }
    }
}

#[derive(Clone)]
pub struct ShmRemoteConfigs<N: NotifyTarget + 'static>(
    Arc<MultiTargetFetcher<N, ConfigFileStorage<N>, NativeCapabilities>>,
);

// we collect services per env, so that we always query, for each runtime + env, all the services
// adding runtimes increases amount of services, removing services after a while

// one request per (runtime_id, RemoteConfigIdentifier) tuple: extra_services are all services
// pertaining to that env refcounting RemoteConfigIdentifier tuples by their unique runtime_id

impl<N: NotifyTarget + 'static> ShmRemoteConfigs<N> {
    /// The on_dead arg will be called when a fetcher has no active runtimes.
    /// Beware: This function may be called at any time, e.g. another thread might be attempting to
    /// call add_runtime() right when no other runtime was left. Be careful with the locking here.
    /// Will not be called multiple times, unless this specific case was encountered.
    pub fn new(
        invariants: ConfigInvariants,
        on_dead: Box<dyn Fn() + Sync + Send>,
        interval: Duration,
        limiter: Option<Arc<Mutex<ShmLimiterMemory<()>>>>,
    ) -> Self {
        Self::with_publications(
            invariants,
            on_dead,
            interval,
            limiter,
            PublicationStore::default(),
        )
    }

    pub(crate) fn with_publications(
        invariants: ConfigInvariants,
        on_dead: Box<dyn Fn() + Sync + Send>,
        interval: Duration,
        limiter: Option<Arc<Mutex<ShmLimiterMemory<()>>>>,
        publications: PublicationStore,
    ) -> Self {
        let storage = ConfigFileStorage {
            invariants: invariants.clone().into(),
            limiter,
            writers: Default::default(),
            targets: Arc::new(Mutex::new(Default::default())),
            on_dead: Arc::new(Mutex::new(Some(on_dead))),
            publications,
            live_debugging_limiters: LiveDebuggingLimiters::default(),
            _phantom: Default::default(),
        };
        let fetcher =
            MultiTargetFetcher::new(storage, invariants, NativeCapabilities::new_periodic());
        fetcher
            .remote_config_interval
            .store(interval.as_nanos() as u64, Ordering::Relaxed);
        ShmRemoteConfigs(fetcher)
    }

    pub fn is_dead(&self) -> bool {
        self.0.is_dead()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_runtime(
        &self,
        instance_id: InstanceId,
        remote_config_generation: u64,
        notify_target: N,
        env: String,
        service: String,
        app_version: String,
        tags: Vec<Tag>,
        product_capabilities: ProductCapabilities,
        dynamic_instrumentation_state: DynamicInstrumentationConfigState,
        process_tags: Vec<Tag>,
    ) -> ShmRemoteConfigsGuard<N> {
        let target = Arc::new(Target::new(
            service,
            env,
            app_version,
            tags.iter().map(|t| t.to_string()).collect(),
            process_tags.iter().map(|t| t.to_string()).collect(),
        ));
        self.0.add_runtime(
            instance_id.session_id.clone(),
            instance_id.runtime_id.clone(),
            notify_target.clone(),
            &target,
            product_capabilities,
        );

        let writers = self.0.storage.storage.writers.lock_or_panic();
        if let Some(writer) = writers.get(&target)
            && writer.current_generation() > remote_config_generation
        {
            debug!(
                "Notify {:?} about newer remote config changes existing",
                notify_target
            );
            notify_target.notify();
        }
        if dynamic_instrumentation_state != DynamicInstrumentationConfigState::Disabled {
            let mut targets = self.0.storage.storage.targets.lock_or_panic();
            let info = targets
                .entry(target.clone())
                .or_insert(TargetInfo::default());
            if dynamic_instrumentation_state == DynamicInstrumentationConfigState::Enabled {
                info.preferred_dynamic_instrumentation += 1;
            } else {
                info.allowed_dynamic_instrumentation += 1;
            }
            let apm_config_dynamic_instrumentation =
                writers.get(&target).and_then(|c| c.dynamic_instrumentation);
            if Some(false) != apm_config_dynamic_instrumentation {
                let freshly_enabled = if apm_config_dynamic_instrumentation.is_none() {
                    info.preferred_dynamic_instrumentation == 1
                } else {
                    (info.preferred_dynamic_instrumentation == 0
                        && info.allowed_dynamic_instrumentation == 1)
                        || (info.preferred_dynamic_instrumentation == 1
                            && info.allowed_dynamic_instrumentation == 0)
                };
                if freshly_enabled {
                    self.0
                        .force_product(&target, RemoteConfigProduct::LiveDebugging);
                }
            }
        }

        ShmRemoteConfigsGuard {
            target,
            runtime_id: instance_id.runtime_id,
            session_id: instance_id.session_id,
            remote_configs: self.clone(),
            dynamic_instrumentation_state,
        }
    }

    pub fn shutdown(&self) {
        self.0.shutdown();
    }

    pub fn stats(&self) -> MultiTargetStats {
        self.0.stats()
    }
}

fn read_config(path: &str, registry: &ParserRegistry) -> anyhow::Result<(RemoteConfigValue, u32)> {
    if let [shm_path, limiter, rc_path] = &path.split(':').collect::<Vec<_>>()[..] {
        let mapped = NamedShmHandle::open(&CString::new(*shm_path)?)?.map()?;
        let rc_path = String::from_utf8(BASE64_URL_SAFE_NO_PAD.decode(rc_path)?)?;
        let data = mapped.as_slice();
        #[cfg(windows)]
        let data = &data[4..(4 + u32::from_ne_bytes((&data[0..4]).try_into()?) as usize)];
        Ok((
            RemoteConfigValue::try_parse(&rc_path, data, registry)?,
            u32::from_str(limiter)?,
        ))
    } else {
        anyhow::bail!(
            "could not read config; {} does not have exactly one colon",
            path
        );
    }
}

/// Manages configs.
/// Returns changes to configurations.
/// Switching targets is supported; Remove and Add operations will be yielded upon the next
/// fetch_update() call according to the difference.
/// It is guaranteed that no two configurations sharing the same RemoteConfigPath are applied at
/// once. They will always be Remove()d first, then Add()ed again upon update.
pub struct RemoteConfigManager {
    invariants: RemoteConfigInvariants,
    registry: Arc<ParserRegistry>,
    active_target: Option<Arc<Target>>,
    pub active_reader: Option<RemoteConfigReader>,
    encountered_targets: HashMap<Arc<Target>, (RemoteConfigReader, Vec<String>)>,
    unexpired_targets: PriorityQueue<Arc<Target>, Reverse<Instant>>,
    active_configs: HashMap<String, RemoteConfigPath>,
    last_read_configs: Vec<String>,
    check_configs: Vec<String>,
    /// Reapply every config after replacement: unchanged limiter indices refer to a new arena.
    reapply_all: bool,
    pub current_runtime_id: String,
    /// The rate limiter debt handoff between the applied revisions of
    /// each live debugging config.
    limiter_handoff: LimiterHandoff,
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum RemoteConfigUpdate {
    None,
    Add {
        value: RemoteConfigValue,
        limiter_index: u32,
    },
    Remove(RemoteConfigPath),
}

impl RemoteConfigManager {
    pub fn new(invariants: impl Into<RemoteConfigInvariants>) -> RemoteConfigManager {
        #[allow(clippy::expect_used)]
        let registry = default_registry()
            .with::<LiveDebuggingData>()
            .expect("RemoteConfigManager::new: LiveDebugger is distinct from default products");
        Self::new_with_registry(invariants, Arc::new(registry))
    }

    pub fn new_with_registry(
        invariants: impl Into<RemoteConfigInvariants>,
        registry: Arc<ParserRegistry>,
    ) -> RemoteConfigManager {
        Self::new_with_probe_limiters(
            invariants,
            registry,
            ShmLimiterMemory::new_reader_with_path(crate::tracer::shm_limiter_path),
        )
    }

    /// Return a manager that hands rate limiter debt over between the
    /// probe rate limiter slots of `probe_limiters`.
    fn new_with_probe_limiters(
        invariants: impl Into<RemoteConfigInvariants>,
        registry: Arc<ParserRegistry>,
        probe_limiters: ShmLimiterMemory<()>,
    ) -> RemoteConfigManager {
        RemoteConfigManager {
            invariants: invariants.into(),
            registry,
            active_target: None,
            active_reader: None,
            encountered_targets: Default::default(),
            unexpired_targets: Default::default(),
            active_configs: Default::default(),
            last_read_configs: Default::default(),
            check_configs: vec![],
            reapply_all: false,
            current_runtime_id: "".to_string(),
            limiter_handoff: LimiterHandoff::new(probe_limiters),
        }
    }

    /// Returns the generation last read by this client, or 0 if nothing has been read yet.
    pub fn current_remote_config_generation(&self) -> u64 {
        self.active_reader
            .as_ref()
            .map(|r| r.0.last_read_generation())
            .unwrap_or(0)
    }

    /// Rebind cached targets when reconnecting to another sidecar namespace.
    pub fn reconnect(&mut self) {
        for (target, (reader, _)) in &mut self.encountered_targets {
            reader.reconnect(path_for_remote_config(&self.invariants, target));
        }
        if let (Some(reader), Some(target)) = (&mut self.active_reader, &self.active_target) {
            reader.reconnect(path_for_remote_config(&self.invariants, target));
        }
        self.limiter_handoff.reconnect();
    }

    /// The active directory's name in the connected sidecar's namespace.
    pub fn get_path(&self) -> Option<&CStr> {
        self.active_reader
            .as_ref()
            .map(RemoteConfigReader::get_path)
    }

    /// Wait at most timeout for the ordinary RC directory to change. Does not consume updates.
    pub fn wait_for_change(&mut self, timeout: Duration) {
        if let Some(target) = &self.active_target {
            let reader = self
                .active_reader
                .get_or_insert_with(|| RemoteConfigReader::new(&self.invariants, target));
            reader.0.wait_for_change(timeout);
        } else {
            std::thread::sleep(timeout);
        }
    }

    /// Polls one configuration change.
    /// Has to be polled repeatedly until None is returned.
    pub fn fetch_update(&mut self) -> RemoteConfigUpdate {
        if let Some(ref target) = self.active_target {
            let reader = self
                .active_reader
                .get_or_insert_with(|| RemoteConfigReader::new(&self.invariants, target));

            let (changed, data) = reader.read();
            if changed {
                'fetch_new: {
                    let mut configs = vec![];
                    let mut runtime_id: &[u8] = b"";
                    if !data.is_empty() {
                        let mut i = 0;
                        while i < data.len() {
                            if data[i] == b'\n' {
                                break;
                            }
                            i += 1;
                        }
                        runtime_id = &data[0..i];
                        i += 1;
                        let mut start = i;
                        while i < data.len() {
                            if data[i] == b'\n' {
                                match std::str::from_utf8(&data[start..i]) {
                                    Ok(s) => configs.push(s.to_string()),
                                    Err(e) => {
                                        warn!("Failed reading received configurations {e:?}");
                                        break 'fetch_new;
                                    }
                                }
                                start = i + 1;
                            }
                            i += 1;
                        }
                    }
                    match std::str::from_utf8(runtime_id) {
                        Ok(s) => self.current_runtime_id = s.to_string(),
                        Err(e) => {
                            warn!("Failed reading received configurations {e:?}");
                            break 'fetch_new;
                        }
                    }
                    self.last_read_configs = configs;
                    self.check_configs = self.active_configs.keys().cloned().collect();
                }
                if self
                    .active_reader
                    .as_mut()
                    .is_some_and(|r| r.take_replaced())
                {
                    debug!("The remote config directory was replaced; re-applying all configs");
                    self.check_configs = self.active_configs.keys().cloned().collect();
                    self.reapply_all = true;
                    self.limiter_handoff.forget_applied();
                }

                let expiry = Instant::now().checked_sub(Duration::from_secs(3666));
                while let Some((_, Reverse(instant))) = self.unexpired_targets.peek() {
                    #[allow(clippy::unwrap_used)]
                    if expiry.is_some_and(|e| *instant < e) {
                        let (target, _) = self.unexpired_targets.pop().unwrap();
                        self.encountered_targets.remove(&target);
                    } else {
                        break;
                    }
                }
            }
        }

        while let Some(config) = self.check_configs.pop() {
            if self.reapply_all || !self.last_read_configs.contains(&config) {
                trace!("Removing remote config file {config}");
                if let Some(path) = self.active_configs.remove(&config) {
                    self.limiter_handoff.release(&path);
                    return RemoteConfigUpdate::Remove(path);
                }
            }
        }
        self.reapply_all = false;

        while let Some(config) = self.last_read_configs.pop() {
            if let Entry::Vacant(entry) = self.active_configs.entry(config) {
                match read_config(entry.key(), &self.registry) {
                    Ok((parsed, limiter_index)) => {
                        trace!("Adding remote config file {}: {:?}", entry.key(), parsed);
                        entry.insert(parsed.path.clone());
                        let snapshot_rate = parsed
                            .data
                            .as_ref()
                            .and_then(|data| data.downcast::<LiveDebuggingData>())
                            .and_then(LiveDebuggingData::sampling_snapshots_per_second);
                        self.limiter_handoff
                            .apply(&parsed.path, limiter_index, snapshot_rate);
                        return RemoteConfigUpdate::Add {
                            value: parsed,
                            limiter_index,
                        };
                    }
                    Err(e) => warn!(
                        "Failed reading remote config file {}; skipping: {:?}",
                        entry.key(),
                        e
                    ),
                }
            }
        }

        self.limiter_handoff.end_update_cycle();
        RemoteConfigUpdate::None
    }

    fn set_target(&mut self, target: Option<Arc<Target>>) {
        let mut current_configs = std::mem::take(&mut self.last_read_configs);
        if let Some(old_target) = std::mem::replace(&mut self.active_target, target)
            && let Some(reader) = self.active_reader.take()
        {
            // Reconstruct currently active configurations
            if self.check_configs.is_empty() {
                current_configs.extend(self.active_configs.keys().cloned());
            }
            self.encountered_targets
                .insert(old_target.clone(), (reader, current_configs));
            self.unexpired_targets
                .push(old_target, Reverse(Instant::now()));
        }
        if let Some(ref target) = self.active_target
            && let Some((reader, last_fetch)) = self.encountered_targets.remove(target)
        {
            self.active_reader = Some(reader);
            self.last_read_configs = last_fetch;
            self.unexpired_targets.remove(target);
        }
    }

    /// Sets the currently active target.
    pub fn track_target(&mut self, target: &Arc<Target>) {
        self.set_target(Some(target.clone()));
        self.check_configs = self.active_configs.keys().cloned().collect();
    }

    /// Resets the currently active target. The next configuration change polls will emit Remove()
    /// for all current tracked active configurations.
    pub fn reset_target(&mut self) {
        self.set_target(None);
        self.check_configs = self.active_configs.keys().cloned().collect();
    }

    pub fn get_target(&self) -> Option<&Arc<Target>> {
        self.active_target.as_ref()
    }

    /// Resets everything, giving up the target and all tracked state of active configurations.
    pub fn reset(&mut self) {
        self.set_target(None);
        self.check_configs.clear();
        self.active_configs.clear();
        self.limiter_handoff.forget_applied();
        self.reapply_all = false;
        // set_target() cached the active reader; discard it too.
        self.encountered_targets.clear();
        self.unexpired_targets.clear();
    }

    /// Can be used to fast-remove configs temporarily. Will be re-applied on next fetch_update().
    pub fn unload_configs(&mut self, configs: &[RemoteConfigProduct]) {
        self.active_configs.retain(|key, path| {
            if configs.contains(&path.product()) {
                // self.check_configs should generally be empty here, but be safe
                if let Some(pos) = self.check_configs.iter().position(|x| x == key) {
                    self.check_configs.swap_remove(pos);
                }
                // And re-apply it on next read
                self.last_read_configs.push(key.clone());
                false
            } else {
                true
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use libdd_remote_config::config::dynamic::{
        Configs, DynamicConfigFile, tests::dummy_dynamic_config,
    };
    use libdd_remote_config::fetch::test_server::RemoteConfigServer;
    use manual_future::ManualFuture;
    use std::hash::{Hash, Hasher};
    use std::sync::LazyLock;

    static PATH_FIRST: LazyLock<RemoteConfigPath> = LazyLock::new(|| {
        RemoteConfigPath::parse("employee/APM_TRACING/1234/config").expect("valid path")
    });

    static PATH_SECOND: LazyLock<RemoteConfigPath> = LazyLock::new(|| {
        RemoteConfigPath::parse("employee/APM_TRACING/9876/config").expect("valid path")
    });

    static PATH_LIVE_DEBUGGER: LazyLock<RemoteConfigPath> = LazyLock::new(|| {
        RemoteConfigPath::parse("employee/LIVE_DEBUGGING/ld-1/config").expect("valid path")
    });

    static DUMMY_TARGET: LazyLock<Arc<Target>> = LazyLock::new(|| {
        Arc::new(Target::new(
            "service".to_string(),
            "env".to_string(),
            "1.3.5".to_string(),
            vec![],
            vec![],
        ))
    });

    #[cfg_attr(miri, ignore = "shm path string derivation; no unsafe in path")]
    #[test]
    fn publication_scope_preserves_agent_paths_and_separates_cdn_directories() {
        let config = ConfigInvariants {
            language: "php".into(),
            tracer_version: "1.0".into(),
            endpoint: libdd_types::Endpoint::from_slice("http://agent:8126"),
            agentless: None,
        };
        let mut invariants: RemoteConfigInvariants = config.clone().into();
        let agent_path = path_for_remote_config(&invariants, &DUMMY_TARGET);
        assert_eq!(
            agent_path,
            keyed_shm_path("ddrc", &(&config, &*DUMMY_TARGET))
        );

        invariants.publication_scope = Some("first-cdn-identity".into());
        let first_cdn_path = path_for_remote_config(&invariants, &DUMMY_TARGET);
        invariants.publication_scope = Some("second-cdn-identity".into());
        let second_cdn_path = path_for_remote_config(&invariants, &DUMMY_TARGET);
        assert_ne!(agent_path, first_cdn_path);
        assert_ne!(agent_path, second_cdn_path);
        assert_ne!(first_cdn_path, second_cdn_path);
        assert_eq!(invariants.config, config);
    }

    #[cfg_attr(miri, ignore = "shm path string derivation; no unsafe in path")]
    #[test]
    fn shm_paths_distinguish_targets_and_endpoints() {
        let mut invariants: RemoteConfigInvariants = ConfigInvariants {
            language: "php".into(),
            tracer_version: "1.0".into(),
            endpoint: libdd_types::Endpoint::from_slice("http://agent-a:8126"),
            agentless: None,
        }
        .into();
        let path = path_for_remote_config(&invariants, &DUMMY_TARGET);
        let target = Arc::new(Target::new(
            "other-service".into(),
            "env".into(),
            "1.3.5".into(),
            vec![],
            vec![],
        ));
        assert_ne!(path, path_for_remote_config(&invariants, &target));
        invariants.config.endpoint = libdd_types::Endpoint::from_slice("http://agent-b:8126");
        assert_ne!(path, path_for_remote_config(&invariants, &DUMMY_TARGET));
    }

    #[derive(Debug, Clone)]
    struct NotifyDummy(Arc<tokio::sync::mpsc::Sender<()>>);

    impl Hash for NotifyDummy {
        fn hash<H: Hasher>(&self, _state: &mut H) {}
    }

    impl Eq for NotifyDummy {}

    impl PartialEq<Self> for NotifyDummy {
        fn eq(&self, _other: &Self) -> bool {
            true
        }
    }

    impl NotifyTarget for NotifyDummy {
        fn notify(&self) {
            let channel = self.0.clone();
            tokio::spawn(async move {
                channel.send(()).await.unwrap();
            });
        }
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn new_client_opening_an_old_directory_is_notified_by_its_replacement() {
        let invariants: RemoteConfigInvariants = ConfigInvariants {
            language: "php".to_string(),
            tracer_version: "test".to_string(),
            // The file scheme disables background fetching for this registration test.
            endpoint: libdd_types::Endpoint::from_slice(&format!(
                "file:///rc-generation-{}",
                std::process::id()
            )),
            agentless: None,
        }
        .into();
        let old = RemoteConfigWriter::new(&invariants, &DUMMY_TARGET).unwrap();
        for _ in 0..3 {
            assert!(old.write(b"old-runtime\n"));
        }

        let sidecar = ShmRemoteConfigs::new(
            invariants.config.clone(),
            Box::new(|| {}),
            Duration::from_secs(60),
            None,
        );
        let mut client = RemoteConfigManager::new(invariants.clone());
        client.track_target(&DUMMY_TARGET);
        assert!(matches!(client.fetch_update(), RemoteConfigUpdate::None));
        assert_eq!(client.current_runtime_id, "old-runtime");
        let old_generation = client.current_remote_config_generation();

        let new = RemoteConfigWriter::new(&invariants, &DUMMY_TARGET).unwrap();
        assert!(new.write(b"new-runtime\n"));
        sidecar
            .0
            .storage
            .storage
            .writers
            .lock_or_panic()
            .insert(DUMMY_TARGET.clone(), new);

        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let register = |generation| {
            sidecar.add_runtime(
                InstanceId::new("session", "runtime"),
                generation,
                NotifyDummy(Arc::new(sender.clone())),
                DUMMY_TARGET.env().to_string(),
                DUMMY_TARGET.service().to_string(),
                DUMMY_TARGET.app_version().to_string(),
                vec![],
                ProductCapabilities {
                    products: vec![],
                    capabilities: vec![],
                },
                DynamicInstrumentationConfigState::Disabled,
                vec![],
            )
        };
        let _registration = register(old_generation);
        tokio::time::timeout(Duration::from_millis(200), receiver.recv())
            .await
            .expect("the old directory generation must trigger a notification")
            .unwrap();
        assert!(matches!(client.fetch_update(), RemoteConfigUpdate::None));
        assert_eq!(client.current_runtime_id, "new-runtime");
        let generation = client.current_remote_config_generation();
        assert!(generation > old_generation);

        let _registration = register(generation);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), receiver.recv())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn test_shm_updates() {
        let server = RemoteConfigServer::spawn();

        let (on_dead, on_dead_completer) = ManualFuture::new();
        let on_dead_completer = Arc::new(Mutex::new(Some(on_dead_completer)));
        let shm = ShmRemoteConfigs::new(
            server.dummy_options().invariants,
            Box::new(move || {
                if let Some(completer) = on_dead_completer.lock().unwrap().take() {
                    tokio::spawn(completer.complete(()));
                }
            }),
            Duration::from_millis(10),
            None,
        );

        let mut manager = RemoteConfigManager::new(server.dummy_options().invariants);

        server.files.lock().unwrap().insert(
            PATH_FIRST.clone(),
            (
                vec![DUMMY_TARGET.clone()],
                1,
                serde_json::to_string(&dummy_dynamic_config(true)).unwrap(),
            ),
        );

        // Nothing yet. (No target)
        assert!(matches!(manager.fetch_update(), RemoteConfigUpdate::None));

        manager.track_target(&DUMMY_TARGET);
        // remote end has not fetched anything yet
        assert!(matches!(manager.fetch_update(), RemoteConfigUpdate::None));

        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);

        let shm_guard = shm.add_runtime(
            InstanceId {
                session_id: "3b43524b-a70c-45dc-921d-34504e50c5eb".to_string(),
                runtime_id: "3b43524b-a70c-45dc-921d-34504e50c5eb".to_string(),
            },
            0,
            NotifyDummy(Arc::new(sender)),
            "env".to_string(),
            "service".to_string(),
            "1.3.5".to_string(),
            vec![],
            ProductCapabilities {
                products: server.dummy_options().products,
                capabilities: server.dummy_options().capabilities,
            },
            DynamicInstrumentationConfigState::Disabled,
            vec![],
        );

        receiver.recv().await;

        if let RemoteConfigUpdate::Add { value, .. } = manager.fetch_update() {
            assert_eq!(value.path.config_id(), PATH_FIRST.config_id());
            assert_eq!(value.path.source(), PATH_FIRST.source());
            assert_eq!(value.path.name(), PATH_FIRST.name());
            let parsed = value.data.as_ref().expect("dynamic config must parse");
            if let Some(cfg) = parsed.downcast::<DynamicConfigFile>() {
                assert!(matches!(
                    <Vec<Configs>>::from(cfg.lib_config.clone())[0],
                    Configs::TracingEnabled(true)
                ));
            } else {
                unreachable!();
            }
        } else {
            unreachable!();
        }

        // just one update
        assert!(matches!(manager.fetch_update(), RemoteConfigUpdate::None));

        manager.unload_configs(&[PATH_FIRST.product()]);

        if let RemoteConfigUpdate::Add { value, .. } = manager.fetch_update() {
            assert_eq!(value.path.config_id(), PATH_FIRST.config_id());
        } else {
            unreachable!();
        }

        // just one update
        assert!(matches!(manager.fetch_update(), RemoteConfigUpdate::None));

        {
            let mut files = server.files.lock().unwrap();
            files.insert(
                PATH_FIRST.clone(),
                (
                    vec![DUMMY_TARGET.clone()],
                    2,
                    serde_json::to_string(&dummy_dynamic_config(false)).unwrap(),
                ),
            );
            files.insert(
                PATH_SECOND.clone(),
                (
                    vec![DUMMY_TARGET.clone()],
                    1,
                    serde_json::to_string(&dummy_dynamic_config(true)).unwrap(),
                ),
            );
        }

        receiver.recv().await;

        // files must be first removed; avoids (in practice) two concurring settings to overlap
        let x = manager.fetch_update();
        if let RemoteConfigUpdate::Remove(update) = x {
            assert_eq!(&update, &*PATH_FIRST);
        } else {
            unreachable!();
        }

        // then the adds
        let was_second = if let RemoteConfigUpdate::Add { value, .. } = manager.fetch_update() {
            value.path.config_id() == PATH_SECOND.config_id()
        } else {
            unreachable!();
        };
        if let RemoteConfigUpdate::Add { value, .. } = manager.fetch_update() {
            assert_eq!(
                value.path.config_id(),
                if was_second {
                    PATH_FIRST.config_id()
                } else {
                    PATH_SECOND.config_id()
                }
            );
        } else {
            unreachable!();
        };

        // And done
        assert!(matches!(manager.fetch_update(), RemoteConfigUpdate::None));

        // Reset will keep old targets for a while in memory
        manager.reset_target();

        // and start to remove
        let was_second = if let RemoteConfigUpdate::Remove(update) = manager.fetch_update() {
            update == *PATH_SECOND
        } else {
            unreachable!();
        };

        manager.track_target(&DUMMY_TARGET);
        // If we re-track it's added again immediately
        if let RemoteConfigUpdate::Add { value, .. } = manager.fetch_update() {
            assert_eq!(
                value.path.config_id(),
                if was_second {
                    PATH_SECOND.config_id()
                } else {
                    PATH_FIRST.config_id()
                }
            );
        } else {
            unreachable!();
        };

        assert!(matches!(manager.fetch_update(), RemoteConfigUpdate::None));

        drop(shm_guard);
        shm.shutdown();

        on_dead.await;

        // After proper shutdown it must be like all configs were removed
        let was_second = if let RemoteConfigUpdate::Remove(update) = manager.fetch_update() {
            update == *PATH_SECOND
        } else {
            unreachable!();
        };
        if let RemoteConfigUpdate::Remove(update) = manager.fetch_update() {
            assert_eq!(
                &update,
                if was_second {
                    &*PATH_FIRST
                } else {
                    &*PATH_SECOND
                }
            );
        } else {
            unreachable!();
        };

        assert!(matches!(manager.fetch_update(), RemoteConfigUpdate::None));
    }

    /// Versions of the config file served by the fd tests, one per test. The version is part of
    /// the stored segment's name (`/ddrc<namespace>-<version>-<hash>`), which tells the stored
    /// files apart from the publication directory segment (`/ddrc<namespace>-<hash>`) that lives
    /// as long as the ShmRemoteConfigs. Each test has its own, as tests of one process (plain
    /// `cargo test` runs them on threads) would otherwise share segment names and fd counts.
    #[cfg(target_os = "linux")]
    const VERSION_RUNTIME_LEAVES: u64 = 7777;

    /// Paths of the stored config shm segments this process currently holds a file descriptor for.
    /// Filtering by name makes the count robust against unrelated fds (sockets, the test server's
    /// listener, ...).
    #[cfg(target_os = "linux")]
    fn open_config_shm_fds(version: u64) -> Vec<String> {
        let prefix = format!("/dev/shm/ddrc{}-{version}-", crate::shm_namespace());
        let mut open: Vec<String> = std::fs::read_dir("/proc/self/fd")
            .expect("readable /proc/self/fd")
            .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
            .map(|target| target.to_string_lossy().into_owned())
            .filter(|target| target.starts_with(&prefix))
            .collect();
        open.sort();
        open
    }

    /// Waits for the stored config file to be fetched and published for `runtime_id`, then returns
    /// the guard keeping the runtime registered.
    #[cfg(target_os = "linux")]
    async fn add_runtime_and_await_first_fetch(
        shm: &ShmRemoteConfigs<NotifyDummy>,
        server: &RemoteConfigServer,
        runtime_id: &str,
    ) -> ShmRemoteConfigsGuard<NotifyDummy> {
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let guard = shm.add_runtime(
            InstanceId {
                session_id: runtime_id.to_string(),
                runtime_id: runtime_id.to_string(),
            },
            0,
            NotifyDummy(Arc::new(sender)),
            "env".to_string(),
            "service".to_string(),
            "1.3.5".to_string(),
            vec![],
            ProductCapabilities {
                products: server.dummy_options().products,
                capabilities: server.dummy_options().capabilities,
            },
            DynamicInstrumentationConfigState::Disabled,
            vec![],
        );
        tokio::time::timeout(Duration::from_secs(10), receiver.recv())
            .await
            .expect("first fetch notification");
        guard
    }

    #[cfg(target_os = "linux")]
    fn server_with_one_config(version: u64) -> Arc<RemoteConfigServer> {
        let server = RemoteConfigServer::spawn();
        server.files.lock().unwrap().insert(
            PATH_FIRST.clone(),
            (
                vec![DUMMY_TARGET.clone()],
                version,
                serde_json::to_string(&dummy_dynamic_config(true)).unwrap(),
            ),
        );
        server
    }

    #[cfg(target_os = "linux")]
    fn new_shm(version: u64) -> (Arc<RemoteConfigServer>, ShmRemoteConfigs<NotifyDummy>) {
        let server = server_with_one_config(version);
        let shm = ShmRemoteConfigs::new(
            server.dummy_options().invariants,
            Box::new(|| {}),
            // A short fetch interval makes the target's loop wake often, which is what exposes the
            // race between its sleep timer and the cancellation by shutdown().
            Duration::from_millis(1),
            None,
        );
        (server, shm)
    }

    /// Waits until the fetcher is dead and then asserts that every stored shm fd was closed. A
    /// leaked file is never released later, so a short grace period for asynchronous teardown is
    /// enough to tell a slow release from a leak.
    #[cfg(target_os = "linux")]
    async fn assert_all_config_fds_closed(
        shm: &ShmRemoteConfigs<NotifyDummy>,
        version: u64,
        context: &str,
    ) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !(shm.is_dead() && open_config_shm_fds(version).is_empty())
            && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            shm.is_dead(),
            "{context}: fetcher still alive after shutdown"
        );
        assert_eq!(
            open_config_shm_fds(version),
            Vec::<String>::new(),
            "{context}: stored config shm fds leaked"
        );
    }

    /// The runtime leaves (guard dropped) and the sidecar shuts down right after. The target's
    /// removal then races with shutdown(); before the fix the target's run future could be dropped
    /// unpolled, leaking the stored files. Repeated to hit the race on a multi-threaded runtime.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[cfg_attr(miri, ignore)]
    #[cfg(target_os = "linux")]
    async fn test_shm_fds_closed_when_runtime_leaves_then_shutdown() {
        for iteration in 0..200 {
            let (server, shm) = new_shm(VERSION_RUNTIME_LEAVES);
            let guard = add_runtime_and_await_first_fetch(
                &shm,
                &server,
                "3b43524b-a70c-45dc-921d-34504e50c5eb",
            )
            .await;
            assert_eq!(
                open_config_shm_fds(VERSION_RUNTIME_LEAVES).len(),
                1,
                "iteration {iteration}: exactly the stored config must be open after first fetch: {:?}",
                open_config_shm_fds(VERSION_RUNTIME_LEAVES)
            );

            drop(guard);
            match iteration % 4 {
                0 => {}
                1 => tokio::task::yield_now().await,
                2 => tokio::time::sleep(Duration::from_micros(200)).await,
                _ => tokio::time::sleep(Duration::from_millis(2)).await,
            }
            shm.shutdown();

            assert_all_config_fds_closed(
                &shm,
                VERSION_RUNTIME_LEAVES,
                &format!("iteration {iteration}"),
            )
            .await;
        }
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn test_live_debugger_config_parsed() {
        use libdd_live_debugger::LiveDebuggingData;

        let server = RemoteConfigServer::spawn();

        // The callback is mandatory but irrelevant here — we don't synchronize on teardown.
        let shm = ShmRemoteConfigs::new(
            server.dummy_options().invariants,
            Box::new(|| {}),
            Duration::from_millis(10),
            None,
        );

        let mut manager = RemoteConfigManager::new(server.dummy_options().invariants);

        // Minimal valid `ServiceConfiguration` payload — `LiveDebuggingData::ServiceConfiguration`
        // only requires `id` and `type` to parse.
        let live_debugger_json = r#"{"id":"ld-1","type":"SERVICE_CONFIGURATION"}"#;
        server.files.lock().unwrap().insert(
            PATH_LIVE_DEBUGGER.clone(),
            (
                vec![DUMMY_TARGET.clone()],
                1,
                live_debugger_json.to_string(),
            ),
        );

        manager.track_target(&DUMMY_TARGET);

        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let _shm_guard = shm.add_runtime(
            InstanceId {
                session_id: "3b43524b-a70c-45dc-921d-34504e50c5eb".to_string(),
                runtime_id: "3b43524b-a70c-45dc-921d-34504e50c5eb".to_string(),
            },
            0,
            NotifyDummy(Arc::new(sender)),
            "env".to_string(),
            "service".to_string(),
            "1.3.5".to_string(),
            vec![],
            ProductCapabilities {
                products: server.dummy_options().products,
                capabilities: server.dummy_options().capabilities,
            },
            DynamicInstrumentationConfigState::Enabled,
            vec![],
        );

        receiver.recv().await;

        if let RemoteConfigUpdate::Add { value, .. } = manager.fetch_update() {
            assert_eq!(value.path.config_id(), PATH_LIVE_DEBUGGER.config_id());
            assert_eq!(
                value.path.product(),
                RemoteConfigProduct::LiveDebugging,
                "must be parsed as LiveDebugger, not skipped"
            );
            let data = value.data.as_ref().expect("LiveDebugger must parse");
            let parsed = data
                .downcast::<LiveDebuggingData>()
                .expect("downcast to LiveDebuggingData should succeed");
            match parsed {
                LiveDebuggingData::ServiceConfiguration(sc) => assert_eq!(sc.id, "ld-1"),
                LiveDebuggingData::Probe(_) => unreachable!("expected ServiceConfiguration"),
            }
        } else {
            unreachable!("expected RemoteConfigUpdate::Add for the LiveDebugger config");
        }
    }

    /// Creates config storage whose live debugging configs take rate limiter slots from `arena`.
    fn storage_with_limiter_arena(
        arena: Arc<Mutex<ShmLimiterMemory<()>>>,
    ) -> ShmRemoteConfigs<NotifyDummy> {
        let invariants = ConfigInvariants {
            language: "php".to_string(),
            tracer_version: "test".to_string(),
            // The file scheme disables background fetching for these storage tests.
            endpoint: libdd_types::Endpoint::from_slice(&format!(
                "file:///rc-limiter-slots-{}",
                std::process::id()
            )),
            agentless: None,
        };
        ShmRemoteConfigs::new(
            invariants,
            Box::new(|| {}),
            Duration::from_secs(60),
            Some(arena),
        )
    }

    fn live_debugging_config(snapshots_per_second: f64) -> Vec<u8> {
        format!(
            r#"{{"id": "rate-limited", "type": "SERVICE_CONFIGURATION",
                 "sampling": {{"snapshotsPerSecond": {snapshots_per_second}}}}}"#
        )
        .into_bytes()
    }

    fn limiter_arena_path(name: &str) -> CString {
        CString::new(format!("/ddlimiters-{name}-{}", std::process::id())).unwrap()
    }

    fn limiter_arena(name: &str) -> Arc<Mutex<ShmLimiterMemory<()>>> {
        Arc::new(Mutex::new(
            ShmLimiterMemory::<()>::create(limiter_arena_path(name)).unwrap(),
        ))
    }

    fn publish_directory_entries(writer: &RemoteConfigWriter, files: &[&StoredShmFile]) {
        let mut directory = b"runtime\n".to_vec();
        for file in files {
            file.write_directory_entry(&mut directory);
        }
        assert!(writer.write(&directory));
    }

    fn added_limiter_index(manager: &mut RemoteConfigManager) -> u32 {
        match manager.fetch_update() {
            RemoteConfigUpdate::Add { limiter_index, .. } => limiter_index,
            update => panic!("expected an added config, got {update:?}"),
        }
    }

    fn live_debugging_path(config_id: &str) -> Arc<RemoteConfigPath> {
        Arc::new(
            RemoteConfigPath::parse(&format!("employee/LIVE_DEBUGGING/{config_id}/config"))
                .unwrap(),
        )
    }

    fn slot_index(file: &StoredShmFile) -> u32 {
        file.contents
            .lock_or_panic()
            .limiter
            .as_ref()
            .unwrap()
            .limiter()
            .index()
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_live_debugging_config_update_that_raises_the_snapshot_rate_gets_a_new_limiter_slot() {
        let arena = limiter_arena("rc-raise");
        let shm = storage_with_limiter_arena(arena.clone());
        let storage = &shm.0.storage.storage;

        let file = storage
            .store(
                1,
                live_debugging_path("rate-raise"),
                live_debugging_config(0.01),
            )
            .unwrap();
        let lower_rate_slot = slot_index(&file);
        storage
            .update(&file, 2, live_debugging_config(0.02))
            .unwrap();
        let raised_rate_slot = slot_index(&file);
        storage
            .update(&file, 3, live_debugging_config(0.01))
            .unwrap();

        assert_ne!(raised_rate_slot, lower_rate_slot);
        assert_eq!(slot_index(&file), raised_rate_slot);
        drop(file);
        arena.lock_or_panic().unlink();
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_stored_live_debugging_config_version_shares_the_limiter_slot_unless_it_raises_the_rate() {
        let arena = limiter_arena("rc-store");
        let shm = storage_with_limiter_arena(arena.clone());
        let storage = &shm.0.storage.storage;
        let path = live_debugging_path("rate-store");

        let first = storage
            .store(1, path.clone(), live_debugging_config(0.02))
            .unwrap();
        let unchanged = storage
            .store(2, path.clone(), live_debugging_config(0.02))
            .unwrap();
        let lowered = storage
            .store(3, path.clone(), live_debugging_config(0.01))
            .unwrap();
        let raised = storage.store(4, path, live_debugging_config(0.02)).unwrap();

        assert_eq!(slot_index(&unchanged), slot_index(&first));
        assert_eq!(slot_index(&lowered), slot_index(&first));
        assert_ne!(slot_index(&raised), slot_index(&first));
        drop((first, unchanged, lowered, raised));
        arena.lock_or_panic().unlink();
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_late_live_debugging_config_version_below_the_newer_rate_gets_its_own_limiter_slot() {
        let arena = limiter_arena("rc-order");
        let shm = storage_with_limiter_arena(arena.clone());
        let storage = &shm.0.storage.storage;
        let path = live_debugging_path("rate-order");

        let raised = storage
            .store(2, path.clone(), live_debugging_config(0.02))
            .unwrap();
        let late = storage
            .store(1, path.clone(), live_debugging_config(0.01))
            .unwrap();
        let raised_slot = slot_index(&raised);
        drop(raised);
        let lowered = storage.store(3, path, live_debugging_config(0.01)).unwrap();

        assert_ne!(slot_index(&late), raised_slot);
        assert_eq!(slot_index(&lowered), slot_index(&late));
        drop((late, lowered));
        arena.lock_or_panic().unlink();
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_live_debugging_config_update_is_read_with_the_limiter_slot_of_the_new_version() {
        let arena = limiter_arena("rc-pair");
        let shm = storage_with_limiter_arena(arena.clone());
        let storage = &shm.0.storage.storage;
        let file = storage
            .store(
                1,
                live_debugging_path("rate-pair"),
                live_debugging_config(0.01),
            )
            .unwrap();
        let lower_rate_slot = slot_index(&file);
        storage
            .update(&file, 2, live_debugging_config(0.02))
            .unwrap();
        let mut directory = vec![];

        file.write_directory_entry(&mut directory);

        let registry = default_registry().with::<LiveDebuggingData>().unwrap();
        let entry = std::str::from_utf8(&directory).unwrap().trim_end();
        let (value, limiter_index) = read_config(entry, &registry).unwrap();
        let data = value.data.unwrap();
        let config = data.downcast::<LiveDebuggingData>().unwrap();
        assert_eq!(config.sampling_snapshots_per_second(), Some(0.02));
        assert_eq!(limiter_index, slot_index(&file));
        assert_ne!(limiter_index, lower_rate_slot);
        drop(file);
        arena.lock_or_panic().unlink();
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_tracer_that_skips_a_raised_revision_keeps_the_debt_of_the_revision_it_applied() {
        let arena = limiter_arena("rc-handoff");
        let shm = storage_with_limiter_arena(arena.clone());
        let storage = &shm.0.storage.storage;
        let path = live_debugging_path("rate-handoff");
        let invariants: RemoteConfigInvariants = ConfigInvariants {
            language: "php".to_string(),
            tracer_version: "test".to_string(),
            // The file scheme disables background fetching for this
            // manager test.
            endpoint: libdd_types::Endpoint::from_slice(&format!(
                "file:///rc-handoff-{}",
                std::process::id()
            )),
            agentless: None,
        }
        .into();
        let writer = RemoteConfigWriter::new(&invariants, &DUMMY_TARGET).unwrap();
        let mut manager = RemoteConfigManager::new_with_probe_limiters(
            invariants,
            Arc::new(default_registry().with::<LiveDebuggingData>().unwrap()),
            ShmLimiterMemory::new_reader(limiter_arena_path("rc-handoff")),
        );
        manager.track_target(&DUMMY_TARGET);
        let applied = storage
            .store(1, path.clone(), live_debugging_config(0.02))
            .unwrap();
        publish_directory_entries(&writer, &[&applied]);
        let applied_index = added_limiter_index(&mut manager);
        assert!(matches!(manager.fetch_update(), RemoteConfigUpdate::None));
        let raised = storage
            .store(2, path.clone(), live_debugging_config(0.04))
            .unwrap();
        let lowered = storage.store(3, path, live_debugging_config(0.01)).unwrap();
        let applied_slot = arena.lock_or_panic().get(applied_index).unwrap();
        assert!(applied_slot.inc_at_rate(0.02));

        publish_directory_entries(&writer, &[&lowered]);
        assert!(matches!(
            manager.fetch_update(),
            RemoteConfigUpdate::Remove(_)
        ));
        let lowered_index = added_limiter_index(&mut manager);

        assert_eq!(lowered_index, slot_index(&raised));
        let lowered_slot = arena.lock_or_panic().get(lowered_index).unwrap();
        assert!(!lowered_slot.inc_at_rate(0.01));
        drop((applied_slot, lowered_slot, applied, raised, lowered));
        arena.lock_or_panic().unlink();
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_live_debugging_config_is_stored_without_a_limiter_slot_when_the_arena_has_none() {
        let retired_arena = limiter_arena("rc-none");
        let replacing_arena = limiter_arena("rc-none");
        let shm = storage_with_limiter_arena(retired_arena);

        let file = shm
            .0
            .storage
            .storage
            .store(
                1,
                live_debugging_path("rate-none"),
                live_debugging_config(1.0),
            )
            .unwrap();

        assert!(file.contents.lock_or_panic().limiter.is_none());
        drop(file);
        replacing_arena.lock_or_panic().unlink();
    }

    /// Identical config files and limiter indices still refer to a new arena after restart.
    #[test]
    #[cfg(unix)]
    #[cfg_attr(miri, ignore)]
    fn a_replaced_directory_is_reapplied_even_when_identical() {
        const CHILD: &str = "DD_TEST_RC_MASTER_CHANGE";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "shm_remote_config::tests::a_replaced_directory_is_reapplied_even_when_identical"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            return;
        }
        let invariants: RemoteConfigInvariants = ConfigInvariants {
            language: "php".to_string(),
            tracer_version: "1.0.0".to_string(),
            endpoint: libdd_types::Endpoint::from_slice(&format!(
                "http://replaced-{}.invalid",
                std::process::id()
            )),
            agentless: None,
        }
        .into();
        let publish = |writer: &RemoteConfigWriter, file: &NamedShmHandle| {
            let mut directory = b"runtime\n".to_vec();
            directory.extend_from_slice(unsafe { file.get_path() });
            directory.extend_from_slice(b":8:");
            directory.extend_from_slice(
                BASE64_URL_SAFE_NO_PAD
                    .encode(PATH_FIRST.to_string())
                    .as_bytes(),
            );
            directory.push(b'\n');
            assert!(writer.write(&directory));
        };
        let content = serde_json::to_vec(&dummy_dynamic_config(true)).unwrap();

        let old_file = store_shm(1, &PATH_FIRST, content.clone()).unwrap();
        let old_writer = RemoteConfigWriter::new(&invariants, &DUMMY_TARGET).unwrap();
        publish(&old_writer, &old_file);

        let mut manager = RemoteConfigManager::new(invariants.clone());
        manager.track_target(&DUMMY_TARGET);
        assert!(matches!(
            manager.fetch_update(),
            RemoteConfigUpdate::Add {
                limiter_index: 8,
                ..
            }
        ));
        assert!(matches!(manager.fetch_update(), RemoteConfigUpdate::None));
        let old_generation = manager.current_remote_config_generation();
        assert_ne!(old_generation, 0);

        // Republish identical content under the same names, then drop the old owners.
        let new_file = store_shm(1, &PATH_FIRST, content).unwrap();
        assert_eq!(unsafe { new_file.get_path() }, unsafe {
            old_file.get_path()
        });
        let new_writer = RemoteConfigWriter::new(&invariants, &DUMMY_TARGET).unwrap();
        assert!(matches!(manager.fetch_update(), RemoteConfigUpdate::None));
        assert_eq!(manager.current_remote_config_generation(), old_generation);
        publish(&new_writer, &new_file);
        drop(old_writer);
        drop(old_file);

        match manager.fetch_update() {
            RemoteConfigUpdate::Remove(path) => assert_eq!(&path, &*PATH_FIRST),
            other => panic!("expected the old config to be removed first, got {other:?}"),
        }
        match manager.fetch_update() {
            RemoteConfigUpdate::Add {
                value,
                limiter_index,
            } => {
                assert_eq!(value.path.config_id(), PATH_FIRST.config_id());
                assert_eq!(limiter_index, 8);
            }
            other => panic!("expected the config to be re-added, got {other:?}"),
        }
        assert!(matches!(manager.fetch_update(), RemoteConfigUpdate::None));
        assert!(manager.current_remote_config_generation() > old_generation);

        // Unchanged content from the same writer needs no reapplication.
        publish(&new_writer, &new_file);
        assert!(matches!(manager.fetch_update(), RemoteConfigUpdate::None));

        // Inactive targets keep their readers and follow replacements when used again.
        manager.reset_target();
        assert!(matches!(
            manager.fetch_update(),
            RemoteConfigUpdate::Remove(_)
        ));
        assert!(matches!(manager.fetch_update(), RemoteConfigUpdate::None));
        let newest_writer = RemoteConfigWriter::new(&invariants, &DUMMY_TARGET).unwrap();
        publish(&newest_writer, &new_file);
        manager.track_target(&DUMMY_TARGET);
        assert!(matches!(
            manager.fetch_update(),
            RemoteConfigUpdate::Add {
                limiter_index: 8,
                ..
            }
        ));
        assert!(matches!(manager.fetch_update(), RemoteConfigUpdate::None));

        let old_path = manager.get_path().unwrap().to_owned();
        crate::use_thread_sidecar_shm_namespace(Some(std::process::id()));
        manager.reconnect();
        let promoted_file = store_shm(
            1,
            &PATH_FIRST,
            serde_json::to_vec(&dummy_dynamic_config(true)).unwrap(),
        )
        .unwrap();
        let promoted_writer = RemoteConfigWriter::new(&invariants, &DUMMY_TARGET).unwrap();
        assert_ne!(manager.get_path().unwrap(), old_path.as_c_str());
        assert_eq!(
            manager.get_path().unwrap(),
            path_for_remote_config(&invariants, &DUMMY_TARGET).as_c_str()
        );
        assert!(matches!(manager.fetch_update(), RemoteConfigUpdate::None));
        publish(&promoted_writer, &promoted_file);
        assert!(matches!(
            manager.fetch_update(),
            RemoteConfigUpdate::Remove(_)
        ));
        assert!(matches!(
            manager.fetch_update(),
            RemoteConfigUpdate::Add { .. }
        ));
        assert!(matches!(manager.fetch_update(), RemoteConfigUpdate::None));

        manager.reset_target();
        assert!(matches!(
            manager.fetch_update(),
            RemoteConfigUpdate::Remove(_)
        ));
        assert!(matches!(manager.fetch_update(), RemoteConfigUpdate::None));
        crate::use_thread_sidecar_shm_namespace(None);
        manager.reconnect();
        let returned_writer = RemoteConfigWriter::new(&invariants, &DUMMY_TARGET).unwrap();
        publish(&returned_writer, &new_file);
        manager.track_target(&DUMMY_TARGET);
        assert!(matches!(
            manager.fetch_update(),
            RemoteConfigUpdate::Add { .. }
        ));
        assert_eq!(manager.get_path().unwrap(), old_path.as_c_str());
        assert!(matches!(manager.fetch_update(), RemoteConfigUpdate::None));

        manager.reset_target();
        crate::use_thread_sidecar_shm_namespace(Some(std::process::id()));
        manager.reconnect();
        assert!(matches!(
            manager.fetch_update(),
            RemoteConfigUpdate::Remove(_)
        ));
        assert!(matches!(manager.fetch_update(), RemoteConfigUpdate::None));
    }
}
