#!/usr/bin/env bash
# Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0
set -euo pipefail

mapping=libdd-trace-semantics/mappings.json
limit=1048576
entry=$(git ls-tree "$1" -- "$mapping")
read -r mode kind blob _ <<< "$entry"
[[ "$mode" == 100644 && "$kind" == blob ]] || {
  echo 'Mappings must exist as a regular, non-executable file' >&2
  exit 1
}
size=$(git cat-file -s "$blob")
(( size > 0 && size <= limit )) || { echo 'Invalid mappings size' >&2; exit 1; }

directory=$(mktemp -d)
trap 'rm -rf "$directory"' EXIT
git cat-file blob "$blob" > "$directory/candidate.json"
version=$(jq -er '.version | select(type == "string")' "$directory/candidate.json")
# Match Semantic Core's publish_cobs_release.VERSION_PATTERN.
[[ "$version" =~ ^v[0-9]{14}-([0-9]+|[0-9a-f]{8})$ ]] || {
  echo 'Unsupported Semantic Core artifact version' >&2
  exit 1
}

aws s3api get-object \
  --bucket dd-semantic-core-context \
  --key prod/stable/apm-rc-mappings.json \
  --expected-bucket-owner 464622532012 \
  --region us-east-1 \
  --range "bytes=0-${limit}" \
  "$directory/published.json" > /dev/null
size=$(wc -c < "$directory/published.json")
(( size > 0 && size <= limit )) || { echo 'Invalid published mappings size' >&2; exit 1; }
read -r candidate_hash _ < <(sha256sum "$directory/candidate.json")
read -r published_hash _ < <(sha256sum "$directory/published.json")
[[ "$candidate_hash" == "$published_hash" ]] || {
  echo "Mappings differ from the current published Semantic Core artifact" >&2
  exit 1
}
echo "Mappings match the current published Semantic Core artifact ${version} (SHA-256 ${candidate_hash})"
