#!/usr/bin/env bash

# Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0

set -eu

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" &>/dev/null && pwd)"
readonly SCRIPT_DIR
readonly IMAGE_TAG="${IMAGE_TAG:-libdatadog-benchmarking}"
readonly CACHE_LOCALLY="${CACHE_LOCALLY:-false}"
readonly LOCAL_BRANCH="${LOCAL_BRANCH:-}"
readonly LOCAL_REPO_URL="${LOCAL_REPO_URL:-https://github.com/DataDog/libdatadog.git}"

cd "${SCRIPT_DIR}"
mkdir -p "${SCRIPT_DIR}/reports"

if [[ -z "${LOCAL_BRANCH}" ]]; then
  echo "You need to specify the LOCAL_BRANCH environment variable to run the benchmarks on."
  exit 1
fi

echo "Building base image ..."
docker build -t "${IMAGE_TAG}" ./container

if [[ "${CACHE_LOCALLY}" == "true" ]]; then
  EXTRA_ARGS="-v ${SCRIPT_DIR}/workspace:/workspace -e CARGO_HOME=/workspace/.cargo"
else
  EXTRA_ARGS=""
fi

echo "Running benchmarks ..."
# shellcheck disable=SC2086 # Intended splitting of EXTRA_ARGS
docker run --rm ${EXTRA_ARGS}\
  -v "${SCRIPT_DIR}/reports/":/reports/ \
  -v "${SCRIPT_DIR}/steps/":/steps/:ro \
  -w "/" \
  -e ARTIFACTS_DIR=/reports \
  -e CACHE_LOCALLY="${CACHE_LOCALLY}" \
  -e LOCAL_BRANCH="${LOCAL_BRANCH}" \
  -e LOCAL_REPO_URL="${LOCAL_REPO_URL}" \
  "${IMAGE_TAG}" \
  ./steps/local-run.sh "$@"
