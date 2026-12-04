// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use indexmap::IndexMap;
use serde::{Deserialize, Serialize, de::IgnoredAny};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ValueKind {
    Boolean,
    #[serde(rename = "int")]
    Integer,
    #[serde(alias = "float")]
    Decimal,
    String,
    Array,
    Map,
    Json,
    Host,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum Value {
    Boolean(bool),
    Number(Number),
    String(String),
    Array(Vec<Self>),
    Map(IndexMap<String, String>),
    /// JSON text that the resolver validates before publishing the snapshot.
    Json(String),
    /// An index in the calling host's table of objects and functions.
    Host(u32),
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Number {
    Integer(i64),
    Float(f64),
    Infinite(Infinity),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Infinity {
    #[serde(rename = "Infinity")]
    Positive,
    #[serde(rename = "-Infinity")]
    Negative,
}

impl Number {
    #[must_use]
    pub const fn from_float(value: f64) -> Option<Self> {
        if value.is_finite() {
            Some(Self::Float(value))
        } else if value.is_infinite() {
            Some(Self::Infinite(if value.is_sign_negative() {
                Infinity::Negative
            } else {
                Infinity::Positive
            }))
        } else {
            None
        }
    }

    /// Convert the value to binary64, rounding integers as needed.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub const fn as_float(self) -> f64 {
        match self {
            Self::Integer(value) => value as f64,
            Self::Float(value) => value,
            Self::Infinite(Infinity::Positive) => f64::INFINITY,
            Self::Infinite(Infinity::Negative) => f64::NEG_INFINITY,
        }
    }
}

impl Value {
    #[must_use]
    pub const fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Boolean(value) => Some(*value),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }

    pub(crate) fn matches(&self, kind: ValueKind) -> bool {
        if let Self::Number(Number::Float(value)) = self {
            return value.is_finite()
                && (kind == ValueKind::Decimal
                    || kind == ValueKind::Integer && value.fract() == 0.0);
        }
        matches!(
            (kind, self),
            (ValueKind::Boolean, Self::Boolean(_))
                | (ValueKind::Integer | ValueKind::Decimal, Self::Number(_))
                | (ValueKind::String, Self::String(_))
                | (ValueKind::Array, Self::Array(_))
                | (ValueKind::Map, Self::Map(_))
                | (ValueKind::Json, Self::Json(_))
                | (ValueKind::Host, Self::Host(_))
        ) && self.has_valid_representation()
    }

    fn has_valid_representation(&self) -> bool {
        match self {
            Self::Json(value) => valid_json(value),
            Self::Number(Number::Float(value)) => value.is_finite(),
            Self::Array(items) => items.iter().all(Self::has_valid_representation),
            _ => true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NumberSyntax {
    #[default]
    Native,
    EcmaScript,
    /// Ruby's base-10 integer syntax within the signed 64-bit range.
    RubyInteger,
    /// Python's ASCII integer and floating-point syntax within the native value range.
    Python,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BooleanSyntax {
    #[default]
    TrueFalse,
    Go,
    Ruby,
    Python,
    /// Envier booleans accept yes and on in addition to true and 1.
    Envier,
}

impl BooleanSyntax {
    /// Parse a raw Boolean according to this policy.
    ///
    /// A rejected value returns `None`.
    #[must_use]
    pub fn parse(self, value: &str) -> Option<bool> {
        match self {
            Self::TrueFalse if is_true(value) => Some(true),
            Self::TrueFalse if value == "0" || value.eq_ignore_ascii_case("false") => Some(false),
            Self::Go => match value {
                "1" | "t" | "T" | "true" | "TRUE" | "True" => Some(true),
                "0" | "f" | "F" | "false" | "FALSE" | "False" => Some(false),
                _ => None,
            },
            Self::Ruby => Some(is_true(trim_ruby_string(value))),
            Self::Python => Some(is_true(value)),
            Self::Envier => Some(
                is_true(value)
                    || value.eq_ignore_ascii_case("yes")
                    || value.eq_ignore_ascii_case("on"),
            ),
            Self::TrueFalse => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ArraySyntax {
    #[default]
    EcmaScript,
    /// Ruby's option lists trim ASCII whitespace and discard blank entries.
    Ruby,
    /// Python's option lists trim Python whitespace at each entry boundary.
    Python,
}

#[derive(Clone, Copy, Debug)]
enum MapSyntax {
    Colon,
    ColonOrSpaceSeparated,
    EqualsPercentDecoded,
    /// Python tag strings use commas or literal spaces and Python's whitespace rules.
    Python,
    /// Ruby option maps trim entries and preserve spaces around the colon.
    Ruby,
    /// Ruby global tags remap OpenTelemetry names as entries are parsed.
    RubyTags,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ParsePolicy {
    pub numbers: NumberSyntax,
    pub booleans: BooleanSyntax,
    pub arrays: ArraySyntax,
    pub coerce_code: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct ParseOptions {
    preserve_empty_items: bool,
    map_syntax: MapSyntax,
}

impl ParseOptions {
    pub(crate) fn for_setting(name: &str, policy: ParsePolicy) -> Self {
        let map_syntax = match (name, policy.arrays) {
            ("DD_TAGS" | "DD_SERVICE_MAPPING" | "DD_TRACE_HEADER_TAGS", ArraySyntax::Python) => {
                MapSyntax::Python
            }
            ("DD_TAGS", ArraySyntax::Ruby) => MapSyntax::RubyTags,
            ("DD_TRACE_PEER_SERVICE_MAPPING", ArraySyntax::Ruby) => MapSyntax::Ruby,
            ("DD_TAGS", _) => MapSyntax::ColonOrSpaceSeparated,
            (name, _) if name.starts_with("OTEL_") => MapSyntax::EqualsPercentDecoded,
            _ => MapSyntax::Colon,
        };
        Self {
            preserve_empty_items: name == "DD_CIVISIBILITY_DYNAMIC_ATR_BUCKETS",
            map_syntax,
        }
    }
}

impl ParsePolicy {
    /// The shared tracer parser used by the portable resolver.
    pub const PORTABLE: Self = Self {
        numbers: NumberSyntax::EcmaScript,
        booleans: BooleanSyntax::TrueFalse,
        arrays: ArraySyntax::EcmaScript,
        coerce_code: true,
    };

    pub(crate) fn parse(
        self,
        kind: ValueKind,
        options: ParseOptions,
        input: &str,
    ) -> Option<Value> {
        let value = match kind {
            ValueKind::Boolean => Value::Boolean(self.booleans.parse(input)?),
            ValueKind::Integer | ValueKind::Decimal => Value::Number(parse_number(
                input,
                kind == ValueKind::Integer,
                self.numbers,
            )?),
            ValueKind::String => Value::String(input.to_owned()),
            ValueKind::Array => Value::Array(match self.arrays {
                ArraySyntax::EcmaScript => parse_array(input, trim, options.preserve_empty_items),
                ArraySyntax::Ruby => parse_array(input, trim_ruby_option, false),
                ArraySyntax::Python => {
                    parse_array(input, trim_python, options.preserve_empty_items)
                }
            }),
            ValueKind::Map => Value::Map(parse_map(input, options.map_syntax)?),
            ValueKind::Json if valid_json(input) => Value::Json(input.to_owned()),
            ValueKind::Json | ValueKind::Host => return None,
        };
        Some(value)
    }

    pub(crate) fn coerce(
        self,
        kind: ValueKind,
        options: ParseOptions,
        input: Value,
    ) -> Option<Value> {
        if kind == ValueKind::Integer
            && let Value::Number(Number::Float(value)) = input
        {
            return Number::from_float(value.trunc()).map(Value::Number);
        }

        if input.matches(kind) {
            return Some(input);
        }

        if !self.coerce_code {
            return None;
        }

        match (kind, input) {
            (ValueKind::Boolean, Value::String(input)) => self.parse(kind, options, &input),
            (ValueKind::Integer | ValueKind::Decimal, Value::String(input))
                if !trim(&input).is_empty() =>
            {
                self.parse(kind, options, &input)
            }
            (ValueKind::String, Value::Boolean(input)) => Some(Value::String(input.to_string())),
            (ValueKind::String, Value::Number(input)) if input.as_float().is_finite() => {
                Some(Value::String(number_text(input, self.numbers)))
            }
            _ => None,
        }
    }

    pub(crate) fn pattern_matches(self, pattern: &libdd_regex::full::Regex, value: &Value) -> bool {
        match value {
            Value::String(value) => pattern.is_match(value),
            Value::Boolean(true) => pattern.is_match("true"),
            Value::Boolean(false) => pattern.is_match("false"),
            Value::Number(value) => pattern.is_match(&number_text(*value, self.numbers)),
            _ => false,
        }
    }
}

fn valid_json(value: &str) -> bool {
    serde_json::from_str::<IgnoredAny>(value).is_ok()
}

fn is_true(value: &str) -> bool {
    value == "1" || value.eq_ignore_ascii_case("true")
}

fn parse_number(value: &str, integer: bool, syntax: NumberSyntax) -> Option<Number> {
    let value = match syntax {
        NumberSyntax::Native if integer => return value.parse().ok().map(Number::Integer),
        NumberSyntax::RubyInteger | NumberSyntax::Python if integer => {
            return parse_ascii_integer(value, syntax).map(Number::Integer);
        }
        NumberSyntax::Native | NumberSyntax::RubyInteger => value.parse::<f64>().ok()?,
        NumberSyntax::Python => parse_python_decimal(value)?,
        NumberSyntax::EcmaScript => parse_ecmascript_number(trim(value))?,
    };
    Number::from_float(if integer { value.trunc() } else { value })
}

fn trim_number_whitespace(value: &str) -> &str {
    value.trim_matches(|character| matches!(character, '\t'..='\r' | ' '))
}

fn parse_ascii_integer(value: &str, syntax: NumberSyntax) -> Option<i64> {
    let value = trim_number_whitespace(value);
    // CPython lets applications set their own digit limit, with a minimum of 640.
    // Hand long inputs back to the host even if leading zeros keep them within i64.
    if matches!(syntax, NumberSyntax::Python) && value.len() > 640 {
        return None;
    }
    if let Ok(number) = value.parse() {
        return Some(number);
    }

    let (negative, digits) = match value.as_bytes().first() {
        Some(b'-') => (true, &value[1..]),
        Some(b'+') => (false, &value[1..]),
        _ => (false, value),
    };
    let digits = if matches!(syntax, NumberSyntax::RubyInteger) {
        digits
            .strip_prefix("0d")
            .or_else(|| digits.strip_prefix("0D"))
            .unwrap_or(digits)
    } else {
        digits
    };

    // Accumulate below zero so i64::MIN is representable throughout.
    let mut number = 0_i64;
    for group in digits.split('_') {
        if group.is_empty() {
            return None;
        }
        for digit in group.bytes() {
            if !digit.is_ascii_digit() {
                return None;
            }
            number = number
                .checked_mul(10)?
                .checked_sub(i64::from(digit - b'0'))?;
        }
    }
    if negative {
        Some(number)
    } else {
        number.checked_neg()
    }
}

fn parse_python_decimal(value: &str) -> Option<f64> {
    let value = trim_number_whitespace(value);
    if let Ok(number) = value.parse() {
        return Some(number);
    }

    let (first, rest) = value.split_once('_')?;
    let mut decimal = String::with_capacity(value.len() - 1);
    decimal.push_str(first);
    for group in rest.split('_') {
        if !decimal.as_bytes().last().is_some_and(u8::is_ascii_digit)
            || !group.as_bytes().first().is_some_and(u8::is_ascii_digit)
        {
            return None;
        }
        decimal.push_str(group);
    }
    decimal.parse().ok()
}

fn parse_ecmascript_number(value: &str) -> Option<f64> {
    match value {
        "" => return Some(0.0),
        "Infinity" | "+Infinity" => return Some(f64::INFINITY),
        "-Infinity" => return Some(f64::NEG_INFINITY),
        _ => {}
    }

    if let Some((prefix, digits)) = value.split_at_checked(2) {
        let radix = match prefix {
            "0x" | "0X" => Some(16),
            "0o" | "0O" => Some(8),
            "0b" | "0B" => Some(2),
            _ => None,
        };
        if let Some(radix) = radix {
            if digits.is_empty() {
                return None;
            }
            return parse_radix_integer(digits, radix);
        }
    }

    if value
        .bytes()
        .all(|byte| matches!(byte, b'0'..=b'9' | b'.' | b'+' | b'-' | b'e' | b'E'))
    {
        value.parse().ok()
    } else {
        None
    }
}

#[allow(
    clippy::cast_precision_loss,
    reason = "The rounded significand fits in binary64"
)]
fn parse_radix_integer(digits: &str, radix: u32) -> Option<f64> {
    let digit_width = radix.trailing_zeros();
    let mut significand = 0_u64;
    let mut bit_length = 0_u32;
    let mut sticky = false;
    for character in digits.chars() {
        let digit = character.to_digit(radix)?;
        let width = if bit_length == 0 {
            u32::BITS - digit.leading_zeros()
        } else {
            digit_width
        };
        // Keep the significand and its guard bit. The remaining bits affect ties.
        let kept = 54_u32.saturating_sub(bit_length).min(width);
        let discarded = width - kept;
        significand = (significand << kept) | u64::from(digit >> discarded);
        sticky |= digit & ((1 << discarded) - 1) != 0;
        bit_length = bit_length.saturating_add(width);
    }

    if bit_length <= 53 {
        return Some(significand as f64);
    }
    if bit_length > 1024 {
        return Some(f64::INFINITY);
    }

    let mut rounded = significand >> 1;
    if significand & 1 != 0 && (sticky || rounded & 1 != 0) {
        rounded += 1;
    }
    let scale = f64::from_bits(u64::from(bit_length + 1023 - 53) << 52);
    Some(rounded as f64 * scale)
}

fn number_text(value: Number, syntax: NumberSyntax) -> String {
    match (value, syntax) {
        (Number::Infinite(Infinity::Positive), _) => "Infinity".to_owned(),
        (Number::Infinite(Infinity::Negative), _) => "-Infinity".to_owned(),
        (value, NumberSyntax::EcmaScript) => ecmascript_number_text(value.as_float()),
        (Number::Integer(value), _) => value.to_string(),
        (Number::Float(value), _) => value.to_string(),
    }
}

fn ecmascript_number_text(value: f64) -> String {
    if value == 0.0 {
        return "0".to_owned();
    }

    let mut buffer = ryu::Buffer::new();
    let formatted = buffer.format_finite(value);
    let Some((mantissa, exponent)) = formatted.split_once('e') else {
        return formatted.strip_suffix(".0").unwrap_or(formatted).to_owned();
    };
    let Ok(exponent) = exponent.parse::<i16>() else {
        return formatted.to_owned();
    };
    if exponent < -6 {
        return formatted.to_owned();
    }
    if exponent > 20 {
        return format!("{mantissa}e+{exponent}");
    }

    // Ryu selects the shortest digits. ECMAScript uses fixed notation here.
    let (sign, mantissa) = mantissa
        .strip_prefix('-')
        .map_or(("", mantissa), |unsigned| ("-", unsigned));
    let (leading, trailing) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let mut text = String::with_capacity(24);
    let offset = usize::from(exponent.unsigned_abs());
    text.push_str(sign);
    if exponent < 0 {
        text.push_str("0.");
        text.extend(core::iter::repeat_n('0', offset - 1));
        text.push_str(leading);
        text.push_str(trailing);
    } else {
        let (integer, fraction) = trailing.split_at(offset.min(trailing.len()));
        text.push_str(leading);
        text.push_str(integer);
        text.extend(core::iter::repeat_n('0', offset - integer.len()));
        if !fraction.is_empty() {
            text.push('.');
            text.push_str(fraction);
        }
    }
    text
}

fn trim(value: &str) -> &str {
    value.trim_matches(trim_char)
}

fn parse_array(input: &str, trim_entry: impl Fn(&str) -> &str, preserve_empty: bool) -> Vec<Value> {
    if input.is_empty() {
        return Vec::new();
    }

    input
        .split(',')
        .map(trim_entry)
        .filter(|part| preserve_empty || !part.is_empty())
        .map(|part| Value::String(part.to_owned()))
        .collect()
}

fn parse_map(input: &str, syntax: MapSyntax) -> Option<IndexMap<String, String>> {
    match syntax {
        MapSyntax::ColonOrSpaceSeparated if !input.contains(',') => {
            parse_map_entries(input.split(trim_char), ':', trim, false)
        }
        MapSyntax::Colon | MapSyntax::ColonOrSpaceSeparated => {
            parse_map_entries(input.split(','), ':', trim, false)
        }
        MapSyntax::EqualsPercentDecoded => parse_map_entries(input.split(','), '=', trim, true),
        MapSyntax::Python => {
            let delimiter = if input.contains(',') { ',' } else { ' ' };
            parse_map_entries(input.split(delimiter), ':', trim_python, false)
        }
        MapSyntax::Ruby => input
            .split(',')
            .map(trim_ruby_option)
            .filter(|entry| !entry.is_empty())
            .map(|entry| {
                let (key, value) = entry.split_once(':')?;
                Some((key.to_owned(), value.to_owned()))
            })
            .collect(),
        MapSyntax::RubyTags => Some(if input.contains(',') {
            parse_ruby_tags(input.split(','))
        } else {
            parse_ruby_tags(input.split(ruby_whitespace))
        }),
    }
}

fn parse_ruby_tags<'a>(items: impl Iterator<Item = &'a str>) -> IndexMap<String, String> {
    let mut entries = IndexMap::new();
    for entry in items {
        let (key, value) = entry.split_once([':', '=']).unwrap_or((entry, ""));
        let key = trim_ruby_string(key);
        let key = if key.eq_ignore_ascii_case("deployment.environment.name") {
            "env"
        } else if key.eq_ignore_ascii_case("deployment.environment") {
            if entries.contains_key("env") {
                continue;
            }
            "env"
        } else if key.eq_ignore_ascii_case("service.version") {
            "version"
        } else if key.eq_ignore_ascii_case("service.name") {
            "service"
        } else {
            key
        };
        if !key.is_empty() {
            entries.insert(key.to_owned(), trim_ruby_string(value).to_owned());
        }
    }
    entries
}

const fn ruby_whitespace(character: char) -> bool {
    matches!(character, '\t'..='\r' | ' ')
}

fn trim_ruby_option(value: &str) -> &str {
    value.trim_matches(ruby_whitespace)
}

fn trim_ruby_string(value: &str) -> &str {
    value.trim_matches(|character| character == '\0' || ruby_whitespace(character))
}

fn parse_map_entries<'a>(
    items: impl Iterator<Item = &'a str>,
    separator: char,
    trim_entry: impl Fn(&str) -> &str,
    decode: bool,
) -> Option<IndexMap<String, String>> {
    let mut entries = IndexMap::new();
    for entry in items {
        let (key, value) = entry.split_once(separator).unwrap_or((entry, ""));
        let key = trim_entry(key);
        if !key.is_empty() {
            let value = trim_entry(value);
            if decode {
                entries.insert(decode_component(key)?, decode_component(value)?);
            } else {
                entries.insert(key.to_owned(), value.to_owned());
            }
        }
    }
    Some(entries)
}

const fn trim_char(character: char) -> bool {
    character == '\u{feff}' || (character.is_whitespace() && character != '\u{0085}')
}

fn trim_python(value: &str) -> &str {
    value.trim_matches(|character: char| {
        character.is_whitespace() || matches!(character, '\u{001c}'..='\u{001f}')
    })
}

fn decode_component(value: &str) -> Option<String> {
    if !value.contains('%') {
        return Some(value.to_owned());
    }

    let mut decoded = Vec::with_capacity(value.len());
    let mut bytes = value.as_bytes().iter();
    while let Some(&byte) = bytes.next() {
        if byte == b'%' {
            let high = hex_digit(*bytes.next()?)?;
            let low = hex_digit(*bytes.next()?)?;
            decoded.push((high << 4) | low);
        } else {
            decoded.push(byte);
        }
    }
    String::from_utf8(decoded).ok()
}

const fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
