# libdd-alloc

Custom memory allocators for specialized allocation patterns.

## Overview

`libdd-alloc` provides specialized memory allocators designed for use in constrained environments such as signal handlers, crash handlers, and performance-critical code paths where standard allocation may not be suitable.

## Features

- **`no_std` Compatible**: Works in environments without standard library support
- **Linear Allocator**: Bump allocator with minimal per-allocation overhead
- **Chain Allocator**: Growable arena allocator that automatically expands
- **Virtual Allocator**: Page-based memory allocation using OS-specific APIs
- **Allocator API**: Implements standard allocator traits for compatibility

## Formal verification

The allocators have [Kani](https://github.com/model-checking/kani) proofs, in a
`#[cfg(kani)] mod kani_proofs` at the bottom of each source file. Each type has an `is_valid()`
invariant. The proofs show that construction establishes it, and that `allocate` preserves it for
any layout and returns a correct block or fails without side effects. Drop returns every underlying
block exactly once. The fuzz tests also check `is_valid()` after every operation.

To run them (tested with Kani 0.68.0; takes about three minutes):

```bash
cargo kani -p libdd-alloc -Z stubbing -Z unstable-options --harness-timeout 4m -j 2 --output-format terse
```

CI runs them in `.github/workflows/kani.yml` on pull requests that affect this crate, on pushes to
`main`, and nightly.
