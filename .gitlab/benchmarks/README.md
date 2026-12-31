# Microbenchmarks

The microbenchmarks pipeline runs the workspace's criterion benchmarks on every PR and on `main`,
compares them against a baseline, and posts the comparison as a PR comment. It detects regressions;
it does not gate the merge.

Files in this directory:

- **`container/`** — Dockerfile and install script for the CI image. Built in-repo by the manual
  `build-benchmark-ci-images` job (see "Updating the CI image" below) and pinned as `BASE_CI_IMAGE`
  in `.gitlab-ci.yml`.
- **`steps/`** — the pipeline scripts: capture hardware info, check out candidate and baseline,
  run the benchmarks, convert and analyze the criterion output, upload to S3 and the Benchmarking
  Platform API, and post the PR comment.
- **`run-locally.sh`** — runs the whole flow locally in Docker (see "Running locally" below).
- **`../benchmarks.yml`** — the GitLab jobs: `benchmarks` (3 shards on bare-metal runners) and
  `benchmarks_combine` (merges shard reports into one PR comment).

The benchmark harness itself lives in [`benchmark/`](../../benchmark): `select_bench_packages.sh`
decides which crates each shard runs, and `run_benchmarks_ci.sh` builds and runs `cargo bench`.

Execution flow on each PR:

1. `compute_impacted_crates` works out which crates the PR touches.
2. Each `benchmarks` shard picks its crates, clones the candidate and baseline checkouts into
   `workspace/`, runs `benchmark/run_benchmarks_ci.sh` on both, converts the criterion output with
   `benchmark_analyzer`, and uploads the results to S3 and the Benchmarking Platform API.
3. `benchmarks_combine` merges the shard reports and posts a single PR comment.

On `main`, the full workspace runs and the baseline is the previous release tag.

# How to add a benchmark

1. Write a criterion benchmark in the crate's `benches/` directory and register the bench target
   in the crate's `Cargo.toml`. `run_benchmarks_ci.sh` discovers every crate that declares a bench
   target, so no CI change is needed.
2. If the crate's benchmarks need cargo features, add them to `bench_features_for_crate` in
   `benchmark/run_benchmarks_ci.sh`.
3. Verify it runs locally:

   ```bash
   cargo bench -p <crate> -- --warm-up-time 1 --measurement-time 5 --sample-size=50
   ```

4. If the crate is expensive to benchmark, give it a weight in `crate_weight` in
   `benchmark/select_bench_packages.sh` so the shards stay balanced.

A benchmark that does not exist on the baseline is skipped on the baseline side; it appears in the
comparison from the first run that contains it on both sides.

# Criterion sampling

- **`SamplingMode::Auto` (default):** Criterion picks `Linear` (`d, 2d, ..., N*d` iterations per
  sample) for fast benchmarks and switches to `Flat` (constant `k` iterations per sample) when
  `Linear` would overshoot `measurement_time`.
- **Measured time vs wall time:** Criterion plans iteration counts from *measured* time and always
  runs at least `sample_size` samples (at least 1 iteration each). Benchmarks with heavy unmeasured
  work per iteration (setup, flushes, or waits outside a custom timer) can run much longer than
  `measurement_time` unless they override `measurement_time` or `sample_size`.
- **`BatchSize::SmallInput`:** clones one input copy per iteration in the sample. For medium or
  large inputs under `Linear` mode, use `BatchSize::PerIteration` or `BatchSize::NumIterations(k)`
  so late samples do not spill out of CPU cache.

# How to update a benchmark

Edit the criterion code and open a PR. The PR's benchmark run compares the new code against the
baseline branch, so the PR comment shows the effect of the change itself. Keep in mind the comment
then mixes "your change" with "the benchmark changed"; for pure benchmark edits, say so in the PR
so reviewers do not read the diff as a product regression.

# Flaky benchmarks

There is no quarantine mechanism: the suite only comments, it never gates. If a benchmark is too
noisy to be useful, remove it in a PR, or shorten its weight in `crate_weight` if the problem is
shard balance.

# Running locally

Single benchmark, the way CI runs each repetition (CI runs 5 pinned repetitions in parallel for 250 merged samples):

```bash
cargo bench -p <crate> -- --warm-up-time 1 --measurement-time 5 --sample-size=50
```

`benchmark/run_benchmarks_ci.sh` packs all `(binary, repetition)` work items across a dynamic pool of pinned socket-1 CPUs (`24-46` on 24-CPU CI pods, leaving CPU `47` for the scheduler script, or `24-47` on hosts with more than 24 CPUs) using each binary's `bench_cpu_width` (`16` for `libdd-profiling:main`, `10` for `trace_buffer`, `2` for `libdd-ipc:ipc`, `1` for all other targets) and `RAYON_NUM_THREADS=1` so Criterion's post-measurement analysis pool stays bounded. When CPU pinning is unavailable (e.g. macOS or smaller hosts), it falls back to serial unpinned execution.

- `BENCH_REPETITIONS`: positive integer number of repetitions to run per benchmark binary (default: `5`).
- Any new benchmark target that spawns threads (`std::thread`, multi-threaded Tokio runtime, or `rayon`) must be registered in `bench_cpu_width` in `benchmark/run_benchmarks_ci.sh`.

The full pipeline (candidate branch against `main`, both checkouts, conversion, comparison) in the
CI image:

```bash
LOCAL_BRANCH=some/branch/name .gitlab/benchmarks/run-locally.sh
```

The branch must be pushed: the script clones it from GitHub inside the container. Reports land in
`.gitlab/benchmarks/reports/`. Set `CACHE_LOCALLY=true` to reuse the checkouts in
`.gitlab/benchmarks/workspace/` between runs.

# Updating the CI image

1. Edit `container/Dockerfile` or `container/install-base-deps.sh` and push the branch.
2. Run the manual `build-benchmark-ci-images` job on the branch pipeline. It pushes
   `registry.ddbuild.io/ci/benchmarking-platform:libdatadog-<pipeline id>`.
3. Pin the new tag with its sha256 digest as `BASE_CI_IMAGE` in `.gitlab-ci.yml`:

   ```bash
   docker buildx imagetools inspect registry.ddbuild.io/ci/benchmarking-platform:libdatadog-<pipeline id>
   ```
