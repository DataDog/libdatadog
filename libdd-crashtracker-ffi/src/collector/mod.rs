// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0
mod additional_tags;
mod counters;
mod datatypes;
mod spans;

use super::crash_info::Metadata;
pub use additional_tags::*;
pub use counters::*;
pub use datatypes::*;
use function_name::named;
use libdd_crashtracker::{CrashtrackerReceiverConfig, DEFAULT_SYMBOLS, StackTrace};
use libdd_types_ffi::slice::AsBytes;
use libdd_types_ffi::{CharSlice, Handle, Slice, ToInner, VoidResult, wrap_with_void_ffi_result};
pub use spans::*;

#[unsafe(no_mangle)]
#[must_use]
/// Disables the crashtracker.
/// Note that this does not restore the old signal handlers, but rather turns crash-tracking into a
/// no-op, and then chains the old handlers.  This means that handlers registered after the
/// crashtracker will continue to work as expected.
///
/// # Preconditions
///   None
/// # Safety
///   None
/// # Atomicity
///   This function is atomic and idempotent.  Calling it multiple times is allowed.
pub unsafe extern "C" fn ddog_crasht_disable() -> VoidResult {
    libdd_crashtracker::disable();
    VoidResult::Ok
}

#[unsafe(no_mangle)]
#[must_use]
/// Enables the crashtracker, if it had been previously disabled.
/// If crashtracking has not been initialized, this function will have no effect.
///
/// # Preconditions
///   None
/// # Safety
///   None
/// # Atomicity
///   This function is atomic and idempotent.  Calling it multiple times is allowed.
pub unsafe extern "C" fn ddog_crasht_enable() -> VoidResult {
    libdd_crashtracker::enable();
    VoidResult::Ok
}

#[unsafe(no_mangle)]
#[must_use]
#[named]
/// Reinitialize the crash-tracking infrastructure after a fork.
/// This should be one of the first things done after a fork, to minimize the
/// chance that a crash occurs between the fork, and this call.
/// In particular, reset the counters that track the profiler state machine.
/// NOTE: An alternative design would be to have a 1:many sidecar listening on a
/// socket instead of 1:1 receiver listening on a pipe, but the only real
/// advantage would be to have fewer processes in `ps -a`.
///
/// # Preconditions
///   This function assumes that the crash-tracker has previously been
///   initialized.
/// # Safety
///   Crash-tracking functions are not reentrant.
///   No other crash-handler functions should be called concurrently.
/// # Atomicity
///   This function is not atomic. A crash during its execution may lead to
///   unexpected crash-handling behaviour.
pub unsafe extern "C" fn ddog_crasht_update_on_fork(
    config: Config,
    receiver_config: ReceiverConfig,
    metadata: Metadata,
) -> VoidResult {
    wrap_with_void_ffi_result!({
        libdd_crashtracker::on_fork(
            config.try_into()?,
            receiver_config.try_into()?,
            metadata.try_into()?,
        )?;
    })
}

#[unsafe(no_mangle)]
#[must_use]
#[named]
/// Initialize the crash-tracking infrastructure.
///
/// # Preconditions
///   None.
/// # Safety
///   Crash-tracking functions are not reentrant.
///   No other crash-handler functions should be called concurrently.
/// # Atomicity
///   This function is not atomic. A crash during its execution may lead to
///   unexpected crash-handling behaviour.
pub unsafe extern "C" fn ddog_crasht_init(
    config: Config,
    receiver_config: ReceiverConfig,
    metadata: Metadata,
) -> VoidResult {
    wrap_with_void_ffi_result!({
        libdd_crashtracker::init(
            config.try_into()?,
            receiver_config.try_into()?,
            metadata.try_into()?,
        )?;
    })
}

#[unsafe(no_mangle)]
#[must_use]
#[named]
/// Reconfigure the crashtracker and re-enables it.
/// If the crashtracker has not been initialized, this function will have no effect.
///
/// # Preconditions
///   None.
/// # Safety
///   Crash-tracking functions are not reentrant.
///   No other crash-handler functions should be called concurrently.
/// # Atomicity
///   This function is not atomic. A crash during its execution may lead to
///   unexpected crash-handling behaviour.
pub unsafe extern "C" fn ddog_crasht_reconfigure(
    config: Config,
    receiver_config: ReceiverConfig,
    metadata: Metadata,
) -> VoidResult {
    wrap_with_void_ffi_result!({
        libdd_crashtracker::reconfigure(
            config.try_into()?,
            receiver_config.try_into()?,
            metadata.try_into()?,
        )?;
    })
}

#[unsafe(no_mangle)]
#[must_use]
#[named]
/// Initialize the crash-tracking infrastructure without launching the receiver.
///
/// # Preconditions
///   Requires `config` to be given with a `unix_socket_path`, which is normally optional.
/// # Safety
///   Crash-tracking functions are not reentrant.
///   No other crash-handler functions should be called concurrently.
/// # Atomicity
///   This function is not atomic. A crash during its execution may lead to
///   unexpected crash-handling behaviour.
pub unsafe extern "C" fn ddog_crasht_init_without_receiver(
    config: Config,
    metadata: Metadata,
) -> VoidResult {
    wrap_with_void_ffi_result!({
        // If the unix domain socket path is not set, then we throw an error--there's currently no
        // other way to specify communication between an async receiver and a collector, so this
        // isn't a valid configuration.
        anyhow::ensure!(
            !config.optional_unix_socket_filename.is_empty(),
            "config.optional_unix_socket_filename must be set in this configuration"
        );

        // No receiver, use an empty receiver config
        libdd_crashtracker::init(
            config.try_into()?,
            CrashtrackerReceiverConfig::default(),
            metadata.try_into()?,
        )?
    })
}

#[unsafe(no_mangle)]
/// Returns a list of signals suitable for use in a crashtracker config.
pub extern "C" fn ddog_crasht_default_signals() -> Slice<'static, libc::c_int> {
    Slice::new(&DEFAULT_SYMBOLS)
}

#[unsafe(no_mangle)]
#[must_use]
#[named]
/// Report an unhandled exception as a crash event.
///
/// This function sends a crash report for an unhandled exception detected
/// by the runtime. It is intended to be called when the process is in a
/// terminal state due to an unhandled exception.
///
/// # Parameters
/// - `error_type`: Optional type/class of the exception (e.g. "NullPointerException"). Pass empty
///   CharSlice for unknown.
/// - `error_message`: Optional error message. Pass empty CharSlice for no message.
/// - `runtime_stack`: Stack trace from the runtime. Consumed by this call.
///
/// If the crash-tracker has not been initialized, this function is a no-op.
///
/// # Side effects
///   This function disables the signal-based crash handler before performing
///   any work. This means that if the process receives a fatal signal (SIGSEGV)
///   during or after this call, the crashtracker will not produce a
///   second crash report. The previous signal handler (if any) will still be
///   chained.
///
/// # Failure mode
///   If a fatal signal occurs while this function is in progress, the calling
///   process is in an unrecoverable state; the crashtracker cannot report the
///   secondary fault and the caller's own signal handler (if any) will execute
///   in a potentially corrupted context. Callers should treat this function as a
///   terminal operation and exit shortly after it returns.
///
/// # Safety
///   Crash-tracking functions are not reentrant.
///   No other crash-handler functions should be called concurrently.
///   The `runtime_stack` handle must be valid and will be consumed.
pub unsafe extern "C" fn ddog_crasht_report_unhandled_exception(
    error_type: CharSlice,
    error_message: CharSlice,
    mut runtime_stack: *mut Handle<StackTrace>,
) -> VoidResult {
    unsafe {
        wrap_with_void_ffi_result!({
            let error_type_opt = error_type.try_to_string_option()?;
            let error_message_opt = error_message.try_to_string_option()?;
            let stack = *runtime_stack.take()?;

            libdd_crashtracker::report_unhandled_exception(
                error_type_opt.as_deref(),
                error_message_opt.as_deref(),
                stack,
            )?;
        })
    }
}

#[unsafe(no_mangle)]
#[must_use]
#[named]
/// Initialize crash-tracking without installing signal handlers.
///
/// Pre-computes and stores configuration, metadata, and receiver config — the
/// same preparation `ddog_crasht_init()` performs — but does NOT register
/// signal handlers, panic hooks, or the assert interceptor. On Linux with
/// `otel-thread-ctx`, also caches the OTel TLS resolution data.
///
/// After calling this, register your own signal handler and call
/// `ddog_crasht_report_signal_crash()` from it. That function consumes the
/// pre-stored state using only async-signal-safe operations.
///
/// # Preconditions
///   None.
/// # Safety
///   Must NOT be called from a signal handler (it allocates).
///   Crash-tracking functions are not reentrant.
pub unsafe extern "C" fn ddog_crasht_init_without_handlers(
    config: Config,
    receiver_config: ReceiverConfig,
    metadata: Metadata,
) -> VoidResult {
    wrap_with_void_ffi_result!({
        libdd_crashtracker::init_without_handlers(
            config.try_into()?,
            receiver_config.try_into()?,
            metadata.try_into()?,
        )?;
    })
}

#[unsafe(no_mangle)]
#[must_use]
#[named]
/// Report a signal-based crash from an external signal handler.
///
/// Consumes configuration pre-stored by `ddog_crasht_init_without_handlers()`.
/// Performs only async-signal-safe operations: no allocation, no serialization.
///
/// # Preconditions
/// - `ddog_crasht_init_without_handlers()` must have been called first.
/// - `sig_info` must point to a valid `siginfo_t` (must not be null).
/// - `ucontext` must point to a valid `ucontext_t` (must not be null).
///
/// # Safety
/// - Must be called from a signal handler or equivalent crash context.
/// - The caller is responsible for reentrancy protection.
/// - The caller should suppress SIGPIPE and defer SIGCHLD before calling.
pub unsafe extern "C" fn ddog_crasht_report_signal_crash(
    sig_info: *const libc::c_void,
    ucontext: *const libc::c_void,
    message: CharSlice,
) -> VoidResult {
    wrap_with_void_ffi_result!({
        let message_opt = if message.is_empty() {
            None
        } else {
            Some(message.to_utf8_lossy())
        };
        libdd_crashtracker::report_signal_crash(
            sig_info as *const libc::siginfo_t,
            ucontext as *const libc::ucontext_t,
            message_opt.as_deref(),
        )?;
    })
}

#[unsafe(no_mangle)]
/// Register the expected PID of the socket-based crash receiver
///
/// When `collect_all_threads` is enabled and the receiver is reached via a Unix
/// socket, the crash handler will only grant ptrace permission if the socket
/// peer's PID matches this registered value.
///
/// Call this after establishing a trusted connection to the sidecar
///
/// # Safety
///   This function is safe to call from any thread at any time.
pub extern "C" fn ddog_crasht_set_expected_receiver_pid(pid: i32) {
    libdd_crashtracker::set_expected_receiver_pid(pid);
}

#[unsafe(no_mangle)]
/// Returns the currently registered expected receiver PID, or 0 if unset.
pub extern "C" fn ddog_crasht_get_expected_receiver_pid() -> i32 {
    libdd_crashtracker::get_expected_receiver_pid()
}
