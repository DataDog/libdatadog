#!/usr/bin/env bash

# Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0

set -eu

# Make up some fake CPU info
cat << EOT > "$ARTIFACTS_DIR/lscpu.txt"
Model name:                      12th Gen Intel(R) Core(TM) i9-12900H
CPU family:                      6

EOT

CI_COMMIT_TIMESTAMP=$(date +"%Y-%m-%dT%H:%M:%S%:z")
export CI_COMMIT_TIMESTAMP
CI_JOB_ID=$(date +%s)
export CI_JOB_ID
export CI_PIPELINE_ID=$CI_JOB_ID
export UPSTREAM_REPO_URL=$LOCAL_REPO_URL

./steps/run-benchmarks.sh "$@"
./steps/analyze-results.sh convert
./steps/analyze-results.sh report
./steps/post-pr-comment.sh
