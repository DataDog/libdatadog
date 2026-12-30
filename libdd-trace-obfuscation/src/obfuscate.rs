// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use alloc::borrow::Cow;
use core::{borrow::Borrow, convert::Infallible};

use libdd_trace_model::{
    AttributeValue, AttributesMut, SpanMut, TraceChunkMut, TraceText, ValueArrayMut, ValueMapMut,
    ValueTypes,
};
use libdd_trace_protobuf::pb::{
    self, attribute_any_value::AttributeAnyValueType,
    attribute_array_value::AttributeArrayValueType,
};
use libdd_trace_semantics::{Concept, ValueType};
use libdd_trace_utils::span::{
    SpanText, TraceData, v1,
    v04::{self, AttributeAnyValue, AttributeArrayValue},
};

use crate::{
    credit_cards::{is_card_number, obfuscate_card_number},
    http::{obfuscate_url, obfuscate_url_string},
    json::JsonObfuscator,
    memcached::{obfuscate_memcached, obfuscate_memcached_string},
    obfuscation_config::{DbmsKind, ObfuscationConfig, SqlConfig, SqlObfuscationMode},
    redis::{
        obfuscate_redis, obfuscate_redis_remove_all_args, obfuscate_redis_string, quantize_redis,
        quantize_redis_string, remove_all_redis_args,
    },
    replacer::{
        apply_resource, is_hidden_tag, replace_chunk_tags, replace_span_tags,
        replace_span_tags_trait, replace_span_tags_v04, with_decimal,
    },
    sql::{
        SQL_OBFUSCATION_FAILURE_REPLACEMENT, SqlObfuscationError, obfuscate_sql,
        obfuscate_sql_resource,
    },
};

/// `TAG_REDIS_RAW_COMMAND` represents a redis raw command tag
const TAG_REDIS_RAW_COMMAND: &str = "redis.raw_command";
/// `TAG_VALKEY_RAW_COMMAND` represents a valkey raw command tag
const TAG_VALKEY_RAW_COMMAND: &str = "valkey.raw_command";
/// `TAG_MEMCACHED_COMMAND` represents a memcached command tag
const TAG_MEMCACHED_COMMAND: &str = "memcached.command";
/// `TAG_MONGO_DBQUERY` represents a `MongoDB` query tag
const TAG_MONGO_DBQUERY: &str = "mongodb.query";
/// `TAG_ELASTIC_BODY` represents an Elasticsearch body tag
const TAG_ELASTIC_BODY: &str = "elasticsearch.body";
/// `TAG_OPEN_SEARCH_BODY` represents an `OpenSearch` body tag
const TAG_OPEN_SEARCH_BODY: &str = "opensearch.body";
/// `TAG_SQLQUERY` represents a SQL query tag
const TAG_SQLQUERY: &str = "sql.query";
/// `TAG_DB_STATEMENT` represents the OpenTelemetry `db.statement` tag
const TAG_DB_STATEMENT: &str = "db.statement";
/// `TAG_DB_QUERY_TEXT` represents the OpenTelemetry `db.query.text` tag
const TAG_DB_QUERY_TEXT: &str = "db.query.text";
/// SQL query attributes obfuscated alongside the span resource, matching the Datadog Agent.
const SQL_QUERY_ATTRIBUTES: [&str; 3] = [TAG_SQLQUERY, TAG_DB_STATEMENT, TAG_DB_QUERY_TEXT];
/// `TAG_HTTPURL` represents an HTTP URL tag
const TAG_HTTPURL: &str = "http.url";
/// `TAG_DBMS` represents a DBMS tag. It selects the SQL dialect in the go-sqllexer modes only.
const TAG_DBMS: &str = "db.type";

/// The SQL dialect that a span's `db.type` names.
///
/// Like go-sqllexer, whose names these are, we match them exactly.
fn sql_dialect(db_type: Option<&str>) -> DbmsKind {
    match db_type {
        Some("mssql" | "sqlserver" | "sql-server") => DbmsKind::Mssql,
        Some("postgresql" | "postgres") => DbmsKind::Postgresql,
        Some("mysql") => DbmsKind::Mysql,
        Some("oracle") => DbmsKind::Oracle,
        Some("ibm_db2") => DbmsKind::Db2,
        _ => DbmsKind::Generic,
    }
}

/// Obfuscate a resource name for client-side stats (Version 1).
///
/// Applies the same resource transformations as `obfuscate_pb_span`, but only for span types whose
/// resource names are modified:
/// - `"sql"`, `"cassandra"`: SQL obfuscation
/// - `"redis"`, `"valkey"`: Redis quantization (command names only)
///
/// Returns `Some(obfuscated)` if the resource was modified, `None` if no obfuscation was needed.
///
/// A non-empty SQL resource always yields `Some`: on obfuscation failure that is
/// [`crate::sql::SQL_NON_PARSABLE_REPLACEMENT`], never the resource as sent, so aggregation cannot
/// fall back to unobfuscated SQL. An exactly empty resource is left untouched.
///
/// `dbms_hint` is the span's `db.type`. It does not affect the result in the default SQL mode (see
/// [`obfuscate_sql_resource`]).
#[must_use]
pub fn obfuscate_resource_for_stats(
    span_type: &str,
    resource: &str,
    dbms_hint: Option<&str>,
    obfuscation_config: &SqlConfig,
) -> Option<String> {
    match span_type {
        "sql" | "cassandra" if !resource.is_empty() => {
            let dbms = sql_dialect(dbms_hint);
            Some(obfuscate_sql_resource(resource, obfuscation_config, dbms))
        }
        "redis" | "valkey" => Some(quantize_redis_string(resource)),
        _ => None,
    }
}

/// `obfuscate_pb_span` goes through `span` fields and applies obfuscation on it
pub fn obfuscate_pb_span(span: &mut pb::Span, config: &ObfuscationConfig) {
    for span_event in &mut span.span_events {
        obfuscate_span_event(span_event, config);
    }

    if config.credit_cards.enabled {
        for (key, value) in &mut span.meta {
            if !should_obfuscate_cc_key(key, config) {
                continue;
            }
            if is_card_number(value.as_str(), config.credit_cards.luhn) {
                *value = "?".to_string();
            }
        }
    }
    match span.r#type.as_str() {
        "web" | "http" if !span.meta.is_empty() => {
            if let Some(url) = span.meta.get_mut(TAG_HTTPURL) {
                *url = obfuscate_url_string(
                    url,
                    config.http.remove_query_string,
                    config.http.remove_path_digits,
                );
            }
        }
        "memcached" if config.memcached.enabled => {
            if let Some(cmd) = span.meta.get_mut(TAG_MEMCACHED_COMMAND) {
                if config.memcached.keep_command {
                    *cmd = obfuscate_memcached_string(cmd);
                } else {
                    cmd.clear();
                }
            }
        }
        "redis" => {
            span.resource = quantize_redis_string(&span.resource);
            if config.redis.enabled
                && !span.meta.is_empty()
                && let Some(redis_cmd) = span.meta.get_mut(TAG_REDIS_RAW_COMMAND)
            {
                if config.redis.remove_all_args {
                    *redis_cmd = remove_all_redis_args(redis_cmd);
                } else {
                    *redis_cmd = obfuscate_redis_string(redis_cmd);
                }
            }
        }
        "valkey" => {
            span.resource = quantize_redis_string(&span.resource);
            if config.valkey.enabled
                && !span.meta.is_empty()
                && let Some(valkey_cmd) = span.meta.get_mut(TAG_VALKEY_RAW_COMMAND)
            {
                if config.valkey.remove_all_args {
                    *valkey_cmd = remove_all_redis_args(valkey_cmd);
                } else {
                    *valkey_cmd = obfuscate_redis_string(valkey_cmd);
                }
            }
        }
        "sql" | "cassandra" => {
            obfuscate_pb_sql_span(span, config);
        }
        "elasticsearch" | "opensearch" => {
            for (key, obfuscator) in search_body_obfuscators(config) {
                if let Some(body) = span.meta.get_mut(key)
                    && let Some(new) = obfuscate_json_query(obfuscator, &config.sql, body)
                {
                    *body = new;
                }
            }
        }
        "mongodb" if config.mongodb.config().enabled => {
            if let Some(query) = span.meta.get_mut(TAG_MONGO_DBQUERY)
                && let Some(new) = obfuscate_json_query(&config.mongodb, &config.sql, query)
            {
                *query = new;
            }
        }

        _ => {}
    }
    replace_span_tags(span, &config.tag_replace_rules, &mut String::new());
}

/// Obfuscates the resource and SQL query attributes of a `pb::Span`, matching the Datadog Agent's
/// `obfuscateSQLSpan` / `obfuscateSQLAttributes`.
fn obfuscate_pb_sql_span(span: &mut pb::Span, config: &ObfuscationConfig) {
    let dbms = sql_dialect(span.meta.get(TAG_DBMS).map(String::as_str));
    let obfuscated_resource = (!span.resource.is_empty()).then(|| {
        // On failure the resource is discarded for the Agent's marker rather than forwarded
        // as sent; see `obfuscate_sql_resource`.
        obfuscate_sql_resource(&span.resource, &config.sql, dbms)
    });

    for key in SQL_QUERY_ATTRIBUTES {
        let Some(val) = span.meta.get_mut(key) else {
            continue;
        };
        if val.is_empty() {
            if key == TAG_SQLQUERY {
                span.meta.remove(key);
            }
            continue;
        }
        *val = match &obfuscated_resource {
            Some(obf) if val.as_str() == span.resource.as_str() => obf.clone(),
            _ => obfuscate_sql_resource(val, &config.sql, dbms),
        };
    }

    if let Some(obf) = obfuscated_resource {
        span.resource = obf;
    }
}

pub fn obfuscate_span_event(event: &mut pb::SpanEvent, config: &ObfuscationConfig) {
    if config.credit_cards.enabled {
        for (k, v) in &mut event.attributes {
            if !should_obfuscate_cc_key(k, config) {
                continue;
            }
            let is_card = match v.r#type() {
                pb::attribute_any_value::AttributeAnyValueType::StringValue => {
                    is_card_number(&v.string_value, config.credit_cards.luhn)
                }
                pb::attribute_any_value::AttributeAnyValueType::BoolValue => continue, /* Booleans can't be credit cards */
                pb::attribute_any_value::AttributeAnyValueType::IntValue => {
                    with_decimal(v.int_value, |s| is_card_number(s, config.credit_cards.luhn))
                }
                pb::attribute_any_value::AttributeAnyValueType::DoubleValue => {
                    with_decimal(v.double_value, |s| {
                        is_card_number(s, config.credit_cards.luhn)
                    })
                }
                pb::attribute_any_value::AttributeAnyValueType::ArrayValue => {
                    if let Some(array_value) = v.array_value.as_mut() {
                        obfuscate_attribute_array(array_value, config);
                    }
                    continue;
                }
            };
            if is_card {
                v.string_value = "?".to_string();
                v.r#type = AttributeAnyValueType::StringValue.into();
            }
        }
    }
}

fn obfuscate_attribute_array(v: &mut pb::AttributeArray, config: &ObfuscationConfig) {
    for elt in &mut v.values {
        let is_card = match elt.r#type() {
            pb::attribute_array_value::AttributeArrayValueType::StringValue => {
                is_card_number(&elt.string_value, config.credit_cards.luhn)
            }
            pb::attribute_array_value::AttributeArrayValueType::BoolValue => continue, /* Booleans can't be credit cards */
            pb::attribute_array_value::AttributeArrayValueType::IntValue => {
                with_decimal(elt.int_value, |s| {
                    is_card_number(s, config.credit_cards.luhn)
                })
            }
            pb::attribute_array_value::AttributeArrayValueType::DoubleValue => {
                with_decimal(elt.double_value, |s| {
                    is_card_number(s, config.credit_cards.luhn)
                })
            }
        };
        if is_card {
            elt.string_value = "?".to_string();
            elt.r#type = AttributeArrayValueType::StringValue.into();
        }
    }
}

/// The body attributes of a search span with the obfuscator of each, leaving out disabled ones.
///
/// Like the Datadog Agent, both are obfuscated on `elasticsearch` and `opensearch` spans alike:
/// some `OpenSearch` clients are instrumented as Elasticsearch ones, so the span type does not say
/// which attribute was sent.
fn search_body_obfuscators(
    config: &ObfuscationConfig,
) -> impl Iterator<Item = (&'static str, &JsonObfuscator)> {
    [
        (TAG_ELASTIC_BODY, &config.elasticsearch),
        (TAG_OPEN_SEARCH_BODY, &config.opensearch),
    ]
    .into_iter()
    .filter(|(_, obfuscator)| obfuscator.config().enabled)
}

/// Obfuscates a JSON query, and the values of its `transform_keys` as SQL. Returns `None` for an
/// empty query.
///
/// As in the Datadog Agent, the SQL uses the config of SQL spans but not their `db.type`, and a
/// value that cannot be obfuscated becomes [`SQL_OBFUSCATION_FAILURE_REPLACEMENT`].
fn obfuscate_json_query(
    obfuscator: &JsonObfuscator,
    sql_config: &SqlConfig,
    query: &str,
) -> Option<String> {
    if query.is_empty() {
        return None;
    }
    let outcome = obfuscator.obfuscate_with(query, |sql| {
        Ok::<_, Infallible>(match obfuscate_sql(sql, sql_config, DbmsKind::Generic) {
            Ok(obfuscated) => Cow::Owned(obfuscated),
            // Only the default mode of the Agent rejects a query with nothing in it.
            #[allow(deprecated)]
            Err(SqlObfuscationError::EmptyResult)
                if sql_config.obfuscation_mode != SqlObfuscationMode::Unspecified =>
            {
                Cow::Borrowed("")
            }
            Err(err) => {
                log::debug!("Failed to obfuscate a SQL value in a JSON query: {err}");
                Cow::Borrowed(SQL_OBFUSCATION_FAILURE_REPLACEMENT)
            }
        })
    });
    Some(outcome.output)
}

/// Borrows the `&str` view of a [`SpanText`] value unambiguously.
fn as_str<S: SpanText>(s: &S) -> &str {
    <S as Borrow<str>>::borrow(s)
}

/// Runs an obfuscator over a [`SpanText`] field and writes back through [`SpanText::from_owned`]
/// only on a hit. A `None` result leaves the field untouched, avoiding any allocation.
fn apply<S: SpanText>(field: &mut S, f: impl FnOnce(&str) -> Option<String>) {
    if let Some(new) = f(as_str(field)) {
        *field = S::from_owned(new);
    }
}

/// Obfuscates the fields of a [`v04::Span`].
///
/// Mirrors [`obfuscate_pb_span`] but targets the generic [`v04::Span`] whose string fields are the
/// immutable [`SpanText`] type. Each obfuscator has a cheap precheck, so unmodified fields don't
/// allocate.
pub fn obfuscate_v04_span<T: TraceData>(span: &mut v04::Span<T>, config: &ObfuscationConfig) {
    for span_event in &mut span.span_events {
        obfuscate_v04_span_event(span_event, config);
    }

    if config.credit_cards.enabled {
        for (key, value) in &mut span.meta {
            if !should_obfuscate_cc_key(as_str(key), config) {
                continue;
            }
            apply(value, |v| {
                obfuscate_card_number(v, config.credit_cards.luhn)
            });
        }
    }

    match as_str(&span.r#type) {
        "web" | "http" if !span.meta.is_empty() => {
            if let Some(url) = span.meta.get_mut(TAG_HTTPURL) {
                apply(url, |u| {
                    obfuscate_url(
                        u,
                        config.http.remove_query_string,
                        config.http.remove_path_digits,
                    )
                });
            }
        }
        "memcached" if config.memcached.enabled => {
            if let Some(cmd) = span.meta.get_mut(TAG_MEMCACHED_COMMAND) {
                apply(cmd, |c| {
                    obfuscate_memcached(c, config.memcached.keep_command)
                });
            }
        }
        "redis" => {
            apply(&mut span.resource, quantize_redis);
            if config.redis.enabled
                && !span.meta.is_empty()
                && let Some(redis_cmd) = span.meta.get_mut(TAG_REDIS_RAW_COMMAND)
            {
                if config.redis.remove_all_args {
                    apply(redis_cmd, obfuscate_redis_remove_all_args);
                } else {
                    apply(redis_cmd, obfuscate_redis);
                }
            }
        }
        "valkey" => {
            apply(&mut span.resource, quantize_redis);
            if config.valkey.enabled
                && !span.meta.is_empty()
                && let Some(valkey_cmd) = span.meta.get_mut(TAG_VALKEY_RAW_COMMAND)
            {
                if config.valkey.remove_all_args {
                    apply(valkey_cmd, obfuscate_redis_remove_all_args);
                } else {
                    apply(valkey_cmd, obfuscate_redis);
                }
            }
        }
        "sql" | "cassandra" => {
            obfuscate_v04_sql_span(span, config);
        }
        "elasticsearch" | "opensearch" => {
            for (key, obfuscator) in search_body_obfuscators(config) {
                if let Some(body) = span.meta.get_mut(key) {
                    apply(body, |q| obfuscate_json_query(obfuscator, &config.sql, q));
                }
            }
        }
        "mongodb" if config.mongodb.config().enabled => {
            if let Some(mongodb_query) = span.meta.get_mut(TAG_MONGO_DBQUERY) {
                apply(mongodb_query, |q| {
                    obfuscate_json_query(&config.mongodb, &config.sql, q)
                });
            }
        }
        _ => {}
    }

    replace_span_tags_v04(span, &config.tag_replace_rules);
}

/// Obfuscates the resource and SQL query attributes of a [`v04::Span`], matching the Datadog
/// Agent's `obfuscateSQLSpan` / `obfuscateSQLAttributes`.
fn obfuscate_v04_sql_span<T: TraceData>(span: &mut v04::Span<T>, config: &ObfuscationConfig) {
    let dbms = sql_dialect(span.meta.get(TAG_DBMS).map(as_str));
    let raw_resource = as_str(&span.resource);
    let obfuscated_resource = (!raw_resource.is_empty()).then(|| {
        // On failure the resource is discarded for the Agent's marker rather than forwarded
        // as sent; see `obfuscate_sql_resource`.
        T::Text::from_owned(obfuscate_sql_resource(raw_resource, &config.sql, dbms))
    });

    for key in SQL_QUERY_ATTRIBUTES {
        // `VecMap::remove` returns the effective (last) entry and drops any earlier shadowed
        // duplicates when the map is not deduped, while avoiding an extra `retain` pass when
        // the map is already deduped.
        let Some(val) = span.meta.remove(key) else {
            continue;
        };
        let raw_val = as_str(&val);
        if raw_val.is_empty() {
            if key != TAG_SQLQUERY {
                span.meta
                    .insert_or_replace(T::Text::from_static_str(key), val);
            }
            continue;
        }
        // For reference-counted text types (`BytesString`), cloning `obf` shares one allocation
        // between the resource and matching attributes.
        let obfuscated = match &obfuscated_resource {
            Some(obf) if raw_val == raw_resource => obf.clone(),
            _ => T::Text::from_owned(obfuscate_sql_resource(raw_val, &config.sql, dbms)),
        };
        span.meta
            .insert_or_replace(T::Text::from_static_str(key), obfuscated);
    }

    if let Some(obf) = obfuscated_resource {
        span.resource = obf;
    }
}

/// Obfuscates credit-card numbers inside the attributes of a [`v04::SpanEvent`].
fn obfuscate_v04_span_event<T: TraceData>(
    event: &mut v04::SpanEvent<T>,
    config: &ObfuscationConfig,
) {
    if !config.credit_cards.enabled {
        return;
    }
    for (k, v) in &mut event.attributes {
        if !should_obfuscate_cc_key(as_str(k), config) {
            continue;
        }
        match v {
            AttributeAnyValue::SingleValue(value) => {
                obfuscate_v04_attribute_value(value, config);
            }
            AttributeAnyValue::Array(values) => {
                for value in values.iter_mut() {
                    obfuscate_v04_attribute_value(value, config);
                }
            }
        }
    }
}

/// Obfuscates a single [`v04::AttributeArrayValue`] if it looks like a credit-card number.
///
/// Integers and doubles are stringified for the check. On a hit the variant becomes `String("?")`,
/// like [`obfuscate_attribute_array`] switching the pb value type to string.
fn obfuscate_v04_attribute_value<T: TraceData>(
    value: &mut AttributeArrayValue<T>,
    config: &ObfuscationConfig,
) {
    let is_card = match value {
        AttributeArrayValue::String(s) => is_card_number(as_str(s), config.credit_cards.luhn),
        AttributeArrayValue::Boolean(_) => false,
        AttributeArrayValue::Integer(i) => {
            with_decimal(*i, |s| is_card_number(s, config.credit_cards.luhn))
        }
        AttributeArrayValue::Double(d) => {
            with_decimal(*d, |s| is_card_number(s, config.credit_cards.luhn))
        }
    };
    if is_card {
        *value = AttributeArrayValue::String(T::Text::from_static_str("?"));
    }
}

/// Obfuscates the `attributes` common to every span of a trace chunk.
///
/// Chunk-level attributes are merged into each emitted span at encode time (see
/// `collect_attrs_v1` in the agentless encoder), so a card number or a tag matched by a
/// replacement rule stored there would otherwise reach the intake unredacted even though the
/// equivalent span-level tag is scrubbed by [`obfuscate_span`]. Only the generic credit-card
/// and tag-replace handling applies here: the per-span-type obfuscators (URL, SQL, redis, ...)
/// only make sense on a span's own tags.
///
/// Like the Datadog Agent, only the attributes are scanned: the chunk fields (e.g. the origin)
/// are left untouched.
pub fn obfuscate_chunk_attributes<C: TraceChunkMut>(chunk: &mut C, config: &ObfuscationConfig) {
    obfuscate_attributes_credit_cards(chunk, config);
    replace_chunk_tags(chunk, &config.tag_replace_rules);
}

/// Obfuscates the `attributes` common to every span of a [`v1::TraceChunk`], see
/// [`obfuscate_chunk_attributes`].
pub fn obfuscate_v1_chunk_attributes<T: TraceData>(
    chunk: &mut v1::TraceChunk<T>,
    config: &ObfuscationConfig,
) {
    obfuscate_chunk_attributes(chunk, config);
}

/// Obfuscates a span through the trace model traits.
///
/// Tags live in a single typed attribute map, unlike the split `meta`/`metrics` maps of
/// [`obfuscate_v04_span`]. Like the Datadog Agent, the credit-card scan only covers the
/// attributes, not the dedicated fields (e.g. `component`).
pub fn obfuscate_span<S: SpanMut>(span: &mut S, config: &ObfuscationConfig) {
    for event in span.span_events_mut() {
        obfuscate_attributes_credit_cards(event, config);
    }
    obfuscate_attributes_credit_cards(span, config);

    match span.typ() {
        "web" | "http" => {
            for key in distinct_string_entry_names(Concept::HTTP_URL) {
                apply_string_attr(span, key, |u| {
                    obfuscate_url(
                        u,
                        config.http.remove_query_string,
                        config.http.remove_path_digits,
                    )
                });
            }
        }
        "memcached" if config.memcached.enabled => {
            apply_string_attr(span, TAG_MEMCACHED_COMMAND, |c| {
                obfuscate_memcached(c, config.memcached.keep_command)
            });
        }
        "redis" => {
            apply_resource(span, quantize_redis);
            if config.redis.enabled {
                if config.redis.remove_all_args {
                    apply_string_attr(span, TAG_REDIS_RAW_COMMAND, obfuscate_redis_remove_all_args);
                } else {
                    apply_string_attr(span, TAG_REDIS_RAW_COMMAND, obfuscate_redis);
                }
            }
        }
        "valkey" => {
            apply_resource(span, quantize_redis);
            if config.valkey.enabled {
                if config.valkey.remove_all_args {
                    apply_string_attr(
                        span,
                        TAG_VALKEY_RAW_COMMAND,
                        obfuscate_redis_remove_all_args,
                    );
                } else {
                    apply_string_attr(span, TAG_VALKEY_RAW_COMMAND, obfuscate_redis);
                }
            }
        }
        "sql" | "cassandra" => {
            obfuscate_trait_sql_span(span, config);
        }
        "elasticsearch" | "opensearch" => {
            for (key, obfuscator) in search_body_obfuscators(config) {
                apply_string_attr(span, key, |q| {
                    obfuscate_json_query(obfuscator, &config.sql, q)
                });
            }
        }
        "mongodb" if config.mongodb.config().enabled => {
            apply_string_attr(span, TAG_MONGO_DBQUERY, |q| {
                obfuscate_json_query(&config.mongodb, &config.sql, q)
            });
        }
        _ => {}
    }

    replace_span_tags_trait(span, &config.tag_replace_rules);
}

/// Obfuscates the resource and SQL query attributes of a [`SpanMut`], matching the Datadog Agent's
/// `obfuscateSQLSpan` / `obfuscateSQLAttributes`.
fn obfuscate_trait_sql_span<S: SpanMut>(span: &mut S, config: &ObfuscationConfig) {
    let dbms = sql_dialect(span.attribute_str(TAG_DBMS));
    let obfuscated_resource = (!span.resource().is_empty()).then(|| {
        // On failure the resource is discarded for the Agent's marker rather than forwarded
        // as sent; see `obfuscate_sql_resource`.
        S::Text::from(obfuscate_sql_resource(span.resource(), &config.sql, dbms))
    });

    let sql_keys = core::iter::once(TAG_SQLQUERY)
        .chain(distinct_string_entry_names(Concept::DB_STATEMENT).filter(|&k| k != TAG_SQLQUERY));

    for key in sql_keys {
        let Some(raw_val) = span.attribute_str(key) else {
            continue;
        };
        if raw_val.is_empty() {
            if key == TAG_SQLQUERY {
                span.remove_attribute(key);
            }
            continue;
        }
        // `TraceText` clones share the buffer for reference-counted text types (`BytesString`),
        // sharing one allocation between the resource and matching attributes.
        let new_val = match &obfuscated_resource {
            Some(obf) if raw_val == span.resource() => obf.clone(),
            _ => S::Text::from(obfuscate_sql_resource(raw_val, &config.sql, dbms)),
        };
        if let Some(AttributeValue::String(slot)) = span.attribute_mut(key) {
            *slot = new_val;
        }
    }

    if let Some(obfuscated) = obfuscated_resource {
        span.set_resource(obfuscated);
    }
}

/// Obfuscates the fields of a [`v1::Span`], see [`obfuscate_span`].
pub fn obfuscate_v1_span<T: TraceData>(span: &mut v1::Span<T>, config: &ObfuscationConfig) {
    obfuscate_span(span, config);
}

/// Yields each distinct `ValueType::String` attribute name for `concept`, ignoring `when`
/// conditions so sensitive values are always scrubbed.
fn distinct_string_entry_names(concept: Concept) -> impl Iterator<Item = &'static str> {
    let entries = concept.entries();
    entries.iter().enumerate().filter_map(move |(i, entry)| {
        if entry.value_type != ValueType::String {
            return None;
        }
        let already_seen = entries[..i]
            .iter()
            .any(|prev| prev.value_type == ValueType::String && prev.name == entry.name);
        (!already_seen).then_some(entry.name)
    })
}

/// Runs an obfuscator over a `String`-valued attribute, writing it back only on a hit. Other
/// values and missing keys are left untouched.
fn apply_string_attr<A: AttributesMut>(
    attrs: &mut A,
    key: &str,
    f: impl FnOnce(&str) -> Option<String>,
) {
    if let Some(AttributeValue::String(value)) = attrs.attribute_mut(key)
        && let Some(new) = f(value.as_str())
    {
        *value = A::Text::from(new);
    }
}

/// Obfuscates credit-card numbers in the attributes of a span, span event or chunk.
fn obfuscate_attributes_credit_cards<A: AttributesMut>(attrs: &mut A, config: &ObfuscationConfig) {
    if !config.credit_cards.enabled {
        return;
    }
    attrs.retain_attributes(|key, value| {
        if should_obfuscate_cc_key(key, config) {
            obfuscate_attribute_credit_card(value, config, key);
        }
        true
    });
}

/// Obfuscates a single [`AttributeValue`] in place if it looks like a credit-card number.
///
/// `String`, `Int`, and `Float` values are checked (stringifying the latter two); on a hit the
/// value becomes `String("?")`, mirroring [`obfuscate_v04_attribute_value`]. `Array` elements and
/// `KeyValueList` entries are checked recursively. `Bool` and `Bytes` are left untouched: they
/// can't hold a card number in a form the check below understands.
///
/// `path` is the dotted key this value will be flattened to by the agentless encoder (see
/// `flatten_attr_into_v1`), e.g. `"payment.account_id"` for the `account_id` entry nested inside
/// a `payment` `KeyValueList` attribute. `should_obfuscate_cc_key`'s exemption list is keyed by
/// that final flattened name, not the immediate child key, so nested entries must check against
/// the accumulated path rather than their own key alone.
fn obfuscate_attribute_credit_card<V: ValueTypes>(
    value: &mut AttributeValue<V>,
    config: &ObfuscationConfig,
    path: &str,
) {
    match value {
        AttributeValue::String(s) => {
            if is_card_number(s.as_str(), config.credit_cards.luhn) {
                *s = V::Text::from_static("?");
            }
        }
        AttributeValue::Int(i) => {
            if with_decimal(*i, |s| is_card_number(s, config.credit_cards.luhn)) {
                *value = AttributeValue::String(V::Text::from_static("?"));
            }
        }
        AttributeValue::Float(f) => {
            if with_decimal(*f, |s| is_card_number(s, config.credit_cards.luhn)) {
                *value = AttributeValue::String(V::Text::from_static("?"));
            }
        }
        AttributeValue::Array(values) => {
            for v in ValueArrayMut::iter_mut(values) {
                obfuscate_attribute_credit_card(v, config, path);
            }
        }
        AttributeValue::KeyValueList(map) => {
            for (k, v) in ValueMapMut::iter_mut(map) {
                // Values that cannot hold a card number are skipped before the child path is
                // built, since building it allocates.
                if matches!(v, AttributeValue::Bool(_) | AttributeValue::Bytes(_)) {
                    continue;
                }
                let child_path = format!("{path}.{k}");
                if should_obfuscate_cc_key(&child_path, config) {
                    obfuscate_attribute_credit_card(v, config, &child_path);
                }
            }
        }
        AttributeValue::Bool(_) | AttributeValue::Bytes(_) => {}
    }
}

/// `should_obfuscate_cc_key` returns true if the value for the given key should be obfuscated
/// This is used to skip known safe attributes and specifically configured safe tags
fn should_obfuscate_cc_key(key: &str, config: &ObfuscationConfig) -> bool {
    match key {
	     | "_sample_rate"
		 | "_sampling_priority_v1"
		 | "account_id"
		 | "aws_account"
		 | "aws.account.id"
		 | "aws.target.account.id"
		 | "cloud.account.id"
		 | "error"
		 | "error.msg"
		 | "error.type"
		 | "error.stack"
		 | "env"
		 | "graphql.field"
		 | "graphql.query"
		 | "graphql.type"
		 | "graphql.operation.name"
		 | "grpc.code"
		 | "grpc.method"
		 | "grpc.request"
		 | "http.status_code"
		 | "http.method"
		 | "runtime-id"
		 | "out.host"
		 | "out.port"
		 | "sampling.priority"
		 | "span.type"
		 | "span.name"
		 | "service.name"
		 | "service"
		 | "sql.query"
		 | "version"
		  // Data Job Monitoring tags - these values are frequently similar to credit card numbers
		 | "databricks_job_id"
		 | "databricks_job_run_id"
		 | "databricks_task_run_id"
		 | "config.spark_app_startTime"
		 | "config.spark_databricks_job_parentRunId" =>
		{return false;}
		_=> {}
	}
    if is_hidden_tag(key) {
        return false;
    }
    if config.credit_cards.keep_values.contains(key) {
        return false;
    }
    true
}

#[cfg(test)]
mod sql_test_cases {
    use crate::sql::SQL_NON_PARSABLE_REPLACEMENT;

    /// Non-empty SQL resources that can't be read or tokenize to nothing, so obfuscation fails and
    /// the Agent's `Non-parsable SQL query` marker has to replace them. The cases with text carry
    /// some that no test expects to see again, so a resource forwarded as sent instead of discarded
    /// fails loudly.
    const UNOBFUSCATABLE_LINE_COMMENT: &str = "-- SELECT secret-hunter2-must-not-leak";
    const UNOBFUSCATABLE_BLOCK_COMMENT: &str = "/* SELECT secret-hunter2-must-not-leak */";

    const UNTERMINATED_STRING: &str = "SELECT 'secret-hunter2-must-not-leak FROM t";

    pub(super) const UNOBFUSCATABLE_SQL: &[&str] = &[
        "   ",
        "\n\t \r\n",
        UNOBFUSCATABLE_LINE_COMMENT,
        UNOBFUSCATABLE_BLOCK_COMMENT,
        UNTERMINATED_STRING,
    ];

    pub(super) struct SqlSpanCase {
        pub name: &'static str,
        pub span_type: &'static str,
        pub resource: &'static str,
        pub attrs: &'static [(&'static str, &'static str)],
        pub expected_resource: &'static str,
        pub expected_attrs: &'static [(&'static str, Option<&'static str>)],
    }

    const SINGLE_SPAN_TYPE_CASES: &[SqlSpanCase] = &[
        SqlSpanCase {
            name: "bind_parameters_group_whatever_the_dbms_hint",
            span_type: "sql",
            resource: "SELECT * FROM t WHERE id IN (?, ?, ?)",
            attrs: &[
                ("db.type", "postgresql"),
                ("sql.query", "SELECT * FROM t WHERE id IN (?, ?, ?)"),
                ("db.statement", "INSERT INTO t (a, b) VALUES (?, ?), (?, ?)"),
            ],
            expected_resource: "SELECT * FROM t WHERE id IN ( ? )",
            expected_attrs: &[
                ("sql.query", Some("SELECT * FROM t WHERE id IN ( ? )")),
                ("db.statement", Some("INSERT INTO t ( a, b ) VALUES ( ? )")),
            ],
        },
        SqlSpanCase {
            name: "empty_resource_no_attrs",
            span_type: "sql",
            resource: "",
            attrs: &[],
            expected_resource: "",
            expected_attrs: &[("sql.query", None)],
        },
        SqlSpanCase {
            name: "empty_resource_with_sql_attributes",
            span_type: "sql",
            resource: "",
            attrs: &[
                ("sql.query", "SELECT * FROM users WHERE id = 1"),
                ("db.statement", "SELECT * FROM orders WHERE id = 2"),
                ("db.query.text", "SELECT * FROM items WHERE id = 3"),
            ],
            expected_resource: "",
            expected_attrs: &[
                ("sql.query", Some("SELECT * FROM users WHERE id = ?")),
                ("db.statement", Some("SELECT * FROM orders WHERE id = ?")),
                ("db.query.text", Some("SELECT * FROM items WHERE id = ?")),
            ],
        },
        SqlSpanCase {
            name: "empty_attributes_with_non_empty_resource",
            span_type: "sql",
            resource: "SELECT * FROM users WHERE id = 42",
            attrs: &[
                ("sql.query", ""),
                ("db.statement", ""),
                ("db.query.text", ""),
            ],
            expected_resource: "SELECT * FROM users WHERE id = ?",
            expected_attrs: &[
                ("sql.query", None),
                ("db.statement", Some("")),
                ("db.query.text", Some("")),
            ],
        },
        SqlSpanCase {
            name: "empty_attributes_with_empty_resource",
            span_type: "sql",
            resource: "",
            attrs: &[
                ("sql.query", ""),
                ("db.statement", ""),
                ("db.query.text", ""),
            ],
            expected_resource: "",
            expected_attrs: &[
                ("sql.query", None),
                ("db.statement", Some("")),
                ("db.query.text", Some("")),
            ],
        },
        SqlSpanCase {
            name: "non_sql_span_leaves_sql_attributes_untouched",
            span_type: "http",
            resource: "GET /users",
            attrs: &[
                ("sql.query", "SELECT * FROM users WHERE id = 42"),
                ("db.statement", "SELECT * FROM users WHERE id = 42"),
                ("db.query.text", "SELECT * FROM users WHERE id = 42"),
            ],
            expected_resource: "GET /users",
            expected_attrs: &[
                ("sql.query", Some("SELECT * FROM users WHERE id = 42")),
                ("db.statement", Some("SELECT * FROM users WHERE id = 42")),
                ("db.query.text", Some("SELECT * FROM users WHERE id = 42")),
            ],
        },
    ];

    /// Shared SQL span obfuscation cases exercised identically across pb, v0.4, and v1/generic
    /// span representations.
    pub(super) fn cases() -> Vec<SqlSpanCase> {
        let mut cases = Vec::new();
        for span_type in ["sql", "cassandra"] {
            cases.push(SqlSpanCase {
                name: "absent_sql_query_not_added",
                span_type,
                resource: "SELECT * FROM users WHERE id = 42",
                attrs: &[],
                expected_resource: "SELECT * FROM users WHERE id = ?",
                expected_attrs: &[("sql.query", None)],
            });
            for resource in UNOBFUSCATABLE_SQL {
                cases.push(SqlSpanCase {
                    name: "unparsable_resource_absent_sql_query",
                    span_type,
                    resource,
                    attrs: &[],
                    expected_resource: SQL_NON_PARSABLE_REPLACEMENT,
                    expected_attrs: &[("sql.query", None)],
                });
            }
            cases.extend([
                SqlSpanCase {
                    name: "matching_valid_sql_attributes",
                    span_type,
                    resource: "SELECT * FROM users WHERE id = 42",
                    attrs: &[
                        ("sql.query", "SELECT * FROM users WHERE id = 42"),
                        ("db.statement", "SELECT * FROM users WHERE id = 42"),
                        ("db.query.text", "SELECT * FROM users WHERE id = 42"),
                    ],
                    expected_resource: "SELECT * FROM users WHERE id = ?",
                    expected_attrs: &[
                        ("sql.query", Some("SELECT * FROM users WHERE id = ?")),
                        ("db.statement", Some("SELECT * FROM users WHERE id = ?")),
                        ("db.query.text", Some("SELECT * FROM users WHERE id = ?")),
                    ],
                },
                SqlSpanCase {
                    name: "matching_unparsable_sql_attributes",
                    span_type,
                    resource: UNOBFUSCATABLE_LINE_COMMENT,
                    attrs: &[
                        ("sql.query", UNOBFUSCATABLE_LINE_COMMENT),
                        ("db.statement", UNOBFUSCATABLE_LINE_COMMENT),
                        ("db.query.text", UNOBFUSCATABLE_LINE_COMMENT),
                    ],
                    expected_resource: SQL_NON_PARSABLE_REPLACEMENT,
                    expected_attrs: &[
                        ("sql.query", Some(SQL_NON_PARSABLE_REPLACEMENT)),
                        ("db.statement", Some(SQL_NON_PARSABLE_REPLACEMENT)),
                        ("db.query.text", Some(SQL_NON_PARSABLE_REPLACEMENT)),
                    ],
                },
                SqlSpanCase {
                    name: "unterminated_strings",
                    span_type,
                    resource: UNTERMINATED_STRING,
                    attrs: &[
                        ("sql.query", UNTERMINATED_STRING),
                        ("db.statement", "SELECT 1"),
                        ("db.query.text", "SELECT \"hunter2"),
                    ],
                    expected_resource: SQL_NON_PARSABLE_REPLACEMENT,
                    expected_attrs: &[
                        ("sql.query", Some(SQL_NON_PARSABLE_REPLACEMENT)),
                        ("db.statement", Some("SELECT ?")),
                        ("db.query.text", Some(SQL_NON_PARSABLE_REPLACEMENT)),
                    ],
                },
                SqlSpanCase {
                    name: "distinct_sql_attributes_with_dbms_hint_and_unparsable",
                    span_type,
                    resource: "SELECT * FROM users WHERE id = 42",
                    attrs: &[
                        ("db.type", "postgresql"),
                        ("sql.query", "select users.custom #> '{a,b}' from users"),
                        (
                            "db.statement",
                            "SELECT * FROM orders WHERE secret = 'hunter2'",
                        ),
                        ("db.query.text", UNOBFUSCATABLE_BLOCK_COMMENT),
                    ],
                    expected_resource: "SELECT * FROM users WHERE id = ?",
                    expected_attrs: &[
                        ("sql.query", Some("select users.custom")),
                        (
                            "db.statement",
                            Some("SELECT * FROM orders WHERE secret = ?"),
                        ),
                        ("db.query.text", Some(SQL_NON_PARSABLE_REPLACEMENT)),
                    ],
                },
            ]);
        }

        cases.extend(SINGLE_SPAN_TYPE_CASES.iter().map(|c| SqlSpanCase { ..*c }));
        cases
    }
}

#[cfg(test)]
mod tests {
    use super::{
        obfuscate_pb_span, obfuscate_resource_for_stats,
        sql_test_cases::{self, UNOBFUSCATABLE_SQL},
    };
    use crate::{
        obfuscation_config::{self, SqlConfig, SqlObfuscationMode},
        replacer,
        sql::SQL_NON_PARSABLE_REPLACEMENT,
    };
    use libdd_trace_utils::test_utils;

    // test helper with default params
    fn obfuscate_stats(span_type: &str, resource: &str) -> Option<String> {
        obfuscate_resource_for_stats(span_type, resource, None, &SqlConfig::default())
    }

    #[cfg_attr(miri, ignore = "obfuscates plain pb span strings; no unsafe in path")]
    #[test]
    fn test_obfuscate_resource_for_stats_sql() {
        let result = obfuscate_stats("sql", "SELECT * FROM users WHERE id = 42");
        assert_eq!(result.unwrap(), "SELECT * FROM users WHERE id = ?");
    }

    #[cfg_attr(miri, ignore = "obfuscates plain pb span strings; no unsafe in path")]
    #[test]
    fn test_obfuscate_resource_for_stats_cassandra() {
        let result = obfuscate_stats("cassandra", "SELECT * FROM table1 WHERE id = 42");
        assert_eq!(result.unwrap(), "SELECT * FROM table1 WHERE id = ?");
    }

    #[cfg_attr(miri, ignore = "obfuscates plain pb span strings; no unsafe in path")]
    #[test]
    fn test_obfuscate_resource_for_stats_redis() {
        let result = obfuscate_stats("redis", "SET mykey myvalue\nGET mykey");
        assert!(result.is_some());
        // quantize_redis_string extracts command names
        assert_eq!(result.unwrap(), "SET GET");
    }

    #[cfg_attr(miri, ignore = "obfuscates plain pb span strings; no unsafe in path")]
    #[test]
    fn test_obfuscate_resource_for_stats_valkey() {
        let result = obfuscate_stats("valkey", "SET mykey myvalue\nGET mykey");
        assert_eq!(result.unwrap(), "SET GET");
    }

    #[cfg_attr(miri, ignore = "obfuscates plain pb span strings; no unsafe in path")]
    #[test]
    fn test_obfuscate_resource_for_stats_no_match() {
        assert!(obfuscate_stats("http", "/api/users").is_none());
        assert!(obfuscate_stats("web", "/api/users").is_none());
        assert!(obfuscate_stats("grpc", "MyService/MyMethod").is_none());
    }

    #[cfg_attr(miri, ignore = "obfuscates plain pb span strings; no unsafe in path")]
    #[test]
    fn test_obfuscate_resource_for_stats_empty_sql() {
        assert!(obfuscate_stats("sql", "").is_none());
    }

    /// Stats must get the same resource as the span, so the hint matters in the same modes.
    #[cfg_attr(miri, ignore = "obfuscates plain pb span strings; no unsafe in path")]
    #[test]
    fn test_obfuscate_resource_for_stats_dbms_hint() {
        let default = SqlConfig::default();
        let obfuscate_only = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::ObfuscateOnly,
            ..Default::default()
        };
        let json_operator = "SELECT doc #>> '{a,b}' FROM t";
        for (config, resource, expected) in [
            (&default, json_operator, "SELECT doc"),
            (
                &default,
                "SELECT * FROM t WHERE id IN (?, ?, ?)",
                "SELECT * FROM t WHERE id IN ( ? )",
            ),
            (&obfuscate_only, json_operator, "SELECT doc #>> ? FROM t"),
        ] {
            assert_eq!(
                obfuscate_resource_for_stats("sql", resource, Some("postgresql"), config)
                    .as_deref(),
                Some(expected),
                "resource: {resource:?}, mode: {:?}",
                config.obfuscation_mode
            );
        }
    }

    /// A stats resource that cannot be obfuscated has to aggregate under the Agent's marker.
    /// `None` would make the concentrator keep the resource as sent, forwarding the SQL text.
    /// See <https://github.com/DataDog/libdatadog/issues/2541>.
    #[cfg_attr(miri, ignore = "obfuscates plain pb span strings; no unsafe in path")]
    #[test]
    fn test_obfuscate_resource_for_stats_unobfuscatable_sql() {
        for resource in UNOBFUSCATABLE_SQL {
            for span_type in ["sql", "cassandra"] {
                assert_eq!(
                    obfuscate_stats(span_type, resource).as_deref(),
                    Some(SQL_NON_PARSABLE_REPLACEMENT),
                    "{span_type} resource: {resource:?}"
                );
            }
        }
    }

    #[cfg_attr(miri, ignore = "obfuscates plain pb span strings; no unsafe in path")]
    #[test]
    fn test_obfuscates_span_url_strings() {
        let mut span = test_utils::create_test_span(111, 222, 0, 1, true);
        span.r#type = "http".to_string();
        span.meta.insert(
            "http.url".to_string(),
            "http://foo.com/id/123/page/q?search=bar&page=2".to_string(),
        );
        let obf_config = obfuscation_config::ObfuscationConfig {
            http: obfuscation_config::HttpConfig {
                remove_query_string: true,
                remove_path_digits: true,
            },
            ..Default::default()
        };
        obfuscate_pb_span(&mut span, &obf_config);
        assert_eq!(
            span.meta.get("http.url").unwrap(),
            "http://foo.com/id/?/page/q?"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_replace_span_tags() {
        let mut span = test_utils::create_test_span(111, 222, 0, 1, true);
        span.meta
            .insert("custom.tag".to_string(), "/foo/bar/foo".to_string());

        let parsed_rules = replacer::parse_rules_from_string(
            r#"[{"name": "custom.tag", "pattern": "(/foo/bar/).*", "repl": "${1}extra"}]"#,
        )
        .unwrap();
        let obf_config = obfuscation_config::ObfuscationConfig {
            tag_replace_rules: parsed_rules,
            ..Default::default()
        };

        obfuscate_pb_span(&mut span, &obf_config);

        assert_eq!(span.meta.get("custom.tag").unwrap(), "/foo/bar/extra");
    }

    #[cfg_attr(miri, ignore = "obfuscates plain pb span strings; no unsafe in path")]
    #[test]
    fn obfuscate_all_redis_args() {
        let mut span = test_utils::create_test_span(111, 222, 0, 1, true);
        span.r#type = "redis".to_string();
        span.meta.insert(
            "redis.raw_command".to_string(),
            "GEOADD key longitude latitude member".to_string(),
        );
        let obf_config = obfuscation_config::ObfuscationConfig {
            redis: obfuscation_config::RedisConfig {
                enabled: true,
                remove_all_args: true,
            },
            ..Default::default()
        };
        obfuscate_pb_span(&mut span, &obf_config);
        assert_eq!(span.meta.get("redis.raw_command").unwrap(), "GEOADD ?");
    }

    #[cfg_attr(miri, ignore = "obfuscates plain pb span strings; no unsafe in path")]
    #[test]
    fn obfuscate_redis_raw_query() {
        let mut span = test_utils::create_test_span(111, 222, 0, 1, true);
        span.r#type = "redis".to_string();
        span.meta.insert(
            "redis.raw_command".to_string(),
            "GEOADD key longitude latitude member".to_string(),
        );
        let obf_config = obfuscation_config::ObfuscationConfig {
            redis: obfuscation_config::RedisConfig {
                enabled: true,
                remove_all_args: false,
            },
            ..Default::default()
        };
        obfuscate_pb_span(&mut span, &obf_config);
        assert_eq!(
            span.meta.get("redis.raw_command").unwrap(),
            "GEOADD key longitude latitude ?"
        );
    }

    #[cfg_attr(miri, ignore = "obfuscates plain pb span strings; no unsafe in path")]
    #[test]
    fn obfuscate_credit_card_arbitrary_meta_key() {
        let mut span = test_utils::create_test_span(111, 222, 0, 1, true);
        span.meta.insert(
            "some.custom.tag".to_string(),
            "4111111111111111".to_string(),
        );
        let obf_config = obfuscation_config::ObfuscationConfig::default();
        obfuscate_pb_span(&mut span, &obf_config);
        assert_eq!(span.meta.get("some.custom.tag").unwrap(), "?");
    }

    #[cfg_attr(miri, ignore = "obfuscates plain pb span strings; no unsafe in path")]
    #[test]
    fn obfuscate_credit_card_keep_values_skipped() {
        let mut span = test_utils::create_test_span(111, 222, 0, 1, true);
        span.meta
            .insert("protected.key".to_string(), "4111111111111111".to_string());
        let obf_config = obfuscation_config::ObfuscationConfig {
            credit_cards: obfuscation_config::CreditCardConfig {
                enabled: true,
                luhn: false,
                keep_values: core::iter::once("protected.key".to_string()).collect(),
            },
            ..Default::default()
        };
        obfuscate_pb_span(&mut span, &obf_config);
        assert_eq!(span.meta.get("protected.key").unwrap(), "4111111111111111");
    }

    #[cfg_attr(miri, ignore = "obfuscates plain pb span strings; no unsafe in path")]
    #[test]
    fn obfuscate_credit_card_skip_list_key_skipped() {
        // Every key in the built-in skip-list inside should_obfuscate_cc_key, matching the
        // Agent's ShouldObfuscateCCKey.
        let keys = [
            "_sample_rate",
            "_sampling_priority_v1",
            "account_id",
            "aws_account",
            "aws.account.id",
            "aws.target.account.id",
            "cloud.account.id",
            "error",
            "error.msg",
            "error.type",
            "error.stack",
            "env",
            "graphql.field",
            "graphql.query",
            "graphql.type",
            "graphql.operation.name",
            "grpc.code",
            "grpc.method",
            "grpc.request",
            "http.status_code",
            "http.method",
            "runtime-id",
            "out.host",
            "out.port",
            "sampling.priority",
            "span.type",
            "span.name",
            "service.name",
            "service",
            "sql.query",
            "version",
            "databricks_job_id",
            "databricks_job_run_id",
            "databricks_task_run_id",
            "config.spark_app_startTime",
            "config.spark_databricks_job_parentRunId",
        ];
        let mut span = test_utils::create_test_span(111, 222, 0, 1, true);
        for key in keys {
            span.meta
                .insert(key.to_string(), "4111111111111111".to_string());
        }
        let obf_config = obfuscation_config::ObfuscationConfig::default();
        assert!(obf_config.credit_cards.enabled);
        obfuscate_pb_span(&mut span, &obf_config);
        for key in keys {
            assert_eq!(span.meta.get(key).unwrap(), "4111111111111111", "{key}");
        }
    }

    /// The go-sqllexer modes know every `db.type` that go-sqllexer does, in stats and in each kind
    /// of span.
    #[cfg_attr(miri, ignore = "obfuscates plain span strings; no unsafe in path")]
    #[test]
    #[allow(deprecated)]
    fn test_sql_dialect_names() {
        use super::{obfuscate_v1_span, obfuscate_v04_span};
        use libdd_trace_utils::span::{v1, v04};

        const BACKSLASH: &str = r"SELECT * FROM t WHERE a = 'C:\' AND b = 'hunter2'";
        const BRACKETS: &str = "SELECT [it's], 'hunter2'";
        const BOTH_MASKED: &str = "SELECT * FROM t WHERE a = ? AND b = ?";

        for (resource, db_type, expected) in [
            (BACKSLASH, "sqlserver", BOTH_MASKED),
            (BACKSLASH, "sql-server", BOTH_MASKED),
            (BACKSLASH, "postgres", BOTH_MASKED),
            (BACKSLASH, "ibm_db2", BOTH_MASKED),
            (BRACKETS, "sqlserver", "SELECT it's, ?"),
            (BRACKETS, "sql-server", "SELECT it's, ?"),
            // go-sqllexer matches names exactly.
            (
                r"SELECT * FROM t WHERE a = 'say \' hunter2' AND b = 5",
                "MSSQL",
                BOTH_MASKED,
            ),
        ] {
            for obfuscation_mode in [
                SqlObfuscationMode::ObfuscateOnly,
                SqlObfuscationMode::ObfuscateAndNormalize,
            ] {
                let mut config = obfuscation_config::ObfuscationConfig::default();
                config.sql.obfuscation_mode = obfuscation_mode;

                let stats =
                    obfuscate_resource_for_stats("sql", resource, Some(db_type), &config.sql);

                let mut pb_span = test_utils::create_test_span(111, 222, 0, 1, true);
                pb_span.r#type = "sql".to_owned();
                pb_span.resource = resource.to_owned();
                pb_span
                    .meta
                    .insert("db.type".to_owned(), db_type.to_owned());
                obfuscate_pb_span(&mut pb_span, &config);

                let mut v04_span = v04::SpanBytes {
                    r#type: "sql".into(),
                    resource: resource.into(),
                    ..Default::default()
                };
                v04_span.meta.insert("db.type".into(), db_type.into());
                obfuscate_v04_span(&mut v04_span, &config);

                let mut v1_span = v1::SpanBytes {
                    r#type: "sql".into(),
                    resource: resource.into(),
                    ..Default::default()
                };
                v1_span
                    .attributes
                    .insert("db.type".into(), v1::AttributeValue::String(db_type.into()));
                obfuscate_v1_span(&mut v1_span, &config);

                for (kind, got) in [
                    ("stats", stats.as_deref()),
                    ("pb", Some(pb_span.resource.as_str())),
                    ("v0.4", Some(v04_span.resource.as_str())),
                    ("v1", Some(v1_span.resource.as_str())),
                ] {
                    assert_eq!(
                        got,
                        Some(expected),
                        "{kind}, {obfuscation_mode:?}, {db_type}: {resource}"
                    );
                }
            }
        }

        // The default mode doesn't use them.
        assert_eq!(
            obfuscate_resource_for_stats(
                "sql",
                "SELECT [a] FROM t",
                Some("sqlserver"),
                &SqlConfig::default()
            ),
            obfuscate_stats("sql", "SELECT [a] FROM t"),
        );
    }

    #[cfg_attr(miri, ignore = "obfuscates plain span strings; no unsafe in path")]
    #[test]
    fn obfuscate_sql_span_cases() {
        for case in sql_test_cases::cases() {
            let mut span = test_utils::create_test_span(111, 222, 0, 1, true);
            span.r#type = case.span_type.to_string();
            span.resource = case.resource.to_string();
            for (k, v) in case.attrs {
                span.meta.insert((*k).to_string(), (*v).to_string());
            }
            obfuscate_pb_span(&mut span, &obfuscation_config::ObfuscationConfig::default());
            assert_eq!(
                span.resource, case.expected_resource,
                "pb/{} ({}, resource: {:?})",
                case.name, case.span_type, case.resource
            );
            for (k, expected) in case.expected_attrs {
                assert_eq!(
                    span.meta.get(*k).map(String::as_str),
                    *expected,
                    "pb/{} ({}, attr: {k})",
                    case.name,
                    case.span_type
                );
            }
        }
    }
}

#[cfg(test)]
mod v04_tests {
    use super::{obfuscate_v04_span, sql_test_cases};
    use crate::obfuscation_config::{
        CreditCardConfig, HttpConfig, MemcachedConfig, ObfuscationConfig, RedisConfig,
    };
    use crate::replacer;
    use libdd_tinybytes::BytesString;
    use libdd_trace_utils::span::{
        SharedDictBytes,
        v04::{AttributeAnyValue, AttributeArrayValue, SpanBytes, SpanEventBytes},
        v05,
    };
    use std::collections::HashMap;

    fn bs(s: &str) -> BytesString {
        BytesString::from_string(s.to_string())
    }

    fn test_span() -> SpanBytes {
        SpanBytes {
            service: bs("test-service"),
            name: bs("test_name"),
            resource: bs("test-resource"),
            ..Default::default()
        }
    }

    #[test]
    fn test_obfuscates_span_url_strings() {
        let mut span = test_span();
        span.r#type = bs("http");
        span.meta.insert(
            bs("http.url"),
            bs("http://foo.com/id/123/page/q?search=bar&page=2"),
        );
        let obf_config = ObfuscationConfig {
            http: HttpConfig {
                remove_query_string: true,
                remove_path_digits: true,
            },
            ..Default::default()
        };
        obfuscate_v04_span(&mut span, &obf_config);
        assert_eq!(
            span.meta.get("http.url").unwrap().as_str(),
            "http://foo.com/id/?/page/q?"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_replace_span_tags() {
        let mut span = test_span();
        span.meta.insert(bs("custom.tag"), bs("/foo/bar/foo"));

        let parsed_rules = replacer::parse_rules_from_string(
            r#"[{"name": "custom.tag", "pattern": "(/foo/bar/).*", "repl": "${1}extra"}]"#,
        )
        .unwrap();
        let obf_config = ObfuscationConfig {
            tag_replace_rules: parsed_rules,
            ..Default::default()
        };

        obfuscate_v04_span(&mut span, &obf_config);

        assert_eq!(
            span.meta.get("custom.tag").unwrap().as_str(),
            "/foo/bar/extra"
        );
    }

    #[test]
    fn obfuscate_all_redis_args() {
        let mut span = test_span();
        span.r#type = bs("redis");
        span.meta.insert(
            bs("redis.raw_command"),
            bs("GEOADD key longitude latitude member"),
        );
        let obf_config = ObfuscationConfig {
            redis: RedisConfig {
                enabled: true,
                remove_all_args: true,
            },
            ..Default::default()
        };
        obfuscate_v04_span(&mut span, &obf_config);
        assert_eq!(
            span.meta.get("redis.raw_command").unwrap().as_str(),
            "GEOADD ?"
        );
    }

    #[test]
    fn obfuscate_redis_raw_query() {
        let mut span = test_span();
        span.r#type = bs("redis");
        span.meta.insert(
            bs("redis.raw_command"),
            bs("GEOADD key longitude latitude member"),
        );
        let obf_config = ObfuscationConfig {
            redis: RedisConfig {
                enabled: true,
                remove_all_args: false,
            },
            ..Default::default()
        };
        obfuscate_v04_span(&mut span, &obf_config);
        assert_eq!(
            span.meta.get("redis.raw_command").unwrap().as_str(),
            "GEOADD key longitude latitude ?"
        );
    }

    #[test]
    fn obfuscate_sql_span_cases() {
        for case in sql_test_cases::cases() {
            let mut span = test_span();
            span.r#type = bs(case.span_type);
            span.resource = bs(case.resource);
            for (k, v) in case.attrs {
                span.meta.insert(bs(k), bs(v));
            }
            obfuscate_v04_span(&mut span, &ObfuscationConfig::default());
            assert_eq!(
                span.resource.as_str(),
                case.expected_resource,
                "v04/{} ({}, resource: {:?})",
                case.name,
                case.span_type,
                case.resource
            );
            for (k, expected) in case.expected_attrs {
                assert_eq!(
                    span.meta.get(*k).map(BytesString::as_str),
                    *expected,
                    "v04/{} ({}, attr: {k})",
                    case.name,
                    case.span_type
                );
            }
        }
    }

    /// Duplicate SQL metadata entries in a v0.4 `VecMap` must not leave earlier shadowed raw SQL
    /// values behind in `span.meta` (which v0.5 conversion interns into the shared dictionary
    /// before resolving duplicate keys).
    #[cfg_attr(miri, ignore = "obfuscates plain span strings; no unsafe in path")]
    #[test]
    fn obfuscate_sql_duplicate_meta_keys_drop_shadowed_raw_sql() {
        let mut span = test_span();
        span.r#type = bs("sql");
        span.resource = bs("SELECT * FROM users WHERE id = 42");
        let shadowed = [
            (
                "sql.query",
                "SELECT * FROM secrets WHERE token = 'raw_sql_query_secret'",
            ),
            (
                "db.statement",
                "SELECT * FROM secrets WHERE token = 'raw_db_statement_secret'",
            ),
            (
                "db.query.text",
                "SELECT * FROM secrets WHERE token = 'raw_db_query_text_secret'",
            ),
        ];
        for (k, v) in shadowed {
            span.meta.insert(bs(k), bs(v));
        }
        // Later entries shadow the earlier raw ones (last-write-wins).
        span.meta
            .insert(bs("sql.query"), bs("SELECT * FROM users WHERE id = 42"));
        span.meta
            .insert(bs("db.statement"), bs("SELECT * FROM orders WHERE id = 99"));
        span.meta
            .insert(bs("db.query.text"), bs("SELECT * FROM items WHERE id = 7"));

        obfuscate_v04_span(&mut span, &ObfuscationConfig::default());

        assert_eq!(span.resource.as_str(), "SELECT * FROM users WHERE id = ?");
        assert_eq!(
            span.meta.get("sql.query").map(BytesString::as_str),
            Some("SELECT * FROM users WHERE id = ?")
        );
        assert_eq!(
            span.meta.get("db.statement").map(BytesString::as_str),
            Some("SELECT * FROM orders WHERE id = ?")
        );
        assert_eq!(
            span.meta.get("db.query.text").map(BytesString::as_str),
            Some("SELECT * FROM items WHERE id = ?")
        );
        for (k, raw) in shadowed {
            assert_eq!(
                span.meta
                    .iter()
                    .filter(|(key, _)| key.as_str() == k)
                    .count(),
                1,
                "expected exactly one entry for {k}"
            );
            assert!(
                span.meta.iter().all(|(_, v)| v.as_str() != raw),
                "shadowed raw SQL survived in span.meta for {k}"
            );
        }
        let mut dict = SharedDictBytes::default();
        v05::from_v04_span(&span, &mut dict).unwrap();
        for (k, raw) in shadowed {
            assert!(
                dict.iter().all(|s| s.as_str() != raw),
                "shadowed raw SQL leaked into v0.5 dictionary for {k}"
            );
        }
    }

    /// Duplicate v0.4 SQL metadata entries whose effective (last) value is empty must still drop
    /// earlier shadowed raw SQL entries: `sql.query` is deleted completely, while `db.statement`
    /// and `db.query.text` retain only a single empty entry.
    #[test]
    fn obfuscate_sql_duplicate_empty_last_meta_keys_drop_shadowed_raw_sql() {
        let shadowed = [
            (
                "sql.query",
                "SELECT * FROM secrets WHERE token = 'raw_sql_query_secret'",
            ),
            (
                "db.statement",
                "SELECT * FROM secrets WHERE token = 'raw_db_statement_secret'",
            ),
            (
                "db.query.text",
                "SELECT * FROM secrets WHERE token = 'raw_db_query_text_secret'",
            ),
        ];
        let mut empty_last = test_span();
        empty_last.r#type = bs("sql");
        empty_last.resource = bs("SELECT * FROM users WHERE id = 42");
        for (k, raw) in shadowed {
            empty_last.meta.insert(bs(k), bs(raw));
            empty_last.meta.insert(bs(k), bs(""));
        }

        obfuscate_v04_span(&mut empty_last, &ObfuscationConfig::default());

        assert!(!empty_last.meta.contains_key("sql.query"));
        assert_eq!(
            empty_last
                .meta
                .iter()
                .filter(|(key, _)| key.as_str() == "sql.query")
                .count(),
            0
        );
        for key in ["db.statement", "db.query.text"] {
            assert_eq!(empty_last.meta.get(key).map(BytesString::as_str), Some(""));
            assert_eq!(
                empty_last
                    .meta
                    .iter()
                    .filter(|(k, _)| k.as_str() == key)
                    .count(),
                1,
                "expected single empty entry for {key}"
            );
        }
        let mut empty_dict = SharedDictBytes::default();
        v05::from_v04_span(&empty_last, &mut empty_dict).unwrap();
        for (k, raw) in shadowed {
            assert!(
                empty_last.meta.iter().all(|(_, v)| v.as_str() != raw),
                "shadowed raw SQL survived in span.meta for empty-last {k}"
            );
            assert!(
                empty_dict.iter().all(|s| s.as_str() != raw),
                "shadowed raw SQL leaked into v0.5 dictionary for empty-last {k}"
            );
        }
    }

    #[test]
    fn obfuscate_memcached_command() {
        let mut span = test_span();
        span.r#type = bs("memcached");
        span.meta
            .insert(bs("memcached.command"), bs("set mykey 0 60 5\r\nvalue"));
        let obf_config = ObfuscationConfig {
            memcached: MemcachedConfig {
                enabled: true,
                keep_command: true,
            },
            ..Default::default()
        };
        obfuscate_v04_span(&mut span, &obf_config);
        assert_eq!(
            span.meta.get("memcached.command").unwrap().as_str(),
            "set mykey 0 60 5"
        );
    }

    #[test]
    fn obfuscate_credit_card_meta() {
        let mut span = test_span();
        span.meta.insert(bs("card.number"), bs("4111111111111111"));
        let obf_config = ObfuscationConfig {
            credit_cards: CreditCardConfig {
                enabled: true,
                luhn: false,
                ..Default::default()
            },
            ..Default::default()
        };
        obfuscate_v04_span(&mut span, &obf_config);
        assert_eq!(span.meta.get("card.number").unwrap().as_str(), "?");
    }

    #[test]
    fn obfuscate_credit_card_arbitrary_meta_key_v04() {
        let mut span = test_span();
        span.meta
            .insert(bs("some.custom.tag"), bs("4111111111111111"));
        let obf_config = ObfuscationConfig::default();
        obfuscate_v04_span(&mut span, &obf_config);
        assert_eq!(span.meta.get("some.custom.tag").unwrap().as_str(), "?");
    }

    #[test]
    fn obfuscate_credit_card_keep_values_skipped_v04() {
        let mut span = test_span();
        span.meta
            .insert(bs("protected.key"), bs("4111111111111111"));
        let obf_config = ObfuscationConfig {
            credit_cards: CreditCardConfig {
                enabled: true,
                luhn: false,
                keep_values: core::iter::once("protected.key".to_string()).collect(),
            },
            ..Default::default()
        };
        obfuscate_v04_span(&mut span, &obf_config);
        assert_eq!(
            span.meta.get("protected.key").unwrap().as_str(),
            "4111111111111111"
        );
    }

    #[test]
    fn obfuscate_credit_card_skip_list_key_skipped_v04() {
        let mut span = test_span();
        span.meta.insert(bs("env"), bs("4111111111111111"));
        let obf_config = ObfuscationConfig::default();
        obfuscate_v04_span(&mut span, &obf_config);
        assert_eq!(span.meta.get("env").unwrap().as_str(), "4111111111111111");
    }

    #[test]
    fn obfuscate_span_event_credit_cards() {
        let mut span = test_span();
        let mut attributes = HashMap::new();
        attributes.insert(
            bs("cc"),
            AttributeAnyValue::SingleValue(AttributeArrayValue::String(bs("4111111111111111"))),
        );
        attributes.insert(
            bs("cc_array"),
            AttributeAnyValue::Array(vec![AttributeArrayValue::String(bs("4111111111111111"))]),
        );
        span.span_events.push(SpanEventBytes {
            time_unix_nano: 0,
            name: bs("event"),
            attributes,
        });
        let obf_config = ObfuscationConfig {
            credit_cards: CreditCardConfig {
                enabled: true,
                luhn: false,
                ..Default::default()
            },
            ..Default::default()
        };
        obfuscate_v04_span(&mut span, &obf_config);
        let attrs = &span.span_events[0].attributes;
        assert!(matches!(
            attrs.get("cc"),
            Some(AttributeAnyValue::SingleValue(AttributeArrayValue::String(s))) if s.as_str() == "?"
        ));
        assert!(matches!(
            attrs.get("cc_array"),
            Some(AttributeAnyValue::Array(v)) if matches!(&v[0], AttributeArrayValue::String(s) if s.as_str() == "?")
        ));
    }

    #[test]
    fn obfuscate_span_event_credit_card_double_attr() {
        // A double-valued span event attribute whose stringified form looks like
        // a card number should be obfuscated to String("?").
        // 4111111111111111 as f64 is 4.111111111111111e15, which stringifies to
        // "4111111111111111" — a valid card-number candidate.
        let mut span = test_span();
        let mut attributes = HashMap::new();
        attributes.insert(
            bs("cc_double"),
            AttributeAnyValue::SingleValue(AttributeArrayValue::Double(4_111_111_111_111_111.0)),
        );
        span.span_events.push(SpanEventBytes {
            time_unix_nano: 0,
            name: bs("event"),
            attributes,
        });
        let obf_config = ObfuscationConfig {
            credit_cards: CreditCardConfig {
                enabled: true,
                luhn: false,
                ..Default::default()
            },
            ..Default::default()
        };
        obfuscate_v04_span(&mut span, &obf_config);
        let attrs = &span.span_events[0].attributes;
        assert!(matches!(
            attrs.get("cc_double"),
            Some(AttributeAnyValue::SingleValue(AttributeArrayValue::String(s))) if s.as_str() == "?"
        ));
    }
}

#[cfg(test)]
mod v1_tests {
    use super::{
        Concept, distinct_string_entry_names, obfuscate_v1_chunk_attributes, obfuscate_v1_span,
        sql_test_cases,
    };
    use crate::obfuscation_config::{
        CreditCardConfig, HttpConfig, MemcachedConfig, ObfuscationConfig, RedisConfig,
    };
    use crate::replacer;
    use libdd_tinybytes::BytesString;
    use libdd_trace_model::Attributes;
    use libdd_trace_utils::span::v1::{AttributeValue, SpanBytes, SpanEventBytes, TraceChunkBytes};

    fn bs(s: &str) -> BytesString {
        BytesString::from_string(s.to_string())
    }

    fn test_span() -> SpanBytes {
        SpanBytes {
            service: bs("test-service"),
            name: bs("test_name"),
            resource: bs("test-resource"),
            ..Default::default()
        }
    }

    #[test]
    fn test_obfuscates_span_url_strings() {
        let mut span = test_span();
        span.r#type = bs("http");
        span.attributes.insert(
            bs("http.url"),
            AttributeValue::String(bs("http://foo.com/id/123/page/q?search=bar&page=2")),
        );
        let obf_config = ObfuscationConfig {
            http: HttpConfig {
                remove_query_string: true,
                remove_path_digits: true,
            },
            ..Default::default()
        };
        obfuscate_v1_span(&mut span, &obf_config);
        assert!(matches!(
            span.attributes.get("http.url"),
            Some(AttributeValue::String(s)) if s.as_str() == "http://foo.com/id/?/page/q?"
        ));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_replace_span_tags() {
        let mut span = test_span();
        span.attributes
            .insert(bs("custom.tag"), AttributeValue::String(bs("/foo/bar/foo")));

        let parsed_rules = replacer::parse_rules_from_string(
            r#"[{"name": "custom.tag", "pattern": "(/foo/bar/).*", "repl": "${1}extra"}]"#,
        )
        .unwrap();
        let obf_config = ObfuscationConfig {
            tag_replace_rules: parsed_rules,
            ..Default::default()
        };

        obfuscate_v1_span(&mut span, &obf_config);

        assert!(matches!(
            span.attributes.get("custom.tag"),
            Some(AttributeValue::String(s)) if s.as_str() == "/foo/bar/extra"
        ));
    }

    #[test]
    fn obfuscate_all_redis_args() {
        let mut span = test_span();
        span.r#type = bs("redis");
        span.attributes.insert(
            bs("redis.raw_command"),
            AttributeValue::String(bs("GEOADD key longitude latitude member")),
        );
        let obf_config = ObfuscationConfig {
            redis: RedisConfig {
                enabled: true,
                remove_all_args: true,
            },
            ..Default::default()
        };
        obfuscate_v1_span(&mut span, &obf_config);
        assert!(matches!(
            span.attributes.get("redis.raw_command"),
            Some(AttributeValue::String(s)) if s.as_str() == "GEOADD ?"
        ));
    }

    #[cfg_attr(miri, ignore = "obfuscates plain pb span strings; no unsafe in path")]
    #[test]
    fn obfuscate_sql_resource_and_query() {
        let mut span = test_span();
        span.r#type = bs("sql");
        span.resource = bs("SELECT * FROM users WHERE id = 42");
        // A raw query sent by the tracer is replaced, not duplicated.
        span.attributes.insert(
            bs("sql.query"),
            AttributeValue::String(bs("SELECT * FROM users WHERE id = 42")),
        );
        obfuscate_v1_span(&mut span, &ObfuscationConfig::default());
        assert_eq!(span.resource.as_str(), "SELECT * FROM users WHERE id = ?");
        assert!(matches!(
            span.attributes.get("sql.query"),
            Some(AttributeValue::String(s)) if s.as_str() == "SELECT * FROM users WHERE id = ?"
        ));
        assert_eq!(span.attributes.len(), 1);
    }

    #[test]
    fn obfuscate_sql_span_cases() {
        for case in sql_test_cases::cases() {
            let mut span = test_span();
            span.r#type = bs(case.span_type);
            span.resource = bs(case.resource);
            for (k, v) in case.attrs {
                span.attributes.insert(bs(k), AttributeValue::String(bs(v)));
            }
            obfuscate_v1_span(&mut span, &ObfuscationConfig::default());
            assert_eq!(
                span.resource.as_str(),
                case.expected_resource,
                "v1/{} ({}, resource: {:?})",
                case.name,
                case.span_type,
                case.resource
            );
            for (k, expected) in case.expected_attrs {
                let actual = match span.attributes.get(*k) {
                    Some(AttributeValue::String(s)) => Some(s.as_str()),
                    None => None,
                    other => panic!(
                        "v1/{} ({}, attr: {k}) unexpected value: {other:?}",
                        case.name, case.span_type
                    ),
                };
                assert_eq!(
                    actual, *expected,
                    "v1/{} ({}, attr: {k})",
                    case.name, case.span_type
                );
            }
        }
    }

    #[cfg_attr(miri, ignore = "obfuscates plain span strings; no unsafe in path")]
    #[test]
    fn obfuscate_sql_non_string_attributes_untouched() {
        let mut non_string = test_span();
        non_string.r#type = bs("sql");
        non_string.resource = bs("SELECT * FROM users WHERE id = 42");
        non_string
            .attributes
            .insert(bs("sql.query"), AttributeValue::Int(123));
        non_string
            .attributes
            .insert(bs("db.statement"), AttributeValue::Bool(true));
        non_string
            .attributes
            .insert(bs("db.query.text"), AttributeValue::Int(456));
        obfuscate_v1_span(&mut non_string, &ObfuscationConfig::default());
        assert_eq!(
            non_string.resource.as_str(),
            "SELECT * FROM users WHERE id = ?"
        );
        assert!(matches!(
            non_string.attributes.get("sql.query"),
            Some(AttributeValue::Int(123))
        ));
        assert!(matches!(
            non_string.attributes.get("db.statement"),
            Some(AttributeValue::Bool(true))
        ));
        assert!(matches!(
            non_string.attributes.get("db.query.text"),
            Some(AttributeValue::Int(456))
        ));
    }

    #[test]
    fn obfuscate_memcached_command() {
        let mut span = test_span();
        span.r#type = bs("memcached");
        span.attributes.insert(
            bs("memcached.command"),
            AttributeValue::String(bs("set mykey 0 60 5\r\nvalue")),
        );
        let obf_config = ObfuscationConfig {
            memcached: MemcachedConfig {
                enabled: true,
                keep_command: true,
            },
            ..Default::default()
        };
        obfuscate_v1_span(&mut span, &obf_config);
        assert!(matches!(
            span.attributes.get("memcached.command"),
            Some(AttributeValue::String(s)) if s.as_str() == "set mykey 0 60 5"
        ));
    }

    #[test]
    fn obfuscate_credit_card_arbitrary_attribute_key() {
        let mut span = test_span();
        span.attributes.insert(
            bs("some.custom.tag"),
            AttributeValue::String(bs("4111111111111111")),
        );
        let obf_config = ObfuscationConfig::default();
        obfuscate_v1_span(&mut span, &obf_config);
        assert!(matches!(
            span.attributes.get("some.custom.tag"),
            Some(AttributeValue::String(s)) if s.as_str() == "?"
        ));
    }

    #[test]
    fn obfuscate_credit_card_skip_list_key_skipped() {
        let mut span = test_span();
        span.attributes
            .insert(bs("env"), AttributeValue::String(bs("4111111111111111")));
        let obf_config = ObfuscationConfig::default();
        obfuscate_v1_span(&mut span, &obf_config);
        assert!(matches!(
            span.attributes.get("env"),
            Some(AttributeValue::String(s)) if s.as_str() == "4111111111111111"
        ));
    }

    #[test]
    fn obfuscate_credit_card_int_attribute() {
        let mut span = test_span();
        span.attributes.insert(
            bs("card_number"),
            AttributeValue::Int(4_111_111_111_111_111),
        );
        let obf_config = ObfuscationConfig {
            credit_cards: CreditCardConfig {
                enabled: true,
                luhn: false,
                ..Default::default()
            },
            ..Default::default()
        };
        obfuscate_v1_span(&mut span, &obf_config);
        assert!(matches!(
            span.attributes.get("card_number"),
            Some(AttributeValue::String(s)) if s.as_str() == "?"
        ));
    }

    #[test]
    fn obfuscate_span_event_credit_cards() {
        let mut span = test_span();
        let mut event = SpanEventBytes {
            time_unix_nano: 0,
            name: bs("event"),
            ..Default::default()
        };
        event
            .attributes
            .insert(bs("cc"), AttributeValue::String(bs("4111111111111111")));
        event.attributes.insert(
            bs("cc_array"),
            AttributeValue::Array(vec![AttributeValue::String(bs("4111111111111111"))]),
        );
        span.span_events.push(event);
        let obf_config = ObfuscationConfig {
            credit_cards: CreditCardConfig {
                enabled: true,
                luhn: false,
                ..Default::default()
            },
            ..Default::default()
        };
        obfuscate_v1_span(&mut span, &obf_config);
        let attrs = &span.span_events[0].attributes;
        assert!(matches!(
            attrs.get("cc"),
            Some(AttributeValue::String(s)) if s.as_str() == "?"
        ));
        assert!(matches!(
            attrs.get("cc_array"),
            Some(AttributeValue::Array(v)) if matches!(&v[0], AttributeValue::String(s) if s.as_str() == "?")
        ));
    }

    #[test]
    fn credit_card_scan_skips_dedicated_fields() {
        let obf_config = ObfuscationConfig {
            credit_cards: CreditCardConfig {
                enabled: true,
                luhn: false,
                ..Default::default()
            },
            ..Default::default()
        };
        // Like the Datadog Agent, only attributes are scanned.
        let mut span = test_span();
        span.component = bs("4111111111111111");
        obfuscate_v1_span(&mut span, &obf_config);
        assert_eq!(span.component.as_str(), "4111111111111111");

        let mut chunk = TraceChunkBytes {
            origin: bs("4111111111111111"),
            ..Default::default()
        };
        chunk
            .attributes
            .insert(bs("cc"), AttributeValue::String(bs("4111111111111111")));
        obfuscate_v1_chunk_attributes(&mut chunk, &obf_config);
        assert_eq!(chunk.origin.as_str(), "4111111111111111");
        assert!(matches!(
            chunk.attributes.get("cc"),
            Some(AttributeValue::String(s)) if s.as_str() == "?"
        ));
    }

    #[test]
    fn obfuscate_v1_sql_scrubs_all_db_statement_entries_and_sql_query() {
        let mut span = test_span();
        span.r#type = bs("sql");
        span.resource = bs("SELECT * FROM users WHERE id = 42");
        span.attributes.insert(
            bs("sql.query"),
            AttributeValue::String(bs("SELECT * FROM users WHERE id = 42")),
        );
        span.attributes.insert(
            bs("db.statement"),
            AttributeValue::String(bs("SELECT * FROM orders WHERE id = 99")),
        );
        span.attributes.insert(
            bs("db.query.text"),
            AttributeValue::String(bs("SELECT * FROM items WHERE id = 7")),
        );
        // `mongodb.query` must not be touched by SQL obfuscation.
        span.attributes.insert(
            bs("mongodb.query"),
            AttributeValue::String(bs(r#"{"find":"users","filter":{"id":42}}"#)),
        );

        obfuscate_v1_span(&mut span, &ObfuscationConfig::default());

        assert_eq!(span.resource.as_str(), "SELECT * FROM users WHERE id = ?");
        assert_eq!(
            span.attribute_str("sql.query"),
            Some("SELECT * FROM users WHERE id = ?")
        );
        assert_eq!(
            span.attribute_str("db.statement"),
            Some("SELECT * FROM orders WHERE id = ?")
        );
        assert_eq!(
            span.attribute_str("db.query.text"),
            Some("SELECT * FROM items WHERE id = ?")
        );
        assert_eq!(
            span.attribute_str("mongodb.query"),
            Some(r#"{"find":"users","filter":{"id":42}}"#)
        );

        // Empty `sql.query` is removed while empty `db.statement` / `db.query.text` stay.
        let mut empty = test_span();
        empty.r#type = bs("sql");
        empty.resource = bs("SELECT 1");
        empty
            .attributes
            .insert(bs("sql.query"), AttributeValue::String(bs("")));
        empty
            .attributes
            .insert(bs("db.statement"), AttributeValue::String(bs("")));
        empty
            .attributes
            .insert(bs("db.query.text"), AttributeValue::String(bs("")));
        obfuscate_v1_span(&mut empty, &ObfuscationConfig::default());
        assert_eq!(empty.attribute_str("sql.query"), None);
        assert_eq!(empty.attribute_str("db.statement"), Some(""));
        assert_eq!(empty.attribute_str("db.query.text"), Some(""));
    }

    #[test]
    fn distinct_string_entry_names_dedups_and_filters_string_entries() {
        let names: Vec<_> = distinct_string_entry_names(Concept::HTTP_STATUS_CODE).collect();
        assert_eq!(names, ["http.status_code", "http.response.status_code"]);

        let sql_names: Vec<_> = distinct_string_entry_names(Concept::DB_STATEMENT).collect();
        assert_eq!(sql_names, ["db.statement", "db.query.text"]);
    }
}

#[cfg(test)]
mod json_query_tests {
    use super::{obfuscate_pb_span, obfuscate_v1_span, obfuscate_v04_span};
    use crate::{
        json::JsonObfuscator,
        obfuscation_config::{
            JsonObfuscatorConfig, ObfuscationConfig, SqlConfig, SqlObfuscationMode,
        },
    };
    use libdd_tinybytes::BytesString;
    use libdd_trace_model::Attributes;
    use libdd_trace_protobuf::pb;
    use libdd_trace_utils::span::{v1, v04};

    const FAILED: &str = r#"{"q":"Datadog-agent failed to obfuscate SQL string. Enable agent debug logs for more info."}"#;

    fn json_obfuscator(keep_keys: &[&str], transform_keys: &[&str]) -> JsonObfuscator {
        JsonObfuscator::new(JsonObfuscatorConfig {
            enabled: true,
            keep_keys: keep_keys.iter().map(ToString::to_string).collect(),
            transform_keys: transform_keys.iter().map(ToString::to_string).collect(),
        })
    }

    /// Obfuscates the same span in each representation, checks that they agree, and returns the
    /// values of `attrs` in order.
    fn obfuscate(
        span_type: &str,
        attrs: &[(&str, &str)],
        config: &ObfuscationConfig,
    ) -> Vec<String> {
        let bs = |s: &str| BytesString::from_string(s.to_owned());

        let mut pb_span = pb::Span {
            r#type: span_type.to_owned(),
            ..Default::default()
        };
        let mut v04_span = v04::SpanBytes {
            r#type: bs(span_type),
            ..Default::default()
        };
        let mut v1_span = v1::SpanBytes {
            r#type: bs(span_type),
            ..Default::default()
        };
        for (key, value) in attrs {
            pb_span.meta.insert((*key).to_owned(), (*value).to_owned());
            v04_span.meta.insert(bs(key), bs(value));
            v1_span
                .attributes
                .insert(bs(key), v1::AttributeValue::String(bs(value)));
        }
        obfuscate_pb_span(&mut pb_span, config);
        obfuscate_v04_span(&mut v04_span, config);
        obfuscate_v1_span(&mut v1_span, config);

        attrs
            .iter()
            .map(|(key, value)| {
                let pb_value = pb_span.meta[*key].clone();
                let v04_value = v04_span.meta.get(*key).map(BytesString::as_str);
                assert_eq!(v04_value, Some(pb_value.as_str()), "v04, {key}: {value}");
                let v1_value = v1_span.attribute_str(key);
                assert_eq!(v1_value, Some(pb_value.as_str()), "v1, {key}: {value}");
                pb_value
            })
            .collect()
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn sql_values_are_obfuscated_on_every_json_attribute() {
        let input = r#"{"q":"select * from table where id = 2","n":"world","hi":"there"}"#;
        let obfuscator = json_obfuscator(&["n"], &["q"]);
        for (span_type, key) in [
            ("mongodb", "mongodb.query"),
            ("elasticsearch", "elasticsearch.body"),
            ("opensearch", "opensearch.body"),
        ] {
            let mut config = ObfuscationConfig::default();
            match span_type {
                "mongodb" => config.mongodb = obfuscator.clone(),
                "elasticsearch" => config.elasticsearch = obfuscator.clone(),
                _ => config.opensearch = obfuscator.clone(),
            }
            assert_eq!(
                obfuscate(span_type, &[(key, input)], &config),
                [r#"{"q":"select * from table where id = ?","n":"world","hi":"?"}"#],
                "{key}"
            );
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn sql_values_match_the_agent() {
        let config = ObfuscationConfig {
            mongodb: json_obfuscator(&["keep", "both"], &["q", "both"]),
            ..Default::default()
        };
        for (input, expected) in [
            (r#"{"q":42}"#, r#"{"q":"?"}"#),
            (r#"{"q":true}"#, r#"{"q":"?"}"#),
            (r#"{"q":null}"#, FAILED),
            (r#"{"q":""}"#, FAILED),
            (r#"{"q":"-- hunter2"}"#, FAILED),
            (r#"{"q":"SELECT $a$ hunter2"}"#, FAILED),
            (r#"{"q":"SELECT \"hunter2 FROM t"}"#, FAILED),
            (r#"{"q":"SELECT 'hunter2"}"#, FAILED),
            (r#"{"q":"SELECT /* hunter2"}"#, FAILED),
            (r#"{"q":"SELECT * FROM t WHERE a = ‘hunter2’"}"#, FAILED),
            (
                r#"{"q":"SELECT 1_500_000, q'[it's secret]'"}"#,
                r#"{"q":"SELECT ?"}"#,
            ),
            (r#"{"q":{"a":"select 1"}}"#, r#"{"q":{"a":"?"}}"#),
            (
                r#"{"q":["select 1",{"q":"select 2"}]}"#,
                r#"{"q":["?",{"q":"select ?"}]}"#,
            ),
            (r#"{"both":"select 1"}"#, r#"{"both":"select 1"}"#),
            (
                r#"{"keep":{"q":"select 1","both":"select 2","n":3},"n":3}"#,
                r#"{"keep":{"q":"select ?","both":"select ?","n":3},"n":"?"}"#,
            ),
            (
                r#"{"q":"SELECT * FROM t WHERE a = 'hunter2\ud800'"}"#,
                r#"{"q":"SELECT * FROM t WHERE a = ?"}"#,
            ),
            (r#"{"q":"select 1"#, r#"{"q":..."#),
        ] {
            assert_eq!(
                obfuscate("mongodb", &[("mongodb.query", input)], &config),
                [expected],
                "input: {input}"
            );
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn sql_values_use_the_sql_config_and_not_the_dbms() {
        let mut config = ObfuscationConfig {
            mongodb: json_obfuscator(&[], &["q"]),
            sql: SqlConfig {
                replace_digits: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let attrs = [
            ("mongodb.query", r#"{"q":"select [a] from t2"}"#),
            ("db.type", "mssql"),
        ];
        assert_eq!(
            obfuscate("mongodb", &attrs, &config),
            [r#"{"q":"select [ a ] from t?"}"#, "mssql"]
        );

        config.sql.obfuscation_mode = SqlObfuscationMode::ObfuscateOnly;
        for input in [r#"{"q":null}"#, r#"{"q":"  "}"#] {
            assert_eq!(
                obfuscate("mongodb", &[("mongodb.query", input)], &config),
                [r#"{"q":""}"#],
                "input: {input}"
            );
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn sql_literals_are_masked_in_the_other_obfuscating_modes() {
        let mut config = ObfuscationConfig {
            mongodb: json_obfuscator(&[], &["q"]),
            ..Default::default()
        };
        for obfuscation_mode in [
            SqlObfuscationMode::ObfuscateOnly,
            SqlObfuscationMode::ObfuscateAndNormalize,
        ] {
            config.sql.obfuscation_mode = obfuscation_mode;
            for (input, expected) in [
                (
                    r#"{"q":"SELECT `col FROM t WHERE a = 'hunter2'"}"#,
                    r#"{"q":"SELECT ` col FROM t WHERE a = ?"}"#,
                ),
                (
                    r#"{"q":"SELECT * FROM t WHERE a = 'say \\' hunter2'"}"#,
                    r#"{"q":"SELECT * FROM t WHERE a = ?"}"#,
                ),
            ] {
                assert_eq!(
                    obfuscate("mongodb", &[("mongodb.query", input)], &config),
                    [expected],
                    "{obfuscation_mode:?}: {input}"
                );
            }
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn both_search_bodies_are_obfuscated_on_either_span_type() {
        const SENT: &str = r#"{"a":"secret"}"#;
        const OBFUSCATED: &str = r#"{"a":"?"}"#;
        let elastic = ("elasticsearch.body", SENT);
        let open = ("opensearch.body", SENT);

        let default_config = ObfuscationConfig::default();
        let elastic_disabled = ObfuscationConfig {
            elasticsearch: JsonObfuscator::new(JsonObfuscatorConfig::disabled()),
            ..Default::default()
        };
        let open_disabled = ObfuscationConfig {
            opensearch: JsonObfuscator::new(JsonObfuscatorConfig::disabled()),
            ..Default::default()
        };

        for span_type in ["elasticsearch", "opensearch"] {
            let both = |config| obfuscate(span_type, &[elastic, open], config);
            assert_eq!(both(&default_config), [OBFUSCATED, OBFUSCATED]);
            assert_eq!(both(&elastic_disabled), [SENT, OBFUSCATED]);
            assert_eq!(both(&open_disabled), [OBFUSCATED, SENT]);

            for attr in [elastic, open] {
                assert_eq!(
                    obfuscate(span_type, &[attr], &default_config),
                    [OBFUSCATED],
                    "{span_type}: {attr:?}"
                );
            }
        }
    }
}
