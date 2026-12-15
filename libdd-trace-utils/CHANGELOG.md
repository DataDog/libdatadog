# Changelog



## [17.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-utils-v16.0.0..libdd-trace-utils-v17.0.0) - 2026-12-15

### Added

- Extract host identity modules into libdd-host-identity ([#2862](https://github.com/datadog/libdatadog/issues/2862)) - ([3f992e6](https://github.com/datadog/libdatadog/commit/3f992e63a3156a3b16100f624e5352a0afd008e4))
- Feature gate libdd-networking dep ([#2958](https://github.com/datadog/libdatadog/issues/2958)) - ([b7173a3](https://github.com/datadog/libdatadog/commit/b7173a354d2f6030f2976bb613f830b2353cd0ba))
- V1 trace builder and send FFI for tracers ([#2311](https://github.com/datadog/libdatadog/issues/2311)) - ([2be3260](https://github.com/datadog/libdatadog/commit/2be326050b04425d52db1006454539365ba66eb3))
- Add mutable span and trace chunk traits ([#2774](https://github.com/datadog/libdatadog/issues/2774)) - ([29973c7](https://github.com/datadog/libdatadog/commit/29973c79bee29283025e4ae95dd5350955a311a8))
- Add read-only span and trace chunk traits ([#2654](https://github.com/datadog/libdatadog/issues/2654)) - ([ac6320b](https://github.com/datadog/libdatadog/commit/ac6320b454a17435dbc83924064beba115e8f4c9))
- Add heap-based slab allocator ([#3020](https://github.com/datadog/libdatadog/issues/3020)) - ([0fcb7ac](https://github.com/datadog/libdatadog/commit/0fcb7acc81891671aec470bb20c7ac234d4dacd3))
- Send V1 payloads to the agentless intake as protobuf ([#2846](https://github.com/datadog/libdatadog/issues/2846)) - ([5a1de1c](https://github.com/datadog/libdatadog/commit/5a1de1c2b3c16ae873142b6bcb855cb320273de3))
- Stabilize vec_map benchmarks ([#2976](https://github.com/datadog/libdatadog/issues/2976)) - ([c530d24](https://github.com/datadog/libdatadog/commit/c530d24acbe1f698cd89de2d6b9c1f93b95df285))
- More group with less samples, and agents.md doc to make future benches rationally thought ([#2900](https://github.com/datadog/libdatadog/issues/2900)) - ([31af5b8](https://github.com/datadog/libdatadog/commit/31af5b861893a64eebf6b991a1a2c553b5fb8930))
- Add libdd-regex crate with the regex engine facade ([#2783](https://github.com/datadog/libdatadog/issues/2783)) - ([863dd1d](https://github.com/datadog/libdatadog/commit/863dd1deba35a6415026c185a6e2d0fb9f008858))

### Changed

- Remove if-let chain clippy lint skip for core owned crates ([#2759](https://github.com/datadog/libdatadog/issues/2759)) - ([b6ec984](https://github.com/datadog/libdatadog/commit/b6ec984212da57d8ec957e80865a9b386e3bcc2a))
- Extract libdd-networking ([#2770](https://github.com/datadog/libdatadog/issues/2770)) - ([b5a4992](https://github.com/datadog/libdatadog/commit/b5a49924a1d8abaf2837753f46f85bc1791bd23b))
- Optimize v0.4 msgpack decoding and SpanConcentrator hot paths ([#2942](https://github.com/datadog/libdatadog/issues/2942)) - ([9cee53a](https://github.com/datadog/libdatadog/commit/9cee53a542d788707e3ac409a0084a0d88dc247f))
- Reuse payload-scoped ScratchBump in V1 downgrade encoders ([#3064](https://github.com/datadog/libdatadog/issues/3064)) - ([901e94a](https://github.com/datadog/libdatadog/commit/901e94a98c94381e04e2629175ca40c506533ed1))
- Share V1 downgrade attribute flattening and dedup helpers ([#3060](https://github.com/datadog/libdatadog/issues/3060)) - ([1c52740](https://github.com/datadog/libdatadog/commit/1c527400bb9fb1a70c1299dd194ff916a3feebfc))
- Skip dedup and promoted-key re-filtering on scalar-only spans ([#3058](https://github.com/datadog/libdatadog/issues/3058)) - ([a74b97d](https://github.com/datadog/libdatadog/commit/a74b97da5245fce46a0b94449444f4bd9a6897d1))
- Avoid intermediate Vec allocations in JSON V1 serializers ([#3054](https://github.com/datadog/libdatadog/issues/3054)) - ([c617b7d](https://github.com/datadog/libdatadog/commit/c617b7d62299fc429e604bde4003bb1adaee519f))
- Borrow scalar attribute keys, values, and bytes in V1 downgrade ([#3057](https://github.com/datadog/libdatadog/issues/3057)) - ([42becf2](https://github.com/datadog/libdatadog/commit/42becf238316384a847c83ca6e264394c32d00b7))
- Remove per-span HashSet allocations in JSON log V1 encoder ([#3055](https://github.com/datadog/libdatadog/issues/3055)) - ([8181122](https://github.com/datadog/libdatadog/commit/81811221cab6f0b12dbe0cfe39b39b2bf2663ea2))
- Cover Bytes/Array/KeyValueList in V1 integration tests ([#2892](https://github.com/datadog/libdatadog/issues/2892)) - ([b634cc8](https://github.com/datadog/libdatadog/commit/b634cc81acd6d18f41bd9d30ea16a26cb53dfcec))
- Rename libdd-common to libdd-types ([#2930](https://github.com/datadog/libdatadog/issues/2930)) - ([293742f](https://github.com/datadog/libdatadog/commit/293742f96c434424b2c20ddce16a1993293da7a0))
- Skip safe-path tests under miri ([#2941](https://github.com/datadog/libdatadog/issues/2941)) - ([6872d4a](https://github.com/datadog/libdatadog/commit/6872d4adcbca36eb12af6b86e77020ae50896c1c))
- Decouple libdd-networking from libdd-host-identity ([#2864](https://github.com/datadog/libdatadog/issues/2864)) - ([7aec360](https://github.com/datadog/libdatadog/commit/7aec36023e0ea3e2272757da721ccb5d25aa79db))
- Fix initial version so the crates can be published ([#2915](https://github.com/datadog/libdatadog/issues/2915)) - ([3e62b8e](https://github.com/datadog/libdatadog/commit/3e62b8e5440749c86dcbd8784506576e0e367ef7))
- Make benchmarks and tests faster ([#2861](https://github.com/datadog/libdatadog/issues/2861)) - ([b53eaef](https://github.com/datadog/libdatadog/commit/b53eaefa4f61ce2e2950f9834a7b61c86e0b8d40))

### Fixed

- Emit configured global tags as resource attributes ([#2726](https://github.com/datadog/libdatadog/issues/2726)) - ([720d059](https://github.com/datadog/libdatadog/commit/720d059ca0f38e41b9133e6aac8b0b3045b507fd))
- Normalize agentless V1 traces and fix the intake URL ([#2879](https://github.com/datadog/libdatadog/issues/2879)) - ([2163bc1](https://github.com/datadog/libdatadog/commit/2163bc1bc739f6e4e59c74142e8ffdcf387c361a))
- Match the agent's V1 normalizer ([#2934](https://github.com/datadog/libdatadog/issues/2934)) - ([483deb8](https://github.com/datadog/libdatadog/commit/483deb870dfb935d10f7e16af52ebf354b00b327))
- Repair invalid UTF-8 in the v1 decoder ([#2960](https://github.com/datadog/libdatadog/issues/2960)) - ([e8fa326](https://github.com/datadog/libdatadog/commit/e8fa326e00c80a9898710c946a5809111c2e8813))
- Coalesce V1 payloads from interleaved runtimes ([#2874](https://github.com/datadog/libdatadog/issues/2874)) - ([49d7bca](https://github.com/datadog/libdatadog/commit/49d7bcaf85776321bd1cb3d6ac428c7159aa4fb2))
- Count two items per element in v0.4→V1 span event array attributes ([#2840](https://github.com/datadog/libdatadog/issues/2840)) - ([e7637a5](https://github.com/datadog/libdatadog/commit/e7637a50430544329180f56e57b99981835e9f8c))
- Accept float32-encoded doubles in the v1 decoder ([#2839](https://github.com/datadog/libdatadog/issues/2839)) - ([275cd7f](https://github.com/datadog/libdatadog/commit/275cd7fe230f27e38418e5b495ba0f4ad7717b9c))



## [16.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-utils-v15.0.0..libdd-trace-utils-v16.0.0) - 2026-10-28

### Changed

- Preparatory cleanup for restructure ([#2722](https://github.com/datadog/libdatadog/issues/2722)) - ([87970b5](https://github.com/datadog/libdatadog/commit/87970b50f5b7c6cf4379ad5c461811336513d300))
- Bump MSRV from 1.87.0 to 1.91.1 ([#2734](https://github.com/datadog/libdatadog/issues/2734)) - ([1c6b398](https://github.com/datadog/libdatadog/commit/1c6b398b6caf0cfa2deaf1f493c08248719f2dc4))

### Fixed

- Bump zstd to 0.14.3 for RUSTSEC-2026-0391 ([#2731](https://github.com/datadog/libdatadog/issues/2731)) - ([8ff2e32](https://github.com/datadog/libdatadog/commit/8ff2e32bd1e2e00bf2f1807f7388c84f040ea214))



## [15.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-utils-v14.0.0..libdd-trace-utils-v15.0.0) - 2026-10-23

### Added

- Add basic no_std to libdd-common ([#2638](https://github.com/datadog/libdatadog/issues/2638)) - ([d0dd0a2](https://github.com/datadog/libdatadog/commit/d0dd0a21ffca664d7c6a0798dd8c178234fd6750))
- Mark native trace exports with _dd.sdk.otlp_export ([#2636](https://github.com/datadog/libdatadog/issues/2636)) - ([7032fc6](https://github.com/datadog/libdatadog/commit/7032fc62f94e56de36a3915e694b1e998f7ac6d0))
- Add v1-native span obfuscation ([#2565](https://github.com/datadog/libdatadog/issues/2565)) - ([75d4447](https://github.com/datadog/libdatadog/commit/75d4447eb19cac5b1f0337fccf85f34d08af6c36))
- Wire v1 payload to the trace exporter and add v1 pooling ([#2558](https://github.com/datadog/libdatadog/issues/2558)) - ([1967b81](https://github.com/datadog/libdatadog/commit/1967b8144736556a245d4f4b55eba41372752f45))
- Adjust bechmark job for vecmap ([#2664](https://github.com/datadog/libdatadog/issues/2664)) - ([9475588](https://github.com/datadog/libdatadog/commit/9475588aadbc8121cc557a2cc33399f97a6b99b3))

### Changed

- Check doc warnings in ci ([#2695](https://github.com/datadog/libdatadog/issues/2695)) - ([84bd289](https://github.com/datadog/libdatadog/commit/84bd289eeeba579f1a619acbac67de23800ee0ee))
- Move AttributeValue into new libdd-trace-model crate ([#2644](https://github.com/datadog/libdatadog/issues/2644)) - ([ce77b3f](https://github.com/datadog/libdatadog/commit/ce77b3f5a60fa61f4bb4394f917b5d9d8949dc0a))
- Optimize the deduplication operation ([#2661](https://github.com/datadog/libdatadog/issues/2661)) - ([55c03c1](https://github.com/datadog/libdatadog/commit/55c03c162cb7c7cc6eec37ad051b509b2dd1be3c))
- Use stack allocation instead of the global allocator for small maps ([#2672](https://github.com/datadog/libdatadog/issues/2672)) - ([a5d1168](https://github.com/datadog/libdatadog/commit/a5d1168a84f888ce40032ee82d40f034ba63d3a2))
- Fix last doc lints ([#2694](https://github.com/datadog/libdatadog/issues/2694)) - ([3e4a453](https://github.com/datadog/libdatadog/commit/3e4a4532fb7f79eebfb6daef022a2d0c6772a560))

### Fixed

- Reject unfollowed redirects ([#2651](https://github.com/datadog/libdatadog/issues/2651)) - ([bbe81f7](https://github.com/datadog/libdatadog/commit/bbe81f75ae8dc58c607d6d5b1af1c3649d372d26))
- Span_pool allocation benches were running at ci sampling defaults ([#2718](https://github.com/datadog/libdatadog/issues/2718)) - ([8903b3b](https://github.com/datadog/libdatadog/commit/8903b3bd61cdddd17e8abe441867db38335e9ef5))
- Most doc warnings - semantic changes ([#2547](https://github.com/datadog/libdatadog/issues/2547)) - ([a887c16](https://github.com/datadog/libdatadog/commit/a887c1644be7b7b44829fcf71ed5e6058ae8d67e))
- Most doc warnings ([#2289](https://github.com/datadog/libdatadog/issues/2289)) - ([f52ab62](https://github.com/datadog/libdatadog/commit/f52ab62fdaa1acc0ca9e8812a9e9468cc59af6b5))



## [14.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-utils-v13.0.0..libdd-trace-utils-v14.0.0) - 2026-10-02

### Added

- Add _dd.sdk.otlp_export and datadog.sdk.semantics OTLP resource attributes ([#2603](https://github.com/datadog/libdatadog/issues/2603)) - ([ab1c67a](https://github.com/datadog/libdatadog/commit/ab1c67af6fd5bf28f9b79ac1cc37d0caee849344))
- Add mutable metadata ([#2545](https://github.com/datadog/libdatadog/issues/2545)) - ([823002e](https://github.com/datadog/libdatadog/commit/823002e431dff914aa7332d2647ec73d0537f9f3))

### Changed

- Update workspace to Rust 2024 edition ([#2575](https://github.com/datadog/libdatadog/issues/2575)) - ([620a212](https://github.com/datadog/libdatadog/commit/620a212fc91e128234f48b29d657c71d6ad5caed))



## [13.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-utils-v12.0.0..libdd-trace-utils-v13.0.0) - 2026-09-24

### Added

- OTLP gRPC trace export ([#2171](https://github.com/datadog/libdatadog/issues/2171)) - ([a2a1dfb](https://github.com/datadog/libdatadog/commit/a2a1dfbd962598f4cd684cc17f0e90d07fa4dd4f))
- Add v1-native OTLP encoder brick ([#2369](https://github.com/datadog/libdatadog/issues/2369)) - ([c56ed37](https://github.com/datadog/libdatadog/commit/c56ed37dadc770da9e597a6c9d0ca875e134fc91))

### Changed

- Solve cargo deny [APMSP-3884] ([#2318](https://github.com/datadog/libdatadog/issues/2318)) - ([b3be49d](https://github.com/datadog/libdatadog/commit/b3be49db79f93ac282e49e1b88f81d24d32040b6))
- Bench the actual path used by the trace exporter ([#2512](https://github.com/datadog/libdatadog/issues/2512)) - ([817cf82](https://github.com/datadog/libdatadog/commit/817cf820879a76fdd8eeb3ecb47e04e8f8ecbd6c))
- Write agentless JSON directly ([#2454](https://github.com/datadog/libdatadog/issues/2454)) - ([132842f](https://github.com/datadog/libdatadog/commit/132842f1885b71a1c5f865a99329a920199e1895))
- Encode agentless IDs without formatting ([#2452](https://github.com/datadog/libdatadog/issues/2452)) - ([513a0ae](https://github.com/datadog/libdatadog/commit/513a0ae6f22e04d4aa7475c1acb2512d4d754e47))
- Use pooled spans on the send path ([#2382](https://github.com/datadog/libdatadog/issues/2382)) - ([286813f](https://github.com/datadog/libdatadog/commit/286813fc377c1f7a8ff0fe2739ac3648d6f5ffa3))
- Move all remaining external deps to workspace-level dependencies ([#2476](https://github.com/datadog/libdatadog/issues/2476)) - ([ea4379c](https://github.com/datadog/libdatadog/commit/ea4379c9ca0dd024c7a3ed5c497fa8e117018d6a))

### Fixed

- Use potential dedupe in otlp serialization path ([#2531](https://github.com/datadog/libdatadog/issues/2531)) - ([f0dc1a6](https://github.com/datadog/libdatadog/commit/f0dc1a63a43c71089d75785de1387dcc09dcb03d))
- Add forgotten css to agentless v1 encoder ([#2557](https://github.com/datadog/libdatadog/issues/2557)) - ([c3e638d](https://github.com/datadog/libdatadog/commit/c3e638db5bed7007d01691fa68539279d3bdb86c))
- Benchmark was doing many samples for deterministic heap usage ([#2465](https://github.com/datadog/libdatadog/issues/2465)) - ([441cdcf](https://github.com/datadog/libdatadog/commit/441cdcf2fa14ac2b0a75df3f901a219eda2cc705))



## [12.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-utils-v11.0.0..libdd-trace-utils-v12.0.0) - 2026-09-08

### Added

- Emit native trace export telemetry ([#2338](https://github.com/datadog/libdatadog/issues/2338)) - ([1887a57](https://github.com/datadog/libdatadog/commit/1887a57ca4564b1aacc9270622a896f14c3250de))
- Add agentless stats export ([#2309](https://github.com/datadog/libdatadog/issues/2309)) - ([8c3d06b](https://github.com/datadog/libdatadog/commit/8c3d06ba9ff2a61f656782d59b1be00f09138e26))
- Add runtime-independent agentless sending ([#2389](https://github.com/datadog/libdatadog/issues/2389)) - ([4cfd390](https://github.com/datadog/libdatadog/commit/4cfd390c26275689456a8bd7db26d37601d232d7))
- Add v1-native JSON log encoder brick ([#2371](https://github.com/datadog/libdatadog/issues/2371)) - ([789b10f](https://github.com/datadog/libdatadog/commit/789b10f6c94d92437e473151eb690df97a02d82e))
- Add v1-native agentless JSON encoder brick ([#2370](https://github.com/datadog/libdatadog/issues/2370)) - ([b15bd22](https://github.com/datadog/libdatadog/commit/b15bd22b7499aaffdf65a51863900384cf8917c4))
- Add from owned to SpanText ([#2403](https://github.com/datadog/libdatadog/issues/2403)) - ([39590c6](https://github.com/datadog/libdatadog/commit/39590c6fb599919eb56eaf829af78c10c7346474))

### Changed

- Migrate HTTP & networking deps to workspace level (phase 4bis) ([#2350](https://github.com/datadog/libdatadog/issues/2350)) - ([55cdf67](https://github.com/datadog/libdatadog/commit/55cdf67b720b7df427b1febd147b0f72d486167f))

### Fixed

- Align zstd behavior across targets ([#2400](https://github.com/datadog/libdatadog/issues/2400)) - ([a25619e](https://github.com/datadog/libdatadog/commit/a25619e4a6c6ad6f458faca3f29e5548a70bce41))
- Read OTel HTTP names for the status and method dimensions ([#2323](https://github.com/datadog/libdatadog/issues/2323)) - ([c172290](https://github.com/datadog/libdatadog/commit/c1722904796778e193703397dcd516c2bbf6f577))
- Use vec map dedup when serializing ([#2422](https://github.com/datadog/libdatadog/issues/2422)) - ([7327f30](https://github.com/datadog/libdatadog/commit/7327f3049c281090f7cce7830b9430206fba11cf))



## [11.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-utils-v10.1.0..libdd-trace-utils-v11.0.0) - 2026-08-25

### Added

- Use zrip for wasm targets ([#2386](https://github.com/datadog/libdatadog/issues/2386)) - ([9d6b2ff](https://github.com/datadog/libdatadog/commit/9d6b2ffb3d86bb052a822a5e9a9bcfeb62514983))

### Fixed

- Fix forward compatibility for string streaming ([#2295](https://github.com/datadog/libdatadog/issues/2295)) - ([24022a9](https://github.com/datadog/libdatadog/commit/24022a96fb4410d7931bf4fc50b848f7c5e3024e))



## [10.1.0](https://github.com/datadog/libdatadog/compare/libdd-trace-utils-v10.0.0..libdd-trace-utils-v10.1.0) - 2026-08-17

### Added

- Adds new attributes to OTLP trace metrics export ([#2316](https://github.com/datadog/libdatadog/issues/2316)) - ([0b8ca65](https://github.com/datadog/libdatadog/commit/0b8ca652d3dde2db589324ec71d8f100a8285887))
- Add v1 isolated bricks for trace exporter ([#2280](https://github.com/datadog/libdatadog/issues/2280)) - ([7ba36d7](https://github.com/datadog/libdatadog/commit/7ba36d7a2ea868e2c0a6a9e68c9583acc2bbda74))



## [10.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-utils-v9.0.0..libdd-trace-utils-v10.0.0) - 2026-08-07

### Added

- Add compression option for agentless export ([#2205](https://github.com/datadog/libdatadog/issues/2205)) - ([fd59f6d](https://github.com/datadog/libdatadog/commit/fd59f6da4cb6b40e2040b3d15d5fb354b29367ba))
- Add instrumentation scope metadata ([#2235](https://github.com/datadog/libdatadog/issues/2235)) - ([a7ec21d](https://github.com/datadog/libdatadog/commit/a7ec21d8e135fed13515dd612a31df5808144691))
- Implement additional metric tags in libdd-trace-stats ([#2170](https://github.com/datadog/libdatadog/issues/2170)) - ([63ecad5](https://github.com/datadog/libdatadog/commit/63ecad56152f675fb74761d60adf5a861dafb1e1))
- Add v1 decoder ([#2174](https://github.com/datadog/libdatadog/issues/2174)) - ([d7980db](https://github.com/datadog/libdatadog/commit/d7980db6be51fe821f4547512bc51d67654b99a9))
- Add encoder v1 to v04 + refactor ([#2145](https://github.com/datadog/libdatadog/issues/2145)) - ([407f8f2](https://github.com/datadog/libdatadog/commit/407f8f238621508bfd5a10ac846ec36c9c2045e2))

### Changed

- Update nightly ([#2281](https://github.com/datadog/libdatadog/issues/2281)) - ([ddef629](https://github.com/datadog/libdatadog/commit/ddef629242c5288137987a1babfee0c588fe2533))
- Make conversion from RemoteConfigProduct back and forth generally available ([#2325](https://github.com/datadog/libdatadog/issues/2325)) - ([ea75b04](https://github.com/datadog/libdatadog/commit/ea75b04c3547037937730a14cf8a72a5ebf702d7))
- Split generic TracerHeaderTags ([#2279](https://github.com/datadog/libdatadog/issues/2279)) - ([79eff2f](https://github.com/datadog/libdatadog/commit/79eff2fa1f9866441309ca28a648529206e60f97))
- Migrate to workspace dependencies, phase 4 ([#2296](https://github.com/datadog/libdatadog/issues/2296)) - ([3c4c095](https://github.com/datadog/libdatadog/commit/3c4c0952c016b3b156d8a82ec27eeb515079d286))
- Migrate to workspace dependencies, phase 3 ([#2283](https://github.com/datadog/libdatadog/issues/2283)) - ([f73e8ae](https://github.com/datadog/libdatadog/commit/f73e8ae5997d54860984ad8e155fa9fa257d9263))
- Moving to workspace-level dependencies, phase 2 ([#2270](https://github.com/datadog/libdatadog/issues/2270)) - ([caa732f](https://github.com/datadog/libdatadog/commit/caa732f3fe7c82a347813ba36686e039d29981a3))
- Consolidate core dependencies at workspace level (phase 1) ([#2253](https://github.com/datadog/libdatadog/issues/2253)) - ([15899df](https://github.com/datadog/libdatadog/commit/15899dfe754d12186ce7db72f0ff41c1920d52ec))

### Fixed

- Apply SpanLink flags masking when v0.5 json encoding ([#2314](https://github.com/datadog/libdatadog/issues/2314)) - ([01f18d5](https://github.com/datadog/libdatadog/commit/01f18d500303c774b45543026e6d651c97d6bb33))
- Expose HttpClientCapability in remote config ([#2252](https://github.com/datadog/libdatadog/issues/2252)) - ([43156bb](https://github.com/datadog/libdatadog/commit/43156bbe53c026fdeeaeb3777cb9d4054507a250))
- Serialize v0.5 span links and events into meta ([#980](https://github.com/datadog/libdatadog/issues/980)) - ([ade7821](https://github.com/datadog/libdatadog/commit/ade7821b1633dea675a1c92c58b176e3de081a35))



## [9.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-utils-v8.0.0..libdd-trace-utils-v9.0.0) - 2026-07-07

### Added

- Add agentless export ([#2081](https://github.com/datadog/libdatadog/issues/2081)) - ([48b8243](https://github.com/datadog/libdatadog/commit/48b8243418426ed881173fa184a619962d7aa69f))
- Add stdout log trace exporter ([#2074](https://github.com/datadog/libdatadog/issues/2074)) - ([c2751ef](https://github.com/datadog/libdatadog/commit/c2751eff7036159127ec52c69130eebf7d9a5a97))
- OTLP HTTP/protobuf trace export ([#2115](https://github.com/datadog/libdatadog/issues/2115)) - ([4e8e6cc](https://github.com/datadog/libdatadog/commit/4e8e6cc8c0fe083089cc8e57f0fd26667f29941c))
- Export client-computed span stats as OTLP trace metrics ([#2067](https://github.com/datadog/libdatadog/issues/2067)) - ([cc2d696](https://github.com/datadog/libdatadog/commit/cc2d6963073a6f5f37c31c4429b805760e836906))
- CSS Trace Filters ([#1985](https://github.com/datadog/libdatadog/issues/1985)) - ([2842d90](https://github.com/datadog/libdatadog/commit/2842d906c6f6596fd589d85767038cec3f646d37))
- Change buffer foundation ([#2046](https://github.com/datadog/libdatadog/issues/2046)) - ([693406c](https://github.com/datadog/libdatadog/commit/693406cc108379b3923751f9c3c0267a24f00845))
- Export OTLP spans with attribute-level OTel compatibility ([#2091](https://github.com/datadog/libdatadog/issues/2091)) - ([c690b5e](https://github.com/datadog/libdatadog/commit/c690b5e43ccdf5ff84566db4447d416ac8c48ea8))
- Add v1 span and its encoder ([#2039](https://github.com/datadog/libdatadog/issues/2039)) - ([c7fbf3a](https://github.com/datadog/libdatadog/commit/c7fbf3aa843d3256d353e7aeec13dfb0a8c1f120))
- Change buffer implementation ([#2055](https://github.com/datadog/libdatadog/issues/2055)) - ([a21b946](https://github.com/datadog/libdatadog/commit/a21b946af7163968906f2730e93e6f56b9051257))

### Changed

- Replace slot index with span_id, fix segment isolation ([#2105](https://github.com/datadog/libdatadog/issues/2105)) - ([5bbf425](https://github.com/datadog/libdatadog/commit/5bbf425da51d69adf655ab5042a68bcedac8d047))
- Skip slow miri tests ([#2188](https://github.com/datadog/libdatadog/issues/2188)) - ([4b66bd6](https://github.com/datadog/libdatadog/commit/4b66bd62c4d39184c68a58d576d7955f1fb51aaa))
- Use VecMap for `meta`, `metrics` and `meta_struct` for v04 spans ([#2043](https://github.com/datadog/libdatadog/issues/2043)) - ([74284ca](https://github.com/datadog/libdatadog/commit/74284cac76e9e6f8e4085b0029c851ec8d47b2f4))
- Submit p0 telemetry in stats ([#2130](https://github.com/datadog/libdatadog/issues/2130)) - ([54bd386](https://github.com/datadog/libdatadog/commit/54bd38625350d27000653278cb2dd835005157da))
- Add V05 msgpack decode microbenchmark ([#2127](https://github.com/datadog/libdatadog/issues/2127)) - ([ade9d96](https://github.com/datadog/libdatadog/commit/ade9d96eb908b1bcfa224263efb695964130101c))
- Add VecMap microbenchmarks ([#2126](https://github.com/datadog/libdatadog/issues/2126)) - ([cd90e50](https://github.com/datadog/libdatadog/commit/cd90e50a5b067cf77a3e06641d838bc4c6b62aba))
- Update protobufs to be in sync with datadog-agent ([#2180](https://github.com/datadog/libdatadog/issues/2180)) - ([b02d454](https://github.com/datadog/libdatadog/commit/b02d454576034ea56becbd61411ff2f831a89562))
- Fix timeouts on heavily contended scenarios ([#2093](https://github.com/datadog/libdatadog/issues/2093)) - ([e780619](https://github.com/datadog/libdatadog/commit/e780619d5e0626a8cc161c4cb848057fbbe13533))

### Fixed

- Mark decoded span maps as deduped ([#2110](https://github.com/datadog/libdatadog/issues/2110)) - ([8907887](https://github.com/datadog/libdatadog/commit/8907887c56605bee49b2ee06040bda1aea99ec47))



## [8.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-utils-v7.0.0..libdd-trace-utils-v8.0.0) - 2026-06-08

### Changed

- Avoid Clone bound from dedup ([#2069](https://github.com/datadog/libdatadog/issues/2069)) - ([93e9723](https://github.com/datadog/libdatadog/commit/93e97238020b5cf1165b2583ec555d58307af3c1))



## [7.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-utils-v6.0.1..libdd-trace-utils-v7.0.0) - 2026-06-05

### Added

- Add dedup convenience to VecMap ([#2049](https://github.com/datadog/libdatadog/issues/2049)) - ([331b904](https://github.com/datadog/libdatadog/commit/331b90444aff0db70d37bc2d507056f19881633b))

### Changed

- Revert add from_string to span text ([#2011](https://github.com/datadog/libdatadog/issues/2011)) ([#2073](https://github.com/datadog/libdatadog/issues/2073)) - ([a21e9d5](https://github.com/datadog/libdatadog/commit/a21e9d5eeeff0be4a1b9de8104a2cf2eae2be6a3))

### Fixed

- Follow max retries of the strategy ([#2047](https://github.com/datadog/libdatadog/issues/2047)) - ([0172960](https://github.com/datadog/libdatadog/commit/01729601279185fa921147959f4b5c401340b838))
- Match the Go trace agent when parsing `datadog-client-computed-*` bool headers ([#2071](https://github.com/datadog/libdatadog/issues/2071)) - ([48da0d8](https://github.com/datadog/libdatadog/commit/48da0d82cb32b43d4cdece35b794c9bcbc275a03))



## [6.0.1](https://github.com/datadog/libdatadog/compare/libdd-trace-utils-v6.0.0..libdd-trace-utils-v6.0.1) - 2026-06-01

### Fixed

- Propagate _dd.p.tid from chunk root to all spans ([#2014](https://github.com/datadog/libdatadog/issues/2014)) - ([42d9ab0](https://github.com/datadog/libdatadog/commit/42d9ab0438338516d2e8ef962de4f8ed158c519d))



## [6.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-utils-v5.0.0..libdd-trace-utils-v6.0.0) - 2026-05-29

### Added

- Introduce VecMap datastructure ([#2022](https://github.com/datadog/libdatadog/issues/2022)) - ([f7d471d](https://github.com/datadog/libdatadog/commit/f7d471dc51bb3f2131e9577adc9ea0e06ee417c7))
- Update test agent version ([#2038](https://github.com/datadog/libdatadog/issues/2038)) - ([670a5ad](https://github.com/datadog/libdatadog/commit/670a5ad9fe540d7f4f3eee0b1f5192f532bbc06d))

### Changed

- Replace use_v05_format bool and remove infallible expect ([#1946](https://github.com/datadog/libdatadog/issues/1946)) - ([54afa6f](https://github.com/datadog/libdatadog/commit/54afa6f73cb46a864a58100bbbc4027acd0b9a0b))



## [5.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-utils-v4.0.0..libdd-trace-utils-v5.0.0) - 2026-05-22

### Added

- Add from_string to span text ([#2011](https://github.com/datadog/libdatadog/issues/2011)) - ([ecdca7d](https://github.com/datadog/libdatadog/commit/ecdca7d4ef4e7f11c0194ed2f4e25173973404e7))
- Add encoder from v04 to v1 ([#1896](https://github.com/datadog/libdatadog/issues/1896)) - ([e2fb886](https://github.com/datadog/libdatadog/commit/e2fb8860d002d1b56d0dc8b0b185fca7954371df))



## [4.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-utils-v3.0.1..libdd-trace-utils-v4.0.0) - 2026-05-18

### Added

- Trait architecture http ([#1555](https://github.com/datadog/libdatadog/issues/1555)) - ([b863364](https://github.com/datadog/libdatadog/commit/b863364bbb9cb4567b10c80cd11bc4a22b49fcf4))
- Sleep & spawn capabilities ([#1873](https://github.com/datadog/libdatadog/issues/1873)) - ([b419f6e](https://github.com/datadog/libdatadog/commit/b419f6e1edb7679c750a65713893c68fc697404c))
- Check for empty value in header datadog-client-computed-stats ([#1900](https://github.com/datadog/libdatadog/issues/1900)) - ([27aa92c](https://github.com/datadog/libdatadog/commit/27aa92cfeeca073d8730a8b4974bd3fdef7ddf3a))
- Add support for OTLP trace export ([#1641](https://github.com/datadog/libdatadog/issues/1641)) - ([ee83a45](https://github.com/datadog/libdatadog/commit/ee83a4522289af457263f83a2877916ad297b44c))
- Add shared runtime ([#1602](https://github.com/datadog/libdatadog/issues/1602)) - ([33896de](https://github.com/datadog/libdatadog/commit/33896def2418a9c0fc5bf74b05011210d333759f))
- Map DD span resource to OTLP resource.name attribute ([#1811](https://github.com/datadog/libdatadog/issues/1811)) - ([9b42048](https://github.com/datadog/libdatadog/commit/9b420483c2e9745be692d7ca4de7ba769f94a5e7))
- Search all spans to populate tracer payload fields ([#1954](https://github.com/datadog/libdatadog/issues/1954)) - ([0a3304c](https://github.com/datadog/libdatadog/commit/0a3304c6aaf84738786b670d706a01edc22dab81))

### Changed

- Add allocation size tracking allocator ([#1905](https://github.com/datadog/libdatadog/issues/1905)) - ([d29b8d2](https://github.com/datadog/libdatadog/commit/d29b8d22f33ee0bd2ca9baf40f1afee801550c73))
- Pre-compute string messagepack encoding ([#1948](https://github.com/datadog/libdatadog/issues/1948)) - ([c713122](https://github.com/datadog/libdatadog/commit/c7131222cb42dd0513821456a4071245c4a819f6))
- Compilation of libdd-data-pipeline to wasm32 ([#1830](https://github.com/datadog/libdatadog/issues/1830)) - ([32f9679](https://github.com/datadog/libdatadog/commit/32f96790350141f82ad78a4b53babe5b757ea345))

### Fixed

- Gate libdd-common TLS features in obfuscation and capabilities-impl ([#1872](https://github.com/datadog/libdatadog/issues/1872)) - ([986aab5](https://github.com/datadog/libdatadog/commit/986aab55cb7941d8453dffb59d35a70599d08665))
- Update cloud environment detection logic for Serverless [SVLS-8799] ([#1857](https://github.com/datadog/libdatadog/issues/1857)) - ([d60d0a4](https://github.com/datadog/libdatadog/commit/d60d0a4bc7df3841d91929f9b852c5d9ccecd637))
- Defer trampoline self-deletion to avoid Valgrind false positive ([#1844](https://github.com/datadog/libdatadog/issues/1844)) - ([fc86998](https://github.com/datadog/libdatadog/commit/fc869988ed4f3dc04a081c08d1fda352d4ee2650))



## [3.0.1](https://github.com/datadog/libdatadog/compare/libdd-trace-utils-v3.0.0..libdd-trace-utils-v3.0.1) - 2026-03-25

### Changed
- Fix previous version.



## [3.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-utils-v2.0.2..libdd-trace-utils-v3.0.0) - 2026-03-23

### Changed

- Change header name type to accept dynamic values ([#1722](https://github.com/datadog/libdatadog/issues/1722)) - ([4dd532f](https://github.com/datadog/libdatadog/commit/4dd532f2c15e928103fc441ab030bc8d94f070c0))

### Fixed

- Rename wrongly cased stats fields ([#1780](https://github.com/datadog/libdatadog/issues/1780)) - ([5ff99ff](https://github.com/datadog/libdatadog/commit/5ff99ff6c465a95a740a494f42cce258c0e80be8))


## [2.0.2](https://github.com/datadog/libdatadog/compare/libdd-trace-utils-v2.0.1..libdd-trace-utils-v2.0.2) - 2026-03-16

### Changed

- Update dependencies ([#1734](https://github.com/DataDog/libdatadog/issues/1734)) - ([38dd71b](https://github.com/DataDog/libdatadog/commit/38dd71bd6fdac45ecab3d74ce1b4a827abae794a))



## [2.0.1](https://github.com/datadog/libdatadog/compare/libdd-trace-utils-v2.0.0..libdd-trace-utils-v2.0.1) - 2026-03-16

### Added

- Add two fields to ClientGroupedStats [SVLS-8627] ([#1630](https://github.com/datadog/libdatadog/issues/1630)) - ([7e909c0](https://github.com/datadog/libdatadog/commit/7e909c0910a15303eb90fdb3399211a3517d70c8))

### Changed

- Update bytes to 1.11.1 to address RUSTSEC-2026-0007 ([#1628](https://github.com/datadog/libdatadog/issues/1628)) - ([0b0863b](https://github.com/datadog/libdatadog/commit/0b0863b2afb7302fe02ea0af77cb9f98550e2a62))



## [2.0.0](https://github.com/datadog/libdatadog/compare/libdd-trace-utils-v1.0.0..libdd-trace-utils-v2.0.0) - 2026-02-23

### Added

- Introduce TraceData to unify text and binary data ([#1247](https://github.com/datadog/libdatadog/issues/1247)) - ([d430cbd](https://github.com/datadog/libdatadog/commit/d430cbd912d5300d521131392b86fc36a599aa27))
- Allow sending trace stats using custom HTTP client ([#1345](https://github.com/datadog/libdatadog/issues/1345)) - ([c98467e](https://github.com/datadog/libdatadog/commit/c98467eb286c61b4483b5af5a33b268a55ccc6ff))
- Unify Azure tags ([#1553](https://github.com/datadog/libdatadog/issues/1553)) - ([aa58f2d](https://github.com/datadog/libdatadog/commit/aa58f2d7f6db9278f94d9a9034caf215b90ccbe0))

### Changed

- Remove direct dependency on hyper client everywhere in common ([#1604](https://github.com/datadog/libdatadog/issues/1604)) - ([497e324](https://github.com/datadog/libdatadog/commit/497e324438614d0214e7991438062ca5de9f0a1f))
- Bump the test agent version used for integration tests ([#1417](https://github.com/datadog/libdatadog/issues/1417)) - ([e7c2ff8](https://github.com/datadog/libdatadog/commit/e7c2ff864ff3ecca090abe07291a2207c9e413c7))
- Remove manual changelog modifications ([#1472](https://github.com/datadog/libdatadog/issues/1472)) - ([d5f1bbf](https://github.com/datadog/libdatadog/commit/d5f1bbfac5850d1b4ecc9052772855fa33587459))
- [SLES-2652] Log error details when trace request fails (2) ([#1441](https://github.com/datadog/libdatadog/issues/1441)) - ([8c830bf](https://github.com/datadog/libdatadog/commit/8c830bfe5164e6346de8d6c35fd97fdbaee9a16e))
- Update `prost` crates ([#1426](https://github.com/datadog/libdatadog/issues/1426)) - ([14bab86](https://github.com/datadog/libdatadog/commit/14bab865cfab5151fd399c594ab8f67e8bc7dcf1))
- [Serverless] Skip AAS metadata tagging when span is from API Management ([#1409](https://github.com/datadog/libdatadog/issues/1409)) - ([660c550](https://github.com/datadog/libdatadog/commit/660c550b6311a209d9cf7de762e54b6b7109bcdb))
- Add changelog for every published crate ([#1396](https://github.com/datadog/libdatadog/issues/1396)) - ([5c4a024](https://github.com/datadog/libdatadog/commit/5c4a024598d6fe6cbd93a3e3dc9882848912064f))
- Handle null span tag values ([#1394](https://github.com/datadog/libdatadog/issues/1394)) - ([3abff86](https://github.com/datadog/libdatadog/commit/3abff8639a2dfdaf8b81842d6e927f2ee37e895b))
- [SVLS-7934] Log error details when trace request fails ([#1392](https://github.com/datadog/libdatadog/issues/1392)) - ([928e65f](https://github.com/datadog/libdatadog/commit/928e65f28db1174cabf9fd75efaaa94de661a8c5))
- Fix trace utils clippy warning ([#1397](https://github.com/datadog/libdatadog/issues/1397)) - ([c9ff30b](https://github.com/datadog/libdatadog/commit/c9ff30b24f94447ead139f64066ffae9f095ebb3))

### Fixed

- Set hostname on stats from tracer to empty string ([#1530](https://github.com/datadog/libdatadog/issues/1530)) - ([52d45ca](https://github.com/datadog/libdatadog/commit/52d45ca907504fd72e6b416a00e1dfeaa2b61f74))
- Undo commenting arg in docker cmd ([#1439](https://github.com/datadog/libdatadog/issues/1439)) - ([033991d](https://github.com/datadog/libdatadog/commit/033991d5beb9d17e82eadf0a98fdf489edc384da))

## 1.0.0 - 2025-11-18

Initial release.
