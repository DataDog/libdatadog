// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! # libdd-agent-policy
//!
//! A stateful, temporal policy engine for AI agents, embedded in
//! libdatadog and fronted (in T2) by two thin localhost proxies: an OpenAI
//! inference proxy and an MCP Streamable-HTTP proxy. Both proxies feed the
//! exact same per-session [`PolicyEngine`](crate::engine::PolicyEngine) so policy can reason across
//! inference turns and tool boundaries ("this session already read customer
//! data, so block `send_email`").
//!
//! The Day-1 scope of this crate is the **functional core**: pure,
//! synchronous, I/O-free, and deterministic under an injected
//! [`Clock`](engine::Clock). Sockets, timers, and file polling live in thin
//! shells added by follow-up tasks (`watcher`, and the `server` / `mcp` /
//! `inference` adapters).
//!
//! ## The lifecycle
//!
//! 1. Compile a [`CompiledBundle`](engine::CompiledBundle) from `.dw` policy source against the
//!    canonical agent schema ([`schema::CANONICAL_ACTION_SCHEMA`] +
//!    [`schema::CANONICAL_EVENT_SCHEMA`]) — usually via
//!    [`PolicyEngine::new`](engine::PolicyEngine::new).
//! 2. Feed it events. Decision events — `ToolCall`, `InferenceRequest`, `ResourceRead` — go through
//!    [`PolicyEngine::evaluate`](engine::PolicyEngine::evaluate) and produce a
//!    [`Verdict`](engine::Verdict) (decision, matched policy ids, proxy outcome under the
//!    configured [`EnforcementMode`](engine::EnforcementMode)). History events — `ToolResult`,
//!    `InferenceResponse` — go through [`PolicyEngine::record`](engine::PolicyEngine::record) and
//!    only feed temporal history.
//! 3. Hot-reload with [`PolicyEngine::reload_policy`](engine::PolicyEngine::reload_policy). It is
//!    atomic and fail-safe (an invalid policy keeps the previous bundle), version-bumping, and
//!    history-preserving (each session lazily rebuilds its Dogwood `Authorizer` by replaying its
//!    bounded ring).
//!
//! ## Guarantees
//!
//! * **Bounded everything** ([`limits`]): sessions, events per session, field sizes, policy size —
//!   LRU + idle-TTL eviction, ring-buffer truncation, UTF-8-boundary field truncation (invariant
//!   I-7).
//! * **Deterministic time**: all timestamps come from the injected [`Clock`](engine::Clock); the
//!   core never reads the wall clock itself.
//! * **No panics on runtime paths**: every fallible step returns a structured [`PolicyError`];
//!   unwraps are forbidden (clippy-denied) outside tests.
//! * **Monitor ≡ block** (invariant I-6): the decision and matched rule ids are identical across
//!   [`EnforcementMode`](crate::engine::EnforcementMode)s; only the
//!   [`Verdict::outcome`](engine::Verdict::outcome) differs.
//! * **Fail-safe reload** (invariant I-3): corrupt, truncated, or schema-invalid policy bytes never
//!   change the active bundle, its version, or any verdict.
//!
//! See `DOGWOOD_NOTES.md` (crate root) for the confirmed Dogwood 1.1.0 API
//! and syntax this engine is built on.

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]
#![deny(missing_docs)]

pub mod demo_policies;
pub mod engine;
pub mod limits;
pub mod providers;
pub mod schema;
pub mod watcher;

use thiserror::Error;

/// Every failure mode of the agent-policy engine, structured (never an
/// opaque string). All errors carry enough detail to act on.
#[derive(Debug, Error)]
pub enum PolicyError {
    /// The policy source exceeded
    /// [`MAX_POLICY_FILE_BYTES`](limits::MAX_POLICY_FILE_BYTES).
    #[error("policy source is {len} bytes, over the {max}-byte limit")]
    PolicyTooLarge {
        /// The actual source size.
        len: usize,
        /// The enforced bound.
        max: usize,
    },
    /// The `.dw` source failed to parse / lower.
    #[error("policy parse error: {detail}")]
    Parse {
        /// Rendered dogwood parse/lowering diagnostics.
        detail: String,
    },
    /// The policy does not validate against the canonical agent schema.
    #[error("policy validation error: {detail}")]
    Validation {
        /// Rendered validation findings.
        detail: String,
    },
    /// The canonical (embedded) schemas themselves failed to build — an
    /// internal invariant breach, not caller input.
    #[error("schema error: {detail}")]
    Schema {
        /// Rendered schema diagnostics.
        detail: String,
    },
    /// An event or mode value is malformed.
    #[error("invalid event: {detail}")]
    InvalidEvent {
        /// What was wrong.
        detail: String,
    },
    /// A session / principal / resource identifier is empty, oversized, or
    /// contains control characters.
    #[error("invalid identifier: {detail}")]
    InvalidIdentifier {
        /// What was wrong.
        detail: String,
    },
    /// A history-only event was passed to
    /// [`PolicyEngine::evaluate`](engine::PolicyEngine::evaluate).
    #[error("`{action}` is a history-only event; use `record`")]
    NotADecisionEvent {
        /// The offending action name.
        action: String,
    },
    /// A decision event was passed to
    /// [`PolicyEngine::record`](engine::PolicyEngine::record).
    #[error("`{action}` is a decision event; use `evaluate`")]
    NotAHistoryEvent {
        /// The offending action name.
        action: String,
    },
    /// A session-store lock was poisoned by a panicking thread. The engine
    /// keeps running under its previous state rather than unwinding.
    #[error("session store lock poisoned")]
    LockPoisoned,
    /// A required configuration value is missing or empty (e.g.
    /// `DD_AGENT_POLICY_FILE` for
    /// [`WatcherConfig::from_env`](crate::watcher::WatcherConfig::from_env)).
    #[error("missing configuration: {detail}")]
    MissingConfig {
        /// What was missing.
        detail: String,
    },
    /// An I/O failure (policy file read, socket, ...).
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// Dogwood evaluation failed in a way that produced no verdict
    /// (fail-closed surfaced as a structured error rather than a silent
    /// guess).
    #[error("evaluation error: {detail}")]
    Evaluation {
        /// What went wrong.
        detail: String,
    },
    /// The policy version counter exhausted u64 — reload refused rather
    /// than wrapping.
    #[error("policy version overflow")]
    VersionOverflow,
    /// A PII scanner pattern (built-in or user-supplied) failed to compile.
    #[error("regex pattern compile error: {detail}")]
    PatternCompile {
        /// The regex crate's rendered error.
        detail: String,
    },
    /// A pattern source exceeded the per-pattern size cap.
    #[error("regex pattern source is {len} bytes, over the {max}-byte limit")]
    PatternTooLarge {
        /// The actual source size.
        len: usize,
        /// The enforced bound.
        max: usize,
    },
    /// More user-supplied PII patterns were registered than allowed.
    #[error("{count} custom patterns given, over the {max}-pattern limit")]
    TooManyPatterns {
        /// The actual pattern count.
        count: usize,
        /// The enforced bound.
        max: usize,
    },
    /// A JSON-RPC / tool-arguments body exceeded
    /// [`MAX_JSON_RPC_BODY_BYTES`](limits::MAX_JSON_RPC_BODY_BYTES).
    #[error("json body is {len} bytes, over the {max}-byte limit")]
    JsonBodyTooLarge {
        /// The actual body size.
        len: usize,
        /// The enforced bound.
        max: usize,
    },
    /// A JSON body failed to parse.
    #[error("invalid json: {detail}")]
    InvalidJson {
        /// The rendered parse error.
        detail: String,
    },
}
