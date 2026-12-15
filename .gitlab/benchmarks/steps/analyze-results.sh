#!/usr/bin/env bash

# Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0

set -eu

CI_JOB_DATE=$(date +%s)
export CI_JOB_DATE
CPU_MODEL=$(grep -Eo 'Model name: .*' "$ARTIFACTS_DIR/lscpu.txt" | sed 's/Model name://' | awk '{$1=$1;print}')
export CPU_MODEL

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]:-$0}")" &> /dev/null && pwd 2> /dev/null)"
readonly SCRIPT_DIR
# shellcheck disable=1091 # The script is not run from this directory so ./ relative path is incorrect
source "${SCRIPT_DIR}/config-benchmark-env.sh"
# shellcheck disable=1091 # The script is not run from this directory so ./ relative path is incorrect
source "${SCRIPT_DIR}/config-benchmark-analyzer.sh"

# One convert invocation per benchmark group, groups in parallel.
readonly BENCHMARK_ANALYZER_PARALLELISM="${BENCHMARK_ANALYZER_PARALLELISM:-8}"

function convert_benchmarks() {
  local config=$1 input_folder=$2 output_folder=$3
  local config_hash="${config^^}_HASH"
  local config_time="${config^^}_TIME"
  local config_branch="${config^^}_BRANCH"
  # Groups write to distinct outpaths, so they can convert concurrently; waiting
  # on a concrete pid is the only way not to lose an exit status (counting via
  # jobs -rp / wait -n loses statuses when several jobs finish together).
  local pids=()
  for benchmark_folder in "${input_folder}/criterion/"*; do
    if [[ -d "${benchmark_folder}" ]]; then
      local output
      output="${output_folder}/$(basename "${benchmark_folder}")"
      mkdir -p "${output}"
      local params="{\
        \"config\":\"${config}\", \
        \"baseline_or_candidate\":\"${config}\", \
        \"cpu_model\":\"$CPU_MODEL\", \
        \"ci_job_date\":\"$CI_JOB_DATE\", \
        \"ci_job_id\":\"$CI_JOB_ID\", \
        \"ci_pipeline_id\":\"$CI_PIPELINE_ID\", \
        \"git_commit_sha\":\"${!config_hash}\", \
        \"git_commit_date\":\"${!config_time}\", \
        \"git_branch\":\"${!config_branch}\" \
      }"
      # A group's converted.json merges every result dir of the group: the
      # converter merges its inputs into outpath, so all dirs must reach one
      # invocation — separate invocations would each overwrite the group file.
      # shellcheck disable=2046 # We want to split the find command
      find "${benchmark_folder}" -type d -regex '.*/new$' | sed 's/.*/"&"/' | xargs \
        benchmark_analyzer convert \
        --extra-params="${params}" \
        --framework=criterion \
        --automatic \
        --outpath="${output}/benchmark-${config}.converted.json" &
      pids+=($!)

      if (( ${#pids[@]} >= BENCHMARK_ANALYZER_PARALLELISM )); then
        wait "${pids[0]}"
        pids=("${pids[@]:1}")
      fi
    fi
  done

  for pid in "${pids[@]}"; do
    wait "${pid}"
  done
}

function analyze_reports() {
  local config=$1 folder=$2
  # shellcheck disable=2046 # We want to split the find command
  find "${folder}" -type f -name "benchmark-${config}.converted.json" | sed 's/.*/"&"/' | xargs \
    benchmark_analyzer analyze \
    --format=md \
    --groupby=group \
    --outpath="${folder}/analysis-${config}.md"
}

message "$(basename "$0") started"

# Clear stale outputs, but keep the .txt files: capture-hardware-software-info.sh wrote the
# hardware/software info there (lscpu, hwinfo, uname, ...), and it belongs in the artifacts.
find "${ARTIFACTS_DIR:?}" -mindepth 1 -maxdepth 1 ! -name '*.txt' -exec rm -rf {} +

for config in baseline candidate; do
  crp="${config^^}_REPORTS_PATH"
  if [[ -d "${!crp}" ]]; then
    convert_benchmarks "${config}" "${!crp}" "${ARTIFACTS_DIR}/${config}"
    analyze_reports "${config}" "${ARTIFACTS_DIR}/${config}"
  fi
done

if [[ -d "${ARTIFACTS_DIR}/baseline" ]]; then
  find "${ARTIFACTS_DIR}" -type f -name "benchmark-*.converted.json" | sed 's/.*/"&"/' | xargs \
    benchmark_analyzer compare pairwise \
    --baseline='{"config":"baseline"}' \
    --candidate='{"config":"candidate"}' \
    --format=md-nodejs \
    --outpath="${ARTIFACTS_DIR}/comparison-baseline-vs-candidate.md"
fi

message "$(basename "$0") finished"
