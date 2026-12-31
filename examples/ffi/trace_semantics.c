// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

// Reads the trace semantics registry. Every check returns a non-zero exit code on failure
// rather than using assert, which Release builds compile out.

#include <datadog/common.h>
#include <datadog/trace-semantics.h>
#include <stdbool.h>
#include <stdio.h>
#include <string.h>

static bool equals(ddog_CharSlice slice, const char *expected) {
  size_t len = strlen(expected);
  return slice.len == len && (len == 0 || memcmp(slice.ptr, expected, len) == 0);
}

static const char *provider_name(ddog_TraceSemanticsProvider provider) {
  switch (provider) {
  case DDOG_TRACE_SEMANTICS_PROVIDER_DATADOG:
    return "datadog";
  case DDOG_TRACE_SEMANTICS_PROVIDER_OTEL:
    return "otel";
  default:
    return "unknown";
  }
}

static void print_entries(ddog_Slice_TraceSemanticsEntry entries) {
  for (size_t i = 0; i < entries.len; i++) {
    const ddog_TraceSemanticsEntry *entry = &entries.ptr[i];
    printf("  %.*s (%s", (int)entry->name.len, entry->name.ptr, provider_name(entry->provider));
    if (entry->version.len > 0) {
      printf(", since %.*s", (int)entry->version.len, entry->version.ptr);
    }
    printf(", %zu condition(s))\n", (size_t)entry->when.len);
  }
}

int main(void) {
  ddog_CharSlice version = ddog_trace_semantics_version();
  ddog_CharSlice content_hash = ddog_trace_semantics_content_hash();
  if (version.len == 0 || content_hash.len == 0) {
    fprintf(stderr, "ERROR: missing registry version or content hash\n");
    return 1;
  }
  printf("Registry version %.*s, content hash %.*s\n", (int)version.len, version.ptr,
         (int)content_hash.len, content_hash.ptr);

  ddog_Slice_CharSlice concepts = ddog_trace_semantics_concepts();
  if (concepts.len == 0) {
    fprintf(stderr, "ERROR: the registry has no concepts\n");
    return 1;
  }
  printf("%zu concepts\n", (size_t)concepts.len);

  ddog_Slice_TraceSemanticsEntry entries;
  if (!ddog_trace_semantics_entries(DDOG_CHARSLICE_C("http.method"), &entries) ||
      entries.len == 0 || !equals(entries.ptr[0].name, "http.request.method")) {
    fprintf(stderr, "ERROR: unexpected entries for http.method\n");
    return 1;
  }
  printf("http.method:\n");
  print_entries(entries);

  if (!ddog_trace_semantics_entries(DDOG_CHARSLICE_C("rpc.grpc.status_code"), &entries)) {
    fprintf(stderr, "ERROR: no entries for rpc.grpc.status_code\n");
    return 1;
  }
  bool found_equals = false;
  for (size_t i = 0; i < entries.len; i++) {
    ddog_Slice_TraceSemanticsCondition when = entries.ptr[i].when;
    for (size_t j = 0; j < when.len; j++) {
      const ddog_TraceSemanticsCondition *condition = &when.ptr[j];
      if (condition->predicate.tag == DDOG_TRACE_SEMANTICS_PREDICATE_EQUALS &&
          equals(condition->attribute, "rpc.system.name") &&
          equals(condition->predicate.equals, "grpc")) {
        printf("%.*s is used when rpc.system.name is grpc\n", (int)entries.ptr[i].name.len,
               entries.ptr[i].name.ptr);
        found_equals = true;
      }
    }
  }
  if (!found_equals) {
    fprintf(stderr, "ERROR: no rpc.system.name == grpc condition for rpc.grpc.status_code\n");
    return 1;
  }

  if (ddog_trace_semantics_entries(DDOG_CHARSLICE_C("not.a.concept"), &entries)) {
    fprintf(stderr, "ERROR: found entries for an unknown concept\n");
    return 1;
  }
  if (ddog_trace_semantics_entries(DDOG_CHARSLICE_C("http.method"), NULL)) {
    fprintf(stderr, "ERROR: accepted a NULL out pointer\n");
    return 1;
  }

  printf("Trace semantics example completed successfully\n");
  return 0;
}
