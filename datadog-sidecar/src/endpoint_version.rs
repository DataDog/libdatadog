// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The tag of the endpoint version of this build's sidecar.
//!
//! A client selects its sidecar by the endpoint version in the names of the sidecar's IPC
//! endpoints, so sidecars of different endpoint versions run side by side for one user. The tag
//! is a short hash of the endpoint version, which the names of the other resources that each of
//! these sidecars needs for its own carry, so that a sidecar does not replace the resources of
//! another one.

/// The base64url alphabet that the tag is spelled in.
const TAG_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// The number of characters of the tag, kept small as macOS limits shared memory names to 31
/// bytes.
const TAG_LEN: usize = 4;

/// The characters of the tag, computed at compile time: a process forked while another thread
/// initializes a lazily computed tag would wait forever for that thread, which the fork did not
/// copy.
const TAG_BYTES: [u8; TAG_LEN] = compute_tag(crate::sidecar_endpoint_version!());

/// The tag of the endpoint version of this build's sidecar.
// The match is evaluated at compile time, so the panic can only fail the build.
#[allow(clippy::panic)]
const TAG: &str = match std::str::from_utf8(&TAG_BYTES) {
    Ok(tag) => tag,
    Err(_) => panic!("the endpoint version tag is not UTF-8"),
};

/// Returns the tag of the endpoint version of this build's sidecar.
pub(crate) fn tag() -> &'static str {
    TAG
}

/// Hashes `endpoint_version` with 64-bit FNV-1a into a tag of base64url characters.
const fn compute_tag(endpoint_version: &str) -> [u8; TAG_LEN] {
    const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0100_0000_01b3;
    let bytes = endpoint_version.as_bytes();
    let mut hash = FNV_OFFSET_BASIS;
    let mut index = 0;
    while index < bytes.len() {
        // A lossless widening: `u64::from` cannot be called in a const fn.
        hash = (hash ^ bytes[index] as u64).wrapping_mul(FNV_PRIME);
        index += 1;
    }
    let mut tag = [0; TAG_LEN];
    let mut index = 0;
    while index < TAG_LEN {
        // A lossless conversion: the 6-bit group is below the alphabet's length of 64.
        tag[index] = TAG_ALPHABET[((hash >> (6 * index)) & 0x3f) as usize];
        index += 1;
    }
    tag
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg_attr(miri, ignore = "pure tag derivation; no unsafe in path")]
    #[test]
    fn different_endpoint_versions_get_different_tags() {
        let tag = compute_tag("2.1.1+pl2");
        assert_ne!(tag, compute_tag("2.1.1+pl3"));
        assert_ne!(tag, compute_tag("2.1.2+pl2"));
    }
}
