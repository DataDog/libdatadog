#!/usr/bin/env bash

# Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0

set -eu

PROJECT="${UPSTREAM_PROJECT_NAME:-$CI_PROJECT_NAME}"
BRANCH="${UPSTREAM_BRANCH:-$CI_COMMIT_REF_NAME}"

# BP_EXTERNAL_S3_URL overrides the default destination prefix (must stay within
# relenv-benchmarking-data) so an external orchestrator (the stability-monitoring
# pipelines in benchmarking-platform-tools) can collect results under a prefix it
# controls. When it is unset upstream, GitLab forwards the unexpanded literal
# "$BP_EXTERNAL_S3_URL" rather than an empty value, so treat that as unset.
if [[ "${BP_EXTERNAL_S3_URL:-}" == '$BP_EXTERNAL_S3_URL' ]]; then
  BP_EXTERNAL_S3_URL=""
fi

S3_URL="${BP_EXTERNAL_S3_URL:-s3://relenv-benchmarking-data/${PROJECT}/${BRANCH}/${CI_JOB_ID}/}"
[[ "$S3_URL" == s3://relenv-benchmarking-data/* ]] || { echo "BP_EXTERNAL_S3_URL must stay within relenv-benchmarking-data" >&2; exit 1; }

aws s3 cp --recursive --acl bucket-owner-full-control "${ARTIFACTS_DIR}/" "$S3_URL"
