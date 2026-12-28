// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Scaffolding for custom Criterion measurements and memory allocation benchmarks.
//!
//! See `MeasurementName`, `criterion_with_custom_config`, `ReportingAllocator`, and
//! `memory_allocated_criterion` for usage.

#![allow(missing_docs)]

use core::{alloc::GlobalAlloc, cell::Cell, time::Duration};
use std::alloc::System;
use std::path::{Path, PathBuf};

use criterion::{Criterion, Throughput};

/// By convention, a snake_case identifier for a Criterion measurement.
///
/// This convention helps keep benchmark titles readable (e.g. `span_pool/wall_time`
/// vs `span_pool/allocated_bytes`) and gives `criterion-custom-measurements/<name>/`
/// a predictable subdirectory name for `analyze-results.sh` to map to a metric.
pub trait MeasurementName {
    fn name() -> &'static str;
}

impl MeasurementName for criterion::measurement::WallTime {
    fn name() -> &'static str {
        "wall_time"
    }
}

/// Resolves the base output directory in the same order Criterion does:
/// `CRITERION_HOME` parent -> `CARGO_TARGET_DIR` -> workspace `target/`.
///
/// Criterion does not expose a getter for its resolved output directory, calling
/// `Criterion::output_directory()` overrides `CRITERION_HOME`, and `cargo bench` runs
/// each binary from its crate directory rather than workspace root, so we mirror its lookup.
fn resolve_criterion_base_dir() -> PathBuf {
    if let Some(criterion_home) = std::env::var_os("CRITERION_HOME").filter(|v| !v.is_empty()) {
        let path = PathBuf::from(criterion_home);
        return match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
            Some(_) => PathBuf::from("."),
            None => path,
        };
    }
    if let Some(target_dir) = std::env::var_os("CARGO_TARGET_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(target_dir);
    }
    if let Some(cargo) = std::env::var_os("CARGO")
        && let Ok(output) = std::process::Command::new(cargo)
            .args(["locate-project", "--workspace", "--message-format", "plain"])
            .output()
        && output.status.success()
        && let Ok(manifest) = std::str::from_utf8(&output.stdout)
        && let Some(workspace_root) = Path::new(manifest.trim()).parent()
    {
        return workspace_root.join("target");
    }
    PathBuf::from("target")
}

/// Output directory for a custom [`MeasurementName`] type:
/// `<base>/criterion-custom-measurements/<M::name()>/`.
pub fn custom_measurement_output_dir<M: MeasurementName>() -> PathBuf {
    resolve_criterion_base_dir()
        .join("criterion-custom-measurements")
        .join(M::name())
}

/// Builds a `Criterion<M>` that writes results to
/// `<base>/criterion-custom-measurements/<M::name()>/`, keeping custom measurements
/// separate from standard `WallTime` benches in `<base>/criterion/`.
///
/// # Adding a new custom measurement
///
/// 1. Implement `criterion::measurement::Measurement` and `MeasurementName` (by convention
///    a snake_case `name()`, e.g. `"allocations"`).
/// 2. Construct the harness with `criterion_with_custom_config(MyMeasurement::new(...))`
///    (or wrap it in a helper like `memory_allocated_criterion` for custom sampling defaults).
/// 3. Map `<M::name()>` to a Benchmarking Platform metric name in
///    `.gitlab/benchmarks/steps/analyze-results.sh`.
pub fn criterion_with_custom_config<M>(measurement: M) -> Criterion<M>
where
    M: criterion::measurement::Measurement + MeasurementName,
{
    let output_dir = custom_measurement_output_dir::<M>();
    Criterion::default()
        .with_measurement(measurement)
        .configure_from_args()
        .output_directory(&output_dir)
}

// ---------------------------------------------------------------------------
// Allocation measurement
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct AllocStats {
    allocated_bytes: usize,
    #[allow(dead_code)]
    allocations: usize,
}

pub struct ReportingAllocator<T: GlobalAlloc> {
    alloc: T,
    allocated_bytes: core::sync::atomic::AtomicUsize,
    allocations: core::sync::atomic::AtomicUsize,
}

impl<T: GlobalAlloc> ReportingAllocator<T> {
    pub const fn new(alloc: T) -> Self {
        Self {
            alloc,
            allocated_bytes: core::sync::atomic::AtomicUsize::new(0),
            allocations: core::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn stats(&self) -> AllocStats {
        AllocStats {
            allocated_bytes: self
                .allocated_bytes
                .load(core::sync::atomic::Ordering::Relaxed),
            allocations: self.allocations.load(core::sync::atomic::Ordering::Relaxed),
        }
    }
}

unsafe impl<T: GlobalAlloc> GlobalAlloc for ReportingAllocator<T> {
    unsafe fn alloc(&self, layout: core::alloc::Layout) -> *mut u8 {
        unsafe {
            self.allocated_bytes
                .fetch_add(layout.size(), core::sync::atomic::Ordering::Relaxed);
            self.allocations
                .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            self.alloc.alloc(layout)
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: core::alloc::Layout) {
        unsafe {
            self.alloc.dealloc(ptr, layout);
        }
    }
}

pub struct AllocatedBytesMeasurement<T: GlobalAlloc + 'static>(
    Cell<bool>,
    &'static ReportingAllocator<T>,
);

impl<T: GlobalAlloc + 'static> AllocatedBytesMeasurement<T> {
    pub const fn new(global_alloc: &'static ReportingAllocator<T>) -> Self {
        Self(Cell::new(false), global_alloc)
    }
}

impl<T: GlobalAlloc> MeasurementName for AllocatedBytesMeasurement<T> {
    fn name() -> &'static str {
        "allocated_bytes"
    }
}

impl<T: GlobalAlloc> criterion::measurement::Measurement for AllocatedBytesMeasurement<T> {
    type Intermediate = usize;

    type Value = usize;

    fn start(&self) -> Self::Intermediate {
        self.1.stats().allocated_bytes
    }

    fn end(&self, i: Self::Intermediate) -> Self::Value {
        self.1.stats().allocated_bytes - i
    }

    fn add(&self, v1: &Self::Value, v2: &Self::Value) -> Self::Value {
        *v1 + *v2
    }

    fn zero(&self) -> Self::Value {
        0
    }

    fn to_f64(&self, value: &Self::Value) -> f64 {
        let b = self.0.get();
        self.0.set(!b);
        // Criterion aborts before writing `sample.json` if any sample is `0.0` or if all
        // samples are identical (zero variance). Allocation is usually deterministic, so
        // alternate +/- 0.01 bytes per sample to avoid zero-abort / zero-variance errors
        // without skewing non-zero distributions. Note: deterministic zero-allocation
        // checks belong in `tests/no_alloc.rs` rather than Criterion, because +/- 0.01
        // around zero blows up relative diffs.
        *value as f64 + if b { 0.01 } else { -0.01 }
    }

    fn formatter(&self) -> &dyn criterion::measurement::ValueFormatter {
        &AllocatedBytesFormatter
    }
}

struct AllocatedBytesFormatter;

impl criterion::measurement::ValueFormatter for AllocatedBytesFormatter {
    fn scale_values(&self, typical_value: f64, values: &mut [f64]) -> &'static str {
        let log_scale: f64 = typical_value.log10().round();
        if log_scale.is_infinite() || log_scale.is_nan() || log_scale < 0.0 {
            return "b";
        }
        let scale = (log_scale as i32 / 3).min(4);
        values.iter_mut().for_each(|v| *v /= 10_f64.powi(scale * 3));
        match scale {
            0 => "b",
            1 => "Kb",
            2 => "Mb",
            3 => "Gb",
            _ => "Tb",
        }
    }

    fn scale_throughputs(
        &self,
        _typical_value: f64,
        throughput: &criterion::Throughput,
        _values: &mut [f64],
    ) -> &'static str {
        match throughput {
            Throughput::Bytes(_) => "B/s",
            Throughput::BytesDecimal(_) => "B/s",
            Throughput::Elements(_) => "elements/s",
        }
    }

    fn scale_for_machines(&self, _values: &mut [f64]) -> &'static str {
        "b"
    }
}

/// `Criterion` for the allocation benchmarks. Sampling is deliberately small: allocation is
/// deterministic, so extra samples cannot refine a constant.
///
/// Wraps [`criterion_with_custom_config`] so outputs land in
/// `<base>/criterion-custom-measurements/allocated_bytes/`.
pub fn memory_allocated_criterion(
    global_alloc: &'static ReportingAllocator<System>,
) -> Criterion<AllocatedBytesMeasurement<System>> {
    criterion_with_custom_config(AllocatedBytesMeasurement::new(global_alloc))
        .measurement_time(Duration::from_millis(1))
        .warm_up_time(Duration::from_millis(1))
        .without_plots()
        .plotting_backend(criterion::PlottingBackend::None)
        .sample_size(10)
}

// ---------------------------------------------------------------------------
// CI helpers
// ---------------------------------------------------------------------------

/// Returns `true` when running in a CI environment.
///
/// Detection is based on the `CI` environment variable, which is predefined by
/// GitLab CI, GitHub Actions and most other CI systems.
#[inline]
pub fn running_in_ci() -> bool {
    std::env::var("CI").is_ok_and(|v| v == "true" || v == "1")
}

/// Drop-in replacement for `criterion_main!` with CI exclusions.
///
/// # Forms
///
/// - `bench_main_skip_ci!(a, b, c; skip = [a, c])`: `a` and `c` are skipped when running in CI (see
///   [`running_in_ci`]). `b` always runs.
/// - `bench_main_skip_ci!(a, b; skip = all)`: the whole benchmark target is skipped when running in
///   CI.
///
/// The group list must be provided. It is what runs outside of CI. The `skip` section must be
/// provided last and is separated from the group list by `;`. A skipped group is reported on
/// stderr, so CI logs make it obvious why a benchmark produced no results.
#[macro_export]
macro_rules! bench_main_skip_ci {
    ($($group:path),+ $(,)? ; skip = all $(,)?) => {
        fn main() {
            if $crate::bench_utils::running_in_ci() {
                eprintln!("CI environment detected; skipping all benchmarks");
                return;
            }
            let mut criterion = ::criterion::Criterion::default().configure_from_args();
            $(
                $group(&mut criterion);
            )+
        }
    };
    ($($group:path),+ $(,)? ; skip = [$($skip:path),* $(,)?] $(,)?) => {
        fn main() {
            let skipped: &[&str] = &[ $( stringify!($skip) ),* ];
                let mut criterion = ::criterion::Criterion::default().configure_from_args();
                $(
                    if $crate::bench_utils::running_in_ci() && skipped.contains(&stringify!($group)) {
                    eprintln!("CI environment detected; skipping {}", stringify!($group));
                } else {
                    $group(&mut criterion);
                }
            )+
        }
    };
    ($($group:path),+ $(,)?) => {
        fn main() {
            compile_error!("The bench_main_skip_ci! macro requires a third argument of the form `; skip = all` or `; skip = [group1, group2, ...]`\
            that specifies which benchmarks must be skipped from CI runs. \
            If no benchmark should be skipped, use the standard `criterion_main!` macro instead");
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::alloc::{GlobalAlloc, Layout};
    use criterion::measurement::{Measurement, ValueFormatter};
    use std::alloc::System;
    use std::sync::Mutex;

    static SHARED: ReportingAllocator<System> = ReportingAllocator::new(System);
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvVarGuard {
        key: &'static str,
        saved: Option<std::ffi::OsString>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, val: &std::ffi::OsStr) -> Self {
            let saved = std::env::var_os(key);
            unsafe { std::env::set_var(key, val) };
            Self { key, saved }
        }

        fn remove(key: &'static str) -> Self {
            let saved = std::env::var_os(key);
            unsafe { std::env::remove_var(key) };
            Self { key, saved }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match &self.saved {
                Some(v) => unsafe { std::env::set_var(self.key, v) },
                None => unsafe { std::env::remove_var(self.key) },
            }
        }
    }

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let unique = format!(
                "{prefix}-{}-{:?}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            );
            let path = std::env::temp_dir().join(unique);
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    // --- ReportingAllocator ---

    #[cfg_attr(miri, ignore = "no unsafe in path; pure arithmetic")]
    #[test]
    fn new_starts_at_zero() {
        let a = ReportingAllocator::new(System);
        let s = a.stats();
        assert_eq!(s.allocated_bytes, 0);
        assert_eq!(s.allocations, 0);
    }

    #[test]
    fn alloc_increments_both_counters() {
        let a = ReportingAllocator::new(System);
        let layout = Layout::from_size_align(64, 8).unwrap();
        let ptr = unsafe { a.alloc(layout) };
        assert!(!ptr.is_null());
        assert_eq!(a.stats().allocated_bytes, 64);
        assert_eq!(a.stats().allocations, 1);
        unsafe { a.dealloc(ptr, layout) };
    }

    #[test]
    fn dealloc_does_not_change_counters() {
        let a = ReportingAllocator::new(System);
        let layout = Layout::from_size_align(32, 8).unwrap();
        let ptr = unsafe { a.alloc(layout) };
        let bytes_after_alloc = a.stats().allocated_bytes;
        unsafe { a.dealloc(ptr, layout) };
        assert_eq!(a.stats().allocated_bytes, bytes_after_alloc);
        assert_eq!(a.stats().allocations, 1);
    }

    #[test]
    fn multiple_allocs_accumulate() {
        let a = ReportingAllocator::new(System);
        let l1 = Layout::from_size_align(16, 8).unwrap();
        let l2 = Layout::from_size_align(32, 8).unwrap();
        let p1 = unsafe { a.alloc(l1) };
        let p2 = unsafe { a.alloc(l2) };
        assert_eq!(a.stats().allocated_bytes, 48);
        assert_eq!(a.stats().allocations, 2);
        unsafe {
            a.dealloc(p1, l1);
            a.dealloc(p2, l2);
        }
    }

    // --- AllocatedBytesMeasurement ---

    #[cfg_attr(miri, ignore = "no unsafe in path; pure arithmetic")]
    #[test]
    fn measurement_zero_and_add() {
        let m = AllocatedBytesMeasurement::new(&SHARED);
        assert_eq!(m.zero(), 0);
        assert_eq!(m.add(&100, &200), 300);
    }

    #[test]
    fn measurement_start_end_tracks_delta() {
        let m = AllocatedBytesMeasurement::new(&SHARED);
        let start = m.start();
        let layout = Layout::from_size_align(256, 8).unwrap();
        let ptr = unsafe { SHARED.alloc(layout) };
        // Other tests may also allocate via SHARED concurrently, so allow >= 256.
        assert!(m.end(start) >= 256);
        unsafe { SHARED.dealloc(ptr, layout) };
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure arithmetic")]
    #[test]
    fn measurement_to_f64_alternates_epsilon() {
        let m = AllocatedBytesMeasurement::new(&SHARED);
        // Initial state: Cell = false → first result is value - 0.01
        assert!((m.to_f64(&1000) - 999.99).abs() < 1e-9);
        // After first call: Cell = true → result is value + 0.01
        assert!((m.to_f64(&1000) - 1000.01).abs() < 1e-9);
        // Alternates back
        assert!((m.to_f64(&1000) - 999.99).abs() < 1e-9);
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure arithmetic")]
    #[test]
    fn measurement_name() {
        assert_eq!(
            AllocatedBytesMeasurement::<System>::name(),
            "allocated_bytes"
        );
        assert_eq!(criterion::measurement::WallTime::name(), "wall_time");
    }

    // --- AllocatedBytesFormatter::scale_values ---

    #[cfg_attr(miri, ignore = "no unsafe in path; pure arithmetic")]
    #[test]
    fn scale_values_zero_returns_bytes() {
        let f = AllocatedBytesFormatter;
        let mut v = [42.0_f64];
        assert_eq!(f.scale_values(0.0, &mut v), "b");
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure arithmetic")]
    #[test]
    fn scale_values_sub_byte_returns_bytes() {
        let f = AllocatedBytesFormatter;
        let mut v = [0.5_f64];
        // log10(0.1) = -1 → negative → "b"
        assert_eq!(f.scale_values(0.1, &mut v), "b");
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure arithmetic")]
    #[test]
    fn scale_values_bytes() {
        let f = AllocatedBytesFormatter;
        let mut v = [1.0_f64];
        assert_eq!(f.scale_values(1.0, &mut v), "b");
        assert!((v[0] - 1.0).abs() < 1e-9);
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure arithmetic")]
    #[test]
    fn scale_values_kilobytes() {
        let f = AllocatedBytesFormatter;
        let mut v = [2000.0_f64];
        assert_eq!(f.scale_values(1000.0, &mut v), "Kb");
        assert!((v[0] - 2.0).abs() < 1e-9);
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure arithmetic")]
    #[test]
    fn scale_values_megabytes() {
        let f = AllocatedBytesFormatter;
        let mut v = [3_000_000.0_f64];
        assert_eq!(f.scale_values(1_000_000.0, &mut v), "Mb");
        assert!((v[0] - 3.0).abs() < 1e-9);
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure arithmetic")]
    #[test]
    fn scale_values_gigabytes() {
        let f = AllocatedBytesFormatter;
        let mut v = [4_000_000_000.0_f64];
        assert_eq!(f.scale_values(1_000_000_000.0, &mut v), "Gb");
        assert!((v[0] - 4.0).abs() < 1e-9);
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure arithmetic")]
    #[test]
    fn scale_values_terabytes() {
        let f = AllocatedBytesFormatter;
        let mut v = [5_000_000_000_000.0_f64];
        assert_eq!(f.scale_values(1_000_000_000_000.0, &mut v), "Tb");
        assert!((v[0] - 5.0).abs() < 1e-9);
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure arithmetic")]
    #[test]
    fn scale_values_very_large_clamps_to_terabytes() {
        let f = AllocatedBytesFormatter;
        let mut v = [1e18_f64];
        assert_eq!(f.scale_values(1e18, &mut v), "Tb");
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure arithmetic")]
    #[test]
    fn scale_for_machines_returns_bytes_unit() {
        let f = AllocatedBytesFormatter;
        let mut v = [1000.0_f64];
        assert_eq!(f.scale_for_machines(&mut v), "b");
    }

    // --- Custom measurement output directory routing ---

    #[cfg_attr(miri, ignore = "interacts with env and filesystem")]
    #[test]
    fn custom_measurement_output_dir_precedence() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        {
            let _ch = EnvVarGuard::set("CRITERION_HOME", "/tmp/rep-1/criterion".as_ref());
            let _td = EnvVarGuard::set("CARGO_TARGET_DIR", "/tmp/other-target".as_ref());
            assert_eq!(
                custom_measurement_output_dir::<AllocatedBytesMeasurement<System>>(),
                PathBuf::from("/tmp/rep-1/criterion-custom-measurements/allocated_bytes")
            );
        }

        {
            let _ch = EnvVarGuard::remove("CRITERION_HOME");
            let _td = EnvVarGuard::set("CARGO_TARGET_DIR", "/tmp/custom-target".as_ref());
            assert_eq!(
                custom_measurement_output_dir::<AllocatedBytesMeasurement<System>>(),
                PathBuf::from("/tmp/custom-target/criterion-custom-measurements/allocated_bytes")
            );
        }
    }

    /// Pins that `Criterion::output_directory` (which is `#[doc(hidden)]`) routes custom
    /// measurements into `$(dirname "$CRITERION_HOME")/criterion-custom-measurements/<M::name()>/`
    /// rather than Criterion's default `CRITERION_HOME`.
    #[cfg_attr(miri, ignore = "interacts with env and filesystem")]
    #[test]
    fn criterion_with_custom_config_writes_to_custom_measurements_dir() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TempDir::new("bench-utils-custom-dir");
        let criterion_home = tmp.path.join("criterion");
        let _ch = EnvVarGuard::set("CRITERION_HOME", criterion_home.as_os_str());

        // Exercise the public API (which calls configure_from_args; in `cargo test`
        // without `--bench`, Criterion enters test mode, so run without CLI parsing
        // below to verify `Criterion::output_directory` writes files to the custom dir).
        let _ = criterion_with_custom_config(AllocatedBytesMeasurement::new(&SHARED));

        let output_dir = custom_measurement_output_dir::<AllocatedBytesMeasurement<System>>();
        let mut c = Criterion::default()
            .with_measurement(AllocatedBytesMeasurement::new(&SHARED))
            .output_directory(&output_dir)
            .measurement_time(Duration::from_millis(1))
            .warm_up_time(Duration::from_millis(1))
            .without_plots()
            .plotting_backend(criterion::PlottingBackend::None)
            .sample_size(10);

        let mut group = c.benchmark_group("pin_group");
        group.bench_function("case_a", |b| {
            b.iter(|| {
                let layout = Layout::from_size_align(64, 8).unwrap();
                let ptr = unsafe { SHARED.alloc(layout) };
                unsafe { SHARED.dealloc(ptr, layout) };
            });
        });
        group.finish();

        let custom_new_dir = tmp
            .path
            .join("criterion-custom-measurements")
            .join("allocated_bytes")
            .join("pin_group")
            .join("case_a")
            .join("new");
        assert!(
            custom_new_dir.join("benchmark.json").is_file(),
            "expected benchmark.json in {}",
            custom_new_dir.display()
        );
        assert!(
            custom_new_dir.join("sample.json").is_file(),
            "expected sample.json in {}",
            custom_new_dir.display()
        );
        assert!(
            !criterion_home.exists(),
            "custom measurement must not write into CRITERION_HOME ({})",
            criterion_home.display()
        );
    }
}
