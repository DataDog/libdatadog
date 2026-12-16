// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! OTel process + thread context collection via a sidecar (Unix socket) receiver.
//!
//! Same setup as `test_027_otel_process_ctx`, but uses the sidecar path so the
//! collector (forked child) reads the process context via `emit_otel_process_context`
//! and streams it over the pipe.

use crate::modes::behavior::Behavior;
use libdd_crashtracker::CrashtrackerConfiguration;
use std::path::Path;

pub use super::test_027_otel_process_ctx::{
    ARRAY_ATTR_KEY, ARRAY_ATTR_VALUE, BOOL_ATTR_KEY, BOOL_ATTR_VALUE, DOUBLE_ATTR_KEY,
    DOUBLE_ATTR_VALUE, EXTRA_ATTR_KEY, EXTRA_ATTR_VALUE, HTTP_METHOD, HTTP_ROUTE, INT_ATTR_KEY,
    INT_ATTR_VALUE, SDK_LANGUAGE, SDK_VERSION, SERVICE_NAME, TRACE_ID,
};

pub struct Test;

impl Behavior for Test {
    fn setup(
        &self,
        _output_dir: &Path,
        config: &mut CrashtrackerConfiguration,
    ) -> anyhow::Result<()> {
        let socket_path = std::env::var("DD_TEST_UNIX_SOCKET_PATH")
            .expect("DD_TEST_UNIX_SOCKET_PATH must be set for sidecar tests");
        config.set_unix_socket_path(socket_path);
        config.set_collect_all_threads(true);
        config.set_collect_otel_thread_contexts(true);
        config.set_collect_otel_process_context(true);
        config.set_max_threads(32);

        if let Ok(pid_str) = std::env::var("DD_TEST_RECEIVER_PID")
            && let Ok(pid) = pid_str.parse::<i32>()
        {
            libdd_crashtracker::set_expected_receiver_pid(pid);
        }

        Ok(())
    }

    fn pre(&self, _output_dir: &Path) -> anyhow::Result<()> {
        Ok(())
    }

    fn post(&self, output_dir: &Path) -> anyhow::Result<()> {
        super::test_027_otel_process_ctx::Test.post(output_dir)
    }
}
