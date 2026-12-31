#!/usr/bin/env bash
# Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0
#
# Refreshes libdd-trace-obfuscation/tests/data/redis_go_parity.jsonl from the Redis obfuscation
# corpus in DataDog/datadog-agent, and pins that agent commit in
# .github/workflows/verify-proto-files.yml (DATADOG_AGENT_REDIS_CORPUS_SHA), which checks the
# copy on every PR.
#
# Usage: scripts/update-redis-go-parity.sh [<datadog-agent commit SHA>]
#
# Without an argument, uses the current commit of datadog-agent's main branch. Run
# `cargo nextest run -p libdd-trace-obfuscation test_redis_matches_go` afterwards, and update
# REDIS_GO_PARITY_EXCEPTIONS in libdd-trace-obfuscation/src/redis.rs for new divergences.

set -euo pipefail

AGENT_REPO="https://github.com/DataDog/datadog-agent"
AGENT_PATH="pkg/obfuscate/testdata/redis_obfuscation.jsonl"
ROOT=$(git rev-parse --show-toplevel)
FIXTURE="$ROOT/libdd-trace-obfuscation/tests/data/redis_go_parity.jsonl"
WORKFLOW="$ROOT/.github/workflows/verify-proto-files.yml"

SHA=${1:-}
if [ -z "$SHA" ]; then
  SHA=$(git ls-remote "$AGENT_REPO" refs/heads/main | cut -f1)
fi
if ! [[ "$SHA" =~ ^[0-9a-f]{40}$ ]]; then
  echo "Expected a full 40-character datadog-agent commit SHA, got: '$SHA'" >&2
  exit 1
fi

TMP=$(mktemp)
trap 'rm -f "$TMP"' EXIT
curl -fsSL --retry 3 -o "$TMP" "https://raw.githubusercontent.com/DataDog/datadog-agent/$SHA/$AGENT_PATH"
cp "$TMP" "$FIXTURE"

if ! grep -qE '^  DATADOG_AGENT_REDIS_CORPUS_SHA: "[0-9a-f]{40}"$' "$WORKFLOW"; then
  echo "DATADOG_AGENT_REDIS_CORPUS_SHA not found in $WORKFLOW" >&2
  exit 1
fi
sed -E "s/^(  DATADOG_AGENT_REDIS_CORPUS_SHA: )\"[0-9a-f]{40}\"$/\1\"$SHA\"/" "$WORKFLOW" > "$WORKFLOW.tmp"
mv "$WORKFLOW.tmp" "$WORKFLOW"

echo "Updated $FIXTURE and DATADOG_AGENT_REDIS_CORPUS_SHA to datadog-agent $SHA"
