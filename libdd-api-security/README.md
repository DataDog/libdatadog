# libdd-api-security

Structural schema and metadata extraction for API Security.

Extracts property names, scalar types, array lengths, and truncation metadata
matching libddwaf's structural format, without WAF rules, classification, or
scanner configuration. The crate uses no threads, global state, I/O, or
initialization.

Scalar contents are never retained. Property names are retained and can contain
sensitive data; this crate is not a general-purpose redactor.

## Usage

```rust
use libdd_api_security::{SchemaOptions, extract_schema, extract_schema_json};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut deserializer = serde_json::Deserializer::from_str(r#"{"id": 42, "active": true}"#);
    let schema = extract_schema(&mut deserializer, SchemaOptions::new())?;
    assert_eq!(schema.to_json()?, r#"[{"active":[2],"id":[4]}]"#);
    assert_eq!(
        extract_schema_json(r#"["a", "b"]"#, SchemaOptions::new())?,
        r#"[[[8]],{"len":2}]"#,
    );
    Ok(())
}
```

### Entry points

- `extract_schema(deserializer, options)` and `SchemaSeed` extract a `Schema`
  directly from any Serde `Deserializer` (streaming format deserializers such as
  `serde_json::Deserializer`, or in-memory values such as `&serde_json::Value`).
- `extract_schema_from_json(&str, SchemaOptions)` streams JSON text directly
  into a `Schema`, borrowing unescaped keys, rejecting trailing data, and
  enabling `serde_json` `arbitrary_precision` handling.
- `extract_schema_json(&str, SchemaOptions)` parses JSON text and returns
  compact schema JSON, returning `SchemaError` (`InvalidJson`, `Serialization`).

Serialize `Schema` with `Schema::to_json()` for compact JSON, or directly with
Serde. `SchemaOptions` configures `numbers_as_float` (represent integers as
floating-point types) and `array_length_limit` (cap reported array lengths
without changing truncation flags); both apply before deduplication.

Only the JSON-text entry points parse JSON; string values inside a tree stay
strings.

## Limits and semantics

| Constant | Value | Meaning |
| --- | --- | --- |
| `MAX_CONTAINER_DEPTH` | `18` | Visited value levels including the root; level 18 selects no children |
| `MAX_ARRAY_NODES` | `10` | Array elements selected per container before deduplication |
| `MAX_RECORD_NODES` | `255` | Object entries selected per container, including skipped empty or omitted entries |

- **Truncation:** Set when container size limits are exceeded; depth exhaustion
  alone does not set truncation flags.
- **Ordering and duplicates:** Selection precedes canonical sorting. Selected
  duplicate keys keep their first value. Parsed `serde_json::Map` inputs follow
  their own iteration order and cannot recover duplicates lost during parsing.
- **Deduplication:** Array lengths and truncation flags participate in equality,
  ordering, and array variant deduplication.
- **Validation:** JSON text entry points syntax-check the full document,
  including discarded tails.
- **Time:** Limits bound container depth and per-container selection, not
  execution time.

## Validation

```sh
cargo check -p libdd-api-security
cargo nextest run -p libdd-api-security
cargo test -p libdd-api-security --doc
cargo +stable clippy -p libdd-api-security --all-targets -- -D warnings
cargo +nightly-2026-08-21 fmt --all -- --check
./scripts/run-ast-grep.sh
```
