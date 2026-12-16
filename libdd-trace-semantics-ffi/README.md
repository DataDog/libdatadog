# libdd-trace-semantics-ffi

C FFI bindings for the `libdd-trace-semantics` crate.

## Overview

Read-only access to the trace semantics registry: which span attributes hold the same concept
across Datadog and OpenTelemetry conventions, and in which order to read them.

## Main Features

- **Registry metadata**: `ddog_trace_semantics_version` and `ddog_trace_semantics_content_hash`
- **Concepts**: `ddog_trace_semantics_concepts` lists every canonical concept name
- **Entries**: `ddog_trace_semantics_entries` returns the attributes of a concept, with their
  provider, semantic convention version, value type and conditions

Every returned string and slice is borrowed from static data: callers never free them, and strings
are not NUL-terminated.

## Building

This crate is not intended to be used as-is: it is compiled and its functions re-exported through
the builder artifacts.

```bash
cargo run --bin release --features trace-semantics -- --out libdatadog
```

This generates the `trace-semantics.h` header and builds the library for use in C/C++
applications. See `examples/ffi/trace_semantics.c` for usage.
