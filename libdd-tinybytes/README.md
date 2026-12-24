# libdd-tinybytes

A lightweight alternative to `bytes::Bytes` providing immutable, reference-counted byte buffers with zero-copy cloning and slicing.

## Overview

`libdd-tinybytes` provides an immutable byte buffer type similar to `bytes::Bytes` with a focus on simplicity and `AsRef<[u8]>` support. It uses reference counting to enable efficient zero-copy operations.

## Types

### Bytes

An immutable byte buffer that supports:
- **Zero-copy cloning**: Creating new `Bytes` instances shares the underlying buffer through reference counting
- **Zero-copy slicing**: Extracting subslices without copying the underlying data
- **Static buffers**: Efficient handling of `&'static [u8]` without reference counting overhead
- **Thread safety**: Implements `Send + Sync` for safe use across threads
- **AsRef implementation**: Directly usable as `&[u8]`

### BytesString

A UTF-8 validated string type built on top of `Bytes` (enabled with the `bytes_string` feature):
- **UTF-8 validation**: Ensures data is valid UTF-8 at construction time
- **String interface**: Provides `AsRef<str>` and `Borrow<str>` implementations
- **Zero-copy operations**: Inherits efficient cloning and slicing from `Bytes`

## Implementation Details

The crate uses a custom reference counting implementation optimized for its specific use case, tracking only strong references. Individual deallocations do not free memory; instead, memory is reclaimed when the last reference is dropped.

## Feature Flags

- `bytes_string`: Enable the `BytesString` UTF-8 validated string type
- `serialization`: Enable serde support for serialization

## Formal verification

`Bytes` and `BytesString` have [Kani](https://github.com/model-checking/kani) proofs, in a
`#[cfg(kani)] mod kani_proofs` in `src/lib.rs` and `src/bytes_string.rs`. For buffers of up to 4
bytes (up to two chars for UTF-8), any symbolic contents, any view of them, and any range or
subset, they show that:

- `slice` returns exactly `std`'s `get(range)` without copying, and panics whenever `get` returns
  `None`;
- `slice_ref`/`try_from_bytes_slice` return `Some` exactly for empty or contained subsets, and
  `from_bytes_slice` panics otherwise;
- for any sequence of up to 3 clones, slices and drops over 3 handles, the reference count equals
  the number of handles and the owner is dropped exactly once, when its last handle goes; from any
  starting count below `isize::MAX`, a clone or non-empty slice adds one and a drop subtracts one;
- `into_raw` then `from_raw`, at any offset into the view, keeps the owner and its count, and
  `copy_from_slice` copies into a fresh owner;
- `BytesString::from_bytes` accepts a view of UTF-8 text exactly when it starts and ends on char
  boundaries (UTF-8 validation itself is `std::str::from_utf8`), and the other constructors keep
  the text;
- `==`, `cmp` and `hash` agree with those of `[u8]` (and `str` for `BytesString`), as `Borrow`
  requires.

With `--memory-leak-check`, they also show that every owner is freed, not just dropped. Kani runs
a single thread, so the reference count is checked, not its atomic orderings. The helpers that
other crates' proofs also use are in `tools/kani/helpers.rs`.

To run them (tested with Kani 0.68.0; takes about 5 minutes):

```bash
cargo kani -p libdd-tinybytes --features bytes_string,serialization -Z unstable-options \
  --harness-timeout 4m -j 2 --output-format terse --cbmc-args --memory-leak-check
```

Every `kani::cover!` must be reached: each proof must print `N of N cover properties satisfied`,
and CI checks it.

## License

Copyright 2024-Present Datadog, Inc. https://www.datadoghq.com/

SPDX-License-Identifier: Apache-2.0
