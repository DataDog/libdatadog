# Changelog



## [13.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-obfuscation-v12.0.0..libdd-trace-obfuscation-v13.0.0) - 2026-12-15

### Added

- Obfuscate spans through the trace model traits ([#2775](https://github.com/datadog/libdatadog/issues/2775)) - ([513a7f3](https://github.com/datadog/libdatadog/commit/513a7f3ffb191abf566236a3df3f706070ed33f9))
- Add libdd-regex crate with the regex engine facade ([#2783](https://github.com/datadog/libdatadog/issues/2783)) - ([863dd1d](https://github.com/datadog/libdatadog/commit/863dd1deba35a6415026c185a6e2d0fb9f008858))

### Changed

- Remove if-let chain clippy lint skip for core owned crates ([#2759](https://github.com/datadog/libdatadog/issues/2759)) - ([b6ec984](https://github.com/datadog/libdatadog/commit/b6ec984212da57d8ec957e80865a9b386e3bcc2a))
- Extract libdd-networking ([#2770](https://github.com/datadog/libdatadog/issues/2770)) - ([b5a4992](https://github.com/datadog/libdatadog/commit/b5a49924a1d8abaf2837753f46f85bc1791bd23b))
- Remove hot-path allocations and add span-obfuscation benchmark ([#2865](https://github.com/datadog/libdatadog/issues/2865)) - ([4213b63](https://github.com/datadog/libdatadog/commit/4213b63daa8feeefe8b32d4a3ef1a80d28218a37))
- Skip safe-path tests under miri ([#2941](https://github.com/datadog/libdatadog/issues/2941)) - ([6872d4a](https://github.com/datadog/libdatadog/commit/6872d4adcbca36eb12af6b86e77020ae50896c1c))
- Relocate config module ([#2813](https://github.com/datadog/libdatadog/issues/2813)) - ([5751edb](https://github.com/datadog/libdatadog/commit/5751edb9241376d0961b5022882cdcc5b3fcaaaf))

### Fixed

- Match the Agent's dollar-quote handling in every SQL mode ([#2928](https://github.com/datadog/libdatadog/issues/2928)) - ([e217a6b](https://github.com/datadog/libdatadog/commit/e217a6b2117ddeeb458831c2915191ea5230d750))
- Apply tag replacement rules to span event attributes 🪩 #2975 ([#3011](https://github.com/datadog/libdatadog/issues/3011)) - ([24494fd](https://github.com/datadog/libdatadog/commit/24494fdd17ee65c754bbe386e165a4e8d3ea9bd6))
- Skip cloud account ID keys in credit card obfuscation ([#2961](https://github.com/datadog/libdatadog/issues/2961)) - ([5c89ac9](https://github.com/datadog/libdatadog/commit/5c89ac921c73a1580661e19f74469e18f3f421ef))
- Obfuscate values in Redis 8.4-8.12 commands ([#3095](https://github.com/datadog/libdatadog/issues/3095)) - ([c4a8faf](https://github.com/datadog/libdatadog/commit/c4a8fafe00a346520485cd9d343a696acfa9c387))
- Obfuscate the Redis commands the Agent obfuscates ([#3029](https://github.com/datadog/libdatadog/issues/3029)) - ([2f4c3eb](https://github.com/datadog/libdatadog/commit/2f4c3ebb705ad3ce045f6ddf31665d79a630268e))
- Quantize IPv6 addresses with zones and bracketed IPv4 ([#3019](https://github.com/datadog/libdatadog/issues/3019)) - ([7bf51f6](https://github.com/datadog/libdatadog/commit/7bf51f697f2aca1fcc1362ed63dfb942de83881d))
- Obfuscate db.statement and db.query.text and stop adding sql.query ([#3007](https://github.com/datadog/libdatadog/issues/3007)) - ([90ce928](https://github.com/datadog/libdatadog/commit/90ce9280ccc8d49483b72adffe8e89a0adc46407))



## [12.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-obfuscation-v11.0.0..libdd-trace-obfuscation-v12.0.0) - 2026-10-28

### Fixed

- Admit URLs the rewrite replaces with "?" ([#2528](https://github.com/datadog/libdatadog/issues/2528)) - ([0cd24c2](https://github.com/datadog/libdatadog/commit/0cd24c22d593fa39b3b107592bca186ad2256304))



## [11.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-obfuscation-v10.0.0..libdd-trace-obfuscation-v11.0.0) - 2026-10-23

### Added

- Add basic no_std to libdd-common ([#2638](https://github.com/datadog/libdatadog/issues/2638)) - ([d0dd0a2](https://github.com/datadog/libdatadog/commit/d0dd0a21ffca664d7c6a0798dd8c178234fd6750))
- Follow the full sql config in CSS obfuscation ([#2535](https://github.com/datadog/libdatadog/issues/2535)) - ([278117f](https://github.com/datadog/libdatadog/commit/278117feead185ad0f97863ee19af7e2b99ddfca))
- Add v1-native span obfuscation ([#2565](https://github.com/datadog/libdatadog/issues/2565)) - ([75d4447](https://github.com/datadog/libdatadog/commit/75d4447eb19cac5b1f0337fccf85f34d08af6c36))

### Fixed

- Most doc warnings ([#2289](https://github.com/datadog/libdatadog/issues/2289)) - ([f52ab62](https://github.com/datadog/libdatadog/commit/f52ab62fdaa1acc0ca9e8812a9e9468cc59af6b5))



## [10.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-obfuscation-v9.0.0..libdd-trace-obfuscation-v10.0.0) - 2026-10-02

### Added

- Make json transforms caller-provided ([#2548](https://github.com/datadog/libdatadog/issues/2548)) - ([9eed262](https://github.com/datadog/libdatadog/commit/9eed262f4dcf85c1b65ab659070ff3430bc5a5a2))

### Changed

- Update workspace to Rust 2024 edition ([#2575](https://github.com/datadog/libdatadog/issues/2575)) - ([620a212](https://github.com/datadog/libdatadog/commit/620a212fc91e128234f48b29d657c71d6ad5caed))

### Fixed

- Revert changes that made /info un-parsable ([#2586](https://github.com/datadog/libdatadog/issues/2586)) - ([8040933](https://github.com/datadog/libdatadog/commit/804093337c593c6e9134c494470749bd8e8a1af1))



## [9.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-obfuscation-v8.0.0..libdd-trace-obfuscation-v9.0.0) - 2026-09-24

### Added

- Refactor agent's /info obfuscation config format ([#2490](https://github.com/datadog/libdatadog/issues/2490)) - ([45009c2](https://github.com/datadog/libdatadog/commit/45009c22401ccf5821a5315fb128a37b664018f7))

### Changed

- Move all remaining external deps to workspace-level dependencies ([#2476](https://github.com/datadog/libdatadog/issues/2476)) - ([ea4379c](https://github.com/datadog/libdatadog/commit/ea4379c9ca0dd024c7a3ed5c497fa8e117018d6a))

### Fixed

- Harden agentless config setters and parse obfuscation config once ([#2474](https://github.com/datadog/libdatadog/issues/2474)) - ([c0341fa](https://github.com/datadog/libdatadog/commit/c0341fa19d061fd83fd4bb6303e7a31cc80f0b62))
- Keep URLs whose path or fragment holds a bracket ([#2527](https://github.com/datadog/libdatadog/issues/2527)) - ([d644447](https://github.com/datadog/libdatadog/commit/d6444472d0610d7769ba9d9d50c8b35ebde19155))
- Stop forcing serde_json/preserve_order on dependents ([#2529](https://github.com/datadog/libdatadog/issues/2529)) - ([3c2afd0](https://github.com/datadog/libdatadog/commit/3c2afd0cabe165c97c6f0eefa7a667352cec14dc))
- Prevent crash and cap recursion in SQL/HTTP obfuscation ([#2441](https://github.com/datadog/libdatadog/issues/2441)) - ([8b0fa65](https://github.com/datadog/libdatadog/commit/8b0fa6509291f185d15ecf08d282a09655cff745))



## [8.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-obfuscation-v7.0.0..libdd-trace-obfuscation-v8.0.0) - 2026-09-08

### Added

- Obfuscate v04 spans in agentless context ([#2418](https://github.com/datadog/libdatadog/issues/2418)) - ([0265610](https://github.com/datadog/libdatadog/commit/026561026770a138f567e6c552e5df3a88cf1c18))

### Changed

- Migrate HTTP & networking deps to workspace level (phase 4bis) ([#2350](https://github.com/datadog/libdatadog/issues/2350)) - ([55cdf67](https://github.com/datadog/libdatadog/commit/55cdf67b720b7df427b1febd147b0f72d486167f))

### Fixed

- Scan all span meta for credit-card obfuscation ([#2472](https://github.com/datadog/libdatadog/issues/2472)) - ([7d0d04f](https://github.com/datadog/libdatadog/commit/7d0d04f15b0f93aa7b66df44d24fbd19ca925a82))



## [7.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-obfuscation-v6.0.0..libdd-trace-obfuscation-v7.0.0) - 2026-08-25

### Changed

- Bump `libdd-trace-protobuf` to a new major version (`^4.0.1` → `^5.0.0`)
- Bump `libdd-trace-utils` to a new major version (`^10.1.0` → `^11.0.0`)

## [6.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-obfuscation-v5.0.0..libdd-trace-obfuscation-v6.0.0) - 2026-08-17

### Changed

- Update nightly ([#2281](https://github.com/datadog/libdatadog/issues/2281)) - ([ddef629](https://github.com/datadog/libdatadog/commit/ddef629242c5288137987a1babfee0c588fe2533))
- Migrate to workspace dependencies, phase 4 ([#2296](https://github.com/datadog/libdatadog/issues/2296)) - ([3c4c095](https://github.com/datadog/libdatadog/commit/3c4c0952c016b3b156d8a82ec27eeb515079d286))
- Moving to workspace-level dependencies, phase 2 ([#2270](https://github.com/datadog/libdatadog/issues/2270)) - ([caa732f](https://github.com/datadog/libdatadog/commit/caa732f3fe7c82a347813ba36686e039d29981a3))
- Consolidate core dependencies at workspace level (phase 1) ([#2253](https://github.com/datadog/libdatadog/issues/2253)) - ([15899df](https://github.com/datadog/libdatadog/commit/15899dfe754d12186ce7db72f0ff41c1920d52ec))

### Fixed

- New clippy lints ([#2219](https://github.com/datadog/libdatadog/issues/2219)) - ([e026a3c](https://github.com/datadog/libdatadog/commit/e026a3c76cfdd1959e4e1e30b7d234eeffe830c6))



## [5.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-obfuscation-v4.0.0..libdd-trace-obfuscation-v5.0.0) - 2026-07-07

### Changed

- Skip slow miri tests ([#2188](https://github.com/datadog/libdatadog/issues/2188)) - ([4b66bd6](https://github.com/datadog/libdatadog/commit/4b66bd62c4d39184c68a58d576d7955f1fb51aaa))

### Fixed

- Update anyhow for unsoundness ([#2186](https://github.com/datadog/libdatadog/issues/2186)) - ([f8b9cc1](https://github.com/datadog/libdatadog/commit/f8b9cc1d8db5cf69a070588fa6b728a75842653a))



## [4.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-obfuscation-v3.1.0..libdd-trace-obfuscation-v4.0.0) - 2026-06-08

### Changed

- Bump msrv to 1.87.0 ([#2017](https://github.com/datadog/libdatadog/issues/2017)) - ([276039d](https://github.com/datadog/libdatadog/commit/276039da8897a8e9e83ed3162912792f2241c5d7))



## [3.1.0](https://github.com/datadog/libdatadog/compare/libdd-trace-obfuscation-v3.0.0..libdd-trace-obfuscation-v3.1.0) - 2026-05-22

### Fixed

- Cargo clippy fix with all lints ([#1947](https://github.com/datadog/libdatadog/issues/1947)) - ([ec55449](https://github.com/datadog/libdatadog/commit/ec55449ab4fad3fb6b224ff9d4235f42cfa3cc28))



## [3.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-obfuscation-v2.0.0..libdd-trace-obfuscation-v3.0.0) - 2026-05-18

### Added

- Feature parity on span obfuscation [APMSP-2671] ([#1788](https://github.com/datadog/libdatadog/issues/1788)) - ([102231d](https://github.com/datadog/libdatadog/commit/102231d7f0f35a4e57b18452f0dfbf5d3d97517d))
- Feature parity on sql obfuscation [APMSP-2667] ([#1708](https://github.com/datadog/libdatadog/issues/1708)) - ([c664ed7](https://github.com/datadog/libdatadog/commit/c664ed7c8230c4249151e0a133f1988ccbfb454f))
- Integrate obfuscation to the stats exporter [APMSP-2764] ([#1819](https://github.com/datadog/libdatadog/issues/1819)) - ([540f186](https://github.com/datadog/libdatadog/commit/540f18646d58bd18984990fbed85254b3678ac7f))
- Added regex-lite feature ([#1939](https://github.com/datadog/libdatadog/issues/1939)) - ([58b86d5](https://github.com/datadog/libdatadog/commit/58b86d5a1b2dc43be98eb9568ec734c259a430a7))

### Changed

- Clippy ([#1889](https://github.com/datadog/libdatadog/issues/1889)) - ([2d2bc4f](https://github.com/datadog/libdatadog/commit/2d2bc4fb7de47792b907b6cf279ea7c39604456a))

### Fixed

- Gate libdd-common TLS features in obfuscation and capabilities-impl ([#1872](https://github.com/datadog/libdatadog/issues/1872)) - ([986aab5](https://github.com/datadog/libdatadog/commit/986aab55cb7941d8453dffb59d35a70599d08665))



## [2.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-obfuscation-v1.0.1..libdd-trace-obfuscation-v2.0.0) - 2026-03-25

### Changed
- Fix previous version.


## [1.0.1](https://github.com/datadog/libdatadog/compare/libdd-trace-obfuscation-v1.0.0..libdd-trace-obfuscation-v1.0.1) - 2026-03-16

### Changed

- Update dependencies ([#1734](https://github.com/DataDog/libdatadog/issues/1734)) - ([38dd71b](https://github.com/DataDog/libdatadog/commit/38dd71bd6fdac45ecab3d74ce1b4a827abae794a))


## 1.0.0 - 2025-12-09

Initial release.
