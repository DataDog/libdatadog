// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! FFI bindings for runtime callback registration
//!
//! This module provides C-compatible FFI bindings for registering runtime-specific
//! crash callbacks that can provide stack traces for dynamic languages.
#[cfg(unix)]
use libdd_crashtracker::{
    CallbackError, RuntimeStackFrame as CoreRuntimeStackFrame, RuntimeStacktraceStringCallback,
    get_registered_callback_type_ptr, is_runtime_callback_registered,
    register_runtime_frame_callback, register_runtime_stacktrace_string_callback,
};

use libdd_common_ffi::CharSlice;

/// Result type for runtime callback registration
#[cfg(unix)]
#[repr(C)]
#[derive(Debug, PartialEq, Eq)]
pub enum CallbackResult {
    Ok,
    Error,
}

#[cfg(unix)]
impl From<CallbackError> for CallbackResult {
    fn from(_error: CallbackError) -> Self {
        CallbackResult::Error
    }
}

#[repr(C)]
#[derive(Debug, Clone)]
pub struct RuntimeStackFrame {
    /// Line number in source file (0 if unknown)
    pub line: u32,
    /// Column number in source file (0 if unknown)
    pub column: u32,
    /// Function name (fully qualified if possible)
    pub function: CharSlice<'static>,
    /// Source file name
    pub file: CharSlice<'static>,
    /// Type name (class/module/namespace/etc.)
    pub type_name: CharSlice<'static>,
}

pub type RuntimeStackFrameCallback =
    unsafe extern "C" fn(emit_frame: unsafe extern "C" fn(*const RuntimeStackFrame));

/// Global storage for the FFI callback
#[cfg(unix)]
static mut STORED_FFI_CALLBACK: Option<RuntimeStackFrameCallback> = None;

/// Global storage for the core emit function
#[cfg(unix)]
static mut STORED_CORE_EMIT: Option<unsafe extern "C" fn(&CoreRuntimeStackFrame)> = None;

#[cfg(unix)]
fn convert_ffi_to_core_frame(ffi_frame: &RuntimeStackFrame) -> CoreRuntimeStackFrame<'_> {
    use libdd_common_ffi::slice::AsBytes;

    CoreRuntimeStackFrame {
        line: ffi_frame.line,
        column: ffi_frame.column,
        function: ffi_frame.function.as_bytes(),
        file: ffi_frame.file.as_bytes(),
        type_name: ffi_frame.type_name.as_bytes(),
    }
}

#[cfg(unix)]
unsafe extern "C" fn emit_ffi_frame(ffi_frame_ptr: *const RuntimeStackFrame) {
    unsafe {
        if ffi_frame_ptr.is_null() {
            return;
        }

        if let Some(core_emit) = STORED_CORE_EMIT {
            let ffi_frame = &*ffi_frame_ptr;
            let core_frame = convert_ffi_to_core_frame(ffi_frame);
            core_emit(&core_frame);
        }
    }
}

/// Wrapper function that bridges FFI callback to core callback
#[cfg(unix)]
unsafe extern "C" fn ffi_callback_wrapper(
    emit_core_frame: unsafe extern "C" fn(&CoreRuntimeStackFrame),
) {
    unsafe {
        if let Some(ffi_callback) = STORED_FFI_CALLBACK {
            STORED_CORE_EMIT = Some(emit_core_frame);

            // Call the original FFI callback with our converting emit function
            ffi_callback(emit_ffi_frame);

            STORED_CORE_EMIT = None;
        }
    }
}

/// Register a runtime stack collection callback
///
/// # Arguments
/// - `callback`: The callback function to invoke during crashes
///
/// # Returns
/// - `CallbackResult::Ok` if registration succeeds
/// - `CallbackResult::Error` if registration fails
///
/// # Safety
/// - The callback must be signal-safe
/// - Only one callback can be registered at a time
/// - The callback must be registered once on CrashTracker initialization, before any crash occurs
///
/// # Example Usage from C
/// ```c
/// static void my_runtime_callback(
///     void (*emit_frame)(const ddog_RuntimeStackFrameFFI*),
/// ) {
///     // Collect runtime frames and call emit_frame for each one
///     const char* function_name = "my_function";
///     const char* file_name = "script.rb";
///     ddog_CharSlice type_name = DDOG_CHARSLICE_FROM_CSTR("MyModule.MyClass");
///     ddog_crasht_RuntimeStackFrameFFI frame = {
///         .type_name = type_name,
///         .function = DDOG_CHARSLICE_FROM_CSTR(function_name),
///         .file = DDOG_CHARSLICE_FROM_CSTR(file_name),
///         .line = 42,
///         .column = 10
///     };
///     emit_frame(&frame);
/// }
#[cfg(unix)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_crasht_register_runtime_frame_callback(
    callback: RuntimeStackFrameCallback,
) -> CallbackResult {
    unsafe {
        STORED_FFI_CALLBACK = Some(callback);

        // Register the wrapper with the core crate
        match register_runtime_frame_callback(ffi_callback_wrapper) {
            Ok(()) => CallbackResult::Ok,
            Err(e) => e.into(),
        }
    }
}

/// Register a runtime stacktrace string collection callback
///
/// # Arguments
/// - `callback`: The callback function to invoke during crashes
///
/// # Returns
/// - `CallbackResult::Ok` if registration succeeds (replaces any existing callback)
/// - `CallbackResult::Error` if registration fails
///
/// # Safety
/// - The callback must be signal-safe
/// - Only one callback can be registered at a time (this replaces any existing one)
#[cfg(unix)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_crasht_register_runtime_stacktrace_string_callback(
    callback: RuntimeStacktraceStringCallback,
) -> CallbackResult {
    match register_runtime_stacktrace_string_callback(callback) {
        Ok(()) => CallbackResult::Ok,
        Err(e) => e.into(),
    }
}

/// Returns true if a callback is registered, false otherwise
///
/// # Safety
/// This function is safe to call at any time
#[cfg(unix)]
#[unsafe(no_mangle)]
pub extern "C" fn ddog_crasht_is_runtime_callback_registered() -> bool {
    is_runtime_callback_registered()
}

/// Get the callback type from the currently registered callback context
///
/// # Safety
/// - The returned pointer is valid only while the callback remains registered
/// - The caller should not free the returned pointer
/// - The returned string should be copied if it needs to persist beyond callback lifetime
#[cfg(unix)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_crasht_get_registered_callback_type() -> *const std::ffi::c_char {
    unsafe { get_registered_callback_type_ptr() }
}

#[cfg(unix)]
pub use unix::*;

/// Signal filter API (Unix only).
#[cfg(unix)]
mod unix {
    use super::CallbackResult;
    use core::ffi::c_void;
    pub use libdd_crashtracker::SignalFilterAction;

    /// Signal filter callback, called at the start of the crashtracker signal handler, before
    /// any crash handling state is touched.
    ///
    /// `sig_info` points to a `siginfo_t` and `ucontext` to a `ucontext_t`. They are `void *` so
    /// that this header does not need `<signal.h>`.
    ///
    /// # Safety
    /// It runs in a signal handler: it must be async-signal-safe.
    pub type SignalFilterCallback = unsafe extern "C" fn(
        signum: i32,
        sig_info: *mut c_void,
        ucontext: *mut c_void,
    ) -> SignalFilterAction;

    /// Registers a callback that tells crashtracker, for each crash signal, what to do with it.
    /// It replaces any previous callback.
    ///
    /// The "previous handler" is the signal handler that was installed before crashtracker (for
    /// example the runtime's own `SIGSEGV` handler); crashtracker normally chains to it after the
    /// crash report. The callback returns:
    /// - `REPORT_CRASH`: not recoverable. Normal crash flow: crash report, then chain to the
    ///   previous handler.
    /// - `SKIP_AND_CHAIN`: the previous handler recovers. No crash report, chain to the previous
    ///   handler. Example: CRuby, whose `SIGSEGV` handler turns a stack overflow into a
    ///   `SystemStackError`.
    /// - `HANDLED_RETURN_IMMEDIATELY`: the callback itself recovered, for example by rewriting
    ///   `ucontext`. No crash report, no chaining: the signal handler returns at once and execution
    ///   resumes with the fixed context. Example: V8's `TryHandleWebAssemblyTrapPosix`.
    ///
    /// A skipped signal leaves crashtracker armed for a later crash.
    ///
    /// # Returns
    /// - `CallbackResult::Ok` if registration succeeds
    /// - `CallbackResult::Error` if `callback` is null
    ///
    /// # Safety
    /// The callback must be async-signal-safe, and its code must stay valid while it is
    /// registered.
    #[unsafe(no_mangle)]
    // allow(ffi-panic-boundary): stores a pointer in an atomic, cannot panic.
    pub unsafe extern "C" fn ddog_crasht_register_signal_filter_callback(
        // Same type as `Option<SignalFilterCallback>`, written out so that cbindgen emits a
        // nullable function pointer instead of a tagged union.
        callback: Option<
            unsafe extern "C" fn(
                signum: i32,
                sig_info: *mut c_void,
                ucontext: *mut c_void,
            ) -> SignalFilterAction,
        >,
    ) -> CallbackResult {
        let Some(callback) = callback else {
            return CallbackResult::Error;
        };
        // SAFETY: both types have the same ABI: they only differ by the pointee type of
        // `sig_info`.
        let callback = unsafe {
            core::mem::transmute::<SignalFilterCallback, libdd_crashtracker::SignalFilterCallback>(
                callback,
            )
        };
        match libdd_crashtracker::register_signal_filter_callback(callback) {
            Ok(()) => CallbackResult::Ok,
            Err(e) => e.into(),
        }
    }

    /// Clears the signal filter callback.
    ///
    /// # Safety
    /// A signal handler running on another thread may still call the previous callback, so its
    /// code must stay valid.
    #[unsafe(no_mangle)]
    // allow(ffi-panic-boundary): stores in an atomic, cannot panic.
    pub unsafe extern "C" fn ddog_crasht_clear_signal_filter_callback() -> CallbackResult {
        // SAFETY: same precondition as this function, passed on to the caller.
        unsafe { libdd_crashtracker::clear_signal_filter_callback() };
        CallbackResult::Ok
    }

    /// Returns true if a signal filter callback is registered.
    #[unsafe(no_mangle)]
    // allow(ffi-panic-boundary): reads an atomic, cannot panic.
    pub extern "C" fn ddog_crasht_is_signal_filter_callback_registered() -> bool {
        libdd_crashtracker::is_signal_filter_callback_registered()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use core::ffi::c_void;
    use libdd_crashtracker::clear_runtime_callback;
    use std::sync::Mutex;

    // So we don't have race conditions with global static variable
    // with the global static variable
    static TEST_MUTEX: Mutex<()> = Mutex::new(());

    unsafe extern "C" fn test_frame_callback(
        emit_frame: unsafe extern "C" fn(*const RuntimeStackFrame),
    ) {
        unsafe {
            let function_name = "TestModule.TestClass.test_function";
            let file_name = "test.rb";

            let frame = RuntimeStackFrame {
                type_name: CharSlice::from("TestModule.TestClass"),
                function: CharSlice::from(function_name),
                file: CharSlice::from(file_name),
                line: 42,
                column: 10,
            };

            emit_frame(&frame);
        }
    }

    unsafe extern "C" fn test_stacktrace_string_callback(
        emit_stacktrace_string: unsafe extern "C" fn(*const std::ffi::c_char),
    ) {
        unsafe {
            let stacktrace_string = "test_stacktrace_string\0";
            emit_stacktrace_string(stacktrace_string.as_ptr() as *const std::ffi::c_char);
        }
    }

    #[test]
    fn test_callback_invocation() {
        let _guard = TEST_MUTEX.lock().unwrap();
        unsafe {
            clear_runtime_callback();

            // Register our test callback
            let result = ddog_crasht_register_runtime_frame_callback(test_frame_callback);
            assert_eq!(result, CallbackResult::Ok);

            // Test that the wrapper can be invoked successfully
            unsafe extern "C" fn mock_emit_core_frame(_frame: &CoreRuntimeStackFrame) {
                // Callback invoked successfully
            }

            ffi_callback_wrapper(mock_emit_core_frame);

            clear_runtime_callback();
        }
    }

    unsafe extern "C" fn test_signal_filter_callback(
        _signum: i32,
        _sig_info: *mut c_void,
        _ucontext: *mut c_void,
    ) -> SignalFilterAction {
        SignalFilterAction::SkipAndChain
    }

    #[test]
    fn test_signal_filter_callback_registration() {
        let _guard = TEST_MUTEX.lock().unwrap();
        unsafe {
            assert_eq!(
                ddog_crasht_register_signal_filter_callback(None),
                CallbackResult::Error
            );
            assert!(!ddog_crasht_is_signal_filter_callback_registered());

            assert_eq!(
                ddog_crasht_register_signal_filter_callback(Some(test_signal_filter_callback)),
                CallbackResult::Ok
            );
            assert!(ddog_crasht_is_signal_filter_callback_registered());

            assert_eq!(
                ddog_crasht_clear_signal_filter_callback(),
                CallbackResult::Ok
            );
            assert!(!ddog_crasht_is_signal_filter_callback_registered());
        }
    }

    #[test]
    fn test_callback_registration() {
        let _guard = TEST_MUTEX.lock().unwrap();
        unsafe {
            clear_runtime_callback();

            assert!(!ddog_crasht_is_runtime_callback_registered());

            let result = ddog_crasht_register_runtime_stacktrace_string_callback(
                test_stacktrace_string_callback,
            );

            assert_eq!(result, CallbackResult::Ok);
            assert!(ddog_crasht_is_runtime_callback_registered());

            let callback_type_ptr = ddog_crasht_get_registered_callback_type();
            assert!(!callback_type_ptr.is_null());
            let callback_type_str = std::ffi::CStr::from_ptr(callback_type_ptr)
                .to_str()
                .unwrap();
            assert_eq!(callback_type_str, "stacktrace_string");

            let result = ddog_crasht_register_runtime_frame_callback(test_frame_callback);

            assert_eq!(result, CallbackResult::Ok);

            let callback_type_ptr = ddog_crasht_get_registered_callback_type();
            let callback_type_str = std::ffi::CStr::from_ptr(callback_type_ptr)
                .to_str()
                .unwrap();
            assert_eq!(callback_type_str, "frame");

            clear_runtime_callback();
        }
    }
}
