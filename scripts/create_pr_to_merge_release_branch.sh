#!/usr/bin/env bash

# Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0

set -e
set -u

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
NC='\033[0m'

# Default values
BASE_BRANCH="main"
HEAD_BRANCH=""
PR_TITLE=""
PR_BODY=""
DRAFT=false
DRY_RUN=false
REPO_URL="https://api.github.com/repos/DataDog/libdatadog"

# GitHub API headers (used by all API calls)
API_ACCEPT="Accept: application/vnd.github+json"
API_AUTH="Authorization: Bearer ${GITHUB_TOKEN:-}"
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

Environment Variables:
    GITHUB_TOKEN           GitHub API token (required)

Examples:
    $(basename "$0") -H release/v1.0.0 -t "Release v1.0.0" -d "Release version 1.0.0"
    $(basename "$0") --base main --head release/v1.0.0 --title "Merge release" --draft

EOF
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
        body=$(printf '%s' "$body")
    fi

    if [ -z "$GITHUB_TOKEN" ]; then
        echo -e "${RED}❌ ERROR: GITHUB_TOKEN environment variable is not set${NC}" >&2
        echo "Please set GITHUB_TOKEN with a valid GitHub personal access token or use dd-octo-sts." >&2
        exit 1
    fi

    # Get the pull request number from the branch name. Is this correct in all cases?
    local pr_info_response=$(curl -s -L \
        -H "$API_ACCEPT" \
        -H "$API_AUTH" \
        -H "$API_VER" \
        "$REPO_URL/pulls?base=DataDog:$head&state=all")

    echo "Debug: PR info response: $pr_info_response" >&2

    # It is safe to assume that there is only one PR for a branch
    local pull_request_number=$(echo "$pr_info_response" | jq -r '.[0].number')
    local pull_request_url=$(echo "$pr_info_response" | jq -r '.[0].html_url')

    # Check if we got a PR number and it's not null, then add it to the body
    if [ -n "$pull_request_number" ] && [ "$pull_request_number" != "null" ]; then
        body="$body\n\nThis PR is a follow-up to #$pull_request_number: $pull_request_url"
    fi

    if [ "$dry_run" = "true" ]; then
        echo "🔵 Running in DRY-RUN mode"
        echo "   PR will be validated but NOT created"
        echo "   Base branch: $base"
        echo "   Head branch: $head"
        echo "   Title: $title"
        echo "   Body: $body"
        echo "   Draft: $draft"
        echo "   Dry run: $dry_run"

        return 0
    fi

    echo "=== Creating Pull Request ===" >&2
    echo "Base branch: $base" >&2
    echo "Head branch: $head" >&2
    echo "Title: $title" >&2
    echo "Draft: $draft" >&2
    echo "" >&2
    
    # Build JSON payload using jq
    local json_payload=$(jq -n \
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
    
    echo "Debug: JSON payload:" >&2
    echo "$json_payload" | jq . >&2
    echo "" >&2
    
    # Create the PR
    local response=$(curl -s -w "\n%{http_code}" -L \
        -X POST \
        -H "$API_ACCEPT" \
        -H "$API_AUTH" \
        -H "$API_VER" \
        "$REPO_URL/pulls" \
        -d "$json_payload")
    
    # Extract HTTP status code (last line)
    local http_code=$(echo "$response" | tail -n1)
    local response_body=$(echo "$response" | sed '$d')
    
    echo "HTTP Status: $http_code" >&2
    echo "" >&2
    
    if [ "$http_code" -eq 201 ]; then
        echo -e "${GREEN}✓ Pull Request created successfully!${NC}" >&2
        echo "" >&2
        
        local pr_number=$(echo "$response_body" | jq -r '.number')
        local pr_url=$(echo "$response_body" | jq -r '.html_url')
        local pr_state=$(echo "$response_body" | jq -r '.state')
        
        echo "PR #$pr_number: $pr_url" >&2
        echo "State: $pr_state" >&2
        
        if [ "$draft" = "true" ]; then
            echo -e "${BLUE}ℹ  PR created as draft${NC}" >&2
        fi
        
        # Add label to PR (don't fail if this fails)
        if ! add_label_to_pr "$pr_number" "skip-metadata-check" "skip-changelog-check" "skip-pr-title-semver-check"; then
            echo -e "${YELLOW}⚠️  Warning: Failed to add label, but PR was created successfully${NC}" >&2
        fi
        
        # Output URL to stdout for scripting
        echo "$pr_url"
        
        return 0
    else
        echo -e "${RED}❌ Failed to create Pull Request${NC}" >&2
        echo "Response:" >&2
        echo "$response_body" | jq . >&2
        
        # Check for common errors
        if echo "$response_body" | jq -e '.errors[] | select(.message | contains("already exists"))' > /dev/null 2>&1; then
            echo "" >&2
            echo -e "${YELLOW}⚠️  A pull request already exists for $head → $base${NC}" >&2
            
            # Try to find the existing PR
            local existing_pr=$(curl -s -L \
                -H "$API_ACCEPT" \
                -H "$API_AUTH" \
                -H "$API_VER" \
                "$REPO_URL/pulls?state=open&head=DataDog:$head&base=$base" | jq -r '.[0].html_url')
            
            if [ -n "$existing_pr" ] && [ "$existing_pr" != "null" ]; then
                echo "Existing PR: $existing_pr" >&2
                echo "$existing_pr"
                return 0
            fi
        fi
        
        return 1
    fi
}

add_label_to_pr() {
    local pr_number="$1"
    shift
    local -a labels=("$@")
    
    # Validate parameters
    if [ -z "$pr_number" ]; then
        echo -e "${RED}❌ ERROR: PR number is required${NC}" >&2
        return 1
    fi
    
    if [ ${#labels[@]} -eq 0 ]; then
        echo -e "${RED}❌ ERROR: At least one label is required${NC}" >&2
        return 1
    fi
    
    echo "Adding label(s) to PR #$pr_number: ${labels[*]}" >&2
    
    # Build JSON array of labels using jq
    local json_payload=$(jq -n --args '{labels: $ARGS.positional}' -- "${labels[@]}")
    
    echo "Debug: JSON payload: $json_payload" >&2
    
    # Add labels to PR
    local response=$(curl -s -w "\n%{http_code}" -L \
        -X POST \
        -H "$API_ACCEPT" \
        -H "$API_AUTH" \
        -H "$API_VER" \
        "$REPO_URL/issues/$pr_number/labels" \
        -d "$json_payload")
    
    # Extract HTTP status code (last line)
    local http_code=$(echo "$response" | tail -n1)
    local response_body=$(echo "$response" | sed '$d')
    
    if [ "$http_code" -eq 200 ]; then
        echo -e "${GREEN}✓ Successfully added label(s) to PR #$pr_number${NC}" >&2
        
        # Show the labels that were added
        local added_labels=$(echo "$response_body" | jq -r '.[].name' | paste -sd, -)
        echo "Labels on PR: $added_labels" >&2
        echo "" >&2
        return 0
    else
        echo -e "${RED}❌ Failed to add label(s) to PR #$pr_number${NC}" >&2
        echo "HTTP Status: $http_code" >&2
        echo "Response:" >&2
        echo "$response_body" | jq . 2>/dev/null || echo "$response_body" >&2
        echo "" >&2
        return 1
    fi
}

main() {
    while [[ $# -gt 0 ]]; do
        case $1 in
            -h|--help)
                usage
                exit 0
                ;;
            -b|--base)
                BASE_BRANCH="$2"
                shift 2
                ;;
            -H|--head)
                HEAD_BRANCH="$2"
                shift 2
                ;;
            -t|--title)
                PR_TITLE="$2"
                shift 2
                ;;
            -d|--body)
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
                usage
                exit 1
                ;;
            *)
                echo -e "${RED}Unknown argument: $1${NC}" >&2
                usage
                exit 1
                ;;
        esac
    done
    
    # Validate required parameters
    if [ -z "$HEAD_BRANCH" ]; then
        echo -e "${RED}❌ ERROR: Head branch is required (use -H or --head)${NC}" >&2
        echo ""
        usage
        exit 1
    fi
    
    if [ -z "$PR_TITLE" ]; then
        echo -e "${RED}❌ ERROR: PR title is required (use -t or --title)${NC}" >&2
        echo ""
        usage
        exit 1
    fi
    
    # Convert boolean to JSON boolean
    local draft_json="false"
    if [ "$DRAFT" = true ]; then
        draft_json="true"
    fi
    
    create_pull_request "$BASE_BRANCH" "$HEAD_BRANCH" "$PR_TITLE" "$PR_BODY" "$draft_json" "$DRY_RUN"
}

# Run main function
main "$@"
