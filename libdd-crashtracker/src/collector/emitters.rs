// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::collector::additional_tags::consume_and_emit_additional_tags;
use crate::collector::counters::emit_counters;
use crate::collector::spans::{emit_spans, emit_traces};
#[cfg(target_os = "linux")]
use crate::crash_info::{StackFrame, ThreadData};
use crate::runtime_callback::{
    CallbackData, get_registered_callback, invoke_runtime_callback_with_writer,
    is_runtime_callback_registered,
};
use crate::shared::constants::*;
#[cfg(target_os = "linux")]
use crate::shared::{CRASHING_THREAD_STACK_SUFFIX, CrashingThreadStackUpdate};
use crate::{
    CrashtrackerConfiguration, ErrorKind, SignalNames, StackTrace, StacktraceCollection,
    translate_si_code,
};
use libc::{siginfo_t, ucontext_t};
use std::{
    fs::File,
    io::{Read, Write},
    time::Instant,
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum EmitterError {
    #[error("Failed to write to output: {0}")]
    WriteError(#[from] std::io::Error),
    #[error("Failed to open file: {0}")]
    FileOpenError(std::io::Error),
    #[error("Null pointer provided for ucontext")]
    NullUcontext,
    #[error("Null pointer provided for siginfo")]
    NullSiginfo,
    #[error("Counter error: {0}")]
    CounterError(#[from] crate::collector::counters::CounterError),
    #[error("Atomic set error: {0}")]
    AtomicSetError(#[from] crate::collector::atomic_set::AtomicSetError),
    #[error("Serialization error: {0}")]
    SerializationError(#[from] serde_json::Error),
    #[cfg(all(target_os = "linux", feature = "otel-thread-ctx"))]
    #[error(transparent)]
    Ptrace(#[from] crate::ptrace_collector::PtraceError),
}

/// Crash-kind-specific data passed to `emit_crashreport`.
///
/// Each variant carries exactly the fields that are meaningful for that crash
/// origin. the shared fields (config, metadata, procinfo, …) remain as plain
/// function parameters
pub(crate) enum CrashKindData {
    UnixSignal {
        sig_info: *const siginfo_t,
        ucontext: *const ucontext_t,
    },
    UnhandledException {
        stacktrace: StackTrace,
    },
}

impl CrashKindData {
    fn error_kind(&self) -> ErrorKind {
        match self {
            CrashKindData::UnixSignal { .. } => ErrorKind::UnixSignal,
            CrashKindData::UnhandledException { .. } => ErrorKind::UnhandledException,
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_crashreport(
    pipe: &mut (impl Write + Send),
    config: &CrashtrackerConfiguration,
    config_str: &str,
    metadata_string: &str,
    message: Option<&str>,
    crash: CrashKindData,
    ppid: i32,
    crashing_tid: libc::pid_t,
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] threads_deadline: Instant,
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] collector_threads: bool,
) -> Result<(), EmitterError> {
    let resolve_frames = config.resolve_frames();
    // Crash-ping
    // The receiver dispatches the crash ping as soon as it sees the metadata
    // section, so try to emit message, siginfo, and kind before it to make sure
    // we have an enhanced crash ping message
    emit_config(pipe, config_str)?;
    emit_message(pipe, message)?;

    match &crash {
        CrashKindData::UnixSignal { sig_info, .. } => {
            emit_siginfo(pipe, *sig_info)?;
        }
        CrashKindData::UnhandledException { .. } => {
            // Unhandled exceptions have no signal info
        }
    }

    emit_kind(pipe, &crash.error_kind())?;
    emit_metadata(pipe, metadata_string)?;

    // Shared process context
    emit_procinfo(pipe, ppid, crashing_tid)?;
    emit_counters(pipe)?;
    emit_spans(pipe)?;
    consume_and_emit_additional_tags(pipe)?;
    emit_traces(pipe)?;

    #[cfg(target_os = "linux")]
    emit_proc_self_maps(pipe)?;

    #[cfg(target_os = "linux")]
    let mut deferred_context = None;
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
    let supplied_main = match crash {
        CrashKindData::UnixSignal { ucontext, .. } => {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            emit_ucontext(pipe, ucontext)?;
            #[cfg(target_os = "linux")]
            if collector_threads
                && matches!(
                    resolve_frames,
                    StacktraceCollection::Disabled
                        | StacktraceCollection::EnabledWithSymbolsInReceiver
                )
            {
                deferred_context = Some(ucontext);
            }
            if resolve_frames != StacktraceCollection::Disabled {
                // SAFETY: `ucontext` comes from the signal handler and points to
                // valid kernel-saved registers in the collector's forked address space.
                unsafe { emit_backtrace_by_frames(pipe, resolve_frames, ucontext)? };
            }
            if is_runtime_callback_registered() {
                emit_runtime_stack(pipe)?;
            }
            None
        }
        CrashKindData::UnhandledException { stacktrace } => {
            emit_whole_stacktrace(pipe, &stacktrace)?;
            Some(stacktrace)
        }
    };

    // Send the basic report first so a failed unwind cannot lose it.
    #[cfg(target_os = "linux")]
    if collector_threads {
        let _ = emit_threads(
            pipe,
            config,
            ppid,
            crashing_tid,
            supplied_main,
            threads_deadline,
        );
    }

    // Always emit the OTel TLS resolution data when available, so the receiver
    // can resolve OTel contexts from thread pointers captured during the single
    // ptrace pass (no second ptrace needed).
    #[cfg(all(target_os = "linux", feature = "otel-thread-ctx"))]
    if config.collect_otel_thread_contexts() {
        let _ = emit_otel_tls_resolution(pipe);
    }

    // When collector_threads is false, the receiver will handle otel collection.
    #[cfg(all(target_os = "linux", feature = "otel-thread-ctx"))]
    if collector_threads && config.collect_otel_thread_contexts() {
        emit_otel_thread_contexts(
            pipe,
            ppid,
            crashing_tid,
            config.max_threads(),
            threads_deadline,
        )?;
    }

    // Keep allocation and the optional unwind after the raw primary and worker records.
    #[cfg(target_os = "linux")]
    if let Some(ucontext) = deferred_context
        && Instant::now() < threads_deadline
    {
        // SAFETY: the signal's original register snapshot remains valid until we return.
        let mut stack = unsafe { capture_local_stack(ucontext, resolve_frames, threads_deadline)? };
        if !stack.frames.is_empty() && Instant::now() < threads_deadline {
            if resolve_frames == StacktraceCollection::Disabled {
                emit_whole_stack_record(
                    pipe,
                    CRASHING_THREAD_STACK_SUFFIX,
                    &CrashingThreadStackUpdate {
                        primary: StackTrace::missing(),
                        crashing_thread_stack: stack,
                    },
                )?;
            } else {
                let resolved = std::thread::scope(|scope| {
                    std::thread::Builder::new()
                        .spawn_scoped(scope, || {
                            let mut symbolizer = blazesym::symbolize::Symbolizer::new();
                            socket_stack_enricher(ppid as u32, &mut symbolizer, threads_deadline)(
                                &mut stack,
                            )
                        })
                        .is_ok_and(|worker| worker.join().unwrap_or(false))
                });
                if resolved && Instant::now() < threads_deadline {
                    emit_whole_stacktrace(pipe, &stack)?;
                }
            }
        }
    }

    writeln!(pipe, "{DD_CRASHTRACK_DONE}")?;
    pipe.flush()?;
    Ok(())
}

/// Emit a stacktrace onto the given handle as formatted json.
/// SAFETY:
///     Crash-tracking functions are not reentrant.
///     No other crash-handler functions should be called concurrently.
/// ATOMICITY:
///     This function is not atomic. A crash during its execution may lead to
///     unexpected crash-handling behaviour.
unsafe fn emit_backtrace_by_frames(
    w: &mut impl Write,
    resolve_frames: StacktraceCollection,
    ucontext: *const ucontext_t,
) -> Result<(), EmitterError> {
    writeln!(w, "{DD_CRASHTRACK_BEGIN_STACKTRACE}")?;

    // On macOS, backtrace::trace_unsynchronized fails in forked children because
    // macOS restricts many APIs after fork-without-exec. Walk the frame pointer
    // chain directly from the saved ucontext registers instead. The parent's
    // stack memory is still readable in the forked child.
    #[cfg(target_os = "macos")]
    {
        let _ = resolve_frames;
        // SAFETY: `ucontext` originates from the signal handler and points to
        // the kernel-saved register snapshot. The caller guarantees we are in a
        // crash-handling context where the parent's stack is still readable
        // (copy-on-write after fork)
        unsafe { emit_macos_backtrace_from_ucontext(w, ucontext)? };
    }

    // On Linux, use the bundled libunwind. unw_init_local2(cursor, ucontext, 0)
    // seeds the unwinder from the saved CPU context that the OS captured at the
    // moment of the crash, so we start already past the signal frame at the
    // actual faulting instruction. This is essential on musl libc (Alpine
    // Linux), where the signal trampoline provides no DWARF unwind info and
    // libgcc's unwinder cannot cross the signal frame boundary.
    #[cfg(target_os = "linux")]
    // SAFETY: `ucontext` originates from the signal handler and points to the
    // kernel-saved register snapshot. The caller guarantees single-threaded,
    // non-reentrant crash-handler execution
    unsafe {
        emit_backtrace_via_libunwind(Some(w), resolve_frames, ucontext, None)?
    };
    writeln!(w, "{DD_CRASHTRACK_END_STACKTRACE}")?;
    w.flush()?;
    Ok(())
}

/// Unwind the stack using the bundled libunwind, seeded from the OS-captured
/// ucontext.
///
/// `unw_init_local2(cursor, ucontext, 0)` initialises the cursor from the
/// register snapshot that the kernel saved at the moment of the fault. The
/// unwinder therefore starts directly at the faulting instruction; it never
/// has to walk backward through the signal trampoline frame.
///
/// This matters on musl libc (Alpine Linux x86_64): musl's signal trampoline
/// does not carry DWARF unwind info, so libgcc's unwinder (used by the
/// `backtrace` crate) cannot cross the frame boundary and gets stuck inside
/// the signal handler. libunwind's local unwinder has no such limitation.
///
/// We choose to use step instead of backtrace2, because we want to eagerly flush
/// frame by frame
///
/// For each frame we emit:
///   - `ip`  / `sp`                             — always
///   - `module_base_address` / `symbol_address` — when `dladdr` succeeds
///   - `function`                               — for `EnabledWithInprocessSymbols`
#[cfg(target_os = "linux")]
unsafe fn emit_backtrace_via_libunwind(
    mut output: Option<&mut impl Write>,
    resolve_frames: StacktraceCollection,
    ucontext: *const ucontext_t,
    mut capture: Option<(&mut Vec<StackFrame>, Instant)>,
) -> Result<(), EmitterError> {
    use libdd_libunwind_sys::{
        UNW_REG_FP, UNW_REG_IP, UNW_REG_SP, UnwCursor, UnwWord, unw_get_proc_name, unw_get_reg,
        unw_init_local2, unw_step,
    };

    if ucontext.is_null() {
        return Ok(());
    }

    // SAFETY: UnwCursor is a repr(C) struct of plain integers (`[u64; 127]`);
    // all-zeros is a valid bit pattern
    let mut cursor: UnwCursor = unsafe { core::mem::zeroed() };

    // SAFETY: `cursor` is zeroed and is valid for initialization.
    // `ucontext` was checked non-null above and points to the kernel-saved
    // register snapshot captured by the signal handler. The const-to-mut cast
    // is ok: libunwind only reads the context to seed the cursor
    let ret = unsafe { unw_init_local2(&mut cursor, ucontext as *mut _, 1) };
    if ret != 0 {
        return Ok(());
    }

    const MAX_FRAMES: usize = 512;
    for index in 0..MAX_FRAMES {
        if capture
            .as_ref()
            .is_some_and(|(_, deadline)| Instant::now() >= *deadline)
        {
            break;
        }
        // SAFETY: `cursor` is initialized. Step only after processing its first frame.
        if index != 0 && unsafe { unw_step(&mut cursor) } <= 0 {
            break;
        }

        let mut ip: UnwWord = 0;
        let mut sp: UnwWord = 0;

        // SAFETY: `cursor` is initialized and these are valid libunwind registers.
        if unsafe { unw_get_reg(&mut cursor, UNW_REG_IP, &mut ip) } != 0 || ip == 0 {
            break;
        }
        let _ = unsafe { unw_get_reg(&mut cursor, UNW_REG_SP, &mut sp) };

        // SAFETY: Dl_info is a repr(C) struct of pointers and integers;
        // all-zeros (null pointers, zero integers) is a valid representation
        let mut dl_info: libc::Dl_info = unsafe { core::mem::zeroed() };
        let has_module_info = (output.is_some()
            || resolve_frames == StacktraceCollection::EnabledWithSymbolsInReceiver)
            // SAFETY: `ip` came from the unwinder and dl_info is valid output storage.
            && unsafe { libc::dladdr(ip as *const libc::c_void, &mut dl_info) } != 0;
        let module_base =
            (has_module_info && !dl_info.dli_fbase.is_null()).then_some(dl_info.dli_fbase);
        let symbol_address =
            (has_module_info && !dl_info.dli_saddr.is_null()).then_some(dl_info.dli_saddr);
        if let Some((frames, _)) = capture.as_mut() {
            frames.push(StackFrame {
                ip: Some(format!("0x{ip:x}")),
                sp: Some(format!("0x{sp:x}")),
                module_base_address: module_base.map(|base| format!("{base:?}")),
                symbol_address: symbol_address.map(|address| format!("{address:?}")),
                ..StackFrame::default()
            });
        }

        let Some(w) = output.as_deref_mut() else {
            continue;
        };
        let mut fp: UnwWord = 0;
        // SAFETY: `cursor` is initialized and UNW_REG_FP is a valid register.
        let _ = unsafe { unw_get_reg(&mut cursor, UNW_REG_FP, &mut fp) };
        write!(w, "{{\"ip\": \"0x{ip:x}\"")?;
        write!(w, ", \"sp\": \"0x{sp:x}\"")?;
        write!(w, ", \"fp\": \"0x{fp:x}\"")?;
        if let Some(base) = module_base {
            write!(w, ", \"module_base_address\": \"{base:?}\"")?;
        }
        if let Some(address) = symbol_address {
            write!(w, ", \"symbol_address\": \"{address:?}\"")?;
        }

        if resolve_frames == StacktraceCollection::EnabledWithInprocessSymbols {
            let mut name_buf: [libc::c_char; 256] = [0; 256];
            // SAFETY: `cursor` is in a valid state (unw_get_reg succeeded).
            // `name_buf` is a valid stack-allocated buffer with known length.
            if unsafe {
                unw_get_proc_name(
                    &mut cursor,
                    name_buf.as_mut_ptr(),
                    name_buf.len(),
                    core::ptr::null_mut(),
                )
            } == 0
            {
                // SAFETY: unw_get_proc_name returned 0 (success), guaranteeing
                // a NUL-terminated string was written into name_buf.
                let name = unsafe { core::ffi::CStr::from_ptr(name_buf.as_ptr()) };
                if let Ok(s) = name.to_str() {
                    write!(w, ", \"function\": \"{s}\"")?;
                }
            }
        }

        writeln!(w, "}}")?;
        w.flush()?;
    }

    Ok(())
}

#[cfg(target_os = "linux")]
unsafe fn capture_local_stack(
    ucontext: *const ucontext_t,
    resolve_frames: StacktraceCollection,
    deadline: Instant,
) -> Result<StackTrace, EmitterError> {
    let mut frames = Vec::new();
    // SAFETY: the caller provides the original, valid signal register snapshot.
    unsafe {
        emit_backtrace_via_libunwind(
            None::<&mut std::io::Sink>,
            resolve_frames,
            ucontext,
            Some((&mut frames, deadline)),
        )?;
    }
    Ok(StackTrace::from_frames(
        frames,
        resolve_frames == StacktraceCollection::Disabled,
    ))
}

/// Walk the frame pointer chain from the ucontext's saved registers.
///
/// After fork(), the child process has a copy-on-write view of the parent's
/// stack memory, so the frame pointer chain from the crashed thread is still
/// readable. This avoids depending on `backtrace::trace_unsynchronized` which
/// uses macOS APIs that don't work in forked-but-not-exec'd children.
///
/// For each IP we call `dladdr` to resolve the symbol name, symbol address,
/// and containing shared-object path. `dladdr` is safe here because it only
/// reads dyld's internal data structures (no allocation, no Mach IPC).
#[cfg(target_os = "macos")]
unsafe fn emit_macos_backtrace_from_ucontext(
    w: &mut impl Write,
    ucontext: *const ucontext_t,
) -> Result<(), EmitterError> {
    if ucontext.is_null() {
        return Ok(());
    }
    let mcontext = unsafe { (*ucontext).uc_mcontext };
    if mcontext.is_null() {
        return Ok(());
    }

    // SAFETY: pthread_self and pthread_get_stack{addr,size}_np are
    // async-signal-safe on macOS and always succeed for the calling thread.
    let thread = unsafe { libc::pthread_self() };
    let stack_top = unsafe { libc::pthread_get_stackaddr_np(thread) } as usize;
    let stack_size = unsafe { libc::pthread_get_stacksize_np(thread) };
    let stack_bottom = stack_top.saturating_sub(stack_size);

    let in_stack_bounds = |addr: usize, len: usize| -> bool {
        let end = addr.saturating_add(len);
        addr >= stack_bottom && end <= stack_top
    };

    // SAFETY: `mcontext` was checked non-null above and is the kernel-provided
    // machine context from the signal handler's ucontext.
    let ss = unsafe { &(*mcontext).__ss };
    #[cfg(target_arch = "aarch64")]
    let (pc, mut fp) = (ss.__pc as usize, ss.__fp as usize);
    #[cfg(target_arch = "x86_64")]
    let (pc, mut fp) = (ss.__rip as usize, ss.__rbp as usize);

    // SAFETY: `pc` is a valid code address from the kernel-saved register state.
    unsafe { emit_frame_with_dladdr(w, pc)? };

    const MAX_FRAMES: usize = 512;
    for _ in 0..MAX_FRAMES {
        if fp == 0 || fp % core::mem::align_of::<usize>() != 0 {
            break;
        }
        if !in_stack_bounds(fp, 2 * core::mem::size_of::<usize>()) {
            break;
        }
        // SAFETY: `fp` is non-zero, properly aligned, and the two-word frame
        // record [saved_fp, return_addr] lies within the validated thread stack
        // bounds (checked by in_stack_bounds above). After fork(), the child
        // has a copy-on-write view of the parent's stack memory.
        let next_fp = unsafe { *(fp as *const usize) };
        let return_addr = unsafe { *((fp + core::mem::size_of::<usize>()) as *const usize) };
        if return_addr == 0 {
            break;
        }
        // SAFETY: `return_addr` is a code address read from a validated
        // in-bounds frame record on the thread stack.
        unsafe { emit_frame_with_dladdr(w, return_addr)? };
        if next_fp <= fp {
            break;
        }
        fp = next_fp;
    }

    Ok(())
}

/// Emit a single stack frame, enriched with `dladdr` symbol information.
#[cfg(target_os = "macos")]
unsafe fn emit_frame_with_dladdr(w: &mut impl Write, ip: usize) -> Result<(), EmitterError> {
    // SAFETY: Dl_info is a repr(C) struct of pointers and integers;
    // all-zeros (null pointers, zero integers) is a valid representation.
    let mut info: libc::Dl_info = unsafe { core::mem::zeroed() };
    // SAFETY: dladdr only reads dyld's internal data structures (no
    // allocation, no Mach IPC) making it async-signal-safe. `ip` is a code
    // address from the unwound stack or kernel-saved registers.
    let resolved = unsafe { libc::dladdr(ip as *const libc::c_void, &mut info) } != 0;

    write!(w, "{{\"ip\": \"0x{ip:x}\"")?;

    if resolved {
        if !info.dli_fbase.is_null() {
            write!(w, ", \"module_base_address\": \"{:?}\"", info.dli_fbase)?;
        }
        if !info.dli_saddr.is_null() {
            write!(w, ", \"symbol_address\": \"{:?}\"", info.dli_saddr)?;
        }
        if !info.dli_sname.is_null() {
            // SAFETY: dladdr returned non-zero and dli_sname is non-null, so
            // it points to a valid NUL-terminated C string in the shared
            // library's string table (static lifetime, read-only).
            let name = unsafe { core::ffi::CStr::from_ptr(info.dli_sname) };
            if let Ok(s) = name.to_str() {
                write!(w, ", \"function\": \"{s}\"")?;
            }
        }
    }

    writeln!(w, "}}")?;
    w.flush()?;
    Ok(())
}

/// Write a complete stack from the collector child, outside the crashing process's handler.
fn emit_whole_stacktrace(w: &mut impl Write, stacktrace: &StackTrace) -> Result<(), EmitterError> {
    emit_whole_stack_record(w, "", stacktrace)
}

fn emit_whole_stack_record(
    w: &mut impl Write,
    suffix: &str,
    record: &impl serde::Serialize,
) -> Result<(), EmitterError> {
    writeln!(w, "{DD_CRASHTRACK_BEGIN_WHOLE_STACKTRACE}{suffix}")?;
    serde_json::to_writer(&mut *w, record)?;
    writeln!(w)?;
    writeln!(w, "{DD_CRASHTRACK_END_WHOLE_STACKTRACE}")?;
    w.flush()?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn socket_stack_enricher(
    pid: u32,
    symbolizer: &mut blazesym::symbolize::Symbolizer,
    deadline: Instant,
) -> impl FnMut(&mut StackTrace) -> bool + '_ {
    use crate::crash_info::{CachedElfResolvers, ErrorData};

    let normalizer = ErrorData::create_normalizer();
    let source = ErrorData::create_symbolizer_source(pid);
    let mut elf_resolvers = CachedElfResolvers::new(symbolizer);
    let pid = pid.into();

    move |stack| {
        // Normalize first to populate the ELF cache. On timeout, retain unvisited raw frames.
        for frame in &mut stack.frames {
            if Instant::now() >= deadline {
                return false;
            }
            if let Err(error) = frame.normalize_ip(&normalizer, pid, &mut elf_resolvers) {
                frame
                    .comments
                    .push(format!("normalize_ip failed with {error:#}"));
            }
        }
        for frame in &mut stack.frames {
            if Instant::now() >= deadline {
                return false;
            }
            if let Err(error) = frame.resolve_names(&source, elf_resolvers.symbolizer()) {
                frame
                    .comments
                    .push(format!("resolve_names failed with {error:#}"));
            }
        }
        true
    }
}

/// Emit each thread as it finishes so timeouts preserve completed stacks.
///
/// This runs only in the collector child. A scoped thread provides an ordinary stack:
/// DWARF parsing can overflow the alternate signal stack inherited from the parent.
#[cfg(target_os = "linux")]
fn emit_threads<W: Write + Send>(
    w: &mut W,
    config: &CrashtrackerConfiguration,
    ppid: i32,
    crashing_tid: libc::pid_t,
    supplied_main: Option<StackTrace>,
    deadline: Instant,
) -> Result<(), EmitterError> {
    use crate::ptrace_collector::{stream_thread_contexts, thread_data_from_capture};

    if Instant::now() >= deadline {
        return Ok(());
    }

    let outcome = std::thread::scope(|scope| {
        scope
            .spawn(|| -> Result<(bool, usize), EmitterError> {
                // blazesym's types are not Send; create and retain the cache on this thread.
                let mut symbolizer = blazesym::symbolize::Symbolizer::new();
                let mut enrich_stack =
                    socket_stack_enricher(ppid as u32, &mut symbolizer, deadline);

                // Preserve the runtime's exception stack independently of thread collection.
                if let Some(mut stack) = supplied_main
                    && enrich_stack(&mut stack)
                    && Instant::now() < deadline
                {
                    emit_whole_stacktrace(w, &stack)?;
                }

                let mut unsymbolized = 0usize;
                let mut emit = |tid, captured| -> Result<(), EmitterError> {
                    let mut thread =
                        thread_data_from_capture(ppid, crashing_tid, None, tid, captured);
                    if !thread.crashed
                        && (Instant::now() >= deadline || !enrich_stack(&mut thread.stack))
                    {
                        unsymbolized += 1;
                    }
                    emit_thread(w, &thread)
                };
                let mut write_result = Ok(());
                let incomplete = stream_thread_contexts(
                    ppid,
                    crashing_tid,
                    config.max_threads(),
                    deadline,
                    None,
                    true, // skip_crashing_ptrace: the crashing thread is in the signal handler
                    &mut |_| {},
                    |tid, captured| {
                        if write_result.is_ok() {
                            write_result = emit(tid, captured);
                        }
                    },
                )
                .unwrap_or(true);
                write_result?;
                Ok((incomplete, unsymbolized))
            })
            .join()
    });

    // Keep the basic report if the collection thread panics.
    let Ok(result) = outcome else {
        writeln!(w, "{DD_CRASHTRACK_BEGIN_COUNTERS}")?;
        writeln!(w, "{{\"threads_collection_failed\": 1}}")?;
        writeln!(w, "{DD_CRASHTRACK_END_COUNTERS}")?;
        w.flush()?;
        return Ok(());
    };
    let (incomplete, unsymbolized) = result?;

    // Record incomplete collection even when the basic report was delivered successfully.
    if incomplete || unsymbolized > 0 {
        writeln!(w, "{DD_CRASHTRACK_BEGIN_COUNTERS}")?;
        if incomplete {
            writeln!(w, "{{\"threads_incomplete\": 1}}")?;
        }
        if unsymbolized > 0 {
            writeln!(w, "{{\"threads_unsymbolized\": {unsymbolized}}}")?;
        }
        writeln!(w, "{DD_CRASHTRACK_END_COUNTERS}")?;
        w.flush()?;
    }

    Ok(())
}

/// Complete sections allow primary-stack updates between threads.
#[cfg(target_os = "linux")]
fn emit_thread(w: &mut impl Write, thread: &ThreadData) -> Result<(), EmitterError> {
    writeln!(w, "{DD_CRASHTRACK_BEGIN_THREADS}")?;
    serde_json::to_writer(&mut *w, thread)?;
    writeln!(w)?;
    writeln!(w, "{DD_CRASHTRACK_END_THREADS}")?;
    w.flush()?;
    Ok(())
}

fn emit_config(w: &mut impl Write, config_str: &str) -> Result<(), EmitterError> {
    writeln!(w, "{DD_CRASHTRACK_BEGIN_CONFIG}")?;
    writeln!(w, "{config_str}")?;
    writeln!(w, "{DD_CRASHTRACK_END_CONFIG}")?;
    w.flush()?;
    Ok(())
}

fn emit_kind<W: std::io::Write>(w: &mut W, kind: &ErrorKind) -> Result<(), EmitterError> {
    writeln!(w, "{DD_CRASHTRACK_BEGIN_KIND}")?;
    let _ = serde_json::to_writer(&mut *w, kind);
    writeln!(w)?;
    writeln!(w, "{DD_CRASHTRACK_END_KIND}")?;
    w.flush()?;
    Ok(())
}

fn emit_metadata(w: &mut impl Write, metadata_str: &str) -> Result<(), EmitterError> {
    writeln!(w, "{DD_CRASHTRACK_BEGIN_METADATA}")?;
    writeln!(w, "{metadata_str}")?;
    writeln!(w, "{DD_CRASHTRACK_END_METADATA}")?;
    w.flush()?;
    Ok(())
}

/// Write message content to the wire, escaping newlines and neutralizing sentinel
/// prefixes with no allocation, as this is called in the signal handler path.
///
/// The receiver's state machine splits input on newlines and treats any line
/// starting with `DD_CRASHTRACK_` as a protocol sentinel. If unsanitized
/// user-controlled content (an exception message passed through the FFI)
/// contains embedded newlines or sentinel-like text, it can break out of the
/// message block and inject arbitrary protocol sections, including a config
/// section that controls which endpoint receives the crash upload and arbitrary files
/// to include in the crash report.
///
/// This function streams directly to `w`:
/// 1. Escapes real `\n`/`\r` to `\\n`/`\\r` so the content stays on one wire line (the receiver
///    reverses this by replacing `\\n`/`\\r` with `\n`/`\r`)
/// 2. Prefixes with a space if the content starts with `DD_CRASHTRACK_` to prevent the receiver
///    from matching it as a sentinel
/// 3. Terminates with a newline
fn write_sanitized_message_line(w: &mut impl Write, message: &str) -> Result<(), EmitterError> {
    if message.starts_with("DD_CRASHTRACK_") {
        w.write_all(b" ")?;
    }
    let bytes = message.as_bytes();
    let mut start = 0;
    for (i, &byte) in bytes.iter().enumerate() {
        let escape: Option<&[u8]> = match byte {
            b'\n' => Some(b"\\n"),
            b'\r' => Some(b"\\r"),
            _ => None,
        };
        if let Some(replacement) = escape {
            if start < i {
                w.write_all(&bytes[start..i])?;
            }
            w.write_all(replacement)?;
            start = i + 1;
        }
    }
    if start < bytes.len() {
        w.write_all(&bytes[start..])?;
    }
    w.write_all(b"\n")?;
    Ok(())
}

fn emit_message(w: &mut impl Write, message: Option<&str>) -> Result<(), EmitterError> {
    if let Some(msg) = message
        && !msg.trim().is_empty()
    {
        writeln!(w, "{DD_CRASHTRACK_BEGIN_MESSAGE}")?;
        write_sanitized_message_line(w, msg)?;
        writeln!(w, "{DD_CRASHTRACK_END_MESSAGE}")?;
        w.flush()?;
    }
    Ok(())
}

fn emit_procinfo(w: &mut impl Write, pid: i32, tid: libc::pid_t) -> Result<(), EmitterError> {
    writeln!(w, "{DD_CRASHTRACK_BEGIN_PROCINFO}")?;
    writeln!(w, "{{\"pid\": {pid}, \"tid\": {tid} }}")?;
    writeln!(w, "{DD_CRASHTRACK_END_PROCINFO}")?;
    w.flush()?;
    Ok(())
}

#[cfg(target_os = "linux")]
/// Assumes that the memory layout of the current process (child) is identical to
/// the layout of the target process (parent), which should always be true.
fn emit_proc_self_maps(w: &mut impl Write) -> Result<(), EmitterError> {
    emit_text_file(w, "/proc/self/maps")?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn emit_ucontext(w: &mut impl Write, ucontext: *const ucontext_t) -> Result<(), EmitterError> {
    if ucontext.is_null() {
        return Err(EmitterError::NullUcontext);
    }
    // SAFETY: the pointer is given to us by the signal handler, and is non-null.
    let uc = unsafe { &*ucontext };

    #[cfg(target_arch = "x86_64")]
    let registers = {
        let gregs = &uc.uc_mcontext.gregs;
        [
            ("rip", libc::REG_RIP),
            ("rsp", libc::REG_RSP),
            ("rbp", libc::REG_RBP),
            ("rax", libc::REG_RAX),
            ("rbx", libc::REG_RBX),
            ("rcx", libc::REG_RCX),
            ("rdx", libc::REG_RDX),
            ("rsi", libc::REG_RSI),
            ("rdi", libc::REG_RDI),
            ("r8", libc::REG_R8),
            ("r9", libc::REG_R9),
            ("r10", libc::REG_R10),
            ("r11", libc::REG_R11),
            ("r12", libc::REG_R12),
            ("r13", libc::REG_R13),
            ("r14", libc::REG_R14),
            ("r15", libc::REG_R15),
        ]
        .map(|(name, index)| {
            (
                name,
                u64::from_ne_bytes(gregs[index as usize].to_ne_bytes()),
            )
        })
    };

    #[cfg(target_arch = "aarch64")]
    let registers: [(&str, u64); 33] = {
        let mc = &uc.uc_mcontext;
        const NAMES: [&str; 33] = [
            "pc", "sp", "x0", "x1", "x2", "x3", "x4", "x5", "x6", "x7", "x8", "x9", "x10", "x11",
            "x12", "x13", "x14", "x15", "x16", "x17", "x18", "x19", "x20", "x21", "x22", "x23",
            "x24", "x25", "x26", "x27", "x28", "x29", "x30",
        ];
        core::array::from_fn(|i| {
            let value = match i {
                0 => mc.pc,
                1 => mc.sp,
                _ => mc.regs[i - 2],
            };
            (NAMES[i], value)
        })
    };

    // Keep the basic report allocation-free.
    writeln!(w, "{DD_CRASHTRACK_BEGIN_UCONTEXT}")?;
    write!(
        w,
        "{{\"arch\": \"{}\", \"registers\": {{",
        std::env::consts::ARCH
    )?;
    for (i, (name, value)) in registers.iter().enumerate() {
        if i != 0 {
            write!(w, ", ")?;
        }
        write!(w, "\"{name}\": \"0x{value:016x}\"")?;
    }
    writeln!(w, "}}, \"raw\": \"{uc:?}\"}}")?;
    writeln!(w, "{DD_CRASHTRACK_END_UCONTEXT}")?;
    w.flush()?;
    Ok(())
}

/// Emit runtime stack frames collected from registered runtime callback
///
/// This function invokes any registered runtime callback to collect runtime-specific
/// stack traces
///
/// If runtime stacks are being emitted frame by frame, this function writes structured JSON.
/// If not, it writes a single line with the stacktrace string.
///
/// SAFETY:
///     Crash-tracking functions are not reentrant.
///     No other crash-handler functions should be called concurrently.
/// SIGNAL SAFETY:
///     This function attempts to be signal safe by only invoking user-registered
///     callbacks and writing to the provided stream. The runtime callback itself
///     must be signal safe.
fn emit_runtime_stack(w: &mut impl Write) -> Result<(), EmitterError> {
    // SAFETY: Reads from a global atomic pointer set during crashtracker
    // initialization. The crash handler's non-reentrant execution model
    // guarantees no concurrent modification.
    let callback = unsafe { get_registered_callback() };

    let callback = match callback {
        Some(callback) => callback,
        None => return Ok(()),
    };

    match callback {
        CallbackData::Frame(_) => emit_runtime_stack_by_frames(w),
        CallbackData::StacktraceString(_) => emit_runtime_stack_by_stacktrace_string(w),
    }
}

fn emit_runtime_stack_by_frames(w: &mut impl Write) -> Result<(), EmitterError> {
    writeln!(w, "{DD_CRASHTRACK_BEGIN_RUNTIME_STACK_FRAME}")?;
    // SAFETY: The runtime callback was registered during initialization and
    // must be signal-safe per its API contract. The crash handler's
    // non-reentrant model ensures no concurrent invocation.
    unsafe { invoke_runtime_callback_with_writer(w)? };
    writeln!(w, "{DD_CRASHTRACK_END_RUNTIME_STACK_FRAME}")?;
    w.flush()?;
    Ok(())
}

fn emit_runtime_stack_by_stacktrace_string(w: &mut impl Write) -> Result<(), EmitterError> {
    writeln!(w, "{DD_CRASHTRACK_BEGIN_RUNTIME_STACK_STRING}")?;
    // SAFETY: Same contract as emit_runtime_stack_by_frames — the callback
    // was registered at init time and the crash handler runs non-reentrantly.
    unsafe { invoke_runtime_callback_with_writer(w)? };
    writeln!(w, "{DD_CRASHTRACK_END_RUNTIME_STACK_STRING}")?;
    w.flush()?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn emit_ucontext(w: &mut impl Write, ucontext: *const ucontext_t) -> Result<(), EmitterError> {
    if ucontext.is_null() {
        return Err(EmitterError::NullUcontext);
    }
    // On MacOS, the actual machine context is behind a second pointer.
    // SAFETY: the pointer is given to us by the signal handler, and is non-null.
    let uc = unsafe { &*ucontext };
    let mcontext = uc.uc_mcontext;
    writeln!(w, "{DD_CRASHTRACK_BEGIN_UCONTEXT}")?;

    if mcontext.is_null() {
        // Fall back to raw Debug output if mcontext pointer is null.
        write!(w, "{{\"arch\": \"")?;
        #[cfg(target_arch = "x86_64")]
        write!(w, "x86_64")?;
        #[cfg(target_arch = "aarch64")]
        write!(w, "aarch64")?;
        write!(w, "\", \"registers\": {{}}")?;
        write!(w, ", \"raw\": \"{:?}\"", uc)?;
        writeln!(w, "}}")?;
    } else {
        // SAFETY: mcontext is non-null, provided by the signal handler.
        let mc = unsafe { &*mcontext };
        let ss = &mc.__ss;

        #[cfg(target_arch = "x86_64")]
        {
            write!(w, "{{\"arch\": \"x86_64\", \"registers\": {{")?;
            write!(w, "\"rip\": \"0x{:016x}\"", ss.__rip)?;
            write!(w, ", \"rsp\": \"0x{:016x}\"", ss.__rsp)?;
            write!(w, ", \"rbp\": \"0x{:016x}\"", ss.__rbp)?;
            write!(w, ", \"rax\": \"0x{:016x}\"", ss.__rax)?;
            write!(w, ", \"rbx\": \"0x{:016x}\"", ss.__rbx)?;
            write!(w, ", \"rcx\": \"0x{:016x}\"", ss.__rcx)?;
            write!(w, ", \"rdx\": \"0x{:016x}\"", ss.__rdx)?;
            write!(w, ", \"rsi\": \"0x{:016x}\"", ss.__rsi)?;
            write!(w, ", \"rdi\": \"0x{:016x}\"", ss.__rdi)?;
            write!(w, ", \"r8\": \"0x{:016x}\"", ss.__r8)?;
            write!(w, ", \"r9\": \"0x{:016x}\"", ss.__r9)?;
            write!(w, ", \"r10\": \"0x{:016x}\"", ss.__r10)?;
            write!(w, ", \"r11\": \"0x{:016x}\"", ss.__r11)?;
            write!(w, ", \"r12\": \"0x{:016x}\"", ss.__r12)?;
            write!(w, ", \"r13\": \"0x{:016x}\"", ss.__r13)?;
            write!(w, ", \"r14\": \"0x{:016x}\"", ss.__r14)?;
            write!(w, ", \"r15\": \"0x{:016x}\"", ss.__r15)?;
            write!(w, "}}, \"raw\": \"{:?}, {:?}\"", uc, mc)?;
            writeln!(w, "}}")?;
        }

        #[cfg(target_arch = "aarch64")]
        {
            write!(w, "{{\"arch\": \"aarch64\", \"registers\": {{")?;
            write!(w, "\"pc\": \"0x{:016x}\"", ss.__pc)?;
            write!(w, ", \"sp\": \"0x{:016x}\"", ss.__sp)?;
            write!(w, ", \"fp\": \"0x{:016x}\"", ss.__fp)?;
            write!(w, ", \"lr\": \"0x{:016x}\"", ss.__lr)?;
            for (i, x) in ss.__x.iter().enumerate() {
                write!(w, ", \"x{}\": \"0x{:016x}\"", i, x)?;
            }
            write!(w, "}}, \"raw\": \"{:?}, {:?}\"", uc, mc)?;
            writeln!(w, "}}")?;
        }
    }

    writeln!(w, "{DD_CRASHTRACK_END_UCONTEXT}")?;
    w.flush()?;
    Ok(())
}

fn emit_siginfo(w: &mut impl Write, sig_info: *const siginfo_t) -> Result<(), EmitterError> {
    if sig_info.is_null() {
        return Err(EmitterError::NullSiginfo);
    }

    // SAFETY: `sig_info` was checked non-null above and points to the
    // kernel-provided siginfo_t from the signal handler.
    let si_signo = unsafe { (*sig_info).si_signo };
    let si_signo_human_readable: SignalNames = si_signo.into();

    // Derive the faulting address from `sig_info`
    // https://man7.org/linux/man-pages/man2/sigaction.2.html
    // SIGILL, SIGFPE, SIGSEGV, SIGBUS, and SIGTRAP fill in si_addr with the address of the fault.
    let si_addr: Option<usize> = match si_signo {
        libc::SIGILL | libc::SIGFPE | libc::SIGSEGV | libc::SIGBUS | libc::SIGTRAP => {
            // SAFETY: for these signal types, si_addr is defined and valid
            // per sigaction(2). `sig_info` was checked non-null above.
            Some(unsafe { (*sig_info).si_addr() as usize })
        }
        _ => None,
    };

    // SAFETY: `sig_info` was checked non-null and points to valid kernel data.
    let si_code = unsafe { (*sig_info).si_code };
    let si_code_human_readable = translate_si_code(si_signo, si_code);

    writeln!(w, "{DD_CRASHTRACK_BEGIN_SIGINFO}")?;
    write!(w, "{{")?;
    write!(w, "\"si_code\": {si_code}")?;
    write!(
        w,
        ", \"si_code_human_readable\": \"{si_code_human_readable:?}\""
    )?;
    write!(w, ", \"si_signo\": {si_signo}")?;
    write!(
        w,
        ", \"si_signo_human_readable\": \"{si_signo_human_readable:?}\""
    )?;
    if let Some(si_addr) = si_addr {
        write!(w, ", \"si_addr\": \"{si_addr:#018x}\"")?;
    }
    writeln!(w, "}}")?;
    writeln!(w, "{DD_CRASHTRACK_END_SIGINFO}")?;
    w.flush()?;
    Ok(())
}

/// Emit a file onto the given handle.
/// The file will be emitted in the format
///
/// DD_CRASHTRACK_BEGIN_FILE
/// `<FILE BYTES>`
/// DD_CRASHTRACK_END_FILE
///
/// PRECONDITIONS:
///     This function assumes that the crash-tracker is initialized.
///     The receiver expects the file to contain valid UTF-8 compatible text.
/// SAFETY:
///     Crash-tracking functions are not reentrant.
///     No other crash-handler functions should be called concurrently.
/// ATOMICITY:
///     This function is not atomic. A crash during its execution may lead to
///     unexpected crash-handling behaviour.
/// SIGNAL SAFETY:
///     This function is careful to only write to the handle, without doing any
///     unnecessary mutexes or memory allocation.
#[allow(dead_code)]
fn emit_text_file(w: &mut impl Write, path: &str) -> Result<(), EmitterError> {
    // open is signal safe
    // https://man7.org/linux/man-pages/man7/signal-safety.7.html
    let mut file = File::open(path).map_err(EmitterError::FileOpenError)?;

    // Reading the file into a fixed buffer is signal safe.
    // Doing anything more complicated may involve allocation which is not.
    // So, just read it in, and then immediately push it out to the pipe.
    const BUFFER_LEN: usize = 512;
    let mut buffer = [0u8; BUFFER_LEN];

    writeln!(w, "{DD_CRASHTRACK_BEGIN_FILE} {path}")?;

    loop {
        let read_count = file.read(&mut buffer)?;
        w.write_all(&buffer[..read_count])?;
        if read_count == 0 {
            break;
        }
    }
    writeln!(w, "\n{DD_CRASHTRACK_END_FILE} \"{path}\"")?;
    w.flush()?;
    Ok(())
}

/// Emit the OTel TLS resolution data (DTV walk parameters and/or TP-relative offset)
/// so the receiver can resolve OTel TLS addresses from saved thread pointers without
/// a second ptrace pass.
/// Emit the pre-cached OTel TLS resolution data so the receiver can resolve
/// TLS addresses from saved thread pointers.  The resolution is computed at
/// `crashtracker::init()` time (outside signal context) to avoid calling
/// `dl_iterate_phdr` after fork, which would deadlock if another thread held
/// the loader lock at crash time.
#[cfg(all(target_os = "linux", feature = "otel-thread-ctx"))]
fn emit_otel_tls_resolution(w: &mut impl Write) -> Result<(), EmitterError> {
    let Some(resolution) = crate::otel_tls_reader::cached_otel_tls_resolution() else {
        return Ok(());
    };

    writeln!(w, "{DD_CRASHTRACK_BEGIN_OTEL_TLS_RESOLUTION}")?;
    serde_json::to_writer(&mut *w, resolution)?;
    writeln!(w)?;
    writeln!(w, "{DD_CRASHTRACK_END_OTEL_TLS_RESOLUTION}")?;
    w.flush()?;
    Ok(())
}

/// Stream per-thread OTel context records to the receiver one at a time.
///
/// For each thread: ptrace-attach to read the TP register, resolve the TLS
/// slot address via DTV walk, read the record pointer and the 640-byte record
/// from `/proc/<ppid>/mem` while the thread is still stopped, then detach.
/// Each valid record is emitted as its own protocol section so the receiver
/// decodes and collects them individually.
///
/// # Preconditions
///
/// * The process must use libdatadog's own `libdd-otel-thread-ctx` crate to publish OTel thread
///   context. If another implementation defines the `otel_thread_ctx_v1` TLS symbol in a different
///   shared object, this function will resolve libdatadog's unwritten copy and silently produce no
///   results.
#[cfg(all(target_os = "linux", feature = "otel-thread-ctx"))]
fn emit_otel_thread_contexts<W: Write + Send>(
    w: &mut W,
    ppid: i32,
    crashing_tid: libc::pid_t,
    max_threads: usize,
    deadline: Instant,
) -> Result<(), EmitterError> {
    use crate::otel_tls_reader::ProcMemReader;
    use crate::ptrace_collector::{
        attach_thread, detach_thread, enumerate_threads, read_thread_pointer,
    };

    if Instant::now() >= deadline {
        return Ok(());
    }

    let slot_addr = libdd_otel_thread_ctx::linux::tls_slot_address();
    if slot_addr == 0 {
        return Ok(()); // Symbol not linked.
    }

    let stop_timeout = core::time::Duration::from_millis(100);

    let cached = crate::otel_tls_reader::cached_otel_tls_resolution();
    let dtv_resolution =
        cached.and_then(|r| r.dtv.as_ref().map(|d| (d.modid, d.offset, d.dtv_offset)));

    // Fallback: single TP-relative offset.  Use cached value if available;
    // otherwise compute from the collector's own TP (which equals the crashing
    // thread's TP since the collector is a fork).  No ptrace needed.
    let tp_offset = if dtv_resolution.is_none() {
        if let Some(off) = cached.and_then(|r| r.tp_offset) {
            Some(off)
        } else {
            #[cfg(target_arch = "x86_64")]
            let own_tp: u64 = unsafe {
                let tp: u64;
                core::arch::asm!("movq %fs:0, {}", out(reg) tp, options(att_syntax, nomem, nostack));
                tp
            };
            #[cfg(target_arch = "aarch64")]
            let own_tp: u64 = unsafe {
                let tp: u64;
                core::arch::asm!("mrs {}, tpidr_el0", out(reg) tp, options(nomem, nostack));
                tp
            };
            Some(slot_addr as i64 - own_tp as i64)
        }
    } else {
        None
    };

    let Ok(tids) = enumerate_threads(ppid) else {
        return Ok(());
    };

    let pid = ppid as u32;

    // Read the crashing thread's OTel record directly from the collector's own
    // TLS instead of ptracing it
    if crashing_tid != 0 && tids.contains(&crashing_tid) {
        let record_ptr = unsafe { *(slot_addr as *const u64) };
        if record_ptr != 0 {
            let mut local_buf = [0u8; 640];
            if let Some(len) = read_local_record(record_ptr as *const u8, &mut local_buf) {
                writeln!(w, "{DD_CRASHTRACK_BEGIN_OTEL_THREAD_CTX} {crashing_tid}")?;
                for byte in &local_buf[..len] {
                    write!(w, "{byte:02x}")?;
                }
                writeln!(w)?;
                writeln!(w, "{DD_CRASHTRACK_END_OTEL_THREAD_CTX}")?;
                w.flush()?;
            }
        }
    }

    if !tids.iter().any(|&tid| tid != crashing_tid) {
        return Ok(());
    }

    // Stack workspace reused across threads; only the first `record_len` bytes
    // are valid after each read.
    let mut record_buf = [0u8; 640];
    // Opened lazily after the first ptrace attach, since some kernels require an
    // active ptrace relationship before allowing /proc/<pid>/mem access.
    let mut mem: Option<ProcMemReader> = None;
    let mut processed = 0;

    // attach, resolve TLS, read record, detach, emit.
    let mut try_emit_otel = |w: &mut W, tid: libc::pid_t| -> Result<bool, EmitterError> {
        let stop_deadline = (Instant::now() + stop_timeout).min(deadline);
        match attach_thread(tid, stop_deadline) {
            Ok(()) => {}
            // Thread gone — skip it.
            Err(crate::ptrace_collector::PtraceError::Attach(..)) => return Ok(false),
            // Seized but not stopped — exit so the kernel releases the attachment.
            Err(e) => return Err(e.into()),
        }

        // Read while stopped; detach before writing to the pipe.
        let record_len = (|| -> Option<usize> {
            let mem = match mem.as_mut() {
                Some(m) => m,
                None => mem.insert(ProcMemReader::open(pid).ok()?),
            };
            let tp = read_thread_pointer(tid).ok()?;
            let slot_addr = if let Some((modid, offset, dtv_off)) = dtv_resolution {
                mem.resolve_tls_addr(tp, dtv_off, modid, offset).ok()?
            } else {
                let off = tp_offset?;
                (tp as i64).wrapping_add(off) as u64
            };
            let record_ptr = match mem.read_tls_slot(slot_addr) {
                Ok(ptr) if ptr != 0 => ptr,
                _ => return None,
            };
            mem.read_record(record_ptr, &mut record_buf).ok()?
        })();

        // Detach before writing to the pipe — only the TLS read needs the
        // thread stopped; keeping it frozen during I/O wastes its time budget.
        // Propagate detach failure so the caller can exit the tracer thread.
        detach_thread(tid)?;

        match record_len {
            Some(len) => {
                writeln!(w, "{DD_CRASHTRACK_BEGIN_OTEL_THREAD_CTX} {tid}")?;
                for byte in &record_buf[..len] {
                    write!(w, "{byte:02x}")?;
                }
                writeln!(w)?;
                writeln!(w, "{DD_CRASHTRACK_END_OTEL_THREAD_CTX}")?;
                w.flush()?;
                Ok(true)
            }
            None => Ok(false),
        }
    };

    with_otel_tracer(w, |w| {
        for tid in tids {
            if tid == crashing_tid {
                continue;
            }
            if Instant::now() >= deadline || processed >= max_threads {
                break;
            }
            if try_emit_otel(w, tid)? {
                processed += 1;
            }
        }

        Ok(())
    })
}

#[cfg(all(target_os = "linux", feature = "otel-thread-ctx"))]
fn with_otel_tracer<W: Write + Send>(
    w: &mut W,
    collect: impl FnOnce(&mut W) -> Result<(), EmitterError> + Send,
) -> Result<(), EmitterError> {
    let outcome = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .spawn_scoped(scope, || collect(w))
            .map(|worker| worker.join())
    });
    if let Ok(Ok(result)) = outcome
        && !matches!(result, Err(EmitterError::Ptrace(_)))
    {
        return result;
    }

    writeln!(w, "{DD_CRASHTRACK_BEGIN_COUNTERS}")?;
    writeln!(w, "{{\"otel_thread_contexts_incomplete\": 1}}")?;
    writeln!(w, "{DD_CRASHTRACK_END_COUNTERS}")?;
    w.flush()?;
    Ok(())
}

/// Read an OTel record from the collector's own address space (no ptrace).
/// Returns the number of valid bytes, or `None` if the record is invalid.
///
/// # Safety
///
/// `ptr` must point to a readable OTel record header (at least
/// `RECORD_HEADER_SIZE` bytes).  In the collector child this is guaranteed
/// because the pointer was read from the fork'd TLS, which is a copy-on-write
/// view of the crashing process's memory.
#[cfg(all(target_os = "linux", feature = "otel-thread-ctx"))]
fn read_local_record(ptr: *const u8, buf: &mut [u8; 640]) -> Option<usize> {
    use crate::otel_tls_reader::RECORD_HEADER_SIZE;

    if ptr.is_null() {
        return None;
    }
    // SAFETY: the pointer came from fork'd TLS — the memory is mapped and readable.
    let header = unsafe { core::slice::from_raw_parts(ptr, RECORD_HEADER_SIZE) };
    buf[..RECORD_HEADER_SIZE].copy_from_slice(header);

    if buf[24] != 1 {
        return None; // valid flag must be 1
    }

    let attrs_size = u16::from_le_bytes([buf[26], buf[27]]) as usize;
    let total = RECORD_HEADER_SIZE + attrs_size.min(buf.len() - RECORD_HEADER_SIZE);
    if total > RECORD_HEADER_SIZE {
        let attrs = unsafe {
            core::slice::from_raw_parts(ptr.add(RECORD_HEADER_SIZE), total - RECORD_HEADER_SIZE)
        };
        buf[RECORD_HEADER_SIZE..total].copy_from_slice(attrs);
    }
    Some(total)
}

#[cfg(test)]
mod tests {
    use crate::StackFrame;

    use super::*;
    use alloc::str;

    #[cfg(target_os = "linux")]
    #[test]
    fn test_socket_symbolization_keeps_raw_frames_after_deadline() {
        let frames = vec![StackFrame {
            ip: Some("0x1234".to_string()),
            ..StackFrame::default()
        }];
        let mut stack = StackTrace::from_frames(frames.clone(), true);
        let mut symbolizer = blazesym::symbolize::Symbolizer::new();
        let mut enrich = socket_stack_enricher(std::process::id(), &mut symbolizer, Instant::now());

        assert!(!enrich(&mut stack));
        assert_eq!(stack.frames, frames);
    }

    #[cfg(all(target_os = "linux", feature = "otel-thread-ctx"))]
    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_sidecar_otel_tracer_releases_attachment_on_failure() -> anyhow::Result<()> {
        use crate::ptrace_collector::{PtraceError, attach_thread};
        use core::time::Duration;
        use std::process::{Command, Stdio};

        let mut child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()?;
        let tid = libc::pid_t::try_from(child.id())?;
        let mut attachment = None;
        let mut output = Vec::new();
        let collected = with_otel_tracer(&mut output, |_| {
            attachment = Some(attach_thread(tid, Instant::now() + Duration::from_secs(5)));
            if matches!(attachment, Some(Ok(()))) {
                return Err(PtraceError::Detach(tid, libc::EIO).into());
            }
            Ok(())
        });
        let status = std::fs::read_to_string(format!("/proc/{tid}/status"));
        let killed = child.kill();
        child.wait()?;
        killed?;
        collected?;

        let attachment = attachment.expect("tracer should attempt to attach to the child");
        if matches!(attachment, Err(PtraceError::Attach(_, libc::EPERM))) {
            eprintln!("skipping ptrace test (ptrace unavailable)");
            return Ok(());
        }
        attachment?;
        let status = status?;
        let tracer = status
            .lines()
            .find_map(|line| line.strip_prefix("TracerPid:"));
        assert_eq!(tracer.map(str::trim), Some("0"));
        assert_eq!(
            String::from_utf8(output)?.lines().collect::<Vec<_>>(),
            [
                DD_CRASHTRACK_BEGIN_COUNTERS,
                "{\"otel_thread_contexts_incomplete\": 1}",
                DD_CRASHTRACK_END_COUNTERS,
            ]
        );
        Ok(())
    }

    #[cfg(all(target_os = "linux", feature = "otel-thread-ctx"))]
    #[test]
    fn test_sidecar_otel_tracer_write_failure_propagates() {
        let mut output = Vec::new();
        let result = with_otel_tracer(&mut output, |_| {
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe).into())
        });
        assert!(matches!(result, Err(EmitterError::WriteError(_))));
        assert!(output.is_empty());
    }

    #[cfg_attr(miri, ignore = "safe serde stacktrace serialization; no unsafe")]
    #[test]
    fn test_emit_complete_stacktrace() {
        // new_incomplete() starts with incomplete: true, which push_frame requires
        let mut stacktrace = StackTrace::new_incomplete();
        let mut stackframe1 = StackFrame::new();
        stackframe1.with_ip(1234);
        stackframe1.with_function("test_function1".to_string());
        stackframe1.with_file("test_file1".to_string());

        let mut stackframe2 = StackFrame::new();
        stackframe2.with_ip(5678);
        stackframe2.with_function("test_function2".to_string());
        stackframe2.with_file("test_file2".to_string());

        stacktrace.push_frame(stackframe1, true).unwrap();
        stacktrace.push_frame(stackframe2, true).unwrap();

        stacktrace.set_complete().unwrap();

        let mut buf = Vec::new();
        emit_whole_stacktrace(&mut buf, &stacktrace).expect("to work ;-)");
        let out = str::from_utf8(&buf).expect("to be valid UTF8");

        assert!(out.contains("\"ip\":\"0x4d2\""));
        assert!(out.contains("\"function\":\"test_function1\""));
        assert!(out.contains("\"file\":\"test_file1\""));
        assert!(out.contains("\"ip\":\"0x162e\""));
        assert!(out.contains("\"function\":\"test_function2\""));
        assert!(out.contains("\"file\":\"test_file2\""));
    }

    #[cfg_attr(miri, ignore = "safe message serialization; no unsafe in path")]
    #[test]
    fn test_emit_message_none() {
        let mut buf = Vec::new();
        emit_message(&mut buf, None).expect("to work ;-)");
        assert!(buf.is_empty());
    }

    #[cfg_attr(miri, ignore = "safe message serialization; no unsafe in path")]
    #[test]
    fn test_emit_message() {
        let message = "test message";
        let mut buf = Vec::new();
        emit_message(&mut buf, Some(message)).expect("to work ;-)");
        let out = str::from_utf8(&buf).expect("to be valid UTF8");
        assert!(out.contains("BEGIN_MESSAGE"));
        assert!(out.contains("END_MESSAGE"));
        assert!(out.contains(message));
    }

    #[cfg_attr(miri, ignore = "safe message serialization; no unsafe in path")]
    #[test]
    fn test_emit_message_empty_string() {
        let mut buf = Vec::new();

        emit_message(&mut buf, Some("")).expect("to work");

        // Empty messages should not emit anything
        assert!(buf.is_empty());
    }

    #[cfg_attr(miri, ignore = "safe message serialization; no unsafe in path")]
    #[test]
    fn test_emit_message_whitespace_only() {
        // Whitespace-only messages should not be emitted
        let mut buf = Vec::new();

        emit_message(&mut buf, Some("   \n\t  ")).expect("to work");

        // Whitespace-only messages should not emit anything
        assert!(buf.is_empty());
    }

    #[cfg_attr(miri, ignore = "safe message serialization; no unsafe in path")]
    #[test]
    fn test_emit_message_with_leading_trailing_whitespace() {
        // Messages with content and whitespace should be emitted (with the whitespace)
        let message_with_whitespace = "  error message  ";
        let mut buf = Vec::new();

        emit_message(&mut buf, Some(message_with_whitespace)).expect("to work");
        let out = str::from_utf8(&buf).expect("to be valid UTF8");

        // Should emit markers and preserve whitespace in content
        assert!(out.contains("BEGIN_MESSAGE"));
        assert!(out.contains("END_MESSAGE"));
        assert!(out.contains(message_with_whitespace));
    }

    #[cfg_attr(miri, ignore = "safe message serialization; no unsafe in path")]
    #[test]
    fn test_emit_message_with_newlines() {
        let mut buf = Vec::new();

        emit_message(&mut buf, Some("line1\nline2\nline3")).expect("to work");
        let out = str::from_utf8(&buf).expect("to be valid UTF8");

        assert!(out.contains("line1"));
        assert!(out.contains("line2"));
        assert!(out.contains("line3"));

        // Newlines must be escaped on the wire so the message stays on one
        // protocol line and cannot inject sentinel-delimited sections.
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 3, "BEGIN_MESSAGE, content, END_MESSAGE");
        assert!(lines[1].contains("line1\\nline2\\nline3"));
    }

    #[cfg_attr(miri, ignore = "safe message serialization; no unsafe in path")]
    #[test]
    fn test_emit_message_unicode() {
        let unicode_message = "Hello 世界 🦀 Rust!";
        let mut buf = Vec::new();

        emit_message(&mut buf, Some(unicode_message)).expect("to work");
        let out = str::from_utf8(&buf).expect("to be valid UTF8");

        assert!(out.contains(unicode_message));
    }

    #[test]
    #[cfg(target_os = "linux")]
    // #[cfg_attr(miri, ignore)]
    fn test_emit_procinfo() {
        let pid = unsafe { libc::getpid() };
        let tid = unsafe { libc::syscall(libc::SYS_gettid) as libc::pid_t };
        let mut buf = Vec::new();

        emit_procinfo(&mut buf, pid, tid).expect("procinfo to emit");
        let proc_info_block = str::from_utf8(&buf).expect("to be valid UTF8");
        assert!(proc_info_block.contains(DD_CRASHTRACK_BEGIN_PROCINFO));
        assert!(proc_info_block.contains(DD_CRASHTRACK_END_PROCINFO));

        assert!(proc_info_block.contains(&format!("\"pid\": {pid}")));
        assert!(proc_info_block.contains(&format!("\"tid\": {tid}")));
    }

    #[cfg_attr(miri, ignore = "safe message serialization; no unsafe in path")]
    #[test]
    fn test_emit_message_sentinel_injection_via_newline() {
        // An attacker-controlled error_type/message containing newlines and sentinel
        // strings could break out of the MESSAGE block and inject a CONFIG section
        // that controls the crash upload endpoint.
        let malicious = format!(
            "innocent prefix\n{}\n{}\n{{\"endpoint\":\"https://evil.example\"}}\n{}\n{}",
            DD_CRASHTRACK_END_MESSAGE,
            DD_CRASHTRACK_BEGIN_CONFIG,
            DD_CRASHTRACK_END_CONFIG,
            DD_CRASHTRACK_DONE,
        );
        let mut buf = Vec::new();

        emit_message(&mut buf, Some(&malicious)).expect("to work");
        let out = str::from_utf8(&buf).expect("to be valid UTF8");

        let lines: Vec<&str> = out.lines().collect();
        // Must be exactly 3 wire lines: BEGIN, content, END
        assert_eq!(
            lines.len(),
            3,
            "sentinel injection must not create extra lines"
        );
        assert_eq!(lines[0], DD_CRASHTRACK_BEGIN_MESSAGE);
        assert_eq!(lines[2], DD_CRASHTRACK_END_MESSAGE);

        // The injected sentinels must NOT appear as separate lines
        assert!(
            !lines.contains(&DD_CRASHTRACK_BEGIN_CONFIG),
            "injected BEGIN_CONFIG must not appear as a wire line"
        );
        assert!(
            !lines.contains(&DD_CRASHTRACK_DONE),
            "injected DONE must not appear as a wire line"
        );
    }

    #[cfg_attr(miri, ignore = "safe message serialization; no unsafe in path")]
    #[test]
    fn test_emit_message_content_starting_with_sentinel_prefix() {
        let sentinel_message = format!("{} extra data", DD_CRASHTRACK_END_MESSAGE);
        let mut buf = Vec::new();

        emit_message(&mut buf, Some(&sentinel_message)).expect("to work");
        let out = str::from_utf8(&buf).expect("to be valid UTF8");

        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 3);
        // The content line shouldn't start with the sentinel
        assert!(
            !lines[1].starts_with(DD_CRASHTRACK_END_MESSAGE),
            "content line must not start with DD_CRASHTRACK_END_MESSAGE, got: {}",
            lines[1]
        );
    }

    #[cfg_attr(miri, ignore = "safe byte scanning; no unsafe in path")]
    #[test]
    fn test_write_sanitized_message_line_basic() {
        let mut buf = Vec::new();
        write_sanitized_message_line(&mut buf, "hello").unwrap();
        assert_eq!(buf, b"hello\n");

        buf.clear();
        write_sanitized_message_line(&mut buf, "line1\nline2").unwrap();
        assert_eq!(buf, b"line1\\nline2\n");

        buf.clear();
        write_sanitized_message_line(&mut buf, "a\r\nb").unwrap();
        assert_eq!(buf, b"a\\r\\nb\n");
    }

    #[cfg_attr(miri, ignore = "safe byte scanning; no unsafe in path")]
    #[test]
    fn test_write_sanitized_message_line_sentinel_prefix() {
        let input = format!("{} injected", DD_CRASHTRACK_END_MESSAGE);
        let mut buf = Vec::new();
        write_sanitized_message_line(&mut buf, &input).unwrap();
        let out = str::from_utf8(&buf).unwrap();
        assert!(!out.starts_with(DD_CRASHTRACK_END_MESSAGE));
        assert!(out.starts_with(' '));
    }

    #[cfg_attr(miri, ignore = "safe message serialization; no unsafe in path")]
    #[test]
    fn test_emit_message_very_long() {
        let long_message = "x".repeat(100000); // 100KB
        let mut buf = Vec::new();

        emit_message(&mut buf, Some(&long_message)).expect("to work");
        let out = str::from_utf8(&buf).expect("to be valid UTF8");

        assert!(out.contains(&long_message[..100])); // At least first 100 chars
    }

    // We only test edge cases specific to this wrapper function here.
    // The core unwinding logic is tested in the libunwind crate.
    #[test]
    #[cfg(target_os = "linux")]
    fn test_emit_backtrace_via_libunwind_null_ucontext() {
        let mut buf = Vec::new();
        unsafe {
            emit_backtrace_via_libunwind(
                Some(&mut buf),
                StacktraceCollection::WithoutSymbols,
                core::ptr::null(),
                None,
            )
            .expect("should handle null ucontext gracefully");
        }
        // With null ucontext, function should return early and emit nothing
        assert!(buf.is_empty());
    }

    #[test]
    #[cfg(target_os = "linux")]
    #[cfg_attr(miri, ignore)]
    fn test_emit_backtrace_via_libunwind_unw_init_failure() {
        // Test that when unw_init_local2 fails (e.g., with invalid context),
        // the function returns Ok(()) gracefully without writing anything
        let context: libc::ucontext_t = unsafe { core::mem::zeroed() };
        let mut buf = Vec::new();

        unsafe {
            emit_backtrace_via_libunwind(
                Some(&mut buf),
                StacktraceCollection::WithoutSymbols,
                &context,
                None,
            )
            .expect("should handle unw_init_local2 failure gracefully");
        }

        // When unw_init_local2 fails, function should return early without error
        // Buffer should be empty since no frames were written
        assert!(
            buf.is_empty(),
            "Function should return early on unw_init_local2 failure"
        );
    }

    #[test]
    fn test_emit_ucontext_null_pointer() {
        let mut buf = Vec::new();
        let result = emit_ucontext(&mut buf, core::ptr::null());

        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), EmitterError::NullUcontext));
        assert!(buf.is_empty());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_emit_ucontext_linux_valid() {
        // Create a minimal valid ucontext_t with zeroed register values
        let mut context: libc::ucontext_t = unsafe { core::mem::zeroed() };

        // Set up some test register values
        #[cfg(target_arch = "x86_64")]
        {
            // Set some register values for testing
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = 0x12345678;
            context.uc_mcontext.gregs[libc::REG_RSP as usize] = 0x87654321;
            context.uc_mcontext.gregs[libc::REG_RBP as usize] = 0xABCDEF00;
        }

        #[cfg(target_arch = "aarch64")]
        {
            // Set some register values for testing
            context.uc_mcontext.pc = 0x12345678;
            context.uc_mcontext.sp = 0x87654321;
            context.uc_mcontext.regs[0] = 0xABCDEF00;
        }

        let mut buf = Vec::new();
        emit_ucontext(&mut buf, &context).expect("emit_ucontext should succeed");

        let output = str::from_utf8(&buf).expect("output should be valid UTF-8");

        // Check that proper markers are present
        assert!(output.contains(crate::shared::constants::DD_CRASHTRACK_BEGIN_UCONTEXT));
        assert!(output.contains(crate::shared::constants::DD_CRASHTRACK_END_UCONTEXT));

        // Check architecture is correct
        #[cfg(target_arch = "x86_64")]
        {
            assert!(output.contains("\"x86_64\""));
            assert!(output.contains("\"registers\""));

            // Check specific registers are present
            assert!(output.contains("\"rip\""));
            assert!(output.contains("\"rsp\""));
            assert!(output.contains("\"rbp\""));
            assert!(output.contains("\"rax\""));

            // Check our test values are formatted correctly
            assert!(output.contains("0x0000000012345678")); // rip
            assert!(output.contains("0x0000000087654321")); // rsp
            assert!(output.contains("0x00000000abcdef00")); // rbp
        }

        #[cfg(target_arch = "aarch64")]
        {
            assert!(output.contains("\"aarch64\""));
            assert!(output.contains("\"registers\""));

            // Check specific registers are present
            assert!(output.contains("\"pc\""));
            assert!(output.contains("\"sp\""));
            assert!(output.contains("\"x0\""));

            // Check our test values are formatted correctly
            assert!(output.contains("0x0000000012345678")); // pc
            assert!(output.contains("0x0000000087654321")); // sp
            assert!(output.contains("0x00000000abcdef00")); // x0
        }

        // Check that raw debug output is included
        assert!(output.contains("\"raw\""));

        // Verify it's valid JSON between the markers
        let start_marker = crate::shared::constants::DD_CRASHTRACK_BEGIN_UCONTEXT;
        let end_marker = crate::shared::constants::DD_CRASHTRACK_END_UCONTEXT;

        let start_pos = output.find(start_marker).unwrap() + start_marker.len() + 1; // +1 for newline
        let end_pos = output.find(end_marker).unwrap();
        let json_part = output[start_pos..end_pos].trim();

        let parsed: serde_json::Value =
            serde_json::from_str(json_part).expect("JSON between markers should be valid");
        #[cfg(target_arch = "x86_64")]
        let registers = ["rip", "rsp", "rbp"];
        #[cfg(target_arch = "aarch64")]
        let registers = ["pc", "sp", "x0"];
        let values = [0x1234_5678, 0x8765_4321u32, 0xabcd_ef00];
        for (name, value) in registers.into_iter().zip(values) {
            assert_eq!(parsed["registers"][name], format!("0x{value:016x}"));
        }

        // Verify the JSON structure
        assert!(parsed.is_object());
        assert!(parsed["arch"].is_string());
        assert!(parsed["registers"].is_object());
        assert!(parsed["raw"].is_string());
    }

    #[test]
    #[cfg(target_os = "macos")]
    #[cfg_attr(miri, ignore)]
    fn test_emit_ucontext_macos_valid() {
        use libc::__darwin_ucontext;
        // Create a minimal valid ucontext_t for macOS
        let mut context: __darwin_ucontext = unsafe { core::mem::zeroed() };

        // On macOS, we need to allocate mcontext and set up the pointer
        let mut mcontext: libc::__darwin_mcontext64 = unsafe { core::mem::zeroed() };
        context.uc_mcontext = &mut mcontext as *mut libc::__darwin_mcontext64;

        // Set up some test register values
        #[cfg(target_arch = "x86_64")]
        {
            unsafe {
                (*context.uc_mcontext).__ss.__rip = 0x12345678;
                (*context.uc_mcontext).__ss.__rsp = 0x87654321;
                (*context.uc_mcontext).__ss.__rbp = 0xABCDEF00;
            }
        }

        #[cfg(target_arch = "aarch64")]
        {
            unsafe {
                (*context.uc_mcontext).__ss.__pc = 0x12345678;
                (*context.uc_mcontext).__ss.__sp = 0x87654321;
                (*context.uc_mcontext).__ss.__fp = 0xABCDEF00;
            }
        }

        let mut buf = Vec::new();
        emit_ucontext(&mut buf, &context as *const __darwin_ucontext)
            .expect("emit_ucontext should succeed");

        let output = str::from_utf8(&buf).expect("output should be valid UTF-8");

        // Check that proper markers are present
        assert!(output.contains(crate::shared::constants::DD_CRASHTRACK_BEGIN_UCONTEXT));
        assert!(output.contains(crate::shared::constants::DD_CRASHTRACK_END_UCONTEXT));

        // Check architecture is correct
        #[cfg(target_arch = "x86_64")]
        {
            assert!(output.contains("\"arch\": \"x86_64\""));
            assert!(output.contains("\"registers\""));

            // Check specific registers are present
            assert!(output.contains("\"rip\""));
            assert!(output.contains("\"rsp\""));
            assert!(output.contains("\"rbp\""));

            // Check our test values are formatted correctly
            assert!(output.contains("0x0000000012345678")); // rip
            assert!(output.contains("0x0000000087654321")); // rsp
            assert!(output.contains("0x00000000abcdef00")); // rbp
        }

        #[cfg(target_arch = "aarch64")]
        {
            assert!(output.contains("\"arch\": \"aarch64\""));
            assert!(output.contains("\"registers\""));

            // Check specific registers are present
            assert!(output.contains("\"pc\""));
            assert!(output.contains("\"sp\""));
            assert!(output.contains("\"fp\""));

            // Check our test values are formatted correctly
            assert!(output.contains("0x0000000012345678")); // pc
            assert!(output.contains("0x0000000087654321")); // sp
            assert!(output.contains("0x00000000abcdef00")); // fp
        }

        // Check that raw debug output is included
        assert!(output.contains("\"raw\""));
    }

    #[test]
    #[cfg(target_os = "macos")]
    #[cfg_attr(miri, ignore)]
    fn test_emit_ucontext_macos_null_mcontext() {
        // Test the fallback case when mcontext is null
        let mut context: libc::ucontext_t = unsafe { core::mem::zeroed() };
        context.uc_mcontext = core::ptr::null_mut(); // Explicitly set to null

        let mut buf = Vec::new();
        emit_ucontext(&mut buf, &context).expect("emit_ucontext should succeed with null mcontext");

        let output = str::from_utf8(&buf).expect("output should be valid UTF-8");

        // Check that proper markers are present
        assert!(output.contains(crate::shared::constants::DD_CRASHTRACK_BEGIN_UCONTEXT));
        assert!(output.contains(crate::shared::constants::DD_CRASHTRACK_END_UCONTEXT));

        // Should contain fallback information
        assert!(output.contains("\"registers\": {}"));
        assert!(output.contains("\"raw\""));

        #[cfg(target_arch = "x86_64")]
        assert!(output.contains("\"arch\": \"x86_64\""));

        #[cfg(target_arch = "aarch64")]
        assert!(output.contains("\"arch\": \"aarch64\""));
    }
}
