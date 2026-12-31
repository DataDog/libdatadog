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
