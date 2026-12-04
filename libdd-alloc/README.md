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

The allocators have [Kani](https://github.com/model-checking/kani) proofs, in a `#[cfg(kani)] mod
kani_proofs` at the bottom of `linear.rs`, `chain.rs` and `virtual_alloc.rs`. `LinearAllocator` and
`ChainAllocator` each have an `is_valid()` invariant. The proofs show that construction establishes
it and that `allocate` preserves it for any layout: for `LinearAllocator` from any valid state, and
for `ChainAllocator` from any state reachable with one allocation (an empty chain, or one node with
any fill level a real allocation can leave). `allocate` either returns a correct block or fails
without side effects, exactly when it must, and it never changes the bytes of blocks handed out
earlier. Drop returns every underlying block exactly once. `VirtualAllocator`'s page-size
arithmetic is proven for all inputs. The underlying allocators are stubs serving small blocks (at
most 48 bytes, at one of 64 consecutive base addresses, for `LinearAllocator`; two nodes in a
336-byte buffer for `ChainAllocator`), and `mmap`/`munmap`/`VirtualAlloc` are not modeled.
`LinearAllocator`'s stub is a shared test allocator, in `tools/kani/allocators.rs`. The fuzz tests
also check `is_valid()` after every operation.

To run them (tested with Kani 0.68.0; takes about three and a half minutes):

```bash
cargo kani -p libdd-alloc -Z stubbing -Z unstable-options --harness-timeout 4m -j 2 --output-format terse
```

Every `kani::cover!` must be reached (`** N of M cover properties satisfied` with N == M). Kani
itself doesn't fail on an unreached one, so CI checks its output for this.

CI runs them in `.github/workflows/kani.yml` on pull requests that affect this crate, on pushes to
`main`, and nightly.
