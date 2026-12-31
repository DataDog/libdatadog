# Changelog



## [1.3.0](https://github.com/datadog/libdatadog/compare/libdd-tinybytes-v1.2.0..libdd-tinybytes-v1.3.0) - 2026-12-15

### Changed

- Optimize v0.4 msgpack decoding and SpanConcentrator hot paths ([#2942](https://github.com/datadog/libdatadog/issues/2942)) - ([9cee53a](https://github.com/datadog/libdatadog/commit/9cee53a542d788707e3ac409a0084a0d88dc247f))
- Skip safe-path tests under miri ([#2941](https://github.com/datadog/libdatadog/issues/2941)) - ([6872d4a](https://github.com/datadog/libdatadog/commit/6872d4adcbca36eb12af6b86e77020ae50896c1c))

### Fixed

- Build bytes_string without serialization ([#2999](https://github.com/datadog/libdatadog/issues/2999)) - ([5035280](https://github.com/datadog/libdatadog/commit/5035280ee82576b850412b7e88dee3f52205c39f))



## [1.2.0](https://github.com/datadog/libdatadog/compare/libdd-tinybytes-v1.1.5..libdd-tinybytes-v1.2.0) - 2026-10-23

### Changed

- Move AttributeValue into new libdd-trace-model crate ([#2644](https://github.com/datadog/libdatadog/issues/2644)) - ([ce77b3f](https://github.com/datadog/libdatadog/commit/ce77b3f5a60fa61f4bb4394f917b5d9d8949dc0a))



## [1.1.5](https://github.com/datadog/libdatadog/compare/libdd-tinybytes-v1.1.4..libdd-tinybytes-v1.1.5) - 2026-10-02

### Changed

- Update workspace to Rust 2024 edition ([#2575](https://github.com/datadog/libdatadog/issues/2575)) - ([620a212](https://github.com/datadog/libdatadog/commit/620a212fc91e128234f48b29d657c71d6ad5caed))



## [1.1.4](https://github.com/datadog/libdatadog/compare/libdd-tinybytes-v1.1.3..libdd-tinybytes-v1.1.4) - 2026-09-24

### Changed

- Move all remaining external deps to workspace-level dependencies ([#2476](https://github.com/datadog/libdatadog/issues/2476)) - ([ea4379c](https://github.com/datadog/libdatadog/commit/ea4379c9ca0dd024c7a3ed5c497fa8e117018d6a))



## [1.1.3](https://github.com/datadog/libdatadog/compare/libdd-tinybytes-v1.1.2..libdd-tinybytes-v1.1.3) - 2026-09-08

### Changed

- Migrate HTTP & networking deps to workspace level (phase 4bis) ([#2350](https://github.com/datadog/libdatadog/issues/2350)) - ([55cdf67](https://github.com/datadog/libdatadog/commit/55cdf67b720b7df427b1febd147b0f72d486167f))



## [1.1.2](https://github.com/datadog/libdatadog/compare/libdd-tinybytes-v1.1.1..libdd-tinybytes-v1.1.2) - 2026-08-07

### Changed

- Moving to workspace-level dependencies, phase 2 ([#2270](https://github.com/datadog/libdatadog/issues/2270)) - ([caa732f](https://github.com/datadog/libdatadog/commit/caa732f3fe7c82a347813ba36686e039d29981a3))
- Consolidate core dependencies at workspace level (phase 1) ([#2253](https://github.com/datadog/libdatadog/issues/2253)) - ([15899df](https://github.com/datadog/libdatadog/commit/15899dfe754d12186ce7db72f0ff41c1920d52ec))



## [1.1.1](https://github.com/datadog/libdatadog/compare/libdd-tinybytes-v1.1.0..libdd-tinybytes-v1.1.1) - 2026-05-18

### Changed

- Pre-compute string messagepack encoding ([#1948](https://github.com/datadog/libdatadog/issues/1948)) - ([c713122](https://github.com/datadog/libdatadog/commit/c7131222cb42dd0513821456a4071245c4a819f6))



## [1.1.0](https://github.com/datadog/libdatadog/compare/libdd-tinybytes-v1.0.0..libdd-tinybytes-v1.1.0) - 2026-02-10

### Added

- Introduce TraceData to unify text and binary data ([#1247](https://github.com/datadog/libdatadog/issues/1247)) - ([d430cbd](https://github.com/datadog/libdatadog/commit/d430cbd912d5300d521131392b86fc36a599aa27))

### Changed

- Add changelog for every published crate ([#1396](https://github.com/datadog/libdatadog/issues/1396)) - ([5c4a024](https://github.com/datadog/libdatadog/commit/5c4a024598d6fe6cbd93a3e3dc9882848912064f))

## 1.0.0 - 2025-11-14

Initial release.
