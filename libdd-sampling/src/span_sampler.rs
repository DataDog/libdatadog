// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Single span sampling, configured with `DD_SPAN_SAMPLING_RULES`: keeps some spans of a trace
//! whose sampling decision is to drop it.

use crate::dd_constants::{
    SPAN_SAMPLING_MAX_PER_SECOND_TAG_KEY, SPAN_SAMPLING_MECHANISM_TAG_KEY,
    SPAN_SAMPLING_RULE_RATE_TAG_KEY,
};
use crate::dd_sampling::mechanism;
use crate::glob_matcher::GlobMatcher;
use crate::rate_limiter::{Clock, RateLimiter};
use crate::rate_sampler::RateSampler;
use crate::sampling_rule::SamplingRule;
use crate::sampling_rule_config::{DeserializeRuleFields, deserialize_rule};
use crate::types::{SpanProperties, SpanSamplingData};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::HashMap;
use std::fmt::Display;
use std::ops::Deref;
use std::str::FromStr;

const NANOS_PER_SECOND: f64 = 1_000_000_000.0;

/// Configuration of a single span sampling rule, an element of `DD_SPAN_SAMPLING_RULES`. A span
/// matches the rule if it matches all its patterns. It deserializes from a JSON object only.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SpanSamplingRuleConfig {
    /// Glob pattern of the service name, any service if `None`. An empty pattern only matches
    /// an empty service.
    pub service: Option<String>,

    /// Glob pattern of the operation name, any name if `None`. An empty pattern only matches an
    /// empty name.
    pub name: Option<String>,

    /// Glob pattern of the resource name, any resource if `None`. An empty pattern only matches
    /// an empty resource.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,

    /// Glob patterns of tag values, by tag key: a span matches if it has all the tags, with
    /// matching values, like for a trace sampling rule.
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub tags: HashMap<String, String>,

    /// The fraction of the matching spans to keep, from 0.0 to 1.0
    pub sample_rate: f64,

    /// The maximum number of matching spans to keep per second, no limit if `None` or not
    /// positive
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_per_second: Option<f64>,
}

/// The fields of [`SpanSamplingRuleConfig`], for its derived deserializer. serde checks that they
/// match the struct, and the derived function stays private, so that a path call can't skip the
/// object check of [`deserialize_rule`].
#[derive(Deserialize)]
#[serde(remote = "SpanSamplingRuleConfig")]
struct SpanSamplingRuleConfigFields {
    #[serde(default)]
    service: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    resource: Option<String>,
    #[serde(default)]
    tags: HashMap<String, String>,
    #[serde(default = "default_sample_rate")]
    sample_rate: f64,
    #[serde(default)]
    max_per_second: Option<f64>,
}

fn default_sample_rate() -> f64 {
    1.0
}

impl<'de> Deserialize<'de> for SpanSamplingRuleConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserialize_rule(deserializer)
    }
}

impl<'de> DeserializeRuleFields<'de> for SpanSamplingRuleConfig {
    fn deserialize_fields<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        SpanSamplingRuleConfigFields::deserialize(deserializer)
    }
}

impl Default for SpanSamplingRuleConfig {
    /// A rule keeping every span, without limit
    fn default() -> Self {
        Self {
            service: None,
            name: None,
            resource: None,
            tags: HashMap::new(),
            sample_rate: default_sample_rate(),
            max_per_second: None,
        }
    }
}

/// `DD_SPAN_SAMPLING_RULES`: a JSON array of [`SpanSamplingRuleConfig`]
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ParsedSpanSamplingRules {
    /// The rules, in the order they are applied
    pub rules: Vec<SpanSamplingRuleConfig>,
}

impl Deref for ParsedSpanSamplingRules {
    type Target = [SpanSamplingRuleConfig];

    fn deref(&self) -> &Self::Target {
        &self.rules
    }
}

impl From<ParsedSpanSamplingRules> for Vec<SpanSamplingRuleConfig> {
    fn from(parsed: ParsedSpanSamplingRules) -> Self {
        parsed.rules
    }
}

impl FromStr for ParsedSpanSamplingRules {
    type Err = serde_json::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.trim().is_empty() {
            return Ok(Self::default());
        }
        Ok(Self {
            rules: serde_json::from_str(s)?,
        })
    }
}

impl Display for ParsedSpanSamplingRules {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            serde_json::to_string(&self.rules).unwrap_or_default()
        )
    }
}

/// The decision to keep a span, with the rule keeping it
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpanSamplingDecision {
    sample_rate: f64,
    max_per_second: Option<f64>,
}

impl SpanSamplingDecision {
    /// The metrics to set on the kept span: `_dd.span_sampling.mechanism`,
    /// `_dd.span_sampling.rule_rate`, and `_dd.span_sampling.max_per_second` if the rule has a
    /// limit.
    pub fn metrics(&self) -> impl Iterator<Item = (&'static str, f64)> {
        [
            Some((
                SPAN_SAMPLING_MECHANISM_TAG_KEY,
                f64::from(mechanism::SPAN_SAMPLING_RULE.into_u8()),
            )),
            Some((SPAN_SAMPLING_RULE_RATE_TAG_KEY, self.sample_rate)),
            self.max_per_second
                .map(|max_per_second| (SPAN_SAMPLING_MAX_PER_SECOND_TAG_KEY, max_per_second)),
        ]
        .into_iter()
        .flatten()
    }
}

/// Unlike a trace sampling rule's, an empty pattern isn't ignored: it only matches an empty
/// value.
#[derive(Debug)]
struct SpanSamplingRule {
    service_matcher: Option<GlobMatcher>,
    name_matcher: Option<GlobMatcher>,
    resource_matcher: Option<GlobMatcher>,
    tag_matchers: HashMap<String, GlobMatcher>,
    sample_rate: f64,
    rate_sampler: RateSampler,
    max_per_second: Option<f64>,
    rate_limiter: Option<RateLimiter>,
}

impl SpanSamplingRule {
    fn new(config: &SpanSamplingRuleConfig, clock: &Clock) -> Self {
        // Like an absent limit, as in Go and Python, rather than a limit dropping every span
        let max_per_second = config.max_per_second.filter(|&limit| limit > 0.0);
        let rate_limiter =
            max_per_second.map(|max_per_second| rate_limiter(max_per_second, clock.clone()));
        Self {
            service_matcher: config.service.as_deref().map(GlobMatcher::new),
            name_matcher: config.name.as_deref().map(GlobMatcher::new),
            resource_matcher: config.resource.as_deref().map(GlobMatcher::new),
            tag_matchers: config
                .tags
                .iter()
                .map(|(key, value)| (key.clone(), GlobMatcher::new(value)))
                .collect(),
            sample_rate: config.sample_rate,
            rate_sampler: RateSampler::new(config.sample_rate),
            max_per_second,
            rate_limiter,
        }
    }

    fn matches(&self, span: &impl SpanProperties) -> bool {
        self.service_matcher
            .as_ref()
            .is_none_or(|matcher| matcher.matches(&span.service()))
            && self
                .name_matcher
                .as_ref()
                .is_none_or(|matcher| matcher.matches(&span.operation_name()))
            && self
                .resource_matcher
                .as_ref()
                .is_none_or(|matcher| matcher.matches(&span.resource()))
            && SamplingRule::tags_match(&self.tag_matchers, span)
    }
}

/// A limiter of `max_per_second` spans per second, allowing bursts of `ceil(max_per_second)`
/// spans, as in Go. `max_per_second` is positive.
fn rate_limiter(max_per_second: f64, clock: Clock) -> RateLimiter {
    // From 1 to i32::MAX, as float-to-int casts saturate
    let rate_limit = max_per_second.ceil().min(f64::from(i32::MAX)) as i32;
    // The time for `max_per_second` to allow `rate_limit` spans: a second for a whole number. A
    // tiny limit saturates to the largest window.
    let time_window_ns =
        (f64::from(rate_limit) / max_per_second * NANOS_PER_SECOND).max(1.0) as u64;
    RateLimiter::new_with_clock(clock, rate_limit, Some(time_window_ns))
}

/// Applies span sampling rules to the spans of a trace whose sampling decision is to drop it
#[derive(Debug, Default)]
pub struct SpanSampler {
    rules: Vec<SpanSamplingRule>,
}

impl SpanSampler {
    /// Creates a span sampler applying `rules` in order: the first rule matching a span decides.
    pub fn new(rules: &[SpanSamplingRuleConfig]) -> Self {
        Self::new_with_clock(rules, &Clock::system())
    }

    fn new_with_clock(rules: &[SpanSamplingRuleConfig], clock: &Clock) -> Self {
        Self {
            rules: rules
                .iter()
                .map(|config| SpanSamplingRule::new(config, clock))
                .collect(),
        }
    }

    /// Whether any rule is configured, so the caller can skip sampling the spans otherwise.
    pub fn is_enabled(&self) -> bool {
        !self.rules.is_empty()
    }

    /// Samples the span with the first rule matching it. Returns a decision if
    /// the rule keeps it: when the rule's sample rate keeps the span id, and its limit isn't
    /// reached. The caller then sets the decision's metrics on the span.
    pub fn sample(&self, span: &impl SpanSamplingData) -> Option<SpanSamplingDecision> {
        let properties = span.properties();
        let rule = self.rules.iter().find(|rule| rule.matches(&properties))?;

        // Hashed like the trace id of a trace sampling rule; the widening to `u128` is undone by
        // `RateSampler`, which hashes the low 64 bits.
        if !rule.rate_sampler.sample(&u128::from(span.span_id())) {
            return None;
        }
        if let Some(rate_limiter) = &rule.rate_limiter
            && !rate_limiter.is_allowed()
        {
            return None;
        }
        Some(SpanSamplingDecision {
            sample_rate: rule.sample_rate,
            max_per_second: rule.max_per_second,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AttributeLike, ValueLike};
    use std::borrow::Cow;
    use std::time::Duration;

    #[derive(Clone, Copy)]
    struct TestSpan {
        name: &'static str,
        service: &'static str,
        resource: &'static str,
        tags: &'static [(&'static str, &'static str)],
    }

    struct TestValue(&'static str);

    impl ValueLike for TestValue {
        fn as_float(&self) -> Option<f64> {
            None
        }
        fn as_str(&self) -> Option<Cow<'_, str>> {
            Some(Cow::Borrowed(self.0))
        }
    }

    struct TestAttribute {
        key: &'static str,
        value: TestValue,
    }

    impl AttributeLike for TestAttribute {
        type Value = TestValue;
        fn key(&self) -> &str {
            self.key
        }
        fn value(&self) -> &TestValue {
            &self.value
        }
    }

    impl SpanProperties for TestSpan {
        type Attribute<'a>
            = TestAttribute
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
            None
        }
        fn attributes(&self) -> impl Iterator<Item = TestAttribute> + '_ {
            self.tags.iter().map(|&(key, value)| TestAttribute {
                key,
                value: TestValue(value),
            })
        }
        fn get_alternate_key<'b>(&self, _key: &'b str) -> Option<Cow<'b, str>> {
            None
        }
    }

    const WEB_REQUEST: TestSpan = TestSpan {
        name: "web.request",
        service: "webserver",
        resource: "POST /api/create_issue",
        tags: &[("priority", "high")],
    };

    struct TestSpanData {
        span: TestSpan,
        span_id: u64,
    }

    impl SpanSamplingData for TestSpanData {
        type Properties<'a> = TestSpan;

        fn properties(&self) -> TestSpan {
            self.span
        }
        fn span_id(&self) -> u64 {
            self.span_id
        }
    }

    /// The metrics to set on the span if `sampler` keeps it
    fn sample(
        sampler: &SpanSampler,
        span: &TestSpan,
        span_id: u64,
    ) -> Option<Vec<(&'static str, f64)>> {
        let data = TestSpanData {
            span: *span,
            span_id,
        };
        sampler
            .sample(&data)
            .map(|decision| decision.metrics().collect())
    }

    fn sampler(rules: &str) -> SpanSampler {
        SpanSampler::new(&rules.parse::<ParsedSpanSamplingRules>().unwrap())
    }

    #[test]
    fn test_parse_rules() {
        let rules: ParsedSpanSamplingRules =
            r#"[{"service": "webse*", "name": "web.re?uest"}, {"sample_rate": 0.5, "max_per_second": 2}]"#
                .parse()
                .unwrap();
        assert_eq!(
            rules.rules,
            [
                SpanSamplingRuleConfig {
                    service: Some("webse*".into()),
                    name: Some("web.re?uest".into()),
                    sample_rate: 1.0,
                    ..Default::default()
                },
                SpanSamplingRuleConfig {
                    service: None,
                    name: None,
                    sample_rate: 0.5,
                    max_per_second: Some(2.0),
                    ..Default::default()
                },
            ]
        );
        assert_eq!(
            rules.to_string(),
            r#"[{"service":"webse*","name":"web.re?uest","sample_rate":1.0},{"service":null,"name":null,"sample_rate":0.5,"max_per_second":2.0}]"#
        );
        assert!("".parse::<ParsedSpanSamplingRules>().unwrap().is_empty());
        assert!("{".parse::<ParsedSpanSamplingRules>().is_err());
    }

    #[test]
    fn test_parse_rejects_non_object_rules() {
        for rules in ["[[]]", r#"[["web"]]"#, "[1]"] {
            assert!(rules.parse::<ParsedSpanSamplingRules>().is_err(), "{rules}");
        }
        // A path call resolves to the trait implementation, not to a derived inherent function
        let path_call =
            SpanSamplingRuleConfig::deserialize(&mut serde_json::Deserializer::from_str("[]"));
        assert!(path_call.is_err());
    }

    #[test]
    fn test_default_rule_matches_parsed_empty_rule() {
        let parsed: ParsedSpanSamplingRules = "[{}]".parse().unwrap();
        assert_eq!(parsed.rules, vec![SpanSamplingRuleConfig::default()]);
    }

    #[test]
    fn test_matching_rule_keeps_span() {
        for rules in [
            r#"[{"service": "webserver", "name": "web.request"}]"#,
            r#"[{"service": "webse*", "name": "web.re?uest"}]"#,
            r#"[{"service": "webserver"}]"#,
            r#"[{"resource": "POST /api/*", "tags": {"priority": "high"}}]"#,
            r#"[{"tags": {"priority": "hi*"}}]"#,
            r#"[{}]"#,
        ] {
            assert_eq!(
                sample(&sampler(rules), &WEB_REQUEST, 1),
                Some(vec![
                    ("_dd.span_sampling.mechanism", 8.0),
                    ("_dd.span_sampling.rule_rate", 1.0),
                ]),
                "{rules}"
            );
        }
    }

    #[test]
    fn test_no_matching_rule() {
        assert!(!SpanSampler::default().is_enabled());
        assert_eq!(sample(&SpanSampler::default(), &WEB_REQUEST, 1), None);
        for rules in [
            r#"[{"service": "notmatching", "name": "notmatching"}]"#,
            r#"[{"name": "no_match"}]"#,
            r#"[{"resource": "GET /*"}]"#,
            r#"[{"tags": {"priority": "low"}}]"#,
            r#"[{"tags": {"missing": "*"}}]"#,
        ] {
            assert_eq!(sample(&sampler(rules), &WEB_REQUEST, 1), None, "{rules}");
        }
    }

    #[test]
    fn test_resource_and_tags_rule_only_keeps_matching_spans() {
        // The example of the public documentation
        let sampler = sampler(
            r#"[{"resource": "POST /api/create_issue", "tags": {"priority": "high"}, "sample_rate": 1.0}]"#,
        );
        assert!(sample(&sampler, &WEB_REQUEST, 1).is_some());
        for span in [
            TestSpan {
                resource: "POST /api/delete_issue",
                ..WEB_REQUEST
            },
            TestSpan {
                tags: &[("priority", "low")],
                ..WEB_REQUEST
            },
            TestSpan {
                tags: &[],
                ..WEB_REQUEST
            },
        ] {
            assert_eq!(sample(&sampler, &span, 1), None, "{}", span.resource);
        }
    }

    #[test]
    fn test_empty_pattern_only_matches_empty_value() {
        let unnamed = TestSpan {
            name: "",
            service: "",
            resource: "",
            tags: &[],
        };
        for rules in [r#"[{"service": ""}]"#, r#"[{"name": ""}]"#] {
            let sampler = sampler(rules);
            assert_eq!(sample(&sampler, &WEB_REQUEST, 1), None, "{rules}");
            assert!(sample(&sampler, &unnamed, 1).is_some(), "{rules}");
        }

        // An empty pattern doesn't shadow the later rules
        let sampler = sampler(r#"[{"service": "", "sample_rate": 0}, {"service": "webserver"}]"#);
        assert!(sample(&sampler, &WEB_REQUEST, 1).is_some());
    }

    #[test]
    fn test_first_matching_rule_decides() {
        let keep_then_drop = sampler(
            r#"[{"service": "webserver", "sample_rate": 1.0}, {"service": "webserver", "sample_rate": 0}]"#,
        );
        assert!(sample(&keep_then_drop, &WEB_REQUEST, 1).is_some());

        let drop_then_keep = sampler(
            r#"[{"service": "webserver", "sample_rate": 0}, {"service": "webserver", "sample_rate": 1.0}]"#,
        );
        assert_eq!(sample(&drop_then_keep, &WEB_REQUEST, 1), None);
    }

    #[test]
    fn test_sample_rate_hashes_span_id() {
        let sampler = sampler(r#"[{"sample_rate": 0.5}]"#);
        let kept = (1..=10_000u64)
            .filter(|&span_id| sample(&sampler, &WEB_REQUEST, span_id).is_some())
            .count();
        assert!((4_500..=5_500).contains(&kept), "{kept}");
        // A kept span has the rule's rate, not 1.0
        let metrics = (1..=10_000u64)
            .find_map(|span_id| sample(&sampler, &WEB_REQUEST, span_id))
            .unwrap();
        assert_eq!(
            metrics,
            [
                ("_dd.span_sampling.mechanism", 8.0),
                ("_dd.span_sampling.rule_rate", 0.5),
            ]
        );
        // The decision only depends on the span id
        for span_id in 1..=100 {
            assert_eq!(
                sample(&sampler, &WEB_REQUEST, span_id),
                sample(&sampler, &WEB_REQUEST, span_id)
            );
        }
    }

    #[test]
    fn test_max_per_second() {
        let clock = Clock::mock();
        let rules: ParsedSpanSamplingRules =
            r#"[{"service": "webserver", "max_per_second": 2}, {"max_per_second": 1}]"#
                .parse()
                .unwrap();
        let sampler = SpanSampler::new_with_clock(&rules, &clock);
        let other = TestSpan {
            name: "other",
            service: "other",
            resource: "other",
            tags: &[],
        };

        assert_eq!(
            sample(&sampler, &WEB_REQUEST, 1),
            Some(vec![
                ("_dd.span_sampling.mechanism", 8.0),
                ("_dd.span_sampling.rule_rate", 1.0),
                ("_dd.span_sampling.max_per_second", 2.0),
            ])
        );
        assert!(sample(&sampler, &WEB_REQUEST, 2).is_some());
        assert_eq!(sample(&sampler, &WEB_REQUEST, 3), None);
        // Each rule has its own limiter
        assert!(sample(&sampler, &other, 4).is_some());
        assert_eq!(sample(&sampler, &other, 5), None);

        clock.advance(Duration::from_secs(1));
        assert!(sample(&sampler, &WEB_REQUEST, 6).is_some());
        assert!(sample(&sampler, &other, 7).is_some());
    }

    #[test]
    fn test_non_positive_max_per_second_is_no_limit() {
        let clock = Clock::mock();
        for max_per_second in ["0", "-0.5", "-1"] {
            let rules: ParsedSpanSamplingRules =
                format!(r#"[{{"max_per_second": {max_per_second}}}]"#)
                    .parse()
                    .unwrap();
            let sampler = SpanSampler::new_with_clock(&rules, &clock);
            for span_id in 1..=10 {
                assert_eq!(
                    sample(&sampler, &WEB_REQUEST, span_id),
                    Some(vec![
                        ("_dd.span_sampling.mechanism", 8.0),
                        ("_dd.span_sampling.rule_rate", 1.0),
                    ]),
                    "{max_per_second}"
                );
            }
        }
    }

    #[test]
    fn test_fractional_max_per_second() {
        let clock = Clock::mock();
        let rules: ParsedSpanSamplingRules = r#"[{"max_per_second": 0.5}]"#.parse().unwrap();
        let sampler = SpanSampler::new_with_clock(&rules, &clock);

        assert!(sample(&sampler, &WEB_REQUEST, 1).is_some());
        assert_eq!(sample(&sampler, &WEB_REQUEST, 2), None);
        clock.advance(Duration::from_secs(1));
        assert_eq!(sample(&sampler, &WEB_REQUEST, 3), None);
        clock.advance(Duration::from_secs(1));
        assert!(sample(&sampler, &WEB_REQUEST, 4).is_some());
    }

    #[test]
    fn test_fractional_max_per_second_above_one() {
        let clock = Clock::mock();
        let rules: ParsedSpanSamplingRules = r#"[{"max_per_second": 100.5}]"#.parse().unwrap();
        let sampler = SpanSampler::new_with_clock(&rules, &clock);
        let kept = |first_span_id: u64| {
            (first_span_id..first_span_id + 200)
                .filter(|&span_id| sample(&sampler, &WEB_REQUEST, span_id).is_some())
                .count()
        };

        // A burst of ceil(100.5) spans
        assert_eq!(kept(1), 101);
        // Then 100.5 spans per second
        clock.advance(Duration::from_secs(1));
        assert_eq!(kept(1_000), 100);
        clock.advance(Duration::from_secs(1));
        assert_eq!(kept(2_000), 101);
    }
}
