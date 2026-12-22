# Changelog



## [1.2.1](https://github.com/datadog/libdatadog/compare/libdd-ddsketch-v1.2.0..libdd-ddsketch-v1.2.1) - 2026-12-15

### Added

- More group with less samples, and agents.md doc to make future benches rationally thought ([#2900](https://github.com/datadog/libdatadog/issues/2900)) - ([31af5b8](https://github.com/datadog/libdatadog/commit/31af5b861893a64eebf6b991a1a2c553b5fb8930))

### Changed

- Optimize v0.4 msgpack decoding and SpanConcentrator hot paths ([#2942](https://github.com/datadog/libdatadog/issues/2942)) - ([9cee53a](https://github.com/datadog/libdatadog/commit/9cee53a542d788707e3ac409a0084a0d88dc247f))
- Skip safe-path tests under miri ([#2941](https://github.com/datadog/libdatadog/issues/2941)) - ([6872d4a](https://github.com/datadog/libdatadog/commit/6872d4adcbca36eb12af6b86e77020ae50896c1c))



## [1.2.0](https://github.com/datadog/libdatadog/compare/libdd-ddsketch-v1.1.4..libdd-ddsketch-v1.2.0) - 2026-11-23

### Added

- Add shared memory Data Streams Monitoring tables for the PHP tracer ([#2766](https://github.com/datadog/libdatadog/issues/2766)) - ([6b5c8cd](https://github.com/datadog/libdatadog/commit/6b5c8cd3fe9e72b82c6b9f9f470ec6f4bd93bbf3))

### Changed

- Make benchmarks and tests faster ([#2861](https://github.com/datadog/libdatadog/issues/2861)) - ([b53eaef](https://github.com/datadog/libdatadog/commit/b53eaefa4f61ce2e2950f9834a7b61c86e0b8d40))



## [1.1.4](https://github.com/datadog/libdatadog/compare/libdd-ddsketch-v1.1.3..libdd-ddsketch-v1.1.4) - 2026-10-23

### Fixed

- Most doc warnings - semantic changes ([#2547](https://github.com/datadog/libdatadog/issues/2547)) - ([a887c16](https://github.com/datadog/libdatadog/commit/a887c1644be7b7b44829fcf71ed5e6058ae8d67e))



## [1.1.3](https://github.com/datadog/libdatadog/compare/libdd-ddsketch-v1.1.2..libdd-ddsketch-v1.1.3) - 2026-10-02

### Changed

- Update workspace to Rust 2024 edition ([#2575](https://github.com/datadog/libdatadog/issues/2575)) - ([620a212](https://github.com/datadog/libdatadog/commit/620a212fc91e128234f48b29d657c71d6ad5caed))



## [1.1.2](https://github.com/datadog/libdatadog/compare/libdd-ddsketch-v1.1.1..libdd-ddsketch-v1.1.2) - 2026-09-24

### Changed

- Solve cargo deny [APMSP-3884] ([#2318](https://github.com/datadog/libdatadog/issues/2318)) - ([b3be49d](https://github.com/datadog/libdatadog/commit/b3be49db79f93ac282e49e1b88f81d24d32040b6))
- Move all remaining external deps to workspace-level dependencies ([#2476](https://github.com/datadog/libdatadog/issues/2476)) - ([ea4379c](https://github.com/datadog/libdatadog/commit/ea4379c9ca0dd024c7a3ed5c497fa8e117018d6a))



## [1.1.1](https://github.com/datadog/libdatadog/compare/libdd-ddsketch-v1.1.0..libdd-ddsketch-v1.1.1) - 2026-08-17

### Changed

- Migrate to workspace dependencies, phase 4 ([#2296](https://github.com/datadog/libdatadog/issues/2296)) - ([3c4c095](https://github.com/datadog/libdatadog/commit/3c4c0952c016b3b156d8a82ec27eeb515079d286))
- Moving to workspace-level dependencies, phase 2 ([#2270](https://github.com/datadog/libdatadog/issues/2270)) - ([caa732f](https://github.com/datadog/libdatadog/commit/caa732f3fe7c82a347813ba36686e039d29981a3))



## [1.1.0](https://github.com/datadog/libdatadog/compare/libdd-ddsketch-v1.0.1..libdd-ddsketch-v1.1.0) - 2026-07-07

### Added

- Export client-computed span stats as OTLP trace metrics ([#2067](https://github.com/datadog/libdatadog/issues/2067)) - ([cc2d696](https://github.com/datadog/libdatadog/commit/cc2d6963073a6f5f37c31c4429b805760e836906))

### Changed

- Add microbenchmarks for add/encode/collapse ([#2125](https://github.com/datadog/libdatadog/issues/2125)) - ([952c2ef](https://github.com/datadog/libdatadog/commit/952c2ef75cdf7b2895d7152100ea61c12ccf4439))



## [1.0.1](https://github.com/datadog/libdatadog/compare/libdd-ddsketch-v1.0.0..libdd-ddsketch-v1.0.1) - 2026-02-23

### Changed

- Remove manual changelog modifications ([#1472](https://github.com/datadog/libdatadog/issues/1472)) - ([d5f1bbf](https://github.com/datadog/libdatadog/commit/d5f1bbfac5850d1b4ecc9052772855fa33587459))
- Update `prost` crates ([#1426](https://github.com/datadog/libdatadog/issues/1426)) - ([14bab86](https://github.com/datadog/libdatadog/commit/14bab865cfab5151fd399c594ab8f67e8bc7dcf1))
- Add changelog for every published crate ([#1396](https://github.com/datadog/libdatadog/issues/1396)) - ([5c4a024](https://github.com/datadog/libdatadog/commit/5c4a024598d6fe6cbd93a3e3dc9882848912064f))

## 1.0.0 - 2025-11-17

Initial release.
