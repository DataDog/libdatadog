// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use super::crash_writer::CrashWriter;
use super::signal_safe::MonotonicInstant;
use crate::collector::additional_tags::consume_and_emit_additional_tags;
use crate::collector::counters::emit_counters;
use crate::collector::spans::{emit_spans, emit_traces};
#[cfg(all(target_os = "linux", feature = "std"))]
use crate::crash_info::{ThreadData, Ucontext};
use crate::runtime_callback::{
    CallbackData, get_registered_callback, invoke_runtime_callback_with_writer,
    is_runtime_callback_registered,
};
use crate::shared::constants::*;
use crate::{
    CrashtrackerConfiguration, ErrorKind, SignalNames, StackTrace, StacktraceCollection,
    translate_si_code,
};
use libc::{siginfo_t, ucontext_t};
use thiserror::Error;

#[cfg(target_arch = "x86_64")]
const TARGET_ARCH: &str = "x86_64";
#[cfg(target_arch = "aarch64")]
const TARGET_ARCH: &str = "aarch64";

#[derive(Debug, Error)]
pub enum EmitterError {
    #[error("Write formatting error")]
    FmtError(#[from] core::fmt::Error),
    #[error("Failed to open file")]
    FileOpenFailed,
    #[error("Null pointer provided for ucontext")]
    NullUcontext,
    #[error("Null pointer provided for siginfo")]
    NullSiginfo,
    #[error("Counter error: {0}")]
    CounterError(#[from] crate::collector::counters::CounterError),
    #[error("Atomic set error: {0}")]
    AtomicSetError(#[from] crate::collector::atomic_set::AtomicSetError),
    #[error("Serialization error: {0}")]
    SerializationError(#[from] super::fmt_serializer::FmtSerError),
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
    pipe: &mut (impl CrashWriter + Send),
    config: &CrashtrackerConfiguration,
    config_str: &str,
    metadata_string: &str,
    message: Option<&str>,
    crash: CrashKindData,
    ppid: i32,
    crashing_tid: libc::pid_t,
    #[cfg_attr(
        not(all(target_os = "linux", feature = "std")),
        allow(unused_variables)
    )]
    threads_deadline: MonotonicInstant,
    #[cfg_attr(
        not(all(target_os = "linux", feature = "std")),
        allow(unused_variables)
    )]
    collector_threads: bool,
) -> Result<(), EmitterError> {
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

    #[cfg(all(target_os = "linux", feature = "std"))]
    let mut crashing_context = None;
    #[cfg_attr(
        not(all(target_os = "linux", feature = "std")),
        allow(unused_variables)
    )]
    let supplied_main = match crash {
        CrashKindData::UnixSignal { ucontext, .. } => {
            #[cfg(all(target_os = "linux", feature = "std"))]
            {
                crashing_context = Some(emit_ucontext(pipe, ucontext)?);
            }
            #[cfg(all(target_os = "linux", not(feature = "std")))]
            {
                let _ = emit_ucontext(pipe, ucontext);
            }
            #[cfg(target_os = "macos")]
            emit_ucontext(pipe, ucontext)?;
            if config.resolve_frames() != StacktraceCollection::Disabled {
                // SAFETY: `ucontext` comes from the signal handler and points to
                // valid kernel-saved registers. This is called last so that even
                // if the unwinder crashes, the other crash data has already been
                // written. The crash handler is non-reentrant and single-threaded
                unsafe { emit_backtrace_by_frames(pipe, config.resolve_frames(), ucontext)? };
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
    // Thread collection in the collector child requires std::thread::scope and
    // blazesym. In no_std builds, thread collection is deferred to the receiver.
    #[cfg(all(target_os = "linux", feature = "std"))]
    if collector_threads {
        let _ = emit_threads(
            pipe,
            config,
            ppid,
            crashing_tid,
            crashing_context.as_ref(),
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

    // The collector only does its own otel ptrace pass when it is already doing
    // thread collection (single-pass: TP is captured alongside the stack).
    // When collector_threads is false, the receiver will handle otel collection.
    #[cfg(all(target_os = "linux", feature = "std", feature = "otel-thread-ctx"))]
    if collector_threads && config.collect_otel_thread_contexts() {
        emit_otel_thread_contexts(
            pipe,
            ppid,
            crashing_tid,
            config.max_threads(),
            threads_deadline,
        )?;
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
    w: &mut impl CrashWriter,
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
        emit_backtrace_via_libunwind(w, resolve_frames, ucontext)?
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
    w: &mut impl CrashWriter,
    resolve_frames: StacktraceCollection,
    ucontext: *const ucontext_t,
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
    for _ in 0..MAX_FRAMES {
        let mut ip: UnwWord = 0;
        let mut sp: UnwWord = 0;
        let mut fp: UnwWord = 0;

        // SAFETY: `cursor` was successfully initialized by `unw_init_local2`
        // and is advanced by `unw_step` at the end of each iteration.
        // UNW_REG_IP and UNW_REG_SP are valid libunwind register constants
        if unsafe { unw_get_reg(&mut cursor, UNW_REG_IP, &mut ip) } != 0 || ip == 0 {
            break;
        }
        let _ = unsafe { unw_get_reg(&mut cursor, UNW_REG_SP, &mut sp) };
        let _ = unsafe { unw_get_reg(&mut cursor, UNW_REG_FP, &mut fp) };

        write!(w, "{{\"ip\": \"0x{ip:x}\"")?;
        write!(w, ", \"sp\": \"0x{sp:x}\"")?;
        write!(w, ", \"fp\": \"0x{fp:x}\"")?;

        // SAFETY: Dl_info is a repr(C) struct of pointers and integers;
        // all-zeros (null pointers, zero integers) is a valid representation
        let mut dl_info: libc::Dl_info = unsafe { core::mem::zeroed() };
        // SAFETY: `ip` is a code address obtained from the unwinder.
        // dladdr only reads ld.so internal tables (no allocation, no locks)
        // making it safe to call from a signal handler
        if unsafe { libc::dladdr(ip as *const libc::c_void, &mut dl_info) } != 0 {
            if !dl_info.dli_fbase.is_null() {
                write!(w, ", \"module_base_address\": \"{:?}\"", dl_info.dli_fbase)?;
            }
            if !dl_info.dli_saddr.is_null() {
                write!(w, ", \"symbol_address\": \"{:?}\"", dl_info.dli_saddr)?;
            }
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

        // SAFETY: `cursor` is in a valid state; unw_step advances to the next
        // frame or returns <= 0 when no more frames remain.
        if unsafe { unw_step(&mut cursor) } <= 0 {
            break;
        }
    }

    Ok(())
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
    w: &mut impl CrashWriter,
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
unsafe fn emit_frame_with_dladdr(w: &mut impl CrashWriter, ip: usize) -> Result<(), EmitterError> {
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
fn emit_whole_stacktrace(
    w: &mut impl CrashWriter,
    stacktrace: &StackTrace,
) -> Result<(), EmitterError> {
    writeln!(w, "{DD_CRASHTRACK_BEGIN_WHOLE_STACKTRACE}")?;
    super::crash_writer::write_json(w, stacktrace)?;
    writeln!(w)?;
    writeln!(w, "{DD_CRASHTRACK_END_WHOLE_STACKTRACE}")?;
    w.flush()?;
    Ok(())
}

/// Emit each thread as it finishes so timeouts preserve completed stacks.
///
/// This runs only in the collector child. A scoped thread provides an ordinary stack:
/// DWARF parsing can overflow the alternate signal stack inherited from the parent.
#[cfg(all(target_os = "linux", feature = "std"))]
fn emit_threads<W: CrashWriter + Send>(
    w: &mut W,
    config: &CrashtrackerConfiguration,
    ppid: i32,
    crashing_tid: libc::pid_t,
    crashing_context: Option<&SavedRegisters>,
    supplied_main: Option<StackTrace>,
    deadline: MonotonicInstant,
) -> Result<(), EmitterError> {
    use crate::crash_info::{CachedElfResolvers, ErrorData};
    use crate::ptrace_collector::{
        crash_site_registers, parse_hex_address, stream_thread_contexts, thread_data_from_capture,
    };

    if MonotonicInstant::now() >= deadline {
        return Ok(());
    }

    let outcome = std::thread::scope(|scope| {
        scope
            .spawn(|| -> Result<(bool, usize), EmitterError> {
                let crashing_context = crashing_context.map(|registers| Ucontext {
                    arch: TARGET_ARCH.to_string(),
                    registers: registers
                        .iter()
                        .map(|(name, value)| (name.to_string(), format!("0x{value:016x}")))
                        .collect(),
                    raw: None,
                });
                let crash_site = crashing_context.as_ref().and_then(crash_site_registers);
                // blazesym's types are not Send; create and retain the cache on this thread.
                let normalizer = ErrorData::create_normalizer();
                let src = ErrorData::create_symbolizer_source(ppid as u32);
                let mut symbolizer = blazesym::symbolize::Symbolizer::new();
                let mut elf_resolvers = CachedElfResolvers::new(&mut symbolizer);
                let mut enrich_stack = |stack: &mut StackTrace| {
                    // Failed lookups leave raw addresses and record errors on the frames.
                    let _ =
                        stack.normalize_ips(&normalizer, (ppid as u32).into(), &mut elf_resolvers);
                    let _ = stack.resolve_names(&src, elf_resolvers.symbolizer());
                };

                // Preserve the runtime's exception stack independently of thread collection.
                if let Some(mut stack) = supplied_main {
                    enrich_stack(&mut stack);
                    emit_whole_stacktrace(w, &stack)?;
                }

                let mut unsymbolized = 0usize;
                let mut emit = |tid, captured| -> Result<(), EmitterError> {
                    let mut thread =
                        thread_data_from_capture(ppid, crashing_tid, crash_site, tid, captured);
                    if MonotonicInstant::now() < deadline {
                        enrich_stack(&mut thread.stack);

                        // Replace the primary stack only if trimming reached the faulting frame.
                        let at_crash_site = crash_site.is_some_and(|(ip, _)| {
                            thread
                                .stack
                                .frames
                                .first()
                                .and_then(|frame| frame.ip.as_deref())
                                .and_then(parse_hex_address)
                                == Some(ip)
                        });
                        if thread.crashed && at_crash_site {
                            // Send enrichment before collecting later threads can time out.
                            emit_whole_stacktrace(w, &thread.stack)?;
                        }
                    } else {
                        unsymbolized += 1;
                    }
                    emit_thread(w, &thread)
                };
                let mut write_result = Ok(());
                let std_deadline = deadline.to_std_instant();
                let incomplete = stream_thread_contexts(
                    ppid,
                    crashing_tid,
                    config.max_threads(),
                    std_deadline,
                    crashing_context
                        .as_ref()
                        .filter(|_| config.unwind_from_ucontext()),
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
#[cfg(all(target_os = "linux", feature = "std"))]
fn emit_thread(w: &mut impl CrashWriter, thread: &ThreadData) -> Result<(), EmitterError> {
    writeln!(w, "{DD_CRASHTRACK_BEGIN_THREADS}")?;
    super::crash_writer::write_json(w, thread)?;
    writeln!(w)?;
    writeln!(w, "{DD_CRASHTRACK_END_THREADS}")?;
    w.flush()?;
    Ok(())
}

fn emit_config(w: &mut impl CrashWriter, config_str: &str) -> Result<(), EmitterError> {
    writeln!(w, "{DD_CRASHTRACK_BEGIN_CONFIG}")?;
    writeln!(w, "{config_str}")?;
    writeln!(w, "{DD_CRASHTRACK_END_CONFIG}")?;
    w.flush()?;
    Ok(())
}

fn emit_kind(w: &mut impl CrashWriter, kind: &ErrorKind) -> Result<(), EmitterError> {
    writeln!(w, "{DD_CRASHTRACK_BEGIN_KIND}")?;
    let _ = super::crash_writer::write_json(w, kind);
    writeln!(w)?;
    writeln!(w, "{DD_CRASHTRACK_END_KIND}")?;
    w.flush()?;
    Ok(())
}

fn emit_metadata(w: &mut impl CrashWriter, metadata_str: &str) -> Result<(), EmitterError> {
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
fn write_sanitized_message_line(
    w: &mut impl CrashWriter,
    message: &str,
) -> Result<(), EmitterError> {
    if message.starts_with("DD_CRASHTRACK_") {
        w.write_str(" ")?;
    }
    let bytes = message.as_bytes();
    let mut start = 0;
    for (i, &byte) in bytes.iter().enumerate() {
        let escape: Option<&str> = match byte {
            b'\n' => Some("\\n"),
            b'\r' => Some("\\r"),
            _ => None,
        };
        if let Some(replacement) = escape {
            if start < i {
                // SAFETY: `message` is a &str (valid UTF-8) and we're slicing
                // at ASCII byte boundaries (only \n and \r trigger a split), so
                // the sub-slice is valid UTF-8.
                let chunk = unsafe { core::str::from_utf8_unchecked(&bytes[start..i]) };
                w.write_str(chunk)?;
            }
            w.write_str(replacement)?;
            start = i + 1;
        }
    }
    if start < bytes.len() {
        let chunk = unsafe { core::str::from_utf8_unchecked(&bytes[start..]) };
        w.write_str(chunk)?;
    }
    w.write_str("\n")?;
    Ok(())
}

fn emit_message(w: &mut impl CrashWriter, message: Option<&str>) -> Result<(), EmitterError> {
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

fn emit_procinfo(w: &mut impl CrashWriter, pid: i32, tid: libc::pid_t) -> Result<(), EmitterError> {
    writeln!(w, "{DD_CRASHTRACK_BEGIN_PROCINFO}")?;
    writeln!(w, "{{\"pid\": {pid}, \"tid\": {tid} }}")?;
    writeln!(w, "{DD_CRASHTRACK_END_PROCINFO}")?;
    w.flush()?;
    Ok(())
}

#[cfg(target_os = "linux")]
/// Assumes that the memory layout of the current process (child) is identical to
/// the layout of the target process (parent), which should always be true.
fn emit_proc_self_maps(w: &mut impl CrashWriter) -> Result<(), EmitterError> {
    emit_text_file(w, c"/proc/self/maps", "/proc/self/maps")?;
    Ok(())
}

#[cfg(target_os = "linux")]
type SavedRegisters = [(&'static str, u64); if cfg!(target_arch = "x86_64") { 17 } else { 33 }];

#[cfg(target_os = "linux")]
fn emit_ucontext(
    w: &mut impl CrashWriter,
    ucontext: *const ucontext_t,
) -> Result<SavedRegisters, EmitterError> {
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
    let registers = {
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

    // Keep the basic report allocation-free; thread collection builds its own owned context.
    writeln!(w, "{DD_CRASHTRACK_BEGIN_UCONTEXT}")?;
    write!(w, "{{\"arch\": \"{}\", \"registers\": {{", TARGET_ARCH)?;
    for (i, (name, value)) in registers.iter().enumerate() {
        if i != 0 {
            write!(w, ", ")?;
        }
        write!(w, "\"{name}\": \"0x{value:016x}\"")?;
    }
    writeln!(w, "}}, \"raw\": \"{uc:?}\"}}")?;
    writeln!(w, "{DD_CRASHTRACK_END_UCONTEXT}")?;
    w.flush()?;
    Ok(registers)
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
fn emit_runtime_stack(w: &mut impl CrashWriter) -> Result<(), EmitterError> {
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

fn emit_runtime_stack_by_frames(w: &mut impl CrashWriter) -> Result<(), EmitterError> {
    writeln!(w, "{DD_CRASHTRACK_BEGIN_RUNTIME_STACK_FRAME}")?;
    // SAFETY: The runtime callback was registered during initialization and
    // must be signal-safe per its API contract. The crash handler's
    // non-reentrant model ensures no concurrent invocation.
    unsafe { invoke_runtime_callback_with_writer(w)? };
    writeln!(w, "{DD_CRASHTRACK_END_RUNTIME_STACK_FRAME}")?;
    w.flush()?;
    Ok(())
}

fn emit_runtime_stack_by_stacktrace_string(w: &mut impl CrashWriter) -> Result<(), EmitterError> {
    writeln!(w, "{DD_CRASHTRACK_BEGIN_RUNTIME_STACK_STRING}")?;
    // SAFETY: Same contract as emit_runtime_stack_by_frames — the callback
    // was registered at init time and the crash handler runs non-reentrantly.
    unsafe { invoke_runtime_callback_with_writer(w)? };
    writeln!(w, "{DD_CRASHTRACK_END_RUNTIME_STACK_STRING}")?;
    w.flush()?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn emit_ucontext(
    w: &mut impl CrashWriter,
    ucontext: *const ucontext_t,
) -> Result<(), EmitterError> {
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

fn emit_siginfo(w: &mut impl CrashWriter, sig_info: *const siginfo_t) -> Result<(), EmitterError> {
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
fn emit_text_file(
    w: &mut impl CrashWriter,
    path: &core::ffi::CStr,
    path_display: &str,
) -> Result<(), EmitterError> {
    // SAFETY: open(2) is async-signal-safe.
    // https://man7.org/linux/man-pages/man7/signal-safety.7.html
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDONLY) };
    if fd < 0 {
        return Err(EmitterError::FileOpenFailed);
    }

    // Reading the file into a fixed buffer is signal safe.
    // Doing anything more complicated may involve allocation which is not.
    // So, just read it in, and then immediately push it out to the pipe.
    const BUFFER_LEN: usize = 512;
    let mut buffer = [0u8; BUFFER_LEN];

    writeln!(w, "{DD_CRASHTRACK_BEGIN_FILE} {path_display}")?;

    loop {
        // SAFETY: read(2) is async-signal-safe. `buffer` is valid for
        // `BUFFER_LEN` bytes.
        let read_count =
            unsafe { libc::read(fd, buffer.as_mut_ptr().cast::<libc::c_void>(), BUFFER_LEN) };
        if read_count <= 0 {
            break;
        }
        // /proc files are ASCII-compatible text; write as bytes since the
        // content may not be strictly valid UTF-8 in edge cases.
        w.write_bytes(&buffer[..read_count as usize])?;
    }

    // SAFETY: close(2) is async-signal-safe.
    unsafe { libc::close(fd) };

    writeln!(w, "\n{DD_CRASHTRACK_END_FILE} \"{path_display}\"")?;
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
fn emit_otel_tls_resolution(w: &mut impl CrashWriter) -> Result<(), EmitterError> {
    let Some(resolution) = crate::otel_tls_reader::cached_otel_tls_resolution() else {
        return Ok(());
    };

    writeln!(w, "{DD_CRASHTRACK_BEGIN_OTEL_TLS_RESOLUTION}")?;
    super::crash_writer::write_json(w, resolution)?;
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
#[cfg(all(target_os = "linux", feature = "std", feature = "otel-thread-ctx"))]
fn emit_otel_thread_contexts(
    w: &mut impl CrashWriter,
    ppid: i32,
    crashing_tid: libc::pid_t,
    max_threads: usize,
    deadline: MonotonicInstant,
) -> Result<(), EmitterError> {
    use crate::otel_tls_reader::ProcMemReader;
    use crate::ptrace_collector::{
        attach_thread, detach_thread, enumerate_threads, read_thread_pointer,
    };

    if MonotonicInstant::now() >= deadline {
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

    // Stack workspace reused across threads; only the first `record_len` bytes
    // are valid after each read.
    let mut record_buf = [0u8; 640];
    // Opened lazily after the first ptrace attach, since some kernels require an
    // active ptrace relationship before allowing /proc/<pid>/mem access.
    let mut mem: Option<ProcMemReader> = None;
    let mut processed = 0;

    // attach, resolve TLS, read record, detach, emit.
    let mut try_emit_otel = |tid: libc::pid_t| -> Result<bool, EmitterError> {
        let stop_deadline = (MonotonicInstant::now() + stop_timeout).min(deadline);
        match attach_thread(tid, stop_deadline.to_std_instant()) {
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

    for tid in tids {
        if tid == crashing_tid {
            continue;
        }
        if MonotonicInstant::now() >= deadline || processed >= max_threads {
            break;
        }
        if matches!(try_emit_otel(tid), Ok(true)) {
            processed += 1;
        }
    }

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

        let mut buf = String::new();
        emit_whole_stacktrace(&mut buf, &stacktrace).expect("to work ;-)");

        assert!(buf.contains("\"ip\":\"0x4d2\""));
        assert!(buf.contains("\"function\":\"test_function1\""));
        assert!(buf.contains("\"file\":\"test_file1\""));
        assert!(buf.contains("\"ip\":\"0x162e\""));
        assert!(buf.contains("\"function\":\"test_function2\""));
        assert!(buf.contains("\"file\":\"test_file2\""));
    }

    #[cfg_attr(miri, ignore = "safe message serialization; no unsafe in path")]
    #[test]
    fn test_emit_message_none() {
        let mut buf = String::new();
        emit_message(&mut buf, None).expect("to work ;-)");
        assert!(buf.is_empty());
    }

    #[cfg_attr(miri, ignore = "safe message serialization; no unsafe in path")]
    #[test]
    fn test_emit_message() {
        let message = "test message";
        let mut buf = String::new();
        emit_message(&mut buf, Some(message)).expect("to work ;-)");
        assert!(buf.contains("BEGIN_MESSAGE"));
        assert!(buf.contains("END_MESSAGE"));
        assert!(buf.contains(message));
    }

    #[cfg_attr(miri, ignore = "safe message serialization; no unsafe in path")]
    #[test]
    fn test_emit_message_empty_string() {
        let mut buf = String::new();

        emit_message(&mut buf, Some("")).expect("to work");

        // Empty messages should not emit anything
        assert!(buf.is_empty());
    }

    #[cfg_attr(miri, ignore = "safe message serialization; no unsafe in path")]
    #[test]
    fn test_emit_message_whitespace_only() {
        // Whitespace-only messages should not be emitted
        let mut buf = String::new();

        emit_message(&mut buf, Some("   \n\t  ")).expect("to work");

        // Whitespace-only messages should not emit anything
        assert!(buf.is_empty());
    }

    #[cfg_attr(miri, ignore = "safe message serialization; no unsafe in path")]
    #[test]
    fn test_emit_message_with_leading_trailing_whitespace() {
        // Messages with content and whitespace should be emitted (with the whitespace)
        let message_with_whitespace = "  error message  ";
        let mut buf = String::new();

        emit_message(&mut buf, Some(message_with_whitespace)).expect("to work");

        // Should emit markers and preserve whitespace in content
        assert!(buf.contains("BEGIN_MESSAGE"));
        assert!(buf.contains("END_MESSAGE"));
        assert!(buf.contains(message_with_whitespace));
    }

    #[cfg_attr(miri, ignore = "safe message serialization; no unsafe in path")]
    #[test]
    fn test_emit_message_with_newlines() {
        let mut buf = String::new();

        emit_message(&mut buf, Some("line1\nline2\nline3")).expect("to work");

        assert!(buf.contains("line1"));
        assert!(buf.contains("line2"));
        assert!(buf.contains("line3"));

        // Newlines must be escaped on the wire so the message stays on one
        // protocol line and cannot inject sentinel-delimited sections.
        let lines: Vec<&str> = buf.lines().collect();
        assert_eq!(lines.len(), 3, "BEGIN_MESSAGE, content, END_MESSAGE");
        assert!(lines[1].contains("line1\\nline2\\nline3"));
    }

    #[cfg_attr(miri, ignore = "safe message serialization; no unsafe in path")]
    #[test]
    fn test_emit_message_unicode() {
        let unicode_message = "Hello 世界 🦀 Rust!";
        let mut buf = String::new();

        emit_message(&mut buf, Some(unicode_message)).expect("to work");

        assert!(buf.contains(unicode_message));
    }

    #[test]
    #[cfg(target_os = "linux")]
    // #[cfg_attr(miri, ignore)]
    fn test_emit_procinfo() {
        let pid = unsafe { libc::getpid() };
        let tid = unsafe { libc::syscall(libc::SYS_gettid) as libc::pid_t };
        let mut buf = String::new();

        emit_procinfo(&mut buf, pid, tid).expect("procinfo to emit");
        assert!(buf.contains(DD_CRASHTRACK_BEGIN_PROCINFO));
        assert!(buf.contains(DD_CRASHTRACK_END_PROCINFO));

        assert!(buf.contains(&format!("\"pid\": {pid}")));
        assert!(buf.contains(&format!("\"tid\": {tid}")));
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
        let mut buf = String::new();

        emit_message(&mut buf, Some(&malicious)).expect("to work");

        let lines: Vec<&str> = buf.lines().collect();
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
        let mut buf = String::new();

        emit_message(&mut buf, Some(&sentinel_message)).expect("to work");

        let lines: Vec<&str> = buf.lines().collect();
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
        let mut buf = String::new();
        write_sanitized_message_line(&mut buf, "hello").unwrap();
        assert_eq!(buf, "hello\n");

        buf.clear();
        write_sanitized_message_line(&mut buf, "line1\nline2").unwrap();
        assert_eq!(buf, "line1\\nline2\n");

        buf.clear();
        write_sanitized_message_line(&mut buf, "a\r\nb").unwrap();
        assert_eq!(buf, "a\\r\\nb\n");
    }

    #[cfg_attr(miri, ignore = "safe byte scanning; no unsafe in path")]
    #[test]
    fn test_write_sanitized_message_line_sentinel_prefix() {
        let input = format!("{} injected", DD_CRASHTRACK_END_MESSAGE);
        let mut buf = String::new();
        write_sanitized_message_line(&mut buf, &input).unwrap();
        assert!(!buf.starts_with(DD_CRASHTRACK_END_MESSAGE));
        assert!(buf.starts_with(' '));
    }

    #[cfg_attr(miri, ignore = "safe message serialization; no unsafe in path")]
    #[test]
    fn test_emit_message_very_long() {
        let long_message = "x".repeat(100000); // 100KB
        let mut buf = String::new();

        emit_message(&mut buf, Some(&long_message)).expect("to work");

        assert!(buf.contains(&long_message[..100])); // At least first 100 chars
    }

    // We only test edge cases specific to this wrapper function here.
    // The core unwinding logic is tested in the libunwind crate.
    #[test]
    #[cfg(target_os = "linux")]
    fn test_emit_backtrace_via_libunwind_null_ucontext() {
        let mut buf = String::new();
        unsafe {
            emit_backtrace_via_libunwind(
                &mut buf,
                StacktraceCollection::WithoutSymbols,
                core::ptr::null(),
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
        let mut buf = String::new();

        unsafe {
            emit_backtrace_via_libunwind(&mut buf, StacktraceCollection::WithoutSymbols, &context)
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
        let mut buf = String::new();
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

        let mut buf = String::new();
        let registers = emit_ucontext(&mut buf, &context).expect("emit_ucontext should succeed");

        let output = &buf;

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
        for (name, value) in registers {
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

        let mut buf = String::new();
        emit_ucontext(&mut buf, &context as *const __darwin_ucontext)
            .expect("emit_ucontext should succeed");

        let output = &buf;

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

        let mut buf = String::new();
        emit_ucontext(&mut buf, &context).expect("emit_ucontext should succeed with null mcontext");

        let output = &buf;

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

    // -----------------------------------------------------------------------
    // emit_text_file tests
    // -----------------------------------------------------------------------

    #[cfg(target_os = "linux")]
    #[cfg_attr(miri, ignore = "libc::open/read/close not supported under miri")]
    #[test]
    fn test_emit_text_file_proc_self_maps() {
        let mut buf = String::new();
        emit_text_file(&mut buf, c"/proc/self/maps", "/proc/self/maps")
            .expect("should read /proc/self/maps");

        assert!(buf.contains(DD_CRASHTRACK_BEGIN_FILE));
        assert!(buf.contains(DD_CRASHTRACK_END_FILE));
        assert!(buf.contains("/proc/self/maps"));
        // /proc/self/maps always contains the executable's own mapping
        assert!(!buf.is_empty());
        // Verify the structure: BEGIN line, content, END line
        let begin_pos = buf.find(DD_CRASHTRACK_BEGIN_FILE).unwrap();
        let end_pos = buf.find(DD_CRASHTRACK_END_FILE).unwrap();
        assert!(begin_pos < end_pos);
    }

    #[cfg(target_os = "linux")]
    #[cfg_attr(miri, ignore = "libc::open/read/close not supported under miri")]
    #[test]
    fn test_emit_text_file_nonexistent_returns_error() {
        let mut buf = String::new();
        let result = emit_text_file(
            &mut buf,
            c"/proc/nonexistent_file_12345",
            "nonexistent_file",
        );
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), EmitterError::FileOpenFailed));
        // Buffer should be empty since we failed before writing
        assert!(buf.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[cfg_attr(miri, ignore = "libc::open/read/close not supported under miri")]
    #[test]
    fn test_emit_text_file_empty_file() {
        // /proc/self/status is a valid proc file; use /dev/null as a truly empty file
        let mut buf = String::new();
        emit_text_file(&mut buf, c"/dev/null", "/dev/null").expect("should open /dev/null");

        // Should still have the protocol framing even though file is empty
        assert!(buf.contains(DD_CRASHTRACK_BEGIN_FILE));
        assert!(buf.contains(DD_CRASHTRACK_END_FILE));
        assert!(buf.contains("/dev/null"));
    }

    #[cfg(target_os = "linux")]
    #[cfg_attr(miri, ignore = "libc::open/read/close not supported under miri")]
    #[test]
    fn test_emit_text_file_path_display_in_output() {
        // The path_display argument should appear in both BEGIN and END markers
        let mut buf = String::new();
        emit_text_file(&mut buf, c"/dev/null", "my/custom/display").expect("should work");

        let lines: Vec<&str> = buf.lines().collect();
        // First line should be BEGIN with the display path
        assert!(
            lines[0].contains("my/custom/display"),
            "BEGIN line should contain display path, got: {}",
            lines[0]
        );
        // Last non-empty line should be END with the display path
        let last = lines.iter().rev().find(|l| !l.is_empty()).unwrap();
        assert!(
            last.contains("my/custom/display"),
            "END line should contain display path, got: {last}",
        );
    }

    #[cfg(target_os = "linux")]
    #[cfg_attr(miri, ignore = "libc::open/read/close not supported under miri")]
    #[test]
    fn test_emit_proc_self_maps_wrapper() {
        let mut buf = String::new();
        emit_proc_self_maps(&mut buf).expect("should read /proc/self/maps");

        assert!(buf.contains(DD_CRASHTRACK_BEGIN_FILE));
        assert!(buf.contains(DD_CRASHTRACK_END_FILE));
        assert!(buf.contains("/proc/self/maps"));
    }

    #[cfg(target_os = "linux")]
    #[cfg_attr(miri, ignore = "libc::open/read/close not supported under miri")]
    #[test]
    fn test_emit_text_file_reads_real_content() {
        // /proc/self/status contains known fields like "Name:" and "Pid:"
        let mut buf = String::new();
        emit_text_file(&mut buf, c"/proc/self/status", "/proc/self/status")
            .expect("should read /proc/self/status");

        // Strip the protocol framing and check actual file content
        let begin_marker = format!("{DD_CRASHTRACK_BEGIN_FILE} /proc/self/status");
        let content_start = buf.find(&begin_marker).unwrap() + begin_marker.len() + 1;
        let content_end = buf.find(DD_CRASHTRACK_END_FILE).unwrap();
        let content = &buf[content_start..content_end];

        assert!(
            content.contains("Name:"),
            "should contain Name: field from /proc/self/status"
        );
        assert!(
            content.contains("Pid:"),
            "should contain Pid: field from /proc/self/status"
        );
    }
}
