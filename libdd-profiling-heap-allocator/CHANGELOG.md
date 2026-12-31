# Changelog



## [1.3.0](https://github.com/datadog/libdatadog/compare/libdd-profiling-heap-allocator-v1.2.0..libdd-profiling-heap-allocator-v1.3.0) - 2026-12-15

### Changed

- Gate thread_cpu benchmarks on the noop variants ([#2945](https://github.com/datadog/libdatadog/issues/2945)) - ([8810fe6](https://github.com/datadog/libdatadog/commit/8810fe66192f443f4d9aec6030f498bd7648d7fa))



## [1.2.0](https://github.com/datadog/libdatadog/compare/libdd-profiling-heap-allocator-v1.1.0..libdd-profiling-heap-allocator-v1.2.0) - 2026-10-02

### Changed

- Update workspace to Rust 2024 edition ([#2575](https://github.com/datadog/libdatadog/issues/2575)) - ([620a212](https://github.com/datadog/libdatadog/commit/620a212fc91e128234f48b29d657c71d6ad5caed))



## [1.1.0](https://github.com/datadog/libdatadog/compare/libdd-profiling-heap-allocator-v1.0.0..libdd-profiling-heap-allocator-v1.1.0) - 2026-09-24

### Added

- Add USDT semaphores to skip slow path around heap profile sampler ([#2266](https://github.com/datadog/libdatadog/issues/2266)) - ([9614b20](https://github.com/datadog/libdatadog/commit/9614b20217c357f267be1ad7b4bfafa80ec45cd9))

### Changed

- Measure allocator thread CPU time ([#2500](https://github.com/datadog/libdatadog/issues/2500)) - ([2e61768](https://github.com/datadog/libdatadog/commit/2e61768113a5ac94b912d0cc1fd373ce41bcbbb0))
- Migrate to workspace dependencies, phase 4 ([#2296](https://github.com/datadog/libdatadog/issues/2296)) - ([3c4c095](https://github.com/datadog/libdatadog/commit/3c4c0952c016b3b156d8a82ec27eeb515079d286))


## 1.0.0 - 2026-07-21

Initial release.
