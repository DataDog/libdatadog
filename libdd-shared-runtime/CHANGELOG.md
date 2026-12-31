# Changelog



## [9.0.0](https://github.com/datadog/libdatadog/compare/libdd-shared-runtime-v8.0.0..libdd-shared-runtime-v9.0.0) - 2026-12-15

### Added

- Add force flush to PausableWorker ([#2800](https://github.com/datadog/libdatadog/issues/2800)) - ([c6dc410](https://github.com/datadog/libdatadog/commit/c6dc410f1613a4b8116fdd5ca34025e0453f0824))
- Add libdd-regex crate with the regex engine facade ([#2783](https://github.com/datadog/libdatadog/issues/2783)) - ([863dd1d](https://github.com/datadog/libdatadog/commit/863dd1deba35a6415026c185a6e2d0fb9f008858))

### Changed

- Rename libdd-common to libdd-types ([#2930](https://github.com/datadog/libdatadog/issues/2930)) - ([293742f](https://github.com/datadog/libdatadog/commit/293742f96c434424b2c20ddce16a1993293da7a0))
- Skip safe-path tests under miri ([#2941](https://github.com/datadog/libdatadog/issues/2941)) - ([6872d4a](https://github.com/datadog/libdatadog/commit/6872d4adcbca36eb12af6b86e77020ae50896c1c))

### Fixed

- Spawn hyper client tasks with a weak waker ([#2933](https://github.com/datadog/libdatadog/issues/2933)) - ([588d68a](https://github.com/datadog/libdatadog/commit/588d68a06212a2eb751c8ceef75bfe91f9816454))
- Let a pause cancel the agent info fetch 🪩 #2850 ([#2910](https://github.com/datadog/libdatadog/issues/2910)) - ([6c8fefc](https://github.com/datadog/libdatadog/commit/6c8fefc556e7cc6d085dcecc74684b0dd36802dc))



## [8.0.0](https://github.com/datadog/libdatadog/compare/libdd-shared-runtime-v7.0.0..libdd-shared-runtime-v8.0.0) - 2026-10-28

### Changed

- Bump `libdd-common` to a new major version (`^9.0.0` → `^10.0.0`)

## [7.0.0](https://github.com/datadog/libdatadog/compare/libdd-shared-runtime-v6.0.0..libdd-shared-runtime-v7.0.0) - 2026-10-23

### Added

- Add basic no_std to libdd-common ([#2638](https://github.com/datadog/libdatadog/issues/2638)) - ([d0dd0a2](https://github.com/datadog/libdatadog/commit/d0dd0a21ffca664d7c6a0798dd8c178234fd6750))

### Changed

- Fix last doc lints ([#2694](https://github.com/datadog/libdatadog/issues/2694)) - ([3e4a453](https://github.com/datadog/libdatadog/commit/3e4a4532fb7f79eebfb6daef022a2d0c6772a560))

### Fixed

- Most doc warnings ([#2289](https://github.com/datadog/libdatadog/issues/2289)) - ([f52ab62](https://github.com/datadog/libdatadog/commit/f52ab62fdaa1acc0ca9e8812a9e9468cc59af6b5))



## [6.0.0](https://github.com/datadog/libdatadog/compare/libdd-shared-runtime-v5.0.0..libdd-shared-runtime-v6.0.0) - 2026-10-02

### Changed

- Update workspace to Rust 2024 edition ([#2575](https://github.com/datadog/libdatadog/issues/2575)) - ([620a212](https://github.com/datadog/libdatadog/commit/620a212fc91e128234f48b29d657c71d6ad5caed))



## [5.0.0](https://github.com/datadog/libdatadog/compare/libdd-shared-runtime-v4.0.0..libdd-shared-runtime-v5.0.0) - 2026-09-24

### Added

- Add API to force flush stats on the trace exporter ([#2538](https://github.com/datadog/libdatadog/issues/2538)) - ([579abee](https://github.com/datadog/libdatadog/commit/579abeed865469ce015a80e58937dc15f8dffc6f))

### Changed

- Move all remaining external deps to workspace-level dependencies ([#2476](https://github.com/datadog/libdatadog/issues/2476)) - ([ea4379c](https://github.com/datadog/libdatadog/commit/ea4379c9ca0dd024c7a3ed5c497fa8e117018d6a))



## [4.0.0](https://github.com/datadog/libdatadog/compare/libdd-shared-runtime-v3.0.0..libdd-shared-runtime-v4.0.0) - 2026-09-08

### Fixed

- Allow disabling worker fork restart ([#2464](https://github.com/datadog/libdatadog/issues/2464)) - ([48e990d](https://github.com/datadog/libdatadog/commit/48e990d1554aabec43e139e27ebb5514df6dab89))



## [3.0.0](https://github.com/datadog/libdatadog/compare/libdd-shared-runtime-v2.0.0..libdd-shared-runtime-v3.0.0) - 2026-08-17

### Added

- Add block_on_with_timeout to BlockingRuntime ([#2333](https://github.com/datadog/libdatadog/issues/2333)) - ([a21b01f](https://github.com/datadog/libdatadog/commit/a21b01f602f6020654fbeef86040d1ffa762e89d))

### Changed

- Restart all workers on invalid state ([#2262](https://github.com/datadog/libdatadog/issues/2262)) - ([485a0a1](https://github.com/datadog/libdatadog/commit/485a0a151ea9c02b6005d63dd62ed24e52f2d5a9))
- Migrate to workspace dependencies, phase 3 ([#2283](https://github.com/datadog/libdatadog/issues/2283)) - ([f73e8ae](https://github.com/datadog/libdatadog/commit/f73e8ae5997d54860984ad8e155fa9fa257d9263))
- Consolidate core dependencies at workspace level (phase 1) ([#2253](https://github.com/datadog/libdatadog/issues/2253)) - ([15899df](https://github.com/datadog/libdatadog/commit/15899dfe754d12186ce7db72f0ff41c1920d52ec))



## [2.0.0](https://github.com/datadog/libdatadog/compare/libdd-shared-runtime-v1.0.0..libdd-shared-runtime-v2.0.0) - 2026-07-07

### Added

- SharedRuntime Borrowed & Owned mode ([#2061](https://github.com/datadog/libdatadog/issues/2061)) - ([4b79b7e](https://github.com/datadog/libdatadog/commit/4b79b7ed87113bea01db583d54e13fb0c2a19e74))
- Use weak waker in trigger [APMSP-3371] ([#2050](https://github.com/datadog/libdatadog/issues/2050)) - ([da8cbcb](https://github.com/datadog/libdatadog/commit/da8cbcb8b81b5b46d8d06da494157d6c74eabf0e))


## 1.0.0 - 2026-05-15

Initial release.
