// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

// Shows how a runtime tells crashtracker that a signal is recoverable.
// The filter callback handles a raised SIGSEGV with HANDLED_RETURN_IMMEDIATELY: crashtracker
// emits no crash report, does not chain to the default handler, and the program goes on.

#include <datadog/common.h>
#include <datadog/crashtracker.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define MAX_FILE_PATH 512

static ddog_CharSlice slice(const char *s) { return (ddog_CharSlice){.ptr = s, .len = strlen(s)}; }

static void check(bool ok, const char *what) {
  if (!ok) {
    fprintf(stderr, "FAILED: %s\n", what);
    exit(EXIT_FAILURE);
  }
}

static void handle_result(ddog_VoidResult result) {
  if (result.tag == DDOG_VOID_RESULT_ERR) {
    ddog_CharSlice message = ddog_Error_message(&result.err);
    fprintf(stderr, "%.*s\n", (int)message.len, message.ptr);
    ddog_Error_drop(&result.err);
    exit(EXIT_FAILURE);
  }
}

static volatile sig_atomic_t filter_calls = 0;
// Set by the program while it is in a state it knows how to recover from.
static volatile sig_atomic_t recoverable = 0;

// Runs at the start of crashtracker's signal handler, so it must be async-signal-safe.
// `sig_info` is a `siginfo_t *` and `ucontext` a `ucontext_t *`, passed as `void *` so that
// crashtracker.h does not need <signal.h>. A real runtime inspects them to decide.
static enum ddog_crasht_SignalFilterAction filter(int32_t signum, void *sig_info, void *ucontext) {
  (void)sig_info;
  (void)ucontext;
  filter_calls++;
  if (signum == SIGSEGV && recoverable) {
    // Recovered: no crash report, no chaining, return from the signal handler.
    return DDOG_CRASHT_SIGNAL_FILTER_ACTION_HANDLED_RETURN_IMMEDIATELY;
  }
  // Not recoverable: crashtracker reports the crash as usual.
  return DDOG_CRASHT_SIGNAL_FILTER_ACTION_REPORT_CRASH;
}

int main(void) {
  const char *receiver_path = getenv("DDOG_CRASHT_TEST_RECEIVER");
  if (!receiver_path || receiver_path[0] == '\0') {
    receiver_path = "/tmp/libdatadog/bin/libdatadog-crashtracking-receiver";
  }
  const char *output_dir = getenv("DDOG_CRASHT_TEST_OUTPUT_DIR");
  if (!output_dir || output_dir[0] == '\0') {
    output_dir = "/tmp/crashreports";
  }
  char report_url[MAX_FILE_PATH + sizeof("file://")];
  char report_path[MAX_FILE_PATH];
  snprintf(report_path, sizeof(report_path), "%s/crashreport.json", output_dir);
  snprintf(report_url, sizeof(report_url), "file://%s", report_path);

  // A NULL callback is rejected.
  check(ddog_crasht_register_signal_filter_callback(NULL) == DDOG_CRASHT_CALLBACK_RESULT_ERROR,
        "NULL callback is rejected");
  check(!ddog_crasht_is_signal_filter_callback_registered(), "no callback registered yet");

  check(ddog_crasht_register_signal_filter_callback(filter) == DDOG_CRASHT_CALLBACK_RESULT_OK,
        "callback is registered");
  check(ddog_crasht_is_signal_filter_callback_registered(), "callback is reported as registered");

  ddog_crasht_ReceiverConfig receiver_config = {
      .path_to_receiver_binary = slice(receiver_path),
  };
  struct ddog_crasht_Slice_CInt signals = ddog_crasht_default_signals();
  ddog_crasht_Config config = {
      .endpoint = {.url = slice(report_url)},
      .resolve_frames = DDOG_CRASHT_STACKTRACE_COLLECTION_DISABLED,
      .signals = {.ptr = signals.ptr, .len = signals.len},
  };
  ddog_crasht_Metadata metadata = {
      .library_name = DDOG_CHARSLICE_C("crashtracking-signal-filter-test"),
      .library_version = DDOG_CHARSLICE_C("1.0.0"),
      .family = DDOG_CHARSLICE_C("crashtracking-test"),
  };
  remove(report_path);
  handle_result(ddog_crasht_init(config, receiver_config, metadata));

  // Without the filter, this would send a crash report and kill the process.
  recoverable = 1;
  raise(SIGSEGV);
  recoverable = 0;

  check(filter_calls == 1, "filter called once");
  FILE *report = fopen(report_path, "r");
  bool report_exists = report != NULL;
  if (report_exists) {
    fclose(report);
  }
  check(!report_exists, "no crash report");

  check(ddog_crasht_clear_signal_filter_callback() == DDOG_CRASHT_CALLBACK_RESULT_OK,
        "callback is cleared");
  check(!ddog_crasht_is_signal_filter_callback_registered(), "callback is no longer registered");

  printf("Signal filter handled the raised SIGSEGV: no crash report\n");
  return 0;
}
