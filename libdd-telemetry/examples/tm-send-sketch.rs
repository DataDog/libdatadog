// Unless explicitly stated otherwise all files in this repository are licensed
// under the Apache License Version 2.0. This product includes software
// developed at Datadog (https://www.datadoghq.com/). Copyright 2023-Present
// Datadog, Inc.

use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::SystemTime,
};

use bytes::Bytes;
use http::header::CONTENT_TYPE;
use libdd_capabilities::{HttpClientCapability, SleepCapability};
use libdd_capabilities_impl::NativeCapabilities;
use libdd_telemetry::{
    build_host,
    data::{self, Application, Telemetry, metrics::Distribution},
    worker::{TelemetryWorkerBuilder, http_client::request_builder},
};
use std::time::Duration;
use tokio::select;

fn seq_id() -> u64 {
    static SEQ_ID: AtomicU64 = AtomicU64::new(1);
    SEQ_ID.fetch_add(1, Ordering::Relaxed)
}

fn build_request<'a>(
    application: &'a data::Application,
    host: &'a data::Host,
    payload: &'a data::Payload,
) -> data::Telemetry<'a> {
    data::Telemetry {
        api_version: data::ApiVersion::V2,
        tracer_time: SystemTime::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_secs()),
        runtime_id: "runtime_id",
        seq_id: seq_id(),
        origin: Some("tm-send-sketch"),
        application,
        host,
        payload,
    }
}

pub async fn push_telemetry(
    builder: &TelemetryWorkerBuilder,
    telemetry: &Telemetry<'_>,
) -> anyhow::Result<()> {
    let timeout = Duration::from_millis(
        builder
            .endpoint()
            .map(|e| e.timeout_ms)
            .unwrap_or(libdd_common::Endpoint::DEFAULT_TIMEOUT),
    );
    let client = NativeCapabilities::new_client();
    let sleeper = <NativeCapabilities as SleepCapability>::new();
    let req = request_builder(builder.endpoint(), true)?
        .method(http::Method::POST)
        .header(CONTENT_TYPE, libdd_common::header::APPLICATION_JSON)
        .body(Bytes::from(serde_json::to_vec(telemetry)?))?;

    let resp = select! {
        biased;
        result = client.request(req) => result?,
        _ = sleeper.sleep(timeout) => {
            return Err(anyhow::anyhow!("Telemetry request timed out"));
        }
    };

    if !resp.status().is_success() {
        Err(anyhow::Error::msg(format!(
            "Telemetry error: response status: {}",
            resp.status()
        )))
    } else {
        Ok(())
    }
}

fn main() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async_main())
}

async fn async_main() {
    let app = Application {
        service_name: "sketch_test".to_owned(),
        service_version: None,
        env: None,
        language_name: String::from("nodejs"),
        language_version: String::from("0.0.0"),
        tracer_version: String::from("n/a"),
        runtime_name: None,
        runtime_version: None,
        runtime_patches: None,
        process_tags: None,
    };
    let host = build_host();

    let mut sketch = libdd_ddsketch::DDSketch::default();
    for i in 0..1000 {
        for j in 0..1000 {
            sketch.add((i + j) as f64 / 1000.0).unwrap();
        }
    }

    let payload = data::Payload::Sketches(data::Distributions {
        series: vec![Distribution {
            namespace: data::metrics::MetricNamespace::Telemetry,
            tags: Vec::new(),
            common: true,
            metric: "telemetry_api.ms".to_owned(),
            sketch: data::metrics::SerializedSketch::B64 {
                sketch_b64: base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    sketch.encode_to_vec(),
                ),
            },
            _type: data::metrics::MetricType::Distribution,
            interval: 10,
        }],
    });

    let req = build_request(&app, &host, &payload);

    let mut builder = TelemetryWorkerBuilder::new(
        String::new(),
        String::new(),
        String::new(),
        String::new(),
        String::new(),
    );
    builder.set_direct_submission_enabled(true).unwrap();
    let api_key = std::env::var("DD_API_KEY").unwrap();
    builder
        .set_endpoint(libdd_telemetry::worker::TelemetryEndpoint {
            url: Some("https://instrumentation-telemetry-intake.datad0g.com".to_owned()),
            api_key: Some(api_key),
            ..Default::default()
        })
        .unwrap();
    push_telemetry(&builder, &req).await.unwrap();
}
