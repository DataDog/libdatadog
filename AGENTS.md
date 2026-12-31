# Libdatadog - shared repository for Datadog rust

**libdatadog** is a Rust workspace of shared libraries and utilities for Datadog's instrumentation tooling (continuous profilers, crash tracking, APM tracing). It exposes C/C++ FFI bindings consumed by Datadog SDKs in other languages.

## Development Workflow

### Validating after changes

Iterate fastest with `cargo check -p <crate>` while editing; validate each affected crate before declaring work done. Run workspace-wide checks only for repo-wide changes.

1. **Compile** — use `cargo check -p <crate>` for fast iteration on a single crate; run the full workspace build only when changes are repo-wide:
   ```bash
   cargo check -p <crate>                       # fast iteration on a single crate
   cargo build --workspace --exclude builder    # full build (repo-wide changes only)
   ```

2. **Format and lint** — run for every crate that was touched, before finishing:
   ```bash
   cargo +nightly-2026-12-28 fmt --all -- --check
   cargo +stable clippy -p <crate> --all-targets -- -D warnings
   ./scripts/run-ast-grep.sh
   ```
   Add the feature flags affected by the change. Use `--all-features` only when the crate supports enabling all features together. `run-ast-grep.sh` downloads a pinned ast-grep binary on first use (no extra install). Structural rules live in `.sg/rules/`; see the `add-lint-rule` skill to add one.

3. **Run tests** for every crate that was touched:
   ```bash
   cargo nextest run -p <crate>
   ```
   If documentation, examples, or a public API changed, run `cargo test -p <crate> --doc`.

   For repo-wide changes, also run:
   ```bash
   cargo nextest run --workspace --no-fail-fast
   ```
   Run a single test by substring: `cargo nextest run -p <crate-name> <test-name>`.

4. **If FFI crates were touched**, build and run the C/C++ FFI examples:
   ```bash
   cargo ffi-test
   ```

5. **If `tracing_integration_tests::` tests fail**, they require Docker. Prompt the user to start Docker and retry; to skip them locally use:
   ```bash
   cargo nextest run -E '!test(tracing_integration_tests::)'
   ```

6. **If `Cargo.lock` was touched**, regenerate the third-party license CSV so `cargo deny` and the CI guard stay green:
   ```bash
   ./scripts/update_license_3rdparty.sh
   cargo deny check
   ```

### Per-crate test notes

- **crashtracker**: needs `--features libdd-crashtracker/generate-unit-test-files` for unit tests.
- **http-client**: ships two alternative backend features (`hyper-backend` is the default, `reqwest-backend` is the alternative). Cargo does not enforce exclusivity, and reqwest wins when both are enabled, so each backend must be exercised independently when this crate is touched:
  ```bash
  # Default (hyper) backend
  cargo nextest run -p libdd-http-client
  # reqwest backend
  cargo nextest run -p libdd-http-client --no-default-features --features reqwest-backend,https
  ```
- **otel-thread-ctx**: ships two mutually exclusive ownership modes (`owned-context` is the
  default, `shared-context` is the alternative). Only one of them is compiled at a time, so the
  `shared-context` tests need their own run:
  ```bash
  cargo nextest run -p libdd-otel-thread-ctx --no-default-features --features shared-context
  ```
- **libdd-regex**: ships two alternative engine features (`full` is the default, `regex-lite` is
  the alternative). Only one engine is re-exported per build, so each mode needs its own run:
  ```bash
  # Default (full) engine — covered by the workspace test run
  cargo nextest run -p libdd-regex
  # regex-lite engine
  cargo nextest run -p libdd-regex --no-default-features --features regex-lite
  ```
- **test_spawn_from_lib**: `cargo nextest run --package test_spawn_from_lib --features prefer-dynamic`.

### Code exploration

When searching for code with `grep` or `find`, always exclude the `./target` directory. Only search in it if specifically looking for build artifacts.

### Output hygiene

Keep tool output concise to preserve conversation context:
- For noisy builds/tests, redirect output to a log file and print only a short pass/fail summary.
- On failure, show the relevant error excerpt or a short tail, not full logs or long skipped-test lists.
- Prefer quiet flags such as `-q`, `--success-output never`, or equivalent when available.
- Avoid dumping full diffs unless explicitly requested; use `git diff --stat`, `git diff --name-only`, or targeted snippets instead.
- Avoid inspecting generated artifacts under `target/` unless validating generated output specifically.
- During iteration, prefer narrow checks such as `cargo check -p <crate>`; batch slower tests, examples, and linting once the intended API/code shape has settled.

### Community pull requests

Fork PRs run CI with a restricted token. To run a fork PR with maintainer
permissions, mirror it with:

```bash
./scripts/mirror-community-pull-request.sh --sha <reviewed-head-sha> <pr-number> [<target-branch>]
```

The script fetches the fork commits over HTTPS, cherry-picks them signed
(`-S`) onto `external/community-pr-<N>`, pushes with a consent-pinned lease,
and opens a mirror PR titled `<original title> 🪩 #<N>`. Both PRs get the
`external` label. The mirror branch is disposable: re-running the script
deletes and rebuilds it from scratch.

* `--sha` is required for a real run. It must be the **full 40-character** hash of
  the commit that was reviewed, and it must equal the PR head at run time;
  abbreviated hashes are rejected because several commits can share a prefix.
  Commits pushed after your review abort the run instead of being mirrored.
* `--dry-run` prints the plan, including the current head SHA and warnings
  for commits that change CI files. It needs no `--sha`.
* `--no-push` builds the branch locally and skips the push and PR creation.
* The run aborts before pushing when the PR changes CI files, CI-invoked
  scripts, or benchmark/fuzz harnesses (`.github/`, `.gitlab-ci.yml`,
  `.gitlab/`, `.sg/`, `sgconfig.yml`, `scripts/`, `benchmark/`, `fuzz/`),
  since those would run with the repository's credentials.
* Requires `gh`, `jq`, and git commit signing configured.

## Key Conventions

### Reliability & integrability
libdatadog is integrated into many runtimes and languages via FFI, and runs in Datadog customers' environments. Code should be as reliable and integrable as possible:
- Avoid `unwrap`/`panic!` outside of tests; bubble errors up instead.
- Bubble errors up to the library caller with detail — prefer structured error enums (e.g. `thiserror`) over opaque strings.
- Avoid `x as <numtype>` lossy numeric conversions. Prefer `<numtype>::from` when available, `<numtype>::try_from` for fallible conversions (bubbling up errors), or at least justify with a short comment why an `as` conversion is actually ok otherwise.
- Stay free of global effects unless a feature requires them: no spawning threads, no globals, no reading environment variables behind the caller's back.
- Care about performance, especially memory allocations on hot paths.
- A panic that reaches an `extern "C"` boundary aborts the host process. FFI entry points must catch unwinds (e.g. `std::panic::catch_unwind`) and convert them into error returns rather than letting them propagate into the caller's runtime. Whether a release artifact gets panic containment is decided by `builder` alone, through its `catch_panic` feature (a default), which propagates to the `catch_panic` feature in `libdd-profiling-ffi/Cargo.toml`. Projects building their own flavor with `builder`'s default features off ask for `catch_panic` explicitly; leaving it out yields abort-on-panic semantics. The FFI examples are what verify containment is on for our own release process. Never catch_unwind for datadog-sidecar-ffi, which always uses panic=abort. The FFI panic ast-grep rules ignore that crate.
  New exported FFI entry points are reported by a whole-repo `./scripts/run-ast-grep.sh` scan (rules `ffi-extern-c-panic-containment` and `ffi-macro-emits-extern-c`, both `severity: warning` until the existing hits are fixed): `pub` functions and `#[no_mangle]` / `#[export_name]` functions (including `#[unsafe(no_mangle)]` and `#[unsafe(export_name)]`) whose ABI is `extern "C"`, bare `extern`, or `extern "system"`. Use `wrap_with_ffi_result!` / `wrap_with_void_ffi_result!` / `catch_panic!` / `std::panic::catch_unwind`, or `// allow(ffi-panic-boundary): <justification>` on a line directly above a genuinely panic-free (or abort-on-purpose) accessor. The justification is required. ast-grep does not expand macros: containment belongs in the `macro_rules` template (or the allow above it), which covers every expansion.
- The C FFI does **not** offer C ABI backward-compatibility guarantees: callers (Datadog SDKs) pin to specific libdatadog versions, so `#[repr(C)]` layouts, function signatures, and enum variants may change between releases.

### Dependency declarations
Every external dependency of a workspace member is declared once in the root `Cargo.toml` `[workspace.dependencies]` and inherited by members with `workspace = true`. Workspace entries should have no features enabled (`default-features = false`, no `features`), so that each leaf crate opts into exactly the features it needs.

Exceptions are per dependency and must be justified in a comment:
- a member that cannot inherit (e.g. it is pinned to a different major version) needs
  `# allow(workspace-deps): <justification>` on the line(s) directly above the dependency
- a workspace entry that enables a feature for every member needs
  `# allow(workspace-deps-features): <justification>` on the line(s) directly above it.

This is enforced in CI by the "Workspace dependency declarations" job of `lint.yml`, which builds the
helpers on the pinned latest stable from `ci-toolchain.toml` (their dependencies have moved past the
workspace MSRV). Run it locally the same way:

```bash
(cd .github/actions && RUSTUP_TOOLCHAIN=$(awk -F'"' '/^stable[[:space:]]*=/ {print $2}' ../../ci-toolchain.toml) cargo run -p workspace-deps-lint)
```

### Workspace membership changes vs. in-flight releases
Splitting a crate, adding, renaming or removing a workspace member, or moving code between crates conflicts with both
PRs of an in-flight release: the proposal PR (into the ephemeral `release/*` branch) and the later "merge release branch
to main" PR, which can stay open for weeks after the proposal merges. Before starting or merging such a change, check
for one:

```bash
git fetch origin --prune && git branch -r --list "origin/release/libdd-*/*" "origin/release-proposal/libdd-*/*"
```

If any branch matches, warn the user and ask how to sequence the work. If none does but a split or new crate is pending,
land it before opening a release proposal. The merge-back PR must land first, and a release whose tags exist must never
be closed and regenerated. Details are in
[CONTRIBUTING.md](CONTRIBUTING.md#workspace-membership-changes-and-release-proposals).

### Cryptography
- Default build: ring as TLS crypto provider
- FIPS (US government cloud) builds: aws-lc-rs via `fips` feature flag
- Windows FIPS requires env var: `AWS_LC_FIPS_SYS_NO_ASM=1`

### Benchmarks
Benchmarks are expensive: every CI pipeline runs the criterion suite twice (candidate and baseline, see `benchmark/run_benchmarks_ci.sh`) on every PR touching an affected crate, ~7 s of wall time per benched function per repetition, with 5 repetitions running in parallel in CI (about 35 CPU-seconds per function per side). Add them intentionally, and watch their runtime.

- Don't add a bench unless explicitly asked. When asked, the goal is catching regressions that could hurt performance for customer apps down the line, so prefer:
  - code in the performance-critical path: encoding and converting data, accumulating structured data, hot-path validation, concurrency bottlenecks;
  - functions that dominate, or measurably contribute to, a sequence — if costlier operations dominate, the bench says little;
  - pervasive helpers or data structures whose small per-call costs compound globally (e.g. `VecMap`);
  - benches that characterize libdatadog code — `std` types benched indirectly are not interesting.
- No flaky benches: like flaky tests, they cost more than they're worth. Sample size and measurement time trade precision for runtime; if a bench can't give a stable signal at a reasonable cost, it shouldn't land.
- Expensive iterations (ms-scale per sample: big payloads, per-batch setup, sleeps) make the sample count overshoot — wall time grows with the sample count (50 per repetition across 5 parallel repetitions = 250 merged samples in CI), not with the 5 s measurement budget. Before landing a bench, check what it actually costs in the benchmark shard job log in CI, and keep it near the suite norm (~7 s/fn).
- Per-benchmark sampling can be tuned in code: `BenchmarkGroup::sample_size` / `measurement_time` **override the CLI flags**, so they work under the CI args. A `config =` in `criterion_group!` does **not** — the CLI flags replace it (see `tools::bench_utils` for the allocation-measured pattern that bypasses the macro for that reason).
- Bench names (group + id) are keys in the Benchmarking Platform's history: renaming a bench orphans its past results. Keep names stable when touching an existing bench.
- Custom Criterion measurements (anything other than `WallTime`) must implement `tools::bench_utils::MeasurementName` and construct their harness with `tools::bench_utils::criterion_with_custom_config` (or `tools::bench_utils::memory_allocated_criterion` for `AllocatedBytesMeasurement`). `criterion_with_custom_config` writes outputs to `<base>/criterion-custom-measurements/<M::name()>/` while keeping standard `WallTime` benches in `<base>/criterion/`. To report a new custom measurement to the Benchmarking Platform, add a `<M::name()>` -> `--metric=<MetricName>` mapping in `.gitlab/benchmarks/steps/analyze-results.sh` (`bp-analyzer` stays generic and needs no edits).
- Zero-allocation invariants belong in an integration test (`tests/no_alloc.rs`, following `libdd-trace-normalization/tests/no_alloc.rs`) rather than a Criterion allocation benchmark. Criterion aborts on constant `0.0` samples, so `AllocatedBytesMeasurement` alternates `±0.01` bytes per sample, which turns zero-byte paths into noisy `±555%` relative diffs; keep Criterion allocation benches for code paths with non-zero allocations.

### Commit Messages
PR titles and commits must follow **Conventional Commits**: `<type>([scope]): <description>`  
Common types: `feat`, `fix`, `docs`, `refactor`, `perf`, `test`, `build`, `ci`, `chore`  
Breaking changes: append `!` — e.g. `feat!: remove deprecated API`

### Licenses
All code source files (e.g. `.rs`, `.sh`) and TOML files (e.g. `Cargo.toml`) must have Apache 2.0 license headers (except `symbolizer-ffi`). Use `./scripts/reformat_copyright.sh` to add or fix headers automatically. JSON files do **not** get license headers (JSON has no comment syntax); do not add them. The third-party license CSV (`LICENSE-3rdparty.csv`) is validated in CI. To regenerate:
```bash
./scripts/update_license_3rdparty.sh
```

### Build Tooling
- **builder** — generates release artifacts (C libraries, headers, pkg-config). Run with:
  ```bash
  cargo run --bin release -- --out output-folder
  ```
  Feature flags control what's built: `crashtracker`, `profiling`, `telemetry`, `data-pipeline`, `symbolizer`, `library-config`, `log`, `ddsketch`, `ffe`, `http-client`, `trace-semantics`

  `--file-version <major.minor.patch>` overrides the `FileVersion` embedded in the Windows artifacts' `VERSIONINFO` resource, forwarded to the build as `LIBDATADOG_PACKAGE_VERSION`. It exists for redistributors that ship these artifacts under a version of their own (libdatadog-dotnet), because `FileVersion` is what Windows Installer compares when deciding whether to replace a file on upgrade. Omit it — as every libdatadog build and all of CI does — and both `FileVersion` and `ProductVersion` are the workspace release version. It has no effect on non-Windows targets.
- **tools** — dev binaries: header dedup, FFI test runner, JUnit attribute injection
