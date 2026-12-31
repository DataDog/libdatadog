# Feature Flagging & Experimentation

This is an internal DataDog library that supports Feature Flag evaluation. It is intended for use in tracers and DataDog services. Expect frequent breaking changes and major bumps before it's stabilized.

## Subject experimentation opt-out

The caller selects `EvaluationOptions.experimentation_opt_out_mode`; the evaluator reads no environment variables.
Both enabled modes require a valid `dd_experimentation_opt_out_at` timestamp when the attribute is present.
Cutoff and activation timestamps use `YYYY-MM-DD[Tt]HH:mm:ss[.fraction](Z|z|±HH:mm)`
with ASCII digits and valid Gregorian calendar fields. Seconds are `00`–`59`;
numeric offset hours are `00`–`23` and minutes are `00`–`59`.
Fractions contain at least one digit and truncate after nine digits without rounding.
Both the written year and the normalized UTC year must be `0000`–`9999`.
Whitespace, named zones, compact offsets, and leap seconds are rejected.
The existing `startAt`/`endAt` parsing is unchanged.
Missing input preserves normal evaluation. Invalid input returns `InvalidContext` before flag lookup.

| Mode | Exposure-logging allocations |
| --- | --- |
| `Disabled` | Evaluate normally |
| `Immediate` | Skip when the subject supplies an opt-out timestamp |
| `FutureExperimentsOnly` | Skip when activation is equal to or later than opt-out, or activation is unknown |

Future mode uses `randomizationActivatedAt`, with nanosecond precision and timezone-aware comparisons.
Older allocations remain eligible; this does not prove previous enrollment.
Malformed activation rejects the affected flag only in future mode with a valid subject cutoff, including unreachable allocations.
Other modes and subjects without a cutoff do not require valid activation. Missing or null activation is unknown.
Skipped allocations produce no exposure. Ordinary allocations remain available, and evaluation telemetry is unchanged.

The C API adds `ddog_ffe_get_assignment_with_opt_out_mode`.
The existing `ddog_ffe_get_assignment_with_options` interface and boolean layout remain unchanged for immediate-mode callers.

## CDN configuration

Enable `cdn,https` to fetch managed or custom CDN configuration on an existing
Tokio runtime using ring. For FIPS builds, disable default features and select
`cdn,fips` instead; initialize the FIPS crypto provider before constructing the
fetcher, as required by `libdd-networking`. `cdn` itself does not select a TLS
provider. Set `CdnConfig.proxy` to route requests through a proxy. Implement
`ConfigurationSink` to publish accepted configuration; return `ApplyError` if
publication fails so the ETag stays at the last accepted version. `failed` and
`confirmed` report stale and recovered delivery without deleting the last good
configuration. `failed` receives a `FetchFailure`, such as `HttpStatus(503)`,
`TimedOut` or `MalformedJson`, that an SDK can log or report in telemetry. The
crate logs through `tracing`; the fetcher logs only the first failure of each
category at warn level.

```rust,ignore
use libdd_ffe::cdn::{CdnConfig, CdnEndpoint, CdnFetcher};
use std::time::Duration;

let config = CdnConfig {
    endpoint: CdnEndpoint::managed("datadoghq.com", "production", &api_key)?,
    poll_interval: Duration::from_secs(30),
    request_timeout: Duration::from_secs(5),
    language: "php".into(),
    version: tracer_version,
    service: Some(tracer_service),
    proxy: Default::default(),
};
let mut fetcher = CdnFetcher::new(config, configuration_sink)?;
fetcher.run(cancellation_token).await;
```

Each request sends `service` in the `DD-Service` header. The CDN uses it to
attribute usage to the service. The value is the service name after the trace
normalizer (`normalize_service` in `libdd-trace-normalization`), so
`My Service` becomes `my_service`. A non-ASCII name, such as `café-api`, goes
out as UTF-8 bytes.

If the normalized name is empty or the normalizer fallback `unnamed-service`
(for example from `___`), requests have no header. This is not a validation
error. The fetcher logs it once at debug level. `service` is part of the subscription identity, so each
service has its own fetcher.

`CdnEndpoint::custom(url)` carries no Datadog API key. Redirects are not
followed; invalid API-key header values fail endpoint construction. Custom URL
Basic authentication accepts an empty username. Compressed and decoded responses
are capped at 10 MiB, including the combined output of concatenated gzip members.
Cancelling the token interrupts HTTP and retry waits. A final `Retry-After` also bounds the
wait before the next poll. Run the fetcher in the process that owns
external I/O, such as the sidecar; constructing it does not spawn a worker.

`CdnConfig::validate` identifies the invalid setting through `InvalidConfig`
variants without including URLs, credentials, or rejected values in diagnostics.

Sidecar clients queue `set_cdn_configuration(Some(CdnRegistration { .. }))` without
waiting for a reply or a returned handle. Derive `registration.invariants()`,
construct an ordinary `RemoteConfigManager` with the `UniversalFlagConfig` parser,
and track `registration.target` before checking for existing configuration.
The returned `RemoteConfigInvariants` wrapper belongs to the sidecar: its local
publication scope separates CDN identities without changing the shared RC client's
`ConfigInvariants`. Unscoped Agent publications retain their existing directory names.
`set_cdn_configuration(None)` unregisters the source. Reconnect replays the
registration through the normal sender state. Invalid registrations are logged
by the sidecar and replace the previous subscription; clients should validate
`CdnConfig` locally before selecting it.

The sidecar combines agent products and CDN flags in the writer. A CDN-selected
directory excludes agent `FFE_FLAGS` files and retains other agent products,
including before the first CDN response. Ordinary RC readers and
`IN_PROC_NOTIFY_FUN` observe that same directory. Identical accepted CDN bytes
leave its generation unchanged. Existing RC notification targets receive changes
only while the connection has an active application and RC notifications enabled;
late application registration is notified of an existing publication. Thread-mode
listeners reject CDN registration so HTTP stays outside the application process.

```mermaid
flowchart LR
  Agent[Agent RC products] --> Writer[RC directory writer]
  CDN[CDN HTTP poller in sidecar] --> Writer
  Writer --> SHM[Ordinary RC shared memory]
  SHM --> Reader[Existing RC reader and product parser]
  Writer --> Notify[RC notification target and in-process callback]
```

Retention follows RC publication semantics: a failed poll or a 304 keeps the
accepted files; a reader keeps its parsed configuration while no replacement
directory is available. A replacement writer publishes only when it has an
accepted source snapshot. Other agent products may produce that snapshot before
the first CDN response; no separate durable CDN cache or cross-restart freshness
lease is introduced. An empty *valid* CDN configuration still replaces the old
flags. Changing credentials, endpoint, or configuration identity selects a new
directory; the client must select that directory and clear its former evaluator
state rather than applying the previous identity's flags.

The publication uses the existing OS-user trust boundary and normal named RC
shared memory on each platform. It does not add sealed memfds, read-only
subscriber descriptors, a Linux kernel floor, or a second binary snapshot format.
Connections with identical registrations share one poller. Closing the last
connection cancels polling and releases its credentials and publisher; existing
readers retain their parsed last-good configuration under the normal RC rules.

`CdnEndpoint` wraps `libdd_types::Endpoint` while retaining CDN validation,
credential isolation and redacted diagnostics. URL credentials remain
case-sensitive in subscription identity. The endpoint IPC representation is
unchanged; `CdnConfig::request_timeout` remains the request deadline. Request
headers are set explicitly; entity/container headers are not part of this
configuration API.

## `flagevaluation` EVP privacy

- Each observation carries the consent captured by its SDK at evaluation time.
  Protected output is the default. Only explicit consent permits raw targeting
  identity and evaluation context in the EVP event; raw error messages are
  always replaced with standard OpenFeature error codes.
- Aggregation retains valid raw identity internally and hashes it only when
  building protected output (`sha256_` plus lowercase SHA-256 of exact UTF-8).
  A present empty identity stays empty; missing or invalid UTF-8 identity is
  omitted. Full buckets distinguish consent; degraded buckets do not and omit
  identity/context regardless of consent. Merging defensively ANDs consent.
- Context snapshots retain at most 256 leaves, inspect at most 256 entries per
  container and 1,280 nodes overall, limit depth to four, and omit keys/string
  values over 256 Unicode characters. The legacy JSON-taking FFI still parses
  the supplied JSON: these retention limits do **not** bound that parsing cost.
  A producer needing a bounded hot path must select bounded input before JSON
  conversion. The final encoder independently enforces privacy and limits.
- Field loss records `flagevaluation.context.truncated` with finite `reason`
  tags, or `flagevaluation.targeting_key.omitted` with `reason:invalid`.
  Each reason is counted once per represented evaluation, even if validation
  happens at multiple boundaries; it is not an evaluation drop. Existing
  degradation/drop metrics retain their names and units. Internal field-loss
  metadata is never sent in EVP. Event Debug output omits customer fields.

## Split features on exposures and evaluation counts

The SDK routes each split feature by destination and sends one flat JSON
object per destination: `FfeExposure.features_json` for exposures and
`FfeFlagEvaluation.features_json` for evaluation counts. Values are strings,
numbers or booleans; other values are skipped. Keys or strings over 256
Unicode characters are skipped. Features are kept in sorted key order, up to
256 features and 4096 bytes of canonical JSON; the rest are dropped. Numbers
are written as doubles. Empty, invalid or non-object JSON means no features
and never rejects the event.

- Exposures write a top-level `features` object, omitted when empty. Features
  are not part of exposure deduplication.
- Evaluation counts write a top-level `features` object on each row, omitted
  when empty, in every tier and consent mode. Rows whose retained features
  differ are never merged, in the full or the degraded tier. Inputs that
  differ only in features dropped by the limits share a row. Payload-limit
  degradation keeps features, and an oversized single-observation
  submission is retried with them.

### Native integration and compatibility

Build the C caller against matching generated headers and native artifacts.
The added consent and internal metadata change C/event layouts; bincode is
positional and `serde(default)` does not provide old/new IPC compatibility.
Update native sender and sidecar receiver together, as existing integrations
do. PHP builds both from its pinned native source; its Unix build sets
`SIDECAR_VERSION` to its release `VERSION` for version-specific socket names.
Every build path must supply a distinct version label for incompatible builds;
do not assume that a Windows package or custom build overrides the fallback
label. Builds sharing a label must not reuse an incompatible stale sidecar.
No new protocol negotiation is introduced here.

This library change does not enable PHP EVP emission or change flag evaluation
results. PHP capture/admission/lifecycle integration and its end-to-end release
validation are separate work. Native matched-build IPC/HTTP tests are not a
substitute for PHP upgrade tests or Windows CI.

## Dependent flags

Rules may mix ordinary attribute conditions with `flagEvaluation` references. A reference
compares the prerequisite's selected **variant key**, using `ONE_OF` or `NOT_ONE_OF` with a
string array, including an empty array. References contain only a nonempty `key` and cannot
also specify an `attribute`. Conditions run in authored order and short-circuit. A mismatch
rejects the rule; a reached missing, disabled, malformed, or unassigned prerequisite fails
the root with `DependencyEvaluationFailed`, preserving its cause.

Each root evaluation uses one configuration, context, timestamp, and experimentation opt-out
policy. Completed prerequisites are memoized only within that invocation. Cycles fail;
`evaluatorParams.maxDependencyDepth` limits dependency edges (default 10, accepted range
0–255). The limit is resolved only when a dependency condition executes. Invalid values,
including explicit `null`, use the default of 10 and emit a debug diagnostic once per root
evaluation that reaches a dependency. Missing or malformed parameter blocks also use 10.
Cached results retain the deepest dependency visited, including rejected rules, so reuse
from a deeper path cannot bypass the limit.

`Configuration::eval_flag_with_trace` additionally returns unique prerequisite evaluation
records, including prerequisites rejected by the depth limit and excluding the requested root.
SDKs can log these evaluations even if a later condition rejects their rule. Only records
marked `exposure_eligible` belong to the root's successful rule/split path; a failed root has
no eligible prerequisite exposures. SDKs must
also apply each assignment's `do_log`, consent, and ordinary exposure deduplication policy.
SDKs must stage eligible exposures until the complete OpenFeature evaluation succeeds, including
application hooks, and admit them to deduplication only at that point. Evaluation records remain
reportable when a hook fails. The trace does not emit telemetry itself. SDKs should advertise dependent-flag support only
after integrating and testing both evaluation and exposure reporting.

The public trace result and prerequisite record types are non-exhaustive. Consumers that need
to represent a failure before evaluation should use `EvaluationResult::from_error(error)`.
Both public evaluation APIs emit the root's trace-level diagnostic exactly once, including
early failures; returning a trace does not publish evaluation or exposure telemetry.

Dependency evaluation stores selected-path edges in an arena and shares error suffixes
through `EvaluationErrorSource` (backed by `Arc<EvaluationError>`), so retained state grows with the reached graph. Error
cloning shares the suffix; comparison, debug formatting, display, and destruction walk
it iteratively. Dependency errors serialize as `DEPENDENCY_EVALUATION_FAILED` with a
flat `prerequisites` array (outermost first) and terminal `cause`. This replaces the
nested dependency wire form; nondependency error wire forms stay unchanged. Both JSON
and bincode round-trip maximum-depth errors on a 64 KiB thread stack.

The `dependent-flags` benchmark includes 127- and 255-edge success and terminal-failure
chains. It reports latency plus allocation requests and total bytes requested per
evaluation, excluding configuration compilation and benchmark bookkeeping.

## Portable protobuf rules

Enable the optional `protobuf` feature and pass the encoded protobuf
`FlagsConfiguration` message bytes to
`UniversalFlagConfig::from_protobuf()`, then use
`Configuration::from_server_response()` and the existing evaluation APIs.
Decoding does not start a source, thread, writer, or network request. Language
SDKs own the versioned ConfigurationWire envelope and retrieval metadata.
The `protobuf` feature enables `serde_json/float_roundtrip` so finite numeric
values and condition comparands retain their exact `f64` bits through ingestion.
Cargo feature unification also enables that parser for other `serde_json` uses
in the same build, including the JSON configuration path.

The ingestion adapter preserves variation types (including exact 64-bit integers
and JSON null), explicit split reasons, serial IDs, exposure eligibility, split
features with valid values and destinations, activation timestamps, and the
full-evaluation-data privacy flag. Missing, non-finite, or otherwise malformed
split features are omitted. Unspecified or unknown split reasons produce `UNKNOWN`.
Malformed protobuf and invalid top-level timestamps reject the response with
structured, input-free errors. An invalid or unsupported flag remains a
flag-scoped configuration error without discarding valid siblings.

This initial adapter covers the existing JSON evaluator's numeric, regex,
membership, presence, version, and dependent-flag operations, bounded AND/OR
expressions, time ranges, and targeting-key MD5 sharding. It rejects hashed
comparisons, string-contains/prefix/suffix comparisons, nested attribute paths, explicit
targeting-key conditions, the JSON evaluator's reserved `id` attribute, and
attribute-based sharding. An unsupported leaf condition retained after boolean
lowering rejects its flag rather than becoming a non-match. Constant short-circuits
can omit unreachable operands or rules; boolean-structure and dependency-preservation
checks still apply during lowering. This is not full browser evaluator parity.

For emitted time groups, time-range partitions become allocation `startAt`/`endAt`
bounds, which this evaluator checks before targeting, as for JSON configurations. The browser
evaluator checks targeting and, for a matching subject, MD5 partition keys before
split time ranges. Outside its time window, an allocation therefore skips its
targeting and MD5 partition here: a missing prerequisite or targeting key in that
allocation is not reported, and a later allocation can be selected.

Condition expansion is bounded to 64 levels, 4096 visits per flag, 128 disjunctive
rules per expression, and 4096 retained conditions per flag (counting an empty
rule as one). Expansion uses
condition references rather than copying leaf values, and consecutive splits
with the same time window share their targeting rules. Exceeding a flag limit
invalidates that flag. A response-wide accounting budget also bounds condition
visits, copied data (including referenced strings and repeated membership values),
and emitted rule and shard objects. Its allowance is fixed at 128 MiB of accounted
work, independent of input size: protobuf deduplicates strings and conditions, so
valid small responses can expand to much larger JSON configurations. This allows
more work for small inputs and doubles the previous maximum allowance. The budget
bounds expansion work and copied data; it is
not a peak-memory bound, and transient ingestion memory can be several times the
budget. Protobuf decoding runs before the budget applies, so callers should cap the
response size. Exhausting this budget rejects the entire
response with `ProtobufConfigurationError::ResourceLimit`, independent of flag
iteration order. These are ingestion safety limits, not evaluation limits.
Unknown feature levels and unknown condition/partition variants also invalidate
only their flag. Flags that the adapter rejects are logged at debug level with
their flag key and a cause (`Unsupported`, `Malformed`, or `Limit`), never with
input values. Flags that pass the adapter can still fail in the shared condition
compiler; for example, an invalid regex logs a warning there without the flag
key. Either kind of per-flag rejection returns `FlagConfigurationInvalid` when
the flag is evaluated.

MD5 shard counts and bounds must fit `u32`; invalid values reject the containing
flag. Partition ranges use the protobuf half-open comparison: empty or inverted
ranges never match, representable shard bounds past `total_shards` cover the
remaining buckets, a time start after year 9999 is never reached, and a time end
after year 9999 is open. A selected MD5 dimension with both bounds absent imposes
no constraint and needs no targeting key. When reached, nonempty MD5 constraints
with either bound present require a targeting key, including bounded full-range
shards. For an MD5 partition on the targeting key, the browser evaluator requires
the key even when both bounds are absent. Unbounded and bounded full-range encodings
therefore differ here for subjects without a targeting key; these adapter rules do not
establish which encoding the backend uses for a 100% split.

`get_flags_configuration()`/`to_json()` output from protobuf ingestion contains
libdd-ffe JSON extensions: `saltIncludesSeparator`, `endAtExclusive`, and
`protobufReason`. The JSON parser honors them from any input, and it ignores
backend split `reason` fields. Use a reader
that supports those extensions; older JSON readers can silently change evaluation
or metadata. This output is not a transport format for older readers. Language
SDKs should keep the original protobuf in the portable ConfigurationWire envelope.

The schema is copied from `packages/core/proto/ufc.proto` in
[openfeature-js-client](https://github.com/DataDog/openfeature-js-client) at commit
`d8377f3757dd99e35fe8fdf963b901c8481b8099`.
Regenerate the checked-in Prost types with
`cargo check -p libdd-ffe --no-default-features --features generate-protobuf`.
