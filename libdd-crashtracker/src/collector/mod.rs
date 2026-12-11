// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0
#![cfg(unix)]
mod additional_tags;
mod api;
#[cfg(all(target_os = "linux", target_pointer_width = "64", feature = "std"))]
mod assert_interceptor;
mod atomic_set;
mod collector_manager;
mod counters;
mod crash_handler;
pub(crate) mod crash_writer;
mod emitters;
pub(crate) mod fmt_serializer;
mod process_handle;
mod receiver_manager;
mod saguard;
mod signal_handler_manager;
mod signal_safe;
mod spans;

pub use additional_tags::{clear_additional_tags, insert_additional_tag, remove_additional_tag};
pub use api::*;
pub use counters::{OpTypes, begin_op, end_op, reset_counters};
pub use crash_handler::{
    disable, enable, get_expected_receiver_pid, report_unhandled_exception,
    set_expected_receiver_pid, update_config, update_metadata,
};
pub use spans::{clear_spans, clear_traces, insert_span, insert_trace, remove_span, remove_trace};
