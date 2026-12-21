// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Privacy operations shared by evaluation traces and `flagevaluation` output.

use sha2::{Digest, Sha256};

/// The targeting key as protected output shows it: `sha256_` plus the lowercase SHA-256 of its
/// UTF-8 bytes. An empty key stays empty.
pub(crate) fn protected_targeting_key(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    format!("sha256_{:x}", Sha256::digest(value.as_bytes()))
}
