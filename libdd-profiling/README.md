# libdd-profiling

Core profiling library for collecting, aggregating, and exporting profiling data in pprof format to Datadog.

## Overview

`libdd-profiling` provides the core functionality for continuous profiling, including profile collection, aggregation, compression, and export to Datadog backends using the pprof format.

## Features

- **Profile Management**: Collect and manage profiling data (CPU, memory, allocations, etc.)
- **Sample Aggregation**: Efficiently aggregate samples with stack traces
- **pprof Format**: Generate profiles in Google's pprof protobuf format
- **Compression**: LZ4 compression for efficient data transfer
- **Stack Traces**: Full stack trace capture with mapping and function information
- **Value Types**: Support for multiple value types (CPU time, memory, count, etc.)
- **Upscaling**: Statistical upscaling for sampled data
- **HTTP Export**: Built-in HTTP exporter with multipart form data support

## C++ bindings

The optional `cxx` feature builds CXX bindings for C++ consumers. Include the convenience header from the generated CXX include directory:

```cpp
#include "datadog/profiling.hpp"
```

The convenience header includes the generated bridge header and provides helper utilities under `datadog::profiling::views`, such as `views::slice(...)` for creating `rust::Slice` values from C++ containers and `views::sample(...)` / `views::dictionary_sample(...)` for constructing sample views.

```cpp
using namespace datadog::profiling;

std::vector<Location> locations{location};
std::vector<std::int64_t> values{1000000};
std::vector<Label> labels{label};

Sample sample = views::sample(locations, values, labels);
```

Factory APIs return result wrappers with `ok()`, `message()`, `check_and_print()`, and `take_value()`. `take_value()` must be called at most once and only after a successful check.

```cpp
auto result = Profile::create({SampleType::WallTime}, period);
if (!result->check_and_print()) return false;
auto profile = result->take_value();
```

Object mutation APIs on `Profile` and `ProfileDictionary` return `bool`; detailed errors are drained from the owning object via `take_errors()`.
Profiles and profile dictionaries are quiet by default and store the first error per operation unless configured with `set_error_policy(...)`.
Error policies are scoped to the owning `Profile` or `ProfileDictionary`.
Available policies are `StoreFirstPerOperation`, `StoreEveryOccurrence`, `PrintImmediately`, and `PrintOncePerOperation`.

Exporter APIs send serialized profiles and return `Status`, which exposes `ok()`, `operation_name()`, `message()`, and `check_and_print()`:

```cpp
auto encoded_result = profile->serialize();
if (!encoded_result->check_and_print()) return false;
auto encoded = encoded_result->take_value();
if (!exporter->send_encoded_profile(std::move(encoded), ...).check_and_print()) return false;
```

The existing release builder packages the C ABI artifacts. CXX consumers should use the cargo-built CXX bridge artifacts produced with the `cxx` feature.

## Modules

- `api`: Core API types (ValueType, Period, Mapping, Function, etc.)
- `collections`: String storage and interning for efficient memory use
- `exporter`: HTTP exporter for sending profiles to Datadog
- `internal`: Internal profile management and aggregation
- `iter`: Iteration utilities for profile data
- `pprof`: pprof protobuf format support

## Example Usage

```rust
use libdd_profiling::api::{Profile, SampleType};

// Create a profile
let sample_types = vec![
    SampleType::CpuSamples,
    SampleType::CpuTime,
];

// Add samples with stack traces
// ... collect profiling data ...

// Export to Datadog
// ... use exporter to send profile ...
```

## Profile Format

The library generates profiles in the pprof format, which includes:
- Stack traces with function names and locations
- Sample values (counts, times, sizes)
- Mappings for binaries and shared libraries
- Labels for additional context

## Formal verification

Two of the unsafe collections in `src/profiles/collections/`, and the trimmed observations in
`src/internal/observation/`, have [Kani](https://github.com/model-checking/kani) proofs, in a
`#[cfg(kani)] mod kani_proofs` at the bottom of each file:

- **`thin_str.rs` (`ThinSlice`, `ThinStr`):** `ThinSlice` has an `is_valid()` invariant, which the
  unit tests also check. For slices of up to 3 elements of 1 or 2 bytes, with any contents, both
  constructors build a valid thin slice, in spare capacity at any offset of a buffer and of any
  length, that reads back exactly that slice and writes nothing outside its `layout()`;
  `try_from_slice_in` fails, without writing anything, exactly when the spare capacity is too small.
  The length prefix round-trips for any length. A `ThinStr` allocated for any string of up to two
  chars reads back exactly that string, survives the `into_raw`/`from_raw` and `ThinSlice<u8>` round
  trips, and deallocates exactly the block it was allocated in, with the layout it was allocated
  with. `==` and `Hash` agree with those of `[T]` and `str`, as `Borrow` requires (`Debug` also
  delegates, but isn't proven). The static strings are valid `ThinStr`s, and so is
  `ConstString::<N>::new` of any string of length `N` (for `N` of 0, 1, 4 and 8); it panics for any
  other string. The `ThinStr` proof's allocator is a shared stub, in `tools/kani/allocators.rs`, and
  the helpers that other crates' proofs also use are in `tools/kani/helpers.rs`.
- **`arc.rs` (`Arc`):** for any sequence of 3 operations among `try_clone`, drops, `try_unwrap`,
  `into_inner` and `into_raw` + `from_raw_in` on 3 handles, after a `try_new_in` whose allocation may
  fail, and with any number of other references held elsewhere, the reference count equals the
  number of references, and the value and its allocation outlive every reference and are then
  released exactly once: the value dropped or returned, the allocation freed with its original
  layout. `try_clone` and `try_increment_count` fail with `ArcOverflow` exactly when the count
  exceeds `isize::MAX`, for any count, and then leave it unchanged. Kani runs a single thread, so the
  atomic orderings are not verified.
- **`trimmed_observation.rs` (`TrimmedObservation`, `ObservationLength`):** for up to 3 values, with
  any contents, the values written through `as_mut_slice` or not, `into_vec` and `into_boxed_slice`
  return exactly the current values, and they and `consume` free the block exactly once, with the
  size it was allocated with. `new` panics for any wrong length, and dropping an observation that
  still owns its values panics, even when it has none.

Every `kani::cover!` must be reached ("N of N cover properties satisfied" for each proof), so that
no property holds vacuously; CI checks this. `--memory-leak-check` makes CBMC check that the proofs
free all the memory they allocate.

To run them (tested with Kani 0.68.0; takes about three minutes once the dependencies are built):

```bash
cargo kani -p libdd-profiling -Z unstable-options --harness-timeout 4m -j 2 --output-format terse \
  --cbmc-args --memory-leak-check
```
