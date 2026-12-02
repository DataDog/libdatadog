#!/usr/bin/env bash

# Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0

# Prints, as a JSON array, which libdd-profiling-ng crate directories have
# changed since a base ref, counting their local path dependencies too.
#
# Usage: ./scripts/profiling-ng-affected.sh [<base-ref>]
#
# These crates are excluded from the workspace (they share package names with
# the existing crates), so the workspace's crates-reporter can't see them. Each one has
# its own Cargo.lock, so a dependency bump shows up as a change in its
# directory. With no base ref, every crate is printed, which is what pushes and
# scheduled runs use.
#
# Used by .github/workflows/profiling-ng.yml and by compute_impacted_crates in
# .gitlab/impacted-crates.yml, which forwards the result to libddprof-build as
# LIBDATADOG_PROFILING_NG_CRATES.

set -euo pipefail

CRATES=(libdd-profiling-ng libdd-profiling-ffi-ng)

# Changes to these files can alter how every crate builds, lints or tests.
SHARED=(
  .github/workflows/profiling-ng.yml
  scripts/profiling-ng-affected.sh
  rust-toolchain.toml
  ci-toolchain.toml
  rustfmt.toml
  clippy.toml
)

root=$(git rev-parse --show-toplevel)
cd "$root"

if [[ $# -eq 0 || -z "$1" ]]; then
  printf '%s\n' "${CRATES[@]}" | jq -Rnc '[inputs]'
  exit 0
fi

changed=$(git diff --name-only "$1...HEAD")

# Directories (relative to the repository root) of a crate and its local path
# dependencies, one per line.
local_dirs() {
  cargo metadata --locked --format-version 1 --manifest-path "$1/Cargo.toml" \
    | jq -r --arg root "$root/" \
      '.packages[] | select(.source == null) | .manifest_path
       | ltrimstr($root) | rtrimstr("/Cargo.toml")'
}

# Whether a changed file is `$1` itself or lies under the directory `$1`.
touches() {
  awk -v p="$1" '$0 == p || index($0, p "/") == 1 { found = 1 } END { exit !found }' \
    <<<"$changed"
}

affected=()
for crate in "${CRATES[@]}"; do
  # A command substitution, unlike a process substitution, passes a failure
  # to `set -e`: a manifest that cargo cannot read fails the job instead of
  # silently skipping the crate's tests.
  dirs=$(local_dirs "$crate")
  # The crate's own directory, even if cargo metadata ever left it out.
  watched=("${SHARED[@]}" "$crate")
  while IFS= read -r dir; do
    [[ -n "$dir" ]] || continue
    watched+=("$dir")
    # A workspace member inherits from the root manifest.
    if [[ ! " ${CRATES[*]} " =~ " $dir " ]]; then
      watched+=(Cargo.toml)
    fi
  done <<<"$dirs"

  for path in "${watched[@]}"; do
    if touches "$path"; then
      echo "$crate: $path changed" >&2
      affected+=("$crate")
      break
    fi
  done
done

if [[ ${#affected[@]} -eq 0 ]]; then
  echo '[]'
else
  printf '%s\n' "${affected[@]}" | jq -Rnc '[inputs]'
fi
