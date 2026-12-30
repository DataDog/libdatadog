#!/usr/bin/env bash

# Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0

set -eu

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]:-$0}")" &> /dev/null && pwd 2> /dev/null)"
readonly SCRIPT_DIR
# shellcheck disable=1091 # The script is not run from this directory so ./ relative path is incorrect
source "${SCRIPT_DIR}/config-logging.sh"
# shellcheck disable=1091 # The script is not run from this directory so ./ relative path is incorrect
source "${SCRIPT_DIR}/config-benchmark-analyzer.sh"

# One convert/merge invocation per benchmark group, groups in parallel.
readonly BENCHMARK_ANALYZER_PARALLELISM="${BENCHMARK_ANALYZER_PARALLELISM:-8}"

TMP_DIRS=()
cleanup_tmp_dirs() {
  local d
  for d in "${TMP_DIRS[@]+"${TMP_DIRS[@]}"}"; do
    rm -rf "${d}"
  done
}
trap cleanup_tmp_dirs EXIT

readonly CUSTOM_METRICS=("allocated_mem")

function map_custom_measurement_to_metric() {
  case "$1" in
    allocated_bytes) echo "allocated_mem" ;;
    *)
      echo "ERROR: unknown custom measurement '$1' in criterion-custom-measurements/" >&2
      return 1
      ;;
  esac
}

function build_extra_params() {
  local config=$1
  local prefix
  case "${config}" in
    baseline) prefix="BASELINE" ;;
    candidate) prefix="CANDIDATE" ;;
    *) prefix="$(printf '%s' "${config}" | tr '[:lower:]' '[:upper:]')" ;;
  esac
  local config_hash="${prefix}_HASH"
  local config_time="${prefix}_TIME"
  local config_branch="${prefix}_BRANCH"
  printf '{
    "config":"%s",
    "baseline_or_candidate":"%s",
    "cpu_model":"%s",
    "ci_job_date":"%s",
    "ci_job_id":"%s",
    "ci_pipeline_id":"%s",
    "git_commit_sha":"%s",
    "git_commit_date":"%s",
    "git_branch":"%s"
  }' \
    "${config}" \
    "${config}" \
    "${CPU_MODEL}" \
    "${CI_JOB_DATE}" \
    "${CI_JOB_ID}" \
    "${CI_PIPELINE_ID}" \
    "${!config_hash}" \
    "${!config_time}" \
    "${!config_branch}"
}

function convert_root() {
  local config=$1 input_root=$2 output_folder=$3
  local params
  params="$(build_extra_params "${config}")"

  # Groups write to distinct outpaths, so they can convert concurrently; waiting
  # on a concrete pid is the only way not to lose an exit status (counting via
  # jobs -rp / wait -n loses statuses when several jobs finish together).
  local pids=()

  # Standard WallTime benches (and legacy main baseline allocation benches during rollout).
  for benchmark_folder in "${input_root}/criterion/"*; do
    [[ -d "${benchmark_folder}" ]] || continue
    local new_dirs=()
    local d
    while IFS= read -r d; do
      new_dirs+=("${d}")
    done < <(find "${benchmark_folder}" -type d -regex '.*/new$')
    (( ${#new_dirs[@]} > 0 )) || continue

    local output="${output_folder}/$(basename "${benchmark_folder}")"
    mkdir -p "${output}"
    benchmark_analyzer convert \
      --extra-params="${params}" \
      --framework=criterion \
      --outpath="${output}/benchmark-${config}.converted.json" \
      "${new_dirs[@]}" &
    pids+=($!)

    if (( ${#pids[@]} >= BENCHMARK_ANALYZER_PARALLELISM )); then
      wait "${pids[0]}"
      pids=("${pids[@]:1}")
    fi
  done

  # Custom measurements written under criterion-custom-measurements/<measurement>/<group>.
  for measurement_dir in "${input_root}/criterion-custom-measurements/"*; do
    [[ -d "${measurement_dir}" ]] || continue
    local measurement metric
    measurement="$(basename "${measurement_dir}")"
    metric="$(map_custom_measurement_to_metric "${measurement}")"

    for benchmark_folder in "${measurement_dir}/"*; do
      [[ -d "${benchmark_folder}" ]] || continue
      local new_dirs=()
      local d
      while IFS= read -r d; do
        new_dirs+=("${d}")
      done < <(find "${benchmark_folder}" -type d -regex '.*/new$')
      (( ${#new_dirs[@]} > 0 )) || continue

      local group_name output
      group_name="$(basename "${benchmark_folder}")"
      output="${output_folder}/${group_name}-${metric}"
      mkdir -p "${output}"
      benchmark_analyzer convert \
        --extra-params="${params}" \
        --framework=criterion \
        --metric="${metric}" \
        --outpath="${output}/benchmark-${config}.converted.json" \
        "${new_dirs[@]}" &
      pids+=($!)

      if (( ${#pids[@]} >= BENCHMARK_ANALYZER_PARALLELISM )); then
        wait "${pids[0]}"
        pids=("${pids[@]:1}")
      fi
    done
  done

  local pid
  for pid in "${pids[@]+"${pids[@]}"}"; do
    wait "${pid}"
  done
}

function convert_benchmarks() {
  local config=$1 input_folder=$2 output_folder=$3

  local repetition_dirs=()
  local d
  for d in "${input_folder}"/repetition-*; do
    [[ -d "${d}" ]] && repetition_dirs+=("${d}")
  done

  # Single-repetition layout (no repetition-* subdirectories): convert directly into output_folder.
  if (( ${#repetition_dirs[@]} == 0 )); then
    convert_root "${config}" "${input_folder}" "${output_folder}"
    return
  fi

  # Convert each repetition into a temp dir first so output_folder only holds final merged files
  # (downstream upload/compare globs walk output_folder recursively).
  local tmp_dir
  tmp_dir="$(mktemp -d)"
  TMP_DIRS+=("${tmp_dir}")

  local repetition_dir
  for repetition_dir in "${repetition_dirs[@]}"; do
    convert_root "${config}" "${repetition_dir}" "${tmp_dir}/$(basename "${repetition_dir}")"
  done

  local keys=()
  local seen_keys=""
  local repetition_out key
  for repetition_out in "${tmp_dir}"/repetition-*/*; do
    [[ -d "${repetition_out}" ]] || continue
    key="$(basename "${repetition_out}")"
    if ! grep -qxF "${key}" <<< "${seen_keys}"; then
      seen_keys+="${key}"$'\n'
      keys+=("${key}")
    fi
  done

  local pids=()
  for key in "${keys[@]+"${keys[@]}"}"; do
    local repetition_files=()
    for repetition_dir in "${repetition_dirs[@]}"; do
      local repetition_file="${tmp_dir}/$(basename "${repetition_dir}")/${key}/benchmark-${config}.converted.json"
      if [[ -f "${repetition_file}" ]]; then
        repetition_files+=("${repetition_file}")
      fi
    done
    (( ${#repetition_files[@]} > 0 )) || continue

    mkdir -p "${output_folder}/${key}"
    if (( ${#repetition_files[@]} == 1 )); then
      cp "${repetition_files[0]}" "${output_folder}/${key}/benchmark-${config}.converted.json"
    else
      benchmark_analyzer merge \
        --outpath="${output_folder}/${key}/benchmark-${config}.converted.json" \
        "${repetition_files[@]}" &
      pids+=($!)

      if (( ${#pids[@]} >= BENCHMARK_ANALYZER_PARALLELISM )); then
        wait "${pids[0]}"
        pids=("${pids[@]:1}")
      fi
    fi
  done

  local pid
  for pid in "${pids[@]+"${pids[@]}"}"; do
    wait "${pid}"
  done
}

function collect_converted_files() {
  local config=$1
  shift
  local dir file
  for dir in "$@"; do
    [[ -d "${dir}/${config}" ]] || continue
    while IFS= read -r file; do
      echo "${file}"
    done < <(find "${dir}/${config}" -type f -name "benchmark-${config}.converted.json" | sort)
  done
}

function analyze_reports() {
  local config=$1 out_folder=$2
  shift 2
  (( $# > 0 )) || return 0
  mkdir -p "${out_folder}"
  benchmark_analyzer analyze \
    --format=md \
    --groupby=group \
    --outpath="${out_folder}/analysis-${config}.md" \
    "$@"
}

# Convert raw Criterion outputs in CANDIDATE_REPORTS_PATH / BASELINE_REPORTS_PATH into
# merged `benchmark-{candidate,baseline}.converted.json` files inside ARTIFACTS_DIR.
function run_convert() {
  CI_JOB_DATE=$(date +%s)
  export CI_JOB_DATE
  CPU_MODEL=$(grep -Eo 'Model name: .*' "${ARTIFACTS_DIR}/lscpu.txt" | sed 's/Model name://' | awk '{$1=$1;print}')
  export CPU_MODEL

  # shellcheck disable=1091 # The script is not run from this directory so ./ relative path is incorrect
  source "${SCRIPT_DIR}/config-benchmark-env.sh"

  # Clear stale outputs, but keep the .txt files: capture-hardware-software-info.sh wrote the
  # hardware/software info there (lscpu, hwinfo, uname, ...), and it belongs in the artifacts.
  find "${ARTIFACTS_DIR:?}" -mindepth 1 -maxdepth 1 ! -name '*.txt' -exec rm -rf {} +

  local config crp
  for config in baseline candidate; do
    case "${config}" in
      baseline) crp="BASELINE_REPORTS_PATH" ;;
      candidate) crp="CANDIDATE_REPORTS_PATH" ;;
    esac
    if [[ -d "${!crp}" ]]; then
      convert_benchmarks "${config}" "${!crp}" "${ARTIFACTS_DIR}/${config}"
    fi
  done
}

# Generate a single unified Markdown analysis and pairwise comparison in ARTIFACTS_DIR from
# already-converted JSON files across one or more shard directories (defaults to ARTIFACTS_DIR).
function run_report() {
  local input_dirs=("$@")
  if (( ${#input_dirs[@]} == 0 )); then
    input_dirs=("${ARTIFACTS_DIR}")
  fi

  local baseline_files=() candidate_files=() file
  while IFS= read -r file; do
    baseline_files+=("${file}")
  done < <(collect_converted_files "baseline" "${input_dirs[@]}")

  while IFS= read -r file; do
    candidate_files+=("${file}")
  done < <(collect_converted_files "candidate" "${input_dirs[@]}")

  if (( ${#baseline_files[@]} > 0 )); then
    analyze_reports "baseline" "${ARTIFACTS_DIR}/baseline" "${baseline_files[@]}"
  fi
  if (( ${#candidate_files[@]} > 0 )); then
    analyze_reports "candidate" "${ARTIFACTS_DIR}/candidate" "${candidate_files[@]}"
  fi

  if (( ${#baseline_files[@]} > 0 )); then
    # TODO: remove this guard once main produces criterion-custom-measurements/ (every
    # baseline will emit *-<metric>).
    # Older baselines may still emit custom-measurement scenarios (e.g. `allocated_bytes`)
    # under `criterion/` as `execution_time`, while candidate emits them under
    # `criterion-custom-measurements/` as `allocated_mem`. `benchmark_analyzer compare
    # pairwise` crashes with IndexError if a scenario is present on both sides with disjoint
    # metrics, so exclude `candidate/*-<metric>` from pairwise comparison whenever `baseline`
    # has no `*-<metric>` files across any shard (conversion, analysis, S3, and BP API upload
    # still keep them).
    local skip_candidate_metrics=()
    local metric has_baseline_metric f
    for metric in "${CUSTOM_METRICS[@]}"; do
      has_baseline_metric=false
      for f in "${baseline_files[@]}"; do
        if [[ "$(basename "$(dirname "${f}")")" == *"-${metric}" ]]; then
          has_baseline_metric=true
          break
        fi
      done
      if [[ "${has_baseline_metric}" != "true" ]]; then
        skip_candidate_metrics+=("${metric}")
      fi
    done

    local compare_files=("${baseline_files[@]}")
    local parent_dir skip_file
    for file in "${candidate_files[@]+"${candidate_files[@]}"}"; do
      skip_file=false
      parent_dir="$(basename "$(dirname "${file}")")"
      for metric in "${skip_candidate_metrics[@]+"${skip_candidate_metrics[@]}"}"; do
        if [[ "${parent_dir}" == *"-${metric}" ]]; then
          skip_file=true
          break
        fi
      done
      if [[ "${skip_file}" != "true" ]]; then
        compare_files+=("${file}")
      fi
    done

    if (( ${#compare_files[@]} > 0 )); then
      benchmark_analyzer compare pairwise \
        --baseline='{"config":"baseline"}' \
        --candidate='{"config":"candidate"}' \
        --format=md-nodejs \
        --outpath="${ARTIFACTS_DIR}/comparison-baseline-vs-candidate.md" \
        "${compare_files[@]}"
    fi
  fi
}

function main() {
  local mode="${1:-all}"
  if (( $# > 0 )); then
    shift
  fi

  message "$(basename "$0") (${mode}) started"

  case "${mode}" in
    convert)
      run_convert
      ;;
    report)
      run_report "$@"
      ;;
    all)
      run_convert
      run_report "${ARTIFACTS_DIR}"
      ;;
    *)
      echo "ERROR: unknown mode '${mode}'. Expected: convert | report [dir...] | all" >&2
      return 2
      ;;
  esac

  message "$(basename "$0") (${mode}) finished"
}

if [[ "${BASH_SOURCE[0]:-}" == "${0}" ]]; then
  main "$@"
fi
