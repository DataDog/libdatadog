#!/usr/bin/env bash

# Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0

set -euo pipefail

if (( BASH_VERSINFO[0] < 4 )); then
    echo "❌ ERROR: Bash 4.0+ is required (found ${BASH_VERSION})" >&2
    exit 1
fi

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
NC='\033[0m'

LIBDATADOG_OWNERS="github:datadog:libdatadog-owners"
TAG_REGEX='^([A-Za-z][A-Za-z0-9_-]*)-v([0-9]+\.[0-9]+\.[0-9]+)$'

resolve_package_check_toolchain() {
    if [ -n "${PACKAGE_CHECK_TOOLCHAIN:-}" ]; then
        printf '%s\n' "$PACKAGE_CHECK_TOOLCHAIN"
        return 0
    fi
    if [ -n "${RUSTUP_TOOLCHAIN:-}" ]; then
        printf '%s\n' "$RUSTUP_TOOLCHAIN"
        return 0
    fi
    local script_dir repo_root stable_ver=""
    script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
    repo_root="$(cd "${script_dir}/.." && pwd)"
    if [ -f "${repo_root}/ci-toolchain.toml" ]; then
        stable_ver="$(awk -F'"' '/^stable[[:space:]]*=/ {print $2; exit}' "${repo_root}/ci-toolchain.toml")"
    fi
    printf '%s\n' "${stable_ver:-1.92.0}"
}

PACKAGE_CHECK_TOOLCHAIN="$(resolve_package_check_toolchain)"

declare -A ALREADY_PUBLISHED_CACHE

# crates.io allows at most one API request per second (https://crates.io/data-access).
CRATES_IO_REQUEST_SENT=false

usage() {
    cat << EOF
Usage: $(basename "$0") [OPTIONS] <tag1> [tag2] [tag3] ...

Publishes Rust crates to crates.io based on git tags.

Arguments:
    <tag>               One or more git tags in format: {crate-name}-v{version}
                        Example: libdd-common-v1.0.0

Options:
    -h, --help              Show this help message
    -d, --dry-run           Validate the release without publishing: per-crate version and
                            test checks, plus the batched packaging check
    -c, --check-published   Only check if crates are already published (no build/test/publish)
    -a, --add-tag SHA       Create GitHub tags on this commit as each crate publishes
    -t, --token TOKEN       Cargo registry token (defaults to CARGO_REGISTRY_TOKEN env var)
    --require-package-check Fail even in --dry-run if the batched packaging check cannot run
    --skip-checks           Skip batched packaging check and nextest runs (for CI publish jobs
                            whose preceding job already validated the exact same commit)
    -v, --verbose           Enable verbose output

Every run (unless --skip-checks) first packages the whole release set as one batch
(needs rustup; uses Rust $PACKAGE_CHECK_TOOLCHAIN), then validates and tests each crate.
Crates are uploaded one by one, in the given order, only once every check has passed.
A real publication also stops if the packaging check cannot run at all.

Environment Variables:
    CARGO_REGISTRY_TOKEN    Token for publishing to crates.io (required unless --token, --dry-run, or --check-published)
    GITHUB_TOKEN            GitHub token for creating tags via --add-tag (required when --add-tag is used without --dry-run)
    CARGO_OWNER_TOKEN       Optional crates.io token with change-owners scope for set_ownership
    LIBDATADOG_COMMIT_SHA   Default commit SHA for --add-tag when --add-tag is not passed explicitly
    PACKAGE_CHECK_TOOLCHAIN Optional Rust toolchain override for verify_package_batch (default: $PACKAGE_CHECK_TOOLCHAIN)

Examples:
    $(basename "$0") libdd-common-v1.0.0 libdd-telemetry-v2.0.0
    $(basename "$0") --dry-run libdd-common-v1.0.0
    $(basename "$0") --check-published libdd-common-v1.0.0 libdd-telemetry-v2.0.0
    $(basename "$0") --token "my-token" libdd-common-v1.0.0

EOF
}

require_opt_arg() {
    if [ "$2" -lt 2 ]; then
        echo -e "${RED}Option $1 requires a value${NC}" >&2
        usage >&2
        exit 1
    fi
}

check_dependencies() {
    local check_only=${1:-false}
    local -a required_commands

    if [ "$check_only" = true ]; then
        required_commands=("curl" "jq")
    else
        required_commands=("curl" "jq" "cargo" "git")
    fi

    local missing_commands=()

    for cmd in "${required_commands[@]}"; do
        if ! command -v "$cmd" &> /dev/null; then
            missing_commands+=("$cmd")
        fi
    done

    if [ ${#missing_commands[@]} -gt 0 ]; then
        echo -e "${RED}❌ ERROR: Missing required dependencies:${NC}" >&2
        for cmd in "${missing_commands[@]}"; do
            echo -e "  ${RED}✗${NC} $cmd" >&2
        done
        echo "" >&2
        echo "Please install the missing dependencies and try again." >&2
        exit 1
    fi
}

# Call before every crates.io API request: sleeps 1 second unless it is the first one.
crates_io_throttle() {
    if [ "$CRATES_IO_REQUEST_SENT" = true ]; then
        sleep 1
    fi
    CRATES_IO_REQUEST_SENT=true
}

# --verbose enables xtrace globally, but some commands below handle tokens,
# which xtrace would print in full. Wrap those calls in trace_off/trace_on.
XTRACE_WAS_ON=
trace_off() {
    XTRACE_WAS_ON=
    [[ $- == *x* ]] && XTRACE_WAS_ON=1
    set +x
}
trace_on() {
    [ -n "$XTRACE_WAS_ON" ] && set -x
    return 0
}

# Check if a crate version is already published on crates.io.
# Returns: 0 = already published, 1 = not published, 2 = API/network error.
check_already_published() {
    local crate_name=$1
    local version=$2
    local cache_key="$crate_name@$version"

    if [ -n "${ALREADY_PUBLISHED_CACHE["$cache_key"]+set}" ]; then
        return "${ALREADY_PUBLISHED_CACHE["$cache_key"]}"
    fi

    echo "--- Checking if $crate_name v$version is already published ---" >&2

    local raw_response http_code response
    crates_io_throttle
    if ! raw_response=$(curl -sS --max-time 30 -w $'\n%{http_code}' \
        "https://crates.io/api/v1/crates/$crate_name" \
        -H "User-Agent: https://github.com/DataDog/libdatadog"); then
        echo -e "${RED}❌ ERROR: Failed to query crates.io for $crate_name${NC}" >&2
        return 2
    fi

    http_code=$(printf '%s\n' "$raw_response" | tail -n1)
    response=$(printf '%s\n' "$raw_response" | sed '$d')

    local result
    if [ "$http_code" = "404" ]; then
        echo -e "${GREEN}✓ Crate $crate_name not found on crates.io - ready for first publication${NC}" >&2
        result=1
    elif [ "$http_code" = "200" ]; then
        if ! printf '%s' "$response" | jq -e '.versions | type == "array"' > /dev/null 2>&1; then
            echo -e "${RED}❌ ERROR: Unexpected crates.io response for $crate_name${NC}" >&2
            return 2
        fi
        local published_version
        published_version=$(printf '%s' "$response" \
            | jq -r --arg version "$version" '.versions[] | select(.num == $version) | .num')

        if [ -n "$published_version" ]; then
            echo -e "${YELLOW}⚠️  Version $version of $crate_name is already published on crates.io${NC}" >&2
            result=0
        else
            echo -e "${GREEN}✓ Version $version is not yet published - ready for publication${NC}" >&2
            result=1
        fi
    else
        echo -e "${RED}❌ ERROR: crates.io returned HTTP $http_code while checking $crate_name${NC}" >&2
        return 2
    fi

    ALREADY_PUBLISHED_CACHE["$cache_key"]="$result"
    return "$result"
}

set_ownership() {
    local crate=$1
    local username=$2

    # Trusted-publishing tokens are publish-only; ownership changes need a
    # change-owners scoped token (CARGO_OWNER_TOKEN).
    if [[ ${#OWNER_TOKEN} -eq 0 ]]; then
        echo "Skipping ownership operations (CARGO_OWNER_TOKEN not set)" >&2
        return 0
    fi

    crates_io_throttle
    if ! cargo owner --list "$crate" 2>&1 | grep -q "^${username}[[:space:]]*$"; then
        crates_io_throttle
        trace_off
        local owner_rc=0
        CARGO_REGISTRY_TOKEN="$OWNER_TOKEN" cargo owner --add "$username" "$crate" || owner_rc=$?
        trace_on
        if [ "$owner_rc" -ne 0 ]; then
            echo -e "${YELLOW}⚠️  Warning: Failed to add owner $username to $crate${NC}" >&2
        fi
    else
        echo "User already owns $crate, skipping..." >&2
    fi
}

add_tag_to_release_branch() {
    local tag_name=$1
    local dry_run=$2
    local add_tag_commit_sha=$3

    if [ -z "$add_tag_commit_sha" ]; then
        echo "No tag to add, skipping..." >&2
        return 0
    fi

    local libdatadog_repository="https://api.github.com/repos/DataDog/libdatadog"

    echo "Adding tag to release branch: $tag_name" >&2

    if [ "$dry_run" = "true" ]; then
        echo "🔵 Running in DRY-RUN mode"
        echo "   Tag will be validated but NOT added to release branch"
        echo "   Tag: $tag_name"
        echo "   Commit: $add_tag_commit_sha"
        return 0
    fi

    # Check if tag already exists on GitHub (token on stdin via -H @-).
    local raw_response http_code response
    if ! raw_response=$(trace_off
        printf 'Authorization: Bearer %s\n' "$GH_TOKEN_VAL" \
            | curl -sS --max-time 30 --retry 3 -L \
                -w $'\n%{http_code}' \
                -H "Accept: application/vnd.github+json" \
                -H "X-GitHub-Api-Version: 2022-11-28" \
                -H @- \
                "$libdatadog_repository/git/ref/tags/$tag_name"); then
        echo -e "${RED}❌ Failed to check existing tag $tag_name on GitHub${NC}" >&2
        return 1
    fi

    http_code=$(printf '%s\n' "$raw_response" | tail -n1)
    response=$(printf '%s\n' "$raw_response" | sed '$d')

    if [ "$http_code" = "200" ]; then
        if printf '%s' "$response" \
            | jq -e --arg ref "refs/tags/$tag_name" 'type == "object" and .ref == $ref' > /dev/null 2>&1; then
            echo "Tag $tag_name already exists on GitHub, skipping" >&2
            return 0
        fi
        # GitHub returns HTTP 200 with an array on prefix matches (e.g. foo-v1.0.1 vs foo-v1.0.10).
        if ! printf '%s' "$response" | jq -e 'type == "array"' > /dev/null 2>&1; then
            echo -e "${RED}❌ Unexpected GitHub response checking tag $tag_name (HTTP $http_code)${NC}" >&2
            printf '%s\n' "$response" | jq . >&2 2>/dev/null || printf '%s\n' "$response" >&2
            return 1
        fi
    elif [ "$http_code" != "404" ]; then
        echo -e "${RED}❌ Failed to check existing tag $tag_name on GitHub (HTTP $http_code)${NC}" >&2
        printf '%s\n' "$response" | jq . >&2 2>/dev/null || printf '%s\n' "$response" >&2
        return 1
    fi

    echo "Creating tag $tag_name on GitHub..." >&2

    # Point the ref at the commit (lightweight tag), not at an annotated tag object
    # from POST /git/tags: GitHub verifies whatever the ref resolves to, and it does
    # not sign tag objects, so an annotated tag reads as unverified even on a signed
    # commit. This endpoint needs the full SHA, which --add-tag always is.
    local json_payload
    json_payload=$(jq -n \
        --arg ref "refs/tags/$tag_name" \
        --arg sha "$add_tag_commit_sha" \
        '{ref: $ref, sha: $sha}')

    if ! response=$(trace_off
        printf 'Authorization: Bearer %s\n' "$GH_TOKEN_VAL" \
            | curl -sS --max-time 30 -L \
                -X POST \
                -H "Accept: application/vnd.github+json" \
                -H "X-GitHub-Api-Version: 2022-11-28" \
                -H @- \
                "$libdatadog_repository/git/refs" \
                -d "$json_payload"); then
        echo -e "${RED}❌ Failed to create tag reference $tag_name${NC}" >&2
        return 1
    fi

    if printf '%s' "$response" | jq -e '.ref' > /dev/null 2>&1; then
        echo -e "${GREEN}✓ Tag $tag_name created successfully on GitHub${NC}" >&2
        return 0
    else
        echo -e "${RED}❌ Failed to create tag reference${NC}" >&2
        printf '%s\n' "$response" | jq . >&2 2>/dev/null || printf '%s\n' "$response" >&2
        return 1
    fi
}

# Make $PACKAGE_CHECK_TOOLCHAIN available through rustup, installing it if needed.
ensure_package_check_toolchain() {
    if ! command -v rustup &> /dev/null; then
        echo -e "${YELLOW}⚠️  rustup is not available${NC}" >&2
        echo "   The packaging check needs cargo >= 1.92, but this environment only has" >&2
        echo "   $(cargo --version 2>/dev/null || echo 'an unknown cargo') and no rustup to install another" >&2
        echo "   toolchain with. See verify_package_batch for why the older cargo cannot do it." >&2
        return 1
    fi

    if rustup run "$PACKAGE_CHECK_TOOLCHAIN" cargo --version &> /dev/null; then
        return 0
    fi

    echo "Installing Rust $PACKAGE_CHECK_TOOLCHAIN for the packaging check..." >&2
    if ! rustup toolchain install --profile minimal "$PACKAGE_CHECK_TOOLCHAIN"; then
        echo -e "${YELLOW}⚠️  Failed to install Rust $PACKAGE_CHECK_TOOLCHAIN${NC}" >&2
        return 1
    fi

    if ! rustup run "$PACKAGE_CHECK_TOOLCHAIN" cargo --version &> /dev/null; then
        echo -e "${YELLOW}⚠️  Rust $PACKAGE_CHECK_TOOLCHAIN is installed but not runnable${NC}" >&2
        return 1
    fi
}

# Verify the whole release set can be packaged and built as published crates.
# cargo >= 1.92 is required: earlier versions (including the workspace MSRV 1.91.1)
# cannot resolve unpublished sibling crates in the same workspace batch by version
# requirement when running `cargo publish --dry-run`.
# Returns: 0 = verified (or nothing to verify), 1 = the set cannot be packaged,
#          2 = the check could not run, so the set is simply unverified.
verify_package_batch() {
    local -a tags=("$@")

    echo "=========================================" >&2
    echo "=== Verifying the release set can be packaged ===" >&2
    echo "=========================================" >&2

    # Batch only the versions that still have to be published. cargo merely warns that an
    # already-published version exists and then packages and verifies its local source
    # anyway, so keeping it in the batch would reject a release over a packaging-only
    # failure in a crate the real publication skips and resolves from crates.io.
    local -a crates=()
    for tag in "${tags[@]}"; do
        if [[ ! "$tag" =~ $TAG_REGEX ]]; then
            echo -e "${RED}❌ ERROR: Invalid tag format: $tag${NC}" >&2
            return 1
        fi
        local crate_name="${BASH_REMATCH[1]}"
        local crate_version="${BASH_REMATCH[2]}"

        local pub_rc=0
        check_already_published "$crate_name" "$crate_version" || pub_rc=$?
        if [ "$pub_rc" -eq 0 ]; then
            echo "Excluding $crate_name v$crate_version from the packaging check (already published)" >&2
            continue
        elif [ "$pub_rc" -eq 2 ]; then
            return 1
        fi

        crates+=("$crate_name")
    done
    echo "" >&2

    if [ ${#crates[@]} -eq 0 ]; then
        echo -e "${YELLOW}⚠️  Nothing to verify: every version in this run is already published${NC}" >&2
        echo "" >&2
        return 0
    fi

    # Only now is a toolchain needed. An unavailable one says nothing about the release, so
    # report it separately and let the caller decide whether an unverified set may go on.
    if ! ensure_package_check_toolchain; then
        echo -e "${YELLOW}⚠️  SKIPPING the packaging check — Rust $PACKAGE_CHECK_TOOLCHAIN is unavailable${NC}" >&2
        echo "" >&2
        return 2
    fi

    local -a cargo_args=(publish --dry-run --all-features)
    for crate in "${crates[@]}"; do
        cargo_args+=(--package "$crate")
    done

    echo "Packaging ${#crates[@]} crate(s) as one set: ${crates[*]}" >&2
    echo "Running: rustup run $PACKAGE_CHECK_TOOLCHAIN cargo ${cargo_args[*]}" >&2
    echo "" >&2

    # No token: a dry run never contacts the publish endpoint, so no secret reaches the log.
    if rustup run "$PACKAGE_CHECK_TOOLCHAIN" cargo "${cargo_args[@]}"; then
        echo -e "${GREEN}✓ Release set packages and builds against the versions being released${NC}" >&2
        echo "" >&2
        return 0
    fi

    echo -e "${RED}━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━${NC}" >&2
    echo -e "${RED}🚨 PACKAGING CHECK FAILED — THIS RELEASE SET CANNOT BE PUBLISHED${NC}" >&2
    echo -e "${RED}━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━${NC}" >&2
    echo "" >&2
    echo "  Crates in the batch: ${crates[*]}" >&2
    echo "  Scroll up for cargo's error: it is the same failure the real publication would" >&2
    echo "  hit, except nothing has been uploaded to crates.io." >&2
    echo "" >&2
    return 1
}

# Validate one crate without publishing it: tag format, manifest version, and (unless
# skip_checks=true) tests.
# Returns: 0 = ready to publish, 1 = failed, 2 = skipped (already published).
validate_crate() {
    local tag=$1
    local skip_checks=${2:-false}

    echo "Processing tag: $tag" >&2

    if [[ "$tag" =~ $TAG_REGEX ]]; then
        local crate_name="${BASH_REMATCH[1]}"
        local crate_version="${BASH_REMATCH[2]}"
        echo "Crate: $crate_name" >&2
        echo "Version: $crate_version" >&2
    else
        echo -e "${YELLOW}⚠️  WARNING: Tag $tag does not match expected format - skipping${NC}" >&2
        return 1
    fi

    echo "--- Validating Cargo.toml version ---" >&2
    local metadata manifest_version
    if ! metadata=$(cargo metadata --format-version=1 --no-deps); then
        echo -e "${RED}❌ ERROR: cargo metadata failed${NC}" >&2
        return 1
    fi
    manifest_version=$(printf '%s' "$metadata" \
        | jq -e -r --arg name "$crate_name" '.packages[] | select(.name == $name) | .version' 2>/dev/null || true)

    if [ -z "$manifest_version" ]; then
        echo -e "${RED}❌ ERROR: Crate $crate_name not found in workspace${NC}" >&2
        return 1
    fi

    if [ "$crate_version" != "$manifest_version" ]; then
        echo -e "${RED}❌ ERROR: Version mismatch!${NC}" >&2
        echo "   Tag version: $crate_version" >&2
        echo "   Cargo.toml version: $manifest_version" >&2
        return 1
    fi

    echo -e "${GREEN}✓ Version matches Cargo.toml${NC}" >&2
    echo "" >&2

    local pub_rc=0
    check_already_published "$crate_name" "$crate_version" || pub_rc=$?
    if [ "$pub_rc" -eq 0 ]; then
        echo "Skipping publication (already published)..." >&2
        echo "" >&2
        return 2
    elif [ "$pub_rc" -eq 2 ]; then
        return 1
    fi
    echo "" >&2

    if [ "$skip_checks" = true ]; then
        echo "Skipping nextest runs (--skip-checks)" >&2
        echo -e "${GREEN}✓ $crate_name v$crate_version validated${NC}" >&2
        echo "" >&2
        return 0
    fi

    echo "--- Running tests before publication ---" >&2

    echo "Testing with --no-default-features..." >&2
    if cargo nextest run --locked --package "$crate_name" --no-default-features --no-tests pass -E '!test(tracing_integration_tests::)'; then
        echo -e "${GREEN}✓ Tests passed with --no-default-features${NC}" >&2
    else
        echo -e "${YELLOW}⚠️  Warning: Tests with --no-default-features failed${NC}" >&2
        echo "   (This is non-blocking - continuing with publication)" >&2
    fi
    echo "" >&2

    echo "Testing with --all-features..." >&2
    if cargo nextest run --locked --package "$crate_name" --all-features --no-tests pass -E '!test(tracing_integration_tests::)'; then
        echo -e "${GREEN}✓ Tests passed with --all-features${NC}" >&2
    else
        echo -e "${RED}❌ ERROR: Tests failed with --all-features${NC}" >&2
        echo "   Cannot publish a crate that fails tests with --all-features" >&2
        return 1
    fi
    echo "" >&2

    echo -e "${GREEN}✓ $crate_name v$crate_version validated${NC}" >&2
    echo "" >&2
    return 0
}

# Publish one validated crate to crates.io. Returns 0 on success, 1 otherwise.
publish_crate() {
    local tag=$1
    local crate_name="${tag%-v*}"
    local crate_version="${tag##*-v}"

    echo "--- Publishing $crate_name v$crate_version to crates.io ---" >&2

    # Length test, not -z: [[ -z "$TOKEN" ]] would print the token under xtrace.
    if [[ ${#TOKEN} -eq 0 ]]; then
        echo -e "${RED}❌ ERROR: CARGO_REGISTRY_TOKEN is not set${NC}" >&2
        return 1
    fi

    # Pass token via env scoped to cargo publish (never --token on argv),
    # wrapped in trace_off/trace_on so xtrace never prints it.
    # --no-verify: verify_package_batch (or the preceding CI validate job)
    # already compiled the exact commit without credentials, so build.rs and
    # proc-macros never see CARGO_REGISTRY_TOKEN and uploads stay within the
    # 30-minute OIDC token window.
    local rc=0
    crates_io_throttle
    trace_off
    CARGO_REGISTRY_TOKEN="$TOKEN" cargo publish --package "$crate_name" --no-verify || rc=$?
    trace_on
    if [ "$rc" -eq 0 ]; then
        echo -e "${GREEN}✓ Published $crate_name v$crate_version successfully${NC}" >&2
        echo "" >&2

        # This run just changed what crates.io holds; do not let the cache say otherwise.
        ALREADY_PUBLISHED_CACHE["$crate_name@$crate_version"]=0

        set_ownership "$crate_name" "$LIBDATADOG_OWNERS"

        return 0
    else
        echo -e "${RED}❌ Failed to publish $crate_name v$crate_version${NC}" >&2
        return 1
    fi
}

# Returns: 0 = published, 1 = not published, 2 = invalid tag or API error.
check_crate_only() {
    local tag=$1

    echo "Processing tag: $tag" >&2

    if [[ "$tag" =~ $TAG_REGEX ]]; then
        local crate_name="${BASH_REMATCH[1]}"
        local crate_version="${BASH_REMATCH[2]}"
        echo "Crate: $crate_name" >&2
        echo "Version: $crate_version" >&2
    else
        echo -e "${YELLOW}⚠️  WARNING: Tag $tag does not match expected format - skipping${NC}" >&2
        return 2
    fi

    echo "" >&2

    local pub_rc=0
    check_already_published "$crate_name" "$crate_version" || pub_rc=$?
    if [ "$pub_rc" -eq 0 ]; then
        echo -e "${GREEN}✓ Crate is published on crates.io${NC}" >&2
        echo "" >&2
        return 0
    elif [ "$pub_rc" -eq 1 ]; then
        echo -e "${YELLOW}⚠️  Crate is NOT published on crates.io${NC}" >&2
        echo "" >&2
        return 1
    else
        echo "" >&2
        return 2
    fi
}

check_publication_status() {
    local -a sorted_tags=("$@")

    echo "=== Checking publication status ===" >&2
    echo "" >&2

    local published=0
    local not_published=0
    local failed=0

    for tag in "${sorted_tags[@]}"; do
        local rc=0
        check_crate_only "$tag" || rc=$?
        if [ "$rc" -eq 0 ]; then
            ((++published))
        elif [ "$rc" -eq 1 ]; then
            ((++not_published))
        else
            ((++failed))
        fi
    done

    echo "=========================================" >&2
    echo "=== Publication Check Summary ===" >&2
    echo "=========================================" >&2
    echo "Total tags: ${#sorted_tags[@]}" >&2
    echo -e "${GREEN}Published: $published${NC}" >&2
    echo -e "${YELLOW}Not published: $not_published${NC}" >&2
    if [ "$failed" -gt 0 ]; then
        echo -e "${RED}Invalid/Failed: $failed${NC}" >&2
    fi
    echo "" >&2

    if [ "$not_published" -gt 0 ] || [ "$failed" -gt 0 ]; then
        exit 1
    else
        echo -e "${GREEN}✓ All crates are published on crates.io!${NC}" >&2
        exit 0
    fi
}

main() {
    local dry_run=false
    local check_only=false
    local skip_checks=false
    local require_package_check=false
    local -a tags=()
    local add_tag="${LIBDATADOG_COMMIT_SHA:-}"

    # Read secrets into globals and scrub env immediately so build.rs, proc-macros,
    # and tests never inherit tokens. Globals (not function args) keep tokens out
    # of xtrace function-call logs.
    trace_off
    TOKEN="${CARGO_REGISTRY_TOKEN:-}"
    GH_TOKEN_VAL="${GITHUB_TOKEN:-}"
    OWNER_TOKEN="${CARGO_OWNER_TOKEN:-}"
    unset CARGO_REGISTRY_TOKEN GITHUB_TOKEN CARGO_OWNER_TOKEN
    trace_on

    while [[ $# -gt 0 ]]; do
        case $1 in
            -h|--help)
                usage
                exit 0
                ;;
            -d|--dry-run)
                dry_run=true
                shift
                ;;
            -c|--check-published)
                check_only=true
                shift
                ;;
            -a|--add-tag)
                require_opt_arg "$1" "$#"
                add_tag="$2"
                shift 2
                ;;
            -t|--token)
                require_opt_arg "$1" "$#"
                trace_off
                TOKEN="$2"
                trace_on
                shift 2
                ;;
            --require-package-check)
                require_package_check=true
                shift
                ;;
            --skip-checks)
                skip_checks=true
                shift
                ;;
            -v|--verbose)
                set -x
                shift
                ;;
            -*)
                echo -e "${RED}Unknown option: $1${NC}" >&2
                usage >&2
                exit 1
                ;;
            *)
                tags+=("$1")
                shift
                ;;
        esac
    done

    if [ ${#tags[@]} -eq 0 ]; then
        echo -e "${RED}❌ ERROR: No tags provided${NC}" >&2
        echo "" >&2
        usage >&2
        exit 1
    fi

    local -a unique_tags=()
    local -A seen_tags=()
    for tag in "${tags[@]}"; do
        if [ -n "${seen_tags["$tag"]+set}" ]; then
            echo -e "${YELLOW}⚠️  Ignoring duplicate tag: $tag${NC}" >&2
            continue
        fi
        seen_tags["$tag"]=1
        unique_tags+=("$tag")
    done
    tags=("${unique_tags[@]}")

    check_dependencies "$check_only"

    if [ "$check_only" = true ]; then
        check_publication_status "${tags[@]}"
    fi

    # Fail fast on missing credentials before running checks or publishing anything.
    if [ "$dry_run" != "true" ]; then
        if [[ ${#TOKEN} -eq 0 ]]; then
            echo -e "${RED}❌ ERROR: CARGO_REGISTRY_TOKEN is not set${NC}" >&2
            exit 1
        fi
        if [ -n "$add_tag" ] && [[ ${#GH_TOKEN_VAL} -eq 0 ]]; then
            echo -e "${RED}❌ ERROR: GITHUB_TOKEN is not set (required by --add-tag)${NC}" >&2
            exit 1
        fi
    fi

    # Validate tag syntax before any crates.io API calls.
    local invalid_tags=0
    for tag in "${tags[@]}"; do
        if [[ ! "$tag" =~ $TAG_REGEX ]]; then
            echo -e "${RED}❌ ERROR: Invalid tag format: $tag (expected {crate-name}-v{major}.{minor}.{patch})${NC}" >&2
            ((++invalid_tags))
        fi
    done
    if [ "$invalid_tags" -gt 0 ]; then
        exit 1
    fi

    # Verify the whole release set can be packaged before checking or publishing any crate.
    # A dry run may go on unverified when the check cannot run; a real publication may not.
    local package_check_skipped=false
    if [ "$skip_checks" != true ]; then
        local batch_ret=0
        verify_package_batch "${tags[@]}" || batch_ret=$?
        if [ "$batch_ret" -eq 1 ]; then
            exit 1
        elif [ "$batch_ret" -eq 2 ]; then
            if [ "$dry_run" != "true" ] || [ "$require_package_check" = true ]; then
                echo -e "${RED}❌ ERROR: Refusing to continue when the packaging check could not run${NC}" >&2
                echo "   Nothing was uploaded to crates.io by this run." >&2
                exit 1
            fi
            package_check_skipped=true
        fi
    fi

    # Validate every crate first; nothing is published unless all of them pass.
    # Exit codes from validate_crate: 0 = validated, 1 = failed, 2 = skipped (already published)
    local -a validated_tags=()
    local -a already_published_tags=()
    local -a failed_tags=()
    for tag in "${tags[@]}"; do
        local ret=0
        validate_crate "$tag" "$skip_checks" || ret=$?
        if [ "$ret" -eq 0 ]; then
            validated_tags+=("$tag")
        elif [ "$ret" -eq 1 ]; then
            failed_tags+=("$tag")
        elif [ "$ret" -eq 2 ]; then
            already_published_tags+=("$tag")
        fi
    done

    echo "=========================================" >&2
    echo "=== Validation Summary ===" >&2
    echo "=========================================" >&2
    echo -e "${GREEN}Validated: ${#validated_tags[@]}${NC}" >&2
    if [ ${#validated_tags[@]} -gt 0 ]; then
        local i=1
        for tag in "${validated_tags[@]}"; do
            echo -e "  ${GREEN}$i. $tag${NC}" >&2
            ((++i))
        done
        echo "" >&2
    fi
    if [ ${#failed_tags[@]} -gt 0 ]; then
        echo -e "${RED}━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━${NC}" >&2
        echo -e "${RED}🚨 VALIDATION FAILED — ${#failed_tags[@]} CRATE(S) DID NOT PASS${NC}" >&2
        echo -e "${RED}━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━${NC}" >&2
        echo "" >&2
        echo -e "  ${RED}❌ Crates that failed validation:${NC}" >&2
        local k=1
        for t in "${failed_tags[@]}"; do
            echo -e "    ${RED}❌ $k. $t${NC}" >&2
            ((++k))
        done
        echo "" >&2
        echo -e "  ${RED}⛔ Fix the crates above first: nothing is published until every crate passes.${NC}" >&2
        echo "  Nothing was uploaded to crates.io by this run." >&2
        echo "" >&2
        echo -e "${RED}━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━${NC}" >&2
        exit 1
    fi

    local -a published_tags=()
    local -a tagged_tags=()
    local -a tag_failed_tags=()
    local failed=0
    if [ "$dry_run" = "true" ]; then
        if [ ${#validated_tags[@]} -gt 0 ]; then
            echo -e "${BLUE}[DRY RUN]${NC} Not publishing: ${validated_tags[*]}" >&2
            echo "" >&2
        fi
    else
        # Publish in the given (dependency) order and stop at the first failure: every
        # crate after it would be published without a sibling it may depend on.
        # Tag each crate immediately after it publishes so its git tag always points
        # to the exact commit uploaded to crates.io even if a later crate fails.
        for tag in "${validated_tags[@]}"; do
            if [ "$failed" -gt 0 ]; then
                failed_tags+=("$tag")
            elif publish_crate "$tag"; then
                published_tags+=("$tag")
                if [ -n "$add_tag" ]; then
                    if add_tag_to_release_branch "$tag" "$dry_run" "$add_tag"; then
                        tagged_tags+=("$tag")
                    else
                        tag_failed_tags+=("$tag")
                        failed=1
                    fi
                fi
            else
                failed_tags+=("$tag")
                failed=1
            fi
        done
    fi

    if [ "$failed" -gt 0 ]; then
        echo -e "${RED}━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━${NC}" >&2
        echo -e "${RED}🚨🚨🚨  PUBLICATION FAILED — ${#failed_tags[@]} CRATE(S) DID NOT PUBLISH  🚨🚨🚨${NC}" >&2
        echo -e "${RED}━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━${NC}" >&2
        echo "" >&2
        if [ ${#failed_tags[@]} -gt 0 ]; then
            echo -e "  ${RED}❌ Crates NOT published by this run:${NC}" >&2
            local j=1
            for t in "${failed_tags[@]}"; do
                echo -e "    ${RED}❌ $j. $t${NC}" >&2
                ((++j))
            done
            echo "" >&2
        fi
        if [ ${#tag_failed_tags[@]} -gt 0 ]; then
            echo -e "  ${RED}❌ Crates published to crates.io whose GitHub tag creation failed:${NC}" >&2
            for t in "${tag_failed_tags[@]}"; do
                echo -e "    ${RED}❌ $t${NC}" >&2
            done
            echo "" >&2
        fi
        echo -e "  ${RED}⛔ THIS RELEASE IS INCOMPLETE — DO NOT TREAT IT AS SUCCESSFUL.${NC}" >&2
        echo -e "  ${RED}   Scroll up to the log of the failed crate above to find the root cause.${NC}" >&2
        echo "" >&2
        echo -e "${RED}━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━${NC}" >&2

        if [ ${#published_tags[@]} -gt 0 ]; then
            echo "" >&2
            echo -e "${YELLOW}━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━${NC}" >&2
            echo -e "${YELLOW}⚠️  PARTIAL PUBLICATION: some crates were published before the failure.${NC}" >&2
            echo "" >&2
            echo "  Crates published in this run (before failure):" >&2
            for t in "${published_tags[@]}"; do
                echo -e "    ${YELLOW}• $t${NC}" >&2
            done
            echo "" >&2
            if [ ${#tagged_tags[@]} -gt 0 ]; then
                echo "  GitHub release tags created at $add_tag for:" >&2
                for t in "${tagged_tags[@]}"; do
                    echo -e "    ${GREEN}• $t${NC}" >&2
                done
                echo "" >&2
            fi
            echo "  Review the failed crate(s), fix the issue, and re-run publication:" >&2
            echo "  already-published crates and existing GitHub tags will be skipped." >&2
            echo -e "${YELLOW}━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━${NC}" >&2
        fi
        exit 1
    elif [ "$dry_run" = "true" ]; then
        if [ "$package_check_skipped" = true ]; then
            echo -e "${YELLOW}⚠️  All crates validated, but the packaging check did not run:${NC}" >&2
            echo -e "${YELLOW}   the release set was NOT verified against the versions being released.${NC}" >&2
        else
            echo -e "${GREEN}✓ All crates validated — the release set is ready to publish!${NC}" >&2
        fi
        if [ -n "$add_tag" ]; then
            echo "" >&2
            echo "=== Creating GitHub release tags ===" >&2
            for tag in "${tags[@]}"; do
                add_tag_to_release_branch "$tag" "$dry_run" "$add_tag" || exit 1
            done
        fi
    else
        # Ensure already-published crates also have their GitHub tag (e.g., same-SHA
        # rerun after a tag-API failure; existing tags from earlier commits are skipped).
        if [ -n "$add_tag" ] && [ ${#already_published_tags[@]} -gt 0 ]; then
            echo "" >&2
            echo "=== Ensuring GitHub release tags for already-published crates ===" >&2
            for tag in "${already_published_tags[@]}"; do
                add_tag_to_release_branch "$tag" "$dry_run" "$add_tag" || exit 1
            done
        fi
        echo -e "${GREEN}✓ All crates published successfully!${NC}" >&2
    fi
}

main "$@"
