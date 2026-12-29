// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::expr_defs::{
    BinaryComparison, CollectionMatch, CollectionSource, Condition, DslPart, NumberSource,
    Reference, StringComparison, StringSource, Value,
};
use crate::{
    CaptureConfiguration, CaptureExpression, DslString, EvaluateAt, FilterList, InBodyLocation,
    LiveDebuggingData, LogProbe, MetricKind, MetricProbe, Probe, ProbeCondition, ProbeTarget,
    ProbeType, ProbeValue, ServiceConfiguration, SourceLine, SpanDecorationProbe, SpanProbe,
    SpanProbeDecoration, SpanProbeTarget,
};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer};
use std::fmt::{Display, Formatter};

pub fn parse(json: &str) -> anyhow::Result<LiveDebuggingData> {
    let parsed: RawTopLevelItem = serde_json::from_str(json)?;
    fn err<T>(result: Result<T, (&'static str, RawExpr)>) -> anyhow::Result<T> {
        result.map_err(|(str, expr)| anyhow::format_err!("{str}: {expr}"))
    }
    Ok(match parsed.r#type {
        ContentType::ServiceConfiguration => {
            LiveDebuggingData::ServiceConfiguration(ServiceConfiguration {
                id: parsed.id,
                allow: parsed.allow.unwrap_or_default(),
                deny: parsed.deny.unwrap_or_default(),
                sampling_snapshots_per_second: parsed
                    .sampling
                    .map(|s| s.snapshots_per_second)
                    .unwrap_or(5000.0),
            })
        }
        probe_type => LiveDebuggingData::Probe({
            let mut probe = Probe {
                id: parsed.id,
                version: parsed.version.unwrap_or(0),
                language: parsed.language,
                tags: parsed.tags.unwrap_or_default(),
                target: {
                    let target = parsed
                        .r#where
                        .ok_or_else(|| anyhow::format_err!("Missing where for Probe"))?;
                    ProbeTarget {
                        type_name: target.type_name,
                        method_name: target.method_name,
                        source_file: target.source_file.map(|file| file.replace('\\', "/")),
                        signature: target.signature,
                        lines: {
                            let mut lines = vec![];
                            for line in target.lines.unwrap_or_default() {
                                lines.push(line.parse()?);
                            }
                            lines
                        },
                        in_body_location: target.in_body_location.unwrap_or(InBodyLocation::None),
                    }
                },
                evaluate_at: parsed.evaluate_at.unwrap_or(EvaluateAt::Exit),
                probe: match probe_type {
                    ContentType::MetricProbe => ProbeType::Metric(MetricProbe {
                        kind: parsed
                            .kind
                            .ok_or_else(|| anyhow::format_err!("Missing kind for MetricProbe"))?,
                        name: parsed
                            .metric_name
                            .ok_or_else(|| anyhow::format_err!("Missing name for MetricProbe"))?,
                        value: ProbeValue(err(parsed
                            .value
                            .unwrap_or(Expression {
                                json: RawExpr::Number(1f64),
                            })
                            .json
                            .try_into())?),
                    }),
                    ContentType::LogProbe => ProbeType::Log(LogProbe {
                        segments: err(parsed
                            .segments
                            .ok_or_else(|| anyhow::format_err!("Missing segments for LogProbe"))?
                            .try_into())?,
                        when: ProbeCondition(
                            err(parsed.when.map(|expr| expr.json.try_into()).transpose())?
                                .unwrap_or(Condition::Always),
                        ),
                        capture: parsed.capture.unwrap_or_default(),
                        capture_snapshot: parsed.capture_snapshot.unwrap_or(false),
                        // Capturing probes default to one snapshot per second, plain log lines to
                        // 5000.
                        sampling_snapshots_per_second: parsed.sampling.map_or(
                            if parsed.capture_snapshot.unwrap_or(false)
                                || parsed
                                    .capture_expressions
                                    .as_ref()
                                    .is_some_and(|exprs| !exprs.is_empty())
                            {
                                1.0
                            } else {
                                5000.0
                            },
                            |s| s.snapshots_per_second,
                        ),
                        capture_expressions: {
                            let mut exprs = vec![];
                            for raw in parsed.capture_expressions.unwrap_or_default() {
                                exprs.push(CaptureExpression {
                                    name: raw.name,
                                    expr: ProbeValue(err(raw.expr.json.try_into())?),
                                    capture: raw.capture.unwrap_or_default(),
                                });
                            }
                            exprs
                        },
                    }),
                    ContentType::SpanProbe => ProbeType::Span(SpanProbe {}),
                    ContentType::SpanDecorationProbe => {
                        ProbeType::SpanDecoration(SpanDecorationProbe {
                            target: parsed.target_span.unwrap_or(SpanProbeTarget::Active),
                            decorations: {
                                let mut decorations = vec![];
                                for decoration in parsed.decorations.ok_or_else(|| {
                                    anyhow::format_err!(
                                        "Missing decorations for SpanDecorationProbe"
                                    )
                                })? {
                                    decorations.push(SpanProbeDecoration {
                                        condition: ProbeCondition(
                                            err(decoration
                                                .when
                                                .map(|expr| expr.json.try_into())
                                                .transpose())?
                                            .unwrap_or(Condition::Always),
                                        ),
                                        tags: {
                                            let mut tags = vec![];
                                            for tag in decoration.tags {
                                                tags.push((
                                                    tag.name,
                                                    err(tag.value.segments.try_into())?,
                                                ));
                                            }
                                            tags
                                        },
                                    })
                                }
                                decorations
                            },
                        })
                    }
                    _ => unreachable!(),
                },
            };
            if probe.target.method_name.is_none() && !probe.target.lines.is_empty() {
                // Line probes evaluate before the line unless explicitly asked to evaluate after
                // it.
                probe.evaluate_at = parsed.evaluate_at.unwrap_or(EvaluateAt::Entry);
            } else if matches!(
                probe.probe,
                ProbeType::Log(LogProbe {
                    when: ProbeCondition(Condition::Always),
                    capture_snapshot: true,
                    ..
                })
            ) {
                // Unconditional snapshot method probes always capture their entry context (for
                // arguments). Probes with capture_expressions only are evaluated at exit so locals
                // are available.
                probe.evaluate_at = EvaluateAt::Entry;
            }
            probe
        }),
    })
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum ContentType {
    MetricProbe,
    LogProbe,
    SpanProbe,
    SpanDecorationProbe,
    ServiceConfiguration,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTopLevelItem {
    r#type: ContentType,
    id: String,
    version: Option<u64>,
    language: Option<String>,
    r#where: Option<ProbeWhere>,
    when: Option<Expression>,
    tags: Option<Vec<String>>,
    segments: Option<Vec<RawSegment>>,
    capture_snapshot: Option<bool>,
    capture: Option<CaptureConfiguration>,
    kind: Option<MetricKind>,
    decorations: Option<Vec<RawSpanProbeDecoration>>,
    metric_name: Option<String>,
    value: Option<Expression>,
    evaluate_at: Option<EvaluateAt>,
    allow: Option<FilterList>,
    deny: Option<FilterList>,
    sampling: Option<RawSampling>,
    target_span: Option<SpanProbeTarget>,
    capture_expressions: Option<Vec<RawCaptureExpression>>,
}

/// The `sampling` object of a probe or of the service configuration.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSampling {
    /// The snapshot rate limit, in snapshots per second.
    #[serde(deserialize_with = "deserialize_snapshots_per_second")]
    snapshots_per_second: f64,
}

/// Read a `snapshotsPerSecond` rate, which may be fractional and must be finite and
/// non-negative.
fn deserialize_snapshots_per_second<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<f64, D::Error> {
    let rate = f64::deserialize(deserializer)?;
    if rate.is_finite() && rate >= 0.0 {
        Ok(rate)
    } else {
        Err(D::Error::custom(format_args!(
            "snapshotsPerSecond must be a finite non-negative number, got {rate}"
        )))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProbeWhere {
    type_name: Option<String>,
    method_name: Option<String>,
    source_file: Option<String>,
    signature: Option<String>,
    lines: Option<Vec<RawSourceLine>>,
    in_body_location: Option<InBodyLocation>,
}

/// A `where.lines` entry, which tracers send as either a string or a bare integer.
#[derive(Deserialize)]
#[serde(untagged)]
enum RawSourceLine {
    Number(u32),
    String(String),
}

impl RawSourceLine {
    fn parse(self) -> anyhow::Result<SourceLine> {
        let invalid =
            |line: &dyn Display| anyhow::format_err!("'{line}' is not a valid Probe line target");
        let line = match self {
            RawSourceLine::Number(line) => SourceLine {
                from: line,
                till: line,
            },
            RawSourceLine::String(str) => {
                let parse = |part: &str| part.trim().parse::<u32>().map_err(|_| invalid(&str));
                match str.split_once('-') {
                    Some((from, till)) => SourceLine {
                        from: parse(from)?,
                        till: parse(till)?,
                    },
                    None => {
                        let line = parse(&str)?;
                        SourceLine {
                            from: line,
                            till: line,
                        }
                    }
                }
            }
        };
        if line.from == 0 || line.till < line.from {
            return Err(invalid(&line));
        }
        Ok(line)
    }
}

#[derive(Deserialize)]
struct RawCaptureExpression {
    name: String,
    expr: Expression,
    capture: Option<CaptureConfiguration>,
}

#[derive(Deserialize)]
struct Expression {
    json: RawExpr,
}

#[derive(Deserialize)]
struct RawSpanProbeDecoration {
    when: Option<Expression>,
    tags: Vec<RawSpanProbeDecorationTag>,
}

#[derive(Deserialize)]
struct RawSpanProbeDecorationTag {
    name: String,
    value: RawSegments,
}

#[derive(Deserialize)]
struct RawSegments {
    segments: Vec<RawSegment>,
}

#[derive(Deserialize)]
struct RawSegmentString {
    str: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
#[serde(rename_all = "camelCase")]
enum RawSegment {
    Str(RawSegmentString),
    Expr(Expression),
}

impl TryInto<CollectionSource> for RawExpr {
    type Error = (&'static str, RawExpr);

    fn try_into(self) -> Result<CollectionSource, Self::Error> {
        let result: Result<CollectionSource, RawExpr> = self.try_into()?;
        result.or_else(|expr| Ok(CollectionSource::Reference(expr.try_into()?)))
    }
}

impl TryInto<Result<CollectionSource, RawExpr>> for RawExpr {
    type Error = (&'static str, RawExpr);

    fn try_into(self) -> Result<Result<CollectionSource, RawExpr>, Self::Error> {
        Ok(Ok(match self {
            RawExpr::Expr(Some(RawExprValue::Filter([source, cond]))) => {
                CollectionSource::FilterOperator(Box::new((
                    (*source).try_into()?,
                    (*cond).try_into()?,
                )))
            }
            expr => return Ok(Err(expr)),
        }))
    }
}

impl TryInto<Reference> for RawExpr {
    type Error = (&'static str, RawExpr);

    fn try_into(self) -> Result<Reference, Self::Error> {
        Ok(match self {
            RawExpr::Expr(Some(RawExprValue::Ref(identifier))) => match identifier.as_str() {
                "@it" => Reference::IteratorVariable,
                "@key" => Reference::IteratorKey,
                "@value" => Reference::IteratorValue,
                _ => Reference::Base(identifier),
            },
            RawExpr::Expr(Some(RawExprValue::Index([source, index]))) => {
                Reference::Index(Box::new(((*source).try_into()?, (*index).try_into()?)))
            }
            RawExpr::Expr(Some(RawExprValue::Getmember([source, member]))) => {
                Reference::Nested(Box::new(((*source).try_into()?, (*member).try_into()?)))
            }
            expr => return Err(("Found unexpected value for a reference", expr)),
        })
    }
}

impl TryInto<Condition> for RawExpr {
    type Error = (&'static str, RawExpr);

    fn try_into(self) -> Result<Condition, Self::Error> {
        let result: Result<Condition, RawExpr> = self.try_into()?;
        result.map_err(|expr| ("Found unexpected value for a condition", expr))
    }
}

impl TryInto<Result<Condition, RawExpr>> for RawExpr {
    type Error = (&'static str, RawExpr);

    fn try_into(self) -> Result<Result<Condition, RawExpr>, Self::Error> {
        Ok(Ok(match self {
            RawExpr::Bool(true) => Condition::Always,
            RawExpr::Bool(false) => Condition::Never,
            RawExpr::Expr(None) => Condition::Never,
            RawExpr::Expr(Some(RawExprValue::Or([a, b]))) => {
                Condition::Disjunction(Box::new(((*a).try_into()?, (*b).try_into()?)))
            }
            RawExpr::Expr(Some(RawExprValue::And([a, b]))) => {
                Condition::Conjunction(Box::new(((*a).try_into()?, (*b).try_into()?)))
            }
            RawExpr::Expr(Some(RawExprValue::Not(a))) => {
                Condition::Negation(Box::new((*a).try_into()?))
            }
            RawExpr::Expr(Some(RawExprValue::Eq([a, b]))) => Condition::BinaryComparison(
                (*a).try_into()?,
                BinaryComparison::Equals,
                (*b).try_into()?,
            ),
            RawExpr::Expr(Some(RawExprValue::Ne([a, b]))) => Condition::BinaryComparison(
                (*a).try_into()?,
                BinaryComparison::NotEquals,
                (*b).try_into()?,
            ),
            RawExpr::Expr(Some(RawExprValue::Gt([a, b]))) => Condition::BinaryComparison(
                (*a).try_into()?,
                BinaryComparison::GreaterThan,
                (*b).try_into()?,
            ),
            RawExpr::Expr(Some(RawExprValue::Ge([a, b]))) => Condition::BinaryComparison(
                (*a).try_into()?,
                BinaryComparison::GreaterOrEquals,
                (*b).try_into()?,
            ),
            RawExpr::Expr(Some(RawExprValue::Lt([a, b]))) => Condition::BinaryComparison(
                (*a).try_into()?,
                BinaryComparison::LowerThan,
                (*b).try_into()?,
            ),
            RawExpr::Expr(Some(RawExprValue::Le([a, b]))) => Condition::BinaryComparison(
                (*a).try_into()?,
                BinaryComparison::LowerOrEquals,
                (*b).try_into()?,
            ),
            RawExpr::Expr(Some(RawExprValue::StartsWith((source, value)))) => {
                Condition::StringComparison(
                    StringComparison::StartsWith,
                    (*source).try_into()?,
                    value,
                )
            }
            RawExpr::Expr(Some(RawExprValue::EndsWith((source, value)))) => {
                Condition::StringComparison(
                    StringComparison::EndsWith,
                    (*source).try_into()?,
                    value,
                )
            }
            RawExpr::Expr(Some(RawExprValue::Contains((source, value)))) => {
                Condition::StringComparison(
                    StringComparison::Contains,
                    (*source).try_into()?,
                    value,
                )
            }
            RawExpr::Expr(Some(RawExprValue::Matches((source, value)))) => {
                Condition::StringComparison(StringComparison::Matches, (*source).try_into()?, value)
            }
            RawExpr::Expr(Some(RawExprValue::Any([a, b]))) => Condition::CollectionMatch(
                CollectionMatch::Any,
                (*a).try_into()?,
                Box::new((*b).try_into()?),
            ),
            RawExpr::Expr(Some(RawExprValue::All([a, b]))) => Condition::CollectionMatch(
                CollectionMatch::All,
                (*a).try_into()?,
                Box::new((*b).try_into()?),
            ),
            RawExpr::Expr(Some(RawExprValue::Instanceof((source, name)))) => {
                Condition::Instanceof((*source).try_into()?, name)
            }
            RawExpr::Expr(Some(RawExprValue::IsUndefined(source))) => Condition::Negation(
                Box::new(Condition::IsDefinedReference((*source).try_into()?)),
            ),
            RawExpr::Expr(Some(RawExprValue::IsDefined(source))) => {
                Condition::IsDefinedReference((*source).try_into()?)
            }
            RawExpr::Expr(Some(RawExprValue::IsEmpty(source))) => {
                Condition::IsEmptyReference((*source).try_into()?)
            }
            expr => return Ok(Err(expr)),
        }))
    }
}

impl TryInto<NumberSource> for RawExpr {
    type Error = (&'static str, RawExpr);

    fn try_into(self) -> Result<NumberSource, Self::Error> {
        let result: Result<NumberSource, RawExpr> = self.try_into()?;
        result.or_else(|expr| Ok(NumberSource::Reference(expr.try_into()?)))
    }
}

impl TryInto<Result<NumberSource, RawExpr>> for RawExpr {
    type Error = (&'static str, RawExpr);

    fn try_into(self) -> Result<Result<NumberSource, RawExpr>, Self::Error> {
        Ok(Ok(match self {
            RawExpr::Number(num) => NumberSource::Number(num),
            RawExpr::Expr(Some(RawExprValue::Count(source)))
            | RawExpr::Expr(Some(RawExprValue::Len(source))) => {
                NumberSource::CollectionSize((*source).try_into()?)
            }
            expr => return Ok(Err(expr)),
        }))
    }
}

impl TryInto<StringSource> for RawExpr {
    type Error = (&'static str, RawExpr);

    fn try_into(self) -> Result<StringSource, Self::Error> {
        let result: Result<StringSource, RawExpr> = self.try_into()?;
        result.or_else(|expr| Ok(StringSource::Reference(expr.try_into()?)))
    }
}

impl TryInto<Result<StringSource, RawExpr>> for RawExpr {
    type Error = (&'static str, RawExpr);

    fn try_into(self) -> Result<Result<StringSource, RawExpr>, Self::Error> {
        Ok(Ok(match self {
            RawExpr::String(str) => StringSource::String(str),
            RawExpr::Expr(None) => StringSource::Null,
            RawExpr::Expr(Some(RawExprValue::Substring([source, start, end]))) => {
                StringSource::Substring(Box::new((
                    (*source).try_into()?,
                    (*start).try_into()?,
                    (*end).try_into()?,
                )))
            }
            expr => return Ok(Err(expr)),
        }))
    }
}

impl TryInto<Value> for RawExpr {
    type Error = (&'static str, RawExpr);

    fn try_into(self) -> Result<Value, Self::Error> {
        let string: Result<StringSource, _> = self.try_into()?;
        Ok(match string {
            Ok(string) => Value::String(string),
            Err(expr) => {
                let num: Result<NumberSource, _> = expr.try_into()?;
                match num {
                    Ok(num) => Value::Number(num),
                    Err(expr) => {
                        let num: Result<Condition, _> = expr.try_into()?;
                        match num {
                            Ok(num) => Value::Bool(Box::new(num)),
                            Err(expr) => Value::String(StringSource::Reference(expr.try_into()?)),
                        }
                    }
                }
            }
        })
    }
}

impl TryInto<DslString> for Vec<RawSegment> {
    type Error = (&'static str, RawExpr);

    fn try_into(self) -> Result<DslString, Self::Error> {
        let mut dsl_parts = vec![];
        for segment in self {
            dsl_parts.push(match segment {
                RawSegment::Str(str) => DslPart::String(str.str),
                RawSegment::Expr(expr) => match expr.json.try_into()? {
                    Ok(reference) => DslPart::Ref(reference),
                    Err(expr) => DslPart::Value(expr.try_into()?),
                },
            });
        }
        Ok(DslString(dsl_parts))
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawExpr {
    Bool(bool),
    String(String),
    Number(f64),
    Expr(Option<RawExprValue>),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum RawExprValue {
    Ref(String),
    Any([Box<RawExpr>; 2]),
    All([Box<RawExpr>; 2]),
    Or([Box<RawExpr>; 2]),
    And([Box<RawExpr>; 2]),
    Eq([Box<RawExpr>; 2]),
    Ne([Box<RawExpr>; 2]),
    Lt([Box<RawExpr>; 2]),
    Le([Box<RawExpr>; 2]),
    Gt([Box<RawExpr>; 2]),
    Ge([Box<RawExpr>; 2]),
    Contains((Box<RawExpr>, String)),
    Matches((Box<RawExpr>, String)),
    StartsWith((Box<RawExpr>, String)),
    EndsWith((Box<RawExpr>, String)),
    Filter([Box<RawExpr>; 2]),
    Getmember([Box<RawExpr>; 2]),
    Not(Box<RawExpr>),
    Count(Box<RawExpr>),
    IsEmpty(Box<RawExpr>),
    IsDefined(Box<RawExpr>),
    IsUndefined(Box<RawExpr>),
    Len(Box<RawExpr>),
    Instanceof((Box<RawExpr>, String)),
    Index([Box<RawExpr>; 2]),
    Substring([Box<RawExpr>; 3]),
}

impl Display for RawExpr {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            RawExpr::Bool(true) => f.write_str("true"),
            RawExpr::Bool(false) => f.write_str("false"),
            RawExpr::String(s) => write!(f, "\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")),
            RawExpr::Number(n) => n.fmt(f),
            RawExpr::Expr(None) => f.write_str("null"),
            RawExpr::Expr(Some(RawExprValue::Ref(id))) => id.fmt(f),
            RawExpr::Expr(Some(RawExprValue::Any([a, b]))) => write!(f, "any({a}, {b})"),
            RawExpr::Expr(Some(RawExprValue::All([a, b]))) => write!(f, "all({a}, {b})"),
            RawExpr::Expr(Some(RawExprValue::Or([a, b]))) => write!(f, "{a} || {b}"),
            RawExpr::Expr(Some(RawExprValue::And([a, b]))) => write!(f, "{a} && {b}"),
            RawExpr::Expr(Some(RawExprValue::Eq([a, b]))) => write!(f, "{a} == {b}"),
            RawExpr::Expr(Some(RawExprValue::Ne([a, b]))) => write!(f, "{a} != {b}"),
            RawExpr::Expr(Some(RawExprValue::Lt([a, b]))) => write!(f, "{a} < {b}"),
            RawExpr::Expr(Some(RawExprValue::Le([a, b]))) => write!(f, "{a} <= {b}"),
            RawExpr::Expr(Some(RawExprValue::Gt([a, b]))) => write!(f, "{a} > {b}"),
            RawExpr::Expr(Some(RawExprValue::Ge([a, b]))) => write!(f, "{a} >= {b}"),
            RawExpr::Expr(Some(RawExprValue::Contains((src, str)))) => {
                write!(f, "contains({src}, {str})")
            }
            RawExpr::Expr(Some(RawExprValue::Matches((src, str)))) => {
                write!(f, "matches({src}, {str})")
            }
            RawExpr::Expr(Some(RawExprValue::StartsWith((src, str)))) => {
                write!(f, "startsWith({src}, {str})")
            }
            RawExpr::Expr(Some(RawExprValue::EndsWith((src, str)))) => {
                write!(f, "endsWith({src}, {str})")
            }
            RawExpr::Expr(Some(RawExprValue::Filter([a, b]))) => write!(f, "filter({a}, {b})"),
            RawExpr::Expr(Some(RawExprValue::Getmember([a, b]))) => {
                if let RawExpr::String(ref s) = **b {
                    write!(f, "{a}.{s}")
                } else {
                    write!(f, "{a}.{b}")
                }
            }
            RawExpr::Expr(Some(RawExprValue::Not(a))) => write!(f, "!{a}"),
            RawExpr::Expr(Some(RawExprValue::Count(a))) => write!(f, "count({a})"),
            RawExpr::Expr(Some(RawExprValue::IsEmpty(a))) => write!(f, "isEmpty({a})"),
            RawExpr::Expr(Some(RawExprValue::IsDefined(a))) => write!(f, "isDefined({a})"),
            RawExpr::Expr(Some(RawExprValue::IsUndefined(a))) => write!(f, "isUndefined({a})"),
            RawExpr::Expr(Some(RawExprValue::Len(a))) => write!(f, "len({a})"),
            RawExpr::Expr(Some(RawExprValue::Instanceof((src, class)))) => {
                write!(f, "instanceof({src}, {class})")
            }
            RawExpr::Expr(Some(RawExprValue::Index([a, b]))) => write!(f, "{a}[{b}]"),
            RawExpr::Expr(Some(RawExprValue::Substring([src, start, end]))) => {
                write!(f, "substring({src}, {start}, {end})")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        CaptureConfiguration, EvaluateAt, LiveDebuggingData, LogProbe, MetricKind, MetricProbe,
        Probe, ProbeType, SourceLine, SpanDecorationProbe, SpanProbeTarget, parse_json,
    };

    #[cfg_attr(miri, ignore = "no unsafe in path; pure serde deserialization")]
    #[test]
    fn test_spandecoration_probe_deserialize() {
        let json = r#"
{
  "id": "2142910d-d2ff-4679-85cc-bfc317d74e8f",
  "version": 42,
  "type": "SPAN_DECORATION_PROBE",
  "language": "java",
  "tags": ["foo:bar", "baz:baaz"],
  "where": {
    "typeName": "VetController",
    "methodName": "showVetList"
  },
  "targetSpan": "ACTIVE",
  "decorations": [{
    "when": {
      "dsl": "field1 > 10",
      "json": {
        "gt": [{"ref": "field1"}, 10]
      }
    },
    "tags": [{
      "name": "transactions",
      "value": {
        "template": "{transactions.id}-{filter(transactions, startsWith(@it.status, 2))}",
        "segments": [{
          "dsl": "transactions.id",
          "json": {
            "getmember": [{"ref": "transactions"}, "id"]
          }
        }, {
          "str": "-"
        }, {
          "dsl": "filter(transactions, startsWith(@it[\"status\"], 2))",
          "json": {
            "filter": [{"ref": "transaction"}, {
              "startsWith": [
                {
                  "index": [{"ref": "@it"}, "status"]
                },
                "2"
              ]
            }]
          }
        }]
      }
    }]
 }, {
    "when": {
      "dsl": "!(obj == null)",
      "json": {
        "not": {"eq": [{"ref": "obj"}, null]}
      }
    },
    "tags": [{
      "name": "value",
      "value": {
        "template": "{substring(arr[obj.key], 0, len(@return))}",
        "segments": [{
          "dsl": "obj.value",
          "json": {
            "substring": [
              {"index": [{"ref": "arr"}, {"getmember": [{"ref": "obj"}, "key"]}]},
              0,
              {"len": {"ref": "@return"}}
            ]
          }
        }]
      }
    }]
  }]
}
"#;

        let parsed = parse_json(json).unwrap();
        if let LiveDebuggingData::Probe(Probe {
            id,
            version,
            language,
            tags,
            target,
            evaluate_at,
            probe:
                ProbeType::SpanDecoration(SpanDecorationProbe {
                    target: probe_target,
                    decorations,
                }),
        }) = parsed
        {
            assert_eq!(id, "2142910d-d2ff-4679-85cc-bfc317d74e8f");
            assert_eq!(version, 42);
            assert_eq!(language, Some("java".to_string()));
            assert_eq!(tags, vec!["foo:bar".to_string(), "baz:baaz".to_string()]);
            assert_eq!(target.method_name, Some("showVetList".to_string()));
            assert!(matches!(evaluate_at, EvaluateAt::Exit));
            assert!(matches!(probe_target, SpanProbeTarget::Active));
            assert_eq!(decorations[0].condition.to_string(), "field1 > 10");
            let (tag, expr) = &decorations[0].tags[0];
            assert_eq!(tag, "transactions");
            assert_eq!(
                expr.to_string(),
                r#"{transactions.id}-{filter(transaction, startsWith(@it["status"], 2))}"#
            );
            assert_eq!(decorations[1].condition.to_string(), "!(obj == null)");
            let (tag, expr) = &decorations[1].tags[0];
            assert_eq!(tag, "value");
            assert_eq!(
                expr.to_string(),
                r#"{substring(arr[obj.key], 0, len(@return))}"#
            );
        } else {
            unreachable!();
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure serde deserialization")]
    #[test]
    fn test_log_probe_deserialize() {
        let json = r#"
{
  "id": "2142910d-d2ff-4679-85cc-bfc317d74e8f",
  "version": 42,
  "type": "LOG_PROBE",
  "language": "java",
  "tags": ["foo:bar", "baz:baaz"],
  "evaluateAt": "ENTRY",
  "where": {
    "typeName": "VetController",
    "methodName": "showVetList"
  },
  "template": "Id of transaction: {transactionId}",
  "segments": [{
      "str": "Id of transaction: "
    }, {
      "dsl": "transactionId",
      "json": {"ref": "transactionId"}
    }
  ],
  "captureSnapshot": true,
  "when": {
    "dsl": "(@duration > 500 && (!(isDefined(myField)) && localVar1.field1.field2 != 15)) || (isEmpty(this.collectionField) || any(this.collectionField, { isEmpty(@it.name) }))",
    "json": {
      "or": [{
        "and": [{
          "gt": [{"ref": "@duration"}, 500]
        }, {
          "and": [{
            "not": {
              "isDefined": {"ref": "myField"}
            }
          }, {
            "ne": [
              {
                "getmember": [
                  {
                    "getmember": [{"ref": "localVar1"}, "field1"]
                  },
                  "field2"
                ]
              },
              15
            ]
          }]
        }]
      }, {
        "or": [{
          "isEmpty": {"ref": "this.collectionField"}
        }, {
          "any": [{
            "ref": "this.collectionField"
          }, {
             "isEmpty": { "ref": "@it.name" }
          }]
        }]
      }]
    }
  },
  "capture": {
    "maxReferenceDepth": 3,
    "maxCollectionSize": 1,
    "maxLength": 255,
    "maxFieldCount": 20
  },
  "sampling": {
    "snapshotsPerSecond": 10
  }
}
"#;

        let parsed = parse_json(json).unwrap();
        if let LiveDebuggingData::Probe(Probe {
            evaluate_at,
            probe:
                ProbeType::Log(LogProbe {
                    segments,
                    when,
                    capture:
                        CaptureConfiguration {
                            max_reference_depth,
                            max_collection_size,
                            max_length,
                            max_field_count,
                        },
                    capture_snapshot,
                    sampling_snapshots_per_second,
                    ..
                }),
            ..
        }) = parsed
        {
            assert!(matches!(evaluate_at, EvaluateAt::Entry));
            assert_eq!(segments.to_string(), "Id of transaction: {transactionId}");
            assert_eq!(
                when.to_string(),
                "(@duration > 500 && !isDefined(myField) && localVar1.field1.field2 != 15) || isEmpty(this.collectionField) || any(this.collectionField, isEmpty(@it.name))"
            );
            assert_eq!(max_reference_depth, 3);
            assert_eq!(max_collection_size, 1);
            assert_eq!(max_length, 255);
            assert_eq!(max_field_count, 20);
            assert_eq!(sampling_snapshots_per_second, 10.0);
            assert!(capture_snapshot);
        } else {
            unreachable!();
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure serde deserialization")]
    #[test]
    fn test_metric_probe_deserialize() {
        let json = r#"
{
  "id": "2142910d-d2ff-4679-85cc-bfc317d74e8f",
  "version": 42,
  "type": "METRIC_PROBE",
  "language": "java",
  "tags": ["foo:bar", "baz:baaz"],
  "where": {
    "typeName": "VetController",
    "methodName": "showVetList"
  },
  "evaluateAt": "EXIT",
  "metricName": "showVetList.callcount",
  "kind": "COUNT",
  "value": {
    "dsl": "arg",
    "json": {"ref": "arg"}
  }
}
"#;

        let parsed = parse_json(json).unwrap();
        if let LiveDebuggingData::Probe(Probe {
            evaluate_at,
            probe: ProbeType::Metric(MetricProbe { kind, name, value }),
            ..
        }) = parsed
        {
            assert!(matches!(evaluate_at, EvaluateAt::Exit));
            assert!(matches!(kind, MetricKind::Count));
            assert_eq!(name, "showVetList.callcount");
            assert_eq!(value.to_string(), "arg");
        } else {
            unreachable!();
        }
    }

    fn line_probe_json(where_lines: &str, extra: &str) -> String {
        format!(
            r#"{{
  "id": "line-probe",
  "type": "LOG_PROBE",
  "language": "php",
  "where": {{ "sourceFile": "src\\Controller\\Foo.php", "lines": {where_lines} }},
  "segments": []{extra}
}}"#
        )
    }

    fn parse_line_probe(where_lines: &str, extra: &str) -> anyhow::Result<Probe> {
        match parse_json(&line_probe_json(where_lines, extra))? {
            LiveDebuggingData::Probe(probe) => Ok(probe),
            LiveDebuggingData::ServiceConfiguration(_) => unreachable!(),
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure serde deserialization")]
    #[test]
    fn test_line_probe_lines_accept_strings_ints_and_ranges() {
        let probe = parse_line_probe(r#"["10", 12, "20-25", " 30 - 31 "]"#, "").unwrap();
        assert_eq!(
            probe.target.lines,
            vec![
                SourceLine { from: 10, till: 10 },
                SourceLine { from: 12, till: 12 },
                SourceLine { from: 20, till: 25 },
                SourceLine { from: 30, till: 31 },
            ]
        );
        let rendered: Vec<String> = probe.target.lines.iter().map(|l| l.to_string()).collect();
        assert_eq!(rendered, vec!["10", "12", "20-25", "30-31"]);
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure serde deserialization")]
    #[test]
    fn test_line_probe_lines_reject_invalid() {
        for lines in [r#"["0"]"#, r#"["9-3"]"#, r#"["a"]"#, r#"["5-"]"#, r#"[0]"#] {
            let err = parse_line_probe(lines, "").unwrap_err();
            assert!(
                err.to_string().contains("is not a valid Probe line target"),
                "{lines}: {err}"
            );
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure serde deserialization")]
    #[test]
    fn test_line_probe_source_file_normalized() {
        let probe = parse_line_probe(r#"["10"]"#, "").unwrap();
        assert_eq!(
            probe.target.source_file.as_deref(),
            Some("src/Controller/Foo.php")
        );
    }

    fn log_probe_rate(extra: &str) -> anyhow::Result<f64> {
        match parse_line_probe(r#"["10"]"#, extra)?.probe {
            ProbeType::Log(LogProbe {
                sampling_snapshots_per_second,
                ..
            }) => Ok(sampling_snapshots_per_second),
            _ => unreachable!(),
        }
    }

    fn service_configuration_rate(extra: &str) -> f64 {
        let json = format!(r#"{{"id": "service", "type": "SERVICE_CONFIGURATION"{extra}}}"#);
        match parse_json(&json).unwrap() {
            LiveDebuggingData::ServiceConfiguration(config) => config.sampling_snapshots_per_second,
            LiveDebuggingData::Probe(_) => unreachable!(),
        }
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure serde deserialization")]
    #[test]
    fn test_log_probe_sampling_defaults() {
        let rate = |extra: &str| log_probe_rate(extra).unwrap();
        assert_eq!(rate(""), 5000.0);
        assert_eq!(rate(r#", "captureSnapshot": true"#), 1.0);
        assert_eq!(
            rate(r#", "captureExpressions": [{"name": "x", "expr": {"json": {"ref": "x"}}}]"#),
            1.0
        );
        assert_eq!(rate(r#", "captureExpressions": []"#), 5000.0);
        assert_eq!(
            rate(r#", "captureSnapshot": true, "sampling": {"snapshotsPerSecond": 100}"#),
            100.0
        );
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure serde deserialization")]
    #[test]
    fn test_log_probe_sampling_accepts_fractional_and_whole_number_float_rates() {
        let rate = |value: &str| {
            let extra = format!(r#", "sampling": {{"snapshotsPerSecond": {value}}}"#);
            log_probe_rate(&extra).unwrap()
        };
        assert_eq!(rate("0.5"), 0.5);
        assert_eq!(rate("2.5"), 2.5);
        assert_eq!(rate("2.0"), 2.0);
        assert_eq!(rate("0"), 0.0);
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure serde deserialization")]
    #[test]
    fn test_log_probe_sampling_rejects_negative_rates() {
        let err = log_probe_rate(r#", "sampling": {"snapshotsPerSecond": -0.5}"#).unwrap_err();
        assert!(
            err.to_string()
                .contains("snapshotsPerSecond must be a finite non-negative number, got -0.5"),
            "{err}"
        );
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure serde deserialization")]
    #[test]
    fn test_service_configuration_sampling_accepts_fractional_rates_and_defaults_to_5000() {
        assert_eq!(service_configuration_rate(""), 5000.0);
        assert_eq!(
            service_configuration_rate(r#", "sampling": {"snapshotsPerSecond": 0.25}"#),
            0.25
        );
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure serde deserialization")]
    #[test]
    fn test_line_probe_evaluate_at_defaults_to_entry() {
        let probe = parse_line_probe(r#"["10"]"#, "").unwrap();
        assert!(matches!(probe.evaluate_at, EvaluateAt::Entry));

        let probe = parse_line_probe(r#"["10"]"#, r#", "evaluateAt": "EXIT""#).unwrap();
        assert!(matches!(probe.evaluate_at, EvaluateAt::Exit));

        // The unconditional-snapshot override is for method probes only.
        let probe = parse_line_probe(
            r#"["10"]"#,
            r#", "evaluateAt": "EXIT", "captureSnapshot": true"#,
        )
        .unwrap();
        assert!(matches!(probe.evaluate_at, EvaluateAt::Exit));
    }
}
