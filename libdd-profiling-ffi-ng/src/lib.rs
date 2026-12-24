// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! C bindings for `libdd-profiling-ng`, the next-generation rewrite.
//!
//! Ownership rules the API encodes:
//!
//! - **Tables** are handles: strings, functions, mappings, locations and stacks
//!   (`ddog_prof_StringTable`, `ddog_prof_FunctionTable`, `ddog_prof_MappingTable`,
//!   `ddog_prof_LocationTable`, `ddog_prof_StackTable`). Each comes in kinds, created by
//!   `_new_forkable` (fork and thread safe, Unix only), `_new_threaded` (thread safe only) and
//!   `_new_local` (one owner, no thread safety). Every other function works on any kind. A shared
//!   table is cloned (`_clone`) and dropped explicitly; a local table cannot be cloned.
//! - **A sample carries a stack index, and nothing else about its stack.** A runtime gets a
//!   `ddog_prof_StackIndex` from whatever it holds: `ddog_prof_StackTable_intern` takes a list of
//!   location indices; `ddog_prof_StackTable_intern_function_lines` takes `(function, line)` pairs;
//!   and a runtime that kept an index from earlier passes it again. Equal stacks get the same index
//!   however they arrived.
//! - **Profiles** (`ddog_prof_Profile`) are exclusive: every function that changes one takes
//!   `*mut`, which means no other call on that profile at the same time. Callers with parallel
//!   access lock around it. A profile can be moved between threads.
//! - **`ddog_prof_Profile_new` takes ownership** of the five table handles it is given. To keep
//!   using a shared table, clone it first and pass the clone.
//! - **Requests, not transport.** With the `pprof` or `otel` feature, a profile is encoded into a
//!   complete HTTP request (`ddog_prof_Request`: method, path, headers and body), for the Datadog
//!   intake or OTLP/HTTP. The library does no networking: the caller sends the request with its own
//!   client and adds its own credentials.
//! - **Out-parameters on failure.** A function that fails leaves each out-parameter holding its
//!   empty value: a null handle, index 0, or a null pointer with length 0. It is written first,
//!   before any other check, so this holds for every failure but an unusable out-pointer itself.
//! - **Indices are checked against the tables they point into.** A location's function and mapping,
//!   a stack's locations, and the functions of `(function, line)` pairs must each be an index the
//!   table handed out, or the call fails with `NotFound` and interns nothing.
//! - **`Busy` is retryable.** A shared table's writers use bounded attempts to take its locks, so
//!   an intern can fail with `Busy` while another thread (or, for a forkable table, process) is
//!   writing. Operations that intern multiple records can leave earlier inserts in place on error,
//!   including `Busy`. A caller that must not wait, such as a sampler, can skip what it was adding
//!   or use an index it interned earlier, such as a placeholder string or function.
//! - **No panics.** Every exported function checks its pointers and returns a
//!   [`status::ddog_prof_Status`]. Allocation is fallible. The functions carry an
//!   `allow(ffi-panic-boundary)` comment because this crate is `no_std`: the check that no panic
//!   path survives optimization is a link test of the built library.

#![no_std]
// The exported names are the C API's, not Rust's.
#![allow(non_camel_case_types)]

extern crate alloc;
#[cfg(test)]
extern crate std;

#[macro_use]
mod args;
pub mod function_table;
pub mod link;
pub mod location_table;
pub mod mapping_table;
pub mod profile;
#[cfg(any(feature = "pprof", feature = "otel"))]
pub mod request;
pub mod stack_table;
pub mod status;
pub mod string_table;
mod table;
pub mod types;

#[cfg(test)]
mod tests;
