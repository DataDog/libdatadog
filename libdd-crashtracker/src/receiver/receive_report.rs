// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#[cfg(target_os = "linux")]
use crate::StacktraceCollection;
#[cfg(target_os = "linux")]
use crate::ptrace_collector::{crash_site_registers, parse_hex_address};
use crate::{
    CrashtrackerConfiguration, StackTrace,
    crash_info::{
        CrashInfo, CrashInfoBuilder, ErrorKind, SigInfo, Span, SpansToClose, StackFrame, Ucontext,
    },
    receiver::debug_logger::{DebugLogger, ReceiverIssue},
    runtime_callback::RuntimeStack,
    shared::constants::*,
};

use anyhow::Context;
use libdd_telemetry::data::LogLevel;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use tokio::io::AsyncBufReadExt;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct RuntimeStackFrame {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    column: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    function: Vec<u8>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    type_name: Vec<u8>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    file: Vec<u8>,
}

impl From<RuntimeStackFrame> for StackFrame {
    fn from(value: RuntimeStackFrame) -> Self {
        let mut stack_frame = StackFrame::new();
        stack_frame.function = if value.function.is_empty() {
            None
        } else {
            Some(String::from_utf8_lossy(&value.function).to_string())
        };
        stack_frame.type_name = if value.type_name.is_empty() {
            None
        } else {
            Some(String::from_utf8_lossy(&value.type_name).to_string())
        };
        stack_frame.file = if value.file.is_empty() {
            None
        } else {
            Some(String::from_utf8_lossy(&value.file).to_string())
        };
        stack_frame.line = value.line;
        stack_frame.column = value.column;
        stack_frame
    }
}

/// Controls file access and process inspection for a crash report. IPC workers may have fewer
/// privileges than the receiver's host, so select this policy from the connection, not the report.
#[derive(Debug, Clone, Copy)]
pub enum ReceiverFileAccess {
    /// Use the configured paths and process ID for a trusted collector.
    Trusted,
    /// Constrain attachment paths, use the authenticated peer's PID and skip receiver-side
    /// symbolization and remote unwinding.
    Restricted { peer_pid: u32 },
}

impl ReceiverFileAccess {
    pub(crate) fn is_restricted(&self) -> bool {
        matches!(self, ReceiverFileAccess::Restricted { .. })
    }
}

/// The crashtracker collector sends data in blocks.
/// This enum tracks which block we're currently in, and, for multi-line blocks,
/// collects the partial data until the block is closed and it can be appended
/// to the CrashReport.
#[derive(Debug)]
pub(crate) enum StdinState {
    AdditionalTags,
    Config,
    Counters,
    Done,
    File(String, Vec<String>),
    Kind,
    Metadata,
    ProcInfo,
    SigInfo,
    SpanIds,
    StackTrace,
    Threads,
    TraceIds,
    /// Inside a spans to close block: its line, once read.
    SpansToClose(Option<String>),
    /// Inside a spans to close block already dropped, up to its end.
    SpansToCloseSkipped,
    Ucontext,
    Waiting,
    WholeStackTrace,
    // StackFrame is always emitted as one stream of all the frames but StackString
    // may have lines that we need to accumulate depending on runtime (e.g. Python)
    RuntimeStackFrame(Vec<StackFrame>),
    RuntimeStackString(Vec<String>),
    Message,
    /// Hex-encoded protobuf payload of the OTel process context.
    OtelProcessCtx,
    /// A single OTel thread context record. The tid comes from the begin
    /// marker; the hex-encoded 640-byte record is on the next line.
    OtelThreadCtx(i32),
    /// OTel TLS resolution data (DTV walk parameters and/or TP-relative offset).
    OtelTlsResolution,
}

/// A state machine that processes data from the crash-tracker collector line by
/// line.  The crashtracker collector sends data in blocks, so we use a `state`
/// variable to track which block we're in and collect partial data.
/// Once we reach the end of a block, append the block's data to `crashinfo`.
fn process_line(
    builder: &mut CrashInfoBuilder,
    config: &mut Option<CrashtrackerConfiguration>,
    line: &str,
    state: StdinState,
    debug_logger: &DebugLogger,
) -> anyhow::Result<StdinState> {
    let next = match state {
        StdinState::AdditionalTags if line.starts_with(DD_CRASHTRACK_END_ADDITIONAL_TAGS) => {
            StdinState::Waiting
        }
        StdinState::AdditionalTags => {
            let additional_tags: Vec<String> = serde_json::from_str(line)?;
            builder.with_experimental_additional_tags(additional_tags)?;
            StdinState::AdditionalTags
        }

        StdinState::Config if line.starts_with(DD_CRASHTRACK_END_CONFIG) => StdinState::Waiting,
        StdinState::Config => {
            if config.is_some() {
                // The config might contain sensitive data, don't log it.
                eprintln!("Unexpected double config");
            }
            *config = Some(serde_json::from_str(line)?);
            StdinState::Config
        }

        StdinState::Counters if line.starts_with(DD_CRASHTRACK_END_COUNTERS) => StdinState::Waiting,
        StdinState::Counters => {
            let v: serde_json::Value = serde_json::from_str(line)?;
            let map = v.as_object().context("Expected map type value")?;
            anyhow::ensure!(map.len() == 1);
            let (key, val) = map
                .iter()
                .next()
                .context("we know there is one value here")?;
            let val = val.as_i64().context("Vals are ints")?;
            builder.with_counter(key.clone(), val)?;
            StdinState::Counters
        }

        StdinState::Threads if line.starts_with(DD_CRASHTRACK_END_THREADS) => StdinState::Waiting,
        StdinState::Threads => {
            // Attached as it arrives, so a stream cut short by EOF or the deadline keeps the
            // threads it did deliver. Untrusted like every other line here: a malformed entry
            // ends the report rather than being guessed at.
            let mut thread: crate::crash_info::ThreadData = serde_json::from_str(line)?;
            if thread.crashed {
                recover_received_stack(builder, config.as_ref(), &mut thread.stack);
            }
            builder.with_thread(thread)?;
            StdinState::Threads
        }

        StdinState::WholeStackTrace if line.starts_with(DD_CRASHTRACK_END_WHOLE_STACKTRACE) => {
            StdinState::Waiting
        }
        StdinState::WholeStackTrace => {
            let mut stacktrace: StackTrace = serde_json::from_str(line)?;
            recover_received_stack(builder, config.as_ref(), &mut stacktrace);
            builder.with_stack(stacktrace)?;
            StdinState::WholeStackTrace
        }

        StdinState::Done => {
            builder.with_log_message(
                format!("Unexpected line after crashreport is done: {line}"),
                true,
            )?;
            StdinState::Done
        }

        StdinState::File(filename, lines) if line.starts_with(DD_CRASHTRACK_END_FILE) => {
            builder.with_file_and_contents(filename, lines)?;
            StdinState::Waiting
        }
        StdinState::File(name, mut contents) => {
            contents.push(line.to_string());
            StdinState::File(name, contents)
        }

        StdinState::Kind if line.starts_with(DD_CRASHTRACK_END_KIND) => StdinState::Waiting,
        StdinState::Kind => {
            let kind: ErrorKind = serde_json::from_str(line)?;
            builder.with_kind(kind)?;
            StdinState::Kind
        }

        StdinState::Metadata if line.starts_with(DD_CRASHTRACK_END_METADATA) => StdinState::Waiting,
        StdinState::Metadata => {
            let metadata = serde_json::from_str(line)?;
            builder.with_metadata(metadata)?;
            StdinState::Metadata
        }

        StdinState::ProcInfo if line.starts_with(DD_CRASHTRACK_END_PROCINFO) => StdinState::Waiting,
        StdinState::ProcInfo => {
            let proc_info = serde_json::from_str(line)?;
            builder.with_proc_info(proc_info)?;
            StdinState::ProcInfo
        }
        StdinState::RuntimeStackFrame(frames)
            if line.starts_with(DD_CRASHTRACK_END_RUNTIME_STACK_FRAME) =>
        {
            let runtime_stack = RuntimeStack {
                format: "Datadog Runtime Callback 1.0".to_string(),
                frames,
                stacktrace_string: None,
            };
            builder.with_experimental_runtime_stack(runtime_stack)?;
            StdinState::Waiting
        }
        StdinState::RuntimeStackFrame(mut frames) => {
            let frame_json: RuntimeStackFrame = serde_json::from_str(line)?;
            frames.push(frame_json.into());
            StdinState::RuntimeStackFrame(frames)
        }
        StdinState::RuntimeStackString(lines)
            if line.starts_with(DD_CRASHTRACK_END_RUNTIME_STACK_STRING) =>
        {
            let runtime_stack = RuntimeStack {
                format: "Datadog Runtime Callback 1.0".to_string(),
                frames: vec![],
                stacktrace_string: Some(lines.join("\n")),
            };
            builder.with_experimental_runtime_stack(runtime_stack)?;
            StdinState::Waiting
        }
        StdinState::RuntimeStackString(mut lines) => {
            lines.push(line.to_string());
            StdinState::RuntimeStackString(lines)
        }
        StdinState::SigInfo if line.starts_with(DD_CRASHTRACK_END_SIGINFO) => StdinState::Waiting,
        StdinState::SigInfo => {
            let sig_info: SigInfo = serde_json::from_str(line)?;
            if !builder.has_message() {
                let message = format!(
                    "Process terminated with {:?} ({:?})",
                    sig_info.si_code_human_readable, sig_info.si_signo_human_readable
                );
                builder.with_message(message)?;
            }

            builder.with_timestamp_now()?;
            builder.with_sig_info(sig_info)?;
            builder.with_incomplete(true)?;
            StdinState::SigInfo
        }

        StdinState::Message if line.starts_with(DD_CRASHTRACK_END_MESSAGE) => StdinState::Waiting,
        StdinState::Message => {
            let unescaped = line.replace("\\n", "\n").replace("\\r", "\r");
            builder.with_message(unescaped)?;
            StdinState::Message
        }

        StdinState::SpanIds if line.starts_with(DD_CRASHTRACK_END_SPAN_IDS) => StdinState::Waiting,
        StdinState::SpanIds => {
            let span_ids: Vec<Span> = serde_json::from_str(line)?;
            builder.with_span_ids(span_ids)?;
            StdinState::SpanIds
        }

        StdinState::StackTrace if line.starts_with(DD_CRASHTRACK_END_STACKTRACE) => {
            builder.with_stack_set_complete()?;
            StdinState::Waiting
        }
        StdinState::StackTrace => {
            let frame = serde_json::from_str(line)?;
            builder.with_stack_frame(frame, true)?;
            StdinState::StackTrace
        }

        StdinState::TraceIds if line.starts_with(DD_CRASHTRACK_END_TRACE_IDS) => {
            StdinState::Waiting
        }
        StdinState::TraceIds => {
            let trace_ids: Vec<Span> = serde_json::from_str(line)?;
            builder.with_trace_ids(trace_ids)?;
            StdinState::TraceIds
        }
        StdinState::SpansToClose(block) if line.starts_with(DD_CRASHTRACK_END_SPANS_TO_CLOSE) => {
            let spans = match block {
                Some(block) => SpansToClose::parse(&block),
                None => Err(anyhow::anyhow!("empty block")),
            };
            match spans {
                Ok(spans) => builder.with_spans_to_close(spans)?,
                Err(e) => {
                    builder.with_log_message(format!("Dropped spans to close: {e:#}"), true)?
                }
            }
            StdinState::Waiting
        }
        // The block is one line; a second one makes it unreadable, not the report.
        StdinState::SpansToClose(None) => StdinState::SpansToClose(Some(line.to_string())),
        StdinState::SpansToClose(Some(_)) => {
            builder.with_log_message(
                "Dropped spans to close: more than one line".to_string(),
                true,
            )?;
            StdinState::SpansToCloseSkipped
        }
        StdinState::SpansToCloseSkipped if line.starts_with(DD_CRASHTRACK_END_SPANS_TO_CLOSE) => {
            StdinState::Waiting
        }
        StdinState::SpansToCloseSkipped => StdinState::SpansToCloseSkipped,

        StdinState::Ucontext if line.starts_with(DD_CRASHTRACK_END_UCONTEXT) => StdinState::Waiting,
        StdinState::Ucontext => {
            let ucontext: Ucontext = serde_json::from_str(line)?;
            builder.with_ucontext(ucontext)?;
            StdinState::Ucontext
        }

        StdinState::Waiting if line.starts_with(DD_CRASHTRACK_BEGIN_ADDITIONAL_TAGS) => {
            StdinState::AdditionalTags
        }
        StdinState::Waiting if line.starts_with(DD_CRASHTRACK_BEGIN_SPANS_TO_CLOSE) => {
            StdinState::SpansToClose(None)
        }
        StdinState::Waiting if line.starts_with(DD_CRASHTRACK_BEGIN_CONFIG) => StdinState::Config,
        StdinState::Waiting if line.starts_with(DD_CRASHTRACK_BEGIN_COUNTERS) => {
            StdinState::Counters
        }
        StdinState::Waiting if line.starts_with(DD_CRASHTRACK_BEGIN_FILE) => {
            let (_, filename) = line.split_once(' ').unwrap_or(("", "MISSING_FILENAME"));
            StdinState::File(filename.to_string(), vec![])
        }
        StdinState::Waiting if line.starts_with(DD_CRASHTRACK_BEGIN_KIND) => StdinState::Kind,
        StdinState::Waiting if line.starts_with(DD_CRASHTRACK_BEGIN_METADATA) => {
            StdinState::Metadata
        }
        StdinState::Waiting if line.starts_with(DD_CRASHTRACK_BEGIN_PROCINFO) => {
            StdinState::ProcInfo
        }
        StdinState::Waiting if line.starts_with(DD_CRASHTRACK_BEGIN_SIGINFO) => StdinState::SigInfo,
        StdinState::Waiting if line.starts_with(DD_CRASHTRACK_BEGIN_MESSAGE) => StdinState::Message,
        StdinState::Waiting if line.starts_with(DD_CRASHTRACK_BEGIN_SPAN_IDS) => {
            StdinState::SpanIds
        }
        StdinState::Waiting if line.starts_with(DD_CRASHTRACK_BEGIN_STACKTRACE) => {
            StdinState::StackTrace
        }
        StdinState::Waiting if line.starts_with(DD_CRASHTRACK_BEGIN_RUNTIME_STACK_STRING) => {
            StdinState::RuntimeStackString(vec![])
        }
        StdinState::Waiting if line.starts_with(DD_CRASHTRACK_BEGIN_RUNTIME_STACK_FRAME) => {
            StdinState::RuntimeStackFrame(vec![])
        }
        StdinState::Waiting if line.starts_with(DD_CRASHTRACK_BEGIN_THREADS) => StdinState::Threads,
        StdinState::Waiting if line.starts_with(DD_CRASHTRACK_BEGIN_TRACE_IDS) => {
            StdinState::TraceIds
        }
        StdinState::Waiting if line.starts_with(DD_CRASHTRACK_BEGIN_UCONTEXT) => {
            StdinState::Ucontext
        }
        StdinState::Waiting if line.starts_with(DD_CRASHTRACK_BEGIN_WHOLE_STACKTRACE) => {
            StdinState::WholeStackTrace
        }
        StdinState::OtelTlsResolution
            if line.starts_with(DD_CRASHTRACK_END_OTEL_TLS_RESOLUTION) =>
        {
            StdinState::Waiting
        }
        StdinState::OtelTlsResolution => {
            #[cfg(all(target_os = "linux", feature = "otel-ctx"))]
            if let Ok(resolution) =
                serde_json::from_str::<crate::otel_tls_reader::OtelTlsResolution>(line)
            {
                builder.otel_tls_resolution = Some(resolution);
            }
            StdinState::OtelTlsResolution
        }
        StdinState::Waiting if line.starts_with(DD_CRASHTRACK_BEGIN_OTEL_PROCESS_CTX) => {
            StdinState::OtelProcessCtx
        }
        StdinState::OtelProcessCtx if line.starts_with(DD_CRASHTRACK_END_OTEL_PROCESS_CTX) => {
            StdinState::Waiting
        }
        StdinState::OtelProcessCtx => {
            if let Some(ctx) = decode_hex_process_context(line.trim()) {
                let _ = builder.with_otel_process_context(ctx);
            }
            StdinState::OtelProcessCtx
        }
        StdinState::Waiting if line.starts_with(DD_CRASHTRACK_BEGIN_OTEL_TLS_RESOLUTION) => {
            StdinState::OtelTlsResolution
        }
        StdinState::Waiting if line.starts_with(DD_CRASHTRACK_BEGIN_OTEL_THREAD_CTX) => {
            // "DD_CRASHTRACK_BEGIN_OTEL_THREAD_CTX <tid>"
            let tid = line
                .strip_prefix(DD_CRASHTRACK_BEGIN_OTEL_THREAD_CTX)
                .unwrap_or("")
                .trim()
                .parse::<i32>()
                .unwrap_or(0);
            StdinState::OtelThreadCtx(tid)
        }
        StdinState::OtelThreadCtx(_) if line.starts_with(DD_CRASHTRACK_END_OTEL_THREAD_CTX) => {
            StdinState::Waiting
        }
        StdinState::OtelThreadCtx(tid) => {
            #[cfg(all(target_os = "linux", feature = "otel-ctx"))]
            if let Some(ctx) = decode_hex_otel_thread_record(tid, line.trim()) {
                builder
                    .otel_thread_contexts
                    .get_or_insert_with(Vec::new)
                    .push(ctx);
            }
            #[cfg(not(all(target_os = "linux", feature = "otel-ctx")))]
            let _ = tid;
            StdinState::OtelThreadCtx(tid)
        }
        StdinState::Waiting if line.starts_with(DD_CRASHTRACK_DONE) => {
            builder.with_incomplete(false)?;
            StdinState::Done
        }
        StdinState::Waiting => {
            let msg = format!("Unexpected line while receiving crashreport: {line}");
            builder.with_log_message(msg.clone(), true)?;
            debug_logger.emit(
                ReceiverIssue::UnexpectedLine,
                &builder.uuid.to_string(),
                msg,
                LogLevel::Warn,
            );
            StdinState::Waiting
        }
    };
    Ok(next)
}

/// Listens to `stream`, reading it line by line, until
/// 1. A crash-report is received, in which case it is processed for upload, and we return
///    Some(CrashInfo)
/// 2. `stdin` closes without a crash report (i.e. if the parent terminated normally). In this case
///    we return "None".
///
/// Borrows `stream` rather than consuming it. The crashing process blocks on
/// POLLHUP from this connection, so closing it here would release that process
/// before the caller has symbolized the report, and symbolization reads
/// `/proc/<pid>/maps`. The caller decides when to close.
pub(crate) async fn receive_report_from_stream(
    timeout: Duration,
    stream: &mut (impl AsyncBufReadExt + std::marker::Unpin),
    access: ReceiverFileAccess,
) -> anyhow::Result<Option<(CrashtrackerConfiguration, CrashInfo)>> {
    let mut builder = CrashInfoBuilder::new();
    let mut stdin_state = StdinState::Waiting;
    let mut config: Option<CrashtrackerConfiguration> = None;
    // Usable before the collector sends anything, so a receiver that never gets
    // a config or metadata block can still report why. Upgraded in the loop as
    // those blocks arrive.
    let mut debug_logger = DebugLogger::new(None, None);

    let mut crash_ping_sent = false;

    let mut lines = stream.lines();
    let deadline = Instant::now() + timeout;

    //TODO: This assumes that the input is valid UTF-8.
    loop {
        // Re-point the debug logger at the real endpoint and application once
        // the config and metadata blocks arrive. Cheap no-op until they do.
        debug_logger.update(config.as_ref(), builder.metadata.as_ref());

        // We need to wait until at least we receive config, metadata, and kind (on non-Windows
        // platforms) before sending the crash ping
        if !crash_ping_sent && builder.is_ping_ready() {
            if builder.timestamp.is_none() {
                builder.with_timestamp_now()?;
            }
            if let Some(ref config_ref) = config {
                let config_clone = config_ref.clone();
                crash_ping_sent = true;
                // Spawn crash ping sending in a separate task
                let crash_ping = builder.build_crash_ping()?;

                let endpoint = config_clone
                    .endpoint()
                    .clone()
                    .unwrap_or_else(crate::crash_info::default_agent_endpoint);

                tokio::task::spawn(async move {
                    if let Err(e) = crash_ping.upload_to_endpoint_async(&endpoint).await {
                        eprintln!("Failed to send crash ping: {e}");
                    }
                });
            } else {
                eprintln!("No config found, skipping crash ping");
            }
        }
        let next_line = tokio::time::timeout_at(deadline.into(), lines.next_line()).await;
        let Ok(next_line) = next_line else {
            builder.with_log_message(format!("Timeout: {next_line:?}"), true)?;
            debug_logger.emit(
                ReceiverIssue::Timeout,
                &builder.uuid.to_string(),
                format!("Timeout while waiting for crash report input: {next_line:?}"),
                LogLevel::Warn,
            );
            break;
        };
        let Ok(next_line) = next_line else {
            builder.with_log_message(format!("IO Error: {next_line:?}"), true)?;
            // We ignore error from uploading the log to telemetry, because what are we going to do?
            // If upload is failing, its not worth the effort to retry the request so we should just
            // continue on. At least we will get the log message in the crash info
            debug_logger.emit(
                ReceiverIssue::IoError,
                &builder.uuid.to_string(),
                format!("IO error while reading crash report input: {next_line:?}"),
                LogLevel::Warn,
            );
            break;
        };
        let Some(next_line) = next_line else { break };

        match process_line(
            &mut builder,
            &mut config,
            &next_line,
            stdin_state,
            &debug_logger,
        ) {
            Ok(next_state) => {
                stdin_state = next_state;
                if matches!(stdin_state, StdinState::Done) {
                    break;
                }
            }
            Err(e) => {
                // If the input is corrupted, stop and salvage what we can
                builder.with_log_message(
                    format!("Unable to process line: {next_line}. Error: {e}"),
                    true,
                )?;
                debug_logger.emit(
                    ReceiverIssue::ProcessLine,
                    &builder.uuid.to_string(),
                    format!("Unable to process line: {next_line}. Error: {e}"),
                    LogLevel::Warn,
                );
                break;
            }
        }
    }

    if !builder.has_data() {
        // Nothing arrived at all, so there is no crash report to build and no
        // config to upload it with. The default-agent logger is all we have, and
        // this log is the only signal that the receiver ran and got nothing.
        // Waited on rather than spawned: we return right after, and the caller
        // drops the runtime, which would cancel a pending spawned task.
        debug_logger
            .emit_and_wait(
                ReceiverIssue::NoData,
                &builder.uuid.to_string(),
                "Receiver received no data".to_string(),
                LogLevel::Warn,
            )
            .await;
        return Ok(None);
    }

    // Use the authenticated PID before any process inspection. The reported PID could name the
    // privileged host instead of the worker.
    if let ReceiverFileAccess::Restricted { peer_pid } = access {
        let claimed = builder.proc_info.as_ref().map(|p| p.pid);
        if let Some(claimed) = claimed
            && claimed != peer_pid
        {
            builder.with_log_message(
                format!(
                    "Restricting crash process inspection to the authenticated peer pid \
                         {peer_pid} (report claimed {claimed})"
                ),
                false,
            )?;
            if let Some(proc_info) = builder.proc_info.as_mut() {
                proc_info.pid = peer_pid;
            }
        }
    }

    enrich_thread_name(&mut builder)?;

    #[cfg(all(target_os = "linux", feature = "otel-ctx"))]
    if let Some(ref mut contexts) = builder.otel_thread_contexts
        && let Some(proc_info) = builder.proc_info.as_ref()
    {
        let pid = proc_info.pid;
        for ctx in contexts.iter_mut() {
            ctx.thread_name = crate::otel_tls_reader::read_thread_name(pid, ctx.tid);
        }
    }

    builder.with_os_info_this_machine()?;

    // Without a config, we don't even know the endpoint to transmit to.  Not much to do to recover.
    let config = config.context("Missing crashtracker configuration")?;

    attach_additional_files(&mut builder, &config, access, &debug_logger)?;

    // Collect threads within the remaining timeout and keep any results gathered before it ends.
    // Skip this for restricted reports: libunwind opens mapped ELF/debug files without our path
    // checks, and a worker can replace those paths with aliases to host-held descriptors. The
    // crashing thread's stack supplied by the worker is retained.
    // Use this fallback only when the collector supplied no threads.
    #[cfg(target_os = "linux")]
    if config.collect_all_threads()
        && !access.is_restricted()
        && builder.error.threads.is_none()
        && let Some(proc_info) = builder.proc_info.as_ref()
    {
        let parent_pid = proc_info.pid;
        let crashing_tid = proc_info.tid;
        // Give thread collection its own fresh deadline based on the
        // crashtracker timeout rather than the remaining receiver I/O
        // deadline. The receiver's overall deadline may already be partly
        // consumed by stdin I/O and report parsing, leaving too little
        // time for ptrace-based unwinding of many threads.
        let threads_deadline = Instant::now() + config.timeout();
        if let Err(e) = collect_and_add_thread_contexts(
            &mut builder,
            &config,
            parent_pid,
            crashing_tid,
            threads_deadline,
        ) {
            let _ =
                builder.with_log_message(format!("Failed to collect thread contexts: {e}"), true);
        }
    }

    let crash_info = builder.build()?;

    if crash_info.incomplete {
        debug_logger.emit(
            ReceiverIssue::IncompleteStacktrace,
            &crash_info.uuid,
            "CrashInfo stacktrace incomplete".to_string(),
            LogLevel::Warn,
        );
    }

    Ok(Some((config, crash_info)))
}

/// Attach files using the report's access policy. Rejections must not reveal the target's contents
/// or resolved path; only trusted receivers also print them to stderr.
fn attach_additional_files(
    builder: &mut CrashInfoBuilder,
    config: &CrashtrackerConfiguration,
    access: ReceiverFileAccess,
    debug_logger: &DebugLogger,
) -> anyhow::Result<()> {
    use std::io::BufRead;
    let restricted = access.is_restricted();
    for filename in config.additional_files() {
        let opened: std::io::Result<std::fs::File> = if restricted {
            #[cfg(unix)]
            {
                libdd_process_utils::unix_utils::open_regular_for_read(std::path::Path::new(
                    filename,
                ))
                .map_err(std::io::Error::from)
            }
            #[cfg(not(unix))]
            {
                std::fs::File::open(filename)
            }
        } else {
            std::fs::File::open(filename)
        };
        let result = opened.and_then(|file| {
            std::io::BufReader::new(file)
                .lines()
                .collect::<std::io::Result<Vec<String>>>()
        });
        match result {
            Ok(lines) => builder.with_file_and_contents(filename.clone(), lines)?,
            Err(e) => {
                let message = format!("Unable to attach additional file {filename:?}: {e}");
                builder.with_log_message(message.clone(), !restricted)?;
                debug_logger.emit(
                    ReceiverIssue::AttachAdditionalFile,
                    &builder.uuid.to_string(),
                    message,
                    LogLevel::Warn,
                );
            }
        }
    }
    Ok(())
}

/// Try to read a single thread's OTel context using the saved thread pointer and
/// resolution data, via `/proc/<pid>/mem`. Returns `None` on any failure.
#[cfg(all(target_os = "linux", feature = "otel-ctx"))]
/// Read an OTel TLS record while the thread is ptrace-stopped.
/// Reads the thread pointer register directly (requires ptrace-stop).
fn try_read_otel_thread_context(
    tid: libc::pid_t,
    resolution: Option<&crate::otel_tls_reader::OtelTlsResolution>,
    mem: &mut Option<crate::otel_tls_reader::ProcMemReader>,
    pid: u32,
    record_buf: &mut [u8; 640],
) -> Option<crate::crash_info::OtelThreadContext> {
    let tp = crate::ptrace_collector::read_thread_pointer(tid).ok()?;
    let resolution = resolution?;
    let mem = match mem.as_mut() {
        Some(m) => m,
        None => mem.insert(crate::otel_tls_reader::ProcMemReader::open(pid).ok()?),
    };
    let slot_addr = if let Some(ref dtv) = resolution.dtv {
        mem.resolve_tls_addr(tp, dtv.dtv_offset, dtv.modid, dtv.offset)
            .ok()?
    } else {
        let off = resolution.tp_offset?;
        (tp as i64).wrapping_add(off) as u64
    };
    let record_ptr = mem.read_tls_slot(slot_addr).ok()?;
    if record_ptr == 0 {
        return None;
    }
    let len = mem.read_record(record_ptr, record_buf).ok()??;
    crate::otel_tls_reader::decode_record(tid, &record_buf[..len])
}

#[cfg(target_os = "linux")]
fn collect_and_add_thread_contexts(
    builder: &mut CrashInfoBuilder,
    config: &CrashtrackerConfiguration,
    parent_pid: u32,
    crashing_tid: Option<u32>,
    deadline: Instant,
) -> anyhow::Result<()> {
    use crate::ptrace_collector::{stream_thread_contexts, thread_data_from_capture};

    let parent_pid = parent_pid as i32;
    let crashing_tid = crashing_tid.unwrap_or(0) as i32;
    let crash_site = builder.ucontext.as_ref().and_then(crash_site_registers);
    let mut threads = Vec::new();
    let crashing_context = if config.unwind_from_ucontext() {
        builder.ucontext.clone()
    } else {
        None
    };
    let mut crashing_stack = None;
    let collector_stack = builder.error.stack.as_ref();

    // OTel TLS collection: read each thread's OTel record while it is ptrace-
    // stopped, via the `while_stopped` callback.  This guarantees the thread
    // can't update or free its record between reads.
    #[cfg(feature = "otel-ctx")]
    let otel_tls_resolution = builder.otel_tls_resolution.as_ref();
    #[cfg(feature = "otel-ctx")]
    let mut otel_thread_mem: Option<crate::otel_tls_reader::ProcMemReader> = None;
    #[cfg(feature = "otel-ctx")]
    let mut otel_thread_record_buf = [0u8; 640];
    #[cfg(feature = "otel-ctx")]
    let mut otel_thread_contexts: Vec<crate::crash_info::OtelThreadContext> = Vec::new();
    #[cfg(feature = "otel-ctx")]
    let collect_otel_thread_ctx =
        config.collect_otel_thread_contexts() && otel_tls_resolution.is_some();

    // Called while each thread is ptrace-stopped: read OTel TLS record.
    let mut while_stopped = |tid: libc::pid_t| {
        #[cfg(feature = "otel-ctx")]
        if collect_otel_thread_ctx && otel_thread_contexts.last().is_none_or(|ctx| ctx.tid != tid) {
            let ctx = try_read_otel_thread_context(
                tid,
                otel_tls_resolution,
                &mut otel_thread_mem,
                parent_pid as u32,
                &mut otel_thread_record_buf,
            );
            if let Some(mut ctx) = ctx {
                ctx.thread_name = crate::otel_tls_reader::read_thread_name(parent_pid as u32, tid);
                otel_thread_contexts.push(ctx);
            }
        }
        #[cfg(not(feature = "otel-ctx"))]
        let _ = tid;
    };

    // Run stream_thread_contexts in a scoped thread so that if a
    // PtraceError::Stop or PtraceError::Detach bubbles up, the thread exits
    // and the kernel releases the ptrace attachment.
    let outcome = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                stream_thread_contexts(
                    parent_pid,
                    crashing_tid,
                    config.max_threads(),
                    deadline,
                    crashing_context.as_ref(),
                    false, // skip_crashing_ptrace: receiver ptraces all threads including crashing
                    &mut while_stopped,
                    |tid, captured| {
                        let used_saved_context =
                            captured.as_ref().is_some_and(|ctx| ctx.used_saved_context);
                        let mut thread = thread_data_from_capture(
                            parent_pid,
                            crashing_tid,
                            crash_site,
                            tid,
                            captured,
                        );
                        if thread.crashed
                            && used_saved_context
                            && let Some(collector) = collector_stack
                        {
                            recover_collector_callers(&mut thread.stack, collector);
                        }
                        if thread.crashed
                            && should_promote_crashing_stack(config, used_saved_context)
                            && !thread.stack.frames.is_empty()
                        {
                            crashing_stack = Some(thread.stack.clone());
                        }
                        threads.push(thread);
                    },
                )
            })
            .join()
    });

    let collected_count = threads.len();
    let incomplete = match outcome {
        Ok(Ok(incomplete)) => incomplete,
        Ok(Err(ptrace_err)) => {
            // A PtraceError::Stop/Detach propagated; the scoped thread exited,
            // releasing kernel ptrace state. Treat as incomplete.
            let _ = builder.with_counter("threads_incomplete".to_string(), 1);
            let _ = builder.with_log_message(
                format!("ptrace error after collecting {collected_count} threads: {ptrace_err}"),
                true,
            );
            true
        }
        Err(_panic) => {
            // The scoped thread panicked. Treat as incomplete.
            let _ = builder.with_counter("threads_incomplete".to_string(), 1);
            let _ = builder.with_log_message(
                format!("thread collection panicked after collecting {collected_count} threads"),
                true,
            );
            true
        }
    };

    if incomplete {
        let _ = builder.with_counter("threads_incomplete".to_string(), 1);
    }
    if let Some(stack) = crashing_stack {
        builder.with_stack(stack)?;
    }
    let _ = builder.with_threads(threads);

    #[cfg(feature = "otel-ctx")]
    if !otel_thread_contexts.is_empty() {
        builder
            .otel_thread_contexts
            .get_or_insert_with(Vec::new)
            .extend(otel_thread_contexts);
    }

    // Read the process context using the ProcMemReader opened during thread
    // collection. If otel_thread_mem is None (no threads were ptrace'd or otel was
    // disabled), try opening it directly.
    #[cfg(feature = "otel-ctx")]
    if config.collect_otel_process_context() && builder.otel_process_context.is_none() {
        let mut mem_fallback = crate::otel_tls_reader::ProcMemReader::open(parent_pid as u32).ok();
        let mem = otel_thread_mem.as_mut().or(mem_fallback.as_mut());
        if let Some(mem) = mem
            && let Ok(mapping_addr) = crate::otel_process_ctx_reader::find_otel_mapping(parent_pid)
        {
            // The receiver is a separate process — allocation is fine here.
            let mut hex_buf = Vec::new();
            if crate::otel_process_ctx_reader::stream_process_context_hex(
                mem,
                mapping_addr,
                &mut hex_buf,
            )
            .is_ok()
            {
                let hex = String::from_utf8_lossy(&hex_buf);
                if let Some(ctx) = decode_hex_process_context(&hex) {
                    let _ = builder.with_otel_process_context(ctx);
                }
            }
        }
    }

    Ok(())
}

/// Decode a hex-encoded protobuf payload into an `OtelProcessContext`.
fn decode_hex_process_context(hex: &str) -> Option<crate::crash_info::OtelProcessContext> {
    use crate::crash_info::{OtelProcessAttribute, OtelProcessContext};
    use libdd_trace_protobuf::opentelemetry::proto::common::v1::ProcessContext;
    use prost::Message;

    let hex = hex.as_bytes();
    if hex.is_empty() || !hex.len().is_multiple_of(2) || !hex.is_ascii() {
        return None;
    }

    let byte_len = hex.len() / 2;
    let mut buf = vec![0u8; byte_len];
    for i in 0..byte_len {
        let hi = hex_digit(hex[i * 2])?;
        let lo = hex_digit(hex[i * 2 + 1])?;
        buf[i] = (hi << 4) | lo;
    }

    let ctx = ProcessContext::decode(buf.as_slice()).ok()?;

    let resource_attributes = ctx
        .resource
        .as_ref()
        .map(|r| {
            r.attributes
                .iter()
                .filter_map(|kv| {
                    Some(OtelProcessAttribute {
                        key: kv.key.clone(),
                        value: convert_any_value(kv.value.as_ref()?),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let extra_attributes = ctx
        .extra_attributes
        .iter()
        .filter_map(|kv| {
            Some(OtelProcessAttribute {
                key: kv.key.clone(),
                value: convert_any_value(kv.value.as_ref()?),
            })
        })
        .collect();

    Some(OtelProcessContext {
        resource_attributes,
        extra_attributes,
    })
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Convert a protobuf `AnyValue` to an `OtelProcessAttributeValue`.
fn convert_any_value(
    value: &libdd_trace_protobuf::opentelemetry::proto::common::v1::AnyValue,
) -> crate::crash_info::OtelProcessAttributeValue {
    use crate::crash_info::OtelProcessAttributeValue;
    use libdd_trace_protobuf::opentelemetry::proto::common::v1::any_value;

    match value.value.as_ref() {
        Some(any_value::Value::StringValue(s)) => OtelProcessAttributeValue::String(s.clone()),
        Some(any_value::Value::IntValue(i)) => OtelProcessAttributeValue::Int(*i),
        Some(any_value::Value::DoubleValue(d)) => OtelProcessAttributeValue::Double(*d),
        Some(any_value::Value::BoolValue(b)) => OtelProcessAttributeValue::Bool(*b),
        Some(any_value::Value::ArrayValue(arr)) => {
            let strings: Vec<String> = arr
                .values
                .iter()
                .filter_map(|v| match v.value.as_ref()? {
                    any_value::Value::StringValue(s) => Some(s.clone()),
                    _ => Some(format!("{v:?}")),
                })
                .collect();
            OtelProcessAttributeValue::StringArray(strings)
        }
        Some(any_value::Value::BytesValue(b)) => {
            let hex_str: String = b.iter().map(|byte| format!("{byte:02x}")).collect();
            OtelProcessAttributeValue::String(hex_str)
        }
        _ => OtelProcessAttributeValue::String(String::new()),
    }
}

/// Decode a hex-encoded 640-byte OTel record into an `OtelThreadContext`.
#[cfg(all(target_os = "linux", feature = "otel-ctx"))]
fn decode_hex_otel_thread_record(
    tid: i32,
    hex: &str,
) -> Option<crate::crash_info::OtelThreadContext> {
    use crate::otel_tls_reader::RECORD_HEADER_SIZE;

    let hex_len = hex.len();
    // At least the 28-byte header (56 hex chars), at most 640 bytes (1280 hex chars), even.
    if !(RECORD_HEADER_SIZE * 2..=1280).contains(&hex_len) || !hex_len.is_multiple_of(2) {
        return None;
    }

    let byte_len = hex_len / 2;
    let mut buf = [0u8; 640];
    for i in 0..byte_len {
        buf[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    crate::otel_tls_reader::decode_record(tid, &buf[..byte_len])
}

/// Recover callers before a collector-emitted stack replaces the one that has them.
#[cfg(target_os = "linux")]
fn recover_received_stack(
    builder: &CrashInfoBuilder,
    config: Option<&CrashtrackerConfiguration>,
    stack: &mut StackTrace,
) {
    let Some(collector) = builder.error.stack.as_ref() else {
        return;
    };
    // When the received thread stack is empty (e.g. the collector skipped
    // ptracing the crashing thread), use the collector's local backtrace
    // as a fallback regardless of unwind_from_ucontext.
    if stack.frames.is_empty() && !collector.frames.is_empty() {
        stack.clone_from(collector);
        stack.incomplete = true;
        return;
    }
    // When unwind_from_ucontext is on and the saved context is available,
    // append deeper caller frames from the collector's local unwind if the
    // remote unwind stopped short.
    let has_saved_context = config.is_some_and(CrashtrackerConfiguration::unwind_from_ucontext)
        && builder
            .ucontext
            .as_ref()
            .and_then(crash_site_registers)
            .is_some();
    if has_saved_context {
        recover_collector_callers(stack, collector);
    }
}

#[cfg(not(target_os = "linux"))]
fn recover_received_stack(
    _builder: &CrashInfoBuilder,
    _config: Option<&CrashtrackerConfiguration>,
    _stack: &mut StackTrace,
) {
}

/// Remote unwinding can stop in a libc function without CFI or proc info.
/// Preserve its recovered frames, then append the collector's longer caller
/// chain after the deepest shared frame. Match in order so recursion keeps its
/// callers, and compare stack pointers when both unwinders captured them.
#[cfg(target_os = "linux")]
fn recover_collector_callers(stack: &mut StackTrace, collector: &StackTrace) {
    if stack.frames.is_empty() || stack.frames.len() >= collector.frames.len() {
        return;
    }
    let parse = |value: &Option<String>| value.as_deref().and_then(parse_hex_address);
    let same_frame = |remote: &StackFrame, local: &StackFrame| {
        let ip = parse(&remote.ip);
        ip.is_some()
            && ip == parse(&local.ip)
            && parse(&remote.sp)
                .zip(parse(&local.sp))
                .is_none_or(|(remote_sp, local_sp)| remote_sp == local_sp)
    };
    if !same_frame(&stack.frames[0], &collector.frames[0]) {
        return;
    }
    let mut shared = 0;
    for remote in &stack.frames[1..] {
        if let Some(offset) = collector.frames[shared + 1..]
            .iter()
            .position(|local| same_frame(remote, local))
        {
            shared += offset + 1;
        }
    }
    let callers = &collector.frames[shared + 1..];
    if !callers.is_empty() {
        stack.frames.extend_from_slice(callers);
        stack.incomplete = true;
    }
}

#[cfg(target_os = "linux")]
fn should_promote_crashing_stack(
    config: &CrashtrackerConfiguration,
    used_saved_context: bool,
) -> bool {
    config.unwind_from_ucontext()
        && config.resolve_frames() == StacktraceCollection::EnabledWithSymbolsInReceiver
        && used_saved_context
}

#[cfg(target_os = "linux")]
fn enrich_thread_name(builder: &mut CrashInfoBuilder) -> anyhow::Result<()> {
    use std::{fs, path::PathBuf};

    if builder.error.thread_name.is_some() {
        return Ok(());
    }
    let Some(proc_info) = builder.proc_info.as_ref() else {
        return Ok(());
    };
    let Some(tid) = proc_info.tid else {
        return Ok(());
    };
    let pid = proc_info.pid;
    let path = PathBuf::from(format!("/proc/{pid}/task/{tid}/comm"));
    let Ok(comm) = fs::read_to_string(&path) else {
        return Ok(());
    };
    let thread_name = comm.trim_end_matches('\n');
    if thread_name.is_empty() {
        return Ok(());
    }
    builder.with_thread_name(thread_name.to_string())?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn enrich_thread_name(_builder: &mut CrashInfoBuilder) -> anyhow::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crash_info::ThreadData;

    #[cfg(target_os = "linux")]
    fn stack_from_addresses(addresses: &[&str], incomplete: bool) -> StackTrace {
        StackTrace::from_frames(
            addresses
                .iter()
                .map(|ip| StackFrame {
                    ip: Some(ip.to_string()),
                    ..StackFrame::new()
                })
                .collect(),
            incomplete,
        )
    }

    #[cfg_attr(miri, ignore = "safe in-memory frame merging; no unsafe in path")]
    #[test]
    #[cfg(target_os = "linux")]
    fn truncated_remote_unwind_retains_collector_callers() {
        let fallback = stack_from_addresses(
            &["0x0000000000051ba8", "0x10010", "0x10020", "0x10030"],
            true,
        );
        let mut remote = stack_from_addresses(&["0x51ba8", "0x51d3c"], false);
        recover_collector_callers(&mut remote, &fallback);
        assert_eq!(
            remote
                .frames
                .iter()
                .filter_map(|frame| frame.ip.as_deref())
                .collect::<Vec<_>>(),
            ["0x51ba8", "0x51d3c", "0x10010", "0x10020", "0x10030"]
        );
        assert!(remote.incomplete);

        let mut complete = stack_from_addresses(
            &["0x51ba8", "0x10010", "0x10020", "0x10030", "0x10040"],
            false,
        );
        let expected = complete.clone();
        recover_collector_callers(&mut complete, &fallback);
        assert_eq!(complete, expected);

        let mut unrelated = stack_from_addresses(&["0x90000"], false);
        let expected = unrelated.clone();
        recover_collector_callers(&mut unrelated, &fallback);
        assert_eq!(unrelated, expected);
    }

    #[cfg_attr(miri, ignore = "safe in-memory frame merging; no unsafe in path")]
    #[test]
    #[cfg(target_os = "linux")]
    fn repeated_instruction_addresses_are_matched_in_order() {
        let fallback =
            stack_from_addresses(&["0x1000", "0x2000", "0x2000", "0x2000", "0x3000"], true);
        for length in [2, 3] {
            let mut remote = StackTrace::from_frames(fallback.frames[..length].to_vec(), false);
            remote.frames[1].function = Some("remote recursive frame".to_string());
            let prefix = remote.frames.clone();

            recover_collector_callers(&mut remote, &fallback);

            assert_eq!(remote.frames.len(), fallback.frames.len());
            assert_eq!(remote.frames[..length], prefix);
            assert_eq!(remote.frames[length..], fallback.frames[length..]);
            assert!(remote.incomplete);
        }
    }

    #[cfg_attr(miri, ignore = "safe in-memory frame merging; no unsafe in path")]
    #[test]
    #[cfg(target_os = "linux")]
    fn repeated_instruction_addresses_use_stack_pointers_when_available() {
        let mut fallback =
            stack_from_addresses(&["0x1000", "0x2000", "0x2000", "0x2000", "0x3000"], true);
        for (frame, sp) in fallback
            .frames
            .iter_mut()
            .zip(["0x100", "0x200", "0x300", "0x400", "0x500"])
        {
            frame.sp = Some(sp.to_string());
        }
        let mut remote = StackTrace::from_frames(
            vec![fallback.frames[0].clone(), fallback.frames[2].clone()],
            false,
        );
        remote.frames[1].sp = Some("0x00000300".to_string());
        let prefix = remote.frames.clone();

        recover_collector_callers(&mut remote, &fallback);

        assert_eq!(remote.frames[..2], prefix);
        assert_eq!(remote.frames[2..], fallback.frames[3..]);
        assert!(remote.incomplete);

        let mut unrelated = StackTrace::from_frames(vec![fallback.frames[0].clone()], false);
        unrelated.frames[0].sp = Some("0x900".to_string());
        let expected = unrelated.clone();
        recover_collector_callers(&mut unrelated, &fallback);
        assert_eq!(unrelated, expected);
    }

    #[cfg_attr(miri, ignore = "safe stdin-line/json state machine; no unsafe in path")]
    #[test]
    #[cfg(target_os = "linux")]
    fn collector_emitted_stacks_recover_callers_before_promotion() {
        let config = CrashtrackerConfiguration::builder()
            .collect_all_threads(true)
            .resolve_frames(StacktraceCollection::EnabledWithSymbolsInReceiver)
            .unwind_from_ucontext(true)
            .build()
            .unwrap();
        let collector = stack_from_addresses(&["0x51ba8", "0x10010", "0x10020", "0x10030"], false);
        let remote = stack_from_addresses(&["0x51ba8", "0x51d3c"], false);
        let mut expected = remote.clone();
        expected.frames.extend_from_slice(&collector.frames[1..]);
        expected.incomplete = true;
        let crashed = ThreadData {
            crashed: true,
            name: "main".to_string(),
            stack: remote.clone(),
            state: Some("R".to_string()),
        };
        let sleeper = ThreadData {
            crashed: false,
            name: "sleeper".to_string(),
            stack: stack_from_addresses(&["0x51ba8"], false),
            state: None,
        };
        let ucontext = Ucontext::test_instance(0);
        // The collector promotes a symbolized main stack before emitting its thread.
        let (builder, _) = parse_test_lines(&[
            DD_CRASHTRACK_BEGIN_CONFIG,
            &serde_json::to_string(&config).unwrap(),
            DD_CRASHTRACK_END_CONFIG,
            DD_CRASHTRACK_BEGIN_UCONTEXT,
            &serde_json::to_string(&ucontext).unwrap(),
            DD_CRASHTRACK_END_UCONTEXT,
            DD_CRASHTRACK_BEGIN_WHOLE_STACKTRACE,
            &serde_json::to_string(&collector).unwrap(),
            DD_CRASHTRACK_END_WHOLE_STACKTRACE,
            DD_CRASHTRACK_BEGIN_WHOLE_STACKTRACE,
            &serde_json::to_string(&remote).unwrap(),
            DD_CRASHTRACK_END_WHOLE_STACKTRACE,
            DD_CRASHTRACK_BEGIN_THREADS,
            &serde_json::to_string(&crashed).unwrap(),
            &serde_json::to_string(&sleeper).unwrap(),
            DD_CRASHTRACK_END_THREADS,
        ])
        .unwrap();

        assert_eq!(builder.error.stack.as_ref(), Some(&expected));
        let threads = builder.error.threads.unwrap();
        assert_eq!(threads[0].stack, expected);
        assert_eq!(threads[0].name, crashed.name);
        assert_eq!(threads[0].state, crashed.state);
        assert_eq!(threads[1], sleeper);
    }

    #[cfg_attr(miri, ignore = "safe stdin-line/json state machine; no unsafe in path")]
    #[test]
    #[cfg(target_os = "linux")]
    fn empty_collector_emitted_crashing_stack_retains_collector_callers() {
        let config = CrashtrackerConfiguration::builder()
            .collect_all_threads(true)
            .resolve_frames(StacktraceCollection::EnabledWithSymbolsInReceiver)
            .unwind_from_ucontext(true)
            .build()
            .unwrap();
        let collector = stack_from_addresses(&["0x1000", "0x2000"], false);
        let crashed = ThreadData {
            crashed: true,
            name: "main".to_string(),
            stack: StackTrace::new_incomplete(),
            state: None,
        };
        let (builder, _) = parse_test_lines(&[
            DD_CRASHTRACK_BEGIN_CONFIG,
            &serde_json::to_string(&config).unwrap(),
            DD_CRASHTRACK_END_CONFIG,
            DD_CRASHTRACK_BEGIN_UCONTEXT,
            &serde_json::to_string(&Ucontext::test_instance(0)).unwrap(),
            DD_CRASHTRACK_END_UCONTEXT,
            DD_CRASHTRACK_BEGIN_WHOLE_STACKTRACE,
            &serde_json::to_string(&collector).unwrap(),
            DD_CRASHTRACK_END_WHOLE_STACKTRACE,
            DD_CRASHTRACK_BEGIN_THREADS,
            &serde_json::to_string(&crashed).unwrap(),
            DD_CRASHTRACK_END_THREADS,
        ])
        .unwrap();

        assert_eq!(builder.error.stack, Some(collector.clone()));
        let mut expected = collector;
        expected.incomplete = true;
        assert_eq!(builder.error.threads.unwrap()[0].stack, expected);
    }

    fn stack_with_frames(ip: &str, function: Option<&str>) -> StackTrace {
        let mut stack = StackTrace::new_incomplete();
        stack.frames.push(StackFrame {
            ip: Some(ip.to_string()),
            sp: Some("0x7ffd0000".to_string()),
            function: function.map(|f| f.to_string()),
            ..Default::default()
        });
        stack
    }

    const SPANS_BLOCK: &str = r#"{"version":1,"agent_url":"http://agent:8126","traces":[{"trace_id":"00000000000000000000000000000003","spans":[{"span_id":"0000000000000007","service":"s","name":"n","start_unix_ns":5}]}]}"#;

    #[cfg_attr(miri, ignore = "safe stdin-line/json state machine; no unsafe in path")]
    #[test]
    fn spans_to_close_are_kept_per_block() {
        let (builder, state) = parse_test_lines(&[
            DD_CRASHTRACK_BEGIN_SPANS_TO_CLOSE,
            SPANS_BLOCK,
            DD_CRASHTRACK_END_SPANS_TO_CLOSE,
            // Blocks the receiver cannot read are noted and skipped.
            DD_CRASHTRACK_BEGIN_SPANS_TO_CLOSE,
            r#"{"version":9,"agent_url":"http://agent:8126","traces":[]}"#,
            DD_CRASHTRACK_END_SPANS_TO_CLOSE,
            DD_CRASHTRACK_BEGIN_SPANS_TO_CLOSE,
            SPANS_BLOCK,
            SPANS_BLOCK,
            SPANS_BLOCK,
            DD_CRASHTRACK_END_SPANS_TO_CLOSE,
            DD_CRASHTRACK_BEGIN_SPANS_TO_CLOSE,
            DD_CRASHTRACK_END_SPANS_TO_CLOSE,
            DD_CRASHTRACK_BEGIN_SPANS_TO_CLOSE,
            SPANS_BLOCK,
            DD_CRASHTRACK_END_SPANS_TO_CLOSE,
        ])
        .unwrap();
        assert!(matches!(state, StdinState::Waiting));
        assert_eq!(builder.spans_to_close.len(), 2);
        assert_eq!(builder.spans_to_close[0].traces[0].spans[0].span_id, 7);
        let logs = builder.log_messages.unwrap_or_default();
        assert_eq!(logs.len(), 3, "{logs:?}");
        assert!(logs[0].contains("version 9"), "{logs:?}");
        assert!(logs[1].contains("more than one line"), "{logs:?}");
        assert!(logs[2].contains("empty block"), "{logs:?}");
    }

    fn parse_test_lines(lines: &[&str]) -> anyhow::Result<(CrashInfoBuilder, StdinState)> {
        let mut builder = CrashInfoBuilder::default();
        let mut config = None;
        let logger = DebugLogger::disabled();
        let mut state = StdinState::Waiting;
        for line in lines {
            state = process_line(&mut builder, &mut config, line, state, &logger)?;
        }
        Ok((builder, state))
    }

    #[test]
    fn formal_counterexample_runtime_stack_string_preserves_marker_prefix() {
        let stack_line = format!("{DD_CRASHTRACK_END_RUNTIME_STACK_STRING} is user data");
        let (builder, _) = parse_test_lines(&[
            DD_CRASHTRACK_BEGIN_RUNTIME_STACK_STRING,
            &stack_line,
            DD_CRASHTRACK_END_RUNTIME_STACK_STRING,
        ])
        .unwrap();

        let runtime_stack = builder
            .experimental
            .and_then(|experimental| experimental.runtime_stack)
            .unwrap();
        assert_eq!(
            runtime_stack.stacktrace_string.as_deref(),
            Some(&*stack_line)
        );
    }

    /// Keep the primary stack and completed threads when the stream stops inside a section.
    #[cfg_attr(miri, ignore = "safe stdin-line/json state machine; no unsafe in path")]
    #[test]
    fn threads_delivered_before_a_truncated_stream_are_kept() {
        let primary = stack_with_frames("0x1000", Some("main"));
        let delivered = ThreadData {
            crashed: false,
            name: "sleeper".to_string(),
            stack: stack_with_frames("0x3000", Some("sleep")),
            state: None,
        };
        let (builder, state) = parse_test_lines(&[
            DD_CRASHTRACK_BEGIN_WHOLE_STACKTRACE,
            &serde_json::to_string(&primary).unwrap(),
            DD_CRASHTRACK_END_WHOLE_STACKTRACE,
            DD_CRASHTRACK_BEGIN_THREADS,
            &serde_json::to_string(&delivered).unwrap(),
        ])
        .unwrap();
        assert!(matches!(state, StdinState::Threads));
        assert_eq!(builder.error.stack, Some(primary));
        assert_eq!(
            builder.error.threads.as_deref(),
            Some([delivered].as_slice())
        );
    }

    /// Thread sections must append, preserving all frame details.
    #[cfg_attr(miri, ignore = "safe stdin-line/json state machine; no unsafe in path")]
    #[test]
    fn threads_block_round_trips() {
        let threads = vec![
            ThreadData {
                crashed: true,
                name: "main".to_string(),
                stack: stack_with_frames("0x1000", Some("main")),
                state: Some("R".to_string()),
            },
            ThreadData {
                crashed: false,
                name: "sleeper".to_string(),
                stack: stack_with_frames("0x2000", None),
                state: None,
            },
        ];

        let first = serde_json::to_string(&threads[0]).unwrap();
        let second = serde_json::to_string(&threads[1]).unwrap();
        for separate_sections in [false, true] {
            let mut lines = vec![DD_CRASHTRACK_BEGIN_THREADS, &first];
            if separate_sections {
                lines.extend([DD_CRASHTRACK_END_THREADS, DD_CRASHTRACK_BEGIN_THREADS]);
            }
            lines.extend([&second, DD_CRASHTRACK_END_THREADS]);
            let (builder, state) = parse_test_lines(&lines).unwrap();
            assert!(matches!(state, StdinState::Waiting));
            assert_eq!(builder.error.threads.as_deref(), Some(threads.as_slice()));
        }
    }

    #[cfg_attr(miri, ignore = "safe stdin-line/json state machine; no unsafe in path")]
    #[test]
    fn a_malformed_threads_entry_is_refused() {
        assert!(parse_test_lines(&[DD_CRASHTRACK_BEGIN_THREADS, "{not json"]).is_err());
    }

    /// Reads from `socket` until `marker` shows up, then answers 200 so the
    /// uploader's request completes instead of waiting out its timeout.
    async fn serve_one_request(listener: tokio::net::TcpListener, marker: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut request = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = socket.read(&mut chunk).await.expect("read");
            if n == 0 {
                break;
            }
            request.extend_from_slice(&chunk[..n]);
            if String::from_utf8_lossy(&request).contains(marker) {
                break;
            }
        }
        let _ = socket
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
            .await;
        let _ = socket.flush().await;
        String::from_utf8_lossy(&request).to_string()
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn test_receive_report_no_data_sends_debug_log() {
        // Stand in for the agent, so the debug log has somewhere to land.
        // Telemetry does not read the environment, so the endpoint travels in
        // the config block.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = CrashtrackerConfiguration::builder()
            .endpoint_url(&format!("http://{}", listener.local_addr().unwrap()))
            .build()
            .unwrap();
        let server = tokio::spawn(async move {
            tokio::time::timeout(
                Duration::from_secs(5),
                serve_one_request(listener, "no_data"),
            )
            .await
            .expect("no telemetry request received")
        });

        // The config block is not crash data, so the report is still empty.
        let input = format!(
            "{DD_CRASHTRACK_BEGIN_CONFIG}\n{}\n{DD_CRASHTRACK_END_CONFIG}\n",
            serde_json::to_string(&config).unwrap()
        );
        let mut stream = tokio::io::BufReader::new(input.as_bytes());
        let report = receive_report_from_stream(
            Duration::from_secs(1),
            &mut stream,
            ReceiverFileAccess::Trusted,
        )
        .await
        .unwrap();
        assert!(report.is_none());

        let request = server.await.unwrap();
        assert!(
            request.contains("receiver_issue:no_data"),
            "no_data tag missing from telemetry request: {request}"
        );
        assert!(
            request.contains("Receiver received no data"),
            "no_data message missing from telemetry request: {request}"
        );
    }

    #[cfg_attr(miri, ignore = "safe stdin-line/json state machine; no unsafe in path")]
    #[test]
    fn test_stdin_state_waiting_to_message() {
        let mut builder = CrashInfoBuilder::new();
        let mut config = None;

        let state = StdinState::Waiting;
        let line = DD_CRASHTRACK_BEGIN_MESSAGE;

        let next_state = process_line(
            &mut builder,
            &mut config,
            line,
            state,
            &DebugLogger::disabled(),
        )
        .unwrap();

        assert!(matches!(next_state, StdinState::Message));
    }

    #[cfg_attr(miri, ignore = "safe stdin-line/json state machine; no unsafe in path")]
    #[test]
    fn test_stdin_state_message_content() {
        let mut builder = CrashInfoBuilder::new();
        let mut config = None;

        // Enter message state
        let state = StdinState::Message;
        let message_line = "program panicked";

        let next_state = process_line(
            &mut builder,
            &mut config,
            message_line,
            state,
            &DebugLogger::disabled(),
        )
        .unwrap();

        // Should stay in message state
        assert!(matches!(next_state, StdinState::Message));

        // Verify message was stored
        assert!(builder.has_message());
    }

    #[cfg_attr(miri, ignore = "safe stdin-line/json state machine; no unsafe in path")]
    #[test]
    fn test_stdin_state_message_to_waiting() {
        let mut builder = CrashInfoBuilder::new();
        let mut config = None;

        let state = StdinState::Message;
        let line = DD_CRASHTRACK_END_MESSAGE;

        let next_state = process_line(
            &mut builder,
            &mut config,
            line,
            state,
            &DebugLogger::disabled(),
        )
        .unwrap();

        assert!(matches!(next_state, StdinState::Waiting));
    }

    #[cfg_attr(miri, ignore = "safe stdin-line/json state machine; no unsafe in path")]
    #[test]
    fn test_message_state_with_empty_line() {
        let mut builder = CrashInfoBuilder::new();
        let mut config = None;

        let state = StdinState::Message;
        let empty_line = "";

        let result = process_line(
            &mut builder,
            &mut config,
            empty_line,
            state,
            &DebugLogger::disabled(),
        );

        // Should handle empty line without error
        assert!(result.is_ok());
    }

    #[cfg_attr(miri, ignore = "safe stdin-line/json state machine; no unsafe in path")]
    #[test]
    fn test_message_state_with_multiline_content() {
        let mut builder = CrashInfoBuilder::new();
        let mut config = None;

        // First line of message
        let state = process_line(
            &mut builder,
            &mut config,
            "Line 1 of panic",
            StdinState::Message,
            &DebugLogger::disabled(),
        )
        .unwrap();

        // Should still be in message state
        assert!(matches!(state, StdinState::Message));

        // Note: Current implementation may only store last message
        // This test documents current behavior
    }

    #[cfg_attr(miri, ignore = "safe stdin-line/json state machine; no unsafe in path")]
    #[test]
    fn test_message_state_full_workflow() {
        let mut builder = CrashInfoBuilder::new();
        let mut config = None;

        // Start in waiting state
        let mut state = StdinState::Waiting;

        // Transition to message
        state = process_line(
            &mut builder,
            &mut config,
            DD_CRASHTRACK_BEGIN_MESSAGE,
            state,
            &DebugLogger::disabled(),
        )
        .unwrap();
        assert!(matches!(state, StdinState::Message));

        // Add message content
        state = process_line(
            &mut builder,
            &mut config,
            "test panic message",
            state,
            &DebugLogger::disabled(),
        )
        .unwrap();
        assert!(matches!(state, StdinState::Message));
        assert!(builder.has_message());

        // End message
        state = process_line(
            &mut builder,
            &mut config,
            DD_CRASHTRACK_END_MESSAGE,
            state,
            &DebugLogger::disabled(),
        )
        .unwrap();
        assert!(matches!(state, StdinState::Waiting));
    }

    #[cfg_attr(miri, ignore = "safe stdin-line/json state machine; no unsafe in path")]
    #[test]
    fn test_stacktrace_empty_workflow() {
        // Test that receiving BEGIN_STACKTRACE followed by END_STACKTRACE
        // (with no frames) creates an empty but complete stack
        let mut builder = CrashInfoBuilder::new();
        let mut config = None;

        let mut state = StdinState::Waiting;

        state = process_line(
            &mut builder,
            &mut config,
            DD_CRASHTRACK_BEGIN_STACKTRACE,
            state,
            &DebugLogger::disabled(),
        )
        .unwrap();
        assert!(matches!(state, StdinState::StackTrace));

        // End stacktrace immediately (no frames)
        state = process_line(
            &mut builder,
            &mut config,
            DD_CRASHTRACK_END_STACKTRACE,
            state,
            &DebugLogger::disabled(),
        )
        .unwrap();
        assert!(matches!(state, StdinState::Waiting));

        // Verify we have an empty but incomplete stack (no frames captured = stack unwinding
        // failed)
        let stack = builder.error.stack.as_ref().expect("Stack should exist");
        assert!(stack.frames.is_empty());
        assert!(
            stack.incomplete,
            "Stack should be marked incomplete when no frames were captured"
        );

        // Verify a log message was recorded about no frames
        assert!(
            builder
                .log_messages
                .as_ref()
                .map(|msgs| msgs
                    .iter()
                    .any(|msg| msg.contains("No native stack frames received")))
                .unwrap_or(false)
        );
    }

    #[cfg_attr(miri, ignore = "safe stdin-line/json state machine; no unsafe in path")]
    #[test]
    fn test_stacktrace_with_frames_workflow() {
        let mut builder = CrashInfoBuilder::new();
        let mut config = None;

        let mut state = StdinState::Waiting;

        // Begin stacktrace
        state = process_line(
            &mut builder,
            &mut config,
            DD_CRASHTRACK_BEGIN_STACKTRACE,
            state,
            &DebugLogger::disabled(),
        )
        .unwrap();
        assert!(matches!(state, StdinState::StackTrace));

        // Add a frame
        let frame_json = r#"{"ip":"0x1234"}"#;
        state = process_line(
            &mut builder,
            &mut config,
            frame_json,
            state,
            &DebugLogger::disabled(),
        )
        .unwrap();
        assert!(matches!(state, StdinState::StackTrace));

        // End stacktrace
        state = process_line(
            &mut builder,
            &mut config,
            DD_CRASHTRACK_END_STACKTRACE,
            state,
            &DebugLogger::disabled(),
        )
        .unwrap();
        assert!(matches!(state, StdinState::Waiting));

        // Verify we have a stack with one frame, marked complete
        let stack = builder.error.stack.as_ref().expect("Stack should exist");
        assert_eq!(stack.frames.len(), 1);
        assert!(!stack.incomplete, "Stack should be marked complete");
        assert_eq!(stack.frames[0].ip, Some("0x1234".to_string()));
    }

    #[cfg_attr(miri, ignore = "safe stdin-line/json state machine; no unsafe in path")]
    #[test]
    fn test_message_with_escaped_sentinel_does_not_inject() {
        // Simulates what emit_message produces after sanitize_message_for_wire:
        // the sentinel strings are on a single escaped line, not separate lines.
        let mut builder = CrashInfoBuilder::new();
        let mut config = None;
        let mut state = StdinState::Waiting;

        // Enter message state
        state = process_line(
            &mut builder,
            &mut config,
            DD_CRASHTRACK_BEGIN_MESSAGE,
            state,
            &DebugLogger::disabled(),
        )
        .unwrap();
        assert!(matches!(state, StdinState::Message));

        // Feed the sanitized content (newlines escaped, so it's one line)
        let sanitized_line = format!(
            "Exception 'Evil'\\n{}\\n{}\\n{{}}\\n{}",
            DD_CRASHTRACK_END_MESSAGE, DD_CRASHTRACK_BEGIN_CONFIG, DD_CRASHTRACK_END_CONFIG,
        );
        state = process_line(
            &mut builder,
            &mut config,
            &sanitized_line,
            state,
            &DebugLogger::disabled(),
        )
        .unwrap();
        // Must still be in Message state. the escaped sentinels are just text
        assert!(
            matches!(state, StdinState::Message),
            "escaped sentinels must not trigger state transitions"
        );

        // Now the real end sentinel
        state = process_line(
            &mut builder,
            &mut config,
            DD_CRASHTRACK_END_MESSAGE,
            state,
            &DebugLogger::disabled(),
        )
        .unwrap();
        assert!(matches!(state, StdinState::Waiting));

        // No config should have been injected
        assert!(
            config.is_none(),
            "no config section should have been parsed"
        );
        assert!(builder.has_message());
    }
}

#[cfg(all(test, target_os = "linux"))]
mod crashing_thread_tests {
    use super::*;
    use crate::ptrace_collector::drop_frames_above_crash_site;
    use std::collections::HashMap;

    fn frame(ip: &str, sp: &str) -> StackFrame {
        StackFrame {
            ip: Some(ip.to_string()),
            sp: Some(sp.to_string()),
            ..StackFrame::new()
        }
    }

    fn ucontext(arch: &str, registers: &[(&str, &str)]) -> Ucontext {
        Ucontext {
            arch: arch.to_string(),
            registers: registers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<HashMap<_, _>>(),
            raw: None,
        }
    }

    /// The prefix mirrors a real report: the thread is parked in `poll` inside the
    /// signal handler, and the frames beneath the trampoline are the actual crash.
    fn parked_in_handler() -> StackTrace {
        StackTrace::from_frames(
            vec![
                frame("0x7ddee3ca126f", "0x7ddee2f7cbe0"), // __libc_poll
                frame("0x7ddee2b4f356", "0x7ddee2f7cc10"), // ProcessHandle::finish
                frame("0x7ddee2b527db", "0x7ddee2f7cc80"), // handle_posix_sigaction
                frame("0x7ddee3be1050", "0x7ddee2f7d4c0"), // __restore_rt
                frame("0x7ddee3c2feec", "0x7ddee2f7da80"), // crash site
                frame("0x7ddee3be1050", "0x7ddee2f7dac0"),
                frame("0x7ddee2e9ccc0", "0x7ffe06975aa0"),
            ],
            false,
        )
    }

    #[cfg_attr(miri, ignore = "safe frame trimming; no unsafe in path")]
    #[test]
    fn crash_site_frame_becomes_the_first_frame() {
        let mut stack = parked_in_handler();
        drop_frames_above_crash_site(&mut stack, 0x7ddee3c2feec, 0x7ddee2f7da80);

        assert_eq!(stack.frames.len(), 3);
        assert_eq!(stack.frames[0].ip.as_deref(), Some("0x7ddee3c2feec"));
        assert_eq!(stack.frames[0].sp.as_deref(), Some("0x7ddee2f7da80"));
    }

    /// The handler runs on an alternate signal stack, so its frames can sit at
    /// addresses either side of the thread's own stack. Only the exact crash-site
    /// frame may end the prefix.
    #[cfg_attr(miri, ignore = "safe frame trimming; no unsafe in path")]
    #[test]
    fn alternate_signal_stack_above_thread_stack_is_still_trimmed() {
        let mut stack = StackTrace::from_frames(
            vec![
                frame("0x1000", "0xffff0000"), // handler, on a higher-addressed alt stack
                frame("0x1010", "0xffff0040"),
                frame("0x2000", "0x7ffe0000"), // crash site, on the thread stack
                frame("0x2010", "0x7ffe0040"),
            ],
            false,
        );
        drop_frames_above_crash_site(&mut stack, 0x2000, 0x7ffe0000);

        assert_eq!(stack.frames.len(), 2);
        assert_eq!(stack.frames[0].ip.as_deref(), Some("0x2000"));
    }

    /// The ucontext block zero-pads its registers while unwound frames don't, so the
    /// two must be compared as numbers rather than as strings.
    #[cfg_attr(miri, ignore = "safe frame trimming; no unsafe in path")]
    #[test]
    fn zero_padded_registers_match_unpadded_frames() {
        let registers = crash_site_registers(&ucontext(
            "x86_64",
            &[("rip", "0x00007ddee3c2feec"), ("rsp", "0x00007ddee2f7da80")],
        ))
        .expect("x86_64 registers should parse");

        let mut stack = parked_in_handler();
        drop_frames_above_crash_site(&mut stack, registers.0, registers.1);

        assert_eq!(stack.frames.len(), 3);
    }

    #[cfg_attr(miri, ignore = "safe frame trimming; no unsafe in path")]
    #[test]
    fn stack_is_untouched_when_no_frame_matches() {
        let mut stack = parked_in_handler();
        let before = stack.frames.clone();
        drop_frames_above_crash_site(&mut stack, 0xdead, 0xbeef);

        assert_eq!(stack.frames, before);
    }

    #[cfg_attr(miri, ignore = "safe frame trimming; no unsafe in path")]
    #[test]
    fn stack_is_untouched_when_it_already_starts_at_the_crash_site() {
        let mut stack = StackTrace::from_frames(
            vec![frame("0x2000", "0x7ffe0000"), frame("0x2010", "0x7ffe0040")],
            false,
        );
        let before = stack.frames.clone();
        drop_frames_above_crash_site(&mut stack, 0x2000, 0x7ffe0000);

        assert_eq!(stack.frames, before);
    }

    /// A frame sharing only the instruction pointer is a different activation of the
    /// same function, not the crash site.
    #[cfg_attr(miri, ignore = "safe frame trimming; no unsafe in path")]
    #[test]
    fn matching_ip_alone_does_not_end_the_prefix() {
        let mut stack = StackTrace::from_frames(
            vec![
                frame("0x2000", "0x7ffe0000"), // recursive call, same ip
                frame("0x2000", "0x7ffe0040"), // crash site
            ],
            false,
        );
        drop_frames_above_crash_site(&mut stack, 0x2000, 0x7ffe0040);

        assert_eq!(stack.frames.len(), 1);
        assert_eq!(stack.frames[0].sp.as_deref(), Some("0x7ffe0040"));
    }

    #[cfg_attr(miri, ignore = "safe hex register parsing; no unsafe in path")]
    #[test]
    fn registers_are_read_per_architecture() {
        assert_eq!(
            crash_site_registers(&ucontext("x86_64", &[("rip", "0x10"), ("rsp", "0x20")])),
            Some((0x10, 0x20))
        );
        assert_eq!(
            crash_site_registers(&ucontext("aarch64", &[("pc", "0x10"), ("sp", "0x20")])),
            Some((0x10, 0x20))
        );
        assert_eq!(
            crash_site_registers(&ucontext("riscv64", &[("pc", "0x10"), ("sp", "0x20")])),
            None
        );
        assert_eq!(
            crash_site_registers(&ucontext("x86_64", &[("rip", "0x10")])),
            None,
            "a ucontext missing the stack pointer yields no crash site"
        );
    }

    #[cfg_attr(miri, ignore = "safe config boolean logic; no unsafe in path")]
    #[test]
    fn promotes_only_symbolizable_stacks_from_saved_crash_registers() -> anyhow::Result<()> {
        let receiver_symbols = CrashtrackerConfiguration::builder()
            .unwind_from_ucontext(true)
            .resolve_frames(StacktraceCollection::EnabledWithSymbolsInReceiver)
            .build()?;
        assert!(should_promote_crashing_stack(&receiver_symbols, true));
        assert!(!should_promote_crashing_stack(&receiver_symbols, false));

        let inprocess_symbols = CrashtrackerConfiguration::builder()
            .unwind_from_ucontext(true)
            .resolve_frames(StacktraceCollection::EnabledWithInprocessSymbols)
            .build()?;
        assert!(!should_promote_crashing_stack(&inprocess_symbols, true));
        assert!(!should_promote_crashing_stack(
            &CrashtrackerConfiguration::builder().build()?,
            true
        ));
        Ok(())
    }
}
