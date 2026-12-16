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
use libdd_api_security::{extract_schema, extract_schema_json};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let input = serde_json::json!({"id": 42, "active": true});
    let schema = extract_schema(&input);
    assert_eq!(
        serde_json::to_string(&schema)?,
        r#"[{"active":[2],"id":[4]}]"#,
    );
    assert_eq!(extract_schema_json(r#"["a", "b"]"#)?, r#"[[[8]],{"len":2}]"#);
    Ok(())
}
```

### Entry points

- `extract_schema(&Value)` extracts a `Schema` borrowing keys from a parsed
  `serde_json::Value`.
- `extract_schema_from_json(&str)` streams JSON text directly into a `Schema`.
  Unescaped keys borrow from the input; escaped keys are owned.
- `extract_schema_json(&str)` and `extract_schema_json_with_options(&str, SchemaOptions)`
  parse JSON text and return compact schema JSON, returning `SchemaError`
  (`InputTooLarge`, `InvalidJson`, `OutputTooLarge`, `Serialization`).
- `extract_schema_from_source(&S, SchemaOptions)` lazily traverses a
  caller-owned value tree through `SchemaSource` and `SourceKind`, requesting
  only selected children.

Serialize `Schema` with `Schema::to_json()` for `MAX_OUTPUT_BYTES`-bounded
JSON, or directly with Serde. `SchemaOptions` configures `numbers_as_float`
(represent integers as floating-point types) and `array_length_limit` (cap
reported array lengths without changing truncation flags); both apply before
deduplication.

Only the JSON-text entry points parse JSON; string values inside a tree stay
strings.

## Limits and semantics

| Constant | Value | Meaning |
| --- | --- | --- |
| `MAX_CONTAINER_DEPTH` | `18` | Visited value levels including the root; level 18 selects no children |
| `MAX_ARRAY_NODES` | `10` | Array elements selected per container before deduplication |
| `MAX_RECORD_NODES` | `255` | Object entries selected per container, including skipped empty or omitted entries |
| `MAX_TOTAL_NODES` | `10_000` | Total value nodes visited across one extraction |
| `MAX_KEY_LENGTH` | `4096` B | Property names longer than this are truncated on a UTF-8 boundary before deduplication |
| `MAX_JSON_INPUT_BYTES` | `1 MiB` | Maximum JSON text input size |
| `MAX_OUTPUT_BYTES` | `256 KiB` | Maximum serialized schema size for `Schema::to_json` and `extract_schema_json*` |

- **Truncation:** Set when container size limits or `MAX_TOTAL_NODES` are
  exceeded; depth exhaustion alone does not set truncation flags.
- **Ordering and duplicates:** Selection precedes canonical sorting. Selected
  duplicate keys (including keys that collide after truncation) keep their first
  value. Parsed `serde_json::Map` inputs follow their own iteration order and
  cannot recover duplicates lost during parsing.
- **Deduplication:** Array lengths and truncation flags participate in equality,
  ordering, and array variant deduplication.
- **Validation and adapters:** JSON text entry points syntax-check the full
  document, including discarded tails. `SchemaSource` adapters read only
  selected children, propagate visited errors unchanged, own cycle detection,
  and must keep container sizes and entry order stable during a call.
- **Time:** Limits bound input size, visited nodes, key length, and serialized
  output size, not execution time.

## Validation

```sh
cargo check -p libdd-api-security
cargo nextest run -p libdd-api-security
cargo test -p libdd-api-security --doc
cargo +stable clippy -p libdd-api-security --all-targets -- -D warnings
cargo +nightly-2026-07-26 fmt --all -- --check
./scripts/run-ast-grep.sh
```
