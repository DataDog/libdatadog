#!/usr/bin/env bash

# Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0

# Registers crates.io Trusted Publishing configurations so that the
# publish-crates.yml GitHub Actions workflow can publish without any stored
# crates.io token: one configuration per crate, via
# POST /api/v1/trusted_publishing/github_configs.
#
# Authenticated with a regular crates.io API token whose scopes include
# `trusted-publishing`, held by an owner of every target crate (team
# github:datadog:libdatadog-owners). Trusted publishing cannot create
# crates, only publish new versions of existing ones.

set -euo pipefail

# Must match the workflow that performs the publishes.
DEFAULT_OWNER="DataDog"
DEFAULT_REPO="libdatadog"
DEFAULT_WORKFLOW="publish-crates.yml"
DEFAULT_ENVIRONMENT="crates-io-publish"

# crates.io allows at most one API request per second (https://crates.io/data-access).
CRATES_IO_MIN_INTERVAL_US=1000000
CRATES_IO_LAST_REQUEST_US=0

CRATES_IO_API="https://crates.io/api/v1"
CRATES_IO_UA="https://github.com/DataDog/libdatadog"

usage() {
    cat << EOF
Usage: $(basename "$0") [OPTIONS] --all | --crates "<crate>..." 

Registers (or verifies) crates.io trusted-publisher configs pointing at the
publish-crates.yml workflow of DataDog/libdatadog.

Options:
    -h, --help                 Show this help message
    --owner OWNER              GitHub repository owner (default: $DEFAULT_OWNER)
    --repo REPO                GitHub repository name (default: $DEFAULT_REPO)
    --workflow FILENAME         Workflow filename, without path (default: $DEFAULT_WORKFLOW)
    --environment NAME         GitHub Actions environment (default: $DEFAULT_ENVIRONMENT)
    --crates "C1 C2 ..."       Explicit crate list (default: all publishable workspace crates)
    --all                      All publishable workspace crates (default when no list given)
    --verify                   Only list existing trusted-publisher configs, change nothing
    --dry-run                  Print what would be registered, change nothing

Environment:
    CRATES_TOKEN               crates.io API token with the trusted-publishing
                              scope, owned by a crate owner (required unless
                              --dry-run / --verify on public endpoints)
EOF
}

crates_io_throttle() {
    if [ "$CRATES_IO_LAST_REQUEST_US" -ne 0 ]; then
        sleep "$(printf '%d.%06d' $(( CRATES_IO_MIN_INTERVAL_US / 1000000 )) $(( CRATES_IO_MIN_INTERVAL_US % 1000000 )))"
    fi
    CRATES_IO_LAST_REQUEST_US=$(( ${EPOCHREALTIME/[.,]/} ))
}

api_call() {
    # $1 = method, $2 = path, $3 = JSON body (optional), $4 = authenticated (0/1)
    local method="$1" path="$2" body="${3:-}" authenticated="${4:-1}"
    local -a args=(-sS --max-time 15 -X "$method"
        -H "User-Agent: $CRATES_IO_UA"
        -H "Content-Type: application/json")
    [ -n "$body" ] && args+=(-d "$body")
    crates_io_throttle
    if [ "$authenticated" = "1" ]; then
        if [[ -z "${CRATES_TOKEN+x}" || ${#CRATES_TOKEN} -eq 0 ]]; then
            echo "❌ CRATES_TOKEN is not set (needs a trusted-publishing scoped API token)" >&2
            exit 1
        fi
        # Raw Authorization header, no Bearer prefix: that is how the crates.io
        # API expects its tokens. On stdin (-H @-) so it never appears in
        # curl's argv.
        printf 'Authorization: %s\n' "$CRATES_TOKEN" \
            | curl "${args[@]}" -H @- "${CRATES_IO_API}${path}"
    else
        curl "${args[@]}" "${CRATES_IO_API}${path}"
    fi
}

verify_crate() {
    local crate="$1"
    local response
    response=$(api_call GET "/trusted_publishing/github_configs?crate=${crate}" "" 1)
    if echo "$response" | jq -e '.errors' >/dev/null 2>&1; then
        echo "❌ $crate: $(echo "$response" | jq -r '.errors[0].detail // "API error"')" >&2
        return 1
    fi
    local count
    count=$(echo "$response" | jq '.github_configs | length')
    echo "--- $crate: $count trusted-publisher config(s)"
    echo "$response" | jq -r '.github_configs[]
        | "    \(.repository_owner)/\(.repository_name) @ \(.workflow_filename)\(if .environment then " (environment: \(.environment))" else "" end)"'
}

register_crate() {
    local crate="$1"
    local payload
    payload=$(jq -n \
        --arg crate "$crate" \
        --arg owner "$OWNER" \
        --arg repo "$REPO" \
        --arg workflow "$WORKFLOW" \
        --arg environment "$ENVIRONMENT" \
        '{github_config: {
            crate: $crate,
            repository_owner: $owner,
            repository_name: $repo,
            workflow_filename: $workflow,
            environment: (if $environment == "" then null else $environment end)
        }}')

    if [ "$DRY_RUN" = true ]; then
        echo "[dry-run] would register $crate -> $OWNER/$REPO @ $WORKFLOW (environment: ${ENVIRONMENT:-none})"
        return 0
    fi

    local response
    response=$(api_call POST /trusted_publishing/github_configs "$payload" 1)
    if echo "$response" | jq -e '.github_config' >/dev/null 2>&1; then
        echo "✓ $crate registered: $OWNER/$REPO @ $WORKFLOW (environment: ${ENVIRONMENT:-none})"
    elif echo "$response" | jq -e '.errors' >/dev/null 2>&1; then
        echo "❌ $crate: $(echo "$response" | jq -r '.errors[0].detail // "API error"')" >&2
        return 1
    else
        echo "❌ $crate: unexpected response: $response" >&2
        return 1
    fi
}

OWNER="$DEFAULT_OWNER"
REPO="$DEFAULT_REPO"
WORKFLOW="$DEFAULT_WORKFLOW"
ENVIRONMENT="$DEFAULT_ENVIRONMENT"
MODE="register"
DRY_RUN=false
EXPLICIT_CRATES=()

while [[ $# -gt 0 ]]; do
    case "$1" in
        -h|--help) usage; exit 0 ;;
        --owner) OWNER="$2"; shift 2 ;;
        --repo) REPO="$2"; shift 2 ;;
        --workflow) WORKFLOW="$2"; shift 2 ;;
        --environment) ENVIRONMENT="$2"; shift 2 ;;
        --crates) read -r -a EXPLICIT_CRATES <<< "$2"; shift 2 ;;
        --all) shift ;;
        --verify) MODE="verify"; shift ;;
        --dry-run) DRY_RUN=true; shift ;;
        *) echo "Unknown option: $1" >&2; usage; exit 1 ;;
    esac
done

if [ "$MODE" = "verify" ] && [ "$DRY_RUN" = true ]; then
    echo "--verify and --dry-run are mutually exclusive" >&2
    exit 1
fi

if [ ${#EXPLICIT_CRATES[@]} -eq 0 ]; then
    # Publishable workspace crates, same rule as crates-to-package.sh:
    # publish unset (null) or a non-empty registry allowlist.
    mapfile -t EXPLICIT_CRATES < <(cargo metadata --no-deps --format-version=1 \
        | jq -r '.packages[] | select(.publish == null or (.publish | type == "array" and length > 0)) | .name' \
        | sort -u)
fi

if [ ${#EXPLICIT_CRATES[@]} -eq 0 ]; then
    echo "No crates selected." >&2
    exit 1
fi

echo "Target: $OWNER/$REPO @ $WORKFLOW (environment: ${ENVIRONMENT:-none})"
echo "Crates (${#EXPLICIT_CRATES[@]}): ${EXPLICIT_CRATES[*]}"
echo ""

failed=0
for crate in "${EXPLICIT_CRATES[@]}"; do
    if [ "$MODE" = "verify" ]; then
        verify_crate "$crate" || failed=1
    else
        register_crate "$crate" || failed=1
    fi
done

if [ $failed -ne 0 ]; then
    echo "Some crates failed; re-run for those only via --crates." >&2
    exit 1
fi

echo ""
if [ "$MODE" = "verify" ]; then
    echo "Verification done."
else
    echo "Registration done. A publish rehearsal (workflow_dispatch with dry_run) should follow."
fi
