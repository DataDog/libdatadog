# Changelog



## [1.1.0](https://github.com/datadog/libdatadog/compare/libdd-trace-model-v1.0.0..libdd-trace-model-v1.1.0) - 2026-12-15

### Added

- Add mutable span and trace chunk traits ([#2774](https://github.com/datadog/libdatadog/issues/2774)) - ([29973c7](https://github.com/datadog/libdatadog/commit/29973c79bee29283025e4ae95dd5350955a311a8))
- Add read-only span and trace chunk traits ([#2654](https://github.com/datadog/libdatadog/issues/2654)) - ([ac6320b](https://github.com/datadog/libdatadog/commit/ac6320b454a17435dbc83924064beba115e8f4c9))
- Send V1 payloads to the agentless intake as protobuf ([#2846](https://github.com/datadog/libdatadog/issues/2846)) - ([5a1de1c](https://github.com/datadog/libdatadog/commit/5a1de1c2b3c16ae873142b6bcb855cb320273de3))

### Changed

- Skip safe-path tests under miri ([#2941](https://github.com/datadog/libdatadog/issues/2941)) - ([6872d4a](https://github.com/datadog/libdatadog/commit/6872d4adcbca36eb12af6b86e77020ae50896c1c))

### Fixed

- Match the agent's V1 normalizer ([#2934](https://github.com/datadog/libdatadog/issues/2934)) - ([483deb8](https://github.com/datadog/libdatadog/commit/483deb870dfb935d10f7e16af52ebf354b00b327))


## 1.0.0 - 2026-10-23

Initial release.
