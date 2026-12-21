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
CRATES_IO_REQUEST_SENT=false

CRATES_IO_API="https://crates.io/api/v1"
CRATES_IO_UA="https://github.com/DataDog/libdatadog"

usage() {
    cat << EOF
Usage: $(basename "$0") [OPTIONS] [--all | --crates "<crate>..."]

Registers (or verifies) crates.io trusted-publisher configs pointing at the
publish-crates.yml workflow of DataDog/libdatadog.

Options:
    -h, --help                 Show this help message
    --owner OWNER              GitHub repository owner (default: $DEFAULT_OWNER)
    --repo REPO                GitHub repository name (default: $DEFAULT_REPO)
    --workflow FILENAME        Workflow filename, without path (default: $DEFAULT_WORKFLOW)
    --environment NAME         GitHub Actions environment (default: $DEFAULT_ENVIRONMENT)
    --allow-no-environment     Permit an empty --environment (omits environment gate)
    --crates "C1 C2 ..."       Explicit crate list (default: all publishable workspace crates)
    --all                      All publishable workspace crates (default when no list given)
    --verify                   Verify each crate has a matching trusted-publisher config, change nothing
    --dry-run                  Print what would be registered, change nothing

Environment:
    CRATES_TOKEN               crates.io API token with the trusted-publishing
                               scope, owned by a crate owner (required unless --dry-run)
EOF
}

require_opt_arg() {
    if [ "$2" -lt 2 ]; then
        echo "Option $1 requires a value" >&2
        usage >&2
        exit 1
    fi
}

crates_io_throttle() {
    if [ "$CRATES_IO_REQUEST_SENT" = true ]; then
        sleep 1
    fi
    CRATES_IO_REQUEST_SENT=true
}

api_call() {
    # $1 = method, $2 = path, $3 = JSON body (optional), $4.. = extra curl args
    local method="$1" path="$2" body="${3:-}"
    shift 3 2>/dev/null || shift $#
    local -a args=(-sS --max-time 15 -X "$method"
        -H "User-Agent: $CRATES_IO_UA"
        -H "Content-Type: application/json")
    [ -n "$body" ] && args+=(-d "$body")
    if [ $# -gt 0 ]; then
        args+=("$@")
    fi
    # Raw Authorization header, no Bearer prefix: that is how the crates.io
    # API expects its tokens. On stdin (-H @-) so it never appears in curl's argv.
    printf 'Authorization: %s\n' "$CRATES_TOKEN" \
        | curl "${args[@]}" -H @- "${CRATES_IO_API}${path}"
}

fetch_github_configs() {
    local crate="$1"
    GITHUB_CONFIGS_RESPONSE=""
    crates_io_throttle
    if ! GITHUB_CONFIGS_RESPONSE=$(api_call GET /trusted_publishing/github_configs "" -G --data-urlencode "crate=${crate}") \
        || [ -z "$GITHUB_CONFIGS_RESPONSE" ]; then
        echo "❌ $crate: API request failed" >&2
        return 1
    fi
    if printf '%s\n' "$GITHUB_CONFIGS_RESPONSE" | jq -e '.errors' >/dev/null 2>&1; then
        echo "❌ $crate: $(printf '%s\n' "$GITHUB_CONFIGS_RESPONSE" | jq -r '.errors[0].detail // "API error"')" >&2
        return 1
    fi
    if ! printf '%s\n' "$GITHUB_CONFIGS_RESPONSE" | jq -e '.github_configs | type == "array"' >/dev/null 2>&1; then
        echo "❌ $crate: unexpected response: $GITHUB_CONFIGS_RESPONSE" >&2
        return 1
    fi
}

has_matching_config() {
    printf '%s\n' "$1" | jq -e \
        --arg owner "$OWNER" \
        --arg repo "$REPO" \
        --arg workflow "$WORKFLOW" \
        --arg environment "$ENVIRONMENT" \
        'any(.github_configs[];
            (.repository_owner | ascii_downcase) == ($owner | ascii_downcase)
            and (.repository_name | ascii_downcase) == ($repo | ascii_downcase)
            and .workflow_filename == $workflow
            and (.environment // "") == $environment
        )' >/dev/null
}

verify_crate() {
    local crate="$1"
    fetch_github_configs "$crate" || return 1
    local count
    count=$(printf '%s\n' "$GITHUB_CONFIGS_RESPONSE" | jq '.github_configs | length')
    echo "--- $crate: $count trusted-publisher config(s)"
    printf '%s\n' "$GITHUB_CONFIGS_RESPONSE" | jq -r '.github_configs[]
        | "    \(.repository_owner)/\(.repository_name) @ \(.workflow_filename)\(if .environment then " (environment: \(.environment))" else "" end)"'
    if ! has_matching_config "$GITHUB_CONFIGS_RESPONSE"; then
        echo "❌ $crate: missing expected trusted-publisher config ($OWNER/$REPO @ $WORKFLOW, environment: ${ENVIRONMENT:-none})" >&2
        return 1
    fi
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

    # POST /trusted_publishing/github_configs is not idempotent (crates.io allows
    # duplicate rows up to the 5-config limit, then 409s), so check first.
    fetch_github_configs "$crate" || return 1
    if has_matching_config "$GITHUB_CONFIGS_RESPONSE"; then
        echo "✓ $crate already registered: $OWNER/$REPO @ $WORKFLOW (environment: ${ENVIRONMENT:-none})"
        return 0
    fi

    local response
    crates_io_throttle
    if ! response=$(api_call POST /trusted_publishing/github_configs "$payload") || [ -z "$response" ]; then
        echo "❌ $crate: API request failed" >&2
        return 1
    fi
    if printf '%s\n' "$response" | jq -e '.github_config' >/dev/null 2>&1; then
        echo "✓ $crate registered: $OWNER/$REPO @ $WORKFLOW (environment: ${ENVIRONMENT:-none})"
    elif printf '%s\n' "$response" | jq -e '.errors' >/dev/null 2>&1; then
        echo "❌ $crate: $(printf '%s\n' "$response" | jq -r '.errors[0].detail // "API error"')" >&2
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
ALLOW_NO_ENVIRONMENT=false
MODE="register"
DRY_RUN=false
ALL_FLAG=false
CRATES_ARG_SET=false
EXPLICIT_CRATES=()

while [[ $# -gt 0 ]]; do
    case "$1" in
        -h|--help) usage; exit 0 ;;
        --owner) require_opt_arg "$1" "$#"; OWNER="$2"; shift 2 ;;
        --repo) require_opt_arg "$1" "$#"; REPO="$2"; shift 2 ;;
        --workflow) require_opt_arg "$1" "$#"; WORKFLOW="$2"; shift 2 ;;
        --environment) require_opt_arg "$1" "$#"; ENVIRONMENT="$2"; shift 2 ;;
        --allow-no-environment) ALLOW_NO_ENVIRONMENT=true; shift ;;
        --crates)
            require_opt_arg "$1" "$#"
            CRATES_ARG_SET=true
            read -r -a EXPLICIT_CRATES <<< "$2"
            shift 2
            ;;
        --all) ALL_FLAG=true; shift ;;
        --verify) MODE="verify"; shift ;;
        --dry-run) DRY_RUN=true; shift ;;
        *) echo "Unknown option: $1" >&2; usage >&2; exit 1 ;;
    esac
done

if [ "$MODE" = "verify" ] && [ "$DRY_RUN" = true ]; then
    echo "--verify and --dry-run are mutually exclusive" >&2
    exit 1
fi

if [ "$ALL_FLAG" = true ] && [ "$CRATES_ARG_SET" = true ]; then
    echo "--all and --crates are mutually exclusive" >&2
    exit 1
fi

if [ "$MODE" = "register" ] && [ -z "$ENVIRONMENT" ] && [ "$ALLOW_NO_ENVIRONMENT" != true ]; then
    echo "--environment cannot be empty unless --allow-no-environment is passed" >&2
    exit 1
fi

if [ "$DRY_RUN" != true ]; then
    if [[ -z "${CRATES_TOKEN+x}" || ${#CRATES_TOKEN} -eq 0 ]]; then
        echo "❌ CRATES_TOKEN is not set (needs a trusted-publishing scoped API token)" >&2
        exit 1
    fi
fi

if [ "$CRATES_ARG_SET" = false ]; then
    # Publishable workspace crates, same rule as crates-to-package.sh:
    # publish unset (null) or a non-empty registry allowlist.
    metadata=$(cargo metadata --no-deps --format-version=1)
    while IFS= read -r crate_name; do
        [ -n "$crate_name" ] && EXPLICIT_CRATES+=("$crate_name")
    done < <(printf '%s\n' "$metadata" \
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
elif [ "$DRY_RUN" = true ]; then
    echo "Dry run done; no changes were made."
else
    echo "Registration done. Run --verify to confirm configs (note: workflow_dispatch dry_run only validates packaging/tests on a release/hotfix branch and skips OIDC auth)."
fi
