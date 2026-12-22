// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

// Basic lifecycle example for the OTel thread context FFI: create a context,
// attach it to the current thread, update it in place, swap it for another
// context, then detach and free everything.
//
// Linux-only: the OTel thread context API relies on Linux TLSDESC.

#include <datadog/common.h>
#include <datadog/otel-thread-ctx.h>

#include <stdio.h>
#include <stdlib.h>

static void fail(const char *what) {
  fprintf(stderr, "FAIL: %s\n", what);
  exit(EXIT_FAILURE);
}

int main(void) {
  static const uint8_t trace_id[16] = {0,  1,  2,  3,  4,  5,  6,  7,
                                       8,  9,  10, 11, 12, 13, 14, 15};
  static const uint8_t span_id[8] = {17, 18, 19, 20, 21, 22, 23, 24};
  static const uint8_t other_span_id[8] = {33, 34, 35, 36, 37, 38, 39, 40};
  static const uint8_t local_root_span_id[8] = {17, 18, 19, 20, 21, 22, 23, 24};
  // trace_flags bit 0 means "sampled".
  const uint8_t trace_flags = 0x01;

  // Create an owned context. The caller owns it until it is attached or freed.
  ddog_ThreadContextHandle *first =
      ddog_otel_thread_ctx_new(&trace_id, &span_id, trace_flags, &local_root_span_id);

  // Attach it to the current thread. The context ownership moves to the
  // thread-local slot.
  ddog_ThreadContextHandle *previous = ddog_otel_thread_ctx_attach(first);
  if (previous != NULL) {
    fail("expected no previously attached context on first attach");
  }

  // Update the attached context in place (span switch within the same trace).
  ddog_otel_thread_ctx_update(&trace_id, &other_span_id, trace_flags, &local_root_span_id);

  // Create a second context and swap it in: `update_and_attach` updates the
  // given context, attaches it, and returns the previously attached context,
  // which the caller now owns again.
  ddog_ThreadContextHandle *second =
      ddog_otel_thread_ctx_new(&trace_id, &span_id, trace_flags, &local_root_span_id);
  previous = ddog_otel_thread_ctx_update_and_attach(second, &trace_id, &other_span_id,
                                                    trace_flags, &local_root_span_id);
  if (previous != first) {
    fail("expected update_and_attach to return the previously attached context");
  }

  // Detach the currently attached context. The caller owns the result and must
  // free it.
  ddog_ThreadContextHandle *attached = ddog_otel_thread_ctx_detach();
  if (attached != second) {
    fail("expected detach to return the currently attached context");
  }
  ddog_otel_thread_ctx_free(attached);

  // A second detach returns NULL: the slot is empty now.
  attached = ddog_otel_thread_ctx_detach();
  if (attached != NULL) {
    fail("expected an empty slot after the first detach");
  }

  // Nothing is attached anymore, so the remaining context can be freed.
  ddog_otel_thread_ctx_free(previous);

  printf("OTel thread context lifecycle OK\n");
  return 0;
}
