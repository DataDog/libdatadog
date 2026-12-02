// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! v1 trace chunk support for the [`TraceBuffer`](super::TraceBuffer): size
//! estimation for the buffer's accounting, and the default export that sends
//! buffered v1 chunks through the trace exporter.

use std::pin::Pin;
#[cfg(feature = "test-utils")]
use std::time::Duration;

use libdd_capabilities::{HttpClientCapability, LogWriterCapability, MaybeSend, SleepCapability};
use libdd_shared_runtime::SharedRuntime;
use libdd_trace_utils::span::v1::{TraceChunkBytes, span_pool::PooledTraceChunks};

use crate::trace_buffer::{BufferChunk, BufferSpan, DefaultExport, Export};
use crate::trace_exporter::{agent_response::AgentResponse, error::TraceExporterError};

impl<T> BufferSpan for libdd_trace_utils::span::v1::Span<T>
where
    T: libdd_trace_utils::span::TraceData,
    T::Text: AsRef<str>,
    T::Bytes: AsRef<[u8]>,
{
    fn byte_size(&self) -> usize {
        // Destructure the span so that a newly added field fails to compile here rather
        // than being silently unsized.
        let libdd_trace_utils::span::v1::Span {
            service,
            name,
            resource,
            r#type,
            span_id: _,
            parent_id: _,
            start: _,
            duration: _,
            error: _,
            span_kind: _,
            env,
            version,
            component,
            attributes,
            span_links,
            span_events,
        } = self;

        // span_id(8) + parent_id(8) + start(8) + duration(8) + error(1) + span_kind(4)
        let mut size: usize = 37;
        size += service.as_ref().len();
        size += name.as_ref().len();
        size += resource.as_ref().len();
        size += r#type.as_ref().len();
        size += env.as_ref().len();
        size += version.as_ref().len();
        size += component.as_ref().len();

        // `iter()` yields duplicate entries. The exporter dedups chunks before encoding, so
        // counting duplicates overestimates the chunk. Chunks are expected to be
        // deduped already, so `defensive_dedup` borrows for free (and alloc-free).
        for (k, v) in attributes.defensive_dedup().iter() {
            size += k.as_ref().len() + v1_attribute_size(v);
        }
        for link in span_links {
            // trace_id(16) + span_id(8) + flags(4) = 28
            size += 28 + link.tracestate.as_ref().len();
            for (k, v) in link.attributes.defensive_dedup().iter() {
                size += k.as_ref().len() + v1_attribute_size(v);
            }
        }
        for event in span_events {
            // time_unix_nano(8)
            size += 8 + event.name.as_ref().len();
            for (k, v) in event.attributes.defensive_dedup().iter() {
                size += k.as_ref().len() + v1_attribute_size(v);
            }
        }
        size
    }
}

/// Size of a v1 attribute value, arrays and nested maps included.
fn v1_attribute_size<T>(v: &libdd_trace_utils::span::v1::AttributeValue<T>) -> usize
where
    T: libdd_trace_utils::span::TraceData,
    T::Text: AsRef<str>,
    T::Bytes: AsRef<[u8]>,
{
    use libdd_trace_utils::span::v1::AttributeValue;
    match v {
        AttributeValue::String(s) => s.as_ref().len(),
        AttributeValue::Bool(_) => 1,
        AttributeValue::Int(_) => 8,
        AttributeValue::Float(_) => 8,
        AttributeValue::Bytes(b) => b.as_ref().len(),
        AttributeValue::Array(items) => items.iter().map(v1_attribute_size).sum(),
        AttributeValue::KeyValueList(map) => map
            .defensive_dedup()
            .iter()
            .map(|(k, v)| k.as_ref().len() + v1_attribute_size(v))
            .sum(),
    }
}

impl<T> BufferChunk for libdd_trace_utils::span::v1::TraceChunk<T>
where
    T: libdd_trace_utils::span::TraceData,
    T::Text: AsRef<str>,
    T::Bytes: AsRef<[u8]>,
{
    fn byte_size(&self) -> usize {
        // trace_id(16) + priority(4) + sampling_mechanism(4) + dropped_trace(1)
        let mut size: usize = 25;
        size += self.origin.as_ref().len();
        for (k, v) in self.attributes.defensive_dedup().iter() {
            size += k.as_ref().len() + v1_attribute_size(v);
        }
        for span in &self.spans {
            size += span.byte_size();
        }
        size
    }

    fn span_count(&self) -> usize {
        self.spans.len()
    }
}

impl<C, R> Export<TraceChunkBytes> for DefaultExport<C, R>
where
    C: HttpClientCapability + SleepCapability + LogWriterCapability + MaybeSend + Sync + 'static,
    R: SharedRuntime + std::fmt::Debug + Send + Sync + 'static,
{
    fn export_trace_chunks(
        &mut self,
        trace_chunks: Vec<TraceChunkBytes>,
        force_flush: bool,
    ) -> Pin<
        Box<
            dyn std::future::Future<Output = Result<AgentResponse, TraceExporterError>> + Send + '_,
        >,
    > {
        Box::pin(async move {
            // A force flush can arrive with no trace chunks when the buffer was empty.
            // There are no traces to send in that case, so skip the network round-trip.
            // The only work left is flushing the buffered client-side stats that the
            // force flush is meant to drain.
            let res = if trace_chunks.is_empty() {
                Ok(AgentResponse::Unchanged)
            } else {
                self.trace_exporter
                    .send_trace_chunks_async_v1(PooledTraceChunks::unpooled(trace_chunks))
                    .await
            };
            if force_flush {
                self.trace_exporter.flush_client_side_stats_async().await;
            }
            res
        })
    }

    #[cfg(feature = "test-utils")]
    fn wait_ready(
        &mut self,
    ) -> Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + '_>> {
        Box::pin(async {
            self.trace_exporter
                .wait_agent_info_ready(Duration::from_secs(5))
                .await
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use httpmock::prelude::*;
    use libdd_shared_runtime::{BlockingRuntime, ForkSafeRuntime, SharedRuntime};
    use libdd_tinybytes::BytesString;
    use libdd_trace_utils::span::v1::{
        AttributeValueBytes, SpanBytes as V1SpanBytes, SpanEventBytes, SpanLinkBytes,
        TraceChunkBytes,
    };

    use crate::agent_info;
    use crate::trace_buffer::{BufferChunk, DefaultExport, Export, TraceBuffer, TraceBufferConfig};
    use crate::trace_exporter::tests::build_test_exporter;
    use crate::trace_exporter::{
        TraceExporterInputFormat, TraceExporterOutputFormat, agent_response::AgentResponse,
        error::TraceExporterError,
    };

    /// A v1 trace chunk with `spans` default spans. The buffer accepts it as a chunk type
    /// that is not a `Vec` of spans.
    fn v1_chunk(spans: usize) -> TraceChunkBytes {
        TraceChunkBytes {
            spans: (0..spans).map(|_| V1SpanBytes::default()).collect(),
            ..Default::default()
        }
    }

    struct MockChunkExporter(
        Box<dyn FnMut(Vec<TraceChunkBytes>, bool) + Send + Sync>,
        Arc<tokio::sync::Semaphore>,
    );

    impl std::fmt::Debug for MockChunkExporter {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_tuple("MockChunkExporter").finish()
        }
    }

    impl Export<TraceChunkBytes> for MockChunkExporter {
        fn export_trace_chunks(
            &mut self,
            trace_chunks: Vec<TraceChunkBytes>,
            force_flush: bool,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<AgentResponse, TraceExporterError>>
                    + Send
                    + '_,
            >,
        > {
            (self.0)(trace_chunks, force_flush);
            self.1.add_permits(1);
            Box::pin(async { Ok(AgentResponse::Unchanged) })
        }
    }

    #[test]
    fn test_v1_trace_chunk_size_impl() {
        let empty = v1_chunk(0);
        assert!(empty.is_empty());
        assert_eq!(empty.span_count(), 0);
        // Chunk overhead only: trace_id(16) + priority(4) + sampling_mechanism(4) +
        // dropped_trace(1).
        assert_eq!(empty.byte_size(), 25);

        let one = v1_chunk(1);
        let two = v1_chunk(2);
        assert_eq!(one.span_count(), 1);
        assert_eq!(two.span_count(), 2);
        assert!(!two.is_empty());
        // Each default span adds its fixed size: span_id(8) + parent_id(8) + start(8) +
        // duration(8) + error(1) + span_kind(4).
        assert_eq!(one.byte_size(), 25 + 37);
        assert_eq!(two.byte_size(), 25 + 2 * 37);
    }

    #[test]
    fn test_v1_span_size_counts_content() {
        fn bs(s: &[u8]) -> BytesString {
            BytesString::from_slice(s).unwrap()
        }

        let mut chunk = v1_chunk(1);
        let span = &mut chunk.spans[0];
        span.name = bs(b"aws.lambda");
        span.attributes = vec![
            (bs(b"k"), AttributeValueBytes::String(bs(b"v"))),
            (bs(b"n"), AttributeValueBytes::Int(1)),
        ]
        .into();
        span.span_links = vec![SpanLinkBytes {
            tracestate: bs(b"ts"),
            ..Default::default()
        }]
        .into();
        span.span_events = vec![SpanEventBytes {
            name: bs(b"evt"),
            ..Default::default()
        }]
        .into();
        chunk.origin = bs(b"origin");

        let base = v1_chunk(1).byte_size();
        // name(10) + attribute "k" = String "v" (1 + 1) + attribute "n" = Int (1 + 8)
        // + link (28 + tracestate 2) + event (8 + name 3) + chunk origin (6).
        assert_eq!(
            chunk.byte_size(),
            base + 10 + (1 + 1) + (1 + 8) + (28 + 2) + (8 + 3) + 6
        );
    }

    /// Exercises the real DefaultExport on v1 chunks against a mock agent. The export
    /// sends one msgpack payload to `/v1.0/traces` that carries the span name.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_default_export_sends_v1_chunks_to_the_agent() {
        agent_info::clear_cache_for_test();
        let server = MockServer::start();
        let mock_traces = server.mock(|when, then| {
            when.method(POST)
                .path("/v1.0/traces")
                .header("Content-type", "application/msgpack")
                .header("X-Datadog-Trace-Count", "1")
                .body_includes("aws.lambda");
            then.status(200)
                .header("content-type", "application/json")
                .body(r#"{ "rate_by_service": { "service:,env:": 1.0 } }"#);
        });
        let _mock_info = server.mock(|when, then| {
            when.method(GET).path("/info");
            then.status(200)
                .header("content-type", "application/json")
                .body(r#"{"version":"1","client_drop_p0s":true,"endpoints":["/v1.0/traces"]}"#);
        });
        let exporter = build_test_exporter(
            server.url("/"),
            None,
            TraceExporterInputFormat::V04,
            TraceExporterOutputFormat::V1,
            false,
            false,
        );
        let mut export = DefaultExport::new(exporter, None);

        // The export picks `/v1.0/traces` only once the fetched agent info advertises it.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while agent_info::get_agent_info().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "timeout waiting for /info"
            );
            std::thread::sleep(Duration::from_millis(50));
        }

        let chunk = TraceChunkBytes {
            spans: vec![V1SpanBytes {
                name: BytesString::from_slice(b"aws.lambda").unwrap(),
                span_id: 2,
                ..Default::default()
            }],
            ..Default::default()
        };

        let rt = ForkSafeRuntime::new().unwrap();
        let res = rt
            .block_on(export.export_trace_chunks(vec![chunk], false))
            .unwrap()
            .unwrap();
        // The test exporter does not track the rates payload version, so a successful send
        // reports the response body as changed.
        assert!(matches!(res, AgentResponse::Changed { .. }));
        mock_traces.assert();
        assert_eq!(mock_traces.calls(), 1);

        // An empty automatic flush must not reach the agent.
        rt.block_on(export.export_trace_chunks(Vec::<TraceChunkBytes>::new(), false))
            .unwrap()
            .unwrap();
        assert_eq!(mock_traces.calls(), 1);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_v1_trace_chunks_flow_through_the_buffer() {
        // A v1 chunk is not a Vec. This exercises the buffer with a chunk type that
        // is not a `Vec` of spans.
        let rt = Arc::new(ForkSafeRuntime::new().unwrap());
        let sem: Arc<tokio::sync::Semaphore> = Arc::new(tokio::sync::Semaphore::new(0));
        let (sender, worker) = TraceBuffer::new(
            TraceBufferConfig::default()
                .max_buffered_bytes(100_000)
                .flush_threshold_bytes(100_000)
                .max_flush_interval(Duration::from_secs(u32::MAX as u64)),
            Box::new(|_r: Result<AgentResponse, TraceExporterError>| {}),
            Box::new(MockChunkExporter(
                Box::new(|chunks, force_flush| {
                    assert!(force_flush, "force_flush must drive the export");
                    let mut span_counts: Vec<_> = chunks.iter().map(|c| c.span_count()).collect();
                    span_counts.sort_unstable();
                    assert_eq!(span_counts, vec![1, 2]);
                }),
                sem.clone(),
            )),
        );
        let _ = rt.spawn_worker(worker, true).unwrap();

        // A chunk without spans is empty, so the buffer drops it at the door.
        sender.send_chunk(v1_chunk(0)).unwrap();
        sender.send_chunk(v1_chunk(1)).unwrap();
        sender.send_chunk(v1_chunk(2)).unwrap();

        assert_eq!(sem.available_permits(), 0);
        sender.force_flush().unwrap();
        let _ = rt.block_on(sem.acquire_many(1)).unwrap().unwrap();

        let metrics = sender.queue_metrics().get_metrics();
        assert_eq!(metrics.spans_queued, 3);
        assert_eq!(metrics.spans_dropped_full_buffer, 0);

        rt.shutdown(None).unwrap();
        sender.wait_close_done(Duration::from_secs(10)).unwrap();
    }
}
