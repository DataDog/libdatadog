// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#include <datadog/common.h>
#include <datadog/profiling.h>
#include <datadog/remote-config.h>
#include <stdio.h>
#include <string.h>

#define APPLY_STATE_ACKNOWLEDGED 2

static const ddog_CharSlice TAGS[] = {DDOG_CHARSLICE_C_BARE("team:example")};
static const ddog_CharSlice PRODUCTS[] = {DDOG_CHARSLICE_C_BARE("LIVE_DEBUGGING")};
static const ddog_CharSlice UNKNOWN_PRODUCTS[] = {DDOG_CHARSLICE_C_BARE("NOT_A_PRODUCT")};

// Prints and drops the error of `result`, if any. Returns whether it was one containing `expected`.
static bool consume_error(ddog_VoidResult result, const char *what, const char *expected) {
  if (result.tag != DDOG_VOID_RESULT_ERR) {
    fprintf(stderr, "%s: expected an error\n", what);
    return false;
  }
  // The slice is not NUL terminated
  ddog_CharSlice slice = ddog_Error_message(&result.err);
  char message[512];
  snprintf(message, sizeof(message), "%.*s", (int)slice.len, slice.ptr);
  ddog_Error_drop(&result.err);
  printf("%s: %s\n", what, message);
  return strstr(message, expected) != NULL;
}

// Returns whether `result` is a success, otherwise prints and drops its error.
static bool succeeded(ddog_VoidResult result, const char *what) {
  if (result.tag == DDOG_VOID_RESULT_OK) {
    return true;
  }
  consume_error(result, what, "");
  return false;
}

// Applies and releases what a successful fetch returned.
static bool apply_changes(ddog_RcClient *client, ddog_RcChanges changes) {
  bool ok = true;
  for (uintptr_t i = 0; i < changes.len; i++) {
    const ddog_RcChange *change = &changes.ptr[i];
    ddog_CharSlice path = {.ptr = NULL, .len = change->path_len};
    path.ptr = (const char *)change->path_ptr;
    if (change->kind == DDOG_RC_CHANGE_REMOVE) {
      printf("removed %.*s\n", (int)path.len, path.ptr);
      continue;
    }
    printf("applying %.*s: %.*s\n", (int)path.len, path.ptr, (int)change->contents_len,
           (const char *)change->contents_ptr);
    // The contents may also be kept, and dropped later
    ddog_rc_content_drop(change->contents_owner);
    ok &= succeeded(ddog_rc_client_set_apply_state(client, path, APPLY_STATE_ACKNOWLEDGED,
                                                   DDOG_CHARSLICE_C("")),
                    "apply state");
  }
  ddog_rc_changes_drop(changes);
  return ok;
}

int main(void) {
  // Nothing listens on port 1, so requests to it are refused.
  ddog_Endpoint *endpoint = ddog_endpoint_from_url(DDOG_CHARSLICE_C("http://127.0.0.1:1"));
  if (endpoint == NULL) {
    return 1;
  }
  ddog_endpoint_set_timeout(endpoint, 2000);

  ddog_RcClientConfig config = {
      .language = DDOG_CHARSLICE_C("c"),
      .tracer_version = DDOG_CHARSLICE_C("1.0.0"),
      .runtime_id = DDOG_CHARSLICE_C("6b2ac4b0-9a5c-4d5c-8b3f-0d4c9c0d3a11"),
      .client_id = DDOG_CHARSLICE_C("0e7a3d5e-3f0b-4b8e-9d57-52a0b2d1c1f7"),
      .target =
          {
              .service = DDOG_CHARSLICE_C("example"),
              .env = DDOG_CHARSLICE_C("test"),
              .app_version = DDOG_CHARSLICE_C("1.2.3"),
              .tags = {.ptr = TAGS, .len = 1},
          },
  };
  ddog_RcClient *client = NULL;
  bool created = succeeded(ddog_rc_client_new(&config, endpoint, &client), "client creation");
  // The client has its own copy
  ddog_endpoint_drop(endpoint);
  if (!created) {
    return 1;
  }

  ddog_Slice_CharSlice unknown = {.ptr = UNKNOWN_PRODUCTS, .len = 1};
  if (!consume_error(ddog_rc_client_set_products(client, unknown, 0), "unknown product",
                     "NOT_A_PRODUCT")) {
    return 1;
  }
  ddog_Slice_CharSlice products = {.ptr = PRODUCTS, .len = 1};
  if (!succeeded(ddog_rc_client_set_products(client, products, 0), "products")) {
    return 1;
  }

  // A real client does this every few seconds
  ddog_RcChanges changes;
  ddog_VoidResult fetched = ddog_rc_client_fetch(client, NULL, &changes);
  if (fetched.tag == DDOG_VOID_RESULT_OK) {
    fprintf(stderr, "expected the connection to be refused\n");
    apply_changes(client, changes);
    return 1;
  }
  consume_error(fetched, "refused connection", "");

  // On shutdown, another thread cancels its clone of the token to abort an ongoing fetch
  ddog_CancellationToken token = ddog_CancellationToken_new();
  ddog_CancellationToken clone = ddog_CancellationToken_clone(&token);
  ddog_CancellationToken_cancel(&clone);
  ddog_CancellationToken_drop(&clone);
  bool cancelled =
      consume_error(ddog_rc_client_fetch(client, &token, &changes), "cancelled fetch", "cancelled");
  ddog_CancellationToken_drop(&token);

  ddog_rc_client_drop(client);
  return cancelled ? 0 : 1;
}
