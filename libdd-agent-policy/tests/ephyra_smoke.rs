// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Ephyra wiring smoke test: one tiny property proving the dev-dependency
//! works and the ingest-time bound (invariant I-7's field half) holds for
//! arbitrary strings.

use ephyra::{Config, check, classify, gens};

use libdd_agent_policy::schema::truncate_utf8;

#[test]
fn truncated_fields_stay_within_the_bound_and_are_a_utf8_prefix() {
    let config = Config::default().tests(500).name("truncation_bound");
    let strings = gens::string_len(gens::char(), 0..=300);
    let report = check(&config, strings, |s: String| {
        classify(s.is_ascii(), "ascii");
        classify(s.len() > 64, "long");
        const MAX_FIELD_BYTES: usize = 64;
        let truncated = truncate_utf8(&s, MAX_FIELD_BYTES);
        truncated.len() <= MAX_FIELD_BYTES
            && s.starts_with(truncated)
            // A string that already fits must pass through untouched.
            && (s.len() > MAX_FIELD_BYTES || truncated.len() == s.len())
    });
    report.assert_passed();
}
