#!/usr/bin/env bash

# Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0

# shellcheck disable=1091 # The script is not run from this directory so ./ relative path is incorrect
source "${SCRIPT_DIR}/config-logging.sh"

CURRENT_PATH=$(pwd)
CURRENT_PATH="${CURRENT_PATH%/}"

# Location of the benchmark artefacts inside the checked out version
export WORKSPACE_PATH="${CURRENT_PATH}/workspace"
export REPORTS_PATH="${WORKSPACE_PATH}/reports"
export BASELINE_PATH="${WORKSPACE_PATH}/baseline"
export BASELINE_BENCHMARK_PATH="${BASELINE_PATH}/benchmark"
export BASELINE_REPORTS_PATH="$REPORTS_PATH/baseline"
export CANDIDATE_PATH="${WORKSPACE_PATH}/candidate"
export CANDIDATE_BENCHMARK_PATH="${CANDIDATE_PATH}/benchmark"
export CANDIDATE_REPORTS_PATH="$REPORTS_PATH/candidate"

VERBOSE=${VERBOSE:-"false"}

function git_get_information() {
  local repo_path=$1
  local repo_head=${2:-HEAD}
  local hash
  hash=$(git -C "${repo_path}" show -s --format='%h' "${repo_head}")
  local time
  time=$(git -C "${repo_path}" show -s --format='%ct' "${repo_head}")
  local version
  version=$(git -C "${repo_path}" log --decorate=full --simplify-by-decoration --pretty=oneline | cut -d '(' -f 2- | cut -d ')' -f 1 | tr -d ' ' | tr ',' '\n' | grep -E '^tag:' | cut -c 15- | grep -E '^v[0-9]+\.[0-9]+\.[0-9]+' | sort -V -r | head -n 1)
  echo "${version} ${hash} ${time}"
}

function declare_git_variables() {
  local prefix=$1 version=$2 hash=$3 time=$4 identifier=$5
  declare -rg "${prefix}_VERSION"="${version}~${hash}"
  declare -rg "${prefix}_HASH"="${hash}"
  declare -rg "${prefix}_TIME"="${time}"
  declare -rg "${prefix}_LONG_NAME"="${version}~${hash} (${identifier})"
}

message "Configuring the benchmark env..." "$VERBOSE"

# What are we comparing against each other?
if [[ -z "${BASELINE_IDENTIFIER:-}" ]]; then
  export CANDIDATE_BRANCH="${UPSTREAM_BRANCH:-$LOCAL_BRANCH}"
  export CANDIDATE_IDENTIFIER="${UPSTREAM_COMMIT_SHA:-$LOCAL_BRANCH}"
  case "${UPSTREAM_BRANCH:-}" in
  "")
    export BASELINE_IDENTIFIER="main"
    export BASELINE_BRANCH="${BASELINE_IDENTIFIER}"
    message "Running locally: comparing ${LOCAL_BRANCH} against main" "$VERBOSE"
    ;;
  main)
    if [[ -d "${CANDIDATE_PATH}" ]]; then
      BASELINE_IDENTIFIER=$(git_get_information "${CANDIDATE_PATH}" "${CANDIDATE_IDENTIFIER}")
      export BASELINE_IDENTIFIER="${BASELINE_IDENTIFIER%% *}"
      export BASELINE_BRANCH="${BASELINE_IDENTIFIER}"
      message "Running after merge to main: comparing against ${BASELINE_IDENTIFIER}" "$VERBOSE"
    fi
    ;;
  *)
    BASELINE_IDENTIFIER=$(github-find-merge-into-branch --for-repo="$UPSTREAM_PROJECT_NAME" --for-pr="$UPSTREAM_BRANCH" || :)
    export BASELINE_IDENTIFIER
    export BASELINE_BRANCH="${BASELINE_IDENTIFIER}"
    if [[ -n "${BASELINE_IDENTIFIER}" ]]; then
      message "Running in a PR: comparing against ${BASELINE_IDENTIFIER}" "$VERBOSE"
    else
      export BASELINE_IDENTIFIER="main"
      message "Running in a PR: Could not find the branch to compare against, defaulting to main" "$VERBOSE"
    fi
    ;;
  esac
fi

# Versions of the code
if [[ -z "${BASELINE_VERSION:-}" && -d "${BASELINE_PATH}" ]]; then
  # shellcheck disable=SC2046 # We want to split the git_get_information output
  declare_git_variables "BASELINE" $(git_get_information "${BASELINE_PATH}") "${BASELINE_IDENTIFIER}"
fi

if [[ -z "${CANDIDATE_VERSION:-}" && -d "${CANDIDATE_PATH}" ]]; then
  # shellcheck disable=SC2046 # We want to split the git_get_information output
  declare_git_variables "CANDIDATE" $(git_get_information "${CANDIDATE_PATH}") "${CANDIDATE_IDENTIFIER}"
fi
