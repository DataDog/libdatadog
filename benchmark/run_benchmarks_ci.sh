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
    [[ -n "${pid}" ]] && kill "${pid}" 2>/dev/null || :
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

# Exclusive CPU count required by one repetition of `<crate>:<target>`.
# Matches code-verified max active threads during measurement:
# - libdd-profiling:main (`profiles_dictionary`): 16 scoped worker threads
# - *:trace_buffer: 8 senders + 1 coordinator + 1 ForkSafeRuntime Tokio worker = 10 threads
# - libdd-ipc:ipc: 1 main client + 1 spawned current_thread Tokio server = 2 threads
# - all other targets: 1 thread (Criterion's rayon pool is capped via RAYON_NUM_THREADS=1)
function bench_cpu_width() {
  case "$1:$2" in
    libdd-profiling:main | *:profiles_dictionary) echo 16 ;;
    *:trace_buffer) echo 10 ;;
    libdd-ipc:ipc) echo 2 ;;
    *) echo 1 ;;
  esac
}

# Relative LPT priority for known long-running binaries (higher starts earlier at t = 0).
# Ties break by descending compiled binary size so discovery never executes `--list`.
function bench_priority() {
  case "$1:$2" in
    libdd-trace-utils:vec_map_bench) echo 50 ;;
    libdd-trace-obfuscation:trace_obfuscation) echo 40 ;;
    libdd-ddsketch:ddsketch_bench) echo 35 ;;
    libdd-sampling:sampling_bench) echo 30 ;;
    libdd-profiling-heap-allocator:sampler_overhead) echo 25 ;;
    libdd-sampling:glob_matcher_bench) echo 20 ;;
    libdd-ffe-test-suite:ffe-eval | libdd-trace-utils:main) echo 15 ;;
    *) echo 10 ;;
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

# Validate and resolve `MAX_WORKERS` from `BENCH_MAX_WORKERS`, `PINNING_ENABLED`, and host CPUs.
function resolve_max_workers() {
  local pinning_enabled=$1 host_cpus=$2
  local upper_bound="${MAX_CPUS}"
  if [[ "${pinning_enabled}" != "true" ]] && (( host_cpus < upper_bound )); then
    upper_bound="${host_cpus}"
  fi
  (( upper_bound < 1 )) && upper_bound=1

  local requested="${BENCH_MAX_WORKERS:-}"
  if [[ -n "${requested}" ]]; then
    if ! [[ "${requested}" =~ ^[1-9][0-9]*$ ]]; then
      echo "ERROR: BENCH_MAX_WORKERS must be a positive integer, got '${requested}'" >&2
      return 2
    fi
    if (( requested > upper_bound )); then
      echo "${upper_bound}"
    else
      echo "${requested}"
    fi
  else
    echo "${upper_bound}"
  fi
}

# Format a sorted space-separated list of 0-based slot indices as compact `taskset -c` ranges
# anchored at `FIRST_CPU` (e.g. "0 1 2 3" -> "24-27", "0 1 4" -> "24-25,28").
function format_cpu_spec() {
  local slots_str=$1
  local spec="" range_start="" range_prev="" slot cpu
  for slot in ${slots_str}; do
    cpu=$(( FIRST_CPU + slot ))
    if [[ -z "${range_start}" ]]; then
      range_start="${cpu}"
      range_prev="${cpu}"
    elif (( cpu == range_prev + 1 )); then
      range_prev="${cpu}"
    else
      if [[ -n "${spec}" ]]; then spec="${spec},"; fi
      if (( range_start == range_prev )); then
        spec="${spec}${range_start}"
      else
        spec="${spec}${range_start}-${range_prev}"
      fi
      range_start="${cpu}"
      range_prev="${cpu}"
    fi
  done
  if [[ -n "${range_start}" ]]; then
    if [[ -n "${spec}" ]]; then spec="${spec},"; fi
    if (( range_start == range_prev )); then
      spec="${spec}${range_start}"
    else
      spec="${spec}${range_start}-${range_prev}"
    fi
  fi
  echo "${spec}"
}

# Merge one finished work item's isolated `criterion` and `criterion-custom-measurements`
# `*/new` scenario directories into `${repetitions_root}/repetition-${repetition}/`, failing
# loudly if two work items ever produce the same scenario directory.
function merge_item_results() {
  local item_rep_dir=$1 repetitions_root=$2 repetition=$3
  local dest_rep_dir="${repetitions_root}/repetition-${repetition}"
  local tree dir rel target_dir

  for tree in criterion criterion-custom-measurements; do
    [[ -d "${item_rep_dir}/${tree}" ]] || continue
    while IFS= read -r dir; do
      rel="${dir#${item_rep_dir}/}"
      target_dir="${dest_rep_dir}/${rel}"
      if [[ -d "${target_dir}" ]]; then
        message "ERROR: duplicate benchmark scenario directory '${rel}' in repetition ${repetition}" >&2
        return 1
      fi
      mkdir -p "${target_dir}"
      cp -r "${dir}/." "${target_dir}"
    done < <(find "${item_rep_dir}/${tree}" -type d -name new)
  done

  rm -rf "${item_rep_dir}"
  return 0
}

# Run all `(binary, repetition)` work items from `<binaries_tsv>` (lines: `<bench_id>\t<exe>\t<crate_dir>`)
# across a unified width-aware dynamic CPU pool.
# Reads: PINNING_ENABLED ("true"/"false"), MAX_WORKERS, BENCH_ISOLATE_WIDE ("true"/"false").
function run_benchmark_pool() {
  local repetitions=$1 repetitions_root=$2 binaries_tsv=$3
  shift 3
  local criterion_args=("$@")

  local max_workers="${MAX_WORKERS:-${MAX_CPUS}}"
  local isolate_wide="${BENCH_ISOLATE_WIDE:-false}"
  if [[ "${isolate_wide}" != "true" && "${isolate_wide}" != "false" ]]; then
    echo "ERROR: BENCH_ISOLATE_WIDE must be 'true' or 'false', got '${isolate_wide}'" >&2
    return 2
  fi

  # Sort binaries widest-first, then longest-first (LPT) without executing `--list`.
  local sorted_tsv
  sorted_tsv="$(mktemp)"
  CLEANUP_PATHS+=("${sorted_tsv}")

  local bench_id exe crate_dir crate_name target_name width priority size_bytes
  while IFS=$'\t' read -r bench_id exe crate_dir; do
    [[ -z "${exe}" ]] && continue
    crate_name="${bench_id%%:*}"
    target_name="${bench_id#*:}"
    width="$(bench_cpu_width "${crate_name}" "${target_name}")"
    priority="$(bench_priority "${crate_name}" "${target_name}")"
    size_bytes="$(stat -c%s "${exe}" 2>/dev/null || stat -f%z "${exe}" 2>/dev/null || echo 0)"
    printf '%s\t%s\t%s\t%s\t%s\t%s\n' \
      "${width}" "${priority}" "${size_bytes}" "${bench_id}" "${exe}" "${crate_dir}" >> "${sorted_tsv}"
  done < "${binaries_tsv}"

  if [[ ! -s "${sorted_tsv}" ]]; then
    return 0
  fi

  # Expand sorted binaries into contiguous `(binary, repetition 1..M)` work items so all M
  # repetitions of the widest/longest binary launch first at t = 0.
  local item_bench_ids=() item_exes=() item_crate_dirs=() item_widths=() item_reps=()
  local eff_width rep
  while IFS=$'\t' read -r width priority size_bytes bench_id exe crate_dir; do
    eff_width="${width}"
    (( eff_width > max_workers )) && eff_width="${max_workers}"
    rep=1
    while (( rep <= repetitions )); do
      item_bench_ids+=("${bench_id}")
      item_exes+=("${exe}")
      item_crate_dirs+=("${crate_dir}")
      item_widths+=("${eff_width}")
      item_reps+=("${rep}")
      rep=$(( rep + 1 ))
    done
  done < <(sort -t$'\t' -k1,1nr -k2,2nr -k3,3nr "${sorted_tsv}")

  local total_items="${#item_bench_ids[@]}"
  if (( total_items == 0 )); then
    return 0
  fi

  local work_root
  work_root="$(mktemp -d)"
  CLEANUP_PATHS+=("${work_root}")

  # CPU slot pool: slot_free[i] = 1 (free) or 0 (busy) for 0 <= i < max_workers.
  local slot_free=() i
  i=0
  while (( i < max_workers )); do
    slot_free+=("1")
    i=$(( i + 1 ))
  done
  local free_slots="${max_workers}"

  # Active job arrays indexed by job_idx (0..total_items-1).
  local item_state=() item_pids=() item_reserved_slots=() item_cpu_labels=() item_rc_files=() item_logs=() item_homes=() item_starts=()
  i=0
  while (( i < total_items )); do
    item_state+=("queued")
    item_pids+=("")
    item_reserved_slots+=("")
    item_cpu_labels+=("")
    item_rc_files+=("")
    item_logs+=("")
    item_homes+=("")
    item_starts+=("0")
    i=$(( i + 1 ))
  done

  local active_count=0 queued_count="${total_items}" exit_code=0 stop_dispatch="false"

  while (( active_count > 0 )) || { (( queued_count > 0 )) && [[ "${stop_dispatch}" != "true" ]]; }; do
    # 1. Dispatch ready queued items (widest-first LPT order; scan allows narrow items to
    # backfill free CPUs while a wide item waits, unless BENCH_ISOLATE_WIDE=true).
    if [[ "${stop_dispatch}" != "true" ]] && (( queued_count > 0 && free_slots > 0 )); then
      local wide_waiting="false"
      i=0
      while (( i < total_items && free_slots > 0 )); do
        if [[ "${item_state[$i]}" != "queued" ]]; then
          i=$(( i + 1 ))
          continue
        fi

        local need="${item_widths[$i]}"
        local reserve_count="${need}"
        if [[ "${isolate_wide}" == "true" ]] && (( need > 1 )); then
          reserve_count="${max_workers}"
          if (( free_slots < max_workers )); then
            # Avoid starving an isolated wide item behind an endless stream of 1-CPU items.
            wide_waiting="true"
            i=$(( i + 1 ))
            continue
          fi
        fi

        if [[ "${wide_waiting}" == "true" ]] && (( need == 1 )); then
          i=$(( i + 1 ))
          continue
        fi

        if (( free_slots < reserve_count )); then
          i=$(( i + 1 ))
          continue
        fi

        # Allocate `need` CPUs for taskset (preferring a contiguous slice) and mark
        # `reserve_count` slots busy (all slots when BENCH_ISOLATE_WIDE=true and need > 1).
        local taskset_slots="" reserved_slots=""
        if (( reserve_count == max_workers )); then
          local s=0
          while (( s < max_workers )); do
            slot_free[$s]=0
            reserved_slots="${reserved_slots:+${reserved_slots} }${s}"
            if (( s < need )); then
              taskset_slots="${taskset_slots:+${taskset_slots} }${s}"
            fi
            s=$(( s + 1 ))
          done
        else
          # First pass: look for a contiguous run of `need` free slots.
          local run_start=-1 run_len=0 s=0
          while (( s < max_workers )); do
            if (( slot_free[$s] == 1 )); then
              (( run_len == 0 )) && run_start="${s}"
              run_len=$(( run_len + 1 ))
              if (( run_len == need )); then
                break
              fi
            else
              run_start=-1
              run_len=0
            fi
            s=$(( s + 1 ))
          done

          if (( run_len == need )); then
            local k=0
            while (( k < need )); do
              local idx=$(( run_start + k ))
              slot_free[$idx]=0
              taskset_slots="${taskset_slots:+${taskset_slots} }${idx}"
              k=$(( k + 1 ))
            done
          else
            # Fallback when fragmented: pick the lowest `need` free slots.
            local picked=0 s=0
            while (( s < max_workers && picked < need )); do
              if (( slot_free[$s] == 1 )); then
                slot_free[$s]=0
                taskset_slots="${taskset_slots:+${taskset_slots} }${s}"
                picked=$(( picked + 1 ))
              fi
              s=$(( s + 1 ))
            done
          fi
          reserved_slots="${taskset_slots}"
        fi
        free_slots=$(( free_slots - reserve_count ))

        local cpu_spec="" cpu_label=""
        local cmd=("${item_exes[$i]}" --bench "${criterion_args[@]+"${criterion_args[@]}"}")
        if [[ "${PINNING_ENABLED:-false}" == "true" ]]; then
          cpu_spec="$(format_cpu_spec "${taskset_slots}")"
          cpu_label="cpus ${cpu_spec}"
          cmd=(taskset -c "${cpu_spec}" "${cmd[@]}")
        else
          cpu_label="unpinned x${need}"
        fi

        local item_rep_dir="${work_root}/item-${i}/repetition-${item_reps[$i]}"
        local item_home="${item_rep_dir}/criterion"
        local item_log="${work_root}/item-${i}.log"
        local rc_file="${work_root}/item-${i}.rc"
        mkdir -p "${item_home}"

        local crate_wd="${item_crate_dirs[$i]}"
        # Atomic `.rc` sentinel avoids bash 4.3+ `wait -n` and `kill -0` zombie ambiguity.
        # Forward TERM/INT directly to the bench child so cleanup leaves zero orphans.
        (
          export CRITERION_HOME="${item_home}"
          export RAYON_NUM_THREADS=1
          cd "${crate_wd}"
          child_pid=""
          forward_signal() {
            if [[ -n "${child_pid}" ]]; then
              kill "${child_pid}" 2>/dev/null || :
            fi
            exit 143
          }
          trap forward_signal TERM INT
          "${cmd[@]}" &
          child_pid=$!
          rc=0
          wait "${child_pid}" || rc=$?
          printf '%s\n' "${rc}" > "${rc_file}.tmp"
          mv "${rc_file}.tmp" "${rc_file}"
          exit "${rc}"
        ) > "${item_log}" 2>&1 &
        local worker_pid=$!

        item_state[$i]="running"
        item_pids[$i]="${worker_pid}"
        item_reserved_slots[$i]="${reserved_slots}"
        item_cpu_labels[$i]="${cpu_label}"
        item_rc_files[$i]="${rc_file}"
        item_logs[$i]="${item_log}"
        item_homes[$i]="${item_rep_dir}"
        item_starts[$i]="$(date +%s)"
        CLEANUP_PIDS+=("${worker_pid}")
        active_count=$(( active_count + 1 ))
        queued_count=$(( queued_count - 1 ))

        message "[${cpu_label}] started ${item_bench_ids[$i]} rep ${item_reps[$i]}/${repetitions}"
        i=$(( i + 1 ))
      done
    fi

    # 2. Reap any finished workers via their atomic `.rc` sentinel files.
    local reaped="false"
    i=0
    while (( i < total_items )); do
      if [[ "${item_state[$i]}" == "running" && -f "${item_rc_files[$i]}" ]]; then
        reaped="true"
        local child_rc=0
        if wait "${item_pids[$i]}"; then
          child_rc=0
        else
          child_rc=$?
        fi

        local now_ts elapsed_s
        now_ts="$(date +%s)"
        elapsed_s=$(( now_ts - item_starts[$i] ))

        # Free all slots reserved by this item.
        local s
        for s in ${item_reserved_slots[$i]}; do
          slot_free[$s]=1
          free_slots=$(( free_slots + 1 ))
        done

        # Prune reaped PID from CLEANUP_PIDS so cleanup_on_exit never signals recycled PIDs.
        local new_cleanup_pids=() p
        for p in "${CLEANUP_PIDS[@]+"${CLEANUP_PIDS[@]}"}"; do
          if [[ "${p}" != "${item_pids[$i]}" ]]; then
            new_cleanup_pids+=("${p}")
          fi
        done
        CLEANUP_PIDS=("${new_cleanup_pids[@]+"${new_cleanup_pids[@]}"}")

        item_state[$i]="done"
        active_count=$(( active_count - 1 ))

        if (( child_rc != 0 )); then
          message "ERROR: [${item_cpu_labels[$i]}] repetition ${item_reps[$i]} of ${item_bench_ids[$i]} failed with exit code ${child_rc} (${elapsed_s}s)" >&2
          if [[ -s "${item_logs[$i]}" ]]; then
            cat "${item_logs[$i]}" >&2
          fi
          (( exit_code == 0 )) && exit_code="${child_rc}"
          stop_dispatch="true"
        else
          if ! merge_item_results "${item_homes[$i]}" "${repetitions_root}" "${item_reps[$i]}"; then
            (( exit_code == 0 )) && exit_code=1
            stop_dispatch="true"
          else
            message "[${item_cpu_labels[$i]}] finished ${item_bench_ids[$i]} rep ${item_reps[$i]}/${repetitions} (${elapsed_s}s)"
          fi
        fi
        rm -f "${item_logs[$i]}" "${item_rc_files[$i]}"
      fi
      i=$(( i + 1 ))
    done

    if [[ "${reaped}" != "true" ]] && (( active_count > 0 )); then
      sleep 0.2
    fi
  done

  return "${exit_code}"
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

  local isolate_wide="${BENCH_ISOLATE_WIDE:-false}"
  if [[ "${isolate_wide}" != "true" && "${isolate_wide}" != "false" ]]; then
    echo "ERROR: BENCH_ISOLATE_WIDE must be 'true' or 'false', got '${isolate_wide}'" >&2
    return 2
  fi

  local host_cpus
  host_cpus="$(nproc 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null || echo 1)"
  PINNING_ENABLED="false"
  if can_pin_cpus; then
    PINNING_ENABLED="true"
  fi
  MAX_WORKERS="$(resolve_max_workers "${PINNING_ENABLED}" "${host_cpus}")"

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
  trap cleanup_on_exit EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM

  pushd "${project_dir}" > /dev/null
  rm -rf "${repetitions_root}"

  message "Running benchmarks (BENCH_REPETITIONS=${bench_repetitions}, MAX_WORKERS=${MAX_WORKERS}, BENCH_ISOLATE_WIDE=${isolate_wide})"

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

  if [[ "${PINNING_ENABLED}" == "true" ]]; then
    message "Pinning benchmarks to CPUs ${FIRST_CPU}-$(( FIRST_CPU + MAX_WORKERS - 1 )) (max ${MAX_WORKERS} busy CPUs, RAYON_NUM_THREADS=1)"
  else
    local cpuset_info
    cpuset_info="$(cat /sys/fs/cgroup/cpuset.cpus.effective 2>/dev/null || cat /sys/fs/cgroup/cpuset/cpuset.effective_cpus 2>/dev/null || echo "unknown")"
    message "CPU pinning (${CPU_RANGE}) unavailable (nproc=${host_cpus}, cpuset=${cpuset_info}); benchmarks run unpinned, so the OS scheduler picks their CPUs (up to ${MAX_WORKERS} busy CPUs, RAYON_NUM_THREADS=1)"
  fi

  mkdir -p "${repetitions_root}"
  # Build the list of compiled bench binaries reported by cargo's JSON output.
  local binaries_tsv
  binaries_tsv="$(mktemp)"
  CLEANUP_PATHS+=("${binaries_tsv}")

  local target_name exe manifest_path crate_dir crate_name
  while IFS=$'\t' read -r target_name exe manifest_path; do
    [[ -z "${exe}" ]] && continue
    crate_dir="$(dirname "${manifest_path}")"
    crate_name="$(basename "${crate_dir}")"
    printf '%s:%s\t%s\t%s\n' "${crate_name}" "${target_name}" "${exe}" "${crate_dir}" >> "${binaries_tsv}"
  done < <(jq -r 'select(.reason == "compiler-artifact" and (.target.kind | index("bench")) and .executable != null) | "\(.target.name)\t\(.executable)\t\(.manifest_path)"' "${build_json}")

  run_benchmark_pool "${bench_repetitions}" "${repetitions_root}" "${binaries_tsv}" "${criterion_args[@]}"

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
