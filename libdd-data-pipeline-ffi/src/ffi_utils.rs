// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Helpers shared by the v0.4 ([`crate::tracer`]) and V1 ([`crate::tracer_v1`]) tracer FFI.

use crate::error::{ExporterError, ExporterErrorCode as ErrorCode};
use crate::gen_error;
use libdd_tinybytes::BytesString;
use libdd_types_ffi::CharSlice;
use libdd_types_ffi::slice::{AsBytes, Slice};

pub(crate) type TokioCancellationToken = tokio_util::sync::CancellationToken;

/// Borrows a C slice, rejecting a malformed one with `InvalidArgument`.
#[inline]
pub(crate) fn slice_to_rust_slice<'a, T>(
    s: Slice<'a, T>,
) -> Result<&'a [T], Option<Box<ExporterError>>> {
    s.try_as_slice()
        .map_err(|_| gen_error!(ErrorCode::InvalidArgument))
}

/// Copies a C string, rejecting a malformed slice with `InvalidArgument` and invalid UTF-8 with
/// `InvalidInput`.
#[inline]
pub(crate) fn charslice_to_bytesstring(
    s: CharSlice,
) -> Result<BytesString, Option<Box<ExporterError>>> {
    let bytes = s
        .try_as_bytes()
        .map_err(|_| gen_error!(ErrorCode::InvalidArgument))?;
    BytesString::from_slice(bytes).map_err(|_| gen_error!(ErrorCode::InvalidInput))
}

/// Most entries preallocated from a caller's capacity hint. Real chunk and span counts above this
/// still fit; the `Vec` just grows on push.
const MAX_PREALLOCATED_CAPACITY: usize = 1024;

/// Creates a `Vec` for a caller-supplied capacity hint ("pass 0 if unknown").
///
/// Preallocation is capped at [`MAX_PREALLOCATED_CAPACITY`]: a large hint would otherwise make
/// the allocator abort the host process, because allocation failure is not an unwind that
/// `catch_panic!` can contain. A hint too large to describe any allocation is passed through
/// unchanged, so it still fails with the same capacity-overflow panic, which `catch_panic!`
/// reports as `ErrorCode::Panic`. Keep that path: `examples/ffi/trace_exporter.c`
/// (`test_error_on_panic`) passes `SIZE_MAX` to verify that release artifacts contain panics.
#[inline]
pub(crate) fn vec_with_capacity_hint<T>(hint: usize) -> Vec<T> {
    let capacity = if std::alloc::Layout::array::<T>(hint).is_ok() {
        hint.min(MAX_PREALLOCATED_CAPACITY)
    } else {
        hint
    };
    Vec::with_capacity(capacity)
}
