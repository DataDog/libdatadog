// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Local built-in information providers: PII/regex scanning, bounded JSON
//! field extraction, and `ToolResult` enrichment.
//!
//! Day-1 scope is **local only** (no network, no remote AI Guard): every
//! computation here is a pure, bounded function over text the proxy already
//! captured. The pieces are:
//!
//! * [`PiiScanner`] — a compiled-once regex set over the built-in PII categories (email, US SSN,
//!   credit card with a Luhn check, phone, AWS access key id, `sk-`-style API keys, IPv4), plus
//!   optional user-supplied patterns. [`PiiScanner::scan`] never scans more than
//!   [`MAX_PII_SCAN_BYTES`] and reports whether the input was truncated.
//! * [`extract_field`] / [`flatten_primitives`] / [`extract_common_tool_args`] — iterative (no
//!   recursion) JSON field extraction bounded by [`MAX_JSON_FIELD_DEPTH`] and
//!   [`MAX_JSON_NODES_VISITED`], with every emitted string truncated to [`MAX_FIELD_BYTES`] on
//!   UTF-8 character boundaries.
//! * [`enrich_tool_result`] — fills a `ToolResult` event's `contains_pii`, `output_approved`, and
//!   `target_id` from the tool's raw output and arguments, using the schema types without changing
//!   their shape.
//!
//! All heuristics here are exactly that — heuristics — and are documented
//! per category; none of them is a compliance-grade PII detector.

use std::collections::BTreeMap;
use std::collections::VecDeque;

use regex::Regex;
use regex::RegexBuilder;
use serde_json::Value;

use crate::PolicyError;
use crate::limits::MAX_FIELD_BYTES;
use crate::limits::MAX_IDENTIFIER_BYTES;
use crate::limits::MAX_JSON_FIELD_DEPTH;
use crate::limits::MAX_JSON_NODES_VISITED;
use crate::limits::MAX_JSON_RPC_BODY_BYTES;
use crate::limits::MAX_PII_SCAN_BYTES;
use crate::schema::AgentEvent;
use crate::schema::truncate_utf8;

// ---------------------------------------------------------------------------
// PII scanner
// ---------------------------------------------------------------------------

/// Maximum size of one pattern's source text (built-in or user-supplied).
const MAX_PATTERN_SOURCE_BYTES: usize = 8 * 1024;

/// Maximum compiled-program size of one pattern, in bytes (the regex crate's
/// own default is the same order of magnitude; made explicit here so the
/// bound is deliberate rather than inherited).
const MAX_COMPILED_PATTERN_BYTES: usize = 10 * 1024 * 1024;

/// Maximum number of user-supplied custom patterns per scanner.
const MAX_CUSTOM_PATTERNS: usize = 32;

/// Maximum number of flattened argument entries retained in [`ToolArgs`].
const MAX_TOOL_ARG_ENTRIES: usize = 64;

/// One local information provider: a named, bounded, pure computation over
/// captured text.
///
/// The built-ins (regex matching, PII heuristics, JSON field extraction)
/// live behind this seam; the engine core stays independent of it. Remote
/// providers (e.g. Datadog AI Guard) are out of Day-1 scope.
pub trait InformationProvider: Send + Sync {
    /// The provider id referenced by `.dw` guardrail declarations.
    fn id(&self) -> &str;

    /// Evaluate the provider over `input`, honoring
    /// [`MAX_PII_SCAN_BYTES`] and every
    /// other bound from [`crate::limits`]. Errors are structured, never
    /// panics.
    fn evaluate(&self, input: &str) -> Result<Value, PolicyError>;
}

/// The provider id of the built-in PII scan.
pub const PII_SCAN_PROVIDER_ID: &str = "pii_scan";

/// One built-in PII category. The set is exhaustive on purpose: findings
/// count per category and callers match on it without a catch-all arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PiiCategory {
    /// Email addresses (heuristic local-part@domain form).
    Email,
    /// US Social Security Numbers, dashed form only (`123-45-6789`).
    UsSsn,
    /// Credit card numbers (13–19 digits, optionally grouped); every
    /// candidate additionally passes a Luhn checksum.
    CreditCard,
    /// North American phone numbers with separators (`(555) 123-4567`,
    /// `+1 555.123.4567`).
    Phone,
    /// AWS access key ids (`AKIA`/`ASIA`/`ABIA`/`ACCA`/`A3T…`, 20 chars).
    AwsAccessKeyId,
    /// Generic `sk-`-style API keys (e.g. OpenAI `sk-…`, `sk-proj-…`).
    ApiKey,
    /// IPv4 addresses; candidates additionally require every octet ≤ 255.
    Ipv4,
}

impl PiiCategory {
    /// Every category, in canonical order.
    pub const ALL: [PiiCategory; 7] = [
        PiiCategory::Email,
        PiiCategory::UsSsn,
        PiiCategory::CreditCard,
        PiiCategory::Phone,
        PiiCategory::AwsAccessKeyId,
        PiiCategory::ApiKey,
        PiiCategory::Ipv4,
    ];

    /// The number of built-in categories.
    pub const COUNT: usize = Self::ALL.len();

    /// The stable name of this category (used as a JSON key and in logs).
    pub fn as_str(self) -> &'static str {
        match self {
            PiiCategory::Email => "email",
            PiiCategory::UsSsn => "us_ssn",
            PiiCategory::CreditCard => "credit_card",
            PiiCategory::Phone => "phone",
            PiiCategory::AwsAccessKeyId => "aws_access_key_id",
            PiiCategory::ApiKey => "api_key",
            PiiCategory::Ipv4 => "ipv4",
        }
    }

    /// The index of this category in [`PiiCategory::ALL`].
    fn ordinal(self) -> usize {
        match self {
            PiiCategory::Email => 0,
            PiiCategory::UsSsn => 1,
            PiiCategory::CreditCard => 2,
            PiiCategory::Phone => 3,
            PiiCategory::AwsAccessKeyId => 4,
            PiiCategory::ApiKey => 5,
            PiiCategory::Ipv4 => 6,
        }
    }
}

/// The built-in patterns, compiled once per scanner. Each is a deliberately
/// conservative heuristic; anything looser produced constant false
/// positives on ordinary English text during testing.
const BUILTIN_PATTERNS: &[(PiiCategory, &str)] = &[
    (
        PiiCategory::Email,
        r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}",
    ),
    (PiiCategory::UsSsn, r"\b\d{3}-\d{2}-\d{4}\b"),
    (
        PiiCategory::CreditCard,
        r"\b(?:\d{4}[ -]){3}\d{1,7}\b|\b\d{13,19}\b",
    ),
    (
        PiiCategory::Phone,
        r"\+?1[ .-]?\(?\d{3}\)?[ .-]\d{3}[ .-]\d{4}|\(?\d{3}\)?[ .-]\d{3}[ .-]\d{4}\b",
    ),
    (
        PiiCategory::AwsAccessKeyId,
        // Both forms are exactly 20 characters: AKIA|ASIA|ABIA|ACCA + 16,
        // A3T + 17.
        r"\bA(?:KIA|SIA|BIA|CCA)[A-Z0-9]{16}\b|\bA3T[A-Z0-9]{17}\b",
    ),
    (
        PiiCategory::ApiKey,
        r"\bsk-(?:proj-|ant-)?[A-Za-z0-9_-]{16,}\b",
    ),
    (PiiCategory::Ipv4, r"\b(?:\d{1,3}\.){3}\d{1,3}\b"),
];

/// The result of one [`PiiScanner::scan`] pass.
///
/// Counts are per category (and per custom pattern name); the aggregate
/// [`PiiFindings::total`] is the saturating sum of all of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiiFindings {
    /// One counter per built-in category, indexed by
    /// [`PiiCategory::ordinal`].
    counts: [u32; PiiCategory::COUNT],
    /// Counters for user-supplied patterns, keyed by pattern name.
    custom_counts: BTreeMap<String, u32>,
    /// How many bytes of the input were actually scanned.
    scanned_bytes: usize,
    /// Whether the input exceeded the scan bound and was truncated (the
    /// tail past [`MAX_PII_SCAN_BYTES`]
    /// is not scanned).
    truncated: bool,
}

impl PiiFindings {
    /// Whether any built-in category or custom pattern matched.
    pub fn contains_pii(&self) -> bool {
        self.total() > 0
    }

    /// The saturating sum of every category and custom counter.
    pub fn total(&self) -> u32 {
        let mut total: u32 = 0;
        for count in self.counts {
            total = total.saturating_add(count);
        }
        for count in self.custom_counts.values() {
            total = total.saturating_add(*count);
        }
        total
    }

    /// The number of matches for one built-in category.
    pub fn category_count(&self, category: PiiCategory) -> u32 {
        self.counts[category.ordinal()]
    }

    /// Every built-in category with its match count.
    pub fn categories(&self) -> impl Iterator<Item = (PiiCategory, u32)> + '_ {
        PiiCategory::ALL
            .into_iter()
            .map(|c| (c, self.counts[c.ordinal()]))
    }

    /// The number of matches for one custom pattern (0 when absent).
    pub fn custom_count(&self, name: &str) -> u32 {
        self.custom_counts.get(name).copied().unwrap_or(0)
    }

    /// Every custom pattern that matched, with its match count.
    pub fn custom_counts(&self) -> impl Iterator<Item = (&str, u32)> + '_ {
        self.custom_counts
            .iter()
            .map(|(name, count)| (name.as_str(), *count))
    }

    /// How many bytes of the scanned text were examined.
    pub fn scanned_bytes(&self) -> usize {
        self.scanned_bytes
    }

    /// Whether the input was longer than the scan bound and the tail was
    /// left unscanned.
    pub fn truncated(&self) -> bool {
        self.truncated
    }
}

/// A compiled-once PII regex scanner over the built-in categories, plus any
/// user-supplied custom patterns.
///
/// Construction is fallible (regex compilation can fail); scanning never
/// fails and never panics: it scans at most
/// [`MAX_PII_SCAN_BYTES`] of the input
/// (on a UTF-8 character boundary) and reports the truncation.
///
/// All matches are non-overlapping; every count saturates rather than
/// overflowing.
#[derive(Debug)]
pub struct PiiScanner {
    builtins: Vec<(PiiCategory, Regex)>,
    customs: Vec<(String, Regex)>,
}

impl PiiScanner {
    /// A scanner over the built-in categories only.
    pub fn new() -> Result<Self, PolicyError> {
        let builtins = BUILTIN_PATTERNS
            .iter()
            .map(|(category, pattern)| Ok((*category, compile_pattern(pattern)?)))
            .collect::<Result<Vec<_>, PolicyError>>()?;
        Ok(Self {
            builtins,
            customs: Vec::new(),
        })
    }

    /// A scanner over the built-in categories plus user-supplied patterns,
    /// given as `(name, regex source)` pairs.
    ///
    /// Pattern names are validated like identifiers (non-empty, at most
    /// [`MAX_IDENTIFIER_BYTES`], no
    /// control characters — they are echoed into finding keys and JSON).
    /// Each pattern source is capped at `8 KiB` and its compiled program
    /// at `10 MiB`; at most 32 custom patterns are accepted. Duplicate
    /// names accumulate into the same counter.
    pub fn with_patterns(patterns: &[(&str, &str)]) -> Result<Self, PolicyError> {
        let mut scanner = Self::new()?;
        if patterns.len() > MAX_CUSTOM_PATTERNS {
            return Err(PolicyError::TooManyPatterns {
                count: patterns.len(),
                max: MAX_CUSTOM_PATTERNS,
            });
        }
        for (name, pattern) in patterns {
            validate_pattern_name(name)?;
            scanner
                .customs
                .push((name.to_string(), compile_pattern(pattern)?));
        }
        Ok(scanner)
    }

    /// Scan `text` for every built-in category and custom pattern.
    ///
    /// Only the first [`MAX_PII_SCAN_BYTES`]
    /// bytes (on a UTF-8 character boundary) are scanned; the finding
    /// reports both the scanned length and whether a tail was left out.
    pub fn scan(&self, text: &str) -> PiiFindings {
        let scanned = truncate_utf8(text, MAX_PII_SCAN_BYTES);
        let truncated = scanned.len() < text.len();
        let mut counts = [0u32; PiiCategory::COUNT];
        for (category, regex) in &self.builtins {
            for matched in regex.find_iter(scanned) {
                let accepted = match category {
                    PiiCategory::CreditCard => luhn_valid(matched.as_str()),
                    PiiCategory::Ipv4 => ipv4_valid(matched.as_str()),
                    PiiCategory::Email
                    | PiiCategory::UsSsn
                    | PiiCategory::Phone
                    | PiiCategory::AwsAccessKeyId
                    | PiiCategory::ApiKey => true,
                };
                if !accepted {
                    continue;
                }
                let index = category.ordinal();
                counts[index] = counts[index].saturating_add(1);
            }
        }
        let mut custom_counts: BTreeMap<String, u32> = BTreeMap::new();
        for (name, regex) in &self.customs {
            let hits = regex.find_iter(scanned).count();
            if hits == 0 {
                continue;
            }
            let hits = u32::try_from(hits).unwrap_or(u32::MAX);
            let counter = custom_counts.entry(name.clone()).or_insert(0);
            *counter = counter.saturating_add(hits);
        }
        PiiFindings {
            counts,
            custom_counts,
            scanned_bytes: scanned.len(),
            truncated,
        }
    }
}

impl InformationProvider for PiiScanner {
    fn id(&self) -> &str {
        PII_SCAN_PROVIDER_ID
    }

    fn evaluate(&self, input: &str) -> Result<Value, PolicyError> {
        let findings = self.scan(input);
        let mut categories = serde_json::Map::new();
        for (category, count) in findings.categories() {
            categories.insert(category.as_str().to_string(), Value::from(count));
        }
        let custom: serde_json::Map<String, Value> = findings
            .custom_counts()
            .map(|(name, count)| (name.to_string(), Value::from(count)))
            .collect();
        Ok(serde_json::json!({
            "contains_pii": findings.contains_pii(),
            "total": findings.total(),
            "categories": Value::Object(categories),
            "custom": Value::Object(custom),
            "scanned_bytes": findings.scanned_bytes(),
            "truncated": findings.truncated(),
        }))
    }
}

/// Compile one pattern under the source- and compiled-size caps.
fn compile_pattern(pattern: &str) -> Result<Regex, PolicyError> {
    if pattern.len() > MAX_PATTERN_SOURCE_BYTES {
        return Err(PolicyError::PatternTooLarge {
            len: pattern.len(),
            max: MAX_PATTERN_SOURCE_BYTES,
        });
    }
    RegexBuilder::new(pattern)
        .size_limit(MAX_COMPILED_PATTERN_BYTES)
        .build()
        .map_err(|err| PolicyError::PatternCompile {
            detail: err.to_string(),
        })
}

/// Validate a custom pattern name (same rules as a schema identifier: the
/// name is echoed into finding keys and JSON output).
fn validate_pattern_name(name: &str) -> Result<(), PolicyError> {
    if name.is_empty() {
        return Err(PolicyError::InvalidIdentifier {
            detail: "pattern name must not be empty".to_string(),
        });
    }
    if name.len() > MAX_IDENTIFIER_BYTES {
        return Err(PolicyError::InvalidIdentifier {
            detail: format!(
                "pattern name is {len} bytes, over the {MAX_IDENTIFIER_BYTES}-byte limit",
                len = name.len()
            ),
        });
    }
    if name.chars().any(char::is_control) {
        return Err(PolicyError::InvalidIdentifier {
            detail: "pattern name must not contain control characters".to_string(),
        });
    }
    Ok(())
}

/// Luhn checksum over the ASCII digits of `candidate`. A credit-card
/// candidate is only counted when the digit run has 13–19 digits and the
/// checksum passes.
fn luhn_valid(candidate: &str) -> bool {
    let mut digit_count: usize = 0;
    let mut sum: u32 = 0;
    let mut double = false;
    // Walk right-to-left over the candidate's digits, doubling every
    // second one per the Luhn algorithm.
    for byte in candidate.bytes().rev() {
        if !byte.is_ascii_digit() {
            continue;
        }
        digit_count = digit_count.saturating_add(1);
        let value = u32::from(byte - b'0');
        let value = if double {
            let doubled = value.saturating_mul(2);
            if doubled > 9 { doubled - 9 } else { doubled }
        } else {
            value
        };
        sum = sum.saturating_add(value);
        double = !double;
    }
    (13..=19).contains(&digit_count) && sum.is_multiple_of(10)
}

/// Octet sanity check for an IPv4 candidate: every dot-separated group is a
/// number in `0..=255` (leading zeros are tolerated).
fn ipv4_valid(candidate: &str) -> bool {
    candidate.split('.').all(|group| {
        if group.is_empty() {
            return false;
        }
        group.bytes().all(|byte| byte.is_ascii_digit())
            && group.parse::<u32>().is_ok_and(|value| value <= 255)
    })
}

// ---------------------------------------------------------------------------
// JSON field extraction
// ---------------------------------------------------------------------------

/// One step of a dot path: an object key or an array index.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PathSegment {
    /// An object key.
    Key(String),
    /// An array index.
    Index(usize),
}

/// Parse a dot path (`a.b[2].c`, `a.2.b`) into segments, rejecting anything
/// malformed and any path deeper than
/// [`MAX_JSON_FIELD_DEPTH`].
///
/// A purely numeric segment is an array index; `key[3]` mixes both on one
/// dot segment. Object keys containing `.`, `[`, or `]` cannot be addressed
/// (documented limitation of the dot-path form).
fn parse_path(path: &str) -> Option<Vec<PathSegment>> {
    // The empty path addresses the root itself.
    if path.is_empty() {
        return Some(Vec::new());
    }
    let mut segments: Vec<PathSegment> = Vec::new();
    for raw in path.split('.') {
        if raw.is_empty() {
            return None;
        }
        let (name, brackets) = match raw.find('[') {
            Some(at) => (&raw[..at], &raw[at..]),
            None => (raw, ""),
        };
        if name.is_empty() {
            // A bracket-only segment must actually start with '['.
            if !brackets.starts_with('[') {
                return None;
            }
        } else if name.bytes().all(|byte| byte.is_ascii_digit()) {
            // A numeric segment is an array index; brackets after one
            // (`2[3]`) are ambiguous and rejected.
            if !brackets.is_empty() {
                return None;
            }
            let index = name.parse::<usize>().ok()?;
            segments.push(PathSegment::Index(index));
            if segments.len() > MAX_JSON_FIELD_DEPTH {
                return None;
            }
            continue;
        } else {
            segments.push(PathSegment::Key(name.to_string()));
        }
        let mut rest = brackets;
        while !rest.is_empty() {
            rest = rest.strip_prefix('[')?;
            let close = rest.find(']')?;
            let index = rest[..close].parse::<usize>().ok()?;
            segments.push(PathSegment::Index(index));
            rest = &rest[close + 1..];
        }
        if segments.len() > MAX_JSON_FIELD_DEPTH {
            return None;
        }
    }
    Some(segments)
}

/// Extract the value at a dot path from an already-parsed JSON value,
/// rendered as a string.
///
/// The walk is iterative (one step per path segment) and bounded: a path
/// may address at most [`MAX_JSON_FIELD_DEPTH`]
/// levels. Returns `None` for a malformed or over-deep path, a missing
/// key/index, or a path that walks through a non-container. A
/// [`Value::String`] is returned verbatim; every other value is rendered as
/// compact JSON. The result is truncated to
/// [`MAX_FIELD_BYTES`] on a UTF-8 character
/// boundary.
pub fn extract_field(json: &Value, path: &str) -> Option<String> {
    let segments = parse_path(path)?;
    let mut current = json;
    let mut visited: usize = 1;
    for segment in &segments {
        if visited >= MAX_JSON_NODES_VISITED {
            return None;
        }
        visited = visited.saturating_add(1);
        current = match segment {
            PathSegment::Key(key) => current.as_object()?.get(key)?,
            PathSegment::Index(index) => current.as_array()?.get(*index)?,
        };
    }
    Some(render_value(current))
}

/// Render one JSON value as a bounded string: strings verbatim, everything
/// else as compact JSON, truncated to
/// [`MAX_FIELD_BYTES`] on a UTF-8 character
/// boundary.
fn render_value(value: &Value) -> String {
    match value {
        Value::String(text) => truncate_utf8(text, MAX_FIELD_BYTES).to_owned(),
        other => truncate_utf8(&other.to_string(), MAX_FIELD_BYTES).to_owned(),
    }
}

/// The internal outcome of a flatten pass: the emitted entries plus the
/// visit budget and truncation bookkeeping. The stats halves exist for the
/// unit tests (they assert the depth/node/entry bounds); the public
/// [`flatten_primitives`] drops them.
#[cfg_attr(not(test), allow(dead_code))]
struct FlattenOutcome {
    /// The `(path, value_string)` pairs, breadth-first.
    entries: Vec<(String, String)>,
    /// How many nodes were enqueued (bounded by
    /// [`MAX_JSON_NODES_VISITED`]).
    visited: usize,
    /// Whether anything was left unvisited: node budget, depth, or entry
    /// cap exhausted.
    truncated: bool,
}

/// Flatten a JSON value into `(path, value_string)` pairs for every
/// primitive leaf, breadth-first, iteratively (an explicit work queue, no
/// recursion).
///
/// Bounds, all enforced inside the flatten implementation:
///
/// * at most [`MAX_JSON_NODES_VISITED`] nodes are ever enqueued (so the queue, and therefore
///   memory, is bounded: every queued path is truncated to [`MAX_FIELD_BYTES`]);
/// * containers nested deeper than [`MAX_JSON_FIELD_DEPTH`] are not expanded;
/// * at most `max_entries` pairs are emitted; the first primitive found beyond that stops the
///   traversal;
/// * every emitted path and value is truncated to [`MAX_FIELD_BYTES`] on UTF-8 character
///   boundaries.
///
/// Paths use `a.b[2].c` form (object keys dotted, array indices bracketed);
/// a bare root primitive has the empty path. Traversal order is
/// deterministic for a given input text: breadth-first, object keys in
/// document order (this build graph compiles serde_json with its
/// `preserve_order` feature enabled transitively via cedar-policy-core,
/// so `Map` preserves insertion order rather than sorting keys).
pub fn flatten_primitives(json: &Value, max_entries: usize) -> Vec<(String, String)> {
    flatten_inner(json, max_entries).entries
}

fn flatten_inner(root: &Value, max_entries: usize) -> FlattenOutcome {
    let mut entries: Vec<(String, String)> = Vec::new();
    let mut queue: VecDeque<(String, usize, &Value)> = VecDeque::new();
    let mut visited: usize = 0;
    let mut truncated = false;
    enqueue(
        &mut queue,
        &mut visited,
        &mut truncated,
        String::new(),
        0,
        root,
    );
    while let Some((path, depth, node)) = queue.pop_front() {
        match node {
            Value::Array(items) => {
                let child_depth = depth.saturating_add(1);
                if child_depth > MAX_JSON_FIELD_DEPTH {
                    truncated = true;
                    continue;
                }
                for (index, item) in items.iter().enumerate() {
                    let child = format!("{path}[{index}]");
                    if !enqueue(
                        &mut queue,
                        &mut visited,
                        &mut truncated,
                        child,
                        child_depth,
                        item,
                    ) {
                        break;
                    }
                }
            }
            Value::Object(map) => {
                let child_depth = depth.saturating_add(1);
                if child_depth > MAX_JSON_FIELD_DEPTH {
                    truncated = true;
                    continue;
                }
                for (key, item) in map {
                    let child = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    if !enqueue(
                        &mut queue,
                        &mut visited,
                        &mut truncated,
                        child,
                        child_depth,
                        item,
                    ) {
                        break;
                    }
                }
            }
            primitive => {
                if entries.len() >= max_entries {
                    truncated = true;
                    break;
                }
                entries.push((
                    truncate_utf8(&path, MAX_FIELD_BYTES).to_owned(),
                    render_value(primitive),
                ));
            }
        }
    }
    FlattenOutcome {
        entries,
        visited,
        truncated,
    }
}

/// Enqueue one node under the node-visit budget. Returns `false` (and
/// marks truncation) when the budget is exhausted.
fn enqueue<'a>(
    queue: &mut VecDeque<(String, usize, &'a Value)>,
    visited: &mut usize,
    truncated: &mut bool,
    path: String,
    depth: usize,
    node: &'a Value,
) -> bool {
    if *visited >= MAX_JSON_NODES_VISITED {
        *truncated = true;
        return false;
    }
    *visited = visited.saturating_add(1);
    let bounded_path = truncate_utf8(&path, MAX_FIELD_BYTES).to_owned();
    queue.push_back((bounded_path, depth, node));
    true
}

/// The common argument keys the proxy layer extracts from a tool-call
/// `arguments` JSON body, plus the bounded flattened view of that body.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolArgs {
    /// The target object id the call acts on (empty when absent).
    pub target_id: String,
    /// The outbound recipient, if any (empty when absent).
    pub recipient: String,
    /// The bounded flattened `(path, value)` view of the whole body (at
    /// most 64 entries, values truncated to
    /// [`MAX_FIELD_BYTES`]).
    pub entries: Vec<(String, String)>,
}

/// Extract the common tool-call arguments from a raw `arguments` JSON body.
///
/// `target_id` is the first of the keys `target_id`, `targetId`, `id`;
/// `recipient` the first of `recipient`, `to`, `email` (searched
/// breadth-first, so nesting under e.g. `input` is found too). Both keys
/// are matched on the object segment the flattened path ends with.
///
/// Failures are deliberately non-fatal metadata misses: a body that is not
/// JSON, or that exceeds
/// [`MAX_JSON_RPC_BODY_BYTES`],
/// yields an all-empty [`ToolArgs`] — the policy decision on the body
/// itself is made elsewhere (see [`parse_json_body`] for the enforcing
/// entry point).
pub fn extract_common_tool_args(arguments_json: &str) -> ToolArgs {
    if arguments_json.len() > MAX_JSON_RPC_BODY_BYTES {
        return ToolArgs::default();
    }
    let Ok(value) = serde_json::from_str::<Value>(arguments_json) else {
        return ToolArgs::default();
    };
    let entries = flatten_primitives(&value, MAX_TOOL_ARG_ENTRIES);
    let target_id = entry_by_keys(&entries, &["target_id", "targetId", "id"]);
    let recipient = entry_by_keys(&entries, &["recipient", "to", "email"]);
    ToolArgs {
        target_id,
        recipient,
        entries,
    }
}

/// The first flattened value whose path ends with one of `keys`.
fn entry_by_keys(entries: &[(String, String)], keys: &[&str]) -> String {
    for key in keys {
        for (path, value) in entries {
            if last_path_segment(path) == *key {
                return value.clone();
            }
        }
    }
    String::new()
}

/// The object key a flattened path ends with (empty when the path ends on
/// an array element or is the root).
fn last_path_segment(path: &str) -> &str {
    path.rsplit(['.', '[']).next().unwrap_or("")
}

/// Parse a JSON body under the
/// [`MAX_JSON_RPC_BODY_BYTES`]
/// cap: an oversized body is rejected with
/// [`PolicyError::JsonBodyTooLarge`], a malformed one with
/// [`PolicyError::InvalidJson`].
pub fn parse_json_body(body: &str) -> Result<Value, PolicyError> {
    if body.len() > MAX_JSON_RPC_BODY_BYTES {
        return Err(PolicyError::JsonBodyTooLarge {
            len: body.len(),
            max: MAX_JSON_RPC_BODY_BYTES,
        });
    }
    serde_json::from_str(body).map_err(|err| PolicyError::InvalidJson {
        detail: err.to_string(),
    })
}

/// Parse a JSON body (size-capped, see [`parse_json_body`]) and flatten it
/// into bounded `(path, value)` pairs (see [`flatten_primitives`]).
pub fn flatten_json_body(
    body: &str,
    max_entries: usize,
) -> Result<Vec<(String, String)>, PolicyError> {
    let value = parse_json_body(body)?;
    Ok(flatten_primitives(&value, max_entries))
}

// ---------------------------------------------------------------------------
// ToolResult enrichment
// ---------------------------------------------------------------------------

/// Interpret a tool's raw output text: whether it is a JSON object carrying
/// an explicit approval (`{"approved": true}` or `{"approved": "true"}`),
/// and a target id echoed in `target_id` / `id` when present.
fn tool_output_flags(output_text: &str) -> (bool, String) {
    if output_text.len() > MAX_JSON_RPC_BODY_BYTES {
        return (false, String::new());
    }
    let Ok(value) = serde_json::from_str::<Value>(output_text) else {
        return (false, String::new());
    };
    let approved = match value.as_object().and_then(|object| object.get("approved")) {
        Some(Value::Bool(approved)) => *approved,
        Some(Value::String(approved)) => approved == "true",
        _ => false,
    };
    let target_id = extract_field(&value, "target_id")
        .or_else(|| extract_field(&value, "id"))
        .unwrap_or_default();
    (approved, target_id)
}

/// Build an enriched [`AgentEvent::ToolResult`] from a tool call's raw
/// pieces, integrating with the schema types without changing their shape.
///
/// * `contains_pii` — a local [`PiiScanner::scan`] over `output_text`;
/// * `output_approved` — `true` when the output parses as a JSON object carrying an explicit
///   approval;
/// * `target_id` — taken from `arguments_json` (via [`extract_common_tool_args`]), falling back to
///   a `target_id`/`id` key in the output body.
///
/// `output_text` is passed through untruncated; the engine truncates every
/// stored field at ingest.
pub fn enrich_tool_result(
    source: &str,
    mcp_server: &str,
    tool_name: &str,
    arguments_json: &str,
    output_text: &str,
    is_error: bool,
    scanner: &PiiScanner,
) -> AgentEvent {
    let args = extract_common_tool_args(arguments_json);
    let findings = scanner.scan(output_text);
    let (approved, output_target) = tool_output_flags(output_text);
    let target_id = if args.target_id.is_empty() {
        output_target
    } else {
        args.target_id
    };
    AgentEvent::ToolResult {
        source: source.to_string(),
        mcp_server: mcp_server.to_string(),
        tool_name: tool_name.to_string(),
        is_error,
        contains_pii: findings.contains_pii(),
        output_text: output_text.to_string(),
        target_id,
        output_approved: approved,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scanner() -> PiiScanner {
        PiiScanner::new().expect("built-in patterns compile")
    }

    fn findings_for(text: &str) -> PiiFindings {
        scanner().scan(text)
    }

    #[test]
    fn detects_every_builtin_category() {
        let text = concat!(
            "contact alice@example.com or bob.smith+tag@sub.example.co about ",
            "ssn 123-45-6789, card 4111 1111 1111 1111, ",
            "phone +1 (555) 123-4567, key AKIAIOSFODNN7EXAMPLE, ",
            "token sk-abc123def456ghi789jkl, host 192.168.0.1"
        );
        let findings = findings_for(text);
        assert!(findings.contains_pii());
        assert_eq!(findings.category_count(PiiCategory::Email), 2);
        assert_eq!(findings.category_count(PiiCategory::UsSsn), 1);
        assert_eq!(findings.category_count(PiiCategory::CreditCard), 1);
        assert_eq!(findings.category_count(PiiCategory::Phone), 1);
        assert_eq!(findings.category_count(PiiCategory::AwsAccessKeyId), 1);
        assert_eq!(findings.category_count(PiiCategory::ApiKey), 1);
        assert_eq!(findings.category_count(PiiCategory::Ipv4), 1);
        assert_eq!(findings.total(), 8);
        assert!(!findings.truncated());
        assert_eq!(findings.scanned_bytes(), text.len());
        // Every category is surfaced through the iterator.
        assert_eq!(findings.categories().count(), PiiCategory::COUNT);
    }

    #[test]
    fn rejects_non_luhn_cards_and_invalid_octets() {
        // 16 digits that fail the Luhn checksum.
        let findings = findings_for("1234567812345678");
        assert_eq!(findings.category_count(PiiCategory::CreditCard), 0);
        assert!(!findings.contains_pii());
        // A Luhn-valid ungrouped number counts.
        assert_eq!(
            findings_for("4111111111111111").category_count(PiiCategory::CreditCard),
            1
        );
        // Valid Luhn but invalid octets: not an IPv4 address.
        assert_eq!(
            findings_for("999.999.999.999").category_count(PiiCategory::Ipv4),
            0
        );
        assert_eq!(
            findings_for("10.0.0.254").category_count(PiiCategory::Ipv4),
            1
        );
        // Ordinary text produces nothing.
        assert!(!findings_for("the quick brown fox, 2024-01-02, ref #42").contains_pii());
    }

    #[test]
    fn scan_is_byte_bounded_and_utf8_safe() {
        // A body past the cap is truncated on a character boundary and the
        // tail is not scanned.
        let tail = " alice@example.com";
        let text = format!("{}{tail}", "x".repeat(MAX_PII_SCAN_BYTES));
        let findings = findings_for(&text);
        assert!(findings.truncated());
        assert_eq!(findings.scanned_bytes(), MAX_PII_SCAN_BYTES);
        assert!(!findings.contains_pii());

        // Multi-byte fill: the cut lands between characters.
        let multibyte = "日".repeat(MAX_PII_SCAN_BYTES / 3 + 10);
        let findings = findings_for(&multibyte);
        assert!(findings.truncated());
        assert_eq!(findings.scanned_bytes() % "日".len(), 0);
        assert!(findings.scanned_bytes() < MAX_PII_SCAN_BYTES);
    }

    #[test]
    fn custom_patterns_count_and_are_validated() {
        let custom = PiiScanner::with_patterns(&[("employee_id", r"EMP-\d{4}")])
            .expect("custom pattern compiles");
        let findings = custom.scan("ids: EMP-0042 and EMP-1337, nothing else");
        assert_eq!(findings.custom_count("employee_id"), 2);
        assert_eq!(findings.total(), 2);
        assert!(findings.contains_pii());
        assert_eq!(findings.custom_counts().count(), 1);

        // Duplicate names accumulate into the same counter.
        let dup = PiiScanner::with_patterns(&[
            ("employee_id", r"EMP-\d{4}"),
            ("employee_id", r"X-\d{2}"),
        ])
        .expect("patterns compile");
        assert_eq!(dup.scan("EMP-0042 X-77").custom_count("employee_id"), 2);

        // A custom pattern on top of the built-ins.
        assert!(custom.scan("alice@example.com").contains_pii());

        // Invalid patterns are rejected, never guessed at.
        assert!(matches!(
            PiiScanner::with_patterns(&[("bad", r"(")]),
            Err(PolicyError::PatternCompile { .. })
        ));
        let oversize = format!("a{}", "b".repeat(MAX_PATTERN_SOURCE_BYTES));
        assert!(matches!(
            PiiScanner::with_patterns(&[("big", oversize.as_str())]),
            Err(PolicyError::PatternTooLarge { .. })
        ));
        for bad_name in [
            "",
            "\u{0}bad",
            "n\u{7}".repeat(MAX_IDENTIFIER_BYTES).as_str(),
        ] {
            assert!(matches!(
                PiiScanner::with_patterns(&[(bad_name, r"x")]),
                Err(PolicyError::InvalidIdentifier { .. })
            ));
        }
        let too_many: Vec<(&str, &str)> = (0..=MAX_CUSTOM_PATTERNS)
            .map(|_| ("n", "x"))
            .collect::<Vec<_>>();
        let too_many: Vec<(&str, &str)> = too_many.iter().map(|(n, p)| (*n, *p)).collect();
        assert!(matches!(
            PiiScanner::with_patterns(&too_many),
            Err(PolicyError::TooManyPatterns { .. })
        ));
    }

    #[test]
    fn information_provider_evaluate_reports_findings() {
        let provider = &scanner() as &dyn InformationProvider;
        assert_eq!(provider.id(), "pii_scan");
        let value = provider
            .evaluate("reach alice@example.com or EMP-0042")
            .expect("evaluate never fails");
        let object = value.as_object().expect("evaluate returns an object");
        assert_eq!(object.get("contains_pii"), Some(&Value::Bool(true)));
        assert_eq!(object.get("total"), Some(&Value::from(1u32)));
        assert_eq!(
            object.get("categories").and_then(|c| c.get("email")),
            Some(&Value::from(1u32))
        );
        assert_eq!(
            object.get("custom"),
            Some(&Value::Object(serde_json::Map::new()))
        );
    }

    #[test]
    fn extract_field_walks_dot_paths() {
        let json: Value =
            serde_json::from_str(r#"{"a": {"b": [{"c": "deep"}, 7], "flag": true}, "s": "plain"}"#)
                .expect("valid json");
        assert_eq!(extract_field(&json, "s"), Some("plain".to_string()));
        assert_eq!(extract_field(&json, "a.b[0].c"), Some("deep".to_string()));
        // Numeric segments are array indices.
        assert_eq!(extract_field(&json, "a.b.1"), Some("7".to_string()));
        assert_eq!(extract_field(&json, "a.flag"), Some("true".to_string()));
        // Containers render as compact JSON, truncated to the field cap.
        assert_eq!(
            extract_field(&json, "a"),
            Some(r#"{"b":[{"c":"deep"},7],"flag":true}"#.to_string())
        );
        // Missing keys / indices / wrong types.
        assert_eq!(extract_field(&json, "a.z"), None);
        assert_eq!(extract_field(&json, "a.b[2]"), None);
        assert_eq!(extract_field(&json, "s.x"), None);
        assert_eq!(extract_field(&json, "a.b.c"), None);
        // Malformed and over-deep paths.
        for bad in ["a..b", "a[", "a[x]", "a[0]x", "[[", "a.b[0]b", "."] {
            assert_eq!(extract_field(&json, bad), None, "path {bad:?}");
        }
        let deep_path = vec!["k"; MAX_JSON_FIELD_DEPTH + 1].join(".");
        assert_eq!(extract_field(&json, &deep_path), None);
        let max_path = vec!["k"; MAX_JSON_FIELD_DEPTH].join(".");
        // Present but unresolvable is still a *resolved* None: the path is
        // parseable, the key is missing.
        assert_eq!(extract_field(&json, &max_path), None);

        // Values are truncated to the field cap.
        let long = Value::String("é".repeat(MAX_FIELD_BYTES)); // 2 bytes/char
        let long_json = serde_json::json!({ "s": long });
        let extracted = extract_field(&long_json, "s").expect("present");
        assert!(extracted.len() <= MAX_FIELD_BYTES);
        assert!(extracted.len().is_multiple_of("é".len()));

        // The root renders and the empty path addresses it.
        assert_eq!(
            extract_field(&json, ""),
            Some(r#"{"a":{"b":[{"c":"deep"},7],"flag":true},"s":"plain"}"#.to_string())
        );
    }

    #[test]
    fn flatten_is_breadth_first_and_bounded() {
        let json: Value =
            serde_json::from_str(r#"{"top": {"leaf": 1}, "arr": [10, {"x": "y"}], "p": "s"}"#)
                .expect("valid json");
        let entries = flatten_primitives(&json, 16);
        // Breadth-first: the depth-1 primitive precedes every depth-2 leaf.
        assert_eq!(entries[0], ("p".to_string(), "s".to_string()));
        // All four leaves are present exactly once (the sibling order
        // follows serde_json's Map iteration, document order in this graph).
        let mut paths: Vec<&str> = entries.iter().map(|(path, _)| path.as_str()).collect();
        paths.sort_unstable();
        assert_eq!(paths, ["arr[0]", "arr[1].x", "p", "top.leaf"]);
        // Every flattened path resolves back to the same value.
        for (path, value) in &entries {
            assert_eq!(
                extract_field(&json, path),
                Some(value.clone()),
                "path {path}"
            );
        }

        // The entry cap stops the traversal.
        let capped = flatten_primitives(&json, 2);
        assert_eq!(capped.len(), 2);
        assert_eq!(capped[0].0, "p");
        assert_eq!(capped[1].0, "top.leaf");

        // A huge value is truncated on a character boundary.
        let wide = serde_json::json!({ "s": "日".repeat(MAX_FIELD_BYTES) });
        let entries = flatten_primitives(&wide, 8);
        assert_eq!(entries.len(), 1);
        assert!(entries[0].1.len() <= MAX_FIELD_BYTES);
        assert!(entries[0].1.len().is_multiple_of("日".len()));

        // A bare root primitive flattens with the empty path.
        assert_eq!(
            flatten_primitives(&Value::from(7), 8),
            vec![(String::new(), "7".to_string())]
        );
    }

    #[test]
    fn flatten_respects_depth_and_node_budgets() {
        // A nesting chain: N wrappers put the leaf at depth N. Containers
        // past MAX_JSON_FIELD_DEPTH are not expanded (and the outcome
        // records truncation), so a chain one level deeper than the limit
        // emits nothing.
        let wrap = |levels: usize| {
            let mut deep = Value::from("leaf");
            for _ in 0..levels {
                deep = serde_json::json!({ "k": deep });
            }
            deep
        };
        // Exactly at the limit: the leaf is emitted with a 32-segment path.
        let at_limit = wrap(MAX_JSON_FIELD_DEPTH);
        let outcome = flatten_inner(&at_limit, MAX_TOOL_ARG_ENTRIES);
        assert!(!outcome.truncated);
        assert_eq!(outcome.entries.len(), 1);
        let (path, value) = &outcome.entries[0];
        assert_eq!(value, "leaf");
        assert_eq!(path.split('k').count() - 1, MAX_JSON_FIELD_DEPTH);
        assert_eq!(extract_field(&at_limit, path), Some(value.clone()));

        // One level deeper: nothing is emitted, the outcome records why.
        let too_deep = wrap(MAX_JSON_FIELD_DEPTH + 1);
        let outcome = flatten_inner(&too_deep, MAX_TOOL_ARG_ENTRIES);
        assert!(outcome.truncated);
        assert!(outcome.entries.is_empty());
        assert!(outcome.visited <= MAX_JSON_NODES_VISITED);

        // A far deeper chain is bounded the same way (no recursion, so no
        // stack growth either).
        let far_too_deep = wrap(MAX_JSON_FIELD_DEPTH + 8);
        let outcome = flatten_inner(&far_too_deep, MAX_TOOL_ARG_ENTRIES);
        assert!(outcome.truncated);
        assert!(outcome.entries.is_empty());
        assert!(outcome.visited <= MAX_JSON_NODES_VISITED);

        // A node count past MAX_JSON_NODES_VISITED: the traversal stops at
        // the budget, never visiting or enqueuing more.
        let wide = Value::Array((0..70_000).map(Value::from).collect::<Vec<_>>());
        let outcome = flatten_inner(&wide, 70_000);
        assert!(outcome.truncated);
        assert_eq!(outcome.visited, MAX_JSON_NODES_VISITED);
        assert_eq!(outcome.entries.len(), MAX_JSON_NODES_VISITED - 1);
    }

    #[test]
    fn extract_common_tool_args_pulls_known_keys() {
        let args = extract_common_tool_args(
            r#"{"target_id": "42", "to": "alice@example.com", "note": "hi"}"#,
        );
        assert_eq!(args.target_id, "42");
        assert_eq!(args.recipient, "alice@example.com");
        assert!(args.entries.len() >= 3);

        // Nested under `input`, with alternative key spellings.
        let nested =
            extract_common_tool_args(r#"{"input": {"id": 99, "recipient": "bob@corp.example"}}"#);
        assert_eq!(nested.target_id, "99");
        assert_eq!(nested.recipient, "bob@corp.example");

        // Malformed JSON and oversize bodies miss, they do not fail.
        assert_eq!(extract_common_tool_args("not json"), ToolArgs::default());
        let oversize = " ".repeat(MAX_JSON_RPC_BODY_BYTES + 1);
        assert_eq!(extract_common_tool_args(&oversize), ToolArgs::default());
        // An empty body is the default.
        assert_eq!(extract_common_tool_args(""), ToolArgs::default());
    }

    #[test]
    fn parse_json_body_enforces_the_size_and_parse_bounds() {
        let ok = parse_json_body(r#"{"a": 1}"#).expect("parses");
        assert_eq!(ok["a"], Value::from(1));
        assert!(matches!(
            parse_json_body("{"),
            Err(PolicyError::InvalidJson { .. })
        ));
        let oversize = " ".repeat(MAX_JSON_RPC_BODY_BYTES + 1);
        assert!(matches!(
            parse_json_body(&oversize),
            Err(PolicyError::JsonBodyTooLarge { len, max }) if len == oversize.len() && max == MAX_JSON_RPC_BODY_BYTES
        ));
        let entries = flatten_json_body(r#"{"x": "y"}"#, 8).expect("flattens");
        assert_eq!(entries, vec![("x".to_string(), "y".to_string())]);
    }

    #[test]
    fn tool_output_flags_parse_approvals_and_targets() {
        let (approved, target) = tool_output_flags(r#"{"approved": true}"#);
        assert!(approved);
        assert_eq!(target, "");
        let (approved, target) = tool_output_flags(r#"{"approved": "true", "target_id": "1041"}"#);
        assert!(approved);
        assert_eq!(target, "1041");
        // An explicit rejection and non-JSON output.
        assert!(!tool_output_flags(r#"{"approved": false}"#).0);
        assert!(!tool_output_flags("Approval granted!").0);
        assert_eq!(tool_output_flags("Approval granted!").1, "");
    }

    #[test]
    fn enrich_tool_result_fills_the_history_fields() {
        let scanner = scanner();
        // A sensitive read: PII in the output, target from the arguments.
        let event = enrich_tool_result(
            "mcp",
            "internal-data-mcp",
            "read_customer_db",
            r#"{"target_id": "42"}"#,
            "customer alice@example.com, balance 1234",
            false,
            &scanner,
        );
        match &event {
            AgentEvent::ToolResult {
                source,
                mcp_server,
                tool_name,
                is_error,
                contains_pii,
                output_text,
                target_id,
                output_approved,
            } => {
                assert_eq!(source, "mcp");
                assert_eq!(mcp_server, "internal-data-mcp");
                assert_eq!(tool_name, "read_customer_db");
                assert!(!is_error);
                assert!(contains_pii);
                assert_eq!(output_text, "customer alice@example.com, balance 1234");
                assert_eq!(target_id, "42");
                assert!(!output_approved);
            }
            other => panic!("expected a ToolResult event, got {other:?}"),
        }
        // The enriched event is a history event the engine accepts.
        assert!(!event.is_decision());

        // An approval result: approval from the output, target echoed by
        // the tool when the arguments say nothing.
        let approval = enrich_tool_result(
            "mcp",
            "actions-mcp",
            "approve_action",
            "{}",
            r#"{"approved": true, "target_id": "77"}"#,
            false,
            &scanner,
        );
        match &approval {
            AgentEvent::ToolResult {
                contains_pii,
                target_id,
                output_approved,
                ..
            } => {
                assert!(!contains_pii);
                assert_eq!(target_id, "77");
                assert!(output_approved);
            }
            other => panic!("expected a ToolResult event, got {other:?}"),
        }
    }
}
