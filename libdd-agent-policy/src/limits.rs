// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Central TigerStyle hard bounds for the agent-policy engine.
//!
//! Every queue, buffer, scan, and store in this crate enforces one of the
//! limits declared here; nothing grows without a cap. Units are part of the
//! constant names so call sites cannot mix them up. Values are chosen to be
//! generous for a single-process demo agent while keeping worst-case memory
//! (sessions x events x fields) strictly bounded (invariant I-7).

/// Maximum number of concurrently tracked agent sessions in the
/// [`SessionStore`](crate::engine::PolicyEngine). Above this, the
/// least-recently-active session is evicted (LRU).
pub const MAX_SESSIONS: usize = 1024;

/// Maximum number of events retained per session history ring. When full,
/// the oldest event is dropped (the ring never grows past this).
pub const MAX_EVENTS_PER_SESSION: usize = 512;

/// Maximum accepted size of a policy file / policy source, in bytes.
/// Sources above this are rejected with
/// [`PolicyError::PolicyTooLarge`](crate::PolicyError::PolicyTooLarge).
pub const MAX_POLICY_FILE_BYTES: usize = 256 * 1024;

/// Maximum accepted JSON-RPC request body size, in bytes.
pub const MAX_JSON_RPC_BODY_BYTES: usize = 1024 * 1024;

/// Maximum accepted size of a single SSE frame (including the trailing
/// newline), in bytes.
pub const MAX_SSE_FRAME_BYTES: usize = 64 * 1024;

/// Maximum number of SSE frames processed per poll tick before the poll
/// yields, bounding CPU per watcher wake-up.
pub const MAX_SSE_FRAMES_PER_POLL: usize = 1024;

/// Maximum size of a single captured string field stored in session
/// history, in bytes. Larger values are truncated on UTF-8 character
/// boundaries (never mid-character) at ingest.
pub const MAX_FIELD_BYTES: usize = 16 * 1024;

/// Maximum accepted JSON nesting depth when flattening tool arguments.
pub const MAX_JSON_FIELD_DEPTH: usize = 32;

/// Maximum number of JSON nodes visited when flattening tool arguments;
/// guards against combinatorial expansion of adversarial payloads.
pub const MAX_JSON_NODES_VISITED: usize = 65_536;

/// Maximum size of a session / server / principal identifier, in bytes.
pub const MAX_IDENTIFIER_BYTES: usize = 256;

/// Idle time after which a session is evicted from the store, in
/// milliseconds (30 minutes).
pub const SESSION_IDLE_TTL_MS: u64 = 30 * 60 * 1000;

/// Policy file poll interval for the file watcher, in milliseconds.
pub const WATCHER_POLL_INTERVAL_MS: u64 = 250;

/// Maximum number of bytes scanned by local PII heuristics per field.
pub const MAX_PII_SCAN_BYTES: usize = 64 * 1024;

/// Maximum size of one PII pattern's source text (built-in or
/// user-supplied).
pub const MAX_PATTERN_SOURCE_BYTES: usize = 8 * 1024;

/// Maximum compiled-program size of one PII pattern, in bytes (the regex
/// crate's own default is the same order of magnitude; made explicit here so
/// the bound is deliberate rather than inherited).
pub const MAX_COMPILED_PATTERN_BYTES: usize = 10 * 1024 * 1024;

/// Maximum number of user-supplied custom PII patterns per scanner.
pub const MAX_CUSTOM_PATTERNS: usize = 32;

/// Maximum number of flattened tool-argument entries retained in
/// [`ToolArgs`](crate::providers::ToolArgs).
pub const MAX_TOOL_ARG_ENTRIES: usize = 64;

// Compile-time sanity checks: a silent typo in one of the constants above
// would otherwise only surface as a runtime surprise. These run at every
// compile of this crate.
const _: () = assert!(MAX_SESSIONS > 0, "MAX_SESSIONS must be positive");
const _: () = assert!(
    MAX_EVENTS_PER_SESSION > 0,
    "MAX_EVENTS_PER_SESSION must be positive"
);
const _: () = assert!(
    MAX_POLICY_FILE_BYTES >= MAX_FIELD_BYTES,
    "a policy file must be able to hold at least one maximal field"
);
const _: () = assert!(
    MAX_JSON_RPC_BODY_BYTES >= MAX_SSE_FRAME_BYTES,
    "a JSON-RPC body must be able to hold at least one maximal SSE frame"
);
const _: () = assert!(
    MAX_SSE_FRAME_BYTES >= MAX_FIELD_BYTES,
    "an SSE frame must be able to hold at least one maximal field"
);
const _: () = assert!(
    MAX_FIELD_BYTES > 0 && MAX_FIELD_BYTES.is_multiple_of(4),
    "MAX_FIELD_BYTES should be a positive multiple of a UTF-8 char bound"
);
const _: () = assert!(
    MAX_JSON_FIELD_DEPTH > 0,
    "MAX_JSON_FIELD_DEPTH must be positive"
);
const _: () = assert!(
    MAX_JSON_NODES_VISITED >= MAX_JSON_FIELD_DEPTH,
    "a JSON tree at max depth must be visitable within the node budget"
);
const _: () = assert!(
    MAX_IDENTIFIER_BYTES > 0 && MAX_IDENTIFIER_BYTES <= MAX_FIELD_BYTES,
    "identifiers must fit within a single stored field"
);
const _: () = assert!(
    SESSION_IDLE_TTL_MS > 0,
    "SESSION_IDLE_TTL_MS must be positive"
);
const _: () = assert!(
    WATCHER_POLL_INTERVAL_MS > 0,
    "WATCHER_POLL_INTERVAL_MS must be positive"
);
const _: () = assert!(
    MAX_PII_SCAN_BYTES > 0,
    "MAX_PII_SCAN_BYTES must be positive"
);
const _: () = assert!(
    MAX_PATTERN_SOURCE_BYTES > 0,
    "MAX_PATTERN_SOURCE_BYTES must be positive"
);
const _: () = assert!(
    MAX_COMPILED_PATTERN_BYTES >= MAX_PATTERN_SOURCE_BYTES,
    "a compiled pattern program must be allowed to dwarf its source"
);
const _: () = assert!(
    MAX_CUSTOM_PATTERNS > 0,
    "MAX_CUSTOM_PATTERNS must be positive"
);
const _: () = assert!(
    MAX_TOOL_ARG_ENTRIES > 0,
    "MAX_TOOL_ARG_ENTRIES must be positive"
);

#[cfg(test)]
mod tests {
    use super::*;

    /// The limits form a coherent worst-case memory envelope: the full
    /// session store at capacity is bounded by sessions x events x fields.
    #[test]
    fn worst_case_history_is_bounded() {
        // 1024 sessions * 512 events * ~16 KiB of captured fields is the
        // absolute ceiling of the history store; the multiplication must not
        // overflow usize on any supported platform.
        let per_session = MAX_EVENTS_PER_SESSION.saturating_mul(MAX_FIELD_BYTES);
        let total = MAX_SESSIONS.saturating_mul(per_session);
        assert!(total > 0);
        assert!(
            total <= usize::MAX / 2,
            "worst case must not approach overflow"
        );
    }

    #[test]
    fn ttl_outlives_watcher_poll() {
        // Idle eviction must not race the poll loop: a session can never be
        // evicted between two consecutive polls of the same file. Read the
        // consts through the (non-const) test boundary so the check stays a
        // runtime assertion about the shipped values.
        let ttl = SESSION_IDLE_TTL_MS;
        let poll = WATCHER_POLL_INTERVAL_MS;
        assert!(ttl > poll);
    }
}
