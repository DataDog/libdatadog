# libdd-trace-utils

Utilities for handling distributed tracing spans, serialization, and data transport to Datadog APM.

## Overview

`libdd-trace-utils` provides essential utilities for distributed tracing including span processing, MessagePack encoding/decoding, payload handling, and HTTP transport with retry logic.

## Features

The opt-in `send` feature enables `send_data`, `send_with_retry`, the `trace_utils` sending re-exports, and `coalesce_send_data`.

```toml
libdd-trace-utils = { version = "16.0.0", features = ["send"] }
```

The default `https` feature configures TLS only when networking is enabled. Use `default-features = false` with `features = ["send"]` to supply a host transport without bundled TLS. `test-utils` implies `send`, while `mini_agent` independently enables networking.

## Formal verification

The `StackBump` allocator (`src/stack_alloc.rs`) has two [Kani](https://github.com/model-checking/kani)
proofs, in a `#[cfg(kani)] mod kani_proofs` at the bottom of the file. They show that `new`
establishes the `is_valid()` invariant and that, from any valid state, `allocate` with any layout
preserves it: a request that fits the inline buffer gets the first suitably aligned block after the
cursor, and a request that doesn't is forwarded to the global allocator without touching the buffer
or the cursor. Blocks handed out earlier keep their data. From any valid state, `deallocate` of any
block that can have been handed out frees a global-allocator block exactly once and leaves an
inline block, the cursor and earlier data alone.

The proofs use a 24-byte inline buffer, placed at any address a real `StackBump` can have modulo
64, so alignments above 64 see only part of the possible base addresses. The global allocator is
Kani's model, which never fails.

To run them (tested with Kani 0.68.0; takes about 70 seconds after the build):

```bash
cargo kani -p libdd-trace-utils -Z unstable-options --harness-timeout 3m -j 2 --output-format terse --cbmc-args --memory-leak-check
```

`--memory-leak-check` makes CBMC report a global-allocator block that is never freed. Every
`kani::cover!` must be reached (each `** N of M cover properties satisfied` line must have N == M),
so no check passes vacuously; CI checks this.
