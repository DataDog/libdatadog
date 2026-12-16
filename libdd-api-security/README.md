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
use libdd_api_security::extract_schema;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let input = serde_json::json!({"id": 42, "active": true});
    let schema = extract_schema(&input);
    assert_eq!(
        schema.to_json()?,
        r#"[{"active":[2],"id":[4]}]"#,
    );
    Ok(())
}
```

### Entry points

- `extract_schema(&Value)` extracts a `Schema` borrowing keys from a parsed
  `serde_json::Value`.

Serialize `Schema` with `Schema::to_json()` for `MAX_OUTPUT_BYTES`-bounded
JSON, or directly with Serde. `SchemaOptions` configures `numbers_as_float`
(represent integers as floating-point types) and `array_length_limit` (cap
reported array lengths without changing truncation flags).

## Limits and semantics

| Constant | Value | Meaning |
| --- | --- | --- |
| `MAX_CONTAINER_DEPTH` | `18` | Visited value levels including the root; level 18 selects no children |
| `MAX_ARRAY_NODES` | `10` | Array elements selected per container before deduplication |
| `MAX_RECORD_NODES` | `255` | Object entries selected per container, including skipped empty or omitted entries |
| `MAX_TOTAL_NODES` | `10_000` | Total value nodes visited across one extraction |
| `MAX_KEY_LENGTH` | `4096` B | Property names longer than this are truncated on a UTF-8 boundary before deduplication |
| `MAX_OUTPUT_BYTES` | `256 KiB` | Maximum serialized schema size for `Schema::to_json` |

- **Truncation:** Set when container size limits or `MAX_TOTAL_NODES` are
  exceeded; depth exhaustion alone does not set truncation flags.
- **Ordering and duplicates:** Selection precedes canonical sorting. Selected
  duplicate keys (including keys that collide after truncation) keep their first
  value. Parsed `serde_json::Map` inputs follow their own iteration order and
  cannot recover duplicates lost during parsing.
- **Deduplication:** Array lengths and truncation flags participate in equality,
  ordering, and array variant deduplication.
- **Time:** Limits bound visited nodes, key length, and serialized output size,
  not execution time.

## Validation

```sh
cargo check -p libdd-api-security
cargo nextest run -p libdd-api-security
cargo test -p libdd-api-security --doc
cargo +stable clippy -p libdd-api-security --all-targets -- -D warnings
cargo +nightly-2026-07-26 fmt --all -- --check
./scripts/run-ast-grep.sh
```
