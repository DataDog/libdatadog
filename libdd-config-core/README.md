# Tracer configuration core

Compile a tracer's effective configuration manifest and resolve it against
the sources in precedence order. The caller prepares release-specific entries
and owns the lifetime of the resolved settings. One compiled schema can
resolve multiple independent snapshots.

~~~rust
use libdd_config_core::{ConfigSchema, ParsePolicy, Resolution, ResolveInputs, TransformRegistry};

let registry = TransformRegistry::with_builtins();
let schema = ConfigSchema::from_path("supported-configurations.json", ParsePolicy::default(), &registry)?;
let Resolution::Complete(config) = schema.resolve(ResolveInputs::default())? else {
    unreachable!("this registry has no host transforms");
};
let enabled = config.get("DD_TRACE_ENABLED").and_then(|setting| setting.value.as_bool());
# Ok::<(), libdd_config_core::Error>(())
~~~

Use `from_bytes` when packaging provides a virtual asset. Version 2
manifests specify types, defaults, aliases, property paths, and programmatic
names. Provide source layers from lowest to highest priority. For each layer,
an explicit canonical environment name takes precedence over aliases. If
multiple aliases are set, the layer can use source order or manifest order.
A spelling with its own definition remains a separate setting so a tracer
can apply cross-setting fallbacks after resolution. If the selected value
fails parsing, regexp validation, or transformation, the previous accepted
value stays in the snapshot.

Put settings that only take defaults and code inputs in the optional
`programmaticConfigurations` section. Each entry specifies its code names in
`configurationNames` and omits `aliases` and `aliasOnly`. Setting names are
unique across both sections. The resolver binds these entries only in code layers.

For Ruby's standard boolean settings, set `policy.booleans` to `ruby`.
The parser trims ASCII whitespace and NUL bytes from both ends and accepts
`true` (case insensitive) and `1` as true. All other strings resolve to false.

Set `policy.numbers` to `ruby_integer` for Ruby base-10 integer settings. It
accepts ASCII whitespace at the edges, the optional `0d` prefix, and
underscores between digits. The resolver reports inputs containing a NUL and
integers outside the signed 64-bit range as invalid. Ruby callers can pass
those values to `Integer(input, 10)` for the runtime's handling. Decimal
settings use the native floating-point parser.

Set `policy.booleans` and `policy.numbers` to `python` for Python's
standard scalar settings. Booleans accept case-insensitive `true` and
`1` as true. All other strings resolve to false. Numbers accept ASCII
whitespace at the edges and underscores between digits. The resolver
reports Unicode numeric input, NaN, and integers outside the signed 64-bit
range as invalid. It also reports integer input longer than 640 bytes after
trimming as invalid so the caller can apply Python's configured digit limit.
[Python integer conversion limits](https://docs.python.org/3.11/library/stdtypes.html#integer-string-conversion-length-limitation)

Set `parse.mapSyntax` to `python` for Python tag maps. The parser splits
entries on commas when present and on literal spaces otherwise. It splits
each pair at the first colon and trims keys and values with Python's
whitespace rules. Bare keys get an empty value. Empty keys are ignored.

Set `policy.arrays` to `python` to trim each list entry with Python's whitespace rules.

Set `policy.arrays` to `ruby` for Ruby option lists. The parser splits on
commas, trims ASCII whitespace, and drops empty entries. Set `parse.mapSyntax`
to `ruby` for Ruby option maps. Each entry is trimmed before splitting at the
first colon, so spaces next to the colon stay in the key or value. The resolver
reports bare entries as invalid so Ruby can preserve their `nil` values.

Set `parse.mapSyntax` to `ruby_tags` for Ruby global tags. The parser splits on
commas when present and on ASCII whitespace otherwise. It accepts a colon or
an equals sign between each key and value. It applies OpenTelemetry's service,
version, and deployment environment aliases as each tag is read.

`allowed` describes a regexp for the complete parsed scalar value. It accepts
strings, booleans, and numbers. The object form
accepts `pattern`, `ignoreCase`, and `validateDefault`. The resolver binds
registered transforms by input kind before startup. Callers can register a
Rust function or a host slot with `TransformRegistry::register`. Host
transforms return a pending resolution containing ordered requests. Feed
back the result for each request in order to finish the snapshot.

A resolved value carries its origin, supplied name, and stable configuration
ID when applicable. Enable source events for telemetry that needs overridden
sources. Each event carries the `config_id` of its own attempt when supplied.
This applies to rejected attempts and values that a later source overrides.
Sensitive entries stay available in the snapshot and are omitted
from source events. The resolver clears detail from sensitive transform
diagnostics.

When a transform or regexp changes or rejects a parsed value, the source
event includes that parsed value. Source events and diagnostics carry
`input_name` when the caller used a spelling other than the canonical name.
Use `skip_defaults` when applying a new layer over defaults already
materialized by the caller.

## Resolve startup configuration

Use `resolve_startup` with the effective manifest path, raw environment,
programmatic options, and process facts. Supply local and fleet Stable Config
paths or let the core select platform defaults. Omit Stable Config to disable it.
The result contains the resolved settings, provenance, and diagnostics.
Use `configuration_telemetry` on the returned configuration to obtain records
in source order. Request source reporting to produce those records.

Native and WASI callers use the same `resolve_startup` operation. Supply host
transform outcomes in request order. The tracer adapter also handles optional
startup observations, which preserve warnings before a live environment or
programmatic option read. Each observation supplies new source telemetry and
the effective sensitive settings for recovery. Sensitive settings are
configuration data and stay out of source events and telemetry records.

## Direct Node.js proof of concept

Build a Node-API bundle on macOS with the headers for the Node.js version
under test. Set `DD_TRACE_JS_DIR` to the matching dd-trace-js checkout and
`NODE_INCLUDE_DIR` to the directory that contains `node_api.h`. Use the
matching portable reactor in the dd-trace-js checkout before prepack.

```sh
bash libdd-config-core/node/build-macos.sh "$NODE_INCLUDE_DIR" \
  "$DD_TRACE_JS_DIR/packages/dd-trace/src/config/config-core.node"
cd "$DD_TRACE_JS_DIR"
node scripts/release/prepare-core-config.js
./node_modules/.bin/mocha packages/dd-trace/test/config/direct-core.spec.js
```

The bundle links the native configuration FFI. The tracer passes the
prepared manifest path and calls back into Node for host transforms.
The optional `stable-config` feature adds a `read_stable_config` request
to the native resolver. It uses libdatadog to read and evaluate the local
and fleet files. Responses include the selected values, origins, policy
IDs, and file diagnostics. The tracer uses its existing configuration
resolver through the WebAssembly transport if the native bundle is absent
or Node's permission model is active.

## WebAssembly without WASI

Build the same reactor for a host that supplies file I/O and randomness.

```sh
cargo build --locked --release --target wasm32-unknown-unknown -p libdd-config-core-wasi
```

The Node package embeds these bytes in `config-core-wasm.json` with the
libdatadog revision. This lets Node-target bundles carry the same reactor.

This target imports three functions from the `datadog` module.

- `read_file(path, length, maximum)` reads a UTF-8 path from guest memory and returns the size of the buffered file. Return `-1` for a missing file, `-2` for permission denied, `-3` for another read error, or `-4` if the file exceeds `maximum`.
- `copy_file(destination, length)` copies the buffered file into guest memory and returns zero on success. The guest requests a copy only for nonempty files and expects exactly the length returned by `read_file`.
- `random_fill(destination, length)` fills a guest slice with random bytes and returns zero on success. Stable Config uses this for sampling.

## WASI Preview 1

Build the reactor with:

~~~sh
cargo build --release --target wasm32-wasip1 -p libdd-config-core-wasi
node libdd-config-core/wasi/test/resolve.mjs target/wasm32-wasip1/release/libdd_config_core_wasi.wasm
~~~

The caller preopens the directory that contains the prepared manifest. The
first request can load that guest path and resolve one snapshot together.

~~~json
{
  "version": 1,
  "operation": "initialize",
  "manifest": { "kind": "path", "value": "/config/supported-configurations.json" },
  "inputs": { "layers": [], "report_sources": false }
}
~~~

Use a manifest of kind `json` and put the UTF-8 JSON text in `value` when
the host provides a virtual asset. A `resolve` request reuses the compiled
schema with fresh inputs. Use `resolve_once` with the same request fields
for one snapshot. With `skip_defaults`, it compiles only the rules
referenced by the supplied names and skips default validation. It does
not install a schema for later `resolve` requests.

To return only settings with a value, set `resolved_only` to `true` on
the initial request. The selection also applies to its `resume` reply.
Diagnostics and source events still report rejected inputs.

Each reactor supports one pending resolution at a time. A `pending` reply
includes the ordered host requests. Send a `resume`
request with `outcomes`, or send `cancel` to discard the pending request.
A `resume` with the wrong outcome count or an incompatible value discards
the pending request. Repeat the original request to retry.

Allocate a request buffer and a separate eight-byte result descriptor with
`config_v1_alloc(length)`. Then call
`config_v1_resolve(request_pointer, request_length, descriptor_pointer)`.
With status zero, the descriptor holds the response pointer and length as
two unsigned 32-bit little-endian values. Schema and input errors are JSON
replies with `status: "error"`. A nonzero export status indicates a buffer
or response failure. Read the descriptor from the current memory after the
call, copy the response, then pass all three pointers to `config_v1_free`.
