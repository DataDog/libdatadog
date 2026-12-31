// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use chrono::{DateTime, Utc};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use crate::rules_based::{
    Configuration, EvaluationContext, ExpectedFlagType, Str, Timestamp,
    error::EvaluationError,
    timestamp::OptOutTimestamp,
    ufc::{
        Allocation, Assignment, AssignmentReason, CompiledFlagsConfig, ConditionCheck, Flag, Shard,
        Split,
    },
};

const DEFAULT_MAX_DEPENDENCY_DEPTH: u16 = 10;

/// Selects how a subject's opt-out timestamp affects exposure-logging allocations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExperimentationOptOutMode {
    /// Ignore the opt-out attribute.
    #[default]
    Disabled,
    /// Exclude all exposure-logging allocations immediately.
    Immediate,
    /// Exclude allocations activated at or after opt-out, or with unknown activation.
    FutureExperimentsOnly,
}

/// Controls optional behavior for one evaluation. The SDK resolves configuration.
#[derive(Clone, Copy, Debug, Default)]
pub struct EvaluationOptions {
    /// Honor the subject's `dd_experimentation_opt_out_at` timestamp.
    pub experimentation_opt_out_mode: ExperimentationOptOutMode,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ExperimentationExclusion {
    #[default]
    None,
    Immediate,
    ActivatedAtOrAfter(Timestamp),
}

#[cfg(test)]
thread_local! {
    static EXCLUSION_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl ExperimentationExclusion {
    fn excludes(self, allocation: &Allocation) -> bool {
        #[cfg(test)]
        EXCLUSION_CALLS.with(|calls| calls.set(calls.get() + 1));
        if !allocation.do_log {
            return false;
        }
        match self {
            Self::None => false,
            Self::Immediate => true,
            Self::ActivatedAtOrAfter(cutoff) => allocation
                .randomization_activated_at
                .is_none_or(|activation| activation >= cutoff),
        }
    }
}

impl EvaluationOptions {
    fn experimentation_exclusion(
        self,
        context: &EvaluationContext,
    ) -> Result<ExperimentationExclusion, EvaluationError> {
        if self.experimentation_opt_out_mode == ExperimentationOptOutMode::Disabled {
            return Ok(ExperimentationExclusion::None);
        }
        let Some(attribute) = context.get_attribute("dd_experimentation_opt_out_at") else {
            return Ok(ExperimentationExclusion::None);
        };
        let Some(timestamp) = attribute.as_str() else {
            return Err(EvaluationError::InvalidContext);
        };
        let cutoff = OptOutTimestamp::parse(timestamp)
            .map_err(|_| EvaluationError::InvalidContext)?
            .0;
        Ok(match self.experimentation_opt_out_mode {
            ExperimentationOptOutMode::Disabled => ExperimentationExclusion::None,
            ExperimentationOptOutMode::Immediate => ExperimentationExclusion::Immediate,
            ExperimentationOptOutMode::FutureExperimentsOnly => {
                ExperimentationExclusion::ActivatedAtOrAfter(cutoff)
            }
        })
    }
}

/// Evaluate the specified feature flag for the given subject and return assigned variation and
/// an optional assignment event for logging.
pub fn get_assignment(
    configuration: Option<&Configuration>,
    flag_key: &str,
    subject: &EvaluationContext,
    expected_type: ExpectedFlagType,
    now: DateTime<Utc>,
) -> Result<Assignment, EvaluationError> {
    let Some(config) = configuration else {
        tracing::trace!(
            flag_key,
            targeting_key = traced_targeting_key(subject, false).as_deref(),
            "returning default assignment because of: {}",
            EvaluationError::ConfigurationMissing
        );
        return Err(EvaluationError::ConfigurationMissing);
    };

    config.eval_flag(flag_key, subject, expected_type, now)
}

/// The targeting key for trace events, protected like `flagevaluation` output unless the
/// configuration opts in to full evaluation data. Tracing evaluates it only for enabled events.
fn traced_targeting_key(context: &EvaluationContext, full_data: bool) -> Option<Cow<'_, str>> {
    let key = context.targeting_key()?.as_str();
    Some(if full_data {
        Cow::Borrowed(key)
    } else {
        Cow::Owned(crate::privacy::protected_targeting_key(key))
    })
}

impl Configuration {
    pub fn eval_flag(
        &self,
        flag_key: &str,
        context: &EvaluationContext,
        expected_type: ExpectedFlagType,
        now: DateTime<Utc>,
    ) -> Result<Assignment, EvaluationError> {
        self.eval_flag_with_options(
            flag_key,
            context,
            expected_type,
            now,
            EvaluationOptions::default(),
        )
    }

    /// Evaluate a flag with SDK-selected behavior. No environment is read here.
    pub fn eval_flag_with_options(
        &self,
        flag_key: &str,
        context: &EvaluationContext,
        expected_type: ExpectedFlagType,
        now: DateTime<Utc>,
        options: EvaluationOptions,
    ) -> Result<Assignment, EvaluationError> {
        self.eval_flag_with_trace(flag_key, context, expected_type, now, options)
            .result
    }

    /// Evaluate with the prerequisite records needed for SDK evaluation and exposure logging.
    /// Records exclude the requested root flag and occur once per evaluated prerequisite.
    /// An unsuccessful root has no eligible prerequisite exposures. SDKs must additionally
    /// honor each assignment's `do_log`, consent, and exposure deduplication policy.
    pub fn eval_flag_with_trace(
        &self,
        flag_key: &str,
        context: &EvaluationContext,
        expected_type: ExpectedFlagType,
        now: DateTime<Utc>,
        options: EvaluationOptions,
    ) -> EvaluationResult {
        let trace = self.eval_flag_with_trace_impl(flag_key, context, expected_type, now, options);
        let full_data = self.observe_full_evaluation_data();
        match &trace.result {
            Ok(assignment) => {
                tracing::trace!(
                    flag_key,
                    targeting_key = traced_targeting_key(context, full_data).as_deref(),
                    assignment = ?assignment.value,
                    "evaluated a flag"
                );
            }

            Err(err) => {
                tracing::trace!(
                    flag_key,
                    targeting_key = traced_targeting_key(context, full_data).as_deref(),
                    "returning default assignment because of: {err}"
                );
            }
        }

        trace
    }

    fn eval_flag_with_trace_impl(
        &self,
        flag_key: &str,
        context: &EvaluationContext,
        expected_type: ExpectedFlagType,
        now: DateTime<Utc>,
        options: EvaluationOptions,
    ) -> EvaluationResult {
        let exclusion = match options.experimentation_exclusion(context) {
            Ok(exclusion) => exclusion,
            Err(error) => {
                return EvaluationResult::from_error(error);
            }
        };
        // Most evaluations have no dependencies. Preserve their allocation-only path rather
        // than initializing memoization and exposure bookkeeping for every SDK call.
        match self.flags.compiled.get_flag(flag_key) {
            Ok(flag) if !flag.has_dependencies => {
                return EvaluationResult {
                    result: flag.evaluate_independent(context, expected_type, now, exclusion),
                    evaluations: Vec::new(),
                };
            }
            Err(error) => {
                return EvaluationResult::from_error(error);
            }
            Ok(_) => {}
        }
        let mut session = EvaluationSession {
            config: &self.flags.compiled,
            root_key: flag_key,
            context,
            now,
            exclusion,
            max_dependency_depth: None,
            active: HashSet::new(),
            provenance: Vec::new(),
            memo: HashMap::new(),
            evaluations: Vec::new(),
        };
        let evaluated = session.evaluate_flag(flag_key, expected_type, 0);
        if let Ok(root) = &evaluated {
            let mut pending = vec![root.provenance];
            let mut visited = HashSet::new();
            let mut exposed = HashSet::new();
            while let Some(index) = pending.pop() {
                if visited.insert(index) {
                    let (key, children) = &session.provenance[index];
                    exposed.insert(key.clone());
                    pending.extend(children);
                }
            }
            for record in &mut session.evaluations {
                record.exposure_eligible = exposed.contains(&record.flag_key);
            }
        }
        EvaluationResult {
            result: evaluated.map(|result| result.assignment),
            evaluations: session.evaluations,
        }
    }
}

/// One requested evaluation and the prerequisites it actually evaluated.
#[derive(Debug)]
#[non_exhaustive]
pub struct EvaluationResult {
    /// The requested flag's result; SDKs return their caller default on failure.
    pub result: Result<Assignment, EvaluationError>,
    /// Unique prerequisite evaluations, in completion order; excludes the root.
    pub evaluations: Vec<EvaluationRecord>,
}

impl EvaluationResult {
    /// Construct a failed root evaluation without prerequisite records.
    pub fn from_error(error: EvaluationError) -> Self {
        Self {
            result: Err(error),
            evaluations: Vec::new(),
        }
    }
}

/// Telemetry for a prerequisite reached within one root evaluation.
#[derive(Debug)]
#[non_exhaustive]
pub struct EvaluationRecord {
    /// Key of the evaluated prerequisite.
    pub flag_key: Str,
    /// The prerequisite result, including failures.
    pub result: Result<Assignment, EvaluationError>,
    /// Whether this result belongs to the root's successful assignment path.
    /// This does not override `do_log` or the SDK's ordinary exposure policy.
    pub exposure_eligible: bool,
}

#[derive(Clone)]
struct EvaluatedFlag {
    assignment: Assignment,
    // Includes all reached branches, even rejected rules, to keep memoization depth-safe.
    height: u16,
    // Only dependencies on the selected rule/split path, not every successful evaluation.
    provenance: usize,
}

struct EvaluationSession<'a> {
    config: &'a CompiledFlagsConfig,
    root_key: &'a str,
    context: &'a EvaluationContext,
    now: Timestamp,
    exclusion: ExperimentationExclusion,
    max_dependency_depth: Option<u16>,
    active: HashSet<Str>,
    // Arena of selected-path edges; memo entries share indices, never transitive sets.
    provenance: Vec<(Str, Vec<usize>)>,
    memo: HashMap<Str, EvaluatedFlag>,
    evaluations: Vec<EvaluationRecord>,
}

impl CompiledFlagsConfig {
    fn get_flag(&self, flag_key: &str) -> Result<&Flag, EvaluationError> {
        self.flags
            .get(flag_key)
            .ok_or(EvaluationError::FlagUnrecognizedOrDisabled)?
            .as_ref()
            .map_err(Clone::clone)
    }
}

impl Flag {
    fn validate(
        &self,
        expected_type: ExpectedFlagType,
        exclusion: ExperimentationExclusion,
    ) -> Result<(), EvaluationError> {
        if matches!(exclusion, ExperimentationExclusion::ActivatedAtOrAfter(_))
            && self.has_invalid_activation
        {
            return Err(EvaluationError::FlagConfigurationInvalid);
        }
        if !expected_type.is_compatible(self.variation_type.into()) {
            return Err(EvaluationError::TypeMismatch {
                expected: expected_type,
                found: self.variation_type.into(),
            });
        }
        Ok(())
    }

    fn evaluate_independent(
        &self,
        context: &EvaluationContext,
        expected_type: ExpectedFlagType,
        now: Timestamp,
        exclusion: ExperimentationExclusion,
    ) -> Result<Assignment, EvaluationError> {
        self.validate(expected_type, exclusion)?;
        for allocation in &self.allocations {
            if !allocation.is_active(now, exclusion) {
                continue;
            }
            if !allocation.rules.is_empty()
                && !allocation.rules.iter().any(|rule| rule.eval(context))
            {
                continue;
            }
            if let Some(split) = allocation.find_split(context)? {
                return Ok(allocation.assignment(split));
            }
        }
        Err(EvaluationError::DefaultAllocationNull)
    }
}

// Each frame holds the loop cursors that recursive calls would otherwise leave on the
// caller's stack. A dependency suspends its parent's current condition until completion.
struct EvaluationFrame<'a> {
    key: Str,
    flag: &'a Flag,
    depth: u16,
    allocation: usize,
    allocation_started: bool,
    rule: usize,
    condition: usize,
    height: u16,
    exposures: Vec<usize>,
}

enum FrameStep {
    Dependency { key: Str, limit: u16 },
    Complete(EvaluatedFlag),
}

impl<'a> EvaluationFrame<'a> {
    fn new(key: Str, flag: &'a Flag, depth: u16) -> Self {
        Self {
            key,
            flag,
            depth,
            allocation: 0,
            allocation_started: false,
            rule: 0,
            condition: 0,
            height: 0,
            exposures: Vec::new(),
        }
    }

    fn next_allocation(&mut self) {
        self.allocation += 1;
        self.allocation_started = false;
        self.rule = 0;
        self.condition = 0;
        self.exposures.clear();
    }

    fn next_rule(&mut self) {
        self.rule += 1;
        self.condition = 0;
        self.exposures.clear();
    }

    fn advance(
        &mut self,
        session: &mut EvaluationSession<'_>,
        mut dependency: Option<Result<EvaluatedFlag, EvaluationError>>,
    ) -> Result<FrameStep, EvaluationError> {
        while let Some(allocation) = self.flag.allocations.get(self.allocation) {
            if !self.allocation_started {
                if !allocation.is_active(session.now, session.exclusion) {
                    self.next_allocation();
                    continue;
                }
                self.allocation_started = true;
            }
            if !allocation.rules.is_empty() {
                let Some(rule) = allocation.rules.get(self.rule) else {
                    self.next_allocation();
                    continue;
                };
                if let Some(condition) = rule.conditions.get(self.condition) {
                    let matched = if let ConditionCheck::FlagEvaluation {
                        key,
                        expected_membership,
                        values,
                    } = &condition.check
                    {
                        let Some(result) = dependency.take() else {
                            // Resolve the limit only for dependency conditions actually reached.
                            return Ok(FrameStep::Dependency {
                                key: key.clone(),
                                limit: session.dependency_depth_limit(),
                            });
                        };
                        let result = result.map_err(|source| {
                            EvaluationError::DependencyEvaluationFailed {
                                flag_key: key.clone(),
                                source: source.into(),
                            }
                        })?;
                        // Retain visited height even if this condition or a later one rejects
                        // the rule, so memoized results cannot bypass the depth guard.
                        self.height = self.height.max(1 + result.height);
                        let matched = values.iter().any(|value| {
                            value.as_ref() == result.assignment.variation_key.as_str()
                        }) == *expected_membership;
                        if matched {
                            self.exposures.push(result.provenance);
                        }
                        matched
                    } else {
                        condition.eval(session.context)
                    };
                    if matched {
                        self.condition += 1;
                    } else {
                        self.next_rule();
                    }
                    continue;
                }
            }
            let Some(split) = allocation.find_split(session.context)? else {
                self.next_allocation();
                continue;
            };
            let provenance = session.provenance.len();
            session
                .provenance
                .push((self.key.clone(), std::mem::take(&mut self.exposures)));
            return Ok(FrameStep::Complete(EvaluatedFlag {
                assignment: allocation.assignment(split),
                height: self.height,
                provenance,
            }));
        }
        Err(EvaluationError::DefaultAllocationNull)
    }
}

impl EvaluationSession<'_> {
    fn evaluate_flag(
        &mut self,
        flag_key: &str,
        expected_type: ExpectedFlagType,
        depth: u16,
    ) -> Result<EvaluatedFlag, EvaluationError> {
        let flag = self.config.get_flag(flag_key)?;
        flag.validate(expected_type, self.exclusion)?;
        let mut stack = vec![EvaluationFrame::new(flag_key.into(), flag, depth)];
        let mut dependency = None;
        while let Some(mut frame) = stack.pop() {
            let result = match frame.advance(self, dependency.take()) {
                Ok(FrameStep::Dependency { key, limit }) => {
                    let depth = frame.depth + 1;
                    stack.push(frame);
                    match self.resolve_dependency(&key, depth, limit) {
                        Ok(Some(result)) => dependency = Some(Ok(result)),
                        Err(error) => dependency = Some(Err(error)),
                        Ok(None) => {
                            let flag = self.config.get_flag(&key).and_then(|flag| {
                                flag.validate(ExpectedFlagType::Any, self.exclusion)?;
                                Ok(flag)
                            });
                            match flag {
                                Ok(flag) => {
                                    self.active.insert(key.clone());
                                    stack.push(EvaluationFrame::new(key, flag, depth));
                                }
                                Err(error) => {
                                    dependency = Some(self.complete_dependency(key, Err(error)));
                                }
                            }
                        }
                    }
                    continue;
                }
                Ok(FrameStep::Complete(result)) => Ok(result),
                Err(error) => Err(error),
            };
            if frame.depth == 0 {
                return result;
            }
            self.active.remove(&frame.key);
            dependency = Some(self.complete_dependency(frame.key, result));
        }
        // The root frame always returns above, including when evaluation fails.
        Err(EvaluationError::DefaultAllocationNull)
    }

    fn dependency_depth_limit(&mut self) -> u16 {
        if let Some(limit) = self.max_dependency_depth {
            return limit;
        }
        let limit = match &self.config.max_dependency_depth {
            None => DEFAULT_MAX_DEPENDENCY_DEPTH,
            Some(value) => {
                let depth = value
                    .as_f64()
                    .filter(|depth| depth.fract() == 0.0 && (0.0..=255.0).contains(depth));
                if let Some(depth) = depth {
                    // The checked value is an integer in 0..=255, so this conversion is lossless.
                    depth as u16
                } else {
                    tracing::debug!(
                        "Invalid evaluatorParams.maxDependencyDepth; using default of {DEFAULT_MAX_DEPENDENCY_DEPTH}"
                    );
                    DEFAULT_MAX_DEPENDENCY_DEPTH
                }
            }
        };
        self.max_dependency_depth = Some(limit);
        limit
    }

    fn resolve_dependency(
        &mut self,
        key: &Str,
        depth: u16,
        limit: u16,
    ) -> Result<Option<EvaluatedFlag>, EvaluationError> {
        if depth > limit {
            if key.as_str() != self.root_key
                && !self.active.contains(key)
                && !self.memo.contains_key(key)
            {
                self.evaluations.push(EvaluationRecord {
                    flag_key: key.clone(),
                    result: Err(EvaluationError::DependencyDepthExceeded),
                    exposure_eligible: false,
                });
            }
            return Err(EvaluationError::DependencyDepthExceeded);
        }
        if key.as_str() == self.root_key || self.active.contains(key) {
            return Err(EvaluationError::DependencyCycle);
        }
        if let Some(result) = self.memo.get(key) {
            if depth + result.height > limit {
                return Err(EvaluationError::DependencyDepthExceeded);
            }
            return Ok(Some(result.clone()));
        }
        Ok(None)
    }

    fn complete_dependency(
        &mut self,
        key: Str,
        result: Result<EvaluatedFlag, EvaluationError>,
    ) -> Result<EvaluatedFlag, EvaluationError> {
        let result = result.and_then(|result| {
            if result.assignment.variation_key.is_empty() {
                Err(EvaluationError::DefaultAllocationNull)
            } else {
                Ok(result)
            }
        });
        self.evaluations.push(EvaluationRecord {
            flag_key: key.clone(),
            result: result
                .as_ref()
                .map(|result| result.assignment.clone())
                .map_err(Clone::clone),
            exposure_eligible: false,
        });
        if let Ok(result) = &result {
            self.memo.insert(key, result.clone());
        }
        result
    }
}

impl Allocation {
    fn is_active(&self, now: Timestamp, exclusion: ExperimentationExclusion) -> bool {
        !(exclusion != ExperimentationExclusion::None && exclusion.excludes(self)
            || self.start_at.is_some_and(|t| now < t)
            || self.end_at.is_some_and(|t| {
                if self.end_at_exclusive {
                    now >= t
                } else {
                    now > t
                }
            }))
    }

    fn assignment(&self, split: &Split) -> Assignment {
        Assignment {
            value: split.value.clone(),
            variation_key: split.variation_key.clone(),
            allocation_key: self.key.clone(),
            reason: self.assignment_reason(split),
            serial_id: split.serial_id,
            do_log: self.do_log,
            features: split.features.clone(),
        }
    }

    /// An explicit split reason (`protobufReason`) takes precedence. Otherwise, the reason
    /// depends only on the allocation's rules and dates and on whether the selected split
    /// declares shards. Full-range shards count as shards even when compilation drops
    /// them, and the number of splits does not matter.
    fn assignment_reason(&self, split: &Split) -> AssignmentReason {
        if let Some(reason) = split.reason {
            return reason;
        }
        let has_time_bounds = self.start_at.is_some() || self.end_at.is_some();
        if !self.rules.is_empty() {
            AssignmentReason::TargetingMatch
        } else if split.has_shards {
            AssignmentReason::Split
        } else if has_time_bounds {
            AssignmentReason::Default
        } else {
            AssignmentReason::Static
        }
    }

    fn find_split(&self, subject: &EvaluationContext) -> Result<Option<&Split>, EvaluationError> {
        let targeting_key = subject.targeting_key().map(|it| it.as_str());

        for split in &self.splits {
            if split.matches(targeting_key)? {
                return Ok(Some(split));
            }
        }

        Ok(None)
    }
}

impl Split {
    /// Return `true` if `targeting_key` matches the given split.
    ///
    /// To match a split, subject must match all underlying shards.
    fn matches(&self, targeting_key: Option<&str>) -> Result<bool, EvaluationError> {
        if self.shards.is_empty() {
            return Ok(true);
        }

        let Some(targeting_key) = targeting_key else {
            return Err(EvaluationError::TargetingKeyMissing);
        };

        Ok(self.shards.iter().all(|shard| shard.matches(targeting_key)))
    }
}

impl Shard {
    /// Return `true` if `targeting_key` matches the given shard.
    fn matches(&self, targeting_key: &str) -> bool {
        let h = self.sharder.shard(&[targeting_key]);

        self.ranges.iter().any(|range| range.contains(h))
    }
}

#[cfg(test)]
mod opt_out_tests {
    use super::*;
    use crate::rules_based::{Attribute, Str, UniversalFlagConfig};
    use serde_json::json;
    use std::{collections::HashMap, sync::Arc};

    fn context(value: Option<serde_json::Value>) -> EvaluationContext {
        let mut attributes = HashMap::<Str, Attribute>::new();
        if let Some(value) = value {
            attributes.insert(
                "dd_experimentation_opt_out_at".into(),
                serde_json::from_value(value).unwrap(),
            );
        }
        EvaluationContext::new(None, Arc::new(attributes))
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; opt-out timestamp validation logic")]
    #[test]
    fn opt_out_timestamp_validation_and_disabled_mode() {
        let immediate = EvaluationOptions {
            experimentation_opt_out_mode: ExperimentationOptOutMode::Immediate,
        };
        for (value, expected) in [
            (None, Ok(false)),
            (Some(json!("2026-10-19T12:00:00Z")), Ok(true)),
            (Some(json!("2099-01-01T00:00:00.123456789+05:30")), Ok(true)),
            (Some(json!(null)), Err(EvaluationError::InvalidContext)),
            (Some(json!(true)), Err(EvaluationError::InvalidContext)),
            (Some(json!(123)), Err(EvaluationError::InvalidContext)),
            (Some(json!("")), Err(EvaluationError::InvalidContext)),
            (
                Some(json!("2026-02-30T00:00:00Z")),
                Err(EvaluationError::InvalidContext),
            ),
            (
                Some(json!("2026-10-19T12:00:00")),
                Err(EvaluationError::InvalidContext),
            ),
        ] {
            let subject = context(value.clone());
            assert_eq!(
                immediate
                    .experimentation_exclusion(&subject)
                    .map(|value| value != ExperimentationExclusion::None),
                expected,
                "{value:?}"
            );
            assert_eq!(
                EvaluationOptions::default().experimentation_exclusion(&subject),
                Ok(ExperimentationExclusion::None)
            );
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; opt-out timestamp validation logic")]
    #[test]
    fn opt_out_timestamp_syntax_is_explicit_and_errors_are_redacted() {
        let immediate = EvaluationOptions {
            experimentation_opt_out_mode: ExperimentationOptOutMode::Immediate,
        };
        for (timestamp, accepted) in [
            ("2026-10-19T12:00:00Z", true),
            ("2099-01-01T00:00:00.123456789+05:30", true),
            ("2026-10-19 12:00:00Z", false),
            ("2026-10-19t12:00:00z", true),
            ("2016-12-31T23:59:60Z", false),
            ("2026-10-19T1:00:00Z", false),
            ("2026-10-19T12:00:00,123Z", false),
            ("2026-10-19T12:00:00+24:00", false),
            ("2026-02-30T00:00:00Z", false),
            ("2026-10-19T12:00:00", false),
            ("private-invalid-timestamp", false),
            ("", false),
        ] {
            let result = immediate.experimentation_exclusion(&context(Some(json!(timestamp))));
            let expected = if accepted {
                Ok(ExperimentationExclusion::Immediate)
            } else {
                Err(EvaluationError::InvalidContext)
            };
            assert_eq!(result, expected, "{timestamp:?}");
            if let Err(error) = result {
                assert!(!error.to_string().contains(timestamp) || timestamp.is_empty());
            }
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; opt-out timestamp validation logic")]
    #[test]
    fn opt_out_skips_before_targeting_and_preserves_ordinary_fallback() {
        let config = Configuration::from_server_response(
            UniversalFlagConfig::from_json(serde_json::to_vec(&json!({
                "createdAt": "2026-10-19T00:00:00Z",
                "environment": {"name": "test"},
                "flags": {"feature": {
                    "key": "feature",
                    "enabled": true,
                    "variationType": "BOOLEAN",
                    "variations": {
                        "on": {"key": "on", "value": true},
                        "off": {"key": "off", "value": false}
                    },
                    "allocations": [{
                        "key": "experiment",
                        "splits": [{"variationKey": "on", "shards": [{
                            "salt": "test", "totalShards": 10000, "ranges": [{"start": 0, "end": 5000}]
                        }]}]
                    }, {
                        "key": "ordinary", "doLog": false,
                        "splits": [{"variationKey": "off", "shards": []}]
                    }]
                }}
            })).unwrap()).unwrap()
        );
        let subject = context(Some(json!("2026-10-19T00:00:00Z")));
        // Missing targeting key would fail in the first allocation if it ran.
        assert_eq!(
            config
                .eval_flag("feature", &subject, ExpectedFlagType::Boolean, Utc::now())
                .unwrap_err(),
            EvaluationError::TargetingKeyMissing,
        );
        let assignment = config
            .eval_flag_with_options(
                "feature",
                &subject,
                ExpectedFlagType::Boolean,
                Utc::now(),
                EvaluationOptions {
                    experimentation_opt_out_mode: ExperimentationOptOutMode::Immediate,
                },
            )
            .unwrap();
        assert_eq!(assignment.allocation_key.as_str(), "ordinary");
        assert_eq!(assignment.value.variation_value(), json!(false));
        assert!(!assignment.do_log);
    }

    fn future_configuration(activation: serde_json::Value) -> Configuration {
        let mut flag = json!({
            "key": "feature", "enabled": true, "variationType": "BOOLEAN",
            "variations": {
                "on": {"key": "on", "value": true},
                "off": {"key": "off", "value": false}
            },
            "allocations": [{
                "key": "experiment", "doLog": true,
                "randomizationActivatedAt": activation,
                "splits": [{"variationKey": "on", "shards": [], "serialId": 7}]
            }, {
                "key": "ordinary", "doLog": false,
                "splits": [{"variationKey": "off", "shards": [], "serialId": 8}]
            }]
        });
        let original = flag.clone();
        flag["key"] = json!("neighbor");
        flag["allocations"][0]["randomizationActivatedAt"] = serde_json::Value::Null;
        Configuration::from_server_response(
            UniversalFlagConfig::from_json(
                serde_json::to_vec(&json!({
                    "createdAt": "2026-10-19T00:00:00Z",
                    "environment": {"name": "test"},
                    "flags": {"feature": original, "neighbor": flag}
                }))
                .unwrap(),
            )
            .unwrap(),
        )
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; opt-out timestamp validation logic")]
    #[test]
    fn future_cutoff_preserves_precision_and_exposure_selection() {
        let subject = context(Some(json!("2026-10-19T12:00:00Z")));
        for (activation, eligible) in [
            (json!("2026-10-19T11:59:59.999999999Z"), true),
            (json!("2026-10-19T12:00:00Z"), false),
            (json!("2026-10-19T12:00:00.000000001Z"), false),
            (json!("2026-10-19T17:30:00+05:30"), false),
            (serde_json::Value::Null, false),
        ] {
            let config = future_configuration(activation.clone());
            for mode in [
                ExperimentationOptOutMode::Disabled,
                ExperimentationOptOutMode::Immediate,
                ExperimentationOptOutMode::FutureExperimentsOnly,
            ] {
                let options = EvaluationOptions {
                    experimentation_opt_out_mode: mode,
                };
                let expected = mode == ExperimentationOptOutMode::Disabled
                    || (mode == ExperimentationOptOutMode::FutureExperimentsOnly && eligible);
                let result = config
                    .eval_flag_with_options(
                        "feature",
                        &subject,
                        ExpectedFlagType::Boolean,
                        Utc::now(),
                        options,
                    )
                    .unwrap();
                assert_eq!(
                    result.value.variation_value(),
                    json!(expected),
                    "{mode:?}: {activation}"
                );
                assert_eq!(result.do_log, expected);
                assert_eq!(
                    result.allocation_key.as_str(),
                    if expected { "experiment" } else { "ordinary" }
                );
                assert_eq!(result.serial_id, Some(if expected { 7 } else { 8 }));
                let eligible_subject = config
                    .eval_flag_with_options(
                        "feature",
                        &context(None),
                        ExpectedFlagType::Boolean,
                        Utc::now(),
                        options,
                    )
                    .unwrap();
                assert!(eligible_subject.do_log);
            }
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; opt-out timestamp validation logic")]
    #[test]
    fn inactive_policy_does_not_call_allocation_exclusion() {
        // D017: observe the production boundary, not a count inferred from the policy.
        let config = future_configuration(json!("2026-10-19T12:00:00Z"));
        for mode in [
            ExperimentationOptOutMode::Disabled,
            ExperimentationOptOutMode::Immediate,
            ExperimentationOptOutMode::FutureExperimentsOnly,
        ] {
            for attribute in [None, Some(json!(true)), Some(json!("2026-10-19T12:00:00Z"))] {
                EXCLUSION_CALLS.with(|calls| calls.set(0));
                let result = config.eval_flag_with_options(
                    "feature",
                    &context(attribute.clone()),
                    ExpectedFlagType::Boolean,
                    Utc::now(),
                    EvaluationOptions {
                        experimentation_opt_out_mode: mode,
                    },
                );
                let calls = EXCLUSION_CALLS.with(|calls| calls.get());
                if mode == ExperimentationOptOutMode::Disabled || attribute.is_none() {
                    assert_eq!(calls, 0);
                    assert!(result.unwrap().do_log);
                } else if attribute == Some(json!(true)) {
                    assert_eq!(calls, 0);
                    assert_eq!(result.unwrap_err(), EvaluationError::InvalidContext);
                } else {
                    assert_eq!(calls, 2);
                    assert!(!result.unwrap().do_log);
                }
            }
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; opt-out timestamp validation logic")]
    #[test]
    fn malformed_activation_is_scoped_to_effective_future_mode() {
        for activation in [json!("bad"), json!(42), json!(true), json!([]), json!({})] {
            let config = future_configuration(activation);
            for mode in [
                ExperimentationOptOutMode::Disabled,
                ExperimentationOptOutMode::Immediate,
                ExperimentationOptOutMode::FutureExperimentsOnly,
            ] {
                let options = EvaluationOptions {
                    experimentation_opt_out_mode: mode,
                };
                for cutoff in [None, Some(json!("2026-10-19T12:00:00Z"))] {
                    let subject = context(cutoff.clone());
                    let result = config.eval_flag_with_options(
                        "feature",
                        &subject,
                        ExpectedFlagType::Boolean,
                        Utc::now(),
                        options,
                    );
                    if mode == ExperimentationOptOutMode::FutureExperimentsOnly && cutoff.is_some()
                    {
                        assert_eq!(
                            result.unwrap_err(),
                            EvaluationError::FlagConfigurationInvalid
                        );
                    } else {
                        let assignment = result.unwrap();
                        assert_eq!(
                            assignment.do_log,
                            mode != ExperimentationOptOutMode::Immediate || cutoff.is_none()
                        );
                    }
                    assert!(
                        config
                            .eval_flag_with_options(
                                "neighbor",
                                &subject,
                                ExpectedFlagType::Boolean,
                                Utc::now(),
                                options,
                            )
                            .is_ok()
                    );
                }
            }
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; opt-out timestamp validation logic")]
    #[test]
    fn future_invalid_context_precedes_flag_lookup() {
        let config = future_configuration(json!("2026-10-19T00:00:00Z"));
        for value in [
            json!(null),
            json!(true),
            json!(42),
            json!(""),
            json!("private-invalid"),
        ] {
            let result = config.eval_flag_with_options(
                "missing",
                &context(Some(value)),
                ExpectedFlagType::Boolean,
                Utc::now(),
                EvaluationOptions {
                    experimentation_opt_out_mode: ExperimentationOptOutMode::FutureExperimentsOnly,
                },
            );
            assert_eq!(result.unwrap_err(), EvaluationError::InvalidContext);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, sync::Arc};

    use super::*;
    use crate::rules_based::{
        AssignmentReason, AssignmentValue, FeatureValue, UniversalFlagConfig,
    };

    #[cfg_attr(miri, ignore = "no unsafe in path; pure allocation selection logic")]
    #[test]
    fn assignment_carries_features_of_selected_split() {
        let config = UniversalFlagConfig::from_json(
            br#"
            {
              "createdAt": "2026-08-11T00:00:00Z",
              "environment": {"name": "test"},
              "flags": {
                "with-features": {
                  "key": "with-features",
                  "enabled": true,
                  "variationType": "STRING",
                  "variations": {"on": {"key": "on", "value": "on"}},
                  "allocations": [{
                    "key": "static",
                    "splits": [{
                      "variationKey": "on",
                      "shards": [],
                      "serialId": 7,
                      "features": [
                        {"key": "holdout.key", "value": "abc", "destinations": ["HOOK"]},
                        {"key": "holdout.fraction", "value": 0.5, "destinations": ["EXPOSURE"]},
                        {"key": "holdout.enabled", "value": false, "destinations": ["HOOK"]}
                      ]
                    }]
                  }]
                },
                "without-features": {
                  "key": "without-features",
                  "enabled": true,
                  "variationType": "STRING",
                  "variations": {"on": {"key": "on", "value": "on"}},
                  "allocations": [{
                    "key": "static",
                    "splits": [{"variationKey": "on", "shards": []}]
                  }]
                }
              }
            }
            "#
            .to_vec(),
        )
        .unwrap();
        let config = Configuration::from_server_response(config);
        let context = EvaluationContext::new(None, Arc::new(HashMap::new()));
        let now = chrono::Utc::now();

        let assignment = config
            .eval_flag("with-features", &context, ExpectedFlagType::String, now)
            .unwrap();
        let features = assignment.features_slice();
        assert_eq!(features.len(), 3);
        assert_eq!(features[0].key.as_str(), "holdout.key");
        assert_eq!(features[0].value, FeatureValue::String("abc".into()));
        assert_eq!(features[0].destinations.len(), 1);
        assert_eq!(features[0].destinations[0].as_str(), "HOOK");
        assert_eq!(features[1].value, FeatureValue::Number(0.5));
        assert_eq!(features[2].value, FeatureValue::Boolean(false));
        assert_eq!(assignment.serial_id, Some(7));

        let assignment = config
            .eval_flag("without-features", &context, ExpectedFlagType::String, now)
            .unwrap();
        assert!(assignment.features.is_none());
        assert!(assignment.features_slice().is_empty());
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure allocation selection logic")]
    #[test]
    fn invalid_flag_does_not_poison_valid_neighbor() {
        let config = UniversalFlagConfig::from_json(
            br#"
            {
              "createdAt": "2026-08-11T00:00:00Z",
              "environment": {"name": "test"},
              "flags": {
                "invalid-regex": {
                  "key": "invalid-regex",
                  "enabled": true,
                  "variationType": "STRING",
                  "variations": {"trap": {"key": "trap", "value": "trap"}},
                  "allocations": [{
                    "key": "invalid",
                    "rules": [{"conditions": [{
                      "attribute": "email",
                      "operator": "MATCHES",
                      "value": "[invalid"
                    }]}],
                    "splits": [{"variationKey": "trap", "shards": []}]
                  }]
                },
                "valid": {
                  "key": "valid",
                  "enabled": true,
                  "variationType": "STRING",
                  "variations": {"on": {"key": "on", "value": "valid"}},
                  "allocations": [{
                    "key": "static",
                    "splits": [{"variationKey": "on", "shards": []}]
                  }]
                }
              }
            }
            "#
            .to_vec(),
        )
        .unwrap();
        let config = Configuration::from_server_response(config);
        let context = EvaluationContext::new(None, Arc::new(HashMap::new()));
        let now = chrono::Utc::now();

        assert_eq!(
            config
                .eval_flag("invalid-regex", &context, ExpectedFlagType::String, now)
                .unwrap_err(),
            EvaluationError::FlagConfigurationInvalid
        );

        let assignment = config
            .eval_flag("valid", &context, ExpectedFlagType::String, now)
            .unwrap();
        assert!(matches!(
            assignment.value,
            AssignmentValue::String(ref value) if value.as_str() == "valid"
        ));
        assert_eq!(assignment.reason, AssignmentReason::Static);
    }

    #[test]
    fn targeting_key_rule_matches_and_keeps_bucketing() {
        let config = UniversalFlagConfig::from_json(
            br#"
            {
              "createdAt": "2026-11-18T00:00:00Z",
              "environment": {"name": "test"},
              "flags": {
                "targeted": {
                  "key": "targeted",
                  "enabled": true,
                  "variationType": "STRING",
                  "variations": {
                    "a": {"key": "a", "value": "a"},
                    "b": {"key": "b", "value": "b"},
                    "fallback": {"key": "fallback", "value": "fallback"}
                  },
                  "allocations": [{
                    "key": "by-targeting-key",
                    "rules": [{"conditions": [{
                      "attribute": "targetingKey",
                      "operator": "NOT_ONE_OF",
                      "value": ["blocked"]
                    }]}],
                    "splits": [
                      {"variationKey": "a", "shards": [{
                        "salt": "split", "totalShards": 10000, "ranges": [{"start": 0, "end": 5000}]
                      }]},
                      {"variationKey": "b", "shards": [{
                        "salt": "split", "totalShards": 10000, "ranges": [{"start": 5000, "end": 10000}]
                      }]}
                    ]
                  }, {
                    "key": "fallback",
                    "splits": [{"variationKey": "fallback", "shards": []}]
                  }]
                },
                "untargeted": {
                  "key": "untargeted",
                  "enabled": true,
                  "variationType": "STRING",
                  "variations": {
                    "a": {"key": "a", "value": "a"},
                    "b": {"key": "b", "value": "b"}
                  },
                  "allocations": [{
                    "key": "split",
                    "splits": [
                      {"variationKey": "a", "shards": [{
                        "salt": "split", "totalShards": 10000, "ranges": [{"start": 0, "end": 5000}]
                      }]},
                      {"variationKey": "b", "shards": [{
                        "salt": "split", "totalShards": 10000, "ranges": [{"start": 5000, "end": 10000}]
                      }]}
                    ]
                  }]
                }
              }
            }
            "#
            .to_vec(),
        )
        .unwrap();
        let config = Configuration::from_server_response(config);
        let now = chrono::Utc::now();
        let eval = |flag: &str, key: Option<&str>| {
            let context = EvaluationContext::new(key.map(Into::into), Arc::new(HashMap::new()));
            config.eval_flag(flag, &context, ExpectedFlagType::String, now)
        };

        for key in ["user-1", "user-2", "user-3", "user-4"] {
            let targeted = eval("targeted", Some(key)).unwrap();
            let untargeted = eval("untargeted", Some(key)).unwrap();
            assert_eq!(targeted.reason, AssignmentReason::TargetingMatch);
            assert_eq!(targeted.variation_key, untargeted.variation_key);
        }

        let blocked = eval("targeted", Some("blocked")).unwrap();
        assert_eq!(blocked.variation_key.as_str(), "fallback");

        let missing = eval("targeted", None).unwrap();
        assert_eq!(missing.variation_key.as_str(), "fallback");
    }

    // Pins the reason rule in this crate, so it does not depend on the fixture submodule pin.
    #[cfg_attr(miri, ignore = "pure allocation selection logic; no unsafe in path")]
    #[test]
    fn assignment_reason_follows_selected_split_shards_and_dates() {
        use serde_json::{Value, json};

        let shards =
            |ranges: Value| json!([{"salt": "reason", "totalShards": 10000, "ranges": ranges}]);
        let full_range = shards(json!([{"start": 0, "end": 10000}]));
        let covering_ranges = shards(json!([
            {"start": 0, "end": 5000},
            {"start": 5000, "end": 10000}
        ]));
        let zero_percent = shards(json!([{"start": 0, "end": 0}]));
        let only = |shards: &Value| json!([{"variationKey": "on", "shards": shards}]);
        let after_zero_percent = json!([
            {"variationKey": "off", "shards": zero_percent},
            {"variationKey": "on", "shards": []}
        ]);
        let start = Some("2020-01-01T00:00:00Z");
        let end = Some("2040-01-01T00:00:00Z");

        // (flag key, startAt, endAt, splits, expected reason)
        let cases = [
            (
                "full-range",
                None,
                None,
                only(&full_range),
                AssignmentReason::Split,
            ),
            (
                "dated-full-range",
                start,
                end,
                only(&full_range),
                AssignmentReason::Split,
            ),
            (
                "dated-covering-ranges",
                start,
                end,
                only(&covering_ranges),
                AssignmentReason::Split,
            ),
            (
                "after-zero-percent",
                None,
                None,
                after_zero_percent.clone(),
                AssignmentReason::Static,
            ),
            (
                "dated-after-zero-percent",
                start,
                end,
                after_zero_percent,
                AssignmentReason::Default,
            ),
            (
                "unsharded",
                None,
                None,
                only(&json!([])),
                AssignmentReason::Static,
            ),
            (
                "start-only",
                start,
                None,
                only(&json!([])),
                AssignmentReason::Default,
            ),
            (
                "end-only",
                None,
                end,
                only(&json!([])),
                AssignmentReason::Default,
            ),
        ];

        let mut flags = serde_json::Map::new();
        for (key, start_at, end_at, splits, _) in &cases {
            let mut allocation = json!({"key": key, "splits": splits, "doLog": true});
            if let Some(start_at) = start_at {
                allocation["startAt"] = json!(start_at);
            }
            if let Some(end_at) = end_at {
                allocation["endAt"] = json!(end_at);
            }
            flags.insert(
                key.to_string(),
                json!({
                    "key": key,
                    "enabled": true,
                    "variationType": "STRING",
                    "variations": {
                        "on": {"key": "on", "value": "on"},
                        "off": {"key": "off", "value": "off"}
                    },
                    "allocations": [allocation]
                }),
            );
        }
        let ufc = json!({
            "createdAt": "2026-08-11T00:00:00Z",
            "environment": {"name": "test"},
            "flags": flags
        });
        let config = Configuration::from_server_response(
            UniversalFlagConfig::from_json(serde_json::to_vec(&ufc).unwrap()).unwrap(),
        );
        let context = EvaluationContext::new(Some("alice".into()), Arc::new(HashMap::new()));
        let now = "2030-01-01T00:00:00Z".parse().unwrap();

        for (key, _, _, _, expected) in cases {
            let assignment = config
                .eval_flag(key, &context, ExpectedFlagType::String, now)
                .unwrap_or_else(|error| panic!("{key}: {error:?}"));
            assert_eq!(assignment.variation_key.as_str(), "on", "{key}");
            assert_eq!(assignment.reason, expected, "{key}");
        }
    }

    #[test]
    fn json_end_at_stays_inclusive_unless_marked_exclusive() {
        use serde_json::json;

        for exclusive in [None, Some(false), Some(true)] {
            let mut allocation = json!({
                "key": "dated",
                "endAt": "2030-01-01T00:00:00Z",
                "splits": [{"variationKey": "on", "shards": []}],
                "doLog": true
            });
            if let Some(exclusive) = exclusive {
                allocation["endAtExclusive"] = json!(exclusive);
            }
            let ufc = json!({
                "createdAt": "2026-08-11T00:00:00Z",
                "environment": {"name": "test"},
                "flags": {"flag": {
                    "key": "flag",
                    "enabled": true,
                    "variationType": "STRING",
                    "variations": {
                        "on": {"key": "on", "value": "on"},
                        "off": {"key": "off", "value": "off"}
                    },
                    "allocations": [
                        allocation,
                        {"key": "fallback", "splits": [{"variationKey": "off", "shards": []}], "doLog": true}
                    ]
                }}
            });
            let config = Configuration::from_server_response(
                UniversalFlagConfig::from_json(serde_json::to_vec(&ufc).unwrap()).unwrap(),
            );
            let context = EvaluationContext::new(None, Arc::new(HashMap::new()));
            let at_end: Timestamp = "2030-01-01T00:00:00Z".parse().unwrap();
            for (offset, selected) in [(-1, true), (0, exclusive != Some(true)), (1, false)] {
                let now = at_end + chrono::Duration::nanoseconds(offset);
                let assignment = config
                    .eval_flag("flag", &context, ExpectedFlagType::String, now)
                    .unwrap();
                assert_eq!(
                    assignment.variation_key.as_str(),
                    if selected { "on" } else { "off" },
                    "exclusive={exclusive:?}, offset={offset}"
                );
                assert_eq!(
                    assignment.allocation_key.as_str(),
                    if selected { "dated" } else { "fallback" },
                    "exclusive={exclusive:?}, offset={offset}"
                );
            }
        }
    }
}
