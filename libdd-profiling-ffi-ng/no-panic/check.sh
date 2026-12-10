#!/usr/bin/env bash
# Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0

# No-panic check for libdd-profiling-ffi-ng: builds the cdylib with a panic
# handler that calls an undefined symbol, so it links only if no panic path
# survives, then builds the canary, which must fail to link. Also checks that
# the library imports nothing but the C library functions listed below.
# Weak undefined symbols (ITM_*, gmon, zstd's ZSTD_trace_* hooks) are allowed:
# they resolve to null when nothing defines them. zstd's C code also brings the
# stack protector's symbols, and memset_pattern16 on macOS.
# Usage: check.sh [toolchain], such as 1.91.1 (the MSRV); default: rustup's.
set -uo pipefail
cd "$(dirname "$0")"
toolchain=${1:-}
cargo=(cargo ${toolchain:++$toolchain})
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-../../target}/ffi-ng-no-panic/${toolchain:-default}"
label="${toolchain:-default}"
log=$(mktemp)
trap 'rm -f "$log"' EXIT
case "$(uname -s)" in
  Linux) export RUSTFLAGS="-C link-arg=-Wl,-z,defs -C link-arg=-lc"; nm_u=(nm -D --undefined-only); ext=so ;;
  Darwin) export RUSTFLAGS="-C link-arg=-lSystem"; nm_u=(nm -u); ext=dylib ;;
esac
status=0
if "${cargo[@]}" build -q --release --features no-panic-check >"$log" 2>&1; then
  lib=$CARGO_TARGET_DIR/release/liblibdd_profiling_ffi_ng_no_panic.$ext
  symbols=$("${nm_u[@]}" "$lib" 2>/dev/null)
  imports=$(awk '{print $NF}' <<<"$symbols" | sed 's/@.*//; s/^_//' | sort -u)
  unexpected=$(grep -vxE 'bzero|memset|memcpy|memmove|memcmp|bcmp|dyld_stub_binder|_*ITM_(de)?registerTMCloneTable|_*cxa_finalize|_*gmon_start__|malloc|calloc|realloc|free|posix_memalign|strlen|mmap|munmap|madvise|sysconf|getpagesize|open|open64|unlink|fcntl|fcntl64|close|getpid|__error|_*errno_location|getauxval|_*stack_chk_fail|_*stack_chk_guard|memset_pattern16|ZSTD_trace_compress_begin|ZSTD_trace_compress_end' <<<"$imports" || true)
  echo "OK   [$label release]: links, no panic path; imports: $(tr '\n' ' ' <<<"$imports")"
  if [[ -n "$unexpected" ]]; then echo "FAIL: unexpected imports: $(tr '\n' ' ' <<<"$unexpected")"; status=1; fi
else
  echo "FAIL [$label release]:"; grep -m8 -i "panic_is_reachable\|error" "$log"; status=1
fi
if "${cargo[@]}" build -q --release --features canary >"$log" 2>&1; then
  echo "FAIL [$label canary]: the deliberate panic linked; the check is not working"; status=1
elif grep -q "__ddog_prof_panic_is_reachable" "$log"; then
  echo "OK   [$label canary]: the deliberate panic was caught"
else
  echo "FAIL [$label canary]: build failed for another reason:"; tail -5 "$log"; status=1
fi
exit $status
