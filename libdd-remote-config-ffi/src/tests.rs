// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

// The changes must be dropped before the contents, and the tests don't mind holding a lock longer
#![allow(clippy::needless_collect, clippy::significant_drop_tightening)]

use crate::*;
use alloc::sync::Arc;
use core::time::Duration;
use libdd_remote_config::fetch::test_server::RemoteConfigServer;
use libdd_remote_config::{RemoteConfigCapabilities, RemoteConfigPath, Target};
use libdd_types_ffi::VoidResult;
use libdd_types_ffi::endpoint::ddog_endpoint_from_url;
use libdd_types_ffi::handle::{Handle, ToInner};
use libdd_types_ffi::slice::{CharSlice, Slice};
use tokio_util::sync::CancellationToken;

fn slices(strings: &[&'static str]) -> Vec<CharSlice<'static>> {
    strings.iter().map(|s| CharSlice::from(*s)).collect()
}

struct Fixture {
    server: Arc<RemoteConfigServer>,
    _server_runtime: tokio::runtime::Runtime,
    client: *mut RcClient,
    tags: Vec<CharSlice<'static>>,
}

impl Fixture {
    fn new() -> Self {
        let server_runtime = tokio::runtime::Runtime::new().unwrap();
        let server = server_runtime.block_on(async { RemoteConfigServer::spawn() });
        Self {
            server,
            _server_runtime: server_runtime,
            client: core::ptr::null_mut(),
            tags: slices(&["key:value"]),
        }
    }

    fn target(&self, service: &'static str) -> RcTarget<'_> {
        RcTarget {
            service: service.into(),
            env: "env".into(),
            app_version: "1.2.3".into(),
            tags: Slice::new(&self.tags),
            process_tags: Slice::empty(),
        }
    }

    fn create(&mut self, url: &str) -> VoidResult {
        let mut client = core::ptr::null_mut();
        let mut endpoint = ddog_endpoint_from_url(CharSlice::from(url)).unwrap();
        // The 3 s default is too short for the large contents test in debug builds
        endpoint.set_timeout_ms(15_000);
        let config = RcClientConfig {
            language: "dotnet".into(),
            tracer_version: "3.0.0".into(),
            runtime_id: "runtime-id".into(),
            client_id: "client-id".into(),
            target: self.target("first"),
        };
        let result = unsafe { ddog_rc_client_new(&config, &endpoint, &mut client) };
        self.client = client;
        result
    }

    fn set_products(&self, products: &[&'static str]) -> VoidResult {
        let products = slices(products);
        unsafe {
            ddog_rc_client_set_products(
                self.client(),
                Slice::new(&products),
                1 << RemoteConfigCapabilities::ApmTracingCustomTags as u32,
            )
        }
    }

    /// Creates the client, subscribed to `APM_TRACING`.
    fn start(&mut self) {
        let url = self.server.endpoint.url().to_string();
        self.create(&url).unwrap();
        self.set_products(&["APM_TRACING"]).unwrap();
    }

    // The tests only use one reference at a time
    #[allow(clippy::mut_from_ref)]
    fn client(&self) -> &mut RcClient {
        unsafe { &mut *self.client }
    }

    fn add_file(&self, id: &str, services: &[&str], contents: &str) {
        self.add_file_version(id, services, contents, 1);
    }

    fn add_file_version(&self, id: &str, services: &[&str], contents: &str, version: u64) {
        let targets = services
            .iter()
            .map(|s| {
                Arc::new(Target::new(
                    (*s).to_string(),
                    "env".to_string(),
                    "1.2.3".to_string(),
                    vec![],
                    vec![],
                ))
            })
            .collect();
        self.server.files.lock().unwrap().insert(
            RemoteConfigPath::parse(&format!("datadog/2/APM_TRACING/{id}/config")).unwrap(),
            (targets, version, contents.to_string()),
        );
    }

    /// Returns (kind, path, contents) and releases everything.
    fn fetch(&self) -> Vec<(u32, String, Option<String>)> {
        let mut changes = RcChanges::default();
        unsafe { ddog_rc_client_fetch(self.client(), core::ptr::null_mut(), &mut changes) }
            .unwrap();
        let result = unsafe { core::slice::from_raw_parts(changes.ptr, changes.len) }
            .iter()
            .map(|c| unsafe {
                let path =
                    core::str::from_utf8(core::slice::from_raw_parts(c.path_ptr, c.path_len))
                        .unwrap()
                        .to_string();
                let contents = (!c.contents_owner.is_null()).then(|| {
                    String::from_utf8(
                        core::slice::from_raw_parts(c.contents_ptr, c.contents_len).to_vec(),
                    )
                    .unwrap()
                });
                (c.kind, path, contents, c.contents_owner)
            })
            .collect::<Vec<_>>();
        unsafe { ddog_rc_changes_drop(changes) };
        result
            .into_iter()
            .map(|(kind, path, contents, owner)| {
                unsafe { ddog_rc_content_drop(owner) };
                (kind, path, contents)
            })
            .collect()
    }

    fn last_request_state(&self) -> RequestState {
        let request = self.server.last_request.lock().unwrap();
        let client = request.as_ref().unwrap().client.as_ref().unwrap();
        let state = client.state.as_ref().unwrap();
        RequestState {
            service: client.client_tracer.as_ref().unwrap().service.clone(),
            targets_version: state.targets_version,
            config_states: state
                .config_states
                .iter()
                .map(|s| (s.id.clone(), s.apply_state, s.apply_error.clone()))
                .collect(),
            cached_files: request.as_ref().unwrap().cached_target_files.len(),
            error: state.has_error.then(|| state.error.clone()),
        }
    }

    fn respond_once(&self, status: u16, body: impl Into<Vec<u8>>) {
        *self.server.next_response.lock().unwrap() = Some(
            http::Response::builder()
                .status(status)
                .body(libdd_networking::http_common::Body::from(body.into()))
                .unwrap(),
        );
    }

    /// Fetches, expecting an error, and returns its message.
    fn fetch_error(&self) -> String {
        let mut changes = RcChanges::default();
        let VoidResult::Err(err) =
            (unsafe { ddog_rc_client_fetch(self.client(), core::ptr::null_mut(), &mut changes) })
        else {
            panic!("expected an error");
        };
        err.as_ref().to_string()
    }
}

struct RequestState {
    service: String,
    targets_version: u64,
    config_states: Vec<(String, u64, String)>,
    cached_files: usize,
    error: Option<String>,
}

/// An agent response with the given (path, contents, sha256 announced in the targets) files.
fn agent_response(files: &[(&str, &str, &str)]) -> Vec<u8> {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD;
    let targets = serde_json::json!({
        "signed": {
            "custom": { "opaque_backend_state": "state" },
            "targets": files
                .iter()
                .map(|(path, contents, hash)| {
                    let target = serde_json::json!({
                        "custom": { "v": 1 },
                        "hashes": { "sha256": hash },
                        "length": contents.len(),
                    });
                    ((*path).to_string(), target)
                })
                .collect::<serde_json::Map<_, _>>(),
            "version": 7,
        }
    });
    serde_json::to_vec(&serde_json::json!({
        "targets": b64.encode(serde_json::to_vec(&targets).unwrap()),
        "target_files": files.iter().map(|(path, contents, _)| serde_json::json!({
            "path": path, "raw": b64.encode(contents),
        })).collect::<Vec<_>>(),
        "client_configs": files.iter().map(|(path, _, _)| (*path).to_string()).collect::<Vec<_>>(),
    }))
    .unwrap()
}

fn sha256(contents: &str) -> String {
    use sha2::Digest;
    format!("{:x}", sha2::Sha256::digest(contents))
}

impl Drop for Fixture {
    fn drop(&mut self) {
        unsafe { ddog_rc_client_drop(self.client) };
    }
}

const UPSERT: u32 = DDOG_RC_CHANGE_UPSERT;
const REMOVE: u32 = DDOG_RC_CHANGE_REMOVE;

fn path(id: &str) -> String {
    format!("datadog/2/APM_TRACING/{id}/config")
}

#[test]
#[cfg_attr(miri, ignore)]
fn subscribes_to_known_products_and_reports_unknown_ones() {
    let mut fixture = Fixture::new();
    fixture.start();
    assert!(matches!(
        fixture.set_products(&["NOT_A_PRODUCT", "ASM_DD"]),
        VoidResult::Err(_)
    ));
    fixture.fetch();
    let request = fixture.server.last_request.lock().unwrap();
    let client = request.as_ref().unwrap().client.as_ref().unwrap();
    assert_eq!(client.products, ["ASM_DD"]);
    // Capability 15, big endian
    assert_eq!(client.capabilities, [0x80, 0x00]);
}

#[test]
#[cfg_attr(miri, ignore)]
fn delivers_changes_and_apply_states() {
    let mut fixture = Fixture::new();
    fixture.start();

    fixture.add_file("a", &["first"], "{\"a\":1}");
    fixture.add_file("b", &["first"], "{\"b\":1}");
    let mut changes = fixture.fetch();
    changes.sort();
    assert_eq!(
        changes,
        [
            (UPSERT, path("a"), Some("{\"a\":1}".to_string())),
            (UPSERT, path("b"), Some("{\"b\":1}".to_string())),
        ]
    );

    unsafe {
        ddog_rc_client_set_apply_state(
            fixture.client(),
            path("a").as_str().into(),
            2,
            CharSlice::empty(),
        )
        .unwrap();
        ddog_rc_client_set_apply_state(
            fixture.client(),
            path("b").as_str().into(),
            3,
            "broken".into(),
        )
        .unwrap();
    }

    fixture
        .server
        .files
        .lock()
        .unwrap()
        .remove(&RemoteConfigPath::parse(&path("a")).unwrap());
    fixture.add_file("b", &["first"], "{\"b\":2}");
    assert_eq!(
        fixture.fetch(),
        [
            (REMOVE, path("a"), None),
            (UPSERT, path("b"), Some("{\"b\":2}".to_string())),
        ]
    );
    let mut states = fixture.last_request_state().config_states;
    states.sort();
    assert_eq!(
        states,
        [
            ("a".to_string(), 2, String::new()),
            ("b".to_string(), 3, "broken".to_string())
        ]
    );

    // Nothing changed
    assert_eq!(fixture.fetch(), []);
    assert_eq!(
        fixture.last_request_state().config_states,
        [("b".to_string(), 1, String::new())]
    );
}

#[test]
#[cfg_attr(miri, ignore)]
fn rebind_reports_only_differences() {
    let mut fixture = Fixture::new();
    fixture.start();

    fixture.add_file("only_first", &["first"], "1");
    fixture.add_file("shared", &["first", "second"], "2");
    fixture.add_file("only_second", &["second"], "3");
    assert_eq!(fixture.fetch().len(), 2);

    let url = fixture.server.endpoint.url().to_string();
    let target = fixture.target("second");
    let endpoint = ddog_endpoint_from_url(url.as_str().into()).unwrap();
    unsafe { ddog_rc_client_rebind(fixture.client(), &target, Some(&endpoint)) }.unwrap();
    assert_eq!(
        fixture.fetch(),
        [
            (REMOVE, path("only_first"), None),
            (UPSERT, path("only_second"), Some("3".to_string())),
        ]
    );
    let state = fixture.last_request_state();
    assert_eq!(state.service, "second");
    assert_eq!(state.targets_version, 0);
    assert_eq!(state.cached_files, 2);
}

#[test]
#[cfg_attr(miri, ignore)]
fn set_tags_keeps_the_session() {
    let mut fixture = Fixture::new();
    fixture.start();
    fixture.add_file("a", &["first"], "1");
    assert_eq!(fixture.fetch().len(), 1);
    fixture.fetch();
    let targets_version = fixture.last_request_state().targets_version;
    assert_ne!(targets_version, 0);

    let tags = slices(&["key:other"]);
    unsafe { ddog_rc_client_set_tags(fixture.client(), Slice::new(&tags)) }.unwrap();
    assert_eq!(fixture.fetch(), []);
    let request = fixture.server.last_request.lock().unwrap();
    let client = request.as_ref().unwrap().client.as_ref().unwrap();
    let tracer = client.client_tracer.as_ref().unwrap();
    assert_eq!(tracer.tags, ["key:other"]);
    assert_eq!(
        (client.id.as_str(), tracer.runtime_id.as_str()),
        ("client-id", "runtime-id")
    );
    assert_eq!(
        client.state.as_ref().unwrap().targets_version,
        targets_version
    );
}

#[test]
#[cfg_attr(miri, ignore)]
fn contents_outlive_the_client() {
    let mut fixture = Fixture::new();
    fixture.start();
    fixture.add_file("a", &["first"], "contents");

    let mut changes = RcChanges::default();
    unsafe { ddog_rc_client_fetch(fixture.client(), core::ptr::null_mut(), &mut changes) }.unwrap();
    let change = unsafe { &*changes.ptr };
    let (ptr, len, owner) = (
        change.contents_ptr,
        change.contents_len,
        change.contents_owner,
    );
    unsafe {
        ddog_rc_changes_drop(changes);
        ddog_rc_client_drop(fixture.client);
    }
    fixture.client = core::ptr::null_mut();
    assert_eq!(
        unsafe { core::slice::from_raw_parts(ptr, len) },
        b"contents"
    );
    unsafe { ddog_rc_content_drop(owner) };
}

#[test]
#[cfg_attr(miri, ignore)]
fn cancelled_fetch_fails_fast() {
    let mut fixture = Fixture::new();
    // Nothing listens there: the fetch would otherwise fail by itself
    fixture.create("http://127.0.0.1:1").unwrap();
    let token = CancellationToken::new();
    token.cancel();
    let mut handle: Handle<CancellationToken> = token.into();
    let mut changes = RcChanges::default();
    let VoidResult::Err(err) =
        (unsafe { ddog_rc_client_fetch(fixture.client(), &raw mut handle, &mut changes) })
    else {
        panic!("expected an error");
    };
    assert!(err.as_ref().contains("cancelled"), "{}", err.as_ref());
    drop(unsafe { handle.take() });
}

#[test]
#[cfg_attr(miri, ignore)]
fn cancel_aborts_an_ongoing_fetch() {
    let mut fixture = Fixture::new();
    // Accepts connections (in its backlog), but never responds
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    fixture.create(&url).unwrap();
    let token = CancellationToken::new();
    let clone = token.clone();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        clone.cancel();
    });
    let mut handle: Handle<CancellationToken> = token.into();
    let mut changes = RcChanges::default();
    let VoidResult::Err(err) =
        (unsafe { ddog_rc_client_fetch(fixture.client(), &raw mut handle, &mut changes) })
    else {
        panic!("expected an error");
    };
    assert!(err.as_ref().contains("cancelled"), "{}", err.as_ref());
    canceller.join().unwrap();
    drop(unsafe { handle.take() });
}

#[test]
#[cfg_attr(miri, ignore)]
fn reports_unknown_capabilities_after_applying_the_known_ones() {
    let mut fixture = Fixture::new();
    fixture.start();
    let products = slices(&["ASM_DD"]);
    let result = unsafe {
        ddog_rc_client_set_products(
            fixture.client(),
            Slice::new(&products),
            1 << RemoteConfigCapabilities::AsmActivation as u32 | 1 << 63 | 1,
        )
    };
    let VoidResult::Err(err) = result else {
        panic!("expected an error");
    };
    assert!(
        err.as_ref().contains("0x8000000000000001"),
        "{}",
        err.as_ref()
    );
    fixture.fetch();
    let request = fixture.server.last_request.lock().unwrap();
    assert_eq!(
        request
            .as_ref()
            .unwrap()
            .client
            .as_ref()
            .unwrap()
            .capabilities,
        [0x02]
    );
}

#[test]
#[cfg_attr(miri, ignore)]
fn contents_outlive_a_later_update() {
    let mut fixture = Fixture::new();
    fixture.start();
    fixture.add_file("a", &["first"], "v1");
    let mut changes = RcChanges::default();
    unsafe { ddog_rc_client_fetch(fixture.client(), core::ptr::null_mut(), &mut changes) }.unwrap();
    assert_eq!(changes.len, 1);
    let change = unsafe { &*changes.ptr };
    let (ptr, len, owner) = (
        change.contents_ptr,
        change.contents_len,
        change.contents_owner,
    );
    unsafe { ddog_rc_changes_drop(changes) };

    fixture.add_file_version("a", &["first"], "v2 is longer", 2);
    assert_eq!(
        fixture.fetch(),
        [(UPSERT, path("a"), Some("v2 is longer".to_string()))]
    );
    assert_eq!(unsafe { core::slice::from_raw_parts(ptr, len) }, b"v1");
    unsafe { ddog_rc_content_drop(owner) };
}

#[test]
#[cfg_attr(miri, ignore)]
fn delivers_large_contents_intact() {
    let mut fixture = Fixture::new();
    fixture.start();
    // Several times the size of the largest real configs (ASM rules are a few MB)
    let contents = format!("{{\"blob\":\"{}\"}}", "x".repeat(8 * 1024 * 1024));
    fixture.add_file("big", &["first"], &contents);
    let mut changes = RcChanges::default();
    let result =
        unsafe { ddog_rc_client_fetch(fixture.client(), core::ptr::null_mut(), &mut changes) };
    // Not unwrap(), which doesn't show the error, e.g. a timeout
    if let VoidResult::Err(err) = result {
        panic!("{}", err.as_ref());
    }
    assert_eq!(changes.len, 1);
    let change = unsafe { &*changes.ptr };
    assert_eq!(
        unsafe { core::slice::from_raw_parts(change.contents_ptr, change.contents_len) },
        contents.as_bytes()
    );
    unsafe {
        ddog_rc_content_drop(change.contents_owner);
        ddog_rc_changes_drop(changes);
    }
}

#[test]
#[cfg_attr(miri, ignore)]
fn a_file_with_a_wrong_hash_is_not_delivered_and_reported_to_the_agent() {
    let mut fixture = Fixture::new();
    fixture.start();
    let (good, bad) = (path("good"), path("bad"));
    fixture.respond_once(
        200,
        agent_response(&[
            (&good, "{}", &sha256("{}")),
            (&bad, "{}", &sha256("something else")),
        ]),
    );
    assert_eq!(fixture.fetch(), [(UPSERT, good, Some("{}".to_string()))]);

    fixture.fetch();
    let error = fixture.last_request_state().error.unwrap();
    assert!(error.contains(&bad), "{error}");
}

#[test]
#[cfg_attr(miri, ignore)]
fn garbled_and_server_error_responses_fail_and_keep_the_configs() {
    let mut fixture = Fixture::new();
    fixture.start();
    fixture.add_file("a", &["first"], "1");
    assert_eq!(fixture.fetch().len(), 1);

    fixture.respond_once(500, "agent failure");
    assert!(fixture.fetch_error().contains("agent failure"));
    fixture.respond_once(200, "{\"targets\": tru");
    let garbled = fixture.fetch_error();
    fixture.respond_once(
        200,
        &agent_response(&[(&path("a"), "1", &sha256("1"))])[..20],
    );
    let truncated = fixture.fetch_error();
    assert!(
        !garbled.contains("panic") && !truncated.contains("panic"),
        "{garbled} / {truncated}"
    );

    // Still applied: nothing is removed, nor delivered again, and the file is still cached
    assert_eq!(fixture.fetch(), []);
    let state = fixture.last_request_state();
    assert_eq!(state.cached_files, 1);
    // The parse error of the truncated response is reported to the agent
    assert!(state.error.is_some());
}

#[test]
#[cfg_attr(miri, ignore)]
fn agent_404_and_expired_configs_remove_every_config() {
    let mut fixture = Fixture::new();
    fixture.start();
    fixture.add_file("a", &["first"], "1");
    fixture.add_file("b", &["first"], "2");
    assert_eq!(fixture.fetch().len(), 2);

    // e.g. remote configuration disabled in the agent
    fixture.respond_once(404, "");
    let mut changes = fixture.fetch();
    changes.sort();
    assert_eq!(
        changes,
        [(REMOVE, path("a"), None), (REMOVE, path("b"), None)]
    );
    assert_eq!(fixture.fetch().len(), 2);

    // The agent serves from a cache whose signatures expired
    *fixture.server.config_status.lock().unwrap() =
        libdd_trace_protobuf::remoteconfig::ConfigStatus::Expired;
    let mut changes = fixture.fetch();
    changes.sort();
    assert_eq!(
        changes,
        [(REMOVE, path("a"), None), (REMOVE, path("b"), None)]
    );
}
