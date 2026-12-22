# Changelog



## [1.1.4](https://github.com/datadog/libdatadog/compare/libdd-profiling-heap-sampler-v1.1.3..libdd-profiling-heap-sampler-v1.1.4) - 2026-12-15

### Changed

- Remove if-let chain clippy lint skip for profiling owned crates ([#2756](https://github.com/datadog/libdatadog/issues/2756)) - ([4c7817b](https://github.com/datadog/libdatadog/commit/4c7817b0356ef4eaa8a26a3cdcb7d434f73576b3))
- Skip safe-path tests under miri ([#2941](https://github.com/datadog/libdatadog/issues/2941)) - ([6872d4a](https://github.com/datadog/libdatadog/commit/6872d4adcbca36eb12af6b86e77020ae50896c1c))



## [1.1.3](https://github.com/datadog/libdatadog/compare/libdd-profiling-heap-sampler-v1.1.2..libdd-profiling-heap-sampler-v1.1.3) - 2026-10-28

### Changed

- Bump MSRV from 1.87.0 to 1.91.1 ([#2734](https://github.com/datadog/libdatadog/issues/2734)) - ([1c6b398](https://github.com/datadog/libdatadog/commit/1c6b398b6caf0cfa2deaf1f493c08248719f2dc4))



## [1.1.2](https://github.com/datadog/libdatadog/compare/libdd-profiling-heap-sampler-v1.1.1..libdd-profiling-heap-sampler-v1.1.2) - 2026-10-23

### Changed

- Fix last doc lints ([#2694](https://github.com/datadog/libdatadog/issues/2694)) - ([3e4a453](https://github.com/datadog/libdatadog/commit/3e4a4532fb7f79eebfb6daef022a2d0c6772a560))



## [1.1.1](https://github.com/datadog/libdatadog/compare/libdd-profiling-heap-sampler-v1.1.0..libdd-profiling-heap-sampler-v1.1.1) - 2026-10-02

### Changed

- Update workspace to Rust 2024 edition ([#2575](https://github.com/datadog/libdatadog/issues/2575)) - ([620a212](https://github.com/datadog/libdatadog/commit/620a212fc91e128234f48b29d657c71d6ad5caed))



## [1.1.0](https://github.com/datadog/libdatadog/compare/libdd-profiling-heap-sampler-v1.0.0..libdd-profiling-heap-sampler-v1.1.0) - 2026-09-24

### Added

- Add USDT semaphores to skip slow path around heap profile sampler ([#2266](https://github.com/datadog/libdatadog/issues/2266)) - ([9614b20](https://github.com/datadog/libdatadog/commit/9614b20217c357f267be1ad7b4bfafa80ec45cd9))

### Changed

- Move all remaining external deps to workspace-level dependencies ([#2476](https://github.com/datadog/libdatadog/issues/2476)) - ([ea4379c](https://github.com/datadog/libdatadog/commit/ea4379c9ca0dd024c7a3ed5c497fa8e117018d6a))
- Migrate to workspace dependencies, phase 4 ([#2296](https://github.com/datadog/libdatadog/issues/2296)) - ([3c4c095](https://github.com/datadog/libdatadog/commit/3c4c0952c016b3b156d8a82ec27eeb515079d286))


## 1.0.0 - 2026-07-21

Initial release.
