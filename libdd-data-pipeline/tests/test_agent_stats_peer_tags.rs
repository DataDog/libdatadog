// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use httpmock::{Method::POST, MockServer};
use libdd_capabilities_impl::NativeCapabilities;
use libdd_data_pipeline::{
    agent_info,
    trace_exporter::{TraceExporter, TraceExporterInputFormat, TraceExporterOutputFormat},
};
use libdd_shared_runtime::ForkSafeRuntime;
use libdd_trace_protobuf::pb;
use libdd_trace_utils::span::v04::SpanBytes;

const AGENT_PEER_TAG_KEY: &str = "agent.peer";

async fn run_agent_mode_peer_tags_case(
    peer_tags_aggregation: Option<bool>,
) -> Vec<pb::ClientGroupedStats> {
    let server = MockServer::start_async().await;
    server
        .mock_async(|when, then| {
            when.path("/info");
            then.status(200)
                .header("content-type", "application/json")
                .body(format!(
                    r#"{{"version":"1","endpoints":["/v0.6/stats"],"client_drop_p0s":true,"peer_tags":["{AGENT_PEER_TAG_KEY}"]}}"#
                ));
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method(POST).path("/v0.4/traces");
            then.status(200).body("{}");
        })
        .await;

    let stats_bodies: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
    let stats_bodies_clone = Arc::clone(&stats_bodies);
    let stats_mock = server
        .mock_async(move |when, then| {
            when.method(POST).path("/v0.6/stats").is_true(move |req| {
                stats_bodies_clone.lock().unwrap().push(req.body().to_vec());
                true
            });
            then.status(200);
        })
        .await;

    let mut builder = TraceExporter::<NativeCapabilities, ForkSafeRuntime>::builder();
    builder
        .set_url(&server.base_url())
        .set_input_format(TraceExporterInputFormat::V04)
        .set_output_format(TraceExporterOutputFormat::V04)
        .enable_stats(Duration::from_secs(60));
    if let Some(enabled) = peer_tags_aggregation {
        builder.set_peer_tags_aggregation(enabled);
    }

    let exporter = builder
        .build_async::<NativeCapabilities>()
        .await
        .expect("trace exporter must build");

    let deadline = Instant::now() + Duration::from_secs(5);
    while !agent_info::get_agent_info().is_some_and(|info| {
        info.info.peer_tags.as_deref() == Some(&[AGENT_PEER_TAG_KEY.to_string()][..])
    }) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for agent /info"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let mut span = SpanBytes {
        service: "test-service".into(),
        name: "db.query".into(),
        resource: "SELECT 1".into(),
        r#type: "sql".into(),
        trace_id: 1,
        span_id: 1,
        start: 1_000_000_000,
        duration: 5_000_000,
        ..Default::default()
    };
    span.meta.insert("span.kind".into(), "client".into());
    span.meta
        .insert(AGENT_PEER_TAG_KEY.into(), "from-agent".into());
    // Also carry a registry default peer tag that is NOT in /info to verify Agent mode uses /info
    // as-is rather than merging registry defaults.
    span.meta.insert("db.system".into(), "postgres".into());
    span.metrics.insert("_top_level".into(), 1.0);

    let payload = rmp_serde::to_vec_named(&vec![vec![span]]).expect("trace payload must serialize");
    exporter
        .send_async(&payload)
        .await
        .expect("trace must be sent");
    assert!(
        exporter.flush_client_side_stats_async().await,
        "client-side stats should be enabled after /info"
    );
    tokio::task::spawn_blocking(move || exporter.shutdown(None))
        .await
        .expect("shutdown task must complete")
        .expect("exporter must shut down cleanly");

    assert!(
        stats_mock.calls() >= 1,
        "expected at least one POST /v0.6/stats request"
    );

    let bodies = stats_bodies.lock().unwrap();
    bodies
        .iter()
        .flat_map(|body| {
            let decoded: pb::ClientStatsPayload =
                rmp_serde::from_slice(body).expect("/v0.6/stats body must be valid msgpack");
            decoded.stats.into_iter().flat_map(|bucket| bucket.stats)
        })
        .collect()
}

#[cfg_attr(miri, ignore = "httpmock retains detached server threads")]
#[tokio::test]
async fn test_agent_mode_stats_default_uses_info_peer_tags() {
    let groups = run_agent_mode_peer_tags_case(None).await;
    let db_group = groups
        .iter()
        .find(|g| g.name == "db.query")
        .expect("db.query stats group missing");
    assert_eq!(db_group.peer_tags, vec!["agent.peer:from-agent"]);
}

#[cfg_attr(miri, ignore = "httpmock retains detached server threads")]
#[tokio::test]
async fn test_agent_mode_stats_peer_tags_aggregation_opt_out() {
    let groups = run_agent_mode_peer_tags_case(Some(false)).await;
    let db_group = groups
        .iter()
        .find(|g| g.name == "db.query")
        .expect("db.query stats group missing");
    assert!(
        db_group.peer_tags.is_empty(),
        "expected no peer tags when peer_tags_aggregation is false; got {db_group:#?}"
    );
}
