// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#include <datadog/common.h>
#include <datadog/shared-runtime.h>
#include <datadog/telemetry.h>
#include <stdbool.h>
#include <stdio.h>

#define TRY(expr)                                                                                  \
  {                                                                                                \
    ddog_MaybeError err = expr;                                                                    \
    if (err.tag == DDOG_OPTION_ERROR_SOME_ERROR) {                                                \
      ddog_CharSlice message = ddog_Error_message(&err.some);                                     \
      fprintf(stderr, "ERROR: %.*s", (int)message.len, (char *)message.ptr);                       \
      return 1;                                                                                    \
    }                                                                                              \
  }

// Prints and frees `error`. Returns true when there was no error.
static bool check_runtime_error(ddog_SharedRuntimeFFIError *error, const char *what) {
  if (error == NULL) {
    return true;
  }
  fprintf(stderr, "%s failed\n", what);
  ddog_shared_runtime_error_free(error);
  return false;
}

int main(void) {
  // One runtime shared by every worker in this process.
  const ddog_ForkSafeRuntime *runtime = NULL;
  if (!check_runtime_error(ddog_shared_runtime_new(&runtime), "runtime creation")) {
    return 1;
  }

  ddog_TelemetryWorkerBuilder *builder;
  ddog_CharSlice service = DDOG_CHARSLICE_C("rust"), lang = DDOG_CHARSLICE_C("libdatadog-example"),
                 lang_version = DDOG_CHARSLICE_C("1.69.0"),
                 tracer_version = DDOG_CHARSLICE_C("0.0.0");
  TRY(ddog_telemetry_builder_instantiate(&builder, service, lang, lang_version, tracer_version));

  ddog_CharSlice endpoint_char = DDOG_CHARSLICE_C("file://./examples_telemetry_shared_runtime.out");
  TRY(ddog_telemetry_builder_with_endpoint_config_endpoint(
      builder, endpoint_char, DDOG_CHARSLICE_C(""), 0, DDOG_CHARSLICE_C(""), false));

  // Build the worker without starting a thread: it runs on the shared runtime instead.
  ddog_TelemetryWorkerHandle *handle = NULL;
  ddog_DynWorker *worker = NULL;
  TRY(ddog_telemetry_builder_build_worker(builder, &handle, &worker));

  ddog_WorkerHandle *worker_handle = NULL;
  if (!check_runtime_error(
          ddog_shared_runtime_spawn_worker(runtime, worker, &worker_handle), "worker spawn")) {
    return 1;
  }

  TRY(ddog_telemetry_handle_start(handle));
  TRY(ddog_telemetry_handle_stop(handle));

  // Drop the telemetry handle, then stop the worker through the shared runtime: it pauses
  // the worker, runs the shutdown logic (a final flush), and unregisters it. Only the
  // thread mode (ddog_telemetry_builder_run) supports
  // ddog_telemetry_handle_wait_for_shutdown.
  ddog_telemetry_handle_drop(handle);
  if (!check_runtime_error(
          ddog_shared_runtime_worker_stop(runtime, worker_handle, 10000), "worker stop")) {
    return 1;
  }

  // The runtime has no workers left. Shut it down to free its threads.
  if (!check_runtime_error(ddog_shared_runtime_shutdown(runtime, 10000), "runtime shutdown")) {
    return 1;
  }

  ddog_shared_runtime_free(runtime);
  return 0;
}
