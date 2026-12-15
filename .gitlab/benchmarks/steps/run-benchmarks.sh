#!/usr/bin/env bash

# Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0

set -eu

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]:-$0}")" &> /dev/null && pwd 2> /dev/null)"
readonly SCRIPT_DIR

# shellcheck disable=1091 # The script is not run from this directory so ./ relative path is incorrect
source "${SCRIPT_DIR}/config-logging.sh"

message "$(uname -a)"
message "$(basename "$0") started"

# shellcheck disable=1091 # The script is not run from this directory so ./ relative path is incorrect
VERBOSE="true" source "${SCRIPT_DIR}/config-benchmark-env.sh"

function get_source() {
  local repo_url=$1 dest=$2 target=$3
  if [[ -d "${dest}" ]]; then
    if [[ "${CACHE_LOCALLY:-false}" == "true" ]]; then
      # A cached checkout can be stale or from an earlier LOCAL_BRANCH; refresh it to the
      # requested revision so the run measures what its metadata claims. FETCH_HEAD handles
      # both branch names and commit SHAs.
      message "Source already checked out at ${dest}; refreshing to ${target} ..."
      git -C "${dest}" fetch origin "${target}"
      git -C "${dest}" checkout --detach FETCH_HEAD
      git -C "${dest}" submodule update --init --recursive
    else
      message "Source already checked out at ${dest}, skipping ..."
    fi
  else
    message "Checking out source from ${repo_url} to ${dest} at ${target}..."
    git clone "${repo_url}" "${dest}"
    git -C "${dest}" checkout "${target}"
    # Some benches read submodule data (e.g. libdd-ffe-test-suite loads ffe-system-test-data).
    git -C "${dest}" submodule update --init --recursive
  fi
}

function run_benchmarks() {
  local name=$1 benchmark_path=$2 artifacts_dir=$3
  if [[ -s "${benchmark_path}/run_benchmarks_ci.sh" ]]; then
    message "Running benchmarks for ${name}..."
    "${benchmark_path}/run_benchmarks_ci.sh" "${artifacts_dir}"
  else
    message "No benchmarks to run for ${name}. Skipping."
  fi
}

message "Setting up candidate source"
get_source "${UPSTREAM_REPO_URL}" "${CANDIDATE_PATH}" "${CANDIDATE_IDENTIFIER}"
# Read configuration again after the candidate source has been checked out
# shellcheck disable=1091 # The script is not run from this directory so ./ relative path is incorrect
VERBOSE="true" source "${SCRIPT_DIR}/config-benchmark-env.sh"

message "Setting up baseline source"
get_source "${UPSTREAM_REPO_URL}" "${BASELINE_PATH}" "${BASELINE_IDENTIFIER}"
# Read configuration again after the baseline source has been checked out
# shellcheck disable=1091 # The script is not run from this directory so ./ relative path is incorrect
source "${SCRIPT_DIR}/config-benchmark-env.sh"

run_benchmarks "candidate '${CANDIDATE_LONG_NAME}'" "${CANDIDATE_BENCHMARK_PATH}" "${CANDIDATE_REPORTS_PATH}"

run_benchmarks "baseline '${BASELINE_LONG_NAME}'" "${BASELINE_BENCHMARK_PATH}" "${BASELINE_REPORTS_PATH}"

message "$(basename "$0") finished"
