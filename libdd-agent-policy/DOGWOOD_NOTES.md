# Dogwood 1.1.0 — confirmed API & syntax notes (for follow-up tasks)

Everything below was verified against `dogwood-language = "=1.1.0"`
(source: `~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/dogwood-language-1.1.0`,
README.md, TESTING.md, src/, tests/docs_as_tests/, tests/passing/temporal_only/corpus/)
and is exercised by this crate's tests. Read this before touching `engine.rs`
or writing `.dw` policies.

## ⚠️ Toolchain requirement

The workspace `rust-toolchain.toml` pins Rust **1.97.1** (bumped from 1.91.1
for this local demo branch): `dogwood-language` 1.1.0 uses `if let`
**match guards** (`src/informalize.rs`), which do **not** compile on
1.91.1 (verified: fails on 1.91.1 and 1.92.0, passes on 1.95.0 and 1.97.1).
Plain `cargo` now uses 1.97.1. Also note:
Cargo resolves `dogwood-syntax` to the **incompatible** 1.2.0 by default; the
lock pins it to 1.1.0 (`cargo update -p dogwood-syntax --precise 1.1.0`).
Do not regenerate the lock without re-pinning.

## The four-step lifecycle

```rust
use dogwood_language::{ServiceSchema, PolicySchema, LoweredPolicySet, Validator, Authorizer};

// 1. Service schema half: OUR event-schema DSL replaces the default
//    (request/response) convention — see CANONICAL_EVENT_SCHEMA in schema.rs.
let service = ServiceSchema::builder()
    .event_schema_str(CANONICAL_EVENT_SCHEMA)   // .dwschema DSL text
    .build()?;                                  // dogwood_language::api::Error
// 2. Action schema half: a Cedar .cedarschema text.
let policy_schema = PolicySchema::from_cedarschema_str(CANONICAL_ACTION_SCHEMA)?;
// 3. Parse + lower + validate.
let lowered = LoweredPolicySet::from_str(policy_src, &service, &policy_schema)?;
let result = Validator::new().validate(&lowered);   // no args: schema travels on the set
assert!(result.validation_passed());               // errors: result.validation_errors()
// 4. Stateful authorizer (consumes the lowered set BY VALUE).
let mut authorizer = Authorizer::new(lowered);
let response: Option<Response> = authorizer.is_authorized(&event);
```

`Authorizer::new` takes `LoweredPolicySet` **by value** and `LoweredPolicySet`
is **not `Clone`** — one lowered set = one authorizer. Our engine therefore
stores the raw policy source in `CompiledBundle` and re-lowers it per session
(`SessionEntry`), which is also what makes hot-reload replay cheap to reason
about.

## Events: the two-bag rule (the #1 gotcha)

An event has **two separate field bags**:

* `.field(group, name, v)` — the *logged temporal record*: what a temporal
  predicate (`Action::"X"::kind{ input.foo: ... }`) matches against, and what
  is persisted in history.
* `.request_context(group, name, v)` — the *Cedar request context*: what a
  policy's `when { context.input.foo == ... }` reads.

A field both sides need must be set **in both bags**. Our
`schema::AgentEvent::to_dogwood_event` does this via `set_field`.

Builder (this is the exact shape we use):

```rust
Event::builder("Agent::Action::ToolCall", "request")   // action WITHOUT quotes in the id
    .timestamp(1_700_000_000)                         // i64, UNIX SECONDS (see below)
    .principal_for("Agent::Principal", "alice")       // structured (ty, id) — no escaping bugs
    .resource_for("Agent::Resource", "actions-mcp")
    .field("input", "tool_name", Value::String("send_email".into()))
    .request_context("input", "tool_name", Value::String("send_email".into()))
    .build()
```

Read accessors: `event.field("input", "x")` (logged),
`event.request_context_path(&["input".into(), "x".into()])` (request context —
there is **no** `request_context_field(group, name)` on `Event`, only on the
builder).

## Timestamps and time

* `EventBuilder::timestamp(i64)` / `Event::timestamp()` — plain `i64` in
  **Unix epoch seconds**. Temporal windows are `TimeUnit::seconds()` of the
  interval (`1h` → 3600) compared against `ts(i) - ts(j)`, so the timestamp
  unit MUST be seconds or every window is off by 1000x.
* Timestamps are *assumed* increasing in ingestion order but **not checked**
  (`trace_monotonicity` tests this assumption; equal timestamps are tolerated
  by the in-memory engine — `within` is `delta >= 0 && delta <= W`).
* The authorizer has **no clock of its own**: it reads the timestamp off each
  event. Our `PolicyEngine` stamps events from the injected `Clock` at ingest.
  `within W` measures the deciding event's timestamp minus the historical
  event's timestamp.

## `is_authorized` semantics (what our engine relies on)

* Returns `Some(Response)` for **decision-kind** events, `None` for
  history-only events.
* **Every** event — decision or history — is handed to the temporal engine,
  i.e. evaluating a decision event *also appends it to history*. A `ToolCall`
  decided now is visible to later `formerly` predicates as
  `Agent::Action::"ToolCall"::request`. Our `PolicyEngine::evaluate` therefore
  records decision events too (documented in its doc comment).
* Fail-closed: provider/evaluation failures degrade the decision to
  `Deny` with errors in `Diagnostics::errors()`, never a spurious `Allow`.
* `Response::decision()` is `cedar_policy::Decision::{Allow, Deny}` (re-exported).
  `Diagnostics::reason()` yields `DogwoodRuleRef { rule_index, cedar_policy_id }`;
  `cedar_policy_id` is the synthesized id (`policy_0`, `policy_1`, …) — there is
  **no `.dw` rule-name annotation surfaced**; we report `cedar_policy_id` in
  `Verdict::matched_policy_ids`. An implicit deny has an empty `reason()`.
* `Decision::Deny` = our `Forbid`; `Allow` = `Permit`.

## Event-schema DSL (our `CANONICAL_EVENT_SCHEMA`)

The DSL is per-action-binder-generic; one declaration applies to **every**
action in the Cedar schema:

```
decision event <A>::request {
    ...inputs(A),                              // splices Cedar context.input record
    pin callerPrincipal: principalType(A) = principal,
    callerResource: resourceType(A),
}

event <A>::response {
    ...inputs(A),
    ...outputs(A),                             // splices Cedar context.output
    pin callerPrincipal: principalType(A) = principal,
    callerResource: resourceType(A),
}
```

* `...inputs(A)` / `...outputs(A)` read the action's Cedar
  `context.input` / `context.output` **sub-records**. This is why our action
  schema wraps every action's fields as `context: { input: XInput }` (history
  actions additionally `output: XOutput`). Policies address fields as
  `context.input.tool_name`; temporal predicates as `input.tool_name`.
  A flat context (`context: { tool_name: String }`) yields NO spliced fields.
* `decision event` marks the kind as a decision point; plain `event` is
  history-only.
* `pin callerPrincipal: principalType(A) = principal` is a *universal
  symmetric pin*: every temporal predicate for that event kind is implicitly
  conjoined with `callerPrincipal == <deciding request's principal>`.
  **History events must therefore set a principal** (via
  `.principal_for(...)`) or the pin never matches. Pin values can also be
  `context.<path>` references.
* Default `max_window` is 24h (a `max_window = <n><s|m|h|d>` directive can
  cap it at the top of the DSL file).

## Temporal policy syntax (validated against 1.1.0)

```cedar
permit (principal, action, resource);

forbid (
    principal,
    action == Agent::Action::"ToolCall",
    resource
)
when {
    context.input.tool_name == "send_email"
    || context.input.tool_name == "http_post"
}
when temporal {
    formerly within 1h Agent::Action::"ToolResult"::response{
        input.tool_name: "read_customer_db"
    }
};
```

* Multiple `when` / `when temporal` / `when guardrail` clauses on one rule are
  ANDed.
* `unless temporal { ... }` negates the temporal guard (used by scenario 2).
* Event patterns address `Action::"Id"::kind{ field.path: value, ... }` —
  the **kind segment is required** (`::request` / `::response`), unlike the
  design doc's sketch. Field paths are `input.x` / `output.y` (group.name).
* Predicate args: literals (`"read_customer_db"`, `true`, `200`), `_`
  (wildcard), bound variables, and **request-context references** for
  correlation: `input.target_id: context.input.target_id` binds the
  historical event's field to the *deciding request's* field value
  (scenario 2's argument binding — works exactly as designed).
* **`in` does not work on string sets**: `x in ["a", "b"]` fails schema
  validation ("expected AnyEntity, or Set<AnyEntity> but saw Set<String>") —
  Cedar's `in` is entity/membership only. Use `==`/`||` chains (that is why
  `demo_policies.rs` uses `||`).
* Aggregations exist (`count for (t: Timepoint). where (...)`, `sum`,
  `count_distinct_within`, DEFAULT_MACROS stdlib) — not needed for Day 1.

## Scenario policies

The three design-doc scenarios compile and behave as specified under this
syntax (see `tests/scenario_syntax_smoke.rs` and `src/demo_policies.rs`):

1. **Trifecta**: `read_customer_db` ToolResult taints the session for 1h;
   `send_email`/`http_post` forbidden while tainted.
2. **Approval binding**: `refund_payment` forbidden `unless` a
   `ToolResult { input.tool_name: "approve_action", input.target_id:
   context.input.target_id, output.output_approved: true }` happened within
   5m; wrong `target_id` stays forbidden; approval expires after 5m.
3. **Hot reload**: adding `export_report` to the forbidden list takes effect
   on the very next call, with the session's pre-reload history replayed.

## Misc API facts worth knowing

* `LoweredPolicySet::rules()` / `rule_ref(cedar_policy_id)` — rule index ↔
  synthesized policy id mapping; `event_signatures()`, `decision_kinds()`,
  `temporal_fields()` for introspection.
* Errors: `dogwood_language::api::Error` (miette-rendered, `.to_string()`
  carries spans), `ParseErrors`, `CedarifyError`, …; our `PolicyError` stores
  the rendered strings.
* `PolicySchema::from_mcp_manifest(json)` / `mcp_to_cedar_schema` — a Dogwood
  action schema can be *generated from an MCP tool manifest* (possibly
  relevant to T2; our Day-1 design deliberately uses one fixed canonical
  schema instead).
* `parse_trace` / `replay_log` — `.log` trace replay conveniences
  (`@<ts> scope(...) request_context(...) Action::"X"::kind(...)`) useful for
  PBT differential testing.
* Swappable backends: `Authorizer::builder(policies).policy_engine(..)
  .temporal_engine(..).provider_resolver(..).build()`; defaults are
  `CedarPolicyEngine` + `InMemoryTemporalEngine`. `partition_temporal()` is
  an alternative to pin-relativization (not used by us).
