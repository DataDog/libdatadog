// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0
use futures::{
    FutureExt,
    future::{BoxFuture, Shared},
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU32, AtomicUsize, Ordering},
    },
    time::Duration,
};

use crate::service::SidecarServer;
use tokio::{select, sync::mpsc::Receiver};
use tracing::error;

/// The memory limit of the sidecar unless configured: it exits once its RSS exceeds it.
pub(crate) const DEFAULT_MAX_MEMORY_USAGE_BYTES: usize = 1024 * 1024 * 1024;

pub struct Watchdog {
    interval: tokio::time::Interval,
    pub max_memory_usage_bytes: usize,
    shutdown_receiver: Receiver<()>,
}

#[derive(Clone)]
pub struct WatchdogHandle {
    handle: Shared<BoxFuture<'static, Option<()>>>,
    pub mem_usage_bytes: Arc<AtomicUsize>,
}

impl WatchdogHandle {
    pub async fn wait_for_shutdown(&self) {
        self.handle.clone().await;
    }
}

impl Watchdog {
    pub fn from_receiver(shutdown_receiver: Receiver<()>) -> Self {
        Watchdog {
            interval: tokio::time::interval(Duration::from_secs(10)),
            max_memory_usage_bytes: DEFAULT_MAX_MEMORY_USAGE_BYTES,
            shutdown_receiver,
        }
    }

    pub fn spawn_watchdog(mut self, server: SidecarServer) -> WatchdogHandle {
        let mut memory = ProcessMemory::new();
        let mem_usage_bytes = Arc::new(AtomicUsize::new(0));
        let handle_mem_usage_bytes = mem_usage_bytes.clone();

        let still_alive = Arc::new(AtomicU32::new(0));
        let still_alive_thread = still_alive.clone();

        const SHUTDOWN: u32 = u32::MAX;

        let interval = self.interval.period();
        let watchdog_thread = std::thread::Builder::new()
            .name("dd-watchdog".to_string())
            .spawn(move || {
            let mut maybe_stuck = false;
            let mut last = 0;
            loop {
                std::thread::sleep(interval);
                // This thread is started before any peer has been authenticated, so it cannot
                // drop its privileges at birth the way tokio's threads do - the uid to drop to
                // is not known yet, and no thread can change another's credentials. Retrying
                // each tick means it stops being a root thread inside the PHP master shortly
                // after the first worker connects. A no-op outside thread mode.
                #[cfg(unix)]
                crate::setup::thread_listener::drop_thread_privileges_if_known();
                let current = still_alive_thread.load(Ordering::Relaxed);
                if last != current {
                    if current == SHUTDOWN {
                        return;
                    }
                    last = current;
                    maybe_stuck = false;
                } else {
                    if maybe_stuck {
                        std::thread::spawn(move || {
                            error!(
                                "Watchdog timeout: Sidecar stuck for at least {} seconds. Sending SIGABRT, possibly dumping core.",
                                interval.as_secs()
                            );
                        });
                        // wait 1 seconds to give log a chance to flush - then kill the process
                        std::thread::sleep(Duration::from_secs(1));
                        unsafe { libc::abort() };
                    }
                    maybe_stuck = true;
                }
            }
        });
        if let Err(e) = watchdog_thread {
            error!("Could not start the sidecar watchdog thread: {e}");
        }

        let join_handle = tokio::spawn(async move {
            mem_usage_bytes.store(0, Ordering::Relaxed);

            loop {
                select! {
                    _ = self.interval.tick() => {
                        still_alive.fetch_add(1, Ordering::Relaxed);

                        let Some(current_mem_usage_bytes) = memory.resident_bytes() else {
                            error!("Could not read sidecar memory usage");
                            continue;
                        };
                        mem_usage_bytes.store(current_mem_usage_bytes, Ordering::Relaxed);

                        if current_mem_usage_bytes > self.max_memory_usage_bytes {
                            std::thread::spawn(||{
                                // TODO: we should trigger manual flush and submission here
                                // wait 5 seconds to give metrics a chance to flush - then kill the process
                                std::thread::sleep(Duration::from_secs(5));
                                std::process::exit(1);
                            });

                            error!("Watchdog memory exceeded: Sidecar using more than {} bytes. Exiting.", self.max_memory_usage_bytes);
                            error!("Memory statistics: {:?}", server.compute_stats().await);
                            return
                        }

                    },
                    _ = self.shutdown_receiver.recv() => {
                        still_alive.store(SHUTDOWN, Ordering::Relaxed);
                        return
                    },
                }
            }
        });
        WatchdogHandle {
            handle: join_handle.map(Result::ok).boxed().shared(),
            mem_usage_bytes: handle_mem_usage_bytes,
        }
    }
}

#[cfg(target_os = "linux")]
mod process_memory {
    pub(super) struct ProcessMemory {
        statm: Option<std::fs::File>,
        page_size: Option<usize>,
    }

    impl ProcessMemory {
        pub(super) fn new() -> Self {
            Self {
                // Keep the descriptor: trace buffers can exhaust the descriptor table later.
                statm: std::fs::File::open("/proc/self/statm").ok(),
                page_size: usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
                    .ok()
                    .filter(|size| *size > 0),
            }
        }

        pub(super) fn resident_bytes(&mut self) -> Option<usize> {
            if let Some(bytes) = self.statm_resident_bytes() {
                return Some(bytes);
            }

            // getrusage needs no descriptor. Its peak RSS is a conservative fallback if /proc
            // is unavailable, including when the descriptor table was already full at startup.
            let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
            if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
                return None;
            }
            let peak_kib = usize::try_from(unsafe { usage.assume_init() }.ru_maxrss).ok()?;
            tracing::warn!("Could not read current sidecar RSS; using peak RSS from getrusage");
            peak_kib.checked_mul(1024)
        }

        fn statm_resident_bytes(&mut self) -> Option<usize> {
            use std::os::unix::fs::FileExt;

            if self.statm.is_none() {
                self.statm = std::fs::File::open("/proc/self/statm").ok();
            }
            let mut buffer = [0; 128];
            let len = self.statm.as_ref()?.read_at(&mut buffer, 0).ok()?;
            let resident_pages: usize = std::str::from_utf8(&buffer[..len])
                .ok()?
                .split_ascii_whitespace()
                .nth(1)?
                .parse()
                .ok()?;
            resident_pages.checked_mul(self.page_size?)
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod process_memory {
    pub(super) struct ProcessMemory;

    impl ProcessMemory {
        pub(super) fn new() -> Self {
            Self
        }

        pub(super) fn resident_bytes(&mut self) -> Option<usize> {
            memory_stats::memory_stats().map(|stats| stats.physical_mem)
        }
    }
}

use process_memory::ProcessMemory;
