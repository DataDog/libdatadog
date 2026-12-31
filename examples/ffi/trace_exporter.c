// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <datadog/common.h>
#include <datadog/data-pipeline.h>
#include <datadog/log.h>

#define SUCCESS 0

void handle_error(ddog_TraceExporterError *err) {
    fprintf(stderr, "Operation failed with error: %d, reason: %s\n", err->code, err->msg);
    ddog_trace_exporter_error_free(err);
}

void handle_log_error(ddog_Error *err) {
    fprintf(stderr, "Operation failed with error: %s\n", (char *)err->message.ptr);
    ddog_Error_drop(err);
}

int log_init(const char* log_path) {
    // Always configure console logging to stdout
    struct ddog_StdConfig std_config = {
        .target = DDOG_STD_TARGET_OUT
    };
    struct ddog_Error *err = ddog_logger_configure_std(std_config);
    if (err) {
        handle_log_error(err);
        return 1;
    }

    // Additionally configure file logging if path is provided
    if (log_path != NULL) {
        struct ddog_FileConfig file_config = {
            .path = (ddog_CharSlice){
                .ptr = log_path,
                .len = strlen(log_path)
            },
            .max_size_bytes = 0,
            .max_files = 0
        };
        err = ddog_logger_configure_file(file_config);
        if (err) {
            handle_log_error(err);
            return 1;
        }
    }

    // Set the log level to TRACE for maximum verbosity
    err = ddog_logger_set_log_level(DDOG_LOG_EVENT_LEVEL_TRACE);
    if (err) {
        handle_log_error(err);
        return 1;
    }

    return 0;
}

int test_error_on_panic(void) {
    ddog_TracerTraceChunks *chunks = NULL;
    ddog_TraceExporterError *panic_err = ddog_tracer_trace_chunks_new(SIZE_MAX, &chunks);

    if (panic_err == NULL) {
        fprintf(stderr, "capacity overflow unexpectedly succeeded\n");
        if (chunks != NULL) { ddog_tracer_trace_chunks_free(chunks); }
        return 1;
    }
    if (panic_err->code != DDOG_TRACE_EXPORTER_ERROR_CODE_PANIC) {
        fprintf(stderr, "capacity overflow returned error code %d instead of panic\n",
                panic_err->code);
        ddog_trace_exporter_error_free(panic_err);
        return 1;
    }

    // Containment worked: the panic came back as an error instead of aborting. Note the
    // error *code* is deliberately not returned here — it is non-zero, so returning it
    // would report this success as a failure.
    ddog_trace_exporter_error_free(panic_err);
    return 0;
}

int verify_structured_value_encoder(void) {
    uint8_t text[] = "stable";
    uint8_t binary[] = {0x00, 0xff};
    ddog_TracerValueToken tokens[] = {
        {.kind = DDOG_TRACER_VALUE_ARRAY, .child_count = 2},
        {
            .kind = DDOG_TRACER_VALUE_STRING,
            .bytes = {.ptr = text, .len = sizeof(text) - 1},
        },
        {
            .kind = DDOG_TRACER_VALUE_BINARY,
            .bytes = {.ptr = binary, .len = sizeof(binary)},
        },
    };
    ddog_TracerEncodedValue *blob = NULL;
    ddog_TraceExporterError *err = ddog_tracer_encode_value(
        (ddog_Slice_TracerValueToken){
            .ptr = tokens,
            .len = sizeof(tokens) / sizeof(tokens[0]),
        },
        &blob);
    if (err) {
        handle_error(err);
        return 1;
    }

    memset(text, 'x', sizeof(text) - 1);
    memset(binary, 'x', sizeof(binary));
    static const uint8_t expected[] = {
        0x92, 0xa6, 's','t','a','b','l','e', 0xc4, 0x02, 0x00, 0xff,
    };
    ddog_ByteSlice encoded = ddog_tracer_encoded_value_as_slice(blob);
    int matches = encoded.len == sizeof(expected) &&
        memcmp(encoded.ptr, expected, sizeof(expected)) == 0;
    ddog_tracer_encoded_value_free(blob);
    if (!matches) {
        fprintf(stderr, "Structured value encoder did not return an owned blob\n");
        return 1;
    }
    return 0;
}

int verify_structured_value_encoder_rejects_invalid(void) {
    ddog_TracerValueToken tokens[] = {
        {.kind = 255},
    };
    ddog_TracerEncodedValue *blob = NULL;
    ddog_TraceExporterError *err = ddog_tracer_encode_value(
        (ddog_Slice_TracerValueToken){
            .ptr = tokens,
            .len = sizeof(tokens) / sizeof(tokens[0]),
        },
        &blob);
    if (err == NULL) {
        fprintf(stderr, "Structured value encoder accepted an unknown token kind\n");
        ddog_tracer_encoded_value_free(blob);
        return 1;
    }
    ddog_trace_exporter_error_free(err);

    // The encoder writes the out-handle only on success, so a rejected input
    // leaves the caller's NULL blob untouched and there is nothing to free.
    if (blob != NULL) {
        fprintf(stderr, "Structured value encoder wrote a blob on the error path\n");
        ddog_tracer_encoded_value_free(blob);
        return 1;
    }
    return 0;
}

int verify_mutable_identity(void) {
    ddog_MutableMetadataHandle *metadata = NULL;
    ddog_mutable_metadata_new(&metadata);
    ddog_VoidResult result = ddog_mutable_metadata_set_identity(
        metadata, DDOG_CHARSLICE_C("runtime"), DDOG_CHARSLICE_C("session"),
        DDOG_CHARSLICE_C("root"), DDOG_CHARSLICE_C("parent"));
    if (result.tag == DDOG_VOID_RESULT_ERR) {
        ddog_Error_drop(&result.err);
        ddog_mutable_metadata_free(metadata);
        return 1;
    }
    ddog_TraceExporterBuilder_ForkSafeRuntime *builder = NULL;
    ddog_trace_exporter_builder_new(&builder);
    ddog_TraceExporterError *err = ddog_trace_exporter_builder_set_mutable_metadata(builder, metadata);
    ddog_mutable_metadata_free(metadata);
    if (err != NULL) {
        handle_error(err);
        ddog_trace_exporter_builder_free(builder);
        return 1;
    }
    // Metadata ownership must not depend on Agent polling or connection timeouts.
    err = ddog_trace_exporter_builder_set_output_to_log(builder, 0);
    if (err != NULL) {
        handle_error(err);
        ddog_trace_exporter_builder_free(builder);
        return 1;
    }
    ddog_TraceExporter *exporter = NULL;
    err = ddog_trace_exporter_builder_build(builder, &exporter);
    // builder is consumed by ddog_trace_exporter_builder_build, including on error.
    if (err != NULL) {
        handle_error(err);
        return 1;
    }
    err = ddog_trace_exporter_shutdown(exporter, 1000);
    if (err != NULL) {
        handle_error(err);
        return 1;
    }
    return 0;
}

// Returns 1 and reports the error if `err` is set.
static int failed(ddog_TraceExporterError *err) {
    if (err == NULL) return 0;
    handle_error(err);
    return 1;
}

// Returns 1 unless `err` carries the `expected` code; frees `err`.
static int expect_error(ddog_TraceExporterError *err, ddog_TraceExporterErrorCode expected,
                        const char *what) {
    int ok = err != NULL && err->code == expected;
    if (!ok) fprintf(stderr, "%s: expected error %d, got %d\n", what, expected,
                     err ? (int)err->code : -1);
    ddog_trace_exporter_error_free(err);
    return !ok;
}

static ddog_TracerSpanV1 *new_span_v1(uint64_t span_id, uint64_t parent_id) {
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
        .span_kind = 2, // server
    };
    ddog_TracerSpanV1 *span = NULL;
    return failed(ddog_tracer_span_v1_new(&span, &fields)) ? NULL : span;
}

// Builds native V1 spans and chunks the way a tracer would before calling
// `ddog_trace_exporter_send_trace_chunks_v1`, covering ownership and error paths without an agent.
int verify_v1_trace_chunks(void) {
    ddog_TracerTraceChunksV1 *chunks = NULL;
    if (failed(ddog_tracer_trace_chunks_v1_new(1, &chunks))) return 1;

    // Pushing before any chunk is started is rejected, and still consumes the span.
    ddog_TracerSpanV1 *orphan = new_span_v1(99, 0);
    if (orphan == NULL ||
        expect_error(ddog_tracer_trace_chunks_v1_push_span(chunks, orphan),
                     DDOG_TRACE_EXPORTER_ERROR_CODE_INVALID_ARGUMENT, "push without chunk")) {
        ddog_tracer_trace_chunks_v1_free(chunks);
        return 1;
    }

    ddog_TracerTraceChunkV1Fields chunk_fields = {
        .trace_id_low = 42,
        .trace_id_high = 0x6578000000000000ULL,
        .priority = 1,
        .has_priority = true,
        .origin = DDOG_CHARSLICE_C(""),
        .sampling_mechanism = 3,
        .has_sampling_mechanism = true,
        .span_capacity = 1,
    };
    ddog_TracerSpanV1 *span = NULL;
    ddog_TracerSpanEventV1 *event = NULL;
    ddog_TracerSpanLinkAttribute link_attrs[] = {
        {.key = DDOG_CHARSLICE_C("link.kind"), .value = DDOG_CHARSLICE_C("follows_from")},
    };
    ddog_TracerSpanLink links[] = {{
        .trace_id_low = 42,
        .span_id = 7,
        .attributes = {.ptr = link_attrs, .len = 1},
        .tracestate = DDOG_CHARSLICE_C("dd=s:1"),
        .flags = (1u << 31) | 1, // flags set, sampled
    }};
    const char bad_utf8[] = {'\xff', '\xfe'};
    const uint8_t blob[] = {0x01, 0x02};
    // Structured value {"a": 1}, stored as a msgpack bytes attribute.
    uint8_t key_a[] = "a";
    ddog_TracerValueToken structured[] = {
        {.kind = DDOG_TRACER_VALUE_MAP, .child_count = 1},
        {.kind = DDOG_TRACER_VALUE_STRING, .bytes = {.ptr = key_a, .len = 1}},
        {.kind = DDOG_TRACER_VALUE_I64, .i64_value = 1},
    };

    if (failed(ddog_tracer_trace_chunks_v1_begin_chunk(chunks, &chunk_fields)) ||
        // Trace-level tags go on the chunk; the promoted ones (origin, priority, decision maker)
        // only go through `chunk_fields`.
        failed(ddog_tracer_trace_chunks_v1_set_attr_string(chunks, DDOG_CHARSLICE_C("_dd.p.ts"),
                                                           DDOG_CHARSLICE_C("02"))) ||
        failed(ddog_tracer_trace_chunks_v1_set_attr_double(chunks, DDOG_CHARSLICE_C("_dd.rule_psr"),
                                                           1.0)) ||
        (span = new_span_v1(1, 0)) == NULL ||
        failed(ddog_tracer_span_v1_set_attr_string(span, DDOG_CHARSLICE_C("http.method"),
                                                   DDOG_CHARSLICE_C("GET"))) ||
        failed(ddog_tracer_span_v1_set_attr_int(span, DDOG_CHARSLICE_C("http.status_code"), 200)) ||
        failed(ddog_tracer_span_v1_set_attr_double(span, DDOG_CHARSLICE_C("_sample_rate"), 1.0)) ||
        failed(ddog_tracer_span_v1_set_attr_bool(span, DDOG_CHARSLICE_C("cached"), true)) ||
        failed(ddog_tracer_span_v1_set_attr_bytes(
            span, DDOG_CHARSLICE_C("blob"), (ddog_ByteSlice){.ptr = blob, .len = sizeof(blob)})) ||
        failed(ddog_tracer_span_v1_set_attr_structured(
            span, DDOG_CHARSLICE_C("_dd.stack"),
            (ddog_Slice_TracerValueToken){
                .ptr = structured,
                .len = sizeof(structured) / sizeof(structured[0]),
            })) ||
        failed(ddog_tracer_span_v1_set_links(
            span, (ddog_Slice_TracerSpanLink){.ptr = links, .len = 1})) ||
        // Invalid UTF-8 is rejected and leaves the span usable.
        expect_error(ddog_tracer_span_v1_set_attr_string(
                         span, DDOG_CHARSLICE_C("k"),
                         (ddog_CharSlice){.ptr = bad_utf8, .len = sizeof(bad_utf8)}),
                     DDOG_TRACE_EXPORTER_ERROR_CODE_INVALID_INPUT, "invalid UTF-8") ||
        failed(ddog_tracer_span_event_v1_new(&event, DDOG_CHARSLICE_C("exception"), 1)) ||
        failed(ddog_tracer_span_event_v1_set_string(event, DDOG_CHARSLICE_C("exception.type"),
                                                    DDOG_CHARSLICE_C("RuntimeError"))) ||
        failed(ddog_tracer_span_v1_add_event(span, event))) { // consumes `event`
        ddog_tracer_span_v1_free(span);
        ddog_tracer_trace_chunks_v1_free(chunks);
        return 1;
    }
    if (failed(ddog_tracer_trace_chunks_v1_push_span(chunks, span))) { // consumes `span`
        ddog_tracer_trace_chunks_v1_free(chunks);
        return 1;
    }

    // Sending always consumes the chunks, even when the exporter is missing.
    return expect_error(ddog_trace_exporter_send_trace_chunks_v1(NULL, chunks, NULL, NULL),
                        DDOG_TRACE_EXPORTER_ERROR_CODE_INVALID_ARGUMENT, "send without exporter");
}

int main(int argc, char** argv)
{
    if (verify_mutable_identity() != 0) return 1;
    if (verify_v1_trace_chunks() != 0) return 1;
    if (verify_structured_value_encoder() != 0) return 1;
    if (verify_structured_value_encoder_rejects_invalid() != 0) return 1;

    // Initialize logger with optional path from command line
    const char* log_path = (argc > 1) ? argv[1] : NULL;
    if (log_init(log_path) != 0) {
        fprintf(stderr, "Failed to initialize logger\n");
        return 1;
    }


    // Guard to check that the library is built with catch_panic by default.
    //
    // Returns directly rather than `goto error`: nothing has been allocated yet, and the
    // cleanup at `error:` frees `trace_exporter` and `builder`, which are declared below.
    // Jumping from here would skip their initializers and free indeterminate pointers
    // (gcc -Wjump-misses-init).
    if (test_error_on_panic() != 0) {
        return 1;
    }

    int error;
    ddog_TraceExporter* trace_exporter = NULL;
    ddog_CharSlice url = DDOG_CHARSLICE_C("http://localhost:8126/");
    ddog_CharSlice tracer_version = DDOG_CHARSLICE_C("v0.1");
    ddog_CharSlice language = DDOG_CHARSLICE_C("dotnet");
    ddog_CharSlice language_version = DDOG_CHARSLICE_C("10.0");
    ddog_CharSlice language_interpreter = DDOG_CHARSLICE_C("X");
    ddog_CharSlice hostname = DDOG_CHARSLICE_C("host1");
    ddog_CharSlice env = DDOG_CHARSLICE_C("staging");
    ddog_CharSlice version = DDOG_CHARSLICE_C("1.0");
    ddog_CharSlice service = DDOG_CHARSLICE_C("test_app");
    ddog_CharSlice runtime_id = DDOG_CHARSLICE_C("12345678-1234-1234-1234-123456789abc");

    ddog_TraceExporterError *ret = NULL;
    ddog_TraceExporterBuilder_ForkSafeRuntime *builder = NULL;

    ddog_trace_exporter_builder_new(&builder);
    ddog_trace_exporter_builder_set_url(builder, url);
    ddog_trace_exporter_builder_set_tracer_version(builder, tracer_version);
    ddog_trace_exporter_builder_set_language(builder, language);
    ddog_trace_exporter_builder_set_language_version(builder, language_version);
    ddog_trace_exporter_builder_set_language_interpreter(builder, language_interpreter);
    ddog_trace_exporter_builder_set_hostname(builder, hostname);
    ddog_trace_exporter_builder_set_env(builder, env);
    ddog_trace_exporter_builder_set_app_version(builder, version);
    ddog_trace_exporter_builder_set_service(builder, service);
    ddog_trace_exporter_builder_set_connection_timeout(builder, 1000);
    ddog_trace_exporter_builder_set_runtime_id(builder, runtime_id);

    ddog_ExporterTelemetryConfig telemetry_config = {
        .heartbeat = 60000,
        .debug_enabled = true,
    };

    ret = ddog_trace_exporter_builder_enable_telemetry(builder, &telemetry_config);
    if (ret) {
        error = ret->code;
        handle_error(ret);
        goto error;
    }

    ret = ddog_trace_exporter_builder_set_telemetry_instrumentation_sessions(
        builder,
        DDOG_CHARSLICE_C("12345678-1234-1234-1234-123456789abc"),
        DDOG_CHARSLICE_C("87654321-1234-1234-1234-123456789abc"),
        DDOG_CHARSLICE_C(""));
    if (ret) {
        error = ret->code;
        handle_error(ret);
        goto error;
    }

    ret = ddog_trace_exporter_builder_build(builder, &trace_exporter);
    builder = NULL; // Consumed by ddog_trace_exporter_builder_build, including on error.
    if (ret) {
        error = ret->code;
        handle_error(ret);
        goto error;
    }

    printf("TraceExporter created successfully\n");

    // Construct a minimal valid msgpack V04 trace payload: [[{span}]]
    // One trace containing one span with the 7 required fields:
    // service, name, resource, trace_id, span_id, start, duration
    // Hand rolling a payload like this is not scalable. If we need to
    // do this more than once, please write a helper function.
    static const uint8_t trace_payload[] = {
        0x91,                                                       // array(1): one trace
        0x91,                                                       // array(1): one span
        0x87,                                                       // map(7): span fields
        0xa7, 's','e','r','v','i','c','e',                          // key: "service"
        0xa8, 't','e','s','t','_','a','p','p',                      // val: "test_app"
        0xa4, 'n','a','m','e',                                      // key: "name"
        0xab, 'w','e','b','.','r','e','q','u','e','s','t',          // val: "web.request"
        0xa8, 'r','e','s','o','u','r','c','e',                      // key: "resource"
        0xaa, 'G','E','T',' ','/','h','e','l','l','o',              // val: "GET /hello"
        0xa8, 't','r','a','c','e','_','i','d',                      // key: "trace_id"
        0x01,                                                       // val: 1
        0xa7, 's','p','a','n','_','i','d',                          // key: "span_id"
        0x01,                                                       // val: 1
        0xa5, 's','t','a','r','t',                                  // key: "start"
        0xce, 0x3b, 0x9a, 0xca, 0x00,                              // val: 1000000000
        0xa8, 'd','u','r','a','t','i','o','n',                      // key: "duration"
        0xce, 0x1d, 0xcd, 0x65, 0x00,                              // val: 500000000
    };
    ddog_ByteSlice buffer = {
        .ptr = trace_payload,
        .len = sizeof(trace_payload)
    };
    ddog_TraceExporterResponse *response = NULL;

    // Send will deserialize the payload and attempt to forward it to the agent.
    // Without a running agent, this will fail with a network error.
    ret = ddog_trace_exporter_send(trace_exporter, buffer, &response);
    if (ret) {
        printf("Send returned expected error (no agent running): %s\n", ret->msg);
        ddog_trace_exporter_error_free(ret);
    } else {
        printf("Send succeeded\n");
        ddog_trace_exporter_response_free(response);
    }

    ddog_trace_exporter_free(trace_exporter);
    trace_exporter = NULL;

    // Disable file logging if it was enabled
    if (log_path != NULL) {
        struct ddog_Error *err = ddog_logger_disable_file();
        if (err) {
            handle_log_error(err);
        }
    }

    // disable std logging as well
    struct ddog_Error *err = ddog_logger_disable_std();
    if (err) {
        handle_log_error(err);
    }

    return SUCCESS;

error:
    if (trace_exporter) { ddog_trace_exporter_free(trace_exporter); }
    if (builder) { ddog_trace_exporter_builder_free(builder); }
    return error;
}
