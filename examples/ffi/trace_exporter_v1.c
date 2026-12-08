// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

// Builds native V1 spans and trace chunks through the C API, exercising ownership and error
// paths without needing an agent. Mirrors what a tracer (e.g. Ruby) does before handing chunks to
// `ddog_trace_exporter_send_trace_chunks_v1`.

#include <stdint.h>
#include <stdio.h>
#include <datadog/common.h>
#include <datadog/data-pipeline.h>

#define CHECK_OK(expr)                                                                             \
  do {                                                                                             \
    ddog_TraceExporterError *err_ = (expr);                                                        \
    if (err_) {                                                                                    \
      fprintf(stderr, "%s:%d: %s failed: %d %s\n", __FILE__, __LINE__, #expr, err_->code,          \
              err_->msg);                                                                          \
      ddog_trace_exporter_error_free(err_);                                                        \
      return 1;                                                                                    \
    }                                                                                              \
  } while (0)

#define CHECK_ERR(expr, expected)                                                                  \
  do {                                                                                             \
    ddog_TraceExporterError *err_ = (expr);                                                        \
    if (!err_ || err_->code != (expected)) {                                                       \
      fprintf(stderr, "%s:%d: %s: expected error %d, got %d\n", __FILE__, __LINE__, #expr,        \
              (expected), err_ ? (int)err_->code : -1);                                            \
      ddog_trace_exporter_error_free(err_);                                                        \
      return 1;                                                                                    \
    }                                                                                              \
    ddog_trace_exporter_error_free(err_);                                                          \
  } while (0)

static int new_span(uint64_t span_id, uint64_t parent_id, ddog_TracerSpanV1 **out) {
  ddog_TracerSpanV1Fields fields = {
      .service = DDOG_CHARSLICE_C("my-service"),
      .name = DDOG_CHARSLICE_C("rack.request"),
      .resource = DDOG_CHARSLICE_C("GET /users"),
      .span_type = DDOG_CHARSLICE_C("web"),
      .env = DDOG_CHARSLICE_C("prod"),
      .version = DDOG_CHARSLICE_C("1.0.0"),
      .component = DDOG_CHARSLICE_C("rack"),
      .span_id = span_id,
      .parent_id = parent_id,
      .start = 1700000000000000000,
      .duration = 25000000,
      .error = false,
      .span_kind = 2, // server
  };
  CHECK_OK(ddog_tracer_v1_span_new(out, &fields));
  return 0;
}

static int build_root_span(ddog_TracerSpanV1 **out) {
  if (new_span(1, 0, out) != 0) return 1;
  ddog_TracerSpanV1 *span = *out;

  CHECK_OK(ddog_tracer_v1_span_set_attr_string(span, DDOG_CHARSLICE_C("http.method"),
                                                DDOG_CHARSLICE_C("GET")));
  CHECK_OK(ddog_tracer_v1_span_set_attr_double(span, DDOG_CHARSLICE_C("_dd.measured"), 1.0));
  CHECK_OK(ddog_tracer_v1_span_set_attr_int(span, DDOG_CHARSLICE_C("http.status_code"), 200));
  CHECK_OK(ddog_tracer_v1_span_set_attr_bool(span, DDOG_CHARSLICE_C("cached"), true));

  ddog_TracerSpanLinkAttribute link_attrs[] = {
      {.key = DDOG_CHARSLICE_C("link.kind"), .value = DDOG_CHARSLICE_C("follows_from")},
  };
  ddog_TracerSpanLink links[] = {{
      .trace_id_low = 42,
      .trace_id_high = 0,
      .span_id = 7,
      .attributes = {.ptr = link_attrs, .len = 1},
      .tracestate = DDOG_CHARSLICE_C("dd=s:1"),
      .flags = 1,
  }};
  CHECK_OK(ddog_tracer_v1_span_set_links(span, (ddog_Slice_TracerSpanLink){.ptr = links, .len = 1}));

  // Events are built with the same API as for v0.4 spans.
  ddog_TracerSpanEvent *event = NULL;
  CHECK_OK(ddog_tracer_span_event_new(&event, DDOG_CHARSLICE_C("exception"), 1700000000000000001));
  CHECK_OK(ddog_tracer_span_event_set_string(event, DDOG_CHARSLICE_C("exception.type"),
                                             DDOG_CHARSLICE_C("RuntimeError")));
  CHECK_OK(ddog_tracer_v1_span_add_event(span, event)); // consumes `event`
  return 0;
}

int main(void) {
  ddog_TracerTraceChunksV1 *chunks = NULL;
  CHECK_OK(ddog_tracer_v1_trace_chunks_new(1, &chunks));

  // Pushing before any chunk is started is an error, and still consumes the span.
  ddog_TracerSpanV1 *orphan = NULL;
  if (new_span(99, 0, &orphan) != 0) return 1;
  CHECK_ERR(ddog_tracer_v1_trace_chunks_push_span(chunks, orphan),
            DDOG_TRACE_EXPORTER_ERROR_CODE_INVALID_ARGUMENT);

  ddog_TracerTraceChunkV1Fields chunk_fields = {
      .trace_id_low = 42,
      .trace_id_high = 0x6578000000000000ULL,
      .priority = 1,
      .has_priority = true,
      .origin = DDOG_CHARSLICE_C(""),
      .sampling_mechanism = 3,
      .has_sampling_mechanism = true,
      .span_capacity = 2,
  };
  CHECK_OK(ddog_tracer_v1_trace_chunks_begin_chunk(chunks, &chunk_fields));
  CHECK_OK(ddog_tracer_v1_trace_chunks_set_attr_string(chunks, DDOG_CHARSLICE_C("_dd.p.dm"),
                                                       DDOG_CHARSLICE_C("-3")));
  CHECK_OK(ddog_tracer_v1_trace_chunks_set_attr_double(chunks, DDOG_CHARSLICE_C("_dd.rule_psr"),
                                                       1.0));

  ddog_TracerSpanV1 *root = NULL;
  if (build_root_span(&root) != 0) return 1;
  CHECK_OK(ddog_tracer_v1_trace_chunks_push_span(chunks, root)); // consumes `root`

  ddog_TracerSpanV1 *child = NULL;
  if (new_span(2, 1, &child) != 0) return 1;
  CHECK_OK(ddog_tracer_v1_trace_chunks_push_span(chunks, child));

  // Invalid UTF-8 is rejected, the span stays usable and must be freed by the caller.
  ddog_TracerSpanV1 *span = NULL;
  if (new_span(3, 1, &span) != 0) return 1;
  const char bad[] = {(char)0xff, (char)0xfe};
  CHECK_ERR(ddog_tracer_v1_span_set_attr_string(span, DDOG_CHARSLICE_C("k"),
                                                (ddog_CharSlice){.ptr = bad, .len = sizeof(bad)}),
            DDOG_TRACE_EXPORTER_ERROR_CODE_INVALID_INPUT);
  ddog_tracer_v1_span_free(span);

  // Sending always consumes the chunks, even when the exporter is missing.
  CHECK_ERR(ddog_trace_exporter_send_trace_chunks_v1(NULL, chunks, NULL, NULL),
            DDOG_TRACE_EXPORTER_ERROR_CODE_INVALID_ARGUMENT);

  // Freeing an empty container is fine too.
  ddog_TracerTraceChunksV1 *empty = NULL;
  CHECK_OK(ddog_tracer_v1_trace_chunks_new(0, &empty));
  ddog_tracer_v1_trace_chunks_free(empty);

  printf("trace_exporter_v1: OK\n");
  return 0;
}
