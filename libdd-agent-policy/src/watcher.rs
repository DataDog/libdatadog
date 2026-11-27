// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The local policy-file watcher: a thin imperative shell that polls
//! `DD_AGENT_POLICY_FILE` every [`WATCHER_POLL_INTERVAL_MS`]
//! and hot-reloads the engine's [`CompiledBundle`](crate::engine::CompiledBundle)
//! through [`PolicyEngine::reload_policy`](crate::engine::PolicyEngine::reload_policy).
//!
//! ## Fail-safe by construction (invariant I-3)
//!
//! The watcher never mutates engine state directly. Every observed change
//! goes through [`PolicyEngine::reload_policy`](crate::engine::PolicyEngine::reload_policy),
//! which swaps in a new bundle only after it fully parses, lowers, and
//! validates; corrupt, truncated, oversized, or invalid-UTF-8 bytes keep the
//! previous bundle active and surface the diagnostic in
//! [`PollOutcome::Rejected`].
//!
//! ## Change detection: content hash, not mtime
//!
//! mtime alone is unreliable (coarse filesystem timestamp granularity,
//! editor atomic-rename quirks, restored timestamps), so the authoritative
//! change signal is a SHA-256 of the file *content*: a rewrite with identical
//! content is [`PollOutcome::Unchanged`] even when the mtime moved, and a
//! rewrite with different content is detected even when the mtime did not.
//! mtime cannot gate the read for the same reason, so every poll re-reads
//! the (bounded) file; the observed mtime is kept only for diagnostics.
//!
//! ## Startup contract
//!
//! The **first** successful read establishes the baseline and returns
//! [`PollOutcome::Unchanged`] without reloading: the engine is expected to be
//! constructed from the same policy file (the demo flow reads
//! `DD_AGENT_POLICY_FILE` once at startup — see
//! [`WatcherConfig::from_env`]). Every content change observed *after* that
//! goes through the reload path.
//!
//! ## Sync core, async loop
//!
//! [`PolicyWatcher::poll_once`] is pure synchronous `std::fs` I/O and works
//! without any async runtime. The optional Tokio loop
//! ([`PolicyWatcher::poll_once`] driven in a loop by `PolicyWatcher::run`,
//! behind the `watcher-tokio` feature) drives it on
//! the caller's runtime every `poll_interval_ms`, spawning no threads of its
//! own; its bounded reads (≤
//! [`MAX_POLICY_FILE_BYTES`] + 1) at
//! 4 Hz are deliberately kept on the polling task rather than routed through
//! `spawn_blocking`.

use std::fs::{self, File};
use std::io::Read;
use std::path::PathBuf;
use std::time::SystemTime;

use sha2::{Digest, Sha256};

use crate::PolicyError;
use crate::engine::PolicyEngine;
use crate::limits::{MAX_POLICY_FILE_BYTES, WATCHER_POLL_INTERVAL_MS};
use crate::schema::PolicyVersion;

/// The environment variable pointing at the `.dw` policy file (read only by
/// [`WatcherConfig::from_env`]).
pub const POLICY_FILE_ENV_VAR: &str = "DD_AGENT_POLICY_FILE";

/// The read cap: one byte past
/// [`MAX_POLICY_FILE_BYTES`](crate::limits::MAX_POLICY_FILE_BYTES), so a
/// file that grows between `metadata` and `read` is reported oversized
/// instead of being silently truncated at the cap. `usize as u64` here is
/// lossless on every supported platform (usize is at most 64 bits).
const READ_CAP: u64 = MAX_POLICY_FILE_BYTES as u64 + 1;

/// Watcher tunables.
///
/// The poll interval defaults to
/// [`WATCHER_POLL_INTERVAL_MS`]; the path is the policy file to watch (normally
/// [`POLICY_FILE_ENV_VAR`]).
#[derive(Debug, Clone)]
pub struct WatcherConfig {
    /// The policy file to poll.
    pub path: PathBuf,
    /// Time between polls, in milliseconds.
    pub poll_interval_ms: u64,
}

impl WatcherConfig {
    /// A config for `path` with the default poll interval.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            poll_interval_ms: WATCHER_POLL_INTERVAL_MS,
        }
    }

    /// Build the config from the process environment: the path comes from
    /// [`POLICY_FILE_ENV_VAR`] (`DD_AGENT_POLICY_FILE`) and the interval
    /// keeps its default.
    ///
    /// This is the only place in the crate that reads an environment
    /// variable, and only when explicitly called. An unset or empty value
    /// is a structured [`PolicyError::MissingConfig`].
    pub fn from_env() -> Result<Self, PolicyError> {
        let raw = std::env::var(POLICY_FILE_ENV_VAR).map_err(|_| PolicyError::MissingConfig {
            detail: format!("{POLICY_FILE_ENV_VAR} is not set"),
        })?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(PolicyError::MissingConfig {
                detail: format!("{POLICY_FILE_ENV_VAR} is empty"),
            });
        }
        Ok(Self::new(trimmed))
    }
}

/// What one [`PolicyWatcher::poll_once`] observed.
#[derive(Debug)]
pub enum PollOutcome {
    /// No content change since the last observation (an identical rewrite
    /// counts, even if the mtime moved), or the very first observation
    /// (baseline; see the module docs).
    Unchanged,
    /// The file changed and the new policy validated: the engine now runs
    /// the returned (bumped) version.
    Reloaded(PolicyVersion),
    /// The file changed but the new policy failed to compile: the engine
    /// keeps running the previous bundle at version `kept`, and `error`
    /// carries the full diagnostic (also logged via `tracing` when the
    /// feature is enabled). The failed content is remembered, so polling
    /// the same invalid file again returns [`PollOutcome::Unchanged`].
    Rejected {
        /// Why the reload was refused.
        error: PolicyError,
        /// The version the engine kept running.
        kept: PolicyVersion,
    },
    /// The file does not exist. The engine keeps running its previous
    /// bundle; a later reappearance with new content reloads normally.
    Missing,
}

/// The last successfully read file state (content hash + observed mtime).
#[derive(Debug)]
struct SeenFile {
    /// SHA-256 of the file content — the authoritative change signal.
    hash: [u8; 32],
    /// Last observed mtime — diagnostics only (logged via `tracing`); it
    /// never gates the read (see the module docs).
    #[cfg_attr(not(feature = "tracing"), allow(dead_code))]
    mtime: SystemTime,
}

/// The policy-file watcher: an imperative shell around the pure
/// [`PolicyEngine`].
///
/// Construct with a [`WatcherConfig`], then drive it either one poll at a
/// time with [`PolicyWatcher::poll_once`] or as a Tokio loop with
/// `PolicyWatcher::run` (`watcher-tokio` feature). The watcher spawns no
/// threads and reads no environment variables outside
/// [`WatcherConfig::from_env`].
#[derive(Debug)]
pub struct PolicyWatcher {
    config: WatcherConfig,
    /// The last file content that was successfully read and hashed. `None`
    /// until the first successful read (the baseline poll).
    last_seen: Option<SeenFile>,
}

impl PolicyWatcher {
    /// A watcher for `config`.
    pub fn new(config: WatcherConfig) -> Self {
        Self {
            config,
            last_seen: None,
        }
    }

    /// The watcher's configuration.
    pub fn config(&self) -> &WatcherConfig {
        &self.config
    }

    /// Poll the policy file once and reload the engine if (and only if) the
    /// content changed and validates.
    ///
    /// Fail-safe: on any rejected content (parse, validation, size,
    /// invalid UTF-8) the engine keeps its previous bundle and the
    /// diagnostic is returned in [`PollOutcome::Rejected`] — never
    /// discarded. A missing file is [`PollOutcome::Missing`], also keeping
    /// the previous bundle. Only poll-level I/O failures (unreadable file,
    /// ...) surface as `Err`, and they change nothing either.
    pub fn poll_once(&mut self, engine: &PolicyEngine) -> Result<PollOutcome, PolicyError> {
        // Stat first: a missing file is a normal outcome, not an error, and
        // an oversized stat avoids even opening the file.
        let meta = match fs::metadata(&self.config.path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                #[cfg(feature = "tracing")]
                tracing::debug!(
                    path = %self.config.path.display(),
                    "policy file missing; keeping previous bundle"
                );
                return Ok(PollOutcome::Missing);
            }
            Err(e) => return Err(PolicyError::Io(e)),
        };
        // Saturating conversion: on a 32-bit platform a >4 GiB stat
        // saturates to `usize::MAX`, still far over the cap, so the
        // rejection below stays correct.
        let file_len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
        if file_len > MAX_POLICY_FILE_BYTES {
            #[cfg(feature = "tracing")]
            tracing::warn!(
                path = %self.config.path.display(),
                len = file_len,
                max = MAX_POLICY_FILE_BYTES,
                "policy file is oversized; keeping previous bundle"
            );
            // No baseline is recorded (the content was not read), so the
            // next poll of the same oversized file reports Rejected again.
            return Ok(PollOutcome::Rejected {
                error: PolicyError::PolicyTooLarge {
                    len: file_len,
                    max: MAX_POLICY_FILE_BYTES,
                },
                kept: engine.active_version(),
            });
        }
        // Informational only (never gates the read); platforms without a
        // usable mtime saturate to the epoch.
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);

        // Bounded read: `take` caps the read at the limit + 1 byte, so a
        // file that grew between stat and read is caught below instead of
        // being silently truncated.
        let file = File::open(&self.config.path).map_err(PolicyError::Io)?;
        let mut reader = file.take(READ_CAP);
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).map_err(PolicyError::Io)?;
        if bytes.len() > MAX_POLICY_FILE_BYTES {
            #[cfg(feature = "tracing")]
            tracing::warn!(
                path = %self.config.path.display(),
                len = bytes.len(),
                max = MAX_POLICY_FILE_BYTES,
                "policy file grew past the size limit mid-read; keeping previous bundle"
            );
            return Ok(PollOutcome::Rejected {
                error: PolicyError::PolicyTooLarge {
                    len: bytes.len(),
                    max: MAX_POLICY_FILE_BYTES,
                },
                kept: engine.active_version(),
            });
        }

        // The content hash is the authoritative change signal (mtime is not;
        // see the module docs).
        let hash: [u8; 32] = Sha256::digest(&bytes).into();
        if self
            .last_seen
            .as_ref()
            .is_some_and(|seen| seen.hash == hash)
        {
            #[cfg(feature = "tracing")]
            tracing::trace!(
                path = %self.config.path.display(),
                mtime = ?self.last_seen.as_ref().map(|seen| seen.mtime),
                "policy file content unchanged"
            );
            return Ok(PollOutcome::Unchanged);
        }

        // The first successful read establishes the baseline without
        // reloading: the engine is expected to have been constructed from
        // this same file (see the module docs).
        if self.last_seen.is_none() {
            self.last_seen = Some(SeenFile { hash, mtime });
            #[cfg(feature = "tracing")]
            tracing::debug!(
                path = %self.config.path.display(),
                "policy file baseline established; no reload on first observation"
            );
            return Ok(PollOutcome::Unchanged);
        }

        // Decode; invalid UTF-8 is a parse rejection (and is remembered, so
        // the same bytes do not re-reject on every poll).
        let src = match String::from_utf8(bytes) {
            Ok(src) => src,
            Err(error) => {
                self.last_seen = Some(SeenFile { hash, mtime });
                let error = PolicyError::Parse {
                    detail: format!("policy file is not valid UTF-8: {error}"),
                };
                #[cfg(feature = "tracing")]
                tracing::warn!(
                    path = %self.config.path.display(),
                    error = %error,
                    "policy reload rejected; keeping previous bundle"
                );
                return Ok(PollOutcome::Rejected {
                    error,
                    kept: engine.active_version(),
                });
            }
        };

        // The only state mutation of the engine: the atomic, fail-safe
        // reload. On error the previous bundle stays active.
        match engine.reload_policy(&src) {
            Ok(version) => {
                self.last_seen = Some(SeenFile { hash, mtime });
                #[cfg(feature = "tracing")]
                tracing::info!(
                    path = %self.config.path.display(),
                    version = %version,
                    mtime = ?mtime,
                    "policy file reloaded"
                );
                Ok(PollOutcome::Reloaded(version))
            }
            Err(error) => {
                let kept = engine.active_version();
                // Remember the rejected content so the next poll of the same
                // bytes is Unchanged (debounce); fixing the file reloads.
                self.last_seen = Some(SeenFile { hash, mtime });
                #[cfg(feature = "tracing")]
                tracing::warn!(
                    path = %self.config.path.display(),
                    error = %error,
                    kept_version = %kept,
                    mtime = ?mtime,
                    "policy reload rejected; keeping previous bundle"
                );
                Ok(PollOutcome::Rejected { error, kept })
            }
        }
    }

    /// Run the poll loop on the caller's Tokio runtime until `shutdown`
    /// completes, polling every
    /// [`WatcherConfig::poll_interval_ms`](WatcherConfig::poll_interval_ms).
    ///
    /// This is the async shell only (requires the `watcher-tokio` feature);
    /// the poll logic is the synchronous [`PolicyWatcher::poll_once`]. The
    /// loop never aborts on a bad poll: rejections and missing files keep
    /// the previous bundle (logged via `tracing`) and the loop retries at
    /// the next interval. No threads are spawned; the first poll happens
    /// immediately (it establishes the baseline), then one per interval.
    #[cfg(feature = "watcher-tokio")]
    pub async fn run(
        mut self,
        engine: std::sync::Arc<PolicyEngine>,
        shutdown: impl std::future::Future<Output = ()>,
    ) {
        let interval = std::time::Duration::from_millis(self.config.poll_interval_ms);
        let mut shutdown = std::pin::pin!(shutdown);
        loop {
            if let Err(error) = self.poll_once(&engine) {
                // Outcomes (Rejected / Missing) are already logged inside
                // poll_once; this is the poll-level I/O failure path.
                tracing::warn!(
                    path = %self.config.path.display(),
                    error = %error,
                    "policy file poll failed; keeping previous bundle and retrying next interval"
                );
            }
            tokio::select! {
                _ = &mut shutdown => return,
                _ = tokio::time::sleep(interval) => {}
            }
        }
    }
}
