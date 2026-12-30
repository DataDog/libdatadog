// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::BenchBuildHasher;
use crate::constants::pattern::NO_RULE;
use crate::glob_matcher::GlobMatcher;
use crate::rate_sampler::RateSampler;
use crate::sampling_rule_config::SamplingRuleConfig;
use crate::stack_str::StackStr;
use crate::types::{AttributeLike, SpanProperties, TraceIdLike, ValueLike};
use std::collections::HashMap;
use std::fmt::Write as _;

// HTTP status code attribute constants
const HTTP_RESPONSE_STATUS_CODE: &str = "http.response.status_code";
const HTTP_STATUS_CODE: &str = "http.status_code";

fn matcher_from_rule(rule: &str) -> Option<GlobMatcher> {
    (rule != NO_RULE).then(|| GlobMatcher::new(rule))
}

/// Represents a sampling rule with criteria for matching spans
#[derive(Clone, Debug)]
pub struct SamplingRule {
    /// The sample rate to apply when this rule matches (0.0-1.0)
    pub(crate) sample_rate: f64,

    /// Where this rule comes from (customer, dynamic, default)
    pub(crate) provenance: String,

    /// Internal rate sampler used when this rule matches
    rate_sampler: RateSampler,

    /// Glob matchers for pattern matching
    pub(crate) name_matcher: Option<GlobMatcher>,
    pub(crate) service_matcher: Option<GlobMatcher>,
    pub(crate) resource_matcher: Option<GlobMatcher>,
    pub(crate) tag_matchers: HashMap<String, GlobMatcher, BenchBuildHasher>,
}

impl SamplingRule {
    /// Converts a vector of SamplingRuleConfig into SamplingRule objects
    /// Centralizes the conversion logic
    pub fn from_configs(configs: Vec<SamplingRuleConfig>) -> Vec<Self> {
        configs
            .into_iter()
            .map(|config| {
                Self::new(
                    config.sample_rate,
                    config.service,
                    config.name,
                    config.resource,
                    Some(config.tags),
                    Some(config.provenance),
                )
            })
            .collect()
    }

    /// Creates a new sampling rule
    pub fn new(
        sample_rate: f64,
        service: Option<String>,
        name: Option<String>,
        resource: Option<String>,
        tags: Option<HashMap<String, String>>,
        provenance: Option<String>,
    ) -> Self {
        // Create glob matchers for the patterns
        let name_matcher = name.as_deref().and_then(matcher_from_rule);
        let service_matcher = service.as_deref().and_then(matcher_from_rule);
        let resource_matcher = resource.as_deref().and_then(matcher_from_rule);

        // Create matchers for tag values. `tags` is consumed here so no clone is needed.
        let tag_map = tags.unwrap_or_default();
        let mut tag_matchers =
            HashMap::with_capacity_and_hasher(tag_map.len(), BenchBuildHasher::default());
        for (key, value) in tag_map {
            if let Some(matcher) = matcher_from_rule(&value) {
                tag_matchers.insert(key, matcher);
            }
        }

        SamplingRule {
            sample_rate,
            provenance: provenance.unwrap_or_else(|| "default".to_string()),
            rate_sampler: RateSampler::new(sample_rate),
            name_matcher,
            service_matcher,
            resource_matcher,
            tag_matchers,
        }
    }

    /// Checks if this rule matches the given span's attributes and name
    /// The name is derived from the attributes and span kind
    pub(crate) fn matches(&self, span: &impl SpanProperties) -> bool {
        // Get the operation name from the span
        let name = span.operation_name();

        // Check name using glob matcher if specified
        if let Some(ref matcher) = self.name_matcher
            && !matcher.matches(name.as_ref())
        {
            return false;
        }

        // Check service if specified using glob matcher
        if let Some(ref matcher) = self.service_matcher {
            // Get service from the span
            let service = span.service();

            // Match against the service
            if !matcher.matches(&service) {
                return false;
            }
        }

        // Get the resource string for matching
        let resource_str = span.resource();

        // Check resource if specified using glob matcher
        if let Some(ref matcher) = self.resource_matcher {
            // Use the resource from the span
            if !matcher.matches(resource_str.as_ref()) {
                return false;
            }
        }

        Self::tags_match(&self.tag_matchers, span)
    }

    /// Checks if the span's attributes match all the tag matchers, also used by the span sampling
    /// rules
    pub(crate) fn tags_match(
        tag_matchers: &HashMap<String, GlobMatcher, BenchBuildHasher>,
        span: &impl SpanProperties,
    ) -> bool {
        // Check all tags using glob matchers
        for (key, matcher) in tag_matchers {
            let rule_tag_key_str = key.as_str();

            // Special handling for rules defined with "http.status_code" or
            // "http.response.status_code"
            if rule_tag_key_str == HTTP_STATUS_CODE || rule_tag_key_str == HTTP_RESPONSE_STATUS_CODE
            {
                match Self::match_http_status_code_rule(matcher, span) {
                    Some(true) => continue,             // Status code matched
                    Some(false) | None => return false, // Status code didn't match or wasn't found
                }
            } else {
                // Logic for other tags:
                // First, try to match directly with the provided tag key
                let direct_match = span
                    .attributes()
                    .find(|attr| attr.key() == rule_tag_key_str)
                    .and_then(|attr| Self::match_attribute_value(attr.value(), matcher));

                if direct_match.unwrap_or(false) {
                    continue;
                }

                // If no direct match, try to find the corresponding OpenTelemetry attribute that
                // maps to the Datadog tag key This handles cases where the rule key
                // is a Datadog key (e.g., "http.method") and the attribute is an
                // OTel key (e.g., "http.request.method")
                if rule_tag_key_str.starts_with("http.") {
                    let tag_match = span.attributes().any(|attr| {
                        if let Some(alternate_key) = span.get_alternate_key(attr.key())
                            && alternate_key == rule_tag_key_str
                        {
                            return Self::match_attribute_value(attr.value(), matcher)
                                .unwrap_or(false);
                        }
                        false
                    });

                    if !tag_match {
                        return false; // Mapped attribute not found or did not match
                    }
                    // If tag_match is true, loop continues to next rule_tag_key.
                } else {
                    // For non-HTTP attributes, if we don't have a direct match, the rule doesn't
                    // match
                    return false;
                }
            }
        }

        true
    }

    /// Helper method to specifically match a rule against an HTTP status code extracted from
    /// attributes. Returns Some(true) if status code found and matches, Some(false) if found
    /// but not matched, None if not found.
    fn match_http_status_code_rule(
        matcher: &GlobMatcher,
        span: &impl SpanProperties,
    ) -> Option<bool> {
        span.status_code().and_then(|status_code| {
            let status_value = ValueI64(i64::from(status_code));
            Self::match_attribute_value(&status_value, matcher)
        })
    }

    // Helper method to match attribute values considering different value types
    fn match_attribute_value(value: &impl ValueLike, matcher: &GlobMatcher) -> Option<bool> {
        // Floating point values are handled with special rules
        if let Some(float_val) = value.as_float() {
            // A float is treated as an integer iff it has no fractional part *and* it is
            // finite. `fract()` is robust for values outside the i64 range, unlike
            // `(float_val as i64) as f64` which silently saturates / produces garbage.
            let is_integer = float_val.is_finite() && float_val.fract() == 0.0;

            // For non-integer floats, only match if it's a wildcard pattern
            if !is_integer {
                // All '*' pattern returns true, any other pattern returns false
                return Some(matcher.pattern().chars().all(|c| c == '*'));
            }

            // For integer floats, format into a stack buffer to avoid allocating on
            // every matched attribute. Values whose rendering overflows the buffer
            // fall back to the heap.
            let mut buf = [0u8; 24];
            return Some(match integer_to_stack_str(&mut buf, float_val) {
                Some(s) => matcher.matches(s),
                None => matcher.matches(&float_val.to_string()),
            });
        }

        // For non-float values, use normal matching
        value
            .as_str()
            .map(|string_value| matcher.matches(&string_value))
    }

    /// Samples a trace ID using this rule's sample rate
    pub fn sample(&self, trace_id: &impl TraceIdLike) -> bool {
        // Delegate to the internal rate sampler's new sample method
        self.rate_sampler.sample(trace_id)
    }
}

/// Represents a priority for sampling rules.
///
/// TODO: this enum is currently only exercised by tests and `From<&str>`. It will become
/// actively used once Remote Configuration drives `SamplingRule::provenance` (which today
/// is a `String`). The `dead_code` allow can go away once that wiring lands.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum RuleProvenance {
    Customer = 0,
    Dynamic = 1,
    Default = 2,
}

impl From<&str> for RuleProvenance {
    fn from(s: &str) -> Self {
        match s {
            "customer" => RuleProvenance::Customer,
            "dynamic" => RuleProvenance::Dynamic,
            _ => RuleProvenance::Default,
        }
    }
}

/// Formats an integral `f64` via `Display` into a stack buffer, matching the
/// output of `to_string()`. Returns `None` when the rendered form doesn't fit
/// (integral values beyond ~1e23), so the caller can fall back to the heap.
fn integer_to_stack_str(buf: &mut [u8; 24], float_val: f64) -> Option<&str> {
    let mut s = StackStr::new(buf);
    write!(s, "{float_val}").ok()?;
    Some(s.into_str())
}

/// Helper struct for representing i64 values as ValueLike
struct ValueI64(i64);

impl ValueLike for ValueI64 {
    fn as_float(&self) -> Option<f64> {
        Some(self.0 as f64)
    }

    fn as_str(&self) -> Option<std::borrow::Cow<'_, str>> {
        Some(std::borrow::Cow::Owned(self.0.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sampling_rule_config::SamplingRuleConfig;
    use std::borrow::Cow;

    #[cfg_attr(miri, ignore = "pure rule matching logic; no unsafe in crate")]
    #[test]
    fn integer_to_stack_str_formats_and_falls_back() {
        let mut buf = [0u8; 24];
        assert_eq!(integer_to_stack_str(&mut buf, 200.0), Some("200"));
        assert_eq!(integer_to_stack_str(&mut buf, -4.0), Some("-4"));
        assert_eq!(integer_to_stack_str(&mut buf, 0.0), Some("0"));
        // 1e30 renders as 31 characters and overflows the 24-byte buffer.
        assert_eq!(integer_to_stack_str(&mut buf, 1e30), None);
    }

    // Minimal SpanProperties impl for unit testing sampling_rule logic.
    struct TestSpan {
        name: &'static str,
        service: &'static str,
        resource: &'static str,
        status_code: Option<u32>,
        // (key, value_str, is_metric) — is_metric=true gives a float value
        attrs: Vec<TestAttr>,
        // alternate key mapping: (stored_key, alternate_dd_key)
        alternates: Vec<(&'static str, &'static str)>,
    }

    struct TestAttr {
        key: &'static str,
        value: TestValue,
    }

    struct TestValue {
        value: &'static str,
        is_metric: bool,
    }

    impl crate::types::ValueLike for TestValue {
        fn as_float(&self) -> Option<f64> {
            if self.is_metric {
                self.value.parse().ok()
            } else {
                None
            }
        }
        fn as_str(&self) -> Option<Cow<'_, str>> {
            Some(Cow::Borrowed(self.value))
        }
    }

    impl crate::types::AttributeLike for TestAttr {
        type Value = TestValue;
        fn key(&self) -> &str {
            self.key
        }
        fn value(&self) -> &TestValue {
            &self.value
        }
    }

    impl crate::types::SpanProperties for TestSpan {
        type Attribute<'a>
            = &'a TestAttr
        where
            Self: 'a;

        fn operation_name(&self) -> Cow<'_, str> {
            Cow::Borrowed(self.name)
        }
        fn service(&self) -> Cow<'_, str> {
            Cow::Borrowed(self.service)
        }
        fn env(&self) -> Cow<'_, str> {
            Cow::Borrowed("")
        }
        fn resource(&self) -> Cow<'_, str> {
            Cow::Borrowed(self.resource)
        }
        fn status_code(&self) -> Option<u32> {
            self.status_code
        }
        fn attributes(&self) -> impl Iterator<Item = &TestAttr> + '_ {
            self.attrs.iter()
        }
        fn get_alternate_key<'b>(&self, key: &'b str) -> Option<Cow<'b, str>> {
            self.alternates
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, alt)| Cow::Borrowed(*alt))
        }
    }

    fn make_span(name: &'static str, service: &'static str, resource: &'static str) -> TestSpan {
        TestSpan {
            name,
            service,
            resource,
            status_code: None,
            attrs: vec![],
            alternates: vec![],
        }
    }

    // --- from_configs ---

    #[cfg_attr(miri, ignore = "pure rule matching logic; no unsafe in crate")]
    #[test]
    fn test_from_configs_empty() {
        let rules = SamplingRule::from_configs(vec![]);
        assert!(rules.is_empty());
    }

    #[cfg_attr(miri, ignore = "pure rule matching logic; no unsafe in crate")]
    #[test]
    fn test_from_configs_single() {
        let config = SamplingRuleConfig {
            sample_rate: 0.5,
            service: Some("svc".into()),
            name: Some("op.*".into()),
            resource: None,
            tags: HashMap::new(),
            provenance: "customer".into(),
        };
        let rules = SamplingRule::from_configs(vec![config]);
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].sample_rate, 0.5);
        assert_eq!(rules[0].provenance, "customer");
    }

    #[cfg_attr(miri, ignore = "pure rule matching logic; no unsafe in crate")]
    #[test]
    fn test_from_configs_preserves_provenance() {
        let configs = vec![
            SamplingRuleConfig {
                sample_rate: 1.0,
                provenance: "customer".into(),
                ..Default::default()
            },
            SamplingRuleConfig {
                sample_rate: 0.5,
                provenance: "dynamic".into(),
                ..Default::default()
            },
            SamplingRuleConfig {
                sample_rate: 0.1,
                provenance: "default".into(),
                ..Default::default()
            },
        ];
        let rules = SamplingRule::from_configs(configs);
        assert_eq!(rules[0].provenance, "customer");
        assert_eq!(rules[1].provenance, "dynamic");
        assert_eq!(rules[2].provenance, "default");
    }

    // --- HTTP status code matching ---

    #[cfg_attr(miri, ignore = "pure rule matching logic; no unsafe in crate")]
    #[test]
    fn test_matches_http_status_code_rule_matching() {
        let rule = SamplingRule::new(
            1.0,
            None,
            None,
            None,
            Some(HashMap::from([("http.status_code".into(), "200".into())])),
            None,
        );
        let mut span = make_span("op", "svc", "res");
        span.status_code = Some(200);
        assert!(rule.matches(&span));
    }

    #[cfg_attr(miri, ignore = "pure rule matching logic; no unsafe in crate")]
    #[test]
    fn test_matches_http_status_code_rule_not_matching() {
        let rule = SamplingRule::new(
            1.0,
            None,
            None,
            None,
            Some(HashMap::from([("http.status_code".into(), "200".into())])),
            None,
        );
        let mut span = make_span("op", "svc", "res");
        span.status_code = Some(404);
        assert!(!rule.matches(&span));
    }

    #[cfg_attr(miri, ignore = "pure rule matching logic; no unsafe in crate")]
    #[test]
    fn test_matches_http_status_code_absent_returns_false() {
        let rule = SamplingRule::new(
            1.0,
            None,
            None,
            None,
            Some(HashMap::from([("http.status_code".into(), "200".into())])),
            None,
        );
        let span = make_span("op", "svc", "res"); // no status_code
        assert!(!rule.matches(&span));
    }

    #[cfg_attr(miri, ignore = "pure rule matching logic; no unsafe in crate")]
    #[test]
    fn test_matches_http_response_status_code_key() {
        let rule = SamplingRule::new(
            1.0,
            None,
            None,
            None,
            Some(HashMap::from([(
                "http.response.status_code".into(),
                "404".into(),
            )])),
            None,
        );
        let mut span = make_span("op", "svc", "res");
        span.status_code = Some(404);
        assert!(rule.matches(&span));
    }

    #[cfg_attr(miri, ignore = "pure rule matching logic; no unsafe in crate")]
    #[test]
    fn test_matches_http_status_code_wildcard() {
        let rule = SamplingRule::new(
            1.0,
            None,
            None,
            None,
            Some(HashMap::from([("http.status_code".into(), "2*".into())])),
            None,
        );
        let mut span = make_span("op", "svc", "res");
        span.status_code = Some(201);
        assert!(rule.matches(&span));
    }

    // --- Alternate key (OTel → DD) matching ---

    #[cfg_attr(miri, ignore = "pure rule matching logic; no unsafe in crate")]
    #[test]
    fn test_matches_alternate_key_found() {
        // Rule uses DD key "http.method"; span stores OTel key "http.request.method"
        // with alternate mapping back to "http.method"
        let rule = SamplingRule::new(
            1.0,
            None,
            None,
            None,
            Some(HashMap::from([("http.method".into(), "POST".into())])),
            None,
        );
        let mut span = make_span("op", "svc", "res");
        span.attrs = vec![TestAttr {
            key: "http.request.method",
            value: TestValue {
                value: "POST",
                is_metric: false,
            },
        }];
        span.alternates = vec![("http.request.method", "http.method")];
        assert!(rule.matches(&span));
    }

    #[cfg_attr(miri, ignore = "pure rule matching logic; no unsafe in crate")]
    #[test]
    fn test_matches_alternate_key_value_mismatch() {
        let rule = SamplingRule::new(
            1.0,
            None,
            None,
            None,
            Some(HashMap::from([("http.method".into(), "POST".into())])),
            None,
        );
        let mut span = make_span("op", "svc", "res");
        span.attrs = vec![TestAttr {
            key: "http.request.method",
            value: TestValue {
                value: "GET",
                is_metric: false,
            },
        }];
        span.alternates = vec![("http.request.method", "http.method")];
        assert!(!rule.matches(&span));
    }

    #[cfg_attr(miri, ignore = "pure rule matching logic; no unsafe in crate")]
    #[test]
    fn test_matches_non_http_tag_no_alternate_fallback() {
        // Non-http. keys do NOT fall through to alternate-key scan
        let rule = SamplingRule::new(
            1.0,
            None,
            None,
            None,
            Some(HashMap::from([("custom.tag".into(), "value".into())])),
            None,
        );
        let mut span = make_span("op", "svc", "res");
        span.attrs = vec![TestAttr {
            key: "some.other.key",
            value: TestValue {
                value: "value",
                is_metric: false,
            },
        }];
        span.alternates = vec![("some.other.key", "custom.tag")];
        assert!(!rule.matches(&span));
    }

    // --- Float attribute matching ---

    #[cfg_attr(miri, ignore = "pure rule matching logic; no unsafe in crate")]
    #[test]
    fn test_match_attribute_value_non_integer_float_wildcard_matches() {
        let rule = SamplingRule::new(
            1.0,
            None,
            None,
            None,
            Some(HashMap::from([("score".into(), "*".into())])),
            None,
        );
        let mut span = make_span("op", "svc", "res");
        span.attrs = vec![TestAttr {
            key: "score",
            value: TestValue {
                value: "3.14",
                is_metric: true,
            },
        }];
        assert!(rule.matches(&span));
    }

    #[cfg_attr(miri, ignore = "pure rule matching logic; no unsafe in crate")]
    #[test]
    fn test_match_attribute_value_non_integer_float_non_wildcard_no_match() {
        let rule = SamplingRule::new(
            1.0,
            None,
            None,
            None,
            Some(HashMap::from([("score".into(), "3.14".into())])),
            None,
        );
        let mut span = make_span("op", "svc", "res");
        span.attrs = vec![TestAttr {
            key: "score",
            value: TestValue {
                value: "3.14",
                is_metric: true,
            },
        }];
        assert!(!rule.matches(&span));
    }

    #[cfg_attr(miri, ignore = "pure rule matching logic; no unsafe in crate")]
    #[test]
    fn test_resource_mismatch_returns_false() {
        let rule = SamplingRule::new(
            1.0,
            None,
            Some("specific-resource".into()),
            None,
            None,
            None,
        );
        let span = make_span("op", "svc", "other-resource");
        assert!(!rule.matches(&span));
    }

    // --- RuleProvenance ---

    #[cfg_attr(miri, ignore = "pure rule matching logic; no unsafe in crate")]
    #[test]
    fn test_rule_provenance_from_str() {
        assert_eq!(RuleProvenance::from("customer"), RuleProvenance::Customer);
        assert_eq!(RuleProvenance::from("dynamic"), RuleProvenance::Dynamic);
        assert_eq!(RuleProvenance::from("default"), RuleProvenance::Default);
        assert_eq!(RuleProvenance::from("unknown"), RuleProvenance::Default);
        assert_eq!(RuleProvenance::from(""), RuleProvenance::Default);
    }

    #[cfg_attr(miri, ignore = "pure rule matching logic; no unsafe in crate")]
    #[test]
    fn test_rule_provenance_ordering() {
        assert!(RuleProvenance::Customer < RuleProvenance::Dynamic);
        assert!(RuleProvenance::Dynamic < RuleProvenance::Default);
    }
}
