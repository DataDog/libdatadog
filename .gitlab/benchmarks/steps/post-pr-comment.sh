#!/usr/bin/env bash

# Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0

set -eu

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]:-$0}")" &> /dev/null && pwd 2> /dev/null)"
readonly SCRIPT_DIR

# shellcheck disable=1091 # The script is not run from this directory so ./ relative path is incorrect
source "${SCRIPT_DIR}/config-benchmark-env.sh"

message "$(basename "$0") started"

comparison_comment_file=$(mktemp)
(
  if [[ -f "${ARTIFACTS_DIR}/comparison-baseline-vs-candidate.md" ]]; then
    echo -ne "\n## Comparison\n\n"
    cat "${ARTIFACTS_DIR}/comparison-baseline-vs-candidate.md"
  fi
) > comparison_comment_file

comment_file=$(mktemp)
(
  if [[ -s comparison_comment_file ]]; then
    cat comparison_comment_file
  fi
  if [[ -f "${ARTIFACTS_DIR}/candidate/analysis-candidate.md" ]]; then
    echo -ne "\n## Candidate\n\n<details><summary>Candidate benchmark details</summary>\n\n"
    # shellcheck disable=2016 # We don't need to expand the variables in the sed commands
    sed 's/^#/##/g' < "${ARTIFACTS_DIR}/candidate/analysis-candidate.md" | sed 's/```/\n```/g' | awk '/^### Warnings$/,/^<\/details>$/ { next } 1'
    echo -ne "\n\n</details>\n"
  fi
  if [[ -f "${ARTIFACTS_DIR}/baseline/analysis-baseline.md" ]]; then
    echo -ne "\n## Baseline\n\n<details><summary>Baseline benchmark details</summary>\n\n"
    # shellcheck disable=2016 # We don't need to expand the variables in the sed commands
    sed 's/^#/##/g' < "${ARTIFACTS_DIR}/baseline/analysis-baseline.md" | sed 's/```/\n```/g' | awk '/^### Warnings$/,/^<\/details>$/ { next } 1'
    echo -ne "\n\n</details>\n"
  fi
) > comment_file

# If the comment is too large, then omit the baseline analysis
if [[ $(wc -c < comment_file) -gt 65400 ]]; then
  (
    if [[ -s comparison_comment_file ]]; then
      cat comparison_comment_file
    fi
    if [[ -f "${ARTIFACTS_DIR}/candidate/analysis-candidate.md" ]]; then
      echo -ne "\n## Candidate\n\n<details><summary>Candidate benchmark details</summary>\n\n"
      # shellcheck disable=2016 # We don't need to expand the variables in the sed commands
      sed 's/^#/##/g' < "${ARTIFACTS_DIR}/candidate/analysis-candidate.md" | sed 's/```/\n```/g' | awk '/^### Warnings$/,/^<\/details>$/ { next } 1'
      echo -ne "\n\n</details>\n"
    fi
    if [[ -f "${ARTIFACTS_DIR}/baseline/analysis-baseline.md" ]]; then
      echo -ne "\n## Baseline\n\nOmitted due to size.\n"
    fi
  ) >| comment_file
fi

# If the comment is still too large, then omit the candidate analysis as well
if [[ $(wc -c < comment_file) -gt 65400 ]]; then
  (
    if [[ -s comparison_comment_file ]]; then
      cat comparison_comment_file
    fi
    if [[ -f "${ARTIFACTS_DIR}/candidate/analysis-candidate.md" ]]; then
      echo -ne "\n## Candidate\n\nOmitted due to size.\n"
    fi
    if [[ -f "${ARTIFACTS_DIR}/baseline/analysis-baseline.md" ]]; then
      echo -ne "\n## Baseline\n\nOmitted due to size.\n"
    fi
  ) >| comment_file
fi

# shellcheck disable=2034 # The variable is used even though it's not shell expanded
readonly comparison_comment_file
# shellcheck disable=2034 # The variable is used even though it's not shell expanded
readonly comment_file

if [[ -z "${UPSTREAM_BRANCH:-}" || -z "${UPSTREAM_PROJECT_NAME:-}" ]]; then
  echo "<---------- Comparison comment ---------->"
  cat comparison_comment_file
  echo "<---------- End of comparison comment ---------->"
  echo "<---------- Full comment ---------->"
  cat comment_file
  echo "<---------- End of full comment ---------->"
else
  message "Posting comparison comment to PR"
  pr-commenter --for-repo="${UPSTREAM_PROJECT_NAME}" --for-pr="${UPSTREAM_BRANCH}" --header="Benchmarks" --on-duplicate="replace" < comparison_comment_file
  message "Waiting 30 seconds before posting full comment to PR"
  sleep 30
  message "Posting full comment to PR"
  pr-commenter --for-repo="${UPSTREAM_PROJECT_NAME}" --for-pr="${UPSTREAM_BRANCH}" --header="Benchmarks" --on-duplicate="replace" < comment_file
fi
rm comparison_comment_file
rm comment_file

message "$(basename "$0") finished"
