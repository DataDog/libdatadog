// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#include <datadog/common.h>
#include <datadog/telemetry.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define TRY(expr)                                                                                  \
  {                                                                                                \
    ddog_MaybeError err = expr;                                                                    \
    if (err.tag == DDOG_OPTION_ERROR_SOME_ERROR) {                                                 \
      ddog_CharSlice message = ddog_Error_message(&err.some);                                      \
      fprintf(stderr, "ERROR: %.*s", (int)message.len, (char *)message.ptr);                       \
      return 1;                                                                                    \
    }                                                                                              \
  }

int main(void) {
  ddog_TelemetryWorkerBuilder *builder;
  ddog_CharSlice service = DDOG_CHARSLICE_C("rust"), lang = DDOG_CHARSLICE_C("libdatadog-example"),
                 lang_version = DDOG_CHARSLICE_C("1.69.0"),
                 tracer_version = DDOG_CHARSLICE_C("0.0.0");
  TRY(ddog_telemetry_builder_instantiate(&builder, service, lang, lang_version, tracer_version));

  ddog_CharSlice endpoint_char = DDOG_CHARSLICE_C("file://./examples_telemetry.out");
  TRY(ddog_telemetry_builder_with_endpoint_config_endpoint(
      builder, endpoint_char, DDOG_CHARSLICE_C(""), 0, DDOG_CHARSLICE_C(""), false));

  ddog_CharSlice runtime_id = DDOG_CHARSLICE_C("fa1f0ed0-8a3a-49e8-8f23-46fb44e24579"),
                 service_version = DDOG_CHARSLICE_C("1.0"), env = DDOG_CHARSLICE_C("test");
  TRY(ddog_telemetry_builder_with_str_runtime_id(builder, runtime_id));
  TRY(ddog_telemetry_builder_with_str_application_service_version(builder, service_version));
  TRY(ddog_telemetry_builder_with_str_application_env(builder, env));

  TRY(ddog_telemetry_builder_with_bool_config_telemetry_debug_logging_enabled(builder, true));
  TRY(ddog_telemetry_builder_with_heartbeat_interval_ms(builder, 30000));
  TRY(ddog_telemetry_builder_with_extended_heartbeat_interval_ms(builder, 0)); // 0 = default
  TRY(ddog_telemetry_builder_with_endpoints_message_limit(builder, 0)); // 0 = default
  TRY(ddog_telemetry_builder_with_direct_submission_enabled(builder, false));

  // Write telemetry to a file so the output can be checked below.
  TRY(ddog_telemetry_builder_with_endpoint_config_endpoint(
      builder, DDOG_CHARSLICE_C("file://./examples_telemetry.out"), DDOG_CHARSLICE_C(""), 0,
      DDOG_CHARSLICE_C(""), false));

  // Reported in the install_signature field of app-started.
  TRY(ddog_telemetry_builder_with_install_signature(
      builder, DDOG_CHARSLICE_C("example-install-id"), DDOG_CHARSLICE_C("example-install-type"),
      DDOG_CHARSLICE_C("1700000000")));

  // Reported in the products field of app-started.
  TRY(ddog_telemetry_builder_with_product(builder, DDOG_CHARSLICE_C("appsec"), true,
                                          DDOG_CHARSLICE_C("1.0.0"), 0, DDOG_CHARSLICE_C("")));

  ddog_TelemetryWorkerHandle *handle;
  TRY(ddog_telemetry_builder_run(builder, &handle));
  TRY(ddog_telemetry_handle_start(handle));

  TRY(ddog_telemetry_handle_stop(handle));
  ddog_telemetry_handle_wait_for_shutdown(handle);

  return 0;
}
