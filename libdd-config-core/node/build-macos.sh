#!/usr/bin/env bash
# Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0

set -euo pipefail

if [[ $# != 2 ]]; then
    printf '%s\n' "Usage: bash $0 <Node include directory> <output.node>" >&2
    exit 2
fi

node_include=$1
output=$2
root=$(cd "$(dirname "$0")/../.." && pwd)
target_dir="$root/target"

cargo build --manifest-path "$root/Cargo.toml" --target-dir "$target_dir" \
    --release -p libdd-library-config-ffi --features config-core

include_dir=$(mktemp -d)
trap 'rm -rf "$include_dir"' EXIT
mkdir "$include_dir/datadog"
cp "$target_dir/include/datadog/"{common,library-config}.h "$include_dir/datadog"
cargo run --manifest-path "$root/Cargo.toml" --target-dir "$target_dir" -q \
    -p tools --bin dedup_headers -- "$include_dir/datadog/"{common,library-config}.h

cc -std=c11 -Wall -Wextra -Werror -bundle -undefined dynamic_lookup \
    -Wl,-dead_strip -Wl,-exported_symbol,_napi_register_module_v1 \
    -Wl,-exported_symbol,_node_api_module_get_api_version_v1 \
    -I "$node_include" -I "$include_dir" -DDDOG_HAS_CONFIG_CORE \
    "$root/libdd-config-core/node/binding.c" \
    "$target_dir/release/liblibdd_library_config_ffi.a" \
    -framework CoreFoundation -framework Security -o "$output"
