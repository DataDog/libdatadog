// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The capture of the log lines that the code under test emits.

use std::sync::{Arc, Mutex};

/// A log writer that appends every line to a shared buffer.
#[derive(Clone, Default)]
struct CapturedLog(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for CapturedLog {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Run `code` and return its result with the log lines that it emitted on
/// the current thread.
///
/// tracing caches the interest of a log call site when the call site is
/// first hit. While a single dispatcher is registered, it asks only the
/// default dispatcher of the thread that hits the call site. A call site
/// that another test thread hits first while this capture runs is cached
/// as uninteresting, so a call site that a test captures must be hit by
/// no other test.
pub(super) fn capture_log<R>(code: impl FnOnce() -> R) -> (R, String) {
    let log = CapturedLog::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer({
            let log = log.clone();
            move || log.clone()
        })
        .finish();
    let result = tracing::subscriber::with_default(subscriber, code);
    let logged = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    (result, logged)
}
