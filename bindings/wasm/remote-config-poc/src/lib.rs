// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

mod generated;
mod host;

use anyhow::{Context, Result, bail, ensure};
use futures::task::noop_waker;
use libdd_common::Endpoint;
use libdd_remote_config::fetch::{
    AgentlessConfig, ConfigApplyState, ConfigInvariants, ConfigOptions, SingleChangesFetcher,
};
use libdd_remote_config::file_change_tracker::{Change, FilePath};
use libdd_remote_config::file_storage::SimpleFileStorage;
use libdd_remote_config::{
    RemoteConfigCapabilities, RemoteConfigPath, RemoteConfigProduct, Target,
};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context as TaskContext, Poll};

type Fetcher = SingleChangesFetcher<SimpleFileStorage, host::Host>;
type FetcherSlot = Rc<RefCell<Option<FetcherState>>>;
type PollFuture = Pin<Box<dyn Future<Output = Result<Vec<ChangeOut>>>>>;
const MAX_BUFFER: usize = 16 * 1024 * 1024;
const MAX_BUFFERS: usize = 32 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Options {
    client_id: String,
    runtime_id: String,
    service: String,
    env: String,
    app_version: String,
    language: String,
    tracer_version: String,
    url: String,
    timeout_ms: u64,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    hostname: Option<String>,
    #[serde(default)]
    config_root: Option<String>,
    #[serde(default)]
    director_root: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    process_tags: Vec<String>,
    products: Vec<String>,
    #[serde(default)]
    capabilities: Vec<RemoteConfigCapabilities>,
}

/// Internal change record: contents are raw bytes and the version is the upstream u64. The
/// scalar ABI formats the version as decimal text and attaches contents to guest buffers when
/// the outcome crosses the wire at rc_result time; the Component Model ABI uses both natively.
enum ChangeOut {
    Add(ChangedFileOut),
    Update(ChangedFileOut),
    Remove(ChangedFileOut),
}

struct ChangedFileOut {
    path: String,
    version: u64,
    contents: Option<Vec<u8>>,
}

/// Wire change record with contents referenced by raw guest buffer id.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChangeRecordWire {
    kind: &'static str,
    path: String,
    version: String,
    contents: Option<i32>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum OutcomeWire {
    Success { changes: Vec<ChangeRecordWire> },
    Error { error: String },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Acknowledgement {
    path: String,
    state: u32,
    #[serde(default)]
    error: String,
}

enum Outcome {
    Success { changes: Vec<ChangeOut> },
    Error { error: String },
}

impl Outcome {
    /// Converts an outcome to its wire shape, attaching each change's contents to a raw guest
    /// buffer through `attach` (the `Registry::buffer` call).
    fn into_wire(self, attach: &mut dyn FnMut(Vec<u8>) -> Result<i32>) -> Result<OutcomeWire> {
        Ok(match self {
            Outcome::Success { changes } => OutcomeWire::Success {
                changes: changes
                    .into_iter()
                    .map(|change| {
                        let (kind, file) = match change {
                            ChangeOut::Add(file) => ("add", file),
                            ChangeOut::Update(file) => ("update", file),
                            ChangeOut::Remove(file) => ("remove", file),
                        };
                        Ok(ChangeRecordWire {
                            kind,
                            path: file.path,
                            // Decimal text preserves all u64 versions in JavaScript as well as C#.
                            version: file.version.to_string(),
                            contents: file.contents.map(&mut *attach).transpose()?,
                        })
                    })
                    .collect::<Result<_>>()?,
            },
            Outcome::Error { error } => OutcomeWire::Error { error },
        })
    }
}

#[derive(Clone)]
struct Setup {
    target: Target,
    runtime_id: String,
    client_id: String,
    options: ConfigOptions,
}

enum FetcherState {
    Uninitialized(Box<Setup>),
    Ready(Box<Fetcher>),
}

struct Lease {
    fetcher: Option<FetcherState>,
    slot: FetcherSlot,
}

impl Drop for Lease {
    fn drop(&mut self) {
        // The slot is never borrowed across a guest poll. Cancellation returns ownership here.
        self.slot.replace(self.fetcher.take());
    }
}

struct Client {
    slot: FetcherSlot,
    host: host::Host,
    pending: Option<PollFuture>,
    outcome: Option<Outcome>,
}

impl Client {
    fn new(options: Options) -> Result<Self> {
        ensure!(
            options.timeout_ms <= 2_147_483_647,
            "timeout exceeds the common host timer range"
        );
        let url = libdd_common::parse_uri(&options.url)?;
        ensure!(
            matches!(url.scheme_str(), Some("http" | "https")) && url.authority().is_some(),
            "PoC requires an absolute HTTP(S) remote configuration URL"
        );
        let endpoint = Endpoint {
            url,
            timeout_ms: options.timeout_ms,
            api_key: options.api_key.map(Into::into),
            ..Default::default()
        };
        let agentless = if endpoint.api_key.is_some() {
            ensure!(
                endpoint.api_key.as_ref().is_some_and(|key| !key.is_empty()),
                "API key must not be empty"
            );
            let mut config = AgentlessConfig::new(options.hostname.unwrap_or_default(), &endpoint)?;
            if let Some(root) = options.config_root {
                config = config.with_config_root(root.into_bytes());
            }
            if let Some(root) = options.director_root {
                config = config.with_director_root(root.into_bytes());
            }
            Some(config)
        } else {
            ensure!(
                options.hostname.is_none()
                    && options.config_root.is_none()
                    && options.director_root.is_none(),
                "agentless options require an API key"
            );
            None
        };
        let host = host::Host::default();
        let setup = Setup {
            target: Target::new(
                options.service,
                options.env,
                options.app_version,
                options.tags,
                options.process_tags,
            ),
            runtime_id: options.runtime_id,
            client_id: options.client_id,
            options: ConfigOptions {
                invariants: ConfigInvariants {
                    language: options.language,
                    tracer_version: options.tracer_version,
                    endpoint,
                    agentless,
                },
                products: options
                    .products
                    .into_iter()
                    .map(|product| {
                        product
                            .parse()
                            .map_err(|_| anyhow::anyhow!("invalid product {product}"))
                    })
                    .collect::<Result<Vec<RemoteConfigProduct>>>()?,
                capabilities: options.capabilities,
            },
        };
        let fetcher = FetcherState::Uninitialized(Box::new(setup));
        Ok(Self {
            slot: Rc::new(RefCell::new(Some(fetcher))),
            host,
            pending: None,
            outcome: None,
        })
    }

    fn start(&mut self) -> Result<()> {
        ensure!(self.pending.is_none(), "poll already active");
        ensure!(self.outcome.is_none(), "previous result has not been read");
        let fetcher = self.slot.borrow_mut().take().context("client is busy")?;
        let mut lease = Lease {
            fetcher: Some(fetcher),
            slot: self.slot.clone(),
        };
        let host = self.host.clone();
        self.pending = Some(Box::pin(async move {
            if let Some(FetcherState::Uninitialized(setup)) = &lease.fetcher {
                // Keep the setup in the lease until asynchronous initialization succeeds.
                let setup = setup.clone();
                let fetcher = SingleChangesFetcher::new(
                    SimpleFileStorage::default(),
                    setup.target,
                    setup.runtime_id,
                    setup.options,
                    host,
                )
                .await?
                .with_client_id(setup.client_id);
                lease.fetcher = Some(FetcherState::Ready(Box::new(fetcher)));
            }
            let Some(FetcherState::Ready(fetcher)) = lease.fetcher.as_mut() else {
                bail!("missing initialized fetcher")
            };
            let changes = fetcher.fetch_changes::<Vec<u8>>().await?;
            Ok(changes
                .into_iter()
                .map(|change| match change {
                    Change::Add(file) => ChangeOut::Add(ChangedFileOut {
                        path: file.path().to_string(),
                        version: file.version(),
                        contents: Some(file.contents().as_slice().to_vec()),
                    }),
                    Change::Update(file, _) => ChangeOut::Update(ChangedFileOut {
                        path: file.path().to_string(),
                        version: file.version(),
                        contents: Some(file.contents().as_slice().to_vec()),
                    }),
                    Change::Remove(file) => ChangeOut::Remove(ChangedFileOut {
                        path: file.path().to_string(),
                        version: file.version(),
                        contents: None,
                    }),
                })
                .collect())
        }));
        self.drive();
        Ok(())
    }

    fn drive(&mut self) {
        let Some(pending) = &mut self.pending else {
            return;
        };
        if let Poll::Ready(result) = pending
            .as_mut()
            .poll(&mut TaskContext::from_waker(&noop_waker()))
        {
            self.pending = None;
            self.outcome = Some(match result {
                Ok(changes) => Outcome::Success { changes },
                Err(error) => Outcome::Error {
                    error: format!("{error:#}"),
                },
            });
        }
    }

    fn ack(&mut self, path: String, state: ConfigApplyState) -> Result<()> {
        ensure!(
            self.pending.is_none(),
            "cannot acknowledge during an active poll"
        );
        let slot = self.slot.borrow();
        let Some(FetcherState::Ready(fetcher)) = slot.as_ref() else {
            bail!("client is not initialized")
        };
        fetcher
            .fetcher
            .set_config_state(&RemoteConfigPath::parse(&path)?, state);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn injected_client_owns_the_timeout() {
        let mut options: serde_json::Value =
            serde_json::from_str(include_str!("../test/scenario.json")).unwrap();
        options["options"]["language"] = "rust".into();
        options["options"]["url"] = "http://127.0.0.1:8126".into();
        let mut client =
            Client::new(serde_json::from_value(options["options"].take()).unwrap()).unwrap();
        client.start().unwrap();
        let events = client.host.events().unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, host::Event::Http { .. }))
                .count(),
            1
        );
        let timer = events
            .iter()
            .find_map(|event| match event {
                host::Event::Sleep { id, .. } => Some(*id),
                _ => None,
            })
            .expect("the injected host must receive the timeout operation");
        let mut no_buffers = |_: i32| Ok(Vec::new());
        client
            .host
            .complete(
                timer,
                serde_json::from_str::<host::ReplyWire>("{}")
                    .unwrap()
                    .resolve(&mut no_buffers)
                    .unwrap(),
            )
            .unwrap();
        client.drive();
        assert!(
            matches!(client.outcome, Some(Outcome::Error { ref error }) if error.contains("timed out"))
        );
        assert!(
            client.slot.borrow().is_some(),
            "completion must return fetcher ownership"
        );
    }
}

#[derive(Default)]
struct Registry {
    next: i32,
    buffers: HashMap<i32, Vec<u8>>,
    buffer_bytes: usize,
    clients: HashMap<i32, Client>,
    error: String,
}

impl Registry {
    fn id(&mut self) -> Result<i32> {
        self.next = self.next.checked_add(1).context("resource IDs exhausted")?;
        Ok(self.next)
    }

    fn buffer(&mut self, bytes: Vec<u8>) -> Result<i32> {
        ensure!(bytes.len() <= MAX_BUFFER, "buffer exceeds 16 MiB");
        ensure!(
            self.buffer_bytes + bytes.len() <= MAX_BUFFERS,
            "buffer budget exceeds 32 MiB"
        );
        let id = self.id()?;
        self.buffer_bytes += bytes.len();
        self.buffers.insert(id, bytes);
        Ok(id)
    }

    fn decode<T: serde::de::DeserializeOwned>(&self, buffer: i32) -> Result<T> {
        Ok(serde_json::from_slice(
            self.buffers.get(&buffer).context("invalid buffer")?,
        )?)
    }

    fn take_buffer(&mut self, buffer: i32) -> Result<Vec<u8>> {
        let bytes = self
            .buffers
            .remove(&buffer)
            .context("invalid or freed buffer")?;
        self.buffer_bytes -= bytes.len();
        Ok(bytes)
    }

    fn client(&mut self, client: i32) -> Result<&mut Client> {
        self.clients
            .get_mut(&client)
            .context("invalid or closed client")
    }
}

thread_local! {
    // WebAssembly memory isolates this registry per instance; it is not host-process state.
    static REGISTRY: RefCell<Registry> = RefCell::new(Registry::default());
}

fn entry(operation: impl FnOnce(&mut Registry) -> Result<i32>) -> i32 {
    REGISTRY.with_borrow_mut(|registry| match operation(registry) {
        Ok(value) => value,
        Err(error) => {
            registry.error = format!("{error:#}");
            -1
        }
    })
}

mod api {
    use super::*;

    pub fn rc_version() -> i32 {
        generated::ABI_VERSION
    }

    pub fn rc_alloc(length: i32) -> i32 {
        entry(|registry| {
            let length = usize::try_from(length)?;
            ensure!(
                length <= MAX_BUFFER && registry.buffer_bytes + length <= MAX_BUFFERS,
                "buffer budget exceeded"
            );
            registry.buffer(vec![0; length])
        })
    }

    pub fn rc_buffer_ptr(buffer: i32) -> i32 {
        entry(|registry| {
            let bytes = registry.buffers.get(&buffer).context("invalid buffer")?;
            // The ABI returns the wasm32 address bits in an i32, including its high bit.
            let address = u32::try_from(bytes.as_ptr() as usize).context("not a wasm32 address")?;
            Ok(i32::from_ne_bytes(address.to_ne_bytes()))
        })
    }

    pub fn rc_buffer_len(buffer: i32) -> i32 {
        entry(|registry| {
            Ok(i32::try_from(
                registry
                    .buffers
                    .get(&buffer)
                    .context("invalid buffer")?
                    .len(),
            )?)
        })
    }

    pub fn rc_free(buffer: i32) -> i32 {
        entry(|registry| {
            let bytes = registry
                .buffers
                .remove(&buffer)
                .context("invalid or freed buffer")?;
            registry.buffer_bytes -= bytes.len();
            Ok(0)
        })
    }

    pub fn rc_error() -> i32 {
        entry(|registry| registry.buffer(registry.error.as_bytes().to_vec()))
    }

    pub fn rc_create(options: i32) -> i32 {
        entry(|registry| {
            let client = Client::new(registry.decode(options)?)?;
            let id = registry.id()?;
            registry.clients.insert(id, client);
            Ok(id)
        })
    }

    pub fn rc_poll(client: i32) -> i32 {
        entry(|registry| {
            registry.client(client)?.start()?;
            Ok(0)
        })
    }

    pub fn rc_events(client: i32) -> i32 {
        entry(|registry| {
            let events = registry.client(client)?.host.events()?;
            let mut attach = |bytes: Vec<u8>| registry.buffer(bytes);
            let events = host::events_to_wire(events, &mut attach)?;
            registry.buffer(serde_json::to_vec(&events)?)
        })
    }

    pub fn rc_complete(client: i32, operation: i32, reply: i32) -> i32 {
        entry(|registry| {
            // The wire reply is decoded and its body buffer taken before any other check so
            // the guest owns the buffer from entry on, even for a stale or rejected completion.
            let wire: host::ReplyWire = registry.decode(reply)?;
            let mut take = |buffer: i32| registry.take_buffer(buffer);
            let reply = wire.resolve(&mut take)?;
            let client = registry.client(client)?;
            client.host.complete(operation, reply)?;
            client.drive();
            Ok(0)
        })
    }

    pub fn rc_result(client: i32) -> i32 {
        entry(|registry| match registry.client(client)?.outcome.take() {
            Some(outcome) => {
                let mut attach = |bytes: Vec<u8>| registry.buffer(bytes);
                let outcome = outcome.into_wire(&mut attach)?;
                registry.buffer(serde_json::to_vec(&outcome)?)
            }
            None => Ok(0),
        })
    }

    pub fn rc_ack(client: i32, acknowledgement: i32) -> i32 {
        entry(|registry| {
            let acknowledgement = registry.decode::<Acknowledgement>(acknowledgement)?;
            let state = match acknowledgement.state {
                1 => ConfigApplyState::Unacknowledged,
                2 => ConfigApplyState::Acknowledged,
                3 => ConfigApplyState::Error(acknowledgement.error),
                _ => bail!("invalid apply state"),
            };
            registry.client(client)?.ack(acknowledgement.path, state)?;
            Ok(0)
        })
    }

    pub fn rc_cancel(client: i32) -> i32 {
        entry(|registry| {
            let client = registry.client(client)?;
            ensure!(client.pending.is_some(), "no active poll");
            client.pending = None;
            client.outcome = Some(Outcome::Error {
                error: "cancelled".into(),
            });
            Ok(0)
        })
    }

    pub fn rc_close(client: i32) -> i32 {
        entry(|registry| {
            registry
                .clients
                .remove(&client)
                .context("invalid or closed client")?;
            Ok(0)
        })
    }
}

/// Component Model export surface: the `datadog:remote-config/client` interface from
/// `wit/remote-config.wit`. Compiled for wasm32-wasip2 with the `component` feature. The
/// scalar ABI above stays the interface of the wasm32-wasip1 reactor until the hosts migrate.
#[cfg(feature = "component")]
mod component {
    use super::*;

    mod bindings {
        use super::ComponentApi;
        wit_bindgen::generate!({
            path: "wit",
            with: {
                "wasi:random/random@0.2.0": generate,
                "wasi:clocks/monotonic-clock@0.2.0": generate,
                "wasi:io/poll@0.2.0": generate,
            },
        });
        export!(ComponentApi);
    }

    use bindings::exports::datadog::remote_config::client as wit;

    /// Guest-side failure classification for one component call.
    enum GuestError {
        Options(String),
        Handle,
        Protocol(String),
    }

    fn to_wit(error: GuestError) -> wit::RcError {
        match error {
            GuestError::Options(detail) => wit::RcError::InvalidOptions(detail),
            GuestError::Handle => wit::RcError::InvalidHandle,
            GuestError::Protocol(detail) => wit::RcError::Protocol(detail),
        }
    }

    /// Runs one component call to completion. A guest panic aborts the whole host call (the
    /// crate builds with panic=abort), so there is no containment to do here; every failure
    /// the operation reports is classified into a typed RcError.
    fn contained<T>(operation: impl FnOnce() -> Result<T, GuestError>) -> Result<T, wit::RcError> {
        operation().map_err(to_wit)
    }

    fn op_id(id: i32) -> Result<u32, GuestError> {
        u32::try_from(id).map_err(|_| GuestError::Protocol("operation id out of range".into()))
    }

    /// Runs one operation against a live client; a missing handle is InvalidHandle and
    /// everything else the operation reports is a protocol error with detail.
    fn with_client<T>(
        handle: u32,
        operation: impl FnOnce(&mut Client) -> anyhow::Result<T>,
    ) -> Result<T, GuestError> {
        let key = i32::try_from(handle).map_err(|_| GuestError::Handle)?;
        REGISTRY.with_borrow_mut(|registry| {
            let client = registry.clients.get_mut(&key).ok_or(GuestError::Handle)?;
            operation(client).map_err(|error| GuestError::Protocol(format!("{error:#}")))
        })
    }

    fn wit_headers(headers: Vec<(String, String)>) -> Vec<wit::Header> {
        headers
            .into_iter()
            .map(|(name, value)| wit::Header { name, value })
            .collect()
    }

    fn wit_event(event: host::Event) -> Result<wit::HostEvent, GuestError> {
        match event {
            host::Event::Http {
                id,
                method,
                url,
                headers,
                body,
            } => Ok(wit::HostEvent::Http(wit::HttpEvent {
                id: op_id(id)?,
                request: wit::HttpRequest {
                    method,
                    url,
                    headers: wit_headers(headers),
                    body: body.to_vec(),
                },
            })),
            host::Event::Sleep { id, milliseconds } => Ok(wit::HostEvent::Sleep(wit::SleepEvent {
                id: op_id(id)?,
                milliseconds,
            })),
            host::Event::Cancel { id } => Ok(wit::HostEvent::Cancel(op_id(id)?)),
        }
    }

    fn wit_change(change: ChangeOut) -> wit::Change {
        let file = |out: ChangedFileOut| wit::ChangedFile {
            path: out.path,
            version: out.version,
            contents: out.contents,
        };
        match change {
            ChangeOut::Add(out) => wit::Change::Add(file(out)),
            ChangeOut::Update(out) => wit::Change::Update(file(out)),
            ChangeOut::Remove(out) => wit::Change::Remove(file(out)),
        }
    }

    fn wit_outcome(outcome: Outcome) -> wit::PollOutcome {
        match outcome {
            Outcome::Success { changes } => {
                wit::PollOutcome::Ok(changes.into_iter().map(wit_change).collect())
            }
            Outcome::Error { error } => wit::PollOutcome::Error(error),
        }
    }

    /// Validates capability names against the upstream #[non_exhaustive] enum, which travels
    /// as SCREAMING_SNAKE_CASE text exactly as the scalar ABI's JSON does.
    fn internal_options(options: wit::Options) -> Result<Options, GuestError> {
        let capabilities = options
            .capabilities
            .iter()
            .map(|name| {
                serde_json::from_str::<RemoteConfigCapabilities>(name)
                    .map_err(|_| GuestError::Options(format!("invalid capability {name}")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Options {
            client_id: options.client_id,
            runtime_id: options.runtime_id,
            service: options.service,
            env: options.env,
            app_version: options.app_version,
            language: options.language,
            tracer_version: options.tracer_version,
            url: options.url,
            timeout_ms: options.timeout_ms,
            api_key: options.api_key,
            hostname: options.hostname,
            config_root: options.config_root,
            director_root: options.director_root,
            tags: options.tags,
            process_tags: options.process_tags,
            products: options.products,
            capabilities,
        })
    }

    pub struct ComponentApi;

    impl wit::Guest for ComponentApi {
        fn create(options: wit::Options) -> Result<u32, wit::RcError> {
            contained(|| {
                let internal = internal_options(options)?;
                REGISTRY.with_borrow_mut(|registry| {
                    let client = Client::new(internal)
                        .map_err(|error| GuestError::Options(format!("{error:#}")))?;
                    let id = registry
                        .id()
                        .map_err(|error| GuestError::Protocol(format!("{error:#}")))?;
                    registry.clients.insert(id, client);
                    op_id(id)
                })
            })
        }

        fn poll(handle: u32) -> Result<(), wit::RcError> {
            contained(|| with_client(handle, |client| client.start()))
        }

        fn events(handle: u32) -> Result<Vec<wit::HostEvent>, wit::RcError> {
            contained(|| {
                let events = with_client(handle, |client| client.host.events())?;
                events.into_iter().map(wit_event).collect()
            })
        }

        fn complete(
            handle: u32,
            operation: u32,
            completion: wit::Completion,
        ) -> Result<(), wit::RcError> {
            contained(|| {
                let operation = i32::try_from(operation)
                    .map_err(|_| GuestError::Protocol("operation id out of range".into()))?;
                let reply = match completion {
                    wit::Completion::Http(reply) => {
                        let body = reply.body.unwrap_or_default();
                        if body.len() > MAX_BUFFER {
                            return Err(GuestError::Protocol("reply body exceeds 16 MiB".into()));
                        }
                        host::ResolvedReply::http(
                            reply.status,
                            reply
                                .headers
                                .into_iter()
                                .map(|header| (header.name, header.value))
                                .collect(),
                            bytes::Bytes::from(body),
                            reply.error,
                        )
                    }
                    wit::Completion::Timer => host::ResolvedReply::timer(),
                };
                with_client(handle, |client| {
                    client.host.complete(operation, reply)?;
                    client.drive();
                    Ok(())
                })
            })
        }

        fn outcome(handle: u32) -> Result<Option<wit::PollOutcome>, wit::RcError> {
            contained(|| {
                let outcome = with_client(handle, |client| Ok(client.outcome.take()))?;
                Ok(outcome.map(wit_outcome))
            })
        }

        fn ack(handle: u32, acknowledgement: wit::Acknowledgement) -> Result<(), wit::RcError> {
            contained(|| {
                let state = match acknowledgement.state {
                    wit::ApplyState::Unacknowledged => ConfigApplyState::Unacknowledged,
                    wit::ApplyState::Acknowledged => ConfigApplyState::Acknowledged,
                    wit::ApplyState::Fail(error) => ConfigApplyState::Error(error),
                };
                with_client(handle, |client| client.ack(acknowledgement.path, state))
            })
        }

        fn cancel(handle: u32) -> Result<(), wit::RcError> {
            contained(|| {
                with_client(handle, |client| {
                    anyhow::ensure!(client.pending.is_some(), "no active poll");
                    client.pending = None;
                    client.outcome = Some(Outcome::Error {
                        error: "cancelled".into(),
                    });
                    Ok(())
                })
            })
        }

        fn close(handle: u32) -> Result<(), wit::RcError> {
            contained(|| {
                let key = i32::try_from(handle).map_err(|_| GuestError::Handle)?;
                REGISTRY.with_borrow_mut(|registry| {
                    registry.clients.remove(&key).ok_or(GuestError::Handle)?;
                    Ok(())
                })
            })
        }
    }
}
