// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The local policy-file watcher: polls `DD_AGENT_POLICY_FILE` every
//! [`WATCHER_POLL_INTERVAL_MS`](crate::limits::WATCHER_POLL_INTERVAL_MS),
//! hashing the content, and hot-reloads the engine's
//! [`CompiledBundle`](crate::engine::CompiledBundle) through
//! [`PolicyEngine::reload_policy`](crate::engine::PolicyEngine::reload_policy).
//!
//! This module is the seam T3 fills in. The design (doc 5.4) keeps the
//! watcher a thin imperative shell around the pure engine: a poll task
//! compares a content hash (mtime checks alone are unreliable across
//! editors and filesystems), and on change either swaps in a newly
//! validated bundle or keeps the previous one (fail-safe reload). The
//! watcher never mutates session state directly — the engine's reload path
//! replays session history itself.
//!
//! Enable the `watcher-tokio` feature for the Tokio-based async poll loop.

// Placeholder for the T3 file watcher.
//
// The engine-side contract it will drive is exactly
// `PolicyEngine::reload_policy`: invalid content keeps the previous bundle
// active, valid content bumps the version and replays session history.
/// Placeholder for the T3 policy-file watcher (filled in by T3).
#[derive(Debug)]
pub struct PolicyWatcher;
