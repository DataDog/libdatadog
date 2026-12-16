// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The writer lock between processes.
//!
//! A table shared with other processes needs one, beside the table's thread
//! lock. No table here is shared, so every table gets a lock that always
//! succeeds.

/// Why the process lock could not be taken.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(dead_code, reason = "a lock that always succeeds never fails")]
pub enum LockError {
    /// Another process holds it.
    Busy,
    /// The lock file failed in a way retrying will not fix.
    Failed,
}

pub struct ProcessLock;

impl ProcessLock {
    /// A lock for a table no other process uses: it always succeeds.
    pub const fn none() -> Self {
        Self
    }

    #[allow(
        clippy::unused_self,
        clippy::unnecessary_wraps,
        reason = "a lock between processes can fail"
    )]
    pub const fn try_acquire(&self) -> Result<(), LockError> {
        Ok(())
    }

    #[allow(
        clippy::unused_self,
        clippy::unnecessary_wraps,
        reason = "a lock between processes can fail"
    )]
    pub const fn release(&self) -> Result<(), LockError> {
        Ok(())
    }
}
