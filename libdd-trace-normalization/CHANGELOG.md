# Changelog



## [4.4.0](https://github.com/datadog/libdatadog/compare/libdd-trace-normalization-v4.3.1..libdd-trace-normalization-v4.4.0) - 2026-12-15

### Added

- Report V1 normalization reasons ([#2936](https://github.com/datadog/libdatadog/issues/2936)) - ([134e70e](https://github.com/datadog/libdatadog/commit/134e70e3aab447e9ee30e84a126a0cf1dd23eba5))
- Extract libdd-process-utils from libdd-common ([#2781](https://github.com/datadog/libdatadog/issues/2781)) - ([c0c8022](https://github.com/datadog/libdatadog/commit/c0c8022bc6cf29b149fd720675d8e1778fbe85b1))

### Changed

- Remove if-let chain clippy lint skip for core owned crates ([#2759](https://github.com/datadog/libdatadog/issues/2759)) - ([b6ec984](https://github.com/datadog/libdatadog/commit/b6ec984212da57d8ec957e80865a9b386e3bcc2a))
- Don't allocate for already-normalized V1 spans ([#2935](https://github.com/datadog/libdatadog/issues/2935)) - ([ef88044](https://github.com/datadog/libdatadog/commit/ef8804460612804e38b4fd7f395ff53a71d70989))
- Skip safe-path tests under miri ([#2941](https://github.com/datadog/libdatadog/issues/2941)) - ([6872d4a](https://github.com/datadog/libdatadog/commit/6872d4adcbca36eb12af6b86e77020ae50896c1c))

### Fixed

- Normalize agentless V1 traces and fix the intake URL ([#2879](https://github.com/datadog/libdatadog/issues/2879)) - ([2163bc1](https://github.com/datadog/libdatadog/commit/2163bc1bc739f6e4e59c74142e8ffdcf387c361a))
- Match the agent's V1 normalizer ([#2934](https://github.com/datadog/libdatadog/issues/2934)) - ([483deb8](https://github.com/datadog/libdatadog/commit/483deb870dfb935d10f7e16af52ebf354b00b327))



## [4.3.1](https://github.com/datadog/libdatadog/compare/libdd-trace-normalization-v4.3.0..libdd-trace-normalization-v4.3.1) - 2026-10-28

### Changed

- Bump MSRV from 1.87.0 to 1.91.1 ([#2734](https://github.com/datadog/libdatadog/issues/2734)) - ([1c6b398](https://github.com/datadog/libdatadog/commit/1c6b398b6caf0cfa2deaf1f493c08248719f2dc4))



## [4.3.0](https://github.com/datadog/libdatadog/compare/libdd-trace-normalization-v4.2.0..libdd-trace-normalization-v4.3.0) - 2026-10-23

### Fixed

- Most doc warnings ([#2289](https://github.com/datadog/libdatadog/issues/2289)) - ([f52ab62](https://github.com/datadog/libdatadog/commit/f52ab62fdaa1acc0ca9e8812a9e9468cc59af6b5))



## [4.2.0](https://github.com/datadog/libdatadog/compare/libdd-trace-normalization-v4.1.0..libdd-trace-normalization-v4.2.0) - 2026-10-02

### Changed

- Update workspace to Rust 2024 edition ([#2575](https://github.com/datadog/libdatadog/issues/2575)) - ([620a212](https://github.com/datadog/libdatadog/commit/620a212fc91e128234f48b29d657c71d6ad5caed))



## [4.1.0](https://github.com/datadog/libdatadog/compare/libdd-trace-normalization-v4.0.0..libdd-trace-normalization-v4.1.0) - 2026-09-24

### Changed

- Solve cargo deny [APMSP-3884] ([#2318](https://github.com/datadog/libdatadog/issues/2318)) - ([b3be49d](https://github.com/datadog/libdatadog/commit/b3be49db79f93ac282e49e1b88f81d24d32040b6))
- Move all remaining external deps to workspace-level dependencies ([#2476](https://github.com/datadog/libdatadog/issues/2476)) - ([ea4379c](https://github.com/datadog/libdatadog/commit/ea4379c9ca0dd024c7a3ed5c497fa8e117018d6a))



## [4.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-normalization-v3.0.1..libdd-trace-normalization-v4.0.0) - 2026-08-25

### Changed

- Bump `libdd-trace-protobuf` to a new major version (`^4.0.1` → `^5.0.0`)

## [3.0.1](https://github.com/datadog/libdatadog/compare/libdd-trace-normalization-v3.0.0..libdd-trace-normalization-v3.0.1) - 2026-08-07

### Changed

- Migrate to workspace dependencies, phase 4 ([#2296](https://github.com/datadog/libdatadog/issues/2296)) - ([3c4c095](https://github.com/datadog/libdatadog/commit/3c4c0952c016b3b156d8a82ec27eeb515079d286))
- Consolidate core dependencies at workspace level (phase 1) ([#2253](https://github.com/datadog/libdatadog/issues/2253)) - ([15899df](https://github.com/datadog/libdatadog/commit/15899dfe754d12186ce7db72f0ff41c1920d52ec))



## [3.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-normalization-v2.0.0..libdd-trace-normalization-v3.0.0) - 2026-07-07

### Added

- CSS Trace Filters ([#1985](https://github.com/datadog/libdatadog/issues/1985)) - ([2842d90](https://github.com/datadog/libdatadog/commit/2842d906c6f6596fd589d85767038cec3f646d37))



## [2.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-normalization-v1.0.3..libdd-trace-normalization-v2.0.0) - 2026-03-25

### Changed
- Fix previous version.



## [1.0.3](https://github.com/datadog/libdatadog/compare/libdd-trace-normalization-v1.0.2..libdd-trace-normalization-v1.0.3) - 2026-03-23

### Changed

- Update dependencies ([#1781](https://github.com/DataDog/libdatadog/issues/1781)) - ([0f16a6c07](https://github.com/DataDog/libdatadog/commit/0f16a6c0759ec7697bf7178cffff74f308836465))



## [1.0.2](https://github.com/datadog/libdatadog/compare/libdd-trace-normalization-v1.0.1..libdd-trace-normalization-v1.0.2) - 2026-03-16

### Changed

- Update dependencies ([#1734](https://github.com/DataDog/libdatadog/issues/1734)) - ([38dd71b](https://github.com/DataDog/libdatadog/commit/38dd71bd6fdac45ecab3d74ce1b4a827abae794a))



## [1.0.1](https://github.com/datadog/libdatadog/compare/libdd-trace-normalization-v1.0.0..libdd-trace-normalization-v1.0.1) - 2026-02-23

### Changed

- Prevent span start overflow panic ([#1373](https://github.com/datadog/libdatadog/issues/1373)) - ([978619c](https://github.com/datadog/libdatadog/commit/978619c227f7c364da8a114159c973461c92a184))
- [CHAOSPLT-932] Add support for internal fuzzing infra  ([#1372](https://github.com/datadog/libdatadog/issues/1372)) - ([5ecbaa0](https://github.com/datadog/libdatadog/commit/5ecbaa03dbf32e820dd92ba0768100651deffa06))
- Add changelog for every published crate ([#1396](https://github.com/datadog/libdatadog/issues/1396)) - ([5c4a024](https://github.com/datadog/libdatadog/commit/5c4a024598d6fe6cbd93a3e3dc9882848912064f))

## 1.0.0 - 2025-11-18

Initial release.
