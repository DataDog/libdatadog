#!/bin/sh
# Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0
#
# Builds the phase-0 spike component.
#
# Finding from the first run: cargo-component is NOT required. The
# wasm32-wasip2 target emits a Component Model binary directly (the
# toolchain embeds the component-type metadata that used to be
# cargo-component's job). Plain cargo + wit-bindgen suffices; wasm-tools is
# only used to print the component's interfaces as the spike's import check.
#
# Expected import check: WASI 0.2.x interfaces only. Note the wasip2 libc
# target declares the full wasi set (cli/streams/environment included) even
# when the guest never calls them — hosts provide the standard WASI world.

set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root/guest"

cargo build --release --target wasm32-wasip2

mkdir -p "$root/artifacts"
component="$root/artifacts/spike.component.wasm"
cp target/wasm32-wasip2/release/libdd_component_spike_guest.wasm "$component"

if command -v wasm-tools >/dev/null 2>&1; then
    echo '--- component interfaces (the import check) ---'
    wasm-tools component wit "$component" || true
else
    echo 'wasm-tools not found; skipping the interface print' >&2
fi

echo "Built $component"
