#!/usr/bin/env bash

# Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0

set -euo pipefail

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
NC='\033[0m'

BASE_BRANCH="main"
HEAD_BRANCH=""
PR_TITLE=""
PR_BODY=""
DRAFT=false
DRY_RUN=false
REPO_URL="https://api.github.com/repos/DataDog/libdatadog"

API_ACCEPT="Accept: application/vnd.github+json"
API_VER="X-GitHub-Api-Version: 2022-11-28"

usage() {
    cat << EOF
Usage: $(basename "$0") [OPTIONS]

Creates a Pull Request on GitHub for DataDog/libdatadog using the REST API.

Options:
    -h, --help              Show this help message
    -b, --base BASE         Base branch to merge into (default: $BASE_BRANCH)
    -H, --head HEAD         Head branch to merge from (required)
    -t, --title TITLE       PR title (required)
    -d, --body BODY         PR description/body (optional)
    -D, --draft             Create as draft PR (default: false)
    -r, --dry-run           Validate and print the PR details without calling GitHub

Environment Variables:
    GITHUB_TOKEN            GitHub API token (required unless --dry-run)

Examples:
    $(basename "$0") -H release/v1.0.0 -t "Release v1.0.0" -d "Release version 1.0.0"
    $(basename "$0") --base main --head release/v1.0.0 --title "Merge release" --draft

EOF
}

require_opt_arg() {
    if [ "$2" -lt 2 ]; then
        echo -e "${RED}Option $1 requires a value${NC}" >&2
        usage >&2
        exit 1
    fi
}

# Call GitHub REST API with the token on stdin (-H @-) so it stays out of curl's argv.
# Arguments: <method> <path> [extra curl args...]
github_api() {
    local method="$1"
    local path="$2"
    shift 2
    printf 'Authorization: Bearer %s\n' "$GITHUB_TOKEN" \
        | curl -sS --max-time 30 -L \
            -X "$method" \
            -H "$API_ACCEPT" \
            -H "$API_VER" \
            -H @- \
            "$@" \
            "${REPO_URL}${path}"
}

create_pull_request() {
    local base="$1"
    local head="$2"
    local title="$3"
    local body="$4"
    local draft="$5"
    local dry_run="$6"

    local pr_identifier
    pr_identifier=$(printf '%s' "$body" | grep -oE '\(#[0-9]+\)[[:space:]]*$' || true)
    if [ -n "$pr_identifier" ]; then
        pr_identifier=$(printf '%s' "$pr_identifier" | tr -d '[:space:]')
        title="$title $pr_identifier"
    fi

    if [ "$dry_run" = "true" ]; then
        echo "🔵 Running in DRY-RUN mode"
        echo "   PR will be validated but NOT created"
        echo "   Base branch: $base"
        echo "   Head branch: $head"
        echo "   Title: $title"
        echo "   Body: $body"
        echo "   Draft: $draft"
        return 0
    fi

    if [ -z "${GITHUB_TOKEN:-}" ]; then
        echo -e "${RED}❌ ERROR: GITHUB_TOKEN environment variable is not set${NC}" >&2
        echo "Please set GITHUB_TOKEN with a valid GitHub token (e.g. via dd-octo-sts)." >&2
        exit 1
    fi

    # Look up the proposal PR that targeted this release branch so we can link back to it.
    local pr_info_response
    if pr_info_response=$(github_api GET /pulls -G --data-urlencode "base=$head" --data-urlencode "state=all"); then
        local pull_request_number pull_request_url
        pull_request_number=$(printf '%s' "$pr_info_response" \
            | jq -r 'if type == "array" then (.[0].number // empty) else empty end' 2>/dev/null || true)
        pull_request_url=$(printf '%s' "$pr_info_response" \
            | jq -r 'if type == "array" then (.[0].html_url // empty) else empty end' 2>/dev/null || true)

        if [ -n "$pull_request_number" ] && [ -n "$pull_request_url" ]; then
            body="${body}"$'\n\n'"This PR is a follow-up to #${pull_request_number}: ${pull_request_url}"
        fi
    fi

    echo "=== Creating Pull Request ===" >&2
    echo "Base branch: $base" >&2
    echo "Head branch: $head" >&2
    echo "Title: $title" >&2
    echo "Draft: $draft" >&2
    echo "" >&2

    local json_payload
    json_payload=$(jq -n \
        --arg title "$title" \
        --arg head "$head" \
        --arg base "$base" \
        --arg body "$body" \
        --argjson draft "$draft" \
        '{
            title: $title,
            head: $head,
            base: $base,
            body: $body,
            draft: $draft
        }')

    local response http_code response_body
    response=$(github_api POST /pulls -w $'\n%{http_code}' -d "$json_payload")
    http_code=$(printf '%s\n' "$response" | tail -n1)
    response_body=$(printf '%s\n' "$response" | sed '$d')

    echo "HTTP Status: $http_code" >&2
    echo "" >&2

    if [ "$http_code" -eq 201 ]; then
        echo -e "${GREEN}✓ Pull Request created successfully!${NC}" >&2
        echo "" >&2

        local pr_number pr_url pr_state
        pr_number=$(printf '%s' "$response_body" | jq -r '.number')
        pr_url=$(printf '%s' "$response_body" | jq -r '.html_url')
        pr_state=$(printf '%s' "$response_body" | jq -r '.state')

        echo "PR #$pr_number: $pr_url" >&2
        echo "State: $pr_state" >&2

        if [ "$draft" = "true" ]; then
            echo -e "${BLUE}ℹ  PR created as draft${NC}" >&2
        fi

        if ! add_label_to_pr "$pr_number" "skip-metadata-check" "skip-changelog-check" "skip-pr-title-semver-check"; then
            echo -e "${YELLOW}⚠️  Warning: Failed to add label, but PR was created successfully${NC}" >&2
        fi

        echo "$pr_url"
        return 0
    fi

    echo -e "${RED}❌ Failed to create Pull Request${NC}" >&2
    echo "Response:" >&2
    printf '%s\n' "$response_body" | jq . >&2 2>/dev/null || printf '%s\n' "$response_body" >&2

    if printf '%s' "$response_body" \
        | jq -e '.errors[]? | select((.message // "") | contains("already exists"))' >/dev/null 2>&1; then
        echo "" >&2
        echo -e "${YELLOW}⚠️  A pull request already exists for $head → $base${NC}" >&2

        local existing_response existing_pr
        if existing_response=$(github_api GET /pulls -G \
            --data-urlencode "state=open" \
            --data-urlencode "head=DataDog:$head" \
            --data-urlencode "base=$base"); then
            existing_pr=$(printf '%s' "$existing_response" \
                | jq -r 'if type == "array" then (.[0].html_url // empty) else empty end' 2>/dev/null || true)
            if [ -n "$existing_pr" ]; then
                echo "Existing PR: $existing_pr" >&2
                echo "$existing_pr"
                return 0
            fi
        fi
    fi

    return 1
}

add_label_to_pr() {
    local pr_number="$1"
    shift
    local -a labels=("$@")

    if [ -z "$pr_number" ]; then
        echo -e "${RED}❌ ERROR: PR number is required${NC}" >&2
        return 1
    fi

    if [ ${#labels[@]} -eq 0 ]; then
        echo -e "${RED}❌ ERROR: At least one label is required${NC}" >&2
        return 1
    fi

    echo "Adding label(s) to PR #$pr_number: ${labels[*]}" >&2

    local json_payload
    json_payload=$(jq -n --args '{labels: $ARGS.positional}' -- "${labels[@]}")

    local response http_code response_body
    response=$(github_api POST "/issues/${pr_number}/labels" -w $'\n%{http_code}' -d "$json_payload")
    http_code=$(printf '%s\n' "$response" | tail -n1)
    response_body=$(printf '%s\n' "$response" | sed '$d')

    if [ "$http_code" -eq 200 ]; then
        echo -e "${GREEN}✓ Successfully added label(s) to PR #$pr_number${NC}" >&2
        local added_labels
        added_labels=$(printf '%s' "$response_body" | jq -r '.[].name' | paste -sd, -)
        echo "Labels on PR: $added_labels" >&2
        echo "" >&2
        return 0
    fi

    echo -e "${RED}❌ Failed to add label(s) to PR #$pr_number${NC}" >&2
    echo "HTTP Status: $http_code" >&2
    echo "Response:" >&2
    printf '%s\n' "$response_body" | jq . >&2 2>/dev/null || printf '%s\n' "$response_body" >&2
    echo "" >&2
    return 1
}

main() {
    while [[ $# -gt 0 ]]; do
        case $1 in
            -h|--help)
                usage
                exit 0
                ;;
            -b|--base)
                require_opt_arg "$1" "$#"
                BASE_BRANCH="$2"
                shift 2
                ;;
            -H|--head)
                require_opt_arg "$1" "$#"
                HEAD_BRANCH="$2"
                shift 2
                ;;
            -t|--title)
                require_opt_arg "$1" "$#"
                PR_TITLE="$2"
                shift 2
                ;;
            -d|--body)
                require_opt_arg "$1" "$#"
                PR_BODY="$2"
                shift 2
                ;;
            -D|--draft)
                DRAFT=true
                shift
                ;;
            -r|--dry-run)
                DRY_RUN=true
                shift
                ;;
            -*)
                echo -e "${RED}Unknown option: $1${NC}" >&2
                usage >&2
                exit 1
                ;;
            *)
                echo -e "${RED}Unknown argument: $1${NC}" >&2
                usage >&2
                exit 1
                ;;
        esac
    done

    if [ -z "$HEAD_BRANCH" ]; then
        echo -e "${RED}❌ ERROR: Head branch is required (use -H or --head)${NC}" >&2
        echo "" >&2
        usage >&2
        exit 1
    fi

    if [ -z "$PR_TITLE" ]; then
        echo -e "${RED}❌ ERROR: PR title is required (use -t or --title)${NC}" >&2
        echo "" >&2
        usage >&2
        exit 1
    fi

    local draft_json="false"
    if [ "$DRAFT" = true ]; then
        draft_json="true"
    fi

    create_pull_request "$BASE_BRANCH" "$HEAD_BRANCH" "$PR_TITLE" "$PR_BODY" "$draft_json" "$DRY_RUN"
}

main "$@"
