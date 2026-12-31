#!/usr/bin/env bash

# Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0

# Checks that a local file is a byte-for-byte copy of a file in DataDog/datadog-agent.
#
# Usage: diff-agent-file.sh --file <local path> --agent-path <path in datadog-agent> [--tag <ref>]
#
# --tag is a commit SHA, branch or tag of datadog-agent (default: main). Unlike
# diff-proto-files.sh, the file is compared as is, without rewriting it.

set -euo pipefail

LOCAL_FILE=""
AGENT_PATH=""
DATADOG_AGENT_TAG="main"

while [[ $# -gt 0 ]]; do
  case $1 in
    --file)
      LOCAL_FILE=$2
      shift 2
      ;;
    --agent-path)
      AGENT_PATH=$2
      shift 2
      ;;
    --tag)
      DATADOG_AGENT_TAG=$2
      shift 2
      ;;
    *)
      echo "Unknown option $1" >&2
      exit 1
      ;;
  esac
done

if [ -z "$LOCAL_FILE" ] || [ -z "$AGENT_PATH" ]; then
  echo "Usage: $0 --file <local path> --agent-path <path in datadog-agent> [--tag <ref>]" >&2
  exit 1
fi

URL="https://raw.githubusercontent.com/DataDog/datadog-agent/$DATADOG_AGENT_TAG/$AGENT_PATH"
UPSTREAM=$(mktemp)
trap 'rm -f "$UPSTREAM"' EXIT

echo "Comparing $LOCAL_FILE with $URL"
# -f makes an HTTP error (a 404 for a wrong path or ref) fail the script instead of diffing an
# error page.
curl -fsSL --retry 3 -o "$UPSTREAM" "$URL"

if ! diff -u "$LOCAL_FILE" "$UPSTREAM"; then
  echo "::error file=$LOCAL_FILE::$LOCAL_FILE differs from datadog-agent $DATADOG_AGENT_TAG:$AGENT_PATH. It is a copy: change it in datadog-agent first, then copy it again (and bump the pinned SHA)." >&2
  exit 1
fi
echo "$LOCAL_FILE matches datadog-agent $DATADOG_AGENT_TAG:$AGENT_PATH"
