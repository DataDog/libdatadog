// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Helpers shared by the Kani proofs of several crates.
//!
//! This file is not a crate: the crates whose proofs use it are published, and a published crate
//! can't depend on an unpublished one, even as a dev-dependency that only Kani uses. Each crate
//! includes it at its root instead, only under Kani:
//!
//! ```ignore
//! #[cfg(kani)]
//! #[path = "../../tools/kani/helpers.rs"]
//! mod kani_helpers;
//! ```
//!
//! Normal builds skip the module, so the file isn't needed outside this repository: `cargo package`
//! leaves it out and the packaged crate still builds. It uses only `core` and `kani`, so `no_std`
//! crates can include it.

use core::hash::{Hash, Hasher};

/// Ends a `#[kani::should_panic]` proof. On its own, `should_panic` passes as soon as *some* path
/// panics: a path that returns normally is not a failure. Reaching this is a failure that is not a
/// panic (undefined behavior), so the proof passes only if *every* path that is not excluded by a
/// `kani::assume` panics before getting here.
/// Checked with Kani 0.68.0: removing the panicking call makes the proof fail with "encountered
/// failures other than panics".
pub(crate) fn unreachable_unless_panicked() -> ! {
    // SAFETY: deliberately unsound; only reached when the proof fails.
    unsafe { core::hint::unreachable_unchecked() }
}

/// What was written to a `Hasher`, `bytes[..len]`, to compare hashes without computing them
/// (SipHash on symbolic data would be slow). Writing more than `CAPACITY` bytes panics.
#[derive(Debug)]
pub(crate) struct HashRecorder<const CAPACITY: usize> {
    bytes: [u8; CAPACITY],
    len: usize,
}

impl<const CAPACITY: usize> HashRecorder<CAPACITY> {
    /// What `value.hash` writes.
    pub(crate) fn hash_of<V: Hash + ?Sized>(value: &V) -> Self {
        let mut recorder = Self {
            bytes: [0; CAPACITY],
            len: 0,
        };
        value.hash(&mut recorder);
        recorder
    }
}

/// Compares only what was written, not the whole buffer, which is cheaper for CBMC.
impl<const CAPACITY: usize> PartialEq for HashRecorder<CAPACITY> {
    fn eq(&self, other: &Self) -> bool {
        self.bytes[..self.len] == other.bytes[..other.len]
    }
}

impl<const CAPACITY: usize> Hasher for HashRecorder<CAPACITY> {
    fn write(&mut self, bytes: &[u8]) {
        self.bytes[self.len..self.len + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
    }

    fn finish(&self) -> u64 {
        0
    }
}

/// Any string of up to two chars of any widths, encoded in `buf[..len]`, as `(buf, len)`; the
/// bytes after `len` are unspecified. Building UTF-8 from symbolic chars is much faster for CBMC
/// than assuming `from_utf8` on symbolic bytes. Doesn't compile if `N` can't hold two 4-byte chars.
pub(crate) fn any_utf8<const N: usize>() -> ([u8; N], usize) {
    // Not `assert!`: Kani 0.68.0 replaces it with a check that const evaluation ignores.
    const {
        if N < 2 * 4 {
            panic!("any_utf8 needs room for two 4-byte chars")
        }
    };
    let (first, second): (char, char) = (kani::any(), kani::any());
    let mut buf = [0; N];
    let first_len = first.encode_utf8(&mut buf).len();
    let second_len = second.encode_utf8(&mut buf[first_len..]).len();
    // Keep zero, one or both chars.
    let len = match kani::any_where(|chars: &u8| *chars <= 2) {
        0 => 0,
        1 => first_len,
        _ => first_len + second_len,
    };
    (buf, len)
}
