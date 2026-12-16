#!/usr/bin/env bash
# Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0

# Checks the C header compiles as C and C++, then builds the library and runs
# test.c against it under AddressSanitizer and UndefinedBehaviorSanitizer.
# Usage: c-test.sh [toolchain]; default: rustup's.
set -euo pipefail
cd "$(dirname "$0")"
toolchain=${1:-}
cargo=(cargo ${toolchain:++$toolchain})
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-../../target}/ffi-ng-c-test/${toolchain:-default}"
include=../include
cc=${CC:-cc}
cxx=${CXX:-c++}

for std in c11 c17; do
  echo '#include <datadog/profiling_ng.h>' | "$cc" -std=$std -Wall -Wextra -Werror -I$include -x c -fsyntax-only -
done
for std in c++17 c++20; do
  echo '#include <datadog/profiling_ng.h>' | "$cxx" -std=$std -Wall -Wextra -Werror -I$include -x c++ -fsyntax-only -
done
windows_header=$(echo '#include <datadog/profiling_ng.h>' | "$cc" -D_WIN32 -I$include -x c -E -P -)
if grep -q '_new_forkable(' <<<"$windows_header"; then
  echo "header exposes Unix-only constructors on Windows" >&2
  exit 1
fi
echo "header OK as C and C++; forkable constructors hidden on Windows"

case "$(uname -s)" in
  Darwin) export RUSTFLAGS="-C link-arg=-lSystem"; libs=() ;;
  *) libs=(-lpthread -ldl -lm) ;;
esac
"${cargo[@]}" build -q --release
lib=$CARGO_TARGET_DIR/release/liblibdd_profiling_ffi_ng_no_panic.a
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
for sanitizer in address undefined; do
  "$cc" -std=c11 -g -fsanitize=$sanitizer -fno-sanitize-recover=all -Wall -Wextra -Werror \
    -I$include test.c "$lib" "${libs[@]}" -o "$out/test-$sanitizer"
  "$out/test-$sanitizer"
  echo "C test OK under $sanitizer"
done
