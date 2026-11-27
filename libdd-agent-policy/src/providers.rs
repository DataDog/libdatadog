// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Local built-in information providers (regex/PII heuristics, JSON field
//! extraction) for `.dw` `guardrail { ... }` clauses.
//!
//! This module is the seam T2 fills in. The engine core (`engine.rs`) is
//! provider-free: it only feeds events to Dogwood's `Authorizer`, which
//! resolves provider invocations itself. Providers matter to the proxy
//! shell and to the `ToolResult` history events whose `contains_pii` flag a
//! local PII scan computes.
//!
//! The eventual shape (T2): a registry of providers, each keyed by the id a
//! policy's provider declarations use, computing its value from event
//! fields with hard bounds from [`crate::limits`]
//! ([`MAX_PII_SCAN_BYTES`](crate::limits::MAX_PII_SCAN_BYTES),
//! [`MAX_JSON_NODES_VISITED`](crate::limits::MAX_JSON_NODES_VISITED), ...).

/// One local information provider: a named, bounded, pure computation over
/// captured text.
///
/// T2 implements the built-ins (regex matching, PII heuristics, JSON field
/// extraction) behind this seam; the signature is intentionally minimal so
/// the engine core stays independent of it.
pub trait InformationProvider: Send + Sync {
    /// The provider id referenced by `.dw` guardrail declarations.
    fn id(&self) -> &str;

    /// Evaluate the provider over `input`, honoring
    /// [`MAX_PII_SCAN_BYTES`](crate::limits::MAX_PII_SCAN_BYTES) and every
    /// other bound from [`crate::limits`]. Errors are structured, never
    /// panics.
    fn evaluate(&self, input: &str) -> Result<serde_json::Value, crate::PolicyError>;
}
