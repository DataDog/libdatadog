// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use super::{
    FfeFlagEvaluationBatch, FfeFlagEvaluationBatchV2, encode_flag_evaluation_payloads,
    encode_flag_evaluation_payloads_v2,
};
use http::Method;
use http::header::HeaderValue;
use http::uri::PathAndQuery;
use libdd_capabilities::{Bytes, HttpClientCapability, SleepCapability};
use libdd_host_identity::entity_id::EntityHeadersExt;
use libdd_networking::endpoint::EndpointExt;
use libdd_types::Endpoint;
use std::time::Duration;

/// EVP proxy path for FFE flag evaluation intake.
pub const EVP_FLAGEVALUATION_PATH: &str = "/evp_proxy/v2/api/v2/flagevaluation";
/// EVP subdomain header name.
pub const EVP_SUBDOMAIN_HEADER: &str = "X-Datadog-EVP-Subdomain";
/// EVP subdomain that routes requests to event-platform intake.
pub const EVP_SUBDOMAIN_VALUE: &str = "event-platform-intake";
const EVP_ORIGIN_HEADER: &str = "DD-EVP-ORIGIN";
const EVP_ORIGIN_VERSION_HEADER: &str = "DD-EVP-ORIGIN-VERSION";
/// Agent EVP proxy uncompressed request-body limit.
///
/// Revalidated against `DataDog/datadog-agent` on 2026-07-01:
/// `pkg/config/setup/apm.go` defaults `evp_proxy_config.max_payload_size` to
/// `10*1024*1024`; `comp/trace/config/impl/setup.go` copies that value into
/// `EVPProxy.MaxPayloadSize`; and `pkg/trace/api/evp_proxy.go` enforces it via
/// `apiutil.NewLimitedReader`.
pub const EVP_PAYLOAD_SIZE_LIMIT: usize = 10 * 1024 * 1024;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct FlagEvaluationEvpSendConfig {
    user_agent: String,
    origin: Option<String>,
    origin_version: Option<String>,
    payload_size_limit: usize,
}

impl FlagEvaluationEvpSendConfig {
    /// Creates a send configuration without producer identity metadata.
    pub fn new(user_agent: impl Into<String>) -> Self {
        Self {
            user_agent: user_agent.into(),
            origin: None,
            origin_version: None,
            payload_size_limit: EVP_PAYLOAD_SIZE_LIMIT,
        }
    }

    /// Adds producer identity when it is non-empty and valid as an HTTP header value.
    /// Invalid metadata is omitted so it cannot prevent payload delivery.
    pub fn with_origin(mut self, origin: impl AsRef<str>) -> Self {
        self.origin = optional_valid_header_value(origin);
        self
    }

    /// Adds producer version when it is non-empty and valid as an HTTP header value.
    /// Invalid metadata is omitted so it cannot prevent payload delivery.
    pub fn with_origin_version(mut self, origin_version: impl AsRef<str>) -> Self {
        self.origin_version = optional_valid_header_value(origin_version);
        self
    }

    pub fn with_payload_size_limit(mut self, payload_size_limit: usize) -> Self {
        self.payload_size_limit = payload_size_limit;
        self
    }
}

fn optional_valid_header_value(value: impl AsRef<str>) -> Option<String> {
    let value = value.as_ref();
    if value.trim().is_empty() {
        return None;
    }
    HeaderValue::try_from(value).ok().map(|_| value.to_owned())
}

/// Build the Agent EVP proxy endpoint for FFE flag evaluation intake.
///
/// This preserves the base endpoint's scheme, authority, timeout, and test
/// token while swapping the path to `/evp_proxy/v2/api/v2/flagevaluation`.
/// Agentless submission is not wired yet, so API-key endpoints are rejected
/// until this sender grows direct intake routing.
pub fn flagevaluation_agent_proxy_endpoint(base: &Endpoint) -> Option<Endpoint> {
    if base.api_key().is_some() {
        return None;
    }

    let mut parts = base.url().clone().into_parts();
    parts.path_and_query = Some(PathAndQuery::from_static(EVP_FLAGEVALUATION_PATH));
    let url = http::Uri::from_parts(parts).ok()?;
    Some(base.clone().with_url(url))
}

/// POST a structured FFE flag evaluation batch through the Agent EVP proxy.
///
/// Returns the payload-build result after all generated payloads have been
/// attempted. HTTP failures are logged and dropped, matching the fire-and-forget
/// SDK behavior.
pub async fn send_flag_evaluation_batch<C: HttpClientCapability + SleepCapability>(
    client: &C,
    endpoint: &Endpoint,
    batch: FfeFlagEvaluationBatch,
    config: &FlagEvaluationEvpSendConfig,
) -> Option<super::FlagEvaluationEvpPayloadBuildResult> {
    let result = match encode_flag_evaluation_payloads(batch, config.payload_size_limit) {
        Ok(result) => result,
        Err(e) => {
            tracing::debug!("ffe flagevaluation sender failed to encode batch payload: {e:?}");
            return None;
        }
    };

    if result.dropped_oversized_rows > 0 {
        tracing::warn!(
            "ffe flagevaluation sender dropped {} flag evaluation row(s) because they exceeded the {} byte EVP payload limit after degradation",
            result.dropped_oversized_rows,
            config.payload_size_limit
        );
    }

    for payload in &result.payloads {
        send_payload(client, endpoint, payload.clone(), config).await;
    }

    Some(result)
}

/// POST an environment-aware flag evaluation batch through the Agent EVP proxy.
pub async fn send_flag_evaluation_batch_v2<C: HttpClientCapability + SleepCapability>(
    client: &C,
    endpoint: &Endpoint,
    batch: FfeFlagEvaluationBatchV2,
    config: &FlagEvaluationEvpSendConfig,
) -> Option<super::FlagEvaluationEvpPayloadBuildResult> {
    let result = match encode_flag_evaluation_payloads_v2(batch, config.payload_size_limit) {
        Ok(result) => result,
        Err(e) => {
            tracing::debug!("ffe flagevaluation sender failed to encode batch payload: {e:?}");
            return None;
        }
    };

    if result.dropped_oversized_rows > 0 {
        tracing::warn!(
            "ffe flagevaluation sender dropped {} flag evaluation row(s) because they exceeded the {} byte EVP payload limit after degradation",
            result.dropped_oversized_rows,
            config.payload_size_limit
        );
    }

    for payload in &result.payloads {
        send_payload(client, endpoint, payload.clone(), config).await;
    }

    Some(result)
}

async fn send_payload<C: HttpClientCapability + SleepCapability>(
    client: &C,
    endpoint: &Endpoint,
    payload: String,
    config: &FlagEvaluationEvpSendConfig,
) {
    let builder = match endpoint.to_request_builder(&config.user_agent) {
        Ok(b) => b.with_entity_headers(),
        Err(e) => {
            tracing::debug!("ffe flagevaluation sender failed to build request: {e:?}");
            return;
        }
    };

    let mut builder = builder
        .method(Method::POST)
        .header("Content-Type", "application/json")
        .header(EVP_SUBDOMAIN_HEADER, EVP_SUBDOMAIN_VALUE);
    if let Some(origin) = &config.origin {
        builder = builder.header(EVP_ORIGIN_HEADER, origin.as_str());
    }
    if let Some(origin_version) = &config.origin_version {
        builder = builder.header(EVP_ORIGIN_VERSION_HEADER, origin_version.as_str());
    }

    let req = match builder.body(Bytes::from(payload)) {
        Ok(r) => r,
        Err(e) => {
            tracing::debug!("ffe flagevaluation sender failed to construct request body: {e:?}");
            return;
        }
    };

    let timeout = Duration::from_millis(endpoint.timeout_ms());
    let response = tokio::select! {
        biased;
        result = client.request(req) => result,
        _ = client.sleep(timeout) => {
            tracing::debug!("ffe flagevaluation sender request timed out after {timeout:?}");
            return;
        }
    };

    match response {
        Ok(resp) => {
            let status = resp.status();
            if !status.is_success() {
                let body_preview = truncate(resp.body().as_ref(), 256);
                tracing::warn!(
                    "ffe flagevaluation sender non-2xx response {status}: {body_preview}"
                );
            } else {
                tracing::debug!(
                    "ffe flagevaluation sender sent flag evaluation batch, status={status}"
                );
            }
        }
        Err(e) => {
            tracing::debug!("ffe flagevaluation sender request failed: {e:?}");
        }
    }
}

fn truncate(bytes: &[u8], cap: usize) -> String {
    let take = bytes.len().min(cap);
    String::from_utf8_lossy(&bytes[..take]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::FfeTelemetryContext;
    use httpmock::MockServer;
    use libdd_capabilities::{HttpError, MaybeSend};
    use libdd_capabilities_impl::NativeCapabilities;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::future;

    use super::super::{
        AllocationKey, ContextDD, EvalError, FfeFlagEvaluationEvent, FlagEvalEventContext, FlagKey,
        MAX_EVENTS_PER_POST, TargetingRuleKey, VariantKey,
    };

    use crate::test_logging::{captured_logs, start_log_capture};

    fn context() -> FfeTelemetryContext {
        FfeTelemetryContext {
            service: "svc".to_owned(),
            env: "prod".to_owned(),
            version: "1".to_owned(),
        }
    }

    fn full_event() -> FfeFlagEvaluationEvent {
        FfeFlagEvaluationEvent {
            timestamp: 1_700_000_000_000,
            flag: FlagKey {
                key: "my-flag".to_owned(),
            },
            first_evaluation: 1_699_999_990_000,
            last_evaluation: 1_700_000_000_000,
            evaluation_count: 42,
            variant: Some(VariantKey {
                key: "on".to_owned(),
            }),
            allocation: Some(AllocationKey {
                key: "alloc-a".to_owned(),
            }),
            targeting_key: Some("user-123".to_owned()),
            targeting_rule: Some(TargetingRuleKey {
                key: "rule-1".to_owned(),
            }),
            context: Some(FlagEvalEventContext {
                evaluation: Some(
                    serde_json::to_string(&{
                        let mut m = BTreeMap::new();
                        m.insert("plan".to_owned(), json!("premium"));
                        m
                    })
                    .unwrap(),
                ),
                dd: Some(ContextDD {
                    service: "frontend".to_owned(),
                }),
            }),
            error: Some(EvalError {
                message: "boom".to_owned(),
            }),
            runtime_default_used: true,
            features: None,
            observe_full_evaluation_data: true,
            is_degraded: false,
            field_omissions: Default::default(),
        }
    }

    fn endpoint_for(server: &MockServer) -> Endpoint {
        Endpoint::from_url(server.url("/").parse().unwrap())
    }

    fn send_config_without_producer_identity() -> FlagEvaluationEvpSendConfig {
        FlagEvaluationEvpSendConfig::new("libdd-ffe-test/0.0.0")
    }

    fn send_config_with_producer_identity() -> FlagEvaluationEvpSendConfig {
        send_config_without_producer_identity()
            .with_origin("libdd-ffe-test-origin")
            .with_origin_version("1.2.3")
    }

    fn batch() -> FfeFlagEvaluationBatch {
        FfeFlagEvaluationBatch {
            context: context(),
            flag_evaluations: vec![full_event()],
        }
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn posts_to_evp_proxy() {
        let server = MockServer::start_async().await;
        let mock = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST)
                    .path(EVP_FLAGEVALUATION_PATH)
                    .header(EVP_SUBDOMAIN_HEADER, EVP_SUBDOMAIN_VALUE)
                    .header("content-type", "application/json")
                    .header("user-agent", "libdd-ffe-test/0.0.0")
                    .header(EVP_ORIGIN_HEADER, "libdd-ffe-test-origin")
                    .header(EVP_ORIGIN_VERSION_HEADER, "1.2.3");
                then.status(202);
            })
            .await;

        let ep = flagevaluation_agent_proxy_endpoint(&endpoint_for(&server)).unwrap();
        let client = NativeCapabilities::new_client();

        send_flag_evaluation_batch(&client, &ep, batch(), &send_config_with_producer_identity())
            .await;

        mock.assert_async().await;
        assert_eq!(mock.calls_async().await, 1);
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn posts_without_optional_producer_identity() {
        let server = MockServer::start_async().await;
        let mock = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST)
                    .path(EVP_FLAGEVALUATION_PATH)
                    .header_missing(EVP_ORIGIN_HEADER)
                    .header_missing(EVP_ORIGIN_VERSION_HEADER);
                then.status(202);
            })
            .await;

        let ep = flagevaluation_agent_proxy_endpoint(&endpoint_for(&server)).unwrap();
        let client = NativeCapabilities::new_client();
        let config = FlagEvaluationEvpSendConfig::new("user-agent")
            .with_origin(" \t ")
            .with_origin_version("");

        send_flag_evaluation_batch(&client, &ep, batch(), &config).await;

        mock.assert_calls_async(1).await;
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn posts_valid_producer_identity_headers_independently() {
        let server = MockServer::start_async().await;
        let origin_only = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST)
                    .path(EVP_FLAGEVALUATION_PATH)
                    .header(EVP_ORIGIN_HEADER, "producer-a")
                    .header_missing(EVP_ORIGIN_VERSION_HEADER);
                then.status(202);
            })
            .await;
        let version_only = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST)
                    .path(EVP_FLAGEVALUATION_PATH)
                    .header_missing(EVP_ORIGIN_HEADER)
                    .header(EVP_ORIGIN_VERSION_HEADER, "1.2.3");
                then.status(202);
            })
            .await;

        let ep = flagevaluation_agent_proxy_endpoint(&endpoint_for(&server)).unwrap();
        let client = NativeCapabilities::new_client();
        let origin_config =
            FlagEvaluationEvpSendConfig::new("user-agent").with_origin("producer-a");
        let version_config =
            FlagEvaluationEvpSendConfig::new("user-agent").with_origin_version("1.2.3");

        send_flag_evaluation_batch(&client, &ep, batch(), &origin_config).await;
        send_flag_evaluation_batch(&client, &ep, batch(), &version_config).await;

        origin_only.assert_calls_async(1).await;
        version_only.assert_calls_async(1).await;
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn omits_invalid_producer_identity_without_dropping_payload() {
        let server = MockServer::start_async().await;
        let invalid_origin = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST)
                    .path(EVP_FLAGEVALUATION_PATH)
                    .header_missing(EVP_ORIGIN_HEADER)
                    .header(EVP_ORIGIN_VERSION_HEADER, "1.2.3");
                then.status(202);
            })
            .await;
        let invalid_version = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST)
                    .path(EVP_FLAGEVALUATION_PATH)
                    .header(EVP_ORIGIN_HEADER, "producer-a")
                    .header_missing(EVP_ORIGIN_VERSION_HEADER);
                then.status(202);
            })
            .await;

        let ep = flagevaluation_agent_proxy_endpoint(&endpoint_for(&server)).unwrap();
        let client = NativeCapabilities::new_client();
        let invalid_origin_config = FlagEvaluationEvpSendConfig::new("user-agent")
            .with_origin("invalid\norigin")
            .with_origin_version("1.2.3");
        let invalid_version_config = FlagEvaluationEvpSendConfig::new("user-agent")
            .with_origin("producer-a")
            .with_origin_version("invalid\nversion");

        send_flag_evaluation_batch(&client, &ep, batch(), &invalid_origin_config).await;
        send_flag_evaluation_batch(&client, &ep, batch(), &invalid_version_config).await;

        invalid_origin.assert_calls_async(1).await;
        invalid_version.assert_calls_async(1).await;
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn splits_large_batches_before_posting() {
        let server = MockServer::start_async().await;
        let mock = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST)
                    .path(EVP_FLAGEVALUATION_PATH)
                    .header(EVP_SUBDOMAIN_HEADER, EVP_SUBDOMAIN_VALUE)
                    .header("content-type", "application/json");
                then.status(202);
            })
            .await;

        let ep = flagevaluation_agent_proxy_endpoint(&endpoint_for(&server)).unwrap();
        let client = NativeCapabilities::new_client();
        let mut batch = batch();
        let event = batch.flag_evaluations[0].clone();
        batch.flag_evaluations = vec![event; MAX_EVENTS_PER_POST * 2 + 1];

        send_flag_evaluation_batch(
            &client,
            &ep,
            batch,
            &send_config_without_producer_identity(),
        )
        .await;

        mock.assert_calls_async(3).await;
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn send_batch_splits_posts_by_encoded_byte_limit() {
        let server = MockServer::start_async().await;
        let mock = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST)
                    .path(EVP_FLAGEVALUATION_PATH)
                    .header(EVP_SUBDOMAIN_HEADER, EVP_SUBDOMAIN_VALUE)
                    .header("content-type", "application/json");
                then.status(202);
            })
            .await;

        let ep = flagevaluation_agent_proxy_endpoint(&endpoint_for(&server)).unwrap();
        let client = NativeCapabilities::new_client();
        let mut batch = batch();
        let event = batch.flag_evaluations[0].clone();
        batch.flag_evaluations = vec![event; 3];
        let one_event_limit = encode_flag_evaluation_payloads(
            FfeFlagEvaluationBatch {
                context: context(),
                flag_evaluations: vec![batch.flag_evaluations[0].clone()],
            },
            usize::MAX,
        )
        .unwrap()
        .payloads
        .into_iter()
        .next()
        .unwrap()
        .len();
        let config =
            send_config_without_producer_identity().with_payload_size_limit(one_event_limit);

        send_flag_evaluation_batch(&client, &ep, batch, &config).await;

        mock.assert_calls_async(3).await;
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn non_2xx_does_not_panic() {
        let server = MockServer::start_async().await;
        let _mock = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST)
                    .path(EVP_FLAGEVALUATION_PATH);
                then.status(500).body("intake overloaded");
            })
            .await;

        let ep = flagevaluation_agent_proxy_endpoint(&endpoint_for(&server)).unwrap();
        let client = NativeCapabilities::new_client();

        send_flag_evaluation_batch(
            &client,
            &ep,
            batch(),
            &send_config_without_producer_identity(),
        )
        .await;
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn delivery_loss_paths_log_at_warn_level() {
        start_log_capture();

        let server = MockServer::start_async().await;
        let _mock = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST)
                    .path(EVP_FLAGEVALUATION_PATH);
                then.status(500).body("intake overloaded");
            })
            .await;
        let ep = flagevaluation_agent_proxy_endpoint(&endpoint_for(&server)).unwrap();
        let client = NativeCapabilities::new_client();

        send_flag_evaluation_batch(
            &client,
            &ep,
            batch(),
            &send_config_without_producer_identity(),
        )
        .await;

        let mut oversized = full_event();
        oversized.flag.key = "x".repeat(1024);
        let result = send_flag_evaluation_batch(
            &client,
            &ep,
            FfeFlagEvaluationBatch {
                context: context(),
                flag_evaluations: vec![oversized],
            },
            &send_config_without_producer_identity().with_payload_size_limit(128),
        )
        .await
        .expect("payload build should succeed");
        assert_eq!(result.dropped_oversized_rows, 42);

        let records = captured_logs();
        for pattern in [
            "ffe flagevaluation sender non-2xx response 500",
            "ffe flagevaluation sender dropped 42 flag evaluation row(s)",
        ] {
            assert!(
                records
                    .iter()
                    .any(|record| record.level == tracing::Level::WARN
                        && record.message.contains(pattern)),
                "expected warn log containing {pattern:?}; got {:?}",
                records
                    .iter()
                    .map(|record| (&record.level, &record.message))
                    .collect::<Vec<_>>()
            );
            assert!(
                !records
                    .iter()
                    .any(|record| record.level == tracing::Level::DEBUG
                        && record.message.contains(pattern)),
                "expected no debug log containing {pattern:?}"
            );
        }
    }

    #[cfg_attr(miri, ignore)] // hanging HTTP timeout is prohibitively slow under Miri
    #[tokio::test]
    async fn timeout_returns_without_waiting_for_http_response() {
        let ep = Endpoint::from_url("http://localhost:8126".parse().unwrap()).with_timeout(1);

        send_flag_evaluation_batch(
            &HangingCapabilities,
            &ep,
            batch(),
            &send_config_without_producer_identity(),
        )
        .await;
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure endpoint URL construction")]
    #[test]
    fn endpoint_preserves_authority_overrides_path() {
        let base = Endpoint::from_url("http://agent.internal:8126/v0.4/traces".parse().unwrap());
        let ep = flagevaluation_agent_proxy_endpoint(&base).unwrap();
        assert_eq!(ep.url().scheme_str(), Some("http"));
        assert_eq!(
            ep.url().authority().unwrap().as_str(),
            "agent.internal:8126"
        );
        assert_eq!(ep.url().path(), EVP_FLAGEVALUATION_PATH);
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure endpoint URL construction")]
    #[test]
    fn endpoint_rejects_agentless() {
        let base = Endpoint::from_url(
            "https://trace.agent.datadoghq.com/v0.4/traces"
                .parse()
                .unwrap(),
        )
        .with_api_key("api-key");
        assert!(flagevaluation_agent_proxy_endpoint(&base).is_none());
    }

    #[derive(Clone, Debug)]
    struct HangingCapabilities;

    impl HttpClientCapability for HangingCapabilities {
        fn new_client() -> Self {
            Self
        }

        fn new_periodic() -> Self {
            Self
        }

        fn request(
            &self,
            _req: http::Request<Bytes>,
        ) -> impl future::Future<Output = Result<http::Response<Bytes>, HttpError>> + MaybeSend
        {
            future::pending()
        }
    }

    impl SleepCapability for HangingCapabilities {
        fn new() -> Self {
            Self
        }

        async fn sleep(&self, _duration: Duration) {}
    }
}
