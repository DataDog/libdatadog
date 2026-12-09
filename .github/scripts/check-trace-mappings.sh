#!/usr/bin/env bash
# Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0
set -euo pipefail

# Verify mappings mirror the same version published by Semantic Core.
mapping=libdd-trace-semantics/mappings.json
entry=$(git ls-tree "$1" -- "$mapping")
read -r mode kind blob _ <<< "$entry"
[[ "$mode" == 100644 && "$kind" == blob ]] || {
  echo 'Mappings must exist as a regular, non-executable file' >&2
  exit 1
}

directory=$(mktemp -d)
trap 'rm -rf "$directory"' EXIT
git cat-file blob "$blob" > "$directory/candidate.json"
version=$(jq -er '.version | select(type == "string")' "$directory/candidate.json")
[[ "$version" =~ ^v[0-9]{14}-([0-9]+|[0-9a-f]{8})$ ]] || {
  echo 'Unsupported Semantic Core artifact version' >&2
  exit 1
}

aws s3api get-object \
  --bucket dd-semantic-core-context \
  --key "prod/versions/apm-rc-mappings/apm-rc-mappings.${version}.json" \
  --expected-bucket-owner 464622532012 \
  --region us-east-1 \
  "$directory/published.json" > /dev/null
read -r candidate_hash _ < <(sha256sum "$directory/candidate.json")
read -r published_hash _ < <(sha256sum "$directory/published.json")
[[ "$candidate_hash" == "$published_hash" ]] || {
  echo "Mappings differ from published Semantic Core artifact ${version}" >&2
  exit 1
}
echo "Mappings match published Semantic Core artifact ${version} (SHA-256 ${candidate_hash})"
