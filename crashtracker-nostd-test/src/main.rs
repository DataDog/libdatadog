// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Test binary for the no_std crashtracker collector.
//!
//! Links against `libdd-crashtracker` with `default-features = false,
//! features = ["collector"]`, triggering `#![no_std]` on the crate.
//!
//! Accepts the same CLI arguments as `crashtracker_bin_test`:
//!   `output_url` `receiver_binary` `output_dir` `mode` `crash_type`

#[cfg(not(unix))]
fn main() {}

#[cfg(unix)]
fn main() {
    use std::env;
    use std::time::Duration;

    let args: Vec<String> = env::args().collect();
    if args.len() != 6 {
        eprintln!(
            "Usage: {} <output_url> <receiver_binary> <output_dir> <mode> <crash_type>",
            args[0]
        );
        std::process::exit(1);
    }

    let output_url = &args[1];
    let receiver_binary = &args[2];
    let output_dir = &args[3];
    let mode_str = &args[4];
    let crash_type = &args[5];

    let stderr_filename = format!("{output_dir}/out.stderr");
    let stdout_filename = format!("{output_dir}/out.stdout");

    const TEST_COLLECTOR_TIMEOUT: Duration = Duration::from_secs(15);

    if env::var("DD_CRASHTRACKER_RECEIVER_TIMEOUT_MS").is_err() {
        unsafe {
            env::set_var(
                "DD_CRASHTRACKER_RECEIVER_TIMEOUT_MS",
                TEST_COLLECTOR_TIMEOUT.as_millis().to_string(),
            )
        };
    }

    // Build config — modes may override
    let mut create_alt_stack = true;
    let mut use_alt_stack = true;

    // Pre-init mode setup
    match mode_str.as_str() {
        "donothing_sigstack" => {
            create_alt_stack = false;
            use_alt_stack = false;
        }
        "sigpipe" | "sigpipe_sigstack" => {
            modes::install_sigpipe_handler(output_dir);
        }
        "sigchld" | "sigchld_sigstack" => {
            modes::install_sigchld_handler(output_dir);
        }
        "sigchld_exec" => {
            modes::install_sigchld_handler(output_dir);
        }
        "prechain_abort" => {
            modes::install_prechain_handlers();
        }
        "errno_preservation" => {
            modes::install_errno_handlers(output_dir);
        }
        "signal_filter_skip_and_chain"
        | "signal_filter_handled_return"
        | "signal_filter_reentrant" => {
            modes::install_signal_filter_chained_handler(output_dir);
        }
        _ => {}
    }

    if mode_str == "sigpipe_sigstack" || mode_str == "sigchld_sigstack" {
        // These modes run on the regular stack (no altstack)
        create_alt_stack = false;
        use_alt_stack = false;
    }

    let collect_all_threads = mode_str == "multi_thread_collection";

    let config = libdd_crashtracker::CrashtrackerConfiguration::builder()
        .create_alt_stack(create_alt_stack)
        .collect_all_threads(collect_all_threads)
        .max_threads(32)
        .demangle_names(true)
        .endpoint_url(output_url)
        .resolve_frames(libdd_crashtracker::StacktraceCollection::EnabledWithSymbolsInReceiver)
        .signals(libdd_crashtracker::default_signals())
        .timeout(TEST_COLLECTOR_TIMEOUT)
        .unix_socket_path("".to_string())
        .use_alt_stack(use_alt_stack)
        .build()
        .unwrap_or_else(|e| {
            eprintln!("Failed to build config: {e}");
            std::process::exit(1);
        });

    let metadata = libdd_crashtracker::Metadata {
        library_name: "libdatadog".to_owned(),
        library_version: "1.0.0".to_owned(),
        family: "native".to_owned(),
        tags: vec![
            "service:foo".to_owned(),
            "service_version:bar".to_owned(),
            "runtime-id:xyz".to_owned(),
            "language:native".to_owned(),
        ],
    };

    let receiver_config = libdd_crashtracker::CrashtrackerReceiverConfig {
        args: vec![],
        env: env::vars().collect(),
        path_to_receiver_binary: receiver_binary.to_string(),
        stderr_filename: Some(stderr_filename),
        stdout_filename: Some(stdout_filename),
    };

    // Pre-init checks
    match mode_str.as_str() {
        "sigpipe" | "sigpipe_sigstack" => {
            modes::check_sigpipe_pre(output_dir);
        }
        "sigchld" | "sigchld_sigstack" => {
            modes::check_sigchld_pre(output_dir, false);
        }
        "sigchld_exec" => {
            modes::check_sigchld_pre(output_dir, true);
        }
        _ => {}
    }

    libdd_crashtracker::init(config, receiver_config, metadata).unwrap_or_else(|e| {
        eprintln!("Failed to init crashtracker: {e}");
        std::process::exit(1);
    });

    // Post-init setup
    match mode_str.as_str() {
        "sigpipe" | "sigpipe_sigstack" => {
            modes::check_sigpipe_post(output_dir);
        }
        "sigchld" | "sigchld_sigstack" => {
            modes::check_sigchld_post(output_dir, false);
        }
        "sigchld_exec" => {
            modes::check_sigchld_post(output_dir, true);
        }
        "chained" => {
            modes::install_chaining_handler(output_dir);
        }
        "fork" => {
            modes::do_fork_test();
        }
        "runtime_callback_frame" => {
            modes::register_frame_callback();
        }
        "runtime_callback_string" => {
            modes::register_string_callback();
        }
        "runtime_callback_frame_invalid_utf8" => {
            modes::register_invalid_utf8_callback();
        }
        "signal_filter_skip_and_chain" => {
            modes::register_skip_and_chain_filter();
        }
        "signal_filter_handled_return" => {
            modes::register_handled_return_filter();
        }
        "signal_filter_reentrant" => {
            modes::register_reentrant_filter();
        }
        "errno_preservation" => {
            // Set errno to 42 right before crashing
            #[cfg(target_os = "linux")]
            unsafe {
                *libc::__errno_location() = 42;
            }
            #[cfg(target_os = "macos")]
            unsafe {
                *libc::__error() = 42;
            }
        }
        "multi_thread_collection" => {
            modes::spawn_worker_threads();
        }
        "unhandled_exception" => {
            modes::report_unhandled_exception();
            // After reporting, the process should exit — no crash needed
            std::process::exit(0);
        }
        _ => {}
    }

    libdd_crashtracker::begin_op(libdd_crashtracker::OpTypes::ProfilerCollectingSample)
        .unwrap_or_else(|e| {
            eprintln!("Failed to begin_op: {e}");
            std::process::exit(1);
        });

    // Trigger the crash
    match crash_type.as_str() {
        "null_deref" => unsafe { cause_segfault() },
        "kill_sigabrt" => unsafe { libc::kill(libc::getpid(), libc::SIGABRT) },
        "kill_sigill" => unsafe { libc::kill(libc::getpid(), libc::SIGILL) },
        "kill_sigbus" => unsafe { libc::kill(libc::getpid(), libc::SIGBUS) },
        "kill_sigsegv" => unsafe { libc::kill(libc::getpid(), libc::SIGSEGV) },
        "raise_sigabrt" => unsafe { libc::raise(libc::SIGABRT) },
        "raise_sigill" => unsafe { libc::raise(libc::SIGILL) },
        "raise_sigbus" => unsafe { libc::raise(libc::SIGBUS) },
        "raise_sigsegv" => unsafe { libc::raise(libc::SIGSEGV) },
        other => {
            eprintln!("Unknown crash type: {other}");
            std::process::exit(1);
        }
    };

    eprintln!("Crash did not terminate the process");
    std::process::exit(1);
}

#[cfg(unix)]
#[inline(never)]
unsafe fn cause_segfault() -> ! {
    // SAFETY: Intentionally triggering a segfault for crash testing.
    unsafe {
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        std::arch::asm!("mov eax, [0]", options(nostack));

        #[cfg(target_arch = "aarch64")]
        std::arch::asm!("mov x0, #0", "ldr x1, [x0]", options(nostack));

        core::ptr::null::<u32>().read_volatile();
    }
    unreachable!()
}

// ---------------------------------------------------------------------------
// Mode implementations — inline replicas of bin_tests/src/modes/unix/*
// ---------------------------------------------------------------------------
#[cfg(unix)]
mod modes {
    use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
    use std::ffi::CString;
    use std::path::Path;

    // -----------------------------------------------------------------------
    // Shared helpers
    // -----------------------------------------------------------------------

    static HANDLER_PATH: AtomicPtr<CString> = AtomicPtr::new(core::ptr::null_mut());

    fn set_handler_path(dir: &str, filename: &str) {
        let path = format!("{dir}/{filename}");
        let cstr = CString::new(path).unwrap();
        let ptr = Box::into_raw(Box::new(cstr));
        // Intentionally leak previous value (signal handler may still read it)
        HANDLER_PATH.store(ptr, Ordering::SeqCst);
    }

    /// Write msg to the path stored in HANDLER_PATH. Async-signal-safe.
    unsafe fn handler_write(msg: &[u8]) {
        let ptr = HANDLER_PATH.load(Ordering::SeqCst);
        if ptr.is_null() {
            return;
        }
        unsafe {
            let fd = libc::open(
                (*ptr).as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
                0o644,
            );
            if fd >= 0 {
                libc::write(fd, msg.as_ptr().cast(), msg.len());
                libc::close(fd);
            }
        }
    }

    fn wait_for_file(dir: &str, filename: &str) {
        let path = format!("{dir}/{filename}");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if Path::new(&path).exists() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        panic!("Timed out waiting for {path}");
    }

    fn assert_no_file(dir: &str, filename: &str) {
        let path = format!("{dir}/{filename}");
        assert!(!Path::new(&path).exists(), "File {path} should not exist");
    }

    fn remove_file(dir: &str, filename: &str) {
        let path = format!("{dir}/{filename}");
        let _ = std::fs::remove_file(&path);
    }

    // -----------------------------------------------------------------------
    // SIGPIPE mode
    // -----------------------------------------------------------------------

    unsafe extern "C" fn sigpipe_handler(
        _sig: libc::c_int,
        _info: *mut libc::siginfo_t,
        _ctx: *mut libc::c_void,
    ) {
        unsafe { handler_write(b"O") };
    }

    pub fn install_sigpipe_handler(output_dir: &str) {
        set_handler_path(output_dir, "INVALID");
        unsafe {
            let mut sa: libc::sigaction = core::mem::zeroed();
            sa.sa_sigaction = sigpipe_handler as *const () as usize;
            sa.sa_flags = libc::SA_SIGINFO;
            libc::sigaction(libc::SIGPIPE, &sa, core::ptr::null_mut());
        }
    }

    fn trigger_sigpipe() {
        let mut fds = [0i32; 2];
        unsafe {
            libc::pipe(fds.as_mut_ptr());
            libc::close(fds[0]); // close read end
            // Writing to a pipe with no readers delivers SIGPIPE
            libc::write(fds[1], b"x".as_ptr().cast(), 1);
            libc::close(fds[1]);
        }
    }

    pub fn check_sigpipe_pre(output_dir: &str) {
        set_handler_path(output_dir, "pre.check");
        trigger_sigpipe();
        wait_for_file(output_dir, "pre.check");
        remove_file(output_dir, "pre.check");
        set_handler_path(output_dir, "INVALID");
    }

    pub fn check_sigpipe_post(output_dir: &str) {
        assert_no_file(output_dir, "INVALID");
        set_handler_path(output_dir, "post.check");
        trigger_sigpipe();
        wait_for_file(output_dir, "post.check");
        remove_file(output_dir, "post.check");
        set_handler_path(output_dir, "INVALID");
    }

    // -----------------------------------------------------------------------
    // SIGCHLD mode
    // -----------------------------------------------------------------------

    unsafe extern "C" fn sigchld_handler(
        _sig: libc::c_int,
        _info: *mut libc::siginfo_t,
        _ctx: *mut libc::c_void,
    ) {
        unsafe { handler_write(b"O") };
    }

    pub fn install_sigchld_handler(output_dir: &str) {
        set_handler_path(output_dir, "INVALID");
        unsafe {
            let mut sa: libc::sigaction = core::mem::zeroed();
            sa.sa_sigaction = sigchld_handler as *const () as usize;
            sa.sa_flags = libc::SA_SIGINFO;
            libc::sigaction(libc::SIGCHLD, &sa, core::ptr::null_mut());
        }
    }

    pub fn check_sigchld_pre(output_dir: &str, use_exec: bool) {
        set_handler_path(output_dir, "pre.check");
        spawn_and_wait_child(use_exec);
        wait_for_file(output_dir, "pre.check");
        remove_file(output_dir, "pre.check");
        set_handler_path(output_dir, "INVALID");
    }

    pub fn check_sigchld_post(output_dir: &str, use_exec: bool) {
        assert_no_file(output_dir, "INVALID");
        set_handler_path(output_dir, "post.check");
        spawn_and_wait_child(use_exec);
        wait_for_file(output_dir, "post.check");
        remove_file(output_dir, "post.check");
        set_handler_path(output_dir, "INVALID");
    }

    fn spawn_and_wait_child(use_exec: bool) {
        unsafe {
            let pid = libc::fork();
            if pid == 0 {
                if use_exec {
                    let prog = c"/bin/true";
                    let argv: [*const libc::c_char; 2] = [prog.as_ptr(), core::ptr::null()];
                    libc::execv(prog.as_ptr(), argv.as_ptr());
                }
                libc::_exit(0);
            }
            // Parent: reap child
            let mut status = 0;
            loop {
                let r = libc::waitpid(pid, &mut status, libc::WNOHANG);
                if r == pid || r == -1 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
    }

    // -----------------------------------------------------------------------
    // Chaining mode
    // -----------------------------------------------------------------------

    static OLD_SIGSEGV: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn chaining_segv_handler(
        sig: libc::c_int,
        info: *mut libc::siginfo_t,
        ctx: *mut libc::c_void,
    ) {
        // Delete the INVALID file to prove we ran
        let ptr = HANDLER_PATH.load(Ordering::SeqCst);
        if !ptr.is_null() {
            unsafe { libc::unlink((*ptr).as_ptr()) };
        }
        // Chain to the crashtracker handler
        let old = OLD_SIGSEGV.load(Ordering::SeqCst);
        if old != 0 {
            let f: unsafe extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
                unsafe { core::mem::transmute(old) };
            unsafe { f(sig, info, ctx) };
        }
    }

    pub fn install_chaining_handler(output_dir: &str) {
        // Write a file that the handler will delete
        let path = format!("{output_dir}/INVALID");
        std::fs::write(&path, "File not cleared by handler").unwrap();
        set_handler_path(output_dir, "INVALID");

        unsafe {
            let mut old_sa: libc::sigaction = core::mem::zeroed();
            libc::sigaction(libc::SIGSEGV, core::ptr::null(), &mut old_sa);
            OLD_SIGSEGV.store(old_sa.sa_sigaction, Ordering::SeqCst);

            let mut sa: libc::sigaction = core::mem::zeroed();
            sa.sa_sigaction = chaining_segv_handler as *const () as usize;
            sa.sa_flags = libc::SA_SIGINFO | libc::SA_NODEFER;
            libc::sigaction(libc::SIGSEGV, &sa, core::ptr::null_mut());
        }
    }

    // -----------------------------------------------------------------------
    // Fork mode
    // -----------------------------------------------------------------------

    pub fn do_fork_test() {
        unsafe {
            let pid = libc::fork();
            if pid == 0 {
                // Child: crash
                let _ = libdd_crashtracker::begin_op(
                    libdd_crashtracker::OpTypes::ProfilerCollectingSample,
                );
                super::cause_segfault();
            }
            // Parent: wait for child then exit
            let mut status = 0;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
            loop {
                let r = libc::waitpid(pid, &mut status, libc::WNOHANG);
                if r == pid || r == -1 || std::time::Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            libc::_exit(1);
        }
    }

    // -----------------------------------------------------------------------
    // Prechain abort mode
    // -----------------------------------------------------------------------

    unsafe extern "C" fn prechain_segv_handler(
        _sig: libc::c_int,
        _info: *mut libc::siginfo_t,
        _ctx: *mut libc::c_void,
    ) {
        unsafe { libc::raise(libc::SIGABRT) };
    }

    unsafe extern "C" fn prechain_abort_handler(
        sig: libc::c_int,
        _info: *mut libc::siginfo_t,
        _ctx: *mut libc::c_void,
    ) {
        unsafe { libc::_exit(128 + sig) };
    }

    pub fn install_prechain_handlers() {
        unsafe {
            let mut sa: libc::sigaction = core::mem::zeroed();
            sa.sa_sigaction = prechain_segv_handler as *const () as usize;
            sa.sa_flags = libc::SA_SIGINFO;
            libc::sigaction(libc::SIGSEGV, &sa, core::ptr::null_mut());

            sa.sa_sigaction = prechain_abort_handler as *const () as usize;
            libc::sigaction(libc::SIGABRT, &sa, core::ptr::null_mut());
        }
    }

    // -----------------------------------------------------------------------
    // Runtime callbacks
    // -----------------------------------------------------------------------

    unsafe extern "C" fn test_frame_callback(
        emit: unsafe extern "C" fn(&libdd_crashtracker::RuntimeStackFrame),
    ) {
        let func = b"test_function\0";
        let file = b"test_file.py\0";
        let type_name = b"TestClass\0";
        let frame = libdd_crashtracker::RuntimeStackFrame {
            line: 42,
            column: 10,
            function: &func[..func.len() - 1],
            file: &file[..file.len() - 1],
            type_name: &type_name[..type_name.len() - 1],
        };
        unsafe { emit(&frame) };
    }

    pub fn register_frame_callback() {
        unsafe { libdd_crashtracker::clear_runtime_callback() };
        libdd_crashtracker::register_runtime_frame_callback(test_frame_callback).unwrap();
    }

    unsafe extern "C" fn test_string_callback(
        emit: unsafe extern "C" fn(*const core::ffi::c_char),
    ) {
        unsafe { emit(c"test_stacktrace_string".as_ptr()) };
    }

    pub fn register_string_callback() {
        unsafe { libdd_crashtracker::clear_runtime_callback() };
        libdd_crashtracker::register_runtime_stacktrace_string_callback(test_string_callback)
            .unwrap();
    }

    unsafe extern "C" fn test_invalid_utf8_callback(
        emit: unsafe extern "C" fn(&libdd_crashtracker::RuntimeStackFrame),
    ) {
        let func: &[u8] = &[0xFF, 0xFE, 0x00];
        let frame = libdd_crashtracker::RuntimeStackFrame {
            line: 1,
            column: 0,
            function: &func[..2],
            file: b"",
            type_name: b"",
        };
        unsafe { emit(&frame) };
    }

    pub fn register_invalid_utf8_callback() {
        unsafe { libdd_crashtracker::clear_runtime_callback() };
        libdd_crashtracker::register_runtime_frame_callback(test_invalid_utf8_callback).unwrap();
    }

    // -----------------------------------------------------------------------
    // Errno preservation
    // -----------------------------------------------------------------------

    static ERRNO_STATUS_PATH: AtomicPtr<CString> = AtomicPtr::new(core::ptr::null_mut());

    unsafe extern "C" fn errno_segv_handler(
        _sig: libc::c_int,
        _info: *mut libc::siginfo_t,
        _ctx: *mut libc::c_void,
    ) {
        unsafe {
            let errno_val = *libc::__errno_location();
            let msg = if errno_val == 42 {
                b"PRESERVED" as &[u8]
            } else {
                b"MISMATCHED" as &[u8]
            };
            let ptr = ERRNO_STATUS_PATH.load(Ordering::SeqCst);
            if !ptr.is_null() {
                let fd = libc::open(
                    (*ptr).as_ptr(),
                    libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
                    0o644,
                );
                if fd >= 0 {
                    libc::write(fd, msg.as_ptr().cast(), msg.len());
                    libc::close(fd);
                }
            }
            libc::raise(libc::SIGABRT);
        }
    }

    unsafe extern "C" fn errno_abort_handler(
        sig: libc::c_int,
        _info: *mut libc::siginfo_t,
        _ctx: *mut libc::c_void,
    ) {
        unsafe { libc::_exit(128 + sig) };
    }

    pub fn install_errno_handlers(output_dir: &str) {
        let path = format!("{output_dir}/errno_status");
        let cstr = CString::new(path).unwrap();
        ERRNO_STATUS_PATH.store(Box::into_raw(Box::new(cstr)), Ordering::SeqCst);

        unsafe {
            let mut sa: libc::sigaction = core::mem::zeroed();
            sa.sa_sigaction = errno_segv_handler as *const () as usize;
            sa.sa_flags = libc::SA_SIGINFO;
            libc::sigaction(libc::SIGSEGV, &sa, core::ptr::null_mut());

            sa.sa_sigaction = errno_abort_handler as *const () as usize;
            libc::sigaction(libc::SIGABRT, &sa, core::ptr::null_mut());
        }
    }

    // -----------------------------------------------------------------------
    // Signal filter modes
    // -----------------------------------------------------------------------

    static FILTER_CALLS: AtomicUsize = AtomicUsize::new(0);
    static CHAINED_CALLS: AtomicUsize = AtomicUsize::new(0);
    static IN_FILTER: AtomicUsize = AtomicUsize::new(0);
    static FILTER_STATUS_PATH: AtomicPtr<CString> = AtomicPtr::new(core::ptr::null_mut());

    unsafe extern "C" fn filter_chained_segv(
        sig: libc::c_int,
        _info: *mut libc::siginfo_t,
        _ctx: *mut libc::c_void,
    ) {
        // First call: return (simulates a runtime that recovered the signal).
        // Subsequent calls: write status and exit.
        if CHAINED_CALLS.fetch_add(1, Ordering::SeqCst) == 0 {
            return;
        }
        let fc = FILTER_CALLS.load(Ordering::SeqCst);
        let cc = CHAINED_CALLS.load(Ordering::SeqCst);
        let inf = IN_FILTER.load(Ordering::SeqCst);
        let msg = std::format!("FILTER_CALLS={fc} CHAINED_CALLS={cc} IN_FILTER={inf}");
        let ptr = FILTER_STATUS_PATH.load(Ordering::SeqCst);
        if !ptr.is_null() {
            unsafe {
                let fd = libc::open(
                    (*ptr).as_ptr(),
                    libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
                    0o644,
                );
                if fd >= 0 {
                    libc::write(fd, msg.as_ptr().cast(), msg.len());
                    libc::close(fd);
                }
            }
        }
        unsafe { libc::_exit(128 + sig) };
    }

    pub fn install_signal_filter_chained_handler(output_dir: &str) {
        let path = format!("{output_dir}/signal_filter_status");
        let cstr = CString::new(path).unwrap();
        FILTER_STATUS_PATH.store(Box::into_raw(Box::new(cstr)), Ordering::SeqCst);

        unsafe {
            let mut sa: libc::sigaction = core::mem::zeroed();
            sa.sa_sigaction = filter_chained_segv as *const () as usize;
            sa.sa_flags = libc::SA_SIGINFO;
            libc::sigaction(libc::SIGSEGV, &sa, core::ptr::null_mut());
        }
    }

    // Skip and chain: first signal skips crashtracker, chains to previous handler
    unsafe extern "C" fn skip_and_chain_filter(
        _signum: i32,
        _sig_info: *mut libc::siginfo_t,
        _ucontext: *mut core::ffi::c_void,
    ) -> libdd_crashtracker::SignalFilterAction {
        let calls = FILTER_CALLS.fetch_add(1, Ordering::SeqCst);
        if calls == 0 {
            libdd_crashtracker::SignalFilterAction::SkipAndChain
        } else {
            libdd_crashtracker::SignalFilterAction::ReportCrash
        }
    }

    pub fn register_skip_and_chain_filter() {
        libdd_crashtracker::register_signal_filter_callback(skip_and_chain_filter).unwrap();
        // Raise SIGSEGV — filter returns SkipAndChain, chained handler runs
        unsafe { libc::raise(libc::SIGSEGV) };
        // If we get here, the chained handler didn't _exit — verify filter ran
        assert_eq!(CHAINED_CALLS.load(Ordering::SeqCst), 1);
    }

    // Handled return: first signal is handled by filter, no crash report
    unsafe extern "C" fn handled_return_filter(
        _signum: i32,
        _sig_info: *mut libc::siginfo_t,
        _ucontext: *mut core::ffi::c_void,
    ) -> libdd_crashtracker::SignalFilterAction {
        let calls = FILTER_CALLS.fetch_add(1, Ordering::SeqCst);
        if calls == 0 {
            libdd_crashtracker::SignalFilterAction::HandledReturnImmediately
        } else {
            libdd_crashtracker::SignalFilterAction::ReportCrash
        }
    }

    pub fn register_handled_return_filter() {
        libdd_crashtracker::register_signal_filter_callback(handled_return_filter).unwrap();
        unsafe { libc::raise(libc::SIGSEGV) };
        assert_eq!(FILTER_CALLS.load(Ordering::SeqCst), 1);
    }

    // Reentrant: filter raises the same signal from within itself
    unsafe extern "C" fn reentrant_filter(
        signum: i32,
        _sig_info: *mut libc::siginfo_t,
        _ucontext: *mut core::ffi::c_void,
    ) -> libdd_crashtracker::SignalFilterAction {
        FILTER_CALLS.fetch_add(1, Ordering::SeqCst);
        IN_FILTER.store(1, Ordering::SeqCst);
        // Re-raise from within the filter — tests reentrancy guard
        unsafe { libc::raise(signum) };
        // Should not reach here if reentrancy guard works
        IN_FILTER.store(0, Ordering::SeqCst);
        libdd_crashtracker::SignalFilterAction::ReportCrash
    }

    pub fn register_reentrant_filter() {
        libdd_crashtracker::register_signal_filter_callback(reentrant_filter).unwrap();
        // The crash is triggered by the harness after this returns
    }

    // -----------------------------------------------------------------------
    // Unhandled exception
    // -----------------------------------------------------------------------

    // -----------------------------------------------------------------------
    // Multi-thread collection
    // -----------------------------------------------------------------------

    static WORKER_0_READY: core::sync::atomic::AtomicBool =
        core::sync::atomic::AtomicBool::new(false);
    static WORKER_1_READY: core::sync::atomic::AtomicBool =
        core::sync::atomic::AtomicBool::new(false);

    #[inline(never)]
    fn worker_fn_0() {
        WORKER_0_READY.store(true, Ordering::Relaxed);
        loop {
            core::hint::black_box(0x17_00u64);
            core::hint::spin_loop();
        }
    }

    #[inline(never)]
    fn worker_fn_1() {
        WORKER_1_READY.store(true, Ordering::Relaxed);
        loop {
            core::hint::black_box(0x17_01u64);
            core::hint::spin_loop();
        }
    }

    pub fn spawn_worker_threads() {
        WORKER_0_READY.store(false, Ordering::Relaxed);
        WORKER_1_READY.store(false, Ordering::Relaxed);

        let h0 = std::thread::Builder::new()
            .name("ct_worker_0".to_string())
            .spawn(worker_fn_0)
            .expect("Failed to spawn worker 0");

        let h1 = std::thread::Builder::new()
            .name("ct_worker_1".to_string())
            .spawn(worker_fn_1)
            .expect("Failed to spawn worker 1");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !WORKER_0_READY.load(Ordering::Acquire) || !WORKER_1_READY.load(Ordering::Acquire) {
            if std::time::Instant::now() >= deadline {
                panic!("Workers did not reach spin loop within 5s");
            }
            std::thread::yield_now();
        }

        // Keep threads alive — don't join or drop
        std::mem::forget(h0);
        std::mem::forget(h1);
    }

    // -----------------------------------------------------------------------
    // Unhandled exception
    // -----------------------------------------------------------------------

    pub fn report_unhandled_exception() {
        let mut stacktrace = libdd_crashtracker::StackTrace::new_incomplete();
        let mut frame1 = libdd_crashtracker::StackFrame::new();
        frame1.with_function("test_function1".to_string());
        frame1.with_file("test_file1".to_string());
        let mut frame2 = libdd_crashtracker::StackFrame::new();
        frame2.with_function("test_function2".to_string());
        frame2.with_file("test_file2".to_string());
        stacktrace.push_frame(frame1, true).unwrap();
        stacktrace.push_frame(frame2, true).unwrap();
        stacktrace.set_complete().unwrap();

        libdd_crashtracker::report_unhandled_exception(
            Some("TestException"),
            Some("test exception message"),
            stacktrace,
        )
        .unwrap_or_else(|e| {
            eprintln!("Failed to report unhandled exception: {e}");
            std::process::exit(1);
        });
    }
}
