// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! C bindings for [`libdd_profiling_ng::link::Link`].

use libdd_profiling_ng::link::Link;

/// Create a link from u64 parts.
///
/// The 128-bit trace id is passed as its high and low 64 bits. A tracer with
/// 64-bit trace ids passes 0 for `trace_id_high`.
// allow(ffi-panic-boundary): packs three integers into bytes; it cannot panic.
#[unsafe(no_mangle)]
#[must_use]
pub const extern "C" fn ddog_prof_Link_from_parts(
    trace_id_high: u64,
    trace_id_low: u64,
    span_id: u64,
) -> Link {
    Link::from_parts(trace_id_high, trace_id_low, span_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg_attr(
        miri,
        ignore = "safe FFI wrapper over pure bit packing; no unsafe in path"
    )]
    #[test]
    fn link_from_u64s() {
        let link = ddog_prof_Link_from_parts(1, 2, 3);
        assert_eq!(link.trace_id_parts(), (1, 2));
        assert_eq!(link.span_id_u64(), 3);
        assert!(ddog_prof_Link_from_parts(0, 0, 0).is_empty());
    }
}
