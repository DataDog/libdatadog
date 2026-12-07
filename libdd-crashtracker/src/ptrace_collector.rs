// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Collect thread stacks with ptrace and libunwind on Linux.
//!
//! The collector is a child of the crashing process, using its credentials and owning its
//! ptrace stop notifications. Trusted receivers can also collect threads as a fallback.
//! Restricted receivers only consume supplied stacks.
//!
//! Threads share one libunwind address space to reuse its DWARF cache. Each capture records
//! instruction and stack pointers; symbolization happens after the thread is detached.
//!
//! The crashing process grants access with PR_SET_PTRACER and waits for reporting to finish.

#![allow(clippy::std_instead_of_alloc, clippy::std_instead_of_core)]

use std::ptr;
use std::time::{Duration, Instant};

use libdd_libunwind_sys::{
    UNW_REG_IP, UNW_REG_SP, UnwAddrSpace, UnwCursor, UnwWord, UptInfo, unw_get_reg_remote,
    unw_init_remote, unw_step_remote,
};

use crate::crash_info::{StackFrame, StackTrace, ThreadData, Ucontext};

/// Maximum number of stack frames to capture per thread
const MAX_FRAMES: usize = 512;

/// A captured thread context containing a full remote stack trace
pub struct CapturedThreadContext {
    pub stack_trace: StackTrace,
    /// Whether the unwind started from the saved crash registers.
    pub used_saved_context: bool,
}

#[derive(Debug)]
pub enum PtraceError {
    /// Failed to enumerate threads from /proc filesystem
    Enumeration(std::io::Error),
    /// Failed to attach to a thread, or the thread exited before stopping
    Attach(libc::pid_t, i32),
    /// Failed to stop a seized thread
    Stop(libc::pid_t, i32),
    /// Failed to detach from a thread
    Detach(libc::pid_t, i32),
    /// Failed to read or replace the stopped thread's general registers.
    Registers(libc::pid_t, i32),
}

impl std::fmt::Display for PtraceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PtraceError::Enumeration(e) => write!(f, "Failed to enumerate threads: {}", e),
            PtraceError::Attach(tid, errno) => {
                write!(f, "Failed to attach to thread {}: errno {}", tid, errno)
            }
            PtraceError::Stop(tid, errno) => {
                write!(f, "Failed to stop seized thread {}: errno {}", tid, errno)
            }
            PtraceError::Detach(tid, errno) => {
                write!(f, "Failed to detach from thread {}: errno {}", tid, errno)
            }
            PtraceError::Registers(tid, errno) => {
                write!(
                    f,
                    "Failed to access registers for thread {}: errno {}",
                    tid, errno
                )
            }
        }
    }
}

fn parse_register(context: &Ucontext, name: &str) -> Option<u64> {
    parse_hex_address(context.registers.get(name)?)
}

/// Temporarily replace a stopped thread's general registers with the
/// kernel-captured crash context. libunwind's remote API always initializes
/// from the target's current registers; the crashing thread is currently
/// blocked in the crash handler, so seeding it with the saved ucontext is what
/// makes the unwind begin at the actual faulting instruction.
///
/// The original registers are restored before detaching. Only general
/// registers are changed; flags, segment registers, and architecture state not
/// represented by Ucontext retain their stopped-thread values.
fn replace_registers_from_ucontext(
    tid: libc::pid_t,
    context: &Ucontext,
) -> Result<libc::user_regs_struct, PtraceError> {
    let mut registers: libc::user_regs_struct = unsafe { std::mem::zeroed() };
    let mut iov = libc::iovec {
        iov_base: (&mut registers as *mut libc::user_regs_struct).cast(),
        iov_len: std::mem::size_of::<libc::user_regs_struct>(),
    };
    let result = unsafe {
        libc::ptrace(
            libc::PTRACE_GETREGSET,
            tid as libc::c_long,
            libc::NT_PRSTATUS as usize as *mut libc::c_void,
            &mut iov as *mut libc::iovec,
        )
    };
    if result == -1 {
        return Err(PtraceError::Registers(tid, unsafe {
            *libc::__errno_location()
        }));
    }
    let original = registers;

    macro_rules! set_register {
        ($field:ident) => {
            registers.$field = parse_register(context, stringify!($field))
                .ok_or(PtraceError::Registers(tid, libc::EINVAL))?
        };
    }

    #[cfg(target_arch = "x86_64")]
    {
        let expected_arch = "x86_64";
        if context.arch != expected_arch {
            return Err(PtraceError::Registers(tid, libc::EINVAL));
        }
        set_register!(rip);
        set_register!(rsp);
        set_register!(rbp);
        set_register!(rax);
        set_register!(rbx);
        set_register!(rcx);
        set_register!(rdx);
        set_register!(rsi);
        set_register!(rdi);
        set_register!(r8);
        set_register!(r9);
        set_register!(r10);
        set_register!(r11);
        set_register!(r12);
        set_register!(r13);
        set_register!(r14);
        set_register!(r15);
    }

    #[cfg(target_arch = "aarch64")]
    {
        if context.arch != "aarch64" {
            return Err(PtraceError::Registers(tid, libc::EINVAL));
        }
        set_register!(pc);
        set_register!(sp);
        for (index, register) in registers.regs.iter_mut().enumerate() {
            let name = format!("x{index}");
            *register =
                parse_register(context, &name).ok_or(PtraceError::Registers(tid, libc::EINVAL))?;
        }
    }

    set_registers(tid, &mut registers)?;
    Ok(original)
}

fn set_registers(
    tid: libc::pid_t,
    registers: &mut libc::user_regs_struct,
) -> Result<(), PtraceError> {
    let mut iov = libc::iovec {
        iov_base: (registers as *mut libc::user_regs_struct).cast(),
        iov_len: std::mem::size_of::<libc::user_regs_struct>(),
    };
    let result = unsafe {
        libc::ptrace(
            libc::PTRACE_SETREGSET,
            tid as libc::c_long,
            libc::NT_PRSTATUS as usize as *mut libc::c_void,
            &mut iov as *mut libc::iovec,
        )
    };
    if result == -1 {
        Err(PtraceError::Registers(tid, unsafe {
            *libc::__errno_location()
        }))
    } else {
        Ok(())
    }
}

impl std::error::Error for PtraceError {}

/// Enumerate all thread IDs for a given process from /proc/<pid>/task/
pub fn enumerate_threads(pid: libc::pid_t) -> Result<Vec<libc::pid_t>, PtraceError> {
    let task_dir = format!("/proc/{}/task", pid);
    let entries = std::fs::read_dir(&task_dir).map_err(PtraceError::Enumeration)?;

    let mut tids = Vec::new();
    for entry in entries {
        let entry = entry.map_err(PtraceError::Enumeration)?;
        if let Ok(name) = entry.file_name().into_string()
            && let Ok(tid) = name.parse::<libc::pid_t>()
        {
            tids.push(tid);
        }
    }
    Ok(tids)
}

/// Wait for a thread to enter ptrace-stop after `PTRACE_INTERRUPT`, with a deadline.
///
/// Polls with `WNOHANG` in a short sleep loop so that a single slow thread
/// cannot consume the entire remaining collection budget.
fn wait_for_stop(tid: libc::pid_t, deadline: Instant) -> Result<(), PtraceError> {
    const POLL_SLEEP: Duration = Duration::from_millis(2);
    loop {
        let mut status = 0i32;
        // SAFETY: waitpid with WNOHANG | __WALL returns immediately if the thread
        // has not yet stopped. __WALL observes stops on CLONE_THREAD threads
        // regardless of whether the tracer is the thread's parent.
        let ret = unsafe { libc::waitpid(tid, &mut status, libc::__WALL | libc::WNOHANG) };
        if ret == tid {
            if libc::WIFSTOPPED(status) {
                return Ok(());
            }
            // With WCONTINUED omitted, the only other status is a terminal one.
            return Err(PtraceError::Attach(tid, libc::ESRCH));
        } else if ret == 0 {
            // Thread not yet stopped; check deadline before sleeping.
            if Instant::now() >= deadline {
                return Err(PtraceError::Stop(tid, libc::ETIMEDOUT));
            }
            std::thread::sleep(POLL_SLEEP);
        } else {
            // ret == -1: a real error.
            return Err(PtraceError::Stop(tid, unsafe { *libc::__errno_location() }));
        }
    }
}

/// Attach to a thread using PTRACE_SEIZE without stopping it.
///
/// Returns `PtraceError::Attach` on failure.
fn seize_thread(tid: libc::pid_t) -> Result<(), PtraceError> {
    let result = unsafe {
        libc::ptrace(
            libc::PTRACE_SEIZE,
            tid as libc::c_long,
            ptr::null_mut::<libc::c_void>(),
            ptr::null_mut::<libc::c_void>(),
        )
    };
    if result == -1 {
        let errno = unsafe { *libc::__errno_location() };
        return Err(PtraceError::Attach(tid, errno));
    }
    Ok(())
}

/// Attach to a thread using PTRACE_SEIZE + PTRACE_INTERRUPT, then wait for it
/// to enter ptrace-stop state before returning.
///
/// `stop_deadline` bounds how long we poll for the stop event.
///
/// On INTERRUPT failure or stop timeout, returns `PtraceError::Stop` and does
/// NOT call `detach_thread`: the thread isn't in ptrace-stop, so PTRACE_DETACH
/// would fail. The caller is responsible for exiting its thread to release the
/// attachment.
pub(crate) fn attach_thread(tid: libc::pid_t, stop_deadline: Instant) -> Result<(), PtraceError> {
    if Instant::now() >= stop_deadline {
        return Err(PtraceError::Attach(tid, libc::ETIMEDOUT));
    }

    seize_thread(tid)?;

    // PTRACE_INTERRUPT delivers a stop to the seized thread
    let result = unsafe {
        libc::ptrace(
            libc::PTRACE_INTERRUPT,
            tid as libc::c_long,
            ptr::null_mut::<libc::c_void>(),
            ptr::null_mut::<libc::c_void>(),
        )
    };
    if result == -1 {
        let errno = unsafe { *libc::__errno_location() };
        // Don't call detach_thread: thread isn't in ptrace-stop.
        return Err(PtraceError::Stop(tid, errno));
    }

    wait_for_stop(tid, stop_deadline)?;

    // On older kernels, the register state may not be
    // immediately readable after waitpid reports the stop. Spin briefly
    // until PEEKUSER returns a non-zero IP, proving registers are committed.
    //
    // If the deadline expires before we see a non-zero IP, proceed anyway:
    // libunwind uses PTRACE_GETREGSET which may succeed even when PEEKUSER
    // returns zero. If registers are truly uncommitted, unwind_remote_thread
    // will return 0 frames and capture_with_retry will retry without needing
    // a costly detach/re-attach cycle (which can fail with EPERM under CPU
    // pressure because the kernel hasn't fully released the prior ptrace
    // state).
    let _ = wait_for_registers(tid, stop_deadline);

    Ok(())
}

/// Poll the thread's instruction pointer using PTRACE_PEEKUSER until it is
/// non-zero or the deadline expires. On modern kernels this should return on the
/// first iteration; on older ones, it may take a few microseconds.
///
/// Returns `true` if a non-zero IP was observed or the check is not applicable
/// (PTRACE_PEEKUSER unsupported on the architecture), `false` if the
/// deadline expired without reading a valid IP on a platform that supports it.
fn wait_for_registers(tid: libc::pid_t, deadline: Instant) -> bool {
    #[cfg(target_arch = "x86_64")]
    const IP_OFFSET: libc::c_long = 16 * std::mem::size_of::<libc::c_long>() as libc::c_long; // RIP

    #[cfg(target_arch = "aarch64")]
    const IP_OFFSET: libc::c_long = 32 * std::mem::size_of::<libc::c_long>() as libc::c_long; // PC

    const SPIN_SLEEP: Duration = Duration::from_micros(100);

    // First probe: if PTRACE_PEEKUSER returns EIO, the kernel doesn't support it
    // In that case, skip the check. libunwind uses PTRACE_GETREGSET which works
    // regardless, and modern kernels commit register state synchronously on ptrace-stop.
    unsafe { *libc::__errno_location() = 0 };
    let ip = unsafe { libc::ptrace(libc::PTRACE_PEEKUSER, tid as libc::c_long, IP_OFFSET, 0) };
    let errno = unsafe { *libc::__errno_location() };
    if errno == libc::EIO {
        return true;
    }
    if ip != 0 && errno == 0 {
        return true;
    }

    loop {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(SPIN_SLEEP);
        unsafe { *libc::__errno_location() = 0 };
        let ip = unsafe { libc::ptrace(libc::PTRACE_PEEKUSER, tid as libc::c_long, IP_OFFSET, 0) };
        let errno = unsafe { *libc::__errno_location() };
        if errno == libc::EIO {
            return true;
        }
        if ip != 0 && errno == 0 {
            return true;
        }
    }
}

/// Read the thread pointer register from a ptrace-stopped thread.
///
/// On x86_64 this is `fs_base` (from `user_regs_struct`).
/// On aarch64 this is `tpidr_el0` (via `NT_ARM_TLS`).
#[cfg(feature = "otel-thread-ctx")]
pub(crate) fn read_thread_pointer(tid: libc::pid_t) -> Result<u64, PtraceError> {
    #[cfg(target_arch = "x86_64")]
    {
        let mut regs: libc::user_regs_struct = unsafe { core::mem::zeroed() };
        let mut iov = libc::iovec {
            iov_base: (&mut regs as *mut libc::user_regs_struct).cast(),
            iov_len: core::mem::size_of::<libc::user_regs_struct>(),
        };
        let ret = unsafe {
            libc::ptrace(
                libc::PTRACE_GETREGSET,
                tid as libc::c_long,
                libc::NT_PRSTATUS as usize as *mut libc::c_void,
                &mut iov as *mut libc::iovec,
            )
        };
        if ret == -1 {
            return Err(PtraceError::Registers(tid, unsafe {
                *libc::__errno_location()
            }));
        }
        Ok(regs.fs_base)
    }

    #[cfg(target_arch = "aarch64")]
    {
        const NT_ARM_TLS: libc::c_int = 0x401;
        let mut tp: u64 = 0;
        let mut iov = libc::iovec {
            iov_base: (&mut tp as *mut u64).cast(),
            iov_len: core::mem::size_of::<u64>(),
        };
        let ret = unsafe {
            libc::ptrace(
                libc::PTRACE_GETREGSET,
                tid as libc::c_long,
                NT_ARM_TLS as usize as *mut libc::c_void,
                &mut iov as *mut libc::iovec,
            )
        };
        if ret == -1 {
            return Err(PtraceError::Registers(tid, unsafe {
                *libc::__errno_location()
            }));
        }
        Ok(tp)
    }
}

pub(crate) fn detach_thread(tid: libc::pid_t) -> Result<(), PtraceError> {
    // SAFETY: PTRACE_DETACH is valid for a currently-traced thread
    let result = unsafe {
        libc::ptrace(
            libc::PTRACE_DETACH,
            tid as libc::c_long,
            ptr::null_mut::<libc::c_void>(),
            ptr::null_mut::<libc::c_void>(),
        )
    };
    if result == -1 {
        let errno = unsafe { *libc::__errno_location() };
        return Err(PtraceError::Detach(tid, errno));
    }

    // Drain any pending waitpid event so the kernel fully releases the thread.
    // Without this, a rapid re-attach (PTRACE_SEIZE) can fail with EPERM under
    // CPU pressure because the kernel hasn't finished processing the detach.
    unsafe {
        libc::waitpid(tid, ptr::null_mut(), libc::__WALL | libc::WNOHANG);
    }

    Ok(())
}

/// Capture the full stack trace for a stopped thread using libunwind remote unwinding.
///
/// The thread must already be stopped (`attach_thread`) before calling this.
/// The caller is responsible for detaching after this returns.
///
/// `addr_space` is owned by the caller and shared across threads; this function
/// only borrows it.
fn unwind_remote_thread(tid: libc::pid_t, addr_space: &UnwAddrSpace) -> StackTrace {
    // The ptrace unwinding context requires the thread to already be stopped by ptrace.
    // It is released when `upt_info` goes out of scope.
    let Some(upt_info) = UptInfo::new(tid) else {
        return StackTrace::new_incomplete();
    };

    // SAFETY: cursor is zeroed; unw_init_remote seeds it from the thread's registers
    // using ptrace with upt_info as the accessor argument.
    let mut cursor: UnwCursor = unsafe { std::mem::zeroed() };
    let ret = unsafe { unw_init_remote(&mut cursor, addr_space.as_ptr(), upt_info.as_ptr()) };
    if ret != 0 {
        return StackTrace::new_incomplete();
    }

    let mut frames = Vec::new();

    for _ in 0..MAX_FRAMES {
        let mut ip: UnwWord = 0;
        let mut sp: UnwWord = 0;

        // SAFETY: cursor is initialized; unw_get_reg_remote reads from target via ptrace
        if unsafe { unw_get_reg_remote(&mut cursor, UNW_REG_IP, &mut ip) } != 0 || ip == 0 {
            break;
        }
        let _ = unsafe { unw_get_reg_remote(&mut cursor, UNW_REG_SP, &mut sp) };

        // Function names are resolved later by CrashInfo::enrich_callstacks using blazesym.
        // Previously, libunwind supplied an earlier name that blazesym replaced on success
        // and retained only as a fallback on failure. Producing that fallback searched the
        // target's ELF symbols once per frame and could crash the receiver before upload.
        // Prefer unresolved addresses in a complete report to losing the entire report.
        frames.push(StackFrame {
            ip: Some(format!("0x{:x}", ip)),
            sp: Some(format!("0x{:x}", sp)),
            ..StackFrame::new()
        });

        // SAFETY: cursor is valid
        if unsafe { unw_step_remote(&mut cursor) } <= 0 {
            break;
        }
    }

    StackTrace::from_frames(frames, false)
}

/// Attach to a thread, capture its full stack trace using remote libunwind, then detach.
///
/// `addr_space` is a pre-created address space that may be shared across multiple
/// calls (all threads in the same process share binary mappings, so the DWARF
/// cache inside the address space remains valid).
///
/// `stop_deadline` bounds how long we poll for the thread to enter ptrace-stop.
/// `while_stopped` is called after the unwind but before detach, while the
/// thread is still in ptrace-stop.
pub fn capture_thread_context(
    tid: libc::pid_t,
    addr_space: &UnwAddrSpace,
    stop_deadline: Instant,
    initial_context: Option<&Ucontext>,
    while_stopped: &mut dyn FnMut(libc::pid_t),
) -> Result<CapturedThreadContext, PtraceError> {
    attach_thread(tid, stop_deadline)?;

    // A failed seed leaves the thread's registers untouched, so fall back to
    // unwinding from where the thread is stopped rather than losing its stack.
    let mut original_registers =
        initial_context.and_then(|context| replace_registers_from_ucontext(tid, context).ok());
    let used_saved_context = original_registers.is_some();
    let stack_trace = unwind_remote_thread(tid, addr_space);

    while_stopped(tid);

    if let Some(registers) = original_registers.as_mut() {
        // A detach would resume the tracee at the temporary crash registers.
        // Keep it stopped until the receiver exits if restoration fails.
        set_registers(tid, registers)?;
    }

    detach_thread(tid)?;

    Ok(CapturedThreadContext {
        stack_trace,
        used_saved_context,
    })
}

/// Maximum time to wait for a single thread to enter ptrace-stop.
const STOP_TIMEOUT_PER_THREAD: Duration = Duration::from_millis(200);

/// Delay between retry attempts that is used as a base for an exponential back-off starting from
/// this value (10ms, 20ms, 40ms).
const RETRY_BASE_DELAY: Duration = Duration::from_millis(10);

/// Maximum number of retry attempts per thread.
const MAX_RETRIES: u32 = 3;

/// Returns true if err is worth retrying.
///
/// EPERM (Yama denial / missing PR_SET_PTRACER) and ESRCH (thread exited)
/// are permanent for the receiver's lifetime and are not retried.
fn is_transient_ptrace_error(err: &PtraceError) -> bool {
    matches!(err, PtraceError::Attach(_, libc::ETIMEDOUT))
}

/// Attempt to capture a thread context, retrying on transient failures.
///
/// Each attempt gets its own `STOP_TIMEOUT_PER_THREAD` budget (capped at the
/// overall deadline) so that a retry after a timeout-induced failure actually
/// has enough time to succeed. On older kernels (CentOS 7 / kernel 3.10)
/// the first attempt can consume its entire budget waiting for registers to
/// become readable; reusing that exhausted deadline would make the retry a
/// no-op.
///
/// A capture that succeeds but produces zero frames is also retried: on a
/// running thread with a confirmed non-zero IP, empty frames indicates a
/// transient issue.
///
/// Returns:
/// - `Ok(Some(ctx))` — successful capture with frames
/// - `Ok(None)` — thread gone (Attach error) or all retries exhausted
/// - `Err(PtraceError::Stop | Detach)` — propagated to exit the tracer thread
pub(crate) fn capture_with_retry(
    tid: libc::pid_t,
    addr_space: &UnwAddrSpace,
    overall_deadline: Instant,
    initial_context: Option<&Ucontext>,
    while_stopped: &mut dyn FnMut(libc::pid_t),
) -> Result<Option<CapturedThreadContext>, PtraceError> {
    for attempt in 0..=MAX_RETRIES {
        let thread_deadline = (Instant::now() + STOP_TIMEOUT_PER_THREAD).min(overall_deadline);

        match capture_thread_context(
            tid,
            addr_space,
            thread_deadline,
            initial_context,
            while_stopped,
        ) {
            Ok(ctx) if !ctx.stack_trace.frames.is_empty() => return Ok(Some(ctx)),
            Ok(_) => {}                                      // 0 frames -- retry
            Err(ref e) if is_transient_ptrace_error(e) => {} // ETIMEDOUT -- retry
            Err(PtraceError::Attach(..)) => return Ok(None), // thread gone, not retriable
            Err(other) => return Err(other),                 /* stop/detach error, propagate to
                                                               * exit tracer */
        }

        if attempt == MAX_RETRIES {
            break;
        }

        let delay = RETRY_BASE_DELAY * 2u32.saturating_pow(attempt);
        if Instant::now() + delay >= overall_deadline {
            break;
        }
        std::thread::sleep(delay);
    }

    // All attempts produced 0 frames or timed out; return None so the caller
    // records the thread with an incomplete stack rather than frames: [].
    Ok(None)
}

/// Visit the crashing thread first, then other threads up to the cap or deadline.
///
/// The callback owns each capture, or receives None if attachment or unwinding failed.
/// Each stop also has a STOP_TIMEOUT_PER_THREAD limit. Returns true if threads were left
/// unvisited.
///
/// When `skip_crashing_ptrace` is true, the crashing thread is emitted with `None`
/// capture instead of being ptraced. This is used in the collector child where the
/// crashing thread is the parent process's signal handler thread -- ptracing it
/// would deadlock because it is waiting for the collector to finish.
/// `while_stopped` is called for each thread while it is ptrace-stopped,
/// after the stack unwind but before detach.  Use it to read additional
/// per-thread state with consistency guarantees.
#[allow(clippy::too_many_arguments)]
pub(crate) fn stream_thread_contexts<F>(
    parent_pid: libc::pid_t,
    crashing_tid: libc::pid_t,
    max_threads: usize,
    overall_deadline: Instant,
    crashing_context: Option<&Ucontext>,
    skip_crashing_ptrace: bool,
    while_stopped: &mut dyn FnMut(libc::pid_t),
    mut callback: F,
) -> Result<bool, PtraceError>
where
    F: FnMut(libc::pid_t, Option<CapturedThreadContext>),
{
    if Instant::now() >= overall_deadline {
        return Ok(true);
    }

    let tids = enumerate_threads(parent_pid)?;
    let total_eligible = tids.len();
    let mut processed = 0;

    // Create a single address space shared across all threads.  All threads in the
    // same process share the same binary mappings, so the DWARF unwind info that
    // libunwind caches inside the address space is valid for every thread and is
    // reused rather than re-parsed on each iteration.
    let Some(addr_space) = UnwAddrSpace::new() else {
        return Ok(true); // treat as incomplete; nothing was collected
    };

    // Process the crashing thread first so it is never dropped by the cap.
    if crashing_tid != 0 && tids.contains(&crashing_tid) {
        if Instant::now() >= overall_deadline {
            return Ok(true);
        }
        if skip_crashing_ptrace {
            callback(crashing_tid, None);
        } else {
            let context = capture_with_retry(
                crashing_tid,
                &addr_space,
                overall_deadline,
                crashing_context,
                while_stopped,
            )?;
            callback(crashing_tid, context);
        }
        processed += 1;
    }

    for tid in tids {
        if tid == crashing_tid {
            continue;
        }
        if Instant::now() >= overall_deadline || processed >= max_threads {
            break;
        }

        let context = capture_with_retry(tid, &addr_space, overall_deadline, None, while_stopped)?;
        callback(tid, context);
        processed += 1;
    }

    let incomplete = processed < total_eligible;
    Ok(incomplete)
}

/// Add thread metadata and trim handler frames from the crashing thread's stack.
pub(crate) fn thread_data_from_capture(
    parent_pid: libc::pid_t,
    crashing_tid: libc::pid_t,
    crash_site: Option<(u64, u64)>,
    tid: libc::pid_t,
    captured: Option<CapturedThreadContext>,
) -> ThreadData {
    let (name, state) = read_thread_stat(parent_pid, tid);
    let name = name.unwrap_or_else(|| tid.to_string());

    let mut stack = match captured {
        Some(ctx) => ctx.stack_trace,
        None => StackTrace::new_incomplete(),
    };

    let crashed = tid == crashing_tid;
    if crashed && let Some((ip, sp)) = crash_site {
        drop_frames_above_crash_site(&mut stack, ip, sp);
    }

    ThreadData {
        crashed,
        name,
        stack,
        state,
    }
}

/// The instruction and stack pointer the kernel saved when it delivered the fatal
/// signal.
///
/// Returns `None` when the report carries no usable register state: an unhandled
/// exception has no ucontext at all
pub(crate) fn crash_site_registers(ucontext: &Ucontext) -> Option<(u64, u64)> {
    let (ip_name, sp_name) = match ucontext.arch.as_str() {
        "x86_64" => ("rip", "rsp"),
        "aarch64" => ("pc", "sp"),
        _ => return None,
    };
    let ip = parse_hex_address(ucontext.registers.get(ip_name)?)?;
    let sp = parse_hex_address(ucontext.registers.get(sp_name)?)?;
    Some((ip, sp))
}

pub(crate) fn parse_hex_address(value: &str) -> Option<u64> {
    u64::from_str_radix(value.trim_start_matches("0x"), 16).ok()
}
/// Remove handler frames above the faulting frame, if the unwind reached it.
///
/// Match both saved registers: stack-pointer ordering cannot identify the faulting frame
/// when the handler uses an alternate signal stack. Leave an unmatched stack intact.
pub(crate) fn drop_frames_above_crash_site(stack: &mut StackTrace, ip: u64, sp: u64) {
    let is_crash_site = |frame: &StackFrame| {
        frame.ip.as_deref().and_then(parse_hex_address) == Some(ip)
            && frame.sp.as_deref().and_then(parse_hex_address) == Some(sp)
    };

    if let Some(crash_site) = stack.frames.iter().position(is_crash_site) {
        stack.frames.drain(..crash_site);
    }
}
/// Read thread name and state from a single `/proc/{pid}/task/{tid}/stat` file.
///
/// The stat file format is: `pid (comm) state ...`
/// `comm` (the thread name) is enclosed between the first `(` and the last `)`
/// The state character immediately follows the closing `)`.
fn read_thread_stat(pid: i32, tid: i32) -> (Option<String>, Option<String>) {
    let content = match std::fs::read_to_string(format!("/proc/{pid}/task/{tid}/stat")) {
        Ok(c) => c,
        Err(_) => return (None, None),
    };

    let Some(name_start) = content.find('(') else {
        return (None, None);
    };
    let Some(name_end) = content.rfind(')') else {
        return (None, None);
    };

    let name = Some(content[name_start + 1..name_end].to_string());
    let state = content[name_end + 1..]
        .split_whitespace()
        .next()
        .map(|s| s.to_string());

    (name, state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};
    use std::time::Duration;

    fn current_tid() -> libc::pid_t {
        unsafe { libc::syscall(libc::SYS_gettid) as libc::pid_t }
    }

    #[cfg_attr(miri, ignore = "safe std::fs readdir; unsafe ptrace not exercised")]
    #[test]
    fn enumerate_includes_current_thread() {
        let pid = std::process::id() as libc::pid_t;
        let tids = enumerate_threads(pid).expect("enumerate_threads should succeed for self");
        assert!(tids.contains(&pid), "main thread TID {pid} not in {tids:?}");
    }

    #[cfg_attr(miri, ignore = "safe std::fs readdir; unsafe ptrace not exercised")]
    #[test]
    fn enumerate_rejects_nonexistent_pid() {
        // PID 0 is not a real process.
        assert!(enumerate_threads(0).is_err());
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn wait_for_stop_treats_tracee_exit_as_gone() {
        for signaled in [false, true] {
            let mut child = std::process::Command::new("cat")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let tid = libc::pid_t::try_from(child.id()).unwrap();
            let attached = seize_thread(tid);
            if signaled {
                child.kill().unwrap();
            }
            drop(child.stdin.take());

            if let Err(error) = attached {
                child.wait().unwrap();
                if matches!(error, PtraceError::Attach(_, libc::EPERM)) {
                    eprintln!("skipping ptrace test (ptrace unavailable): {error}");
                    return;
                }
                panic!("{error}");
            }

            let result = wait_for_stop(tid, Instant::now() + Duration::from_secs(5));
            let error = child
                .wait()
                .expect_err("wait_for_stop should reap the child");
            assert_eq!(error.raw_os_error(), Some(libc::ECHILD));
            assert!(
                matches!(result, Err(PtraceError::Attach(exited_tid, libc::ESRCH)) if exited_tid == tid),
                "expected exited tracee {tid}, got {result:?}"
            );
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn enumerate_discovers_spawned_thread() {
        let barrier = Arc::new(Barrier::new(2));
        let b = Arc::clone(&barrier);
        let (tx, rx) = std::sync::mpsc::channel();

        let handle = std::thread::spawn(move || {
            tx.send(current_tid()).unwrap();

            b.wait();
        });

        let spawned_tid = rx.recv().unwrap();
        let pid = std::process::id() as libc::pid_t;
        let tids = enumerate_threads(pid).expect("enumerate_threads should succeed");

        assert!(
            tids.contains(&spawned_tid),
            "spawned TID {spawned_tid} should appear in {tids:?}"
        );

        barrier.wait();
        handle.join().unwrap();
    }

    /// A stopped thread should produce at least one frame (the IP at ptrace-stop).
    #[test]
    #[cfg_attr(miri, ignore)]
    fn capture_context_produces_frames() {
        let barrier = Arc::new(Barrier::new(2));
        let b = Arc::clone(&barrier);
        let (tx, rx) = std::sync::mpsc::channel();

        let handle = std::thread::spawn(move || {
            tx.send(current_tid()).unwrap();
            b.wait();
        });

        let tid = rx.recv().unwrap();

        let Some(addr_space) = UnwAddrSpace::new() else {
            eprintln!("skipping ptrace test (UnwAddrSpace::new failed)");
            barrier.wait();
            handle.join().unwrap();
            return;
        };
        match capture_thread_context(
            tid,
            &addr_space,
            Instant::now() + Duration::from_secs(5),
            None,
            &mut |_| {},
        ) {
            Err(e) => eprintln!("skipping ptrace test (ptrace unavailable): {e}"),
            Ok(ctx) => assert!(
                !ctx.stack_trace.frames.is_empty(),
                "expected at least one frame from a running thread"
            ),
        }

        barrier.wait();
        handle.join().unwrap();
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn stream_respects_max_threads_limit() {
        // Spawn 3 extra threads so there are definitely more than 2 to iterate.
        let barrier = Arc::new(Barrier::new(4));
        let mut handles = Vec::new();
        for _ in 0..3 {
            let b = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                b.wait();
            }));
        }
        barrier.wait();

        let mut collected = 0usize;
        let _ = stream_thread_contexts(
            std::process::id() as libc::pid_t,
            current_tid(),
            2,
            Instant::now() + Duration::from_secs(5),
            None,
            false,
            &mut |_| {},
            |_tid, _ctx| collected += 1,
        );

        // max_threads=2 but crashing_tid is always included, so up to 3
        assert!(collected <= 3, "collected {collected}, expected <= 3");
        for h in handles {
            h.join().unwrap();
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn stream_includes_all_threads() {
        let barrier = Arc::new(Barrier::new(2));
        let b: Arc<Barrier> = Arc::clone(&barrier);
        let (tx, rx) = std::sync::mpsc::channel();

        let handle = std::thread::spawn(move || {
            tx.send(current_tid()).unwrap();
            b.wait();
        });

        let worker_tid = rx.recv().unwrap();

        let mut seen_worker = false;
        let mut seen_self = false;
        let self_tid = current_tid();
        let _ = stream_thread_contexts(
            std::process::id() as libc::pid_t,
            self_tid,
            64,
            Instant::now() + Duration::from_secs(5),
            None,
            false,
            &mut |_| {},
            |tid, _ctx| {
                if tid == worker_tid {
                    seen_worker = true;
                }
                if tid == self_tid {
                    seen_self = true;
                }
            },
        );

        assert!(seen_worker, "worker thread should appear in callbacks");
        assert!(seen_self, "current thread should appear in callbacks");

        barrier.wait();
        handle.join().unwrap();
    }
}
