// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Shared debug-event capture for tests. The global `tracing` subscriber can
//! only be set once per process, so every test that inspects events must use
//! this subscriber.

use std::sync::{Mutex, Once};
use std::thread::ThreadId;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata};

#[derive(Clone, Debug)]
pub(crate) struct CapturedLog {
    pub(crate) level: Level,
    pub(crate) message: String,
}

#[derive(Default)]
struct MessageVisitor(String);

impl Visit for MessageVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            value.clone_into(&mut self.0);
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

static RECORDS: Mutex<Vec<(ThreadId, CapturedLog)>> = Mutex::new(Vec::new());

struct CapturingSubscriber;

impl tracing::Subscriber for CapturingSubscriber {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        *metadata.level() <= Level::DEBUG
    }

    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut message = MessageVisitor::default();
        event.record(&mut message);
        RECORDS.lock().unwrap().push((
            std::thread::current().id(),
            CapturedLog {
                level: *event.metadata().level(),
                message: message.0,
            },
        ));
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

static INIT_SUBSCRIBER: Once = Once::new();

/// Starts capturing for the current thread. Records are kept per thread so
/// tests running in parallel do not see or clear each other's events.
pub(crate) fn start_log_capture() {
    INIT_SUBSCRIBER.call_once(|| {
        let _ = tracing::subscriber::set_global_default(CapturingSubscriber);
    });
    let current = std::thread::current().id();
    RECORDS
        .lock()
        .unwrap()
        .retain(|(thread, _)| *thread != current);
}

pub(crate) fn captured_logs() -> Vec<CapturedLog> {
    let current = std::thread::current().id();
    RECORDS
        .lock()
        .unwrap()
        .iter()
        .filter(|(thread, _)| *thread == current)
        .map(|(_, record)| record.clone())
        .collect()
}
