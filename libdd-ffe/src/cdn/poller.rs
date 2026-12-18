// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use super::transport::{
    MAX_RESPONSE_BODY_BYTES, PollResponse, Transport, TransportFailure, decode_response_body,
};
use super::{CdnEndpoint, ConfigurationSink, FetchFailure};
use crate::rules_based::{Configuration, UniversalFlagConfig};
use futures_util::FutureExt;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};
use tokio_util::sync::CancellationToken;

const MAX_POLL_ATTEMPTS: usize = 3;
#[derive(serde::Deserialize)]
struct ConfigurationResponse<'a> {
    #[serde(borrow, deserialize_with = "deserialize_object")]
    data: ConfigurationResource<'a>,
}

#[derive(serde::Deserialize)]
struct ConfigurationResource<'a> {
    #[serde(rename = "type")]
    _resource_type: ConfigurationResourceType,
    #[serde(borrow)]
    attributes: &'a serde_json::value::RawValue,
}

#[derive(serde::Deserialize)]
#[serde(try_from = "String")]
enum ConfigurationResourceType {
    UniversalFlagConfiguration,
}

impl TryFrom<String> for ConfigurationResourceType {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "universal-flag-configuration" => Ok(Self::UniversalFlagConfiguration),
            _ => Err("invalid resource type"),
        }
    }
}

// This is a CDN contract. Legacy Remote Configuration documents continue to
// use their own parser, which does not require the CDN's format discriminator.
#[derive(serde::Deserialize)]
struct ServerConfiguration {
    #[serde(rename = "format")]
    _format: ServerFormat,
}

#[derive(serde::Deserialize)]
#[serde(try_from = "String")]
enum ServerFormat {
    Server,
}

impl TryFrom<String> for ServerFormat {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "SERVER" => Ok(Self::Server),
            _ => Err("invalid format"),
        }
    }
}

// Derived structs can accept positional arrays. At the CDN JSON boundary,
// require maps while retaining borrowed attributes and unknown-field support.
#[derive(serde::Deserialize)]
#[serde(transparent, bound(deserialize = "T: serde::Deserialize<'de>"))]
struct JsonObject<T>(#[serde(deserialize_with = "deserialize_object")] T);

fn deserialize_object<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    struct ObjectVisitor<T>(std::marker::PhantomData<T>);

    impl<'de, T: serde::Deserialize<'de>> serde::de::Visitor<'de> for ObjectVisitor<T> {
        type Value = T;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a JSON object")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
            T::deserialize(serde::de::value::MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_map(ObjectVisitor(std::marker::PhantomData))
}

#[derive(Clone, Copy)]
#[repr(u8)]
enum WarningCategory {
    Authentication = 1 << 0,
    RetryableHttp = 1 << 1,
    UnexpectedHttp = 1 << 2,
    Request = 1 << 3,
    MalformedPayload = 1 << 4,
    ApplyFailure = 1 << 5,
    UnexpectedException = 1 << 6,
}

#[derive(Default)]
struct WarningSlots(AtomicU8);

impl WarningSlots {
    fn take(&self, category: WarningCategory) -> bool {
        self.0.fetch_or(category as u8, Ordering::Relaxed) & category as u8 == 0
    }

    #[cfg(test)]
    fn reset(&self) {
        self.0.store(0, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub(super) struct PollState {
    etag: Mutex<Option<String>>,
    warnings: WarningSlots,
    poll_count: AtomicU64,
}

impl PollState {
    fn etag(&self) -> Option<String> {
        lock_unpoisoned(&self.etag).clone()
    }

    fn set_etag(&self, etag: Option<String>) {
        *lock_unpoisoned(&self.etag) = etag;
    }
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PollOutcome {
    Success,
    /// Retried within the poll; the duration is the server's minimum delay.
    Retryable(FetchFailure, Duration),
    Stop(FetchFailure),
    Cancelled,
}

pub(super) struct Poller<T: Transport, S: ConfigurationSink> {
    endpoint: CdnEndpoint,
    poll_interval: Duration,
    request_timeout: Duration,
    transport: T,
    sink: S,
    state: Arc<PollState>,
    retry_delay: fn(Duration, usize, f64) -> Duration,
}

impl<T: Transport, S: ConfigurationSink> Poller<T, S> {
    pub(super) fn new(
        endpoint: CdnEndpoint,
        poll_interval: Duration,
        request_timeout: Duration,
        transport: T,
        sink: S,
        state: Arc<PollState>,
    ) -> Self {
        Self {
            endpoint,
            poll_interval,
            request_timeout,
            transport,
            sink,
            state,
            retry_delay,
        }
    }

    pub(super) async fn run(&mut self, cancellation: CancellationToken) {
        loop {
            if cancellation.is_cancelled() {
                return;
            }

            let mut next_poll_delay = self.poll_interval;
            let poll = AssertUnwindSafe(self.poll(&cancellation)).catch_unwind();
            match poll.await {
                Ok(PollOutcome::Cancelled) => return,
                Ok(PollOutcome::Success) => self.sink.confirmed(),
                Ok(PollOutcome::Retryable(failure, delay)) => {
                    self.sink.failed(failure);
                    next_poll_delay = next_poll_delay.max(delay);
                }
                Ok(PollOutcome::Stop(failure)) => self.sink.failed(failure),
                Err(_) => {
                    self.sink.failed(FetchFailure::Internal);
                    self.warn(
                        WarningCategory::UnexpectedException,
                        "Feature Flags agentless polling failed unexpectedly; polling continues",
                    );
                }
            }

            tokio::select! {
                _ = cancellation.cancelled() => return,
                _ = tokio::time::sleep(next_poll_delay) => {}
            }
        }
    }

    async fn poll(&mut self, cancellation: &CancellationToken) -> PollOutcome {
        for attempt in 1..=MAX_POLL_ATTEMPTS {
            let outcome = self.poll_once(cancellation).await;
            let PollOutcome::Retryable(_, retry_after) = outcome else {
                return outcome;
            };
            if attempt == MAX_POLL_ATTEMPTS {
                return outcome;
            }

            let delay =
                (self.retry_delay)(self.poll_interval, attempt, fastrand::f64()).max(retry_after);
            tokio::select! {
                _ = cancellation.cancelled() => return PollOutcome::Cancelled,
                _ = tokio::time::sleep(delay) => {}
            }
        }
        PollOutcome::Stop(FetchFailure::Internal)
    }

    async fn poll_once(&mut self, cancellation: &CancellationToken) -> PollOutcome {
        if cancellation.is_cancelled() {
            return PollOutcome::Cancelled;
        }

        self.state.poll_count.fetch_add(1, Ordering::Relaxed);
        let etag = self.state.etag();
        match self
            .transport
            .get(
                &self.endpoint,
                self.request_timeout,
                etag.as_deref(),
                cancellation,
            )
            .await
        {
            Ok(response) => self.process_response(response),
            Err(TransportFailure::Cancelled) => PollOutcome::Cancelled,
            Err(TransportFailure::BuildRequest) => {
                self.warn(
                    WarningCategory::Request,
                    "Feature Flags agentless request could not be built",
                );
                PollOutcome::Stop(FetchFailure::InvalidRequest)
            }
            Err(TransportFailure::ResponseTooLarge) => {
                self.warn(
                    WarningCategory::MalformedPayload,
                    "Feature Flags agentless response exceeds the 10 MiB limit; keeping the last known configuration",
                );
                PollOutcome::Stop(FetchFailure::ResponseTooLarge)
            }
            Err(TransportFailure::ResponseBody) => {
                self.warn(
                    WarningCategory::Request,
                    "Feature Flags agentless response body was truncated; keeping the last known configuration",
                );
                PollOutcome::Retryable(FetchFailure::TruncatedBody, Duration::ZERO)
            }
            Err(TransportFailure::TimedOut) => {
                self.warn(
                    WarningCategory::Request,
                    "Feature Flags agentless request timed out; keeping the last known configuration",
                );
                PollOutcome::Retryable(FetchFailure::TimedOut, Duration::ZERO)
            }
            Err(TransportFailure::Request) => {
                self.warn(
                    WarningCategory::Request,
                    "Feature Flags agentless request failed; keeping the last known configuration",
                );
                PollOutcome::Retryable(FetchFailure::Request, Duration::ZERO)
            }
        }
    }

    fn process_response(&mut self, response: PollResponse) -> PollOutcome {
        match response.status {
            304 if self.state.etag().is_some() => return PollOutcome::Success,
            304 => return PollOutcome::Stop(FetchFailure::HttpStatus(304)),
            status @ (401 | 403) => {
                self.warn(
                    WarningCategory::Authentication,
                    "Feature Flags agentless endpoint rejected authentication; verify endpoint authentication",
                );
                return PollOutcome::Stop(FetchFailure::Authentication(status));
            }
            200 => {}
            status if is_retryable_status(status) => {
                self.warn(
                    WarningCategory::RetryableHttp,
                    &format!("Feature Flags agentless endpoint returned retryable HTTP {status}"),
                );
                return PollOutcome::Retryable(
                    FetchFailure::HttpStatus(status),
                    response
                        .retry_after
                        .as_deref()
                        .and_then(|value| retry_after(value, SystemTime::now()))
                        .unwrap_or_default(),
                );
            }
            status => {
                self.warn(
                    WarningCategory::UnexpectedHttp,
                    &format!("Feature Flags agentless endpoint returned unexpected HTTP {status}"),
                );
                return PollOutcome::Stop(FetchFailure::HttpStatus(status));
            }
        }

        let body = match decode_response_body(
            &response.body,
            response.content_encoding.as_deref(),
            MAX_RESPONSE_BODY_BYTES,
        ) {
            Ok(body) => body,
            Err(TransportFailure::ResponseTooLarge) => {
                self.warn(
                    WarningCategory::MalformedPayload,
                    "Feature Flags agentless decoded response exceeds the 10 MiB limit; keeping the last known configuration",
                );
                return PollOutcome::Stop(FetchFailure::ResponseTooLarge);
            }
            Err(_) => {
                self.warn(
                    WarningCategory::MalformedPayload,
                    "Feature Flags agentless endpoint returned an invalid response body",
                );
                return PollOutcome::Stop(FetchFailure::InvalidEncoding);
            }
        };

        // The managed endpoint returns a JSON:API resource, not a bare UFC.
        // Validate its type before handing the original attributes bytes to
        // the shared evaluator; malformed resources must not advance the ETag.
        let configuration = match parse_configuration(&body) {
            Ok(configuration) => configuration,
            Err(failure) => {
                self.warn(
                    WarningCategory::MalformedPayload,
                    "Feature Flags agentless endpoint returned malformed configuration",
                );
                return PollOutcome::Stop(failure);
            }
        };

        if self.sink.apply(configuration).is_err() {
            self.warn(
                WarningCategory::ApplyFailure,
                "Feature Flags agentless configuration could not be applied",
            );
            return PollOutcome::Stop(FetchFailure::ApplyFailed);
        }

        // The response has now been parsed and applied. A blank or absent
        // ETag intentionally clears an older value.
        self.state.set_etag(response.etag);
        PollOutcome::Success
    }

    fn warn(&self, category: WarningCategory, message: &str) {
        if self.state.warnings.take(category) {
            tracing::warn!("{message}");
        }
    }
}

fn parse_configuration(body: &[u8]) -> Result<Configuration, FetchFailure> {
    // A data error can come before a syntax error later in the body, e.g. a
    // wrong `type` in a truncated body, so check the whole body on that path.
    let envelope_failure = |error: serde_json::Error| match error.classify() {
        serde_json::error::Category::Data
            if serde_json::from_slice::<serde::de::IgnoredAny>(body).is_ok() =>
        {
            FetchFailure::InvalidEnvelope
        }
        _ => FetchFailure::MalformedJson,
    };
    let JsonObject(response) =
        serde_json::from_slice::<JsonObject<ConfigurationResponse<'_>>>(body)
            .map_err(envelope_failure)?;
    let attributes = response.data.attributes.get();
    serde_json::from_str::<JsonObject<ServerConfiguration>>(attributes)
        .map_err(envelope_failure)?;
    let configuration = UniversalFlagConfig::from_json(attributes.as_bytes().to_vec())
        .map_err(|_| FetchFailure::InvalidConfiguration)?;
    Ok(Configuration::from_server_response(configuration))
}

fn retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    let delay = if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        Duration::from_secs(value.parse().ok()?)
    } else {
        httpdate::parse_http_date(value)
            .ok()?
            .duration_since(now)
            .unwrap_or_default()
    };
    // Reject delays that cannot be represented by the runtime timer.
    std::time::Instant::now().checked_add(delay)?;
    Some(delay)
}

fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500..=599)
}

fn retry_delay(poll_interval: Duration, attempt: usize, random: f64) -> Duration {
    let base = if attempt <= 1 {
        (poll_interval / 6).clamp(Duration::from_secs(2), Duration::from_secs(10))
    } else {
        (poll_interval / 3).clamp(Duration::from_secs(5), Duration::from_secs(30))
    };
    base.mul_f64(0.8 + random.clamp(0.0, 1.0) * 0.4)
        .max(Duration::from_secs(1))
}

#[cfg(test)]
mod tests {
    use super::super::ApplyError;
    use super::super::transport::FetchFuture;
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    const EMPTY_CONFIG: &[u8] = br#"{"data": {
        "type": "universal-flag-configuration",
        "attributes": {
        "createdAt": "2026-05-22T00:00:00.000Z",
        "format": "SERVER",
        "environment": {"name": "test"},
        "flags": {}
    }}}"#;

    struct UnusedTransport;

    impl Transport for UnusedTransport {
        fn get<'a>(
            &'a self,
            _endpoint: &'a CdnEndpoint,
            _timeout: Duration,
            _etag: Option<&'a str>,
            _cancellation: &'a CancellationToken,
        ) -> FetchFuture<'a> {
            Box::pin(async { unreachable!("transport is not used by response-processing tests") })
        }
    }

    struct TestSink {
        fail: AtomicBool,
        panic: AtomicBool,
        applications: AtomicUsize,
        failures: Mutex<Vec<FetchFailure>>,
    }

    struct QueueTransport {
        responses: Mutex<VecDeque<Result<PollResponse, TransportFailure>>>,
        calls: AtomicUsize,
        in_flight: AtomicUsize,
        max_in_flight: AtomicUsize,
    }

    impl QueueTransport {
        fn new(
            responses: impl IntoIterator<Item = Result<PollResponse, TransportFailure>>,
        ) -> Self {
            Self {
                responses: Mutex::new(responses.into_iter().collect()),
                calls: AtomicUsize::new(0),
                in_flight: AtomicUsize::new(0),
                max_in_flight: AtomicUsize::new(0),
            }
        }
    }

    impl Transport for QueueTransport {
        fn get<'a>(
            &'a self,
            _endpoint: &'a CdnEndpoint,
            _timeout: Duration,
            _etag: Option<&'a str>,
            _cancellation: &'a CancellationToken,
        ) -> FetchFuture<'a> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::Relaxed);
                let in_flight = self.in_flight.fetch_add(1, Ordering::Relaxed) + 1;
                self.max_in_flight.fetch_max(in_flight, Ordering::Relaxed);
                tokio::task::yield_now().await;
                let result = lock_unpoisoned(&self.responses)
                    .pop_front()
                    .unwrap_or(Err(TransportFailure::Request));
                self.in_flight.fetch_sub(1, Ordering::Relaxed);
                result
            })
        }
    }

    impl ConfigurationSink for TestSink {
        fn apply(&self, _configuration: Configuration) -> Result<(), ApplyError> {
            self.applications.fetch_add(1, Ordering::Relaxed);
            assert!(!self.panic.load(Ordering::Relaxed), "test sink panics");
            if self.fail.load(Ordering::Relaxed) {
                Err(ApplyError)
            } else {
                Ok(())
            }
        }

        fn failed(&self, failure: FetchFailure) {
            lock_unpoisoned(&self.failures).push(failure);
        }
    }

    fn test_poller(fail_apply: bool) -> Poller<UnusedTransport, TestSink> {
        Poller {
            endpoint: CdnEndpoint::build("http://localhost/custom", "", "", "")
                .expect("test endpoint"),
            poll_interval: Duration::from_secs(30),
            request_timeout: Duration::from_secs(5),
            transport: UnusedTransport,
            sink: TestSink {
                fail: AtomicBool::new(fail_apply),
                panic: AtomicBool::new(false),
                applications: AtomicUsize::new(0),
                failures: Mutex::default(),
            },
            state: Arc::new(PollState::default()),
            retry_delay,
        }
    }

    fn no_retry_delay(_: Duration, _: usize, _: f64) -> Duration {
        Duration::ZERO
    }

    fn response(status: u16, etag: Option<&str>, body: &[u8]) -> PollResponse {
        PollResponse {
            status,
            retry_after: None,
            etag: etag.map(str::to_owned),
            content_encoding: None,
            body: body.to_vec(),
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; safe async retry/poll logic")]
    #[test]
    fn retries_only_transport_timeouts_and_selected_statuses() {
        for status in [408, 429, 500, 503, 599] {
            assert!(is_retryable_status(status), "status {status}");
        }
        for status in [200, 204, 301, 400, 401, 403, 404, 499, 600] {
            assert!(!is_retryable_status(status), "status {status}");
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; safe async retry/poll logic")]
    #[test]
    fn retry_delay_applies_clamps_and_jitter() {
        assert_eq!(
            retry_delay(Duration::from_secs(30), 1, 0.0),
            Duration::from_secs(4)
        );
        assert_eq!(
            retry_delay(Duration::from_secs(30), 1, 1.0),
            Duration::from_secs(6)
        );
        assert_eq!(
            retry_delay(Duration::from_secs(30), 2, 0.0),
            Duration::from_secs(8)
        );
        assert_eq!(
            retry_delay(Duration::from_secs(30), 2, 1.0),
            Duration::from_secs(12)
        );
        assert_eq!(
            retry_delay(Duration::from_secs(1), 1, 0.0),
            Duration::from_millis(1_600)
        );
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; safe async retry/poll logic")]
    #[test]
    fn etag_advances_only_after_parse_and_apply_succeed() {
        let mut poller = test_poller(true);
        poller.state.set_etag(Some("old".to_owned()));

        assert_eq!(
            poller.process_response(response(200, Some("new"), EMPTY_CONFIG)),
            PollOutcome::Stop(FetchFailure::ApplyFailed)
        );
        assert_eq!(poller.state.etag().as_deref(), Some("old"));

        poller.sink.fail.store(false, Ordering::Relaxed);
        assert_eq!(
            poller.process_response(response(200, Some("new"), EMPTY_CONFIG)),
            PollOutcome::Success
        );
        assert_eq!(poller.state.etag().as_deref(), Some("new"));

        assert_eq!(
            poller.process_response(response(200, Some("ignored"), b"not-json")),
            PollOutcome::Stop(FetchFailure::MalformedJson)
        );
        assert_eq!(poller.state.etag().as_deref(), Some("new"));
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; safe async retry/poll logic")]
    #[test]
    fn malformed_jsonapi_resources_keep_the_previous_configuration_and_etag() {
        let mut poller = test_poller(false);
        assert_eq!(
            poller.process_response(response(200, Some("accepted"), EMPTY_CONFIG)),
            PollOutcome::Success
        );
        let valid: serde_json::Value = serde_json::from_slice(EMPTY_CONFIG).unwrap();
        let attributes = valid["data"]["attributes"].clone();
        for malformed in [
            attributes.clone(),
            serde_json::json!({"data": {"type": "other-resource", "attributes": attributes}}),
            serde_json::json!({"data": {"attributes": attributes}}),
            serde_json::json!({"data": {"type": "universal-flag-configuration"}}),
            serde_json::json!({"data": {"type": "universal-flag-configuration", "attributes": null}}),
            serde_json::json!({"data": {"type": "universal-flag-configuration", "attributes": {}}}),
        ] {
            assert_eq!(
                poller.process_response(response(
                    200,
                    Some("rejected"),
                    &serde_json::to_vec(&malformed).unwrap()
                )),
                PollOutcome::Stop(FetchFailure::InvalidEnvelope)
            );
            assert_eq!(poller.state.etag().as_deref(), Some("accepted"));
            assert_eq!(poller.sink.applications.load(Ordering::Relaxed), 1);
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; safe async retry/poll logic")]
    #[test]
    fn jsonapi_requires_objects_and_string_discriminators() {
        let valid: serde_json::Value = serde_json::from_slice(EMPTY_CONFIG).unwrap();
        let attributes = valid["data"]["attributes"].clone();
        let mut object_type = valid.clone();
        object_type["data"]["type"] = serde_json::json!({"universal-flag-configuration": null});
        let mut object_format = valid.clone();
        object_format["data"]["attributes"]["format"] = serde_json::json!({"SERVER": null});
        for malformed in [
            object_type,
            object_format,
            serde_json::json!({"data": ["universal-flag-configuration", attributes]}),
            serde_json::json!([["universal-flag-configuration", attributes]]),
        ] {
            let mut poller = test_poller(false);
            assert_eq!(
                poller.process_response(response(200, Some("accepted"), EMPTY_CONFIG)),
                PollOutcome::Success
            );
            assert_eq!(
                poller.process_response(response(
                    200,
                    Some("malformed"),
                    &serde_json::to_vec(&malformed).unwrap()
                )),
                PollOutcome::Stop(FetchFailure::InvalidEnvelope),
                "{malformed}"
            );
            assert_eq!(poller.state.etag().as_deref(), Some("accepted"));
            assert_eq!(poller.sink.applications.load(Ordering::Relaxed), 1);
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; safe async retry/poll logic")]
    #[test]
    fn jsonapi_accepts_escaped_discriminators_and_unknown_fields() {
        let mut valid: serde_json::Value = serde_json::from_slice(EMPTY_CONFIG).unwrap();
        valid["meta"] = serde_json::json!({"ignored": true});
        valid["data"]["meta"] = serde_json::json!({"ignored": true});
        let body = serde_json::to_string(&valid)
            .unwrap()
            .replace("\"SERVER\"", "\"\\u0053ERVER\"")
            .replace(
                "\"universal-flag-configuration\"",
                "\"universal-flag-\\u0063onfiguration\"",
            );
        let mut poller = test_poller(false);
        assert_eq!(
            poller.process_response(response(200, Some("accepted"), body.as_bytes())),
            PollOutcome::Success
        );
        assert_eq!(poller.state.etag().as_deref(), Some("accepted"));
        assert_eq!(poller.sink.applications.load(Ordering::Relaxed), 1);
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; safe async retry/poll logic")]
    #[test]
    fn configuration_spanning_gzip_members_is_published() {
        fn member(bytes: &[u8]) -> Vec<u8> {
            use std::io::Write;
            let mut encoder =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            encoder.write_all(bytes).unwrap();
            encoder.finish().unwrap()
        }
        let mut poller = test_poller(false);
        let split = EMPTY_CONFIG.len() / 2;
        let mut body = member(&EMPTY_CONFIG[..split]);
        body.extend(member(&EMPTY_CONFIG[split..]));
        let mut update = response(200, Some("new"), &body);
        update.content_encoding = Some("gzip".into());
        assert_eq!(poller.process_response(update), PollOutcome::Success);
        assert_eq!(poller.state.etag().as_deref(), Some("new"));
        assert_eq!(poller.sink.applications.load(Ordering::Relaxed), 1);

        // An invalid suffix must not publish a valid prefix or advance its ETag.
        body.extend_from_slice(b"not gzip");
        let mut update = response(200, Some("rejected"), &body);
        update.content_encoding = Some("gzip".into());
        assert_eq!(
            poller.process_response(update),
            PollOutcome::Stop(FetchFailure::InvalidEncoding)
        );
        assert_eq!(poller.state.etag().as_deref(), Some("new"));
        assert_eq!(poller.sink.applications.load(Ordering::Relaxed), 1);
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; safe async retry/poll logic")]
    #[test]
    fn only_server_format_is_published_and_invalid_formats_keep_the_etag() {
        let mut poller = test_poller(false);
        assert_eq!(
            poller.process_response(response(200, Some("accepted"), EMPTY_CONFIG)),
            PollOutcome::Success
        );
        for format in [
            None,
            Some(serde_json::json!("CLIENT")),
            Some(serde_json::json!(7)),
            Some(serde_json::Value::Null),
        ] {
            let mut payload: serde_json::Value = serde_json::from_slice(EMPTY_CONFIG).unwrap();
            let attributes = payload["data"]["attributes"].as_object_mut().unwrap();
            attributes.remove("format");
            if let Some(format) = format {
                attributes.insert("format".to_owned(), format);
            }
            assert_eq!(
                poller.process_response(response(
                    200,
                    Some("rejected"),
                    &serde_json::to_vec(&payload).unwrap()
                )),
                PollOutcome::Stop(FetchFailure::InvalidEnvelope)
            );
            assert_eq!(poller.state.etag().as_deref(), Some("accepted"));
            assert_eq!(poller.sink.applications.load(Ordering::Relaxed), 1);
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; safe async retry/poll logic")]
    #[test]
    fn retry_after_accepts_seconds_and_http_dates_without_overflow() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        assert_eq!(retry_after(" 10 ", now), Some(Duration::from_secs(10)));
        assert_eq!(retry_after("0", now), Some(Duration::ZERO));
        assert_eq!(
            retry_after(&httpdate::fmt_http_date(now + Duration::from_secs(12)), now),
            Some(Duration::from_secs(12))
        );
        assert_eq!(
            retry_after(&httpdate::fmt_http_date(now - Duration::from_secs(12)), now),
            Some(Duration::ZERO)
        );
        for invalid in [
            "",
            "-1",
            "+1",
            "1.5",
            "later",
            "18446744073709551615",
            "18446744073709551616",
        ] {
            assert_eq!(retry_after(invalid, now), None, "{invalid}");
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; safe async retry/poll logic")]
    #[tokio::test(start_paused = true)]
    async fn server_delay_does_not_reduce_backoff_or_extend_the_attempt_limit() {
        let responses = ["10", "1", "100"].map(|delay| {
            let mut response = response(429, None, b"");
            response.retry_after = Some(delay.to_owned());
            Ok(response)
        });
        let mut poller = retry_test_poller(QueueTransport::new(responses));
        poller.retry_delay = |_, _, _| Duration::from_secs(5);
        let started = tokio::time::Instant::now();
        assert_eq!(
            poller.poll(&CancellationToken::new()).await,
            PollOutcome::Retryable(FetchFailure::HttpStatus(429), Duration::from_secs(100))
        );
        assert_eq!(started.elapsed(), Duration::from_secs(15));
        assert_eq!(poller.transport.calls.load(Ordering::Relaxed), 3);
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; safe async retry/poll logic")]
    #[tokio::test(start_paused = true)]
    async fn final_retry_after_delays_the_next_poll_and_remains_cancellable() {
        // The fourth request starts a new poll. It must wait for both the
        // configured interval and the final response's Retry-After minimum.
        for (retry_after, stop_after, expected_calls) in
            [("100", 99, 3), ("100", 101, 4), ("1", 29, 3), ("1", 31, 4)]
        {
            let mut final_response = response(429, None, b"");
            final_response.retry_after = Some(retry_after.into());
            let mut poller = retry_test_poller(QueueTransport::new([
                Ok(response(503, None, b"")),
                Ok(response(503, None, b"")),
                Ok(final_response),
                Ok(response(200, Some("accepted"), EMPTY_CONFIG)),
            ]));
            poller.retry_delay = no_retry_delay;
            let cancellation = CancellationToken::new();
            let stop = cancellation.clone();
            let started = tokio::time::Instant::now();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(stop_after)).await;
                stop.cancel();
            });
            poller.run(cancellation).await;
            assert_eq!(started.elapsed(), Duration::from_secs(stop_after));
            assert_eq!(
                poller.transport.calls.load(Ordering::Relaxed),
                expected_calls
            );
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; safe async retry/poll logic")]
    #[tokio::test(start_paused = true)]
    async fn cancellation_interrupts_a_server_requested_wait() {
        let mut response = response(503, None, b"");
        response.retry_after = Some("3600".to_owned());
        let mut poller = retry_test_poller(QueueTransport::new([Ok(response)]));
        let cancellation = CancellationToken::new();
        let stop = cancellation.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            stop.cancel();
        });
        assert_eq!(poller.poll(&cancellation).await, PollOutcome::Cancelled);
        assert_eq!(poller.transport.calls.load(Ordering::Relaxed), 1);
    }

    fn retry_test_poller(transport: QueueTransport) -> Poller<QueueTransport, TestSink> {
        Poller::new(
            CdnEndpoint::custom("http://localhost/config").unwrap(),
            Duration::from_secs(30),
            Duration::from_secs(5),
            transport,
            TestSink {
                fail: AtomicBool::new(false),
                panic: AtomicBool::new(false),
                applications: AtomicUsize::new(0),
                failures: Mutex::default(),
            },
            Arc::new(PollState::default()),
        )
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; safe async retry/poll logic")]
    #[test]
    fn non_200_responses_are_never_decoded() {
        let mut poller = test_poller(false);
        poller.state.set_etag(Some("current".to_owned()));
        assert_eq!(
            poller.process_response(response(304, Some("ignored"), b"not-json")),
            PollOutcome::Success
        );
        assert_eq!(poller.state.etag().as_deref(), Some("current"));
        assert_eq!(
            poller.process_response(response(401, None, EMPTY_CONFIG)),
            PollOutcome::Stop(FetchFailure::Authentication(401))
        );
        assert_eq!(poller.state.etag().as_deref(), Some("current"));
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; safe async retry/poll logic")]
    #[test]
    fn a_304_without_an_accepted_etag_does_not_confirm_configuration() {
        let mut poller = test_poller(false);
        assert_eq!(
            poller.process_response(response(304, None, b"")),
            PollOutcome::Stop(FetchFailure::HttpStatus(304))
        );
        assert_eq!(poller.sink.applications.load(Ordering::Relaxed), 0);
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; safe async retry/poll logic")]
    #[test]
    fn warning_categories_are_suppressed_independently() {
        let warnings = WarningSlots::default();
        assert!(warnings.take(WarningCategory::Request));
        assert!(!warnings.take(WarningCategory::Request));
        assert!(warnings.take(WarningCategory::UnexpectedHttp));
        assert!(!warnings.take(WarningCategory::UnexpectedHttp));
        warnings.reset();
        assert!(warnings.take(WarningCategory::Request));
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; safe async retry/poll logic")]
    #[tokio::test]
    async fn a_poll_retries_three_times_without_overlapping_requests() {
        let transport = QueueTransport::new([
            Ok(response(503, None, b"ignored")),
            Err(TransportFailure::TimedOut),
            Ok(response(200, Some("accepted"), EMPTY_CONFIG)),
        ]);
        let state = Arc::new(PollState::default());
        let mut poller = Poller {
            endpoint: CdnEndpoint::build("http://localhost/custom", "", "", "")
                .expect("test endpoint"),
            poll_interval: Duration::from_secs(30),
            request_timeout: Duration::from_secs(5),
            transport,
            sink: TestSink {
                fail: AtomicBool::new(false),
                panic: AtomicBool::new(false),
                applications: AtomicUsize::new(0),
                failures: Mutex::default(),
            },
            state: Arc::clone(&state),
            retry_delay: no_retry_delay,
        };

        assert_eq!(
            poller.poll(&CancellationToken::new()).await,
            PollOutcome::Success
        );
        assert_eq!(poller.transport.calls.load(Ordering::Relaxed), 3);
        assert_eq!(poller.transport.max_in_flight.load(Ordering::Relaxed), 1);
        assert_eq!(state.poll_count.load(Ordering::Relaxed), 3);
        assert_eq!(state.etag().as_deref(), Some("accepted"));
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; safe async retry/poll logic")]
    #[tokio::test]
    async fn cancellation_before_a_poll_prevents_the_first_request() {
        let transport = QueueTransport::new([]);
        let mut poller = Poller {
            endpoint: CdnEndpoint::build("http://localhost/custom", "", "", "")
                .expect("test endpoint"),
            poll_interval: Duration::from_secs(30),
            request_timeout: Duration::from_secs(5),
            transport,
            sink: TestSink {
                fail: AtomicBool::new(false),
                panic: AtomicBool::new(false),
                applications: AtomicUsize::new(0),
                failures: Mutex::default(),
            },
            state: Arc::new(PollState::default()),
            retry_delay: no_retry_delay,
        };
        let cancellation = CancellationToken::new();
        cancellation.cancel();

        assert_eq!(poller.poll(&cancellation).await, PollOutcome::Cancelled);
        assert_eq!(poller.transport.calls.load(Ordering::Relaxed), 0);
    }

    fn gzip_response(body: &[u8]) -> PollResponse {
        let mut response = response(200, Some("rejected"), body);
        response.content_encoding = Some("gzip".into());
        response
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; safe async retry/poll logic")]
    #[tokio::test(start_paused = true)]
    async fn each_failed_poll_reaches_the_sink_with_its_failure() {
        let invalid_configuration = br#"{"data": {
            "type": "universal-flag-configuration",
            "attributes": {"format": "SERVER", "flags": 7}
        }}"#;
        let wrong_type = br#"{"data": {"type": "other-resource", "attributes": {}}}"#;
        // Retryable failures are reported once, after the last attempt.
        let retried = |result: fn() -> Result<PollResponse, TransportFailure>| {
            std::iter::repeat_with(result)
                .take(MAX_POLL_ATTEMPTS)
                .collect::<Vec<_>>()
        };
        let once = |result| vec![result];
        let cases = [
            (
                "unbuildable request",
                once(Err(TransportFailure::BuildRequest)),
                FetchFailure::InvalidRequest,
            ),
            (
                "timeout",
                retried(|| Err(TransportFailure::TimedOut)),
                FetchFailure::TimedOut,
            ),
            (
                "connection failure",
                retried(|| Err(TransportFailure::Request)),
                FetchFailure::Request,
            ),
            (
                "truncated body",
                retried(|| Err(TransportFailure::ResponseBody)),
                FetchFailure::TruncatedBody,
            ),
            (
                "oversized body",
                once(Err(TransportFailure::ResponseTooLarge)),
                FetchFailure::ResponseTooLarge,
            ),
            (
                "HTTP 503",
                retried(|| Ok(response(503, None, b""))),
                FetchFailure::HttpStatus(503),
            ),
            (
                "HTTP 404",
                once(Ok(response(404, None, b""))),
                FetchFailure::HttpStatus(404),
            ),
            (
                "HTTP 401",
                once(Ok(response(401, None, b""))),
                FetchFailure::Authentication(401),
            ),
            (
                "HTTP 403",
                once(Ok(response(403, None, b""))),
                FetchFailure::Authentication(403),
            ),
            (
                "304 without an accepted ETag",
                once(Ok(response(304, None, b""))),
                FetchFailure::HttpStatus(304),
            ),
            (
                "invalid gzip",
                once(Ok(gzip_response(b"not gzip"))),
                FetchFailure::InvalidEncoding,
            ),
            (
                "truncated JSON",
                once(Ok(response(200, None, &EMPTY_CONFIG[..40]))),
                FetchFailure::MalformedJson,
            ),
            (
                "not JSON",
                once(Ok(response(200, None, b"<html>"))),
                FetchFailure::MalformedJson,
            ),
            (
                "bare UFC",
                once(Ok(response(200, None, br#"{"flags": {}}"#))),
                FetchFailure::InvalidEnvelope,
            ),
            (
                "wrong resource type",
                once(Ok(response(200, None, wrong_type))),
                FetchFailure::InvalidEnvelope,
            ),
            (
                "invalid flags",
                once(Ok(response(200, None, invalid_configuration))),
                FetchFailure::InvalidConfiguration,
            ),
            (
                "truncated body with a wrong type",
                once(Ok(response(200, None, &wrong_type[..35]))),
                FetchFailure::MalformedJson,
            ),
            (
                "plain text",
                once(Ok(response(200, None, b"404 Not Found"))),
                FetchFailure::MalformedJson,
            ),
            (
                "unterminated array",
                once(Ok(response(200, None, b"[1,2"))),
                FetchFailure::MalformedJson,
            ),
            (
                "decoded body too large",
                once(Ok(gzip_response(&gzip(&vec![
                    b' ';
                    MAX_RESPONSE_BODY_BYTES + 1
                ])))),
                FetchFailure::ResponseTooLarge,
            ),
            (
                "different failures on each attempt",
                vec![
                    Err(TransportFailure::TimedOut),
                    Err(TransportFailure::Request),
                    Ok(response(503, None, b"")),
                ],
                FetchFailure::HttpStatus(503),
            ),
        ];
        for (name, results, expected) in cases {
            let attempts = results.len();
            let (failures, calls) = poll_failures(results, Sink::Ok).await;
            assert_eq!(failures, [expected], "{name}");
            assert_eq!(calls, attempts, "{name}: attempts");
        }
        let accepted = || [Ok(response(200, None, EMPTY_CONFIG))];
        assert_eq!(
            poll_failures(accepted(), Sink::Fail).await,
            (vec![FetchFailure::ApplyFailed], 1)
        );
        assert_eq!(
            poll_failures(accepted(), Sink::Panic).await,
            (vec![FetchFailure::Internal], 1)
        );
        assert_eq!(
            poll_failures([Err(TransportFailure::Cancelled)], Sink::Ok).await,
            (vec![], 1)
        );
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    enum Sink {
        Ok,
        Fail,
        Panic,
    }

    /// Runs one poll and returns the failures reported to the sink, and the
    /// number of requests.
    async fn poll_failures(
        results: impl IntoIterator<Item = Result<PollResponse, TransportFailure>>,
        sink: Sink,
    ) -> (Vec<FetchFailure>, usize) {
        let mut poller = retry_test_poller(QueueTransport::new(results));
        poller.retry_delay = no_retry_delay;
        poller
            .sink
            .fail
            .store(matches!(sink, Sink::Fail), Ordering::Relaxed);
        poller
            .sink
            .panic
            .store(matches!(sink, Sink::Panic), Ordering::Relaxed);
        let cancellation = CancellationToken::new();
        let stop = cancellation.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            stop.cancel();
        });
        poller.run(cancellation).await;
        (
            std::mem::take(&mut *lock_unpoisoned(&poller.sink.failures)),
            poller.transport.calls.load(Ordering::Relaxed),
        )
    }
}
