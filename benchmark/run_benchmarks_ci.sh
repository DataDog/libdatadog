#!/usr/bin/env bash

# Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0

set -eu

function message() {
  local message=$1 verbose=${2:-"true"}
  if [[ "${verbose}" == "true" ]]; then
    echo "$(date +"%T%:z"): $message"
  fi
}

CURRENT_PATH=$(pwd)
readonly CURRENT_PATH="${CURRENT_PATH%/}"
readonly SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]:-$0}")" &>/dev/null && pwd 2>/dev/null)"
readonly PROJECT_DIR="$(cd -- "${SCRIPT_DIR}/.." &>/dev/null && pwd)"
OUTPUT_DIR="${1:-}"

# Standard WallTime benches write to CRITERION_HOME (default: <target>/criterion),
# while custom measurements write to the sibling <base>/criterion-custom-measurements/.
# Keep CRITERION_HOME absolute (since binaries run from each crate subdir) and ending
# in /criterion so both trees always share $(dirname "$CRITERION_HOME") for copying and
# per-rep isolation.
CRITERION_HOME="${CRITERION_HOME:-${CARGO_TARGET_DIR:-${PROJECT_DIR}/target}/criterion}"
CRITERION_HOME="${CRITERION_HOME%/}"
[[ "${CRITERION_HOME}" == /* ]] || CRITERION_HOME="${CURRENT_PATH}/${CRITERION_HOME}"
[[ "${CRITERION_HOME}" == */criterion ]] || CRITERION_HOME="${CRITERION_HOME}/criterion"
export CRITERION_HOME
readonly criterion_parent="$(dirname "${CRITERION_HOME}")"

pushd "${PROJECT_DIR}" > /dev/null

readonly CACHE_FAILURES_LOG="${CI_PROJECT_DIR:-${TMPDIR:-/tmp}}/.cache-failures.log"
record_cache_failure() {
  echo "$*" >&2
  echo "$*" >> "${CACHE_FAILURES_LOG}" 2>/dev/null || :
}
report_cache_failures() {
  if [[ -e "${CACHE_FAILURES_LOG}" ]]; then
    echo "" >&2
    echo "CACHE FAILED:" >&2
    cat "${CACHE_FAILURES_LOG}" >&2
  fi
}

# The single source of truth for which crate-specific features each crate's benchmarks need.
# When scoping a run we must pass only the features for the selected crates (cargo errors on
# --features for a crate that isn't part of the selection).
bench_features_for_crate() {
  case "$1" in
    libdd-crashtracker) echo "libdd-crashtracker/benchmarking" ;;
    libdd-sampling) echo "libdd-sampling/v04_span libdd-sampling/bench-internals" ;;
    libdd-trace-utils) echo "libdd-trace-utils/bench-internals" ;;
    *) echo "" ;;
  esac
}

# Run benchmarks.
message "Running benchmarks"

# Crate metadata for THIS checkout. The candidate and baseline checkouts can have different members
# (e.g. a PR that adds a new benchmarked crate), so BENCH_PACKAGES is resolved against whichever
# checkout we're running in.
metadata="$(cargo metadata --no-deps --format-version 1)"

# BENCH_PACKAGES (optional, space-separated crate names) scopes the run to specific crates -- set by
# the GitLab benchmarks job so a PR only benchmarks the crates it impacts. When empty (e.g. a local
# run) default to every crate that declares a benchmark target, which is equivalent to --workspace.
if [[ -z "${BENCH_PACKAGES:-}" ]]; then
  BENCH_PACKAGES="$(jq -r '.packages[] | select(any(.targets[]?; .kind[]? == "bench")) | .name' <<< "$metadata" | tr '\n' ' ')"
fi

# Build the package and feature arguments from a single code path so the feature set always comes
# from bench_features_for_crate (no separate hardcoded list to drift out of sync). Skip any crate not
# present in this checkout, so `cargo bench -p <crate>` can't fail on the baseline for a crate the PR
# only just added (the baseline simply has no counterpart to compare against, which is correct).
members="$(jq -r '.packages[].name' <<< "$metadata")"
package_args=()
features=()
for crate in ${BENCH_PACKAGES}; do
  if ! grep -qxF "${crate}" <<< "$members"; then
    message "Skipping '${crate}': not a member of this checkout"
    continue
  fi
  package_args+=(-p "${crate}")
  for feature in $(bench_features_for_crate "${crate}"); do
    features+=("${feature}")
  done
done

# Start the shared compiler cache. Still best-effort either way: a compiler
# cache is an optimisation, and no cache problem may ever fail a benchmark job.
start_compiler_cache() {
  if ! command -v sccache > /dev/null 2>&1; then
    message "sccache not present in this image; building without a compiler cache"
    return 1
  fi
  local startup_output
  if ! startup_output="$(sccache --start-server 2>&1)"; then
    message "sccache: server startup failed; building without a compiler cache"
    message "sccache: --start-server reported: ${startup_output:-<no output>}"
    dump_compiler_cache_diagnostics
    record_cache_failure "SCCACHE SERVER FAILURE: server startup failed; building without a compiler cache — $(grep -m1 '^sccache: error:' <<< "${startup_output:-}" || echo "no error line captured")"
    return 1
  fi
  return 0
}

# $SCCACHE_ERROR_LOG is not in artifacts:paths; echo it into the job log.
# AWS_* names only -- one of them is a secret.
dump_compiler_cache_diagnostics() {
  message "sccache: AWS_* variables present: $(env | sed -n 's/^\(AWS_[A-Z_]*\)=.*/\1/p' | sort | tr '\n' ' ')"
  message "sccache: SCCACHE_* config: $(env | grep '^SCCACHE_' | sort | tr '\n' ' ')"
  if [[ -s "${SCCACHE_ERROR_LOG:-/nonexistent}" ]]; then
    message "sccache: last 50 lines of ${SCCACHE_ERROR_LOG}:"
    tail -n 50 "${SCCACHE_ERROR_LOG}" >&2
  else
    message "sccache: ${SCCACHE_ERROR_LOG:-unset} is empty or absent (server may have died before logging)"
  fi
}

if (( ${#package_args[@]} == 0 )); then
  message "No benchmarkable crates present in this checkout; nothing to run."
else
  feature_args=()
  if (( ${#features[@]} > 0 )); then
    feature_args=(--features "$(IFS=,; echo "${features[*]}")")
  fi
  message "Benchmarking crates:${package_args[*]}"

  criterion_args=(--warm-up-time 1 --measurement-time 5 --sample-size=200)

  build_json="$(mktemp)"
  trap 'rm -f "${build_json}"' EXIT

  # Compile and measure in separate invocations so no sccache server is alive while anything is
  # timed. Running the compiled bench binaries directly also avoids Cargo lockfile contention.
  built=false
  if start_compiler_cache; then
    if RUSTC_WRAPPER=sccache cargo bench "${package_args[@]}" "${feature_args[@]}" --no-run --message-format=json > "${build_json}"; then
      built=true
    else
      message "sccache: compilation via the wrapper failed; retrying without a compiler cache"
      record_cache_failure "SCCACHE SERVER FAILURE: compilation via the wrapper failed; the measuring run continues without a compiler cache"
    fi
    # Storage IO errors during the build (e.g. S3 hiccup) only show up in these
    # counters; surface them loudly instead of letting them read as cache misses.
    sccache --show-stats || :
    sccache_stats="$(sccache --show-stats --stats-format json 2>/dev/null || echo '{}')"
    sccache_io_errors="$(jq -r '[.stats.cache_write_errors, .stats.cache_read_errors, .stats.cache_timeouts] | add // 0' <<< "${sccache_stats}")"
    if (( sccache_io_errors > 0 )); then
      sccache_io_detail="$(jq -r '"cache write errors=\(.stats.cache_write_errors), cache read errors=\(.stats.cache_read_errors), cache timeouts=\(.stats.cache_timeouts)"' <<< "${sccache_stats}")"
      record_cache_failure "SCCACHE SERVER FAILURE: ${sccache_io_errors} cache storage IO errors during this job — ${sccache_io_detail}"
    fi
    sccache --stop-server > /dev/null 2>&1 || :
  fi

  if [[ "${built}" != "true" ]]; then
    cargo bench "${package_args[@]}" "${feature_args[@]}" --no-run --message-format=json > "${build_json}"
  fi

  # Execute each compiled bench binary directly from its crate cwd (single-rep M = 1 in PR 1).
  while IFS=$'\t' read -r exe manifest_path; do
    [[ -z "${exe}" ]] && continue
    crate_dir="$(dirname "${manifest_path}")"
    message "Executing $(basename "${exe}") in ${crate_dir}"
    (
      cd "${crate_dir}"
      "${exe}" --bench "${criterion_args[@]}"
    )
  done < <(jq -r 'select(.reason == "compiler-artifact" and (.target.kind | index("bench")) and .executable != null) | "\(.executable)\t\(.manifest_path)"' "${build_json}")

  rm -f "${build_json}"
fi
message "Finished running benchmarks"
report_cache_failures

# Copy the benchmark results to the output directory
if [[ -n "${OUTPUT_DIR}" ]]; then
  # Is this a relative path?
  if [[ "$OUTPUT_DIR" != /* ]]; then
    OUTPUT_DIR="${CURRENT_PATH}/${OUTPUT_DIR}"
  fi
  if [[ -d "${criterion_parent}" ]]; then
    message "Copying benchmark results to ${OUTPUT_DIR}"
    pushd "${criterion_parent}" > /dev/null
    for root_dir in criterion criterion-custom-measurements; do
      if [[ -d "${root_dir}" ]]; then
        find "${root_dir}" -type d -regex '.*/new$' | while IFS= read -r dir; do
          mkdir -p "${OUTPUT_DIR}/${dir}"
          cp -r "${dir}"/* "${OUTPUT_DIR}/${dir}"
        done
      fi
    done
    popd > /dev/null
  fi
fi
