// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::rules_based::{
    Attribute, EvaluationContext,
    ufc::{
        ComparisonOperator, Condition, ConditionCheck, ExtendedVersion, RuleWire,
        SemverComparisonOperator,
    },
};

impl RuleWire {
    pub(super) fn eval(&self, subject: &EvaluationContext) -> bool {
        self.conditions
            .iter()
            .all(|condition| condition.eval(subject))
    }
}

impl Condition {
    pub(super) fn eval(&self, subject: &EvaluationContext) -> bool {
        let attribute = subject.get_attribute(self.attribute.as_ref());
        self.check.eval(attribute)
    }
}

impl ConditionCheck {
    /// Check if `attribute` matches.
    fn eval(&self, attribute: Option<&Attribute>) -> bool {
        self.try_eval(attribute).unwrap_or(false)
    }

    /// Try applying `Operator` to the values, returning `None` if the operator cannot be applied.
    fn try_eval(&self, attribute: Option<&Attribute>) -> Option<bool> {
        let result = match self {
            // Dependency conditions require the root evaluation session and never read attributes.
            ConditionCheck::FlagEvaluation { .. } => return None,
            ConditionCheck::Comparison {
                operator,
                comparand,
            } => {
                let attribute = attribute?.clone();
                let attribute = attribute.coerce_to_number()?;
                let ordering = attribute.partial_cmp(comparand)?;
                match operator {
                    ComparisonOperator::Gte => ordering.is_gt() || ordering.is_eq(),
                    ComparisonOperator::Gt => ordering.is_gt(),
                    ComparisonOperator::Lte => ordering.is_lt() || ordering.is_eq(),
                    ComparisonOperator::Lt => ordering.is_lt(),
                }
            }
            ConditionCheck::Regex {
                expected_match,
                regex,
            } => regex.is_match(attribute?.coerce_to_string()?.as_ref()) == *expected_match,
            ConditionCheck::Membership {
                expected_membership,
                values,
            } => attribute?.with_coerced_string(|s| values.contains(s))? == *expected_membership,
            ConditionCheck::Null { expected_null } => {
                let is_present = attribute.is_some_and(|it| !it.is_null());
                let is_null = !is_present;
                is_null == *expected_null
            }
            ConditionCheck::SemverComparison {
                operator,
                comparand,
            } => {
                let attr_str = attribute?.as_str()?;
                let attr_version = ExtendedVersion::parse(attr_str.as_ref())?;
                let ordering = attr_version.cmp_precedence(comparand);
                match operator {
                    SemverComparisonOperator::Eq => ordering.is_eq(),
                    SemverComparisonOperator::Neq => !ordering.is_eq(),
                    SemverComparisonOperator::Lt => ordering.is_lt(),
                    SemverComparisonOperator::Lte => ordering.is_le(),
                    SemverComparisonOperator::Gt => ordering.is_gt(),
                    SemverComparisonOperator::Gte => ordering.is_ge(),
                }
            }
        };

        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, sync::Arc};

    use crate::rules_based::{
        Attribute, EvaluationContext,
        ufc::{
            ComparisonOperator, Condition, ConditionCheck, ExtendedVersion, RuleWire,
            SemverComparisonOperator,
        },
    };

    #[cfg_attr(miri, ignore = "no unsafe in path; pure rule-matching logic")]
    #[test]
    fn matches_regex() {
        let check = ConditionCheck::Regex {
            expected_match: true,
            regex: std::sync::Arc::new("^test.*".try_into().unwrap()),
        };
        assert!(check.eval(Some(&"test@example.com".into())));
        assert!(!check.eval(Some(&"example@test.com".into())));
        assert!(!check.eval(None));
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure rule-matching logic")]
    #[test]
    fn not_matches_regex() {
        let check = ConditionCheck::Regex {
            expected_match: false,
            regex: std::sync::Arc::new("^test.*".try_into().unwrap()),
        };
        assert!(!check.eval(Some(&"test@example.com".into())));
        assert!(check.eval(Some(&"example@test.com".into())));
        assert!(!check.eval(None));
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure rule-matching logic")]
    #[test]
    fn one_of() {
        let check = ConditionCheck::Membership {
            expected_membership: true,
            values: ["alice".into(), "bob".into()].into(),
        };
        assert!(check.eval(Some(&"alice".into())));
        assert!(check.eval(Some(&"bob".into())));
        assert!(!check.eval(Some(&"charlie".into())));
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure rule-matching logic")]
    #[test]
    fn not_one_of() {
        let check = ConditionCheck::Membership {
            expected_membership: false,
            values: ["alice".into(), "bob".into()].into(),
        };
        assert!(!check.eval(Some(&"alice".into())));
        assert!(!check.eval(Some(&"bob".into())));
        assert!(check.eval(Some(&"charlie".into())));

        // NOT_ONE_OF fails when attribute is not specified
        assert!(!check.eval(None));
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure rule-matching logic")]
    #[test]
    fn one_of_int() {
        assert!(
            ConditionCheck::Membership {
                expected_membership: true,
                values: ["42".into()].into()
            }
            .eval(Some(&42.0.into()))
        );
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure rule-matching logic")]
    #[test]
    fn one_of_bool() {
        let true_check = ConditionCheck::Membership {
            expected_membership: true,
            values: ["true".into()].into(),
        };
        let false_check = ConditionCheck::Membership {
            expected_membership: true,
            values: ["false".into()].into(),
        };
        assert!(true_check.eval(Some(&true.into())));
        assert!(false_check.eval(Some(&false.into())));
        assert!(!true_check.eval(Some(&1.0.into())));
        assert!(!false_check.eval(Some(&0.0.into())));
        assert!(!true_check.eval(None));
        assert!(!false_check.eval(None));
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure rule-matching logic")]
    #[test]
    fn is_null() {
        assert!(
            ConditionCheck::Null {
                expected_null: true
            }
            .eval(None)
        );
        assert!(
            !ConditionCheck::Null {
                expected_null: true
            }
            .eval(Some(&10.0.into()))
        );
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure rule-matching logic")]
    #[test]
    fn is_not_null() {
        assert!(
            !ConditionCheck::Null {
                expected_null: false
            }
            .eval(None)
        );
        assert!(
            ConditionCheck::Null {
                expected_null: false
            }
            .eval(Some(&10.0.into()))
        );
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure rule-matching logic")]
    #[test]
    fn gte() {
        let check = ConditionCheck::Comparison {
            operator: ComparisonOperator::Gte,
            comparand: 18.0,
        };
        assert!(check.eval(Some(&18.0.into())));
        assert!(!check.eval(Some(&17.0.into())));
    }
    #[cfg_attr(miri, ignore = "no unsafe in path; pure rule-matching logic")]
    #[test]
    fn gt() {
        let check = ConditionCheck::Comparison {
            operator: ComparisonOperator::Gt,
            comparand: 18.0,
        };
        assert!(check.eval(Some(&19.0.into())));
        assert!(!check.eval(Some(&18.0.into())));
    }
    #[cfg_attr(miri, ignore = "no unsafe in path; pure rule-matching logic")]
    #[test]
    fn lte() {
        let check = ConditionCheck::Comparison {
            operator: ComparisonOperator::Lte,
            comparand: 18.0,
        };
        assert!(check.eval(Some(&18.0.into())));
        assert!(!check.eval(Some(&19.0.into())));
    }
    #[cfg_attr(miri, ignore = "no unsafe in path; pure rule-matching logic")]
    #[test]
    fn lt() {
        let check = ConditionCheck::Comparison {
            operator: ComparisonOperator::Lt,
            comparand: 18.0,
        };
        assert!(check.eval(Some(&17.0.into())));
        assert!(!check.eval(Some(&18.0.into())));
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure rule-matching logic")]
    #[test]
    fn empty_rule() {
        let rule = RuleWire { conditions: vec![] };
        assert!(rule.eval(&EvaluationContext::new(
            Some("key".into()),
            Default::default()
        )));
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure rule-matching logic")]
    #[test]
    fn single_condition_rule() {
        let rule = RuleWire {
            conditions: vec![Condition {
                attribute: "age".into(),
                check: ConditionCheck::Comparison {
                    operator: ComparisonOperator::Gt,
                    comparand: 10.0,
                },
            }],
        };
        assert!(rule.eval(&EvaluationContext::new(
            Some("key".into()),
            Arc::new(HashMap::from([("age".into(), 11.0.into())]))
        )));
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure rule-matching logic")]
    #[test]
    fn two_condition_rule() {
        let rule = RuleWire {
            conditions: vec![
                Condition {
                    attribute: "age".into(),
                    check: ConditionCheck::Comparison {
                        operator: ComparisonOperator::Gt,
                        comparand: 18.0,
                    },
                },
                Condition {
                    attribute: "age".into(),
                    check: ConditionCheck::Comparison {
                        operator: ComparisonOperator::Lt,
                        comparand: 100.0,
                    },
                },
            ],
        };
        assert!(rule.eval(&EvaluationContext::new(
            Some("key".into()),
            Arc::new(HashMap::from([("age".into(), 20.0.into())]))
        )));
        assert!(!rule.eval(&EvaluationContext::new(
            Some("key".into()),
            Arc::new(HashMap::from([("age".into(), 17.0.into())]))
        )));
        assert!(!rule.eval(&EvaluationContext::new(
            Some("key".into()),
            Arc::new(HashMap::from([("age".into(), 110.0.into())]))
        )));
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure rule-matching logic")]
    #[test]
    fn missing_attribute() {
        let rule = RuleWire {
            conditions: vec![Condition {
                attribute: "age".into(),
                check: ConditionCheck::Comparison {
                    operator: ComparisonOperator::Gt,
                    comparand: 10.0,
                },
            }],
        };
        assert!(!rule.eval(&EvaluationContext::new(
            Some("key".into()),
            Arc::new(HashMap::from([("name".into(), "alice".into())]))
        )));
    }

    fn semver(s: &str) -> ExtendedVersion {
        ExtendedVersion::parse(s).unwrap()
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure rule-matching logic")]
    #[test]
    fn semver_eq() {
        let check = ConditionCheck::SemverComparison {
            operator: SemverComparisonOperator::Eq,
            comparand: semver("1.2.3"),
        };
        assert!(check.eval(Some(&"1.2.3".into())));
        assert!(check.eval(Some(&"1.2.3+build.42".into())));
        assert!(!check.eval(Some(&"1.2.4".into())));
        assert!(!check.eval(Some(&"1.2.2".into())));
        assert!(!check.eval(None));
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure rule-matching logic")]
    #[test]
    fn semver_neq() {
        let check = ConditionCheck::SemverComparison {
            operator: SemverComparisonOperator::Neq,
            comparand: semver("1.2.3"),
        };
        assert!(!check.eval(Some(&"1.2.3".into())));
        assert!(!check.eval(Some(&"1.2.3+build.42".into())));
        assert!(check.eval(Some(&"1.2.4".into())));
        assert!(!check.eval(None));
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure rule-matching logic")]
    #[test]
    fn semver_lt() {
        let check = ConditionCheck::SemverComparison {
            operator: SemverComparisonOperator::Lt,
            comparand: semver("2.0.0"),
        };
        assert!(check.eval(Some(&"1.9.9".into())));
        assert!(!check.eval(Some(&"2.0.0".into())));
        assert!(!check.eval(Some(&"2.0.1".into())));
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure rule-matching logic")]
    #[test]
    fn semver_lte() {
        let check = ConditionCheck::SemverComparison {
            operator: SemverComparisonOperator::Lte,
            comparand: semver("2.0.0"),
        };
        assert!(check.eval(Some(&"1.9.9".into())));
        assert!(check.eval(Some(&"2.0.0".into())));
        assert!(!check.eval(Some(&"2.0.1".into())));
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure rule-matching logic")]
    #[test]
    fn semver_gt() {
        let check = ConditionCheck::SemverComparison {
            operator: SemverComparisonOperator::Gt,
            comparand: semver("1.0.0"),
        };
        assert!(check.eval(Some(&"1.0.1".into())));
        assert!(!check.eval(Some(&"1.0.0".into())));
        assert!(!check.eval(Some(&"0.9.9".into())));
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure rule-matching logic")]
    #[test]
    fn semver_gte() {
        let check = ConditionCheck::SemverComparison {
            operator: SemverComparisonOperator::Gte,
            comparand: semver("1.0.0"),
        };
        assert!(check.eval(Some(&"1.0.1".into())));
        assert!(check.eval(Some(&"1.0.0".into())));
        assert!(!check.eval(Some(&"0.9.9".into())));
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure rule-matching logic")]
    #[test]
    fn semver_prerelease_ordering() {
        let check = ConditionCheck::SemverComparison {
            operator: SemverComparisonOperator::Lt,
            comparand: semver("1.0.0"),
        };
        assert!(check.eval(Some(&"1.0.0-alpha".into())));
        assert!(check.eval(Some(&"1.0.0-beta.1".into())));
        assert!(!check.eval(Some(&"1.0.0".into())));
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure rule-matching logic")]
    #[test]
    fn semver_supports_indefinite_core_version_parts() {
        let equal = ConditionCheck::SemverComparison {
            operator: SemverComparisonOperator::Eq,
            comparand: semver("18.0.0"),
        };
        assert!(equal.eval(Some(&"18".into())));
        assert!(equal.eval(Some(&"18.0".into())));
        assert!(equal.eval(Some(&"18.0.0.0.0.0".into())));

        let greater = ConditionCheck::SemverComparison {
            operator: SemverComparisonOperator::Gt,
            comparand: semver("18.0.0.0.0.1"),
        };
        assert!(greater.eval(Some(&"18.0.0.0.0.2".into())));
        assert!(greater.eval(Some(&"18.0.0.0.0.1.0.0.1".into())));
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure rule-matching logic")]
    #[test]
    fn semver_malformed_attribute_returns_false() {
        let check = ConditionCheck::SemverComparison {
            operator: SemverComparisonOperator::Gte,
            comparand: semver("1.0.0"),
        };
        assert!(!check.eval(Some(&"not-a-version".into())));
        assert!(!check.eval(Some(&"1..2".into())));
        assert!(!check.eval(Some(&"1.02.3".into())));
        assert!(!check.eval(None));
    }

    fn targeting_key_condition(check: ConditionCheck) -> Condition {
        Condition {
            attribute: "targetingKey".into(),
            check,
        }
    }

    fn subject(key: Option<&str>) -> EvaluationContext {
        EvaluationContext::new(key.map(Into::into), Arc::new(HashMap::new()))
    }

    #[test]
    fn targeting_key_one_of() {
        let condition = targeting_key_condition(ConditionCheck::Membership {
            expected_membership: true,
            values: ["foo".into(), "baz".into()].into(),
        });
        assert!(condition.eval(&subject(Some("foo"))));
        assert!(condition.eval(&subject(Some("baz"))));
        assert!(!condition.eval(&subject(Some("bar"))));
        assert!(!condition.eval(&subject(None)));
    }

    #[test]
    fn targeting_key_not_one_of() {
        let condition = targeting_key_condition(ConditionCheck::Membership {
            expected_membership: false,
            values: ["foo".into()].into(),
        });
        assert!(!condition.eval(&subject(Some("foo"))));
        assert!(condition.eval(&subject(Some("bar"))));
        assert!(!condition.eval(&subject(None)));
    }

    #[test]
    fn targeting_key_matches() {
        let condition = targeting_key_condition(ConditionCheck::Regex {
            expected_match: true,
            regex: "^user-".try_into().unwrap(),
        });
        assert!(condition.eval(&subject(Some("user-1"))));
        assert!(!condition.eval(&subject(Some("admin-1"))));
        assert!(!condition.eval(&subject(None)));
    }

    #[test]
    fn targeting_key_not_matches() {
        let condition = targeting_key_condition(ConditionCheck::Regex {
            expected_match: false,
            regex: "^user-".try_into().unwrap(),
        });
        assert!(!condition.eval(&subject(Some("user-1"))));
        assert!(condition.eval(&subject(Some("admin-1"))));
        assert!(!condition.eval(&subject(None)));
    }

    #[test]
    fn targeting_key_is_null() {
        let is_null = targeting_key_condition(ConditionCheck::Null {
            expected_null: true,
        });
        assert!(!is_null.eval(&subject(Some("user-1"))));
        assert!(is_null.eval(&subject(None)));

        let is_not_null = targeting_key_condition(ConditionCheck::Null {
            expected_null: false,
        });
        assert!(is_not_null.eval(&subject(Some("user-1"))));
        assert!(!is_not_null.eval(&subject(None)));
    }

    /// The scan that `ONE_OF` and `NOT_ONE_OF` ran before the membership index.
    fn scan_membership(
        expected_membership: bool,
        values: &[Box<str>],
        attribute: Option<&Attribute>,
    ) -> bool {
        (|| {
            let s = attribute?.coerce_to_string()?;
            let s = s.as_ref();
            Some(values.iter().any(|it| it.as_ref() == s) == expected_membership)
        })()
        .unwrap_or(false)
    }

    /// Random lists of numeric and other strings against string, number, boolean, null and absent
    /// attributes: the index answers exactly as the scan.
    #[cfg_attr(miri, ignore = "pure rule-matching logic; no unsafe in path")]
    #[test]
    fn membership_index_matches_scan() {
        let numbers = [
            0.0,
            -0.0,
            42.0,
            -42.0,
            0.1,
            4.2,
            1e15,
            1e16,
            1e21,
            1e300,
            5e-324,
            f64::MAX,
            f64::MIN_POSITIVE,
            9_007_199_254_740_993.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ];
        // Separated by `|`; the first value is the empty string.
        let mut pool: Vec<String> =
            "|0|-0|00|042|42|42.0|4.2e1| 42 |+42|-42|0.1|.1|4.2|NaN|nan|inf|\
            -inf|Infinity|true|false|True|null|1e21|acct-00001|ACCT-00001|é|日本"
                .split('|')
                .map(String::from)
                .collect();
        pool.extend(numbers.iter().map(|n| n.to_string()));

        let mut rng = fastrand::Rng::with_seed(0x5eed_0f0e);
        let random_string = |rng: &mut fastrand::Rng| match rng.u8(0..4) {
            0 => format!("{}", rng.u32(0..2000)),
            1 => format!("acct-{:05}", rng.u32(0..2000)),
            2 => format!("{}", rng.f64() * 1000.0),
            _ => pool[rng.usize(0..pool.len())].clone(),
        };

        let mut attributes: Vec<Option<Attribute>> = vec![
            None,
            Some(Attribute::from(true)),
            Some(Attribute::from(false)),
            Some(serde_json::from_str("null").unwrap()),
        ];
        attributes.extend(numbers.iter().map(|&n| Some(Attribute::from(n))));
        // Miri interprets every probe; a few lists still cover the table code under it.
        let lists = if cfg!(miri) { 5 } else { 4_000 };
        let mut lookups = 0usize;
        for _ in 0..lists {
            let len = match rng.u8(0..4) {
                0 => rng.usize(0..3),
                1 | 2 => rng.usize(0..40),
                _ => rng.usize(0..400),
            };
            let values: Box<[Box<str>]> = (0..len)
                .map(|_| Box::from(random_string(&mut rng).as_str()))
                .collect();
            let mut probes = attributes.clone();
            for _ in 0..16 {
                probes.push(Some(Attribute::from(random_string(&mut rng))));
                probes.push(Some(Attribute::from(f64::from(rng.u32(0..2000)))));
                probes.push(Some(Attribute::from(rng.f64() * 1000.0)));
            }
            if let Some(value) = values.first() {
                probes.push(Some(Attribute::from(value.as_ref())));
            }
            if let Some(value) = values.last() {
                probes.push(Some(Attribute::from(value.as_ref())));
            }
            for expected_membership in [true, false] {
                let check = ConditionCheck::Membership {
                    expected_membership,
                    values: values.clone().into(),
                };
                for attribute in &probes {
                    assert_eq!(
                        check.eval(attribute.as_ref()),
                        scan_membership(expected_membership, &values, attribute.as_ref()),
                        "expected_membership={expected_membership} attribute={attribute:?} values={values:?}"
                    );
                    lookups += 1;
                }
            }
        }
        // Each list has at least 69 probes, evaluated with both operators.
        assert!(lookups >= lists * 138, "{lookups} lookups");
    }

    #[cfg_attr(miri, ignore = "pure rule-matching logic; no unsafe in path")]
    #[test]
    fn membership_parses_into_an_index_and_round_trips() {
        for (json, indexed) in [
            (
                r#"{"attribute":"a","operator":"ONE_OF","value":["x","y"]}"#,
                true,
            ),
            (
                r#"{"attribute":"a","operator":"NOT_ONE_OF","value":["x","y","x"]}"#,
                true,
            ),
            (
                r#"{"attribute":"a","operator":"ONE_OF","value":["x"]}"#,
                false,
            ),
            (r#"{"attribute":"a","operator":"ONE_OF","value":[]}"#, false),
        ] {
            let condition: Condition = serde_json::from_str(json).unwrap();
            let ConditionCheck::Membership { values, .. } = &condition.check else {
                panic!("not a membership condition: {json}");
            };
            assert_eq!(values.is_indexed(), indexed, "{json}");
            let round_trip: serde_json::Value = serde_json::to_value(&condition).unwrap();
            let original: serde_json::Value = serde_json::from_str(json).unwrap();
            assert_eq!(round_trip["value"], original["value"], "{json}");
            assert_eq!(round_trip["operator"], original["operator"], "{json}");
        }
    }

    #[cfg_attr(miri, ignore = "pure rule-matching logic; no unsafe in path")]
    #[test]
    fn one_of_number_formats_without_exponent() {
        let check = ConditionCheck::Membership {
            expected_membership: true,
            values: [1e300.to_string().into(), "5e-324".into(), "-0".into()].into(),
        };
        assert!(check.eval(Some(&1e300.into())));
        assert!(!check.eval(Some(&5e-324.into())));
        assert!(check.eval(Some(&(-0.0).into())));
        assert!(!check.eval(Some(&0.0.into())));
    }
}
