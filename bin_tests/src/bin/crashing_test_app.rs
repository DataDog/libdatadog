// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#[cfg(not(unix))]
fn main() {}

#[cfg(unix)]
fn main() -> anyhow::Result<()> {
    unix::main()
}

#[cfg(unix)]
mod unix {
    use anyhow::Context;
    use anyhow::ensure;
    use std::env;
    use std::path::Path;
    use std::time::Duration;

    use libdd_crashtracker::{
        self as crashtracker, CrashtrackerConfiguration, CrashtrackerReceiverConfig, Metadata,
    };
    use libdd_types::tag;

    const TEST_COLLECTOR_TIMEOUT: Duration = Duration::from_secs(15);

    /// Written into the output dir by the app's own panic hook. The crashtracker's panic hook must
    /// chain to it, and the test checks the marker exists: the process aborts during the panic
    /// (panic=abort), so the app itself never gets to check.
    const PREVIOUS_PANIC_HOOK_MARKER: &str = "previous_panic_hook_called";

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum CrashType {
        Segfault,
        Panic,
    }

    impl std::str::FromStr for CrashType {
        type Err = anyhow::Error;
        fn from_str(s: &str) -> Result<Self, Self::Err> {
            match s {
                "segfault" => Ok(CrashType::Segfault),
                "panic" => Ok(CrashType::Panic),
                _ => anyhow::bail!("Invalid crash type: {s}"),
            }
        }
    }

    #[inline(always)]
    unsafe fn cause_segfault() {
        unsafe {
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            {
                std::arch::asm!("mov eax, [0]", out("eax") _, options(nostack));
            }

            #[cfg(target_arch = "aarch64")]
            {
                std::arch::asm!(
                    "mov x0, #0",
                    "ldr x1, [x0]",
                    out("x0") _,
                    out("x1") _,
                    options(nostack)
                );
            }
        }
    }

    #[inline(never)]
    fn fn3(crash_type: CrashType) {
        match crash_type {
            CrashType::Segfault => {
                unsafe { cause_segfault() };
            }
            CrashType::Panic => {
                panic!("program panicked");
            }
        }
    }

    #[inline(never)]
    fn fn2(crash_type: CrashType) {
        fn3(crash_type);
    }

    #[inline(never)]
    fn fn1(crash_type: CrashType) {
        fn2(crash_type);
    }

    #[inline(never)]
    pub fn main() -> anyhow::Result<()> {
        // init crashtracker
        let mut args = env::args().skip(1);
        let output_url = args.next().context("Unexpected number of arguments 1")?;
        let receiver_binary = args.next().context("Unexpected number of arguments 2")?;
        let output_dir = args.next().context("Unexpected number of arguments 3")?;
        let crash_type = args.next().context("Unexpected number of arguments 4")?;
        anyhow::ensure!(args.next().is_none(), "unexpected extra arguments");

        let stderr_filename = format!("{output_dir}/out.stderr");
        let stdout_filename = format!("{output_dir}/out.stdout");

        ensure!(!output_url.is_empty(), "output_url must not be empty");

        // Ensure the receiver gets a timeout consistent with the collector's.
        // In Debug builds the collector is slow, so the default 4s receiver timeout
        // can expire before DD_CRASHTRACK_DONE is sent.
        if env::var("DD_CRASHTRACKER_RECEIVER_TIMEOUT_MS").is_err() {
            unsafe {
                env::set_var(
                    "DD_CRASHTRACKER_RECEIVER_TIMEOUT_MS",
                    TEST_COLLECTOR_TIMEOUT.as_millis().to_string(),
                )
            };
        }

        let config = CrashtrackerConfiguration::builder()
            .create_alt_stack(true)
            .use_alt_stack(true)
            .endpoint_url(&output_url)
            .resolve_frames(crashtracker::StacktraceCollection::EnabledWithSymbolsInReceiver)
            .signals(crashtracker::default_signals())
            .timeout(TEST_COLLECTOR_TIMEOUT)
            .unix_socket_path("".to_string())
            .demangle_names(true)
            .build()?;

        let metadata = Metadata {
            library_name: "libdatadog".to_owned(),
            library_version: "1.0.0".to_owned(),
            family: "native".to_owned(),
            tags: vec![
                tag!("service", "foo"),
                tag!("service_version", "bar"),
                tag!("runtime-id", "xyz"),
                tag!("language", "native"),
            ]
            .into_iter()
            .map(|x| x.to_string())
            .collect(),
        };

        let crash_type = crash_type.parse().context("Invalid crash type")?;
        let is_panic_mode = matches!(crash_type, CrashType::Panic);

        let old_hook = std::panic::take_hook();
        if is_panic_mode {
            let marker = Path::new(&output_dir).join(PREVIOUS_PANIC_HOOK_MARKER);
            std::panic::set_hook(Box::new(move |panic_info| {
                // A panic hook runs in normal (non-signal) context, so plain std::fs is fine.
                // Errors are ignored: a missing marker is what the test reports.
                let _ = std::fs::write(&marker, b"called");
                old_hook(panic_info);
            }));
        }

        crashtracker::init(
            config,
            CrashtrackerReceiverConfig::new(
                vec![],                // args
                env::vars().collect(), // env
                receiver_binary,
                Some(stderr_filename),
                Some(stdout_filename),
            )?,
            metadata,
        )?;

        fn1(crash_type);

        Ok(())
    }
}
