# Changelog



## [10.0.0](https://github.com/datadog/libdatadog/compare/libdd-remote-config-v9.0.0..libdd-remote-config-v10.0.0) - 2026-12-15

### Added

- Extract host identity modules into libdd-host-identity ([#2862](https://github.com/datadog/libdatadog/issues/2862)) - ([3f992e6](https://github.com/datadog/libdatadog/commit/3f992e63a3156a3b16100f624e5352a0afd008e4))
- Parse data_streams_enabled from APM_TRACING lib_config ([#2853](https://github.com/datadog/libdatadog/issues/2853)) - ([fff8662](https://github.com/datadog/libdatadog/commit/fff86629e36b42e78eb4fcb19897728ccd8702e3))
- Explicitly report RC payload processing failures ([#2662](https://github.com/datadog/libdatadog/issues/2662)) - ([4dd6e9e](https://github.com/datadog/libdatadog/commit/4dd6e9e3a3cf526de358886671df7a39208f710e))
- Register dependent flag variant-key capability ([#2745](https://github.com/datadog/libdatadog/issues/2745)) - ([dd8a304](https://github.com/datadog/libdatadog/commit/dd8a3040490937e8cedb09afcfc563860712fd0e))
- Add libdd-regex crate with the regex engine facade ([#2783](https://github.com/datadog/libdatadog/issues/2783)) - ([863dd1d](https://github.com/datadog/libdatadog/commit/863dd1deba35a6415026c185a6e2d0fb9f008858))

### Changed

- Remove if-let chain clippy lint skip for core owned crates ([#2759](https://github.com/datadog/libdatadog/issues/2759)) - ([b6ec984](https://github.com/datadog/libdatadog/commit/b6ec984212da57d8ec957e80865a9b386e3bcc2a))
- Extract libdd-networking ([#2770](https://github.com/datadog/libdatadog/issues/2770)) - ([b5a4992](https://github.com/datadog/libdatadog/commit/b5a49924a1d8abaf2837753f46f85bc1791bd23b))
- Rename libdd-common to libdd-types ([#2930](https://github.com/datadog/libdatadog/issues/2930)) - ([293742f](https://github.com/datadog/libdatadog/commit/293742f96c434424b2c20ddce16a1993293da7a0))
- Skip safe-path tests under miri ([#2941](https://github.com/datadog/libdatadog/issues/2941)) - ([6872d4a](https://github.com/datadog/libdatadog/commit/6872d4adcbca36eb12af6b86e77020ae50896c1c))
- Decouple libdd-networking from libdd-host-identity ([#2864](https://github.com/datadog/libdatadog/issues/2864)) - ([7aec360](https://github.com/datadog/libdatadog/commit/7aec36023e0ea3e2272757da721ccb5d25aa79db))
- Fix initial version so the crates can be published ([#2915](https://github.com/datadog/libdatadog/issues/2915)) - ([3e62b8e](https://github.com/datadog/libdatadog/commit/3e62b8e5440749c86dcbd8784506576e0e367ef7))

### Fixed

- Accept same-chain payloads in DC switch recovery ([#2968](https://github.com/datadog/libdatadog/issues/2968)) - ([e58e452](https://github.com/datadog/libdatadog/commit/e58e45201127b0805bc38d85cf3d33f2785d31ed))
- Remove old files after old index; fix leak ([#2880](https://github.com/datadog/libdatadog/issues/2880)) - ([1404314](https://github.com/datadog/libdatadog/commit/14043147f524f5c7649112b9ede7e6f492e96959))
- Recover from a DC switch in the agentless fetcher ([#2851](https://github.com/datadog/libdatadog/issues/2851)) - ([40e30f2](https://github.com/datadog/libdatadog/commit/40e30f24162b60bda2013494bcdaf70300eaac4f))
- Fix ENOENT and wrong version/apply state being reported ([#2778](https://github.com/datadog/libdatadog/issues/2778)) - ([e0e572d](https://github.com/datadog/libdatadog/commit/e0e572dc3e66fffbdc15d4d97f5f1f52820d8ea4))



## [9.0.0](https://github.com/datadog/libdatadog/compare/libdd-remote-config-v8.0.0..libdd-remote-config-v9.0.0) - 2026-10-28

### Changed

- Bump MSRV from 1.87.0 to 1.91.1 ([#2734](https://github.com/datadog/libdatadog/issues/2734)) - ([1c6b398](https://github.com/datadog/libdatadog/commit/1c6b398b6caf0cfa2deaf1f493c08248719f2dc4))



## [8.0.0](https://github.com/datadog/libdatadog/compare/libdd-remote-config-v7.0.0..libdd-remote-config-v8.0.0) - 2026-10-23

### Added

- Add basic no_std to libdd-common ([#2638](https://github.com/datadog/libdatadog/issues/2638)) - ([d0dd0a2](https://github.com/datadog/libdatadog/commit/d0dd0a21ffca664d7c6a0798dd8c178234fd6750))
- Add new `APM_PROFILING` product ([#2630](https://github.com/datadog/libdatadog/issues/2630)) - ([2416f4f](https://github.com/datadog/libdatadog/commit/2416f4fdb8f6c2e1f61e123971fd79063e135d27))

### Fixed

- Most doc warnings ([#2289](https://github.com/datadog/libdatadog/issues/2289)) - ([f52ab62](https://github.com/datadog/libdatadog/commit/f52ab62fdaa1acc0ca9e8812a9e9468cc59af6b5))



## [7.0.0](https://github.com/datadog/libdatadog/compare/libdd-remote-config-v6.0.0..libdd-remote-config-v7.0.0) - 2026-10-02

### Added

- Authenticate sidecar connections and shared memory ([#2551](https://github.com/datadog/libdatadog/issues/2551)) - ([d120c10](https://github.com/datadog/libdatadog/commit/d120c1090a03fa7274fed4121344d25660081895))

### Changed

- Update workspace to Rust 2024 edition ([#2575](https://github.com/datadog/libdatadog/issues/2575)) - ([620a212](https://github.com/datadog/libdatadog/commit/620a212fc91e128234f48b29d657c71d6ad5caed))



## [6.0.0](https://github.com/datadog/libdatadog/compare/libdd-remote-config-v5.0.0..libdd-remote-config-v6.0.0) - 2026-09-24

### Changed

- Apply small timeout pooling strategy to libdd-http-client as well ([#2449](https://github.com/datadog/libdatadog/issues/2449)) - ([16e10db](https://github.com/datadog/libdatadog/commit/16e10db927db4adcdf386cd09535e100bdf4f587))
- Remove unused dependencies (v2) ([#2511](https://github.com/datadog/libdatadog/issues/2511)) - ([308e5c2](https://github.com/datadog/libdatadog/commit/308e5c2d6c5192fbc882239f7f6cf8112e465d68))
- Move all remaining external deps to workspace-level dependencies ([#2476](https://github.com/datadog/libdatadog/issues/2476)) - ([ea4379c](https://github.com/datadog/libdatadog/commit/ea4379c9ca0dd024c7a3ed5c497fa8e117018d6a))

### Fixed

- Remove AsmRawResponseBody ([#2540](https://github.com/datadog/libdatadog/issues/2540)) - ([03cead9](https://github.com/datadog/libdatadog/commit/03cead969a90638a41fc3637746a296723c9d2a9))



## [5.0.0](https://github.com/datadog/libdatadog/compare/libdd-remote-config-v4.0.0..libdd-remote-config-v5.0.0) - 2026-09-08

### Changed

- Migrate HTTP & networking deps to workspace level (phase 4bis) ([#2350](https://github.com/datadog/libdatadog/issues/2350)) - ([55cdf67](https://github.com/datadog/libdatadog/commit/55cdf67b720b7df427b1febd147b0f72d486167f))

### Fixed

- Refresh fetcher identity ([#2469](https://github.com/datadog/libdatadog/issues/2469)) - ([e1bf271](https://github.com/datadog/libdatadog/commit/e1bf271d8757c309e9ca7dac3bed0e1ed977efe4))
- Reuse injected sleep capability ([#2429](https://github.com/datadog/libdatadog/issues/2429)) - ([ad3606f](https://github.com/datadog/libdatadog/commit/ad3606f700b77cc19387b3cfc14f0751b5689f9b))



## [4.0.0](https://github.com/datadog/libdatadog/compare/libdd-remote-config-v3.0.0..libdd-remote-config-v4.0.0) - 2026-08-25

### Added

- Vendor rust-tuf crate in libdatadog for release ([#2365](https://github.com/datadog/libdatadog/issues/2365)) - ([9ea9268](https://github.com/datadog/libdatadog/commit/9ea926846c4795aa6730e8a1f06c205db7d295aa))
- Add overrides for RC config/director roots ([#2404](https://github.com/datadog/libdatadog/issues/2404)) - ([966f921](https://github.com/datadog/libdatadog/commit/966f921c226b63a1ba84c2e53e3d0f4625f90c75))
- Agentless RC fetcher ([#2112](https://github.com/datadog/libdatadog/issues/2112)) - ([20a3f4d](https://github.com/datadog/libdatadog/commit/20a3f4d67bba02004554be4c4e32a27ebe574fa7))
- Revert vendoring of tuf-rust ([#2365](https://github.com/datadog/libdatadog/issues/2365)), use new crates.io package ([#2374](https://github.com/datadog/libdatadog/issues/2374)) - ([b56b21c](https://github.com/datadog/libdatadog/commit/b56b21c490ef11bc733c6fe7dc3da838ef5b1d28))

### Changed

- Add DEBUG product ([#2306](https://github.com/datadog/libdatadog/issues/2306)) - ([7be7ac7](https://github.com/datadog/libdatadog/commit/7be7ac7f383deea0af32bce895cfa1b44e6c8b94))

### Fixed

- Avoid depending on the crypto nodejs API for remote config ([#2407](https://github.com/datadog/libdatadog/issues/2407)) - ([15453cd](https://github.com/datadog/libdatadog/commit/15453cdf0c42417d21118f5e762d5c69f0fde4f5))
- Fixup rc to be wasm compatible ([#2393](https://github.com/datadog/libdatadog/issues/2393)) - ([542a34e](https://github.com/datadog/libdatadog/commit/542a34effabf23ac9ac1a9a81793f1f0a604cfd9))



## [3.0.0](https://github.com/datadog/libdatadog/compare/libdd-remote-config-v2.0.0..libdd-remote-config-v3.0.0) - 2026-08-07

### Added

- Handle expired config status ([#2274](https://github.com/datadog/libdatadog/issues/2274)) - ([4a0e5bc](https://github.com/datadog/libdatadog/commit/4a0e5bc70cb6c011936eb46648839a2f469f1c66))
- Add AsmRawResponseBody capability ([#2278](https://github.com/datadog/libdatadog/issues/2278)) - ([95610de](https://github.com/datadog/libdatadog/commit/95610de06a776b8d645fe77ad8b8e1848ecd53b7))

### Changed

- Make conversion from RemoteConfigProduct back and forth generally available ([#2325](https://github.com/datadog/libdatadog/issues/2325)) - ([ea75b04](https://github.com/datadog/libdatadog/commit/ea75b04c3547037937730a14cf8a72a5ebf702d7))
- Migrate to workspace dependencies, phase 3 ([#2283](https://github.com/datadog/libdatadog/issues/2283)) - ([f73e8ae](https://github.com/datadog/libdatadog/commit/f73e8ae5997d54860984ad8e155fa9fa257d9263))
- Moving to workspace-level dependencies, phase 2 ([#2270](https://github.com/datadog/libdatadog/issues/2270)) - ([caa732f](https://github.com/datadog/libdatadog/commit/caa732f3fe7c82a347813ba36686e039d29981a3))
- Consolidate core dependencies at workspace level (phase 1) ([#2253](https://github.com/datadog/libdatadog/issues/2253)) - ([15899df](https://github.com/datadog/libdatadog/commit/15899dfe754d12186ce7db72f0ff41c1920d52ec))

### Fixed

- Make Target fields available again after eaf5ad06 ([#2232](https://github.com/datadog/libdatadog/issues/2232)) - ([85ce322](https://github.com/datadog/libdatadog/commit/85ce322a1dcb1eda7df9bcc021223b2d1a236783))
- Expose HttpClientCapability in remote config ([#2252](https://github.com/datadog/libdatadog/issues/2252)) - ([43156bb](https://github.com/datadog/libdatadog/commit/43156bbe53c026fdeeaeb3777cb9d4054507a250))
- Finish the WASM port of remote-config ([#2315](https://github.com/datadog/libdatadog/issues/2315)) - ([44f705f](https://github.com/datadog/libdatadog/commit/44f705ff1c228e56148710be2520958500001487))
- New clippy lints ([#2219](https://github.com/datadog/libdatadog/issues/2219)) - ([e026a3c](https://github.com/datadog/libdatadog/commit/e026a3c76cfdd1959e4e1e30b7d234eeffe830c6))



## [2.0.0](https://github.com/datadog/libdatadog/compare/libdd-remote-config-v1.0.0..libdd-remote-config-v2.0.0) - 2026-07-07

### Added

- Use the proto file from the agent ([#2165](https://github.com/datadog/libdatadog/issues/2165)) - ([3ff0006](https://github.com/datadog/libdatadog/commit/3ff0006718c3e4fea7e0ed1ae7c8a4cacf0268ff))

### Changed

- Hide Target inner properties so they are not leaked ([#2182](https://github.com/datadog/libdatadog/issues/2182)) - ([eaf5ad0](https://github.com/datadog/libdatadog/commit/eaf5ad066b2cb73438e99cea81a854489534d067))
- Reexport Endpoint and Tag common types ([#2147](https://github.com/datadog/libdatadog/issues/2147)) - ([9697e87](https://github.com/datadog/libdatadog/commit/9697e87527b67e489333a94b799ca5e22c376a67))


## 1.0.0 - 2026-06-19

Initial release.
