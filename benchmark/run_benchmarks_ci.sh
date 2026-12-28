#!/usr/bin/env bash

# Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0

set -eu

# Bare-metal runners (`m5.metal`, 48 physical CPUs, SMT off) reserve CPUs 0-23 for OS/GitLab
# and allocate CPUs 24-47 (24 CPUs) to benchmarks, matching the 24-CPU pod quota.
readonly FIRST_CPU=24
readonly LAST_CPU=47
readonly CPU_RANGE="${FIRST_CPU}-${LAST_CPU}"
readonly MAX_CPUS=$(( LAST_CPU - FIRST_CPU + 1 ))

CLEANUP_PATHS=()
CLEANUP_PIDS=()

function cleanup_on_exit() {
  local pid path
  for pid in "${CLEANUP_PIDS[@]+"${CLEANUP_PIDS[@]}"}"; do
    kill "${pid}" 2>/dev/null || :
  done
  for path in "${CLEANUP_PATHS[@]+"${CLEANUP_PATHS[@]}"}"; do
    rm -rf "${path}"
  done
}

function message() {
  local message=$1 verbose=${2:-"true"}
  if [[ "${verbose}" == "true" ]]; then
    echo "$(date +"%T%:z"): $message"
  fi
}

# The single source of truth for which crate-specific features each crate's benchmarks need.
# When scoping a run we must pass only the features for the selected crates (cargo errors on
# --features for a crate that isn't part of the selection).
function bench_features_for_crate() {
  case "$1" in
    libdd-crashtracker) echo "libdd-crashtracker/benchmarking" ;;
    libdd-sampling) echo "libdd-sampling/v04_span libdd-sampling/bench-internals" ;;
    libdd-trace-utils) echo "libdd-trace-utils/bench-internals" ;;
    *) echo "" ;;
  esac
}

# Multi-threaded bench binaries spawn worker threads (`profiles_dictionary` inside
# `libdd-profiling`'s `main` binary, `trace_buffer`, and `libdd-ipc`'s client/server `ipc`
# bench). Run them sequentially across `24-47` so they never oversubscribe or share 1 CPU.
function is_multithreaded_bench() {
  case "$1:$2" in
    libdd-profiling:main | *:profiles_dictionary | *:trace_buffer | libdd-ipc:ipc) return 0 ;;
    *) return 1 ;;
  esac
}

# Pin only on Linux hosts where CPUs 24-47 are usable via `taskset` (test both endpoints
# instead of `nproc >= 48`, because a 24-CPU K8s pod pinned to CPUs 24-47 reports nproc=24).
# ASLR stays enabled (never use `setarch -R`) so M = 5 repetitions average over memory layouts.
function can_pin_cpus() {
  [[ "$(uname -s)" == "Linux" ]] || return 1
  command -v taskset > /dev/null 2>&1 || return 1
  taskset -c "${FIRST_CPU}" true > /dev/null 2>&1 && taskset -c "${LAST_CPU}" true > /dev/null 2>&1
}

# Run `repetitions` processes of a compiled bench binary with per-repetition `CRITERION_HOME`.
# Output: the first repetition of each batch streams live to the job log so you can see the
# bench is running. The others write to a file that is printed only if that repetition fails,
# so parallel Criterion output does not interleave.
# Reads PINNING_ENABLED ("true"/"false") and MAX_WORKERS (default: MAX_CPUS).
function run_bench_repetitions() {
  local exe=$1 crate_dir=$2 bench_id=$3 repetitions=$4 repetitions_root=$5
  shift 5
  local criterion_args=("$@")

  local crate_name="${bench_id%%:*}"
  local target_name="${bench_id#*:}"
  local multithreaded="false"
  if is_multithreaded_bench "${crate_name}" "${target_name}"; then
    multithreaded="true"
  fi

  local concurrency="${MAX_WORKERS:-${MAX_CPUS}}"
  if [[ "${multithreaded}" == "true" ]]; then
    concurrency=1
  fi
  (( repetitions < concurrency )) && concurrency="${repetitions}"

  local log_dir
  log_dir="$(mktemp -d)"
  CLEANUP_PATHS+=("${log_dir}")

  local repetition=1 exit_code=0
  while (( repetition <= repetitions )); do
    CLEANUP_PIDS=()
    local repetition_ids=() repetition_logs=() slot=0
    local batch_last=$(( repetition + concurrency - 1 ))
    (( batch_last > repetitions )) && batch_last="${repetitions}"
    if (( batch_last > repetition )); then
      message "${bench_id}: running repetitions ${repetition}-${batch_last} in parallel. Output below is repetition ${repetition} only; the others are shown only if they fail."
    fi
    while (( slot < concurrency && repetition <= repetitions )); do
      local repetition_home="${repetitions_root}/repetition-${repetition}/criterion"
      mkdir -p "${repetition_home}"

      local cmd=("${exe}" --bench "${criterion_args[@]+"${criterion_args[@]}"}")
      if [[ "${PINNING_ENABLED:-false}" == "true" ]]; then
        local cpu_spec="${CPU_RANGE}"
        if [[ "${multithreaded}" != "true" ]]; then
          cpu_spec="$(( FIRST_CPU + slot ))"
        fi
        cmd=(taskset -c "${cpu_spec}" "${cmd[@]}")
      fi

      local repetition_log=""
      if (( slot == 0 )); then
        # Live: inherits the job's stdout/stderr.
        (
          export CRITERION_HOME="${repetition_home}"
          cd "${crate_dir}"
          exec "${cmd[@]}"
        ) &
      else
        # Hidden: buffered to a file, printed only on failure.
        repetition_log="${log_dir}/repetition-${repetition}.log"
        (
          export CRITERION_HOME="${repetition_home}"
          cd "${crate_dir}"
          exec "${cmd[@]}"
        ) > "${repetition_log}" 2>&1 &
      fi
      CLEANUP_PIDS+=($!)
      repetition_ids+=("${repetition}")
      repetition_logs+=("${repetition_log}")
      slot=$(( slot + 1 ))
      repetition=$(( repetition + 1 ))
    done

    local idx=0
    while (( idx < ${#CLEANUP_PIDS[@]} )); do
      if wait "${CLEANUP_PIDS[$idx]}"; then
        message "Repetition ${repetition_ids[$idx]} of ${bench_id} finished${repetition_logs[$idx]:+ (output hidden)}"
      else
        local child_exit_code=$?
        message "ERROR: repetition ${repetition_ids[$idx]} of ${bench_id} failed with exit code ${child_exit_code}" >&2
        if [[ -n "${repetition_logs[$idx]}" ]]; then
          cat "${repetition_logs[$idx]}" >&2
        fi
        (( exit_code == 0 )) && exit_code="${child_exit_code}"
      fi
      idx=$(( idx + 1 ))
    done
    CLEANUP_PIDS=()
    (( exit_code != 0 )) && return "${exit_code}"
  done

  return 0
}

function copy_repetition_results() {
  local repetitions_root=$1 output_dir=$2
  [[ -d "${repetitions_root}" ]] || return 0

  message "Copying benchmark results to ${output_dir}"
  pushd "${repetitions_root}" > /dev/null
  local repetition_dir root_dir dir
  for repetition_dir in repetition-*; do
    [[ -d "${repetition_dir}" ]] || continue
    for root_dir in "${repetition_dir}/criterion" "${repetition_dir}/criterion-custom-measurements"; do
      [[ -d "${root_dir}" ]] || continue
      while IFS= read -r dir; do
        mkdir -p "${output_dir}/${dir}"
        cp -r "${dir}/." "${output_dir}/${dir}"
      done < <(find "${root_dir}" -type d -regex '.*/new$')
    done
  done
  popd > /dev/null
}

# sccache is only a speedup, so a cache failure must never fail the job. Print each
# failure now and keep it in a file, so report_sccache_failures can list them all at the
# end of the job log instead of leaving a silent fallback to uncached builds.
function record_sccache_failure() {
  echo "$*" >&2
  echo "$*" >> "${SCCACHE_FAILURES_LOG}" 2>/dev/null || :
}

function report_sccache_failures() {
  if [[ -e "${SCCACHE_FAILURES_LOG}" ]]; then
    echo "" >&2
    echo "CACHE FAILED:" >&2
    cat "${SCCACHE_FAILURES_LOG}" >&2
  fi
}

# $SCCACHE_ERROR_LOG is not in artifacts:paths; echo it into the job log.
# AWS_* names only -- one of them is a secret.
function dump_sccache_diagnostics() {
  message "sccache: AWS_* variables present: $(env | sed -n 's/^\(AWS_[A-Z_]*\)=.*/\1/p' | sort | tr '\n' ' ')"
  message "sccache: SCCACHE_* config: $(env | grep '^SCCACHE_' | sort | tr '\n' ' ')"
  if [[ -s "${SCCACHE_ERROR_LOG:-/nonexistent}" ]]; then
    message "sccache: last 50 lines of ${SCCACHE_ERROR_LOG}:"
    tail -n 50 "${SCCACHE_ERROR_LOG}" >&2
  else
    message "sccache: ${SCCACHE_ERROR_LOG:-unset} is empty or absent (server may have died before logging)"
  fi
}

# Start the shared compiler cache. Still best-effort either way: a compiler
# cache is an optimisation, and no cache problem may ever fail a benchmark job.
function start_sccache() {
  if ! command -v sccache > /dev/null 2>&1; then
    message "sccache not present in this image; building without a compiler cache"
    return 1
  fi
  local startup_output
  if ! startup_output="$(sccache --start-server 2>&1)"; then
    message "sccache: server startup failed; building without a compiler cache"
    message "sccache: --start-server reported: ${startup_output:-<no output>}"
    dump_sccache_diagnostics
    record_sccache_failure "SCCACHE SERVER FAILURE: server startup failed; building without a compiler cache — $(grep -m1 '^sccache: error:' <<< "${startup_output:-}" || echo "no error line captured")"
    return 1
  fi
  return 0
}

function main() {
  local current_path script_dir project_dir output_dir criterion_parent repetitions_root
  current_path="$(pwd)"
  current_path="${current_path%/}"
  script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]:-$0}")" &>/dev/null && pwd 2>/dev/null)"
  project_dir="$(cd -- "${script_dir}/.." &>/dev/null && pwd)"
  output_dir="${1:-}"

  local bench_repetitions="${BENCH_REPETITIONS:-5}"
  if ! [[ "${bench_repetitions}" =~ ^[1-9][0-9]*$ ]]; then
    echo "ERROR: BENCH_REPETITIONS must be a positive integer, got '${bench_repetitions}'" >&2
    return 2
  fi

  # Standard WallTime benches write to CRITERION_HOME (default: <target>/criterion),
  # while custom measurements write to the sibling <base>/criterion-custom-measurements/.
  # Keep CRITERION_HOME absolute (since binaries run from each crate subdir) and ending
  # in /criterion so both trees always share $(dirname "$CRITERION_HOME") for copying and
  # per-repetition isolation.
  CRITERION_HOME="${CRITERION_HOME:-${CARGO_TARGET_DIR:-${project_dir}/target}/criterion}"
  CRITERION_HOME="${CRITERION_HOME%/}"
  [[ "${CRITERION_HOME}" == /* ]] || CRITERION_HOME="${current_path}/${CRITERION_HOME}"
  [[ "${CRITERION_HOME}" == */criterion ]] || CRITERION_HOME="${CRITERION_HOME}/criterion"
  criterion_parent="$(dirname "${CRITERION_HOME}")"
  repetitions_root="${criterion_parent}/criterion-repetitions"

  SCCACHE_FAILURES_LOG="${CI_PROJECT_DIR:-${TMPDIR:-/tmp}}/.cache-failures.log"
  trap cleanup_on_exit EXIT INT TERM

  pushd "${project_dir}" > /dev/null
  rm -rf "${repetitions_root}"

  message "Running benchmarks (BENCH_REPETITIONS=${bench_repetitions})"

  # Crate metadata for THIS checkout. Candidate and baseline checkouts can have different
  # members (e.g. a PR adding a new crate), so BENCH_PACKAGES resolves against this checkout.
  local metadata members
  metadata="$(cargo metadata --no-deps --format-version 1)"
  if [[ -z "${BENCH_PACKAGES:-}" ]]; then
    BENCH_PACKAGES="$(jq -r '.packages[] | select(any(.targets[]?; .kind[]? == "bench")) | .name' <<< "${metadata}" | tr '\n' ' ')"
  fi

  members="$(jq -r '.packages[].name' <<< "${metadata}")"
  local package_args=() features=() crate feature
  # BENCH_PACKAGES comes from the PR checkout. If the PR adds a crate, the baseline checkout
  # does not have it, and `cargo bench -p <crate>` would fail the whole baseline run.
  for crate in ${BENCH_PACKAGES}; do
    if ! grep -qxF "${crate}" <<< "${members}"; then
      message "Skipping '${crate}': not a member of this checkout"
      continue
    fi
    package_args+=(-p "${crate}")
    for feature in $(bench_features_for_crate "${crate}"); do
      features+=("${feature}")
    done
  done

  if (( ${#package_args[@]} == 0 )); then
    message "No benchmarkable crates present in this checkout; nothing to run."
    report_sccache_failures
    popd > /dev/null
    return 0
  fi

  local feature_args=()
  if (( ${#features[@]} > 0 )); then
    feature_args=(--features "$(IFS=,; echo "${features[*]}")")
  fi
  message "Benchmarking crates:${package_args[*]}"

  # Lower sample size to 50 with M = 5 repetitions (5 * 50 = 250 merged samples >= 105 floor).
  # Benchmark groups that call group.sample_size()/measurement_time()/warm_up_time()
  # override these flags, so not every bench gets 5 x 50 merged samples.
  local criterion_args=(--warm-up-time 1 --measurement-time 5 --sample-size=50)

  local build_json
  build_json="$(mktemp)"
  CLEANUP_PATHS+=("${build_json}")

  # Compile and measure in separate invocations so no sccache server is alive while anything is
  # timed. Running compiled binaries directly avoids Cargo's exclusive target/.cargo-lock.
  local built="false"
  if start_sccache; then
    if RUSTC_WRAPPER=sccache cargo bench "${package_args[@]}" "${feature_args[@]}" --no-run --message-format=json > "${build_json}"; then
      built="true"
    else
      message "sccache: compilation via the wrapper failed; retrying without a compiler cache"
      record_sccache_failure "SCCACHE SERVER FAILURE: compilation via the wrapper failed; the measuring run continues without a compiler cache"
    fi
    sccache --show-stats || :
    local sccache_stats sccache_io_errors sccache_io_detail
    sccache_stats="$(sccache --show-stats --stats-format json 2>/dev/null || echo '{}')"
    sccache_io_errors="$(jq -r '[.stats.cache_write_errors, .stats.cache_read_errors, .stats.cache_timeouts] | add // 0' <<< "${sccache_stats}")"
    if (( sccache_io_errors > 0 )); then
      sccache_io_detail="$(jq -r '"cache write errors=\(.stats.cache_write_errors), cache read errors=\(.stats.cache_read_errors), cache timeouts=\(.stats.cache_timeouts)"' <<< "${sccache_stats}")"
      record_sccache_failure "SCCACHE SERVER FAILURE: ${sccache_io_errors} cache storage IO errors during this job — ${sccache_io_detail}"
    fi
    sccache --stop-server > /dev/null 2>&1 || :
  fi

  if [[ "${built}" != "true" ]]; then
    cargo bench "${package_args[@]}" "${feature_args[@]}" --no-run --message-format=json > "${build_json}"
  fi

  PINNING_ENABLED="false"
  if can_pin_cpus; then
    PINNING_ENABLED="true"
    MAX_WORKERS="${MAX_CPUS}"
    message "Pinning repetitions to CPUs ${CPU_RANGE} (max ${MAX_WORKERS} busy threads)"
  else
    local host_cpus cpuset_info
    host_cpus="$(nproc 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null || echo 1)"
    cpuset_info="$(cat /sys/fs/cgroup/cpuset.cpus.effective 2>/dev/null || cat /sys/fs/cgroup/cpuset/cpuset.effective_cpus 2>/dev/null || echo "unknown")"
    MAX_WORKERS="${host_cpus}"
    (( MAX_WORKERS > MAX_CPUS )) && MAX_WORKERS="${MAX_CPUS}"
    message "CPU pinning (${CPU_RANGE}) unavailable (nproc=${host_cpus}, cpuset=${cpuset_info}); repetitions run unpinned, so the OS scheduler picks their CPUs (up to ${MAX_WORKERS} in parallel)"
  fi

  mkdir -p "${repetitions_root}"
  # Run every bench binary that the build above reported. jq turns each bench artifact in
  # the cargo JSON output into one tab-separated line: <bench name> <binary> <Cargo.toml>.
  local target_name exe manifest_path crate_dir crate_name
  while IFS=$'\t' read -r target_name exe manifest_path; do
    [[ -z "${exe}" ]] && continue
    crate_dir="$(dirname "${manifest_path}")"
    crate_name="$(basename "${crate_dir}")"
    message "Executing ${crate_name}/${target_name} (${bench_repetitions} repetitions) in ${crate_dir}"
    run_bench_repetitions "${exe}" "${crate_dir}" "${crate_name}:${target_name}" "${bench_repetitions}" "${repetitions_root}" "${criterion_args[@]}"
  done < <(jq -r 'select(.reason == "compiler-artifact" and (.target.kind | index("bench")) and .executable != null) | "\(.target.name)\t\(.executable)\t\(.manifest_path)"' "${build_json}")

  message "Finished running benchmarks"
  report_sccache_failures

  if [[ -n "${output_dir}" ]]; then
    if [[ "${output_dir}" != /* ]]; then
      output_dir="${current_path}/${output_dir}"
    fi
    copy_repetition_results "${repetitions_root}" "${output_dir}"
  fi

  popd > /dev/null
}

if [[ "${BASH_SOURCE[0]:-}" == "${0}" ]]; then
  main "$@"
fi
