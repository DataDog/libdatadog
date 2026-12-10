// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Lowering a [`Profile`](crate::profile::Profile) to pprof or OTLP.
//!
//! Which encoder runs is the caller's choice at runtime, and a caller may run
//! both on the same profile. Each emits only the strings, functions,
//! mappings, locations and stacks its samples use, renumbered densely, so
//! long-lived tables do not bloat any one profile.
//!
//! The profile never merges samples. Each encoder groups them as its format
//! needs, on the thread that encodes, with fallible allocation throughout.
//!
//! Errors are [`Error`]s: [`Error::Full`] when the output would exceed
//! [`EncodeOptions::max_bytes`], [`Error::InvalidInput`] for options that do
//! not fit the profile, and [`Error::OutOfMemory`]. The profile is unchanged
//! either way.

use crate::collections::alloc::Global;
use crate::collections::index_set::IndexSet;
use crate::error::Error;
use core::hash::Hash;

#[cfg(feature = "otel")]
pub mod otlp;
#[cfg(feature = "pprof")]
pub mod pprof;
mod proto;
#[cfg(test)]
mod tests;

/// A sampling period as a format records it: what is counted between
/// samples (such as `wall-time` in `nanoseconds`), and how much. The caller
/// chooses it; it does not affect any value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Period<'a> {
    /// What is counted between samples, such as `cpu-time`.
    pub name: &'a str,
    /// Its unit, such as `nanoseconds`.
    pub unit: &'a str,
    /// How much is counted between two samples.
    pub value: i64,
}

/// Encoding limits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EncodeOptions {
    /// The largest encoded (uncompressed) profile, in bytes.
    pub max_bytes: usize,
}

impl EncodeOptions {
    /// 20 MiB: the OTLP default.
    pub const DEFAULT_MAX_BYTES: usize = 20 << 20;
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self {
            max_bytes: Self::DEFAULT_MAX_BYTES,
        }
    }
}

/// What produced the profile: known fields, mapped to each format's names
/// (Datadog tags for pprof, semantic-convention attributes for OTLP). Empty
/// strings and a zero process id are omitted.
#[derive(Clone, Copy, Debug, Default)]
pub struct Resource<'a> {
    /// The service's name.
    pub service: &'a str,
    /// The deployment environment, such as `prod`.
    pub env: &'a str,
    /// The service's version.
    pub version: &'a str,
    /// The host's name.
    pub host_name: &'a str,
    /// This process's runtime id.
    pub runtime_id: &'a str,
    /// The language the profiled code is written in.
    pub language: &'a str,
    /// The language runtime's name.
    pub runtime_name: &'a str,
    /// The language runtime's version.
    pub runtime_version: &'a str,
    /// OTLP only (`process.runtime.description`): a longer description of
    /// the runtime, such as its full version string.
    pub runtime_description: &'a str,
    /// The profiler's version.
    pub profiler_version: &'a str,
    /// The container the process runs in, if known.
    pub container_id: &'a str,
    /// OTLP only (`datadog.container.cgroup_inode`, an int): the inode of the
    /// process's cgroup, for when the container id cannot be read (cgroup v2
    /// with a private cgroup namespace). A collector uses it, with
    /// `process.pid`, to find the container. 0 is none.
    pub cgroup_inode: u64,
    /// The process id; 0 for none.
    pub process_id: u32,
    /// Further tags, passed through as-is.
    pub tags: &'a [(&'a str, &'a str)],
}

impl<'a> Resource<'a> {
    /// The known fields as (Datadog tag, OTLP attribute, value).
    pub(crate) const fn fields(&self) -> [(&'static str, &'static str, &'a str); 10] {
        [
            ("service", "service.name", self.service),
            ("env", "deployment.environment.name", self.env),
            ("version", "service.version", self.version),
            ("host", "host.name", self.host_name),
            ("runtime-id", "service.instance.id", self.runtime_id),
            ("language", "telemetry.sdk.language", self.language),
            ("runtime", "process.runtime.name", self.runtime_name),
            (
                "runtime_version",
                "process.runtime.version",
                self.runtime_version,
            ),
            (
                "profiler_version",
                "telemetry.sdk.version",
                self.profiler_version,
            ),
            ("container_id", "container.id", self.container_id),
        ]
    }
}

/// `Error::OutOfMemory`, for `map_err` on allocation failures.
#[allow(clippy::needless_pass_by_value, reason = "the shape `map_err` takes")]
pub(crate) fn oom<T>(_: T) -> Error {
    Error::OutOfMemory
}

/// A string table built while encoding: index 0 is `""`, and each string
/// gets the next index the first time it is used.
pub(crate) struct StringTable<'p> {
    strings: IndexSet<&'p str, Global>,
}

impl<'p> StringTable<'p> {
    pub fn new() -> Result<Self, Error> {
        let mut strings = IndexSet::new_in(Global);
        strings.try_insert("").map_err(oom)?;
        Ok(Self { strings })
    }

    /// The index of `s`, adding it if new.
    pub fn index(&mut self, s: &'p str) -> Result<u64, Error> {
        let index = match self.strings.get_index_of(&s) {
            Some(index) => index,
            None => self.strings.try_insert(s).map_err(oom)?.0,
        };
        u64::try_from(index).map_err(|_| Error::Full)
    }

    pub fn iter(&self) -> impl Iterator<Item = &'p str> + '_ {
        self.strings.iter().copied()
    }
}

/// A dense numbering of `T`s in first-use order, from 0.
pub(crate) struct Numbering<T> {
    seen: IndexSet<T, Global>,
}

impl<T: Eq + Hash> Numbering<T> {
    pub fn new() -> Self {
        Self {
            seen: IndexSet::new_in(Global),
        }
    }

    /// The index of `value` (from 0), adding it if new.
    pub fn index(&mut self, value: T) -> Result<u64, Error> {
        let (index, _) = self.seen.try_insert(value).map_err(oom)?;
        u64::try_from(index).map_err(|_| Error::Full)
    }

    /// The index of `value` plus one, for tables whose entry 0 is reserved.
    pub fn index1(&mut self, value: T) -> Result<u64, Error> {
        self.index(value)?.checked_add(1).ok_or(Error::Full)
    }

    /// The value with `index`.
    #[cfg_attr(not(feature = "otel"), allow(dead_code, reason = "OTLP only"))]
    pub fn get(&self, index: usize) -> Option<&T> {
        self.seen.get_index(index)
    }

    /// The values in index order.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = &T> + '_ {
        self.seen.iter()
    }
}

/// Widens a `usize` index to a protobuf `u64`.
#[cfg(feature = "pprof")]
pub(crate) fn wide(index: usize) -> Result<u64, Error> {
    u64::try_from(index).map_err(|_| Error::Full)
}
