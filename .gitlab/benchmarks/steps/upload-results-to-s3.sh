#!/usr/bin/env bash

# Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0

set -eu

PROJECT="${UPSTREAM_PROJECT_NAME:-$CI_PROJECT_NAME}"
BRANCH="${UPSTREAM_BRANCH:-$CI_COMMIT_REF_NAME}"

S3_URL="s3://relenv-benchmarking-data/${PROJECT}/${BRANCH}/${CI_JOB_ID}/"

aws s3 cp --recursive --acl bucket-owner-full-control "${ARTIFACTS_DIR}/" "$S3_URL"
