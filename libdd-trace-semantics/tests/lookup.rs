// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Lookup behavior, ported from the Agent's `pkg/trace/semantics` tests where they apply.

extern crate alloc;

use alloc::borrow::Cow;
use std::collections::HashMap;

use libdd_trace_model::{AttributeRef, AttributeValue, Attributes, StringData};
use libdd_trace_semantics::{
    Concept, LookupValue, lookup_f64, lookup_i64, lookup_str, lookup_value,
};

type V = AttributeValue<StringData>;

fn s(v: &str) -> V {
    V::String(v.to_owned())
}

/// Typed attributes, like a V1 span.
#[derive(Default)]
struct Typed(HashMap<&'static str, V>);

impl Typed {
    fn new<const N: usize>(attrs: [(&'static str, V); N]) -> Self {
        Self(attrs.into_iter().collect())
    }
}

impl Attributes for Typed {
    type Text = String;
    type Bytes = Vec<u8>;
    type Values = StringData;

    fn attribute_str(&self, key: &str) -> Option<&str> {
        self.0.get(key)?.as_str()
    }

    fn attribute_f64(&self, key: &str) -> Option<f64> {
        self.0.get(key)?.as_f64()
    }

    fn attribute_i64(&self, key: &str) -> Option<i64> {
        self.0.get(key)?.as_i64()
    }

    fn attribute(&self, key: &str) -> Option<AttributeRef<'_, StringData>> {
        self.0.get(key).map(Into::into)
    }
}

/// Strings in `meta` and floats in `metrics`, like a v0.4 span.
#[derive(Default)]
struct V04 {
    meta: HashMap<&'static str, &'static str>,
    metrics: HashMap<&'static str, f64>,
}

impl V04 {
    fn new<const M: usize, const N: usize>(
        meta: [(&'static str, &'static str); M],
        metrics: [(&'static str, f64); N],
    ) -> Self {
        Self {
            meta: meta.into_iter().collect(),
            metrics: metrics.into_iter().collect(),
        }
    }
}

impl Attributes for V04 {
    type Text = String;
    type Bytes = Vec<u8>;
    type Values = StringData;

    fn attribute_str(&self, key: &str) -> Option<&str> {
        self.meta.get(key).copied()
    }

    fn attribute_f64(&self, key: &str) -> Option<f64> {
        self.metrics.get(key).copied()
    }

    fn attribute(&self, key: &str) -> Option<AttributeRef<'_, StringData>> {
        self.meta
            .get(key)
            .map(|v| AttributeRef::String(v))
            .or_else(|| self.metrics.get(key).copied().map(AttributeRef::Float))
    }
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn string_lookup_follows_precedence() {
    let both = Typed::new([
        ("http.method", s("GET")),
        ("http.request.method", s("POST")),
    ]);
    assert_eq!(
        lookup_str(&both, Concept::HTTP_METHOD).as_deref(),
        Some("POST")
    );

    let dd_only = Typed::new([("http.method", s("GET"))]);
    assert_eq!(
        lookup_str(&dd_only, Concept::HTTP_METHOD).as_deref(),
        Some("GET")
    );

    assert_eq!(lookup_str(&Typed::default(), Concept::HTTP_METHOD), None);
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn string_lookup_skips_empty_strings() {
    let attrs = Typed::new([("http.request.method", s("")), ("http.method", s("GET"))]);
    assert_eq!(
        lookup_str(&attrs, Concept::HTTP_METHOD).as_deref(),
        Some("GET")
    );
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn string_lookup_borrows_strings() {
    let attrs = Typed::new([("http.method", s("GET"))]);
    assert!(matches!(
        lookup_str(&attrs, Concept::HTTP_METHOD),
        Some(Cow::Borrowed("GET"))
    ));
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn string_lookup_formats_numbers() {
    // http.status_code: int64 first, then string.
    let int = Typed::new([("http.status_code", V::Int(200))]);
    assert_eq!(
        lookup_str(&int, Concept::HTTP_STATUS_CODE).as_deref(),
        Some("200")
    );

    let v04 = V04::new([], [("http.status_code", 404.0)]);
    assert_eq!(
        lookup_str(&v04, Concept::HTTP_STATUS_CODE).as_deref(),
        Some("404")
    );

    // _dd.top_level is float64.
    let float = Typed::new([("_dd.top_level", V::Float(1.0))]);
    assert_eq!(
        lookup_str(&float, Concept::DD_TOP_LEVEL).as_deref(),
        Some("1")
    );
    for (v, want) in [(1.5, "1.5"), (1e6, "1000000"), (-0.0, "-0")] {
        let float = Typed::new([("_dd.top_level", V::Float(v))]);
        assert_eq!(
            lookup_str(&float, Concept::DD_TOP_LEVEL).as_deref(),
            Some(want),
            "{v:?}"
        );
    }
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn string_lookup_ignores_values_of_another_type() {
    // http.method only has string entries.
    let attrs = Typed::new([
        ("http.request.method", V::Int(1)),
        ("http.method", s("GET")),
    ]);
    assert_eq!(
        lookup_str(&attrs, Concept::HTTP_METHOD).as_deref(),
        Some("GET")
    );
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn value_lookup_types_values_by_entry() {
    // http.method: string entries.
    let method = Typed::new([("http.method", s("GET"))]);
    assert_eq!(
        lookup_value(&method, Concept::HTTP_METHOD),
        Some(LookupValue::String("GET"))
    );

    // http.status_code: int64 first, then string.
    let int = Typed::new([("http.status_code", V::Int(200))]);
    assert_eq!(
        lookup_value(&int, Concept::HTTP_STATUS_CODE),
        Some(LookupValue::Int(200))
    );
    let v04 = V04::new([], [("http.status_code", 404.0)]);
    assert_eq!(
        lookup_value(&v04, Concept::HTTP_STATUS_CODE),
        Some(LookupValue::Int(404))
    );
    let meta = V04::new([("http.status_code", "200")], []);
    assert_eq!(
        lookup_value(&meta, Concept::HTTP_STATUS_CODE),
        Some(LookupValue::String("200"))
    );

    // _dd.top_level is float64.
    let float = Typed::new([("_dd.top_level", V::Float(1.5))]);
    assert_eq!(
        lookup_value(&float, Concept::DD_TOP_LEVEL),
        Some(LookupValue::Float(1.5))
    );

    assert_eq!(lookup_value(&Typed::default(), Concept::HTTP_METHOD), None);
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn value_lookup_skips_empty_strings() {
    let attrs = Typed::new([("http.request.method", s("")), ("http.method", s("GET"))]);
    assert_eq!(
        lookup_value(&attrs, Concept::HTTP_METHOD),
        Some(LookupValue::String("GET"))
    );
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn value_lookup_checks_conditions() {
    let grpc = Typed::new([
        ("rpc.response.status_code", V::Int(7)),
        ("rpc.system.name", s("grpc")),
    ]);
    assert_eq!(
        lookup_value(&grpc, Concept::RPC_GRPC_STATUS_CODE),
        Some(LookupValue::Int(7))
    );

    let jsonrpc = Typed::new([
        ("rpc.response.status_code", V::Int(7)),
        ("rpc.system.name", s("jsonrpc")),
    ]);
    assert_eq!(lookup_value(&jsonrpc, Concept::RPC_GRPC_STATUS_CODE), None);

    assert_eq!(lookup_i64(&grpc, Concept::RPC_GRPC_STATUS_CODE), Some(7));
    assert_eq!(lookup_i64(&jsonrpc, Concept::RPC_GRPC_STATUS_CODE), None);
    assert_eq!(lookup_f64(&grpc, Concept::RPC_GRPC_STATUS_CODE), Some(7.0));
    assert_eq!(lookup_f64(&jsonrpc, Concept::RPC_GRPC_STATUS_CODE), None);
}

#[test]
fn int_lookup_reads_typed_values_and_strings() {
    let int = Typed::new([("http.status_code", V::Int(200))]);
    assert_eq!(lookup_i64(&int, Concept::HTTP_STATUS_CODE), Some(200));

    // A v0.4 meta string is reached through the string entry.
    let meta = V04::new([("http.status_code", "200")], []);
    assert_eq!(lookup_i64(&meta, Concept::HTTP_STATUS_CODE), Some(200));

    let metrics = V04::new([], [("http.status_code", 200.0)]);
    assert_eq!(lookup_i64(&metrics, Concept::HTTP_STATUS_CODE), Some(200));

    let float_string = V04::new([("http.status_code", "200.0")], []);
    assert_eq!(
        lookup_i64(&float_string, Concept::HTTP_STATUS_CODE),
        Some(200)
    );

    let big = Typed::new([("http.status_code", V::Int(i64::MAX))]);
    assert_eq!(lookup_i64(&big, Concept::HTTP_STATUS_CODE), Some(i64::MAX));
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn int_lookup_falls_through_invalid_values() {
    // Each invalid http.status_code value is skipped in favor of http.response.status_code.
    for (meta, metric) in [
        (None, Some(f64::NAN)),
        (None, Some(1.5)),
        (None, Some(f64::INFINITY)),
        (None, Some(1e300)),
        (Some("abc"), None),
        (Some("1.5"), None),
        (Some(""), None),
        (Some("1e400"), None),
        (Some("2_00"), None),
        (Some("0x1p3"), None),
        (Some("++1"), None),
        (Some("inf"), None),
        (Some("+Inf"), None),
        (Some("-infinity"), None),
    ] {
        let mut attrs = V04::new([("http.response.status_code", "418")], []);
        if let Some(meta) = meta {
            attrs.meta.insert("http.status_code", meta);
        }
        if let Some(metric) = metric {
            attrs.metrics.insert("http.status_code", metric);
        }
        assert_eq!(
            lookup_i64(&attrs, Concept::HTTP_STATUS_CODE),
            Some(418),
            "meta {meta:?}, metric {metric:?}"
        );
    }
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn int_lookup_parses_decimal_strings() {
    // Each string wins over the http.response.status_code fallback.
    for (valid, want) in [
        ("+5", 5),
        // Parsed as an integer first, so it stays exact above 2^53.
        ("9007199254740993", 9_007_199_254_740_993),
        ("-9223372036854775808", i64::MIN),
    ] {
        let attrs = V04::new(
            [
                ("http.status_code", valid),
                ("http.response.status_code", "418"),
            ],
            [],
        );
        assert_eq!(
            lookup_i64(&attrs, Concept::HTTP_STATUS_CODE),
            Some(want),
            "{valid:?}"
        );
    }
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn float_lookup() {
    let int = Typed::new([("http.status_code", V::Int(200))]);
    assert_eq!(lookup_f64(&int, Concept::HTTP_STATUS_CODE), Some(200.0));

    let meta = V04::new([("http.status_code", "200")], []);
    assert_eq!(lookup_f64(&meta, Concept::HTTP_STATUS_CODE), Some(200.0));

    let top_level = V04::new([], [("_top_level", 1.0)]);
    assert_eq!(lookup_f64(&top_level, Concept::DD_TOP_LEVEL), Some(1.0));

    let unparseable = V04::new([("http.status_code", "abc")], []);
    assert_eq!(lookup_f64(&unparseable, Concept::HTTP_STATUS_CODE), None);

    let fractional = V04::new([("http.status_code", "1.5")], []);
    assert_eq!(
        lookup_f64(&fractional, Concept::HTTP_STATUS_CODE),
        Some(1.5)
    );
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn float_lookup_falls_through_invalid_strings() {
    // Each invalid http.status_code string is skipped in favor of http.response.status_code.
    for invalid in [
        "Inf",
        "inf",
        "+Inf",
        "-infinity",
        "NaN",
        "-nan",
        "1e400",
        "2_00",
        "0x1p3",
        "++1",
    ] {
        let attrs = V04::new(
            [
                ("http.status_code", invalid),
                ("http.response.status_code", "418"),
            ],
            [],
        );
        assert_eq!(
            lookup_f64(&attrs, Concept::HTTP_STATUS_CODE),
            Some(418.0),
            "{invalid:?}"
        );
    }
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn float_lookup_parses_decimal_strings() {
    // Each string wins over the http.response.status_code fallback.
    for (valid, want) in [
        ("+5", 5.0_f64),
        ("-1.5", -1.5),
        ("1E3", 1000.0),
        ("1e+3", 1000.0),
        // Rounds to zero, which is finite.
        ("1e-400", 0.0),
        ("-0", -0.0),
    ] {
        let attrs = V04::new(
            [
                ("http.status_code", valid),
                ("http.response.status_code", "418"),
            ],
            [],
        );
        let got = lookup_f64(&attrs, Concept::HTTP_STATUS_CODE);
        // Compare bits so that the sign of zero counts.
        assert_eq!(got.map(f64::to_bits), Some(want.to_bits()), "{valid:?}");
    }
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn float_entries_return_stored_values() {
    // Only strings are checked for finiteness: a stored NaN is returned as is, like the Agent.
    let attrs = V04::new([], [("_dd.top_level", f64::NAN), ("_top_level", 1.0)]);
    assert!(lookup_f64(&attrs, Concept::DD_TOP_LEVEL).is_some_and(f64::is_nan));
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn float_entries_read_large_integers_exactly() {
    // _dd.top_level is a float64 entry. Above 2^53, going through f64 would round.
    let big = Typed::new([("_dd.top_level", V::Int(9_007_199_254_740_993))]);
    assert_eq!(
        lookup_i64(&big, Concept::DD_TOP_LEVEL),
        Some(9_007_199_254_740_993)
    );
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn float_entries_also_match_integers() {
    // Known difference with the Agent's V1 accessor, which only matches doubles for float64
    // entries and would return 0 here. See the lookup module docs.
    let attrs = Typed::new([("_dd.top_level", V::Int(1)), ("_top_level", V::Float(0.0))]);
    assert_eq!(lookup_i64(&attrs, Concept::DD_TOP_LEVEL), Some(1));
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn grpc_status_code_conditional_fallback() {
    // Same cases as the Agent's TestGRPCStatusCodeConditionalFallback.
    let cases: [(&str, Typed, Option<&str>); 7] = [
        (
            "explicit rpc.grpc.status_code wins regardless of system",
            Typed::new([
                ("rpc.grpc.status_code", s("3")),
                ("rpc.response.status_code", s("4")),
                ("rpc.system.name", s("jsonrpc")),
            ]),
            Some("3"),
        ),
        (
            "rpc.response.status_code accepted when rpc.system.name=grpc",
            Typed::new([
                ("rpc.response.status_code", s("DEADLINE_EXCEEDED")),
                ("rpc.system.name", s("grpc")),
            ]),
            Some("DEADLINE_EXCEEDED"),
        ),
        (
            "rpc.response.status_code accepted via legacy rpc.system=grpc",
            Typed::new([
                ("rpc.response.status_code", s("DEADLINE_EXCEEDED")),
                ("rpc.system", s("grpc")),
            ]),
            Some("DEADLINE_EXCEEDED"),
        ),
        (
            "rpc.system.name=grpc still accepted when legacy rpc.system disagrees",
            Typed::new([
                ("rpc.response.status_code", s("OK")),
                ("rpc.system.name", s("grpc")),
                ("rpc.system", s("jsonrpc")),
            ]),
            Some("OK"),
        ),
        (
            "non-gRPC rpc.system.name rejects rpc.response.status_code",
            Typed::new([
                ("rpc.response.status_code", s("-32602")),
                ("rpc.system.name", s("jsonrpc")),
            ]),
            None,
        ),
        (
            "explicit non-grpc rpc.system.name overrides legacy rpc.system=grpc",
            Typed::new([
                ("rpc.response.status_code", s("-32602")),
                ("rpc.system.name", s("jsonrpc")),
                ("rpc.system", s("grpc")),
            ]),
            None,
        ),
        (
            "int64 rpc.response.status_code is formatted as string",
            Typed::new([
                ("rpc.response.status_code", V::Int(7)),
                ("rpc.system.name", s("grpc")),
            ]),
            Some("7"),
        ),
    ];
    for (name, attrs, want) in cases {
        assert_eq!(
            lookup_str(&attrs, Concept::RPC_GRPC_STATUS_CODE).as_deref(),
            want,
            "{name}"
        );
    }

    let typed = Typed::new([
        ("rpc.response.status_code", V::Int(7)),
        ("rpc.system.name", s("grpc")),
    ]);
    assert_eq!(lookup_i64(&typed, Concept::RPC_GRPC_STATUS_CODE), Some(7));
}

#[cfg_attr(miri, ignore = "no unsafe in crate; pure registry lookup logic")]
#[test]
fn conditions_treat_empty_strings_as_absent() {
    // rpc.system.name is empty, so the legacy rpc.system=grpc branch applies.
    let attrs = Typed::new([
        ("rpc.response.status_code", s("OK")),
        ("rpc.system.name", s("")),
        ("rpc.system", s("grpc")),
    ]);
    assert_eq!(
        lookup_str(&attrs, Concept::RPC_GRPC_STATUS_CODE).as_deref(),
        Some("OK")
    );
}
