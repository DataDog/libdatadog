# libdd-profiling-protobuf

Protocol buffer definitions and implementations for the profiling pprof format.

## Overview

`libdd-profiling-protobuf` provides Rust types and serialization support for Google's pprof protocol buffer format, used for representing profiling data.

## Formal verification

The encoders have [Kani](https://github.com/model-checking/kani) proofs, in a
`#[cfg(kani)] mod kani_proofs` at the bottom of each message's source file; varints, strings and
records are proven in `lib.rs`. They show that:

- for every `u64`, a varint's computed length equals the bytes written, and a reference decoder
  gets the value back; tags encode the field number and wire type; `i64` is written as its
  two's complement and `StringOffset` as its `u32`;
- for every `Value` type, with symbolic fields, `proto_len()` equals the number of bytes `encode()`
  writes. Length prefixes come from `proto_len()`, so a mismatch would corrupt the message.
  Bounds: `&[u64]` and `&[i64]` slices of up to 3 elements, strings of up to 128 bytes (fixed
  ASCII contents), samples that are empty, have one location id, value and label, or have up
  to 2 labels and nothing else, and record field numbers 1 and 2²⁹−1 for scalar, string and
  slice payloads (message payloads only with their real field numbers);
- `encode()` reports a writer error exactly when a write failed, and stops at the first failed
  write: with any write allowed to fail, it never swallows an error;
- `Record` with `OPT_ZERO` writes nothing exactly when the value is the default, and `Line`,
  `Label` and `ValueType` encode to nothing exactly when they are the default;
- records of `u64`, `i64` and `StringOffset` (with `NO_OPT_ZERO`) start with the right tag;
- `Default` is the all-zero value, as `Value`'s safety contract requires.

On these inputs, Kani also checks that the code never panics and that no arithmetic overflows.
Byte-for-byte encoding of length-delimited records and messages is covered by the bolero
round-trip tests, not by the proofs.

All proofs use `#[kani::unwind(11)]`; `lib.rs` explains why. Every `kani::cover!` must be
reached: Kani 0.68 doesn't fail on an unsatisfied cover, so CI checks that every
`** N of M cover properties satisfied` line has N equal to M.

To run them (tested with Kani 0.68.0; takes about five minutes):

```bash
cargo kani -p libdd-profiling-protobuf -Z unstable-options --harness-timeout 4m -j 2 \
  --output-format terse
```
