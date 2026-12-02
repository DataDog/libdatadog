# Component-model spike (phase 0)

This is the feasibility spike for migrating the `remote-config-poc` scalar ABI
to WIT and the WebAssembly Component Model. It builds one trivial WASI 0.2-line
component and runs it from every candidate host. The results gate the
migration plan. Nothing here is production code.

## What the component proves

`wit/spike.wit` defines `datadog:spike/probe` with the exact shapes the
remote-config interface needs:

- a record parameter carrying a `string` and a `list<u8>`, for options and raw bodies,
- a `variant` return with an `ok(list<u8>)` arm and an `error(string)` arm, for
  poll outcomes and typed errors,
- `wasi:random/random@0.2.0` and `wasi:clocks/monotonic-clock@0.2.0` imports,
  which are the only WASI interfaces the remote-config reactor uses.

The guest is built with `wit-bindgen` 0.63.0 for `wasm32-wasip2`, so building
it also validates the guest-side tooling the migration depends on.

## Build

```sh
./scripts/build-guest.sh
```

Finding from the first run: cargo-component is not required. The
`wasm32-wasip2` target emits a Component Model binary directly. Plain
`cargo build` plus wit-bindgen is enough, because the toolchain embeds the
component-type metadata that cargo-component used to add. wasm-tools is only
needed for the interface print, which the script emits as the import check.

Expected import check: the component imports the WASI 0.2.x set and exports
only `datadog:spike/probe@0.1.0`. The full set is unconditional: a control
component whose world references no WASI at all still imports the same list,
so the set cannot be trimmed by usage, WIT choices, or cargo-component. Hosts
provide the standard WASI world. Nothing else is imported.

WIT dependency layout, recorded for the migration. One package per directory
under `wit/deps/`, `.wit` files directly inside, for example
`wit/deps/clocks/monotonic-clock.wit`, fetched verbatim from the WASI repos at
`v0.2.0`. Subsets do not work. The embedded toolchain metadata must merge
cleanly with the vendored definitions, and it only matches the real upstream
interfaces. wit-bindgen then needs an explicit
`with: { "wasi:...": generate, }` mapping for every WASI interface the world
touches, including transitive ones like `wasi:io/poll`. And `export!` must be
invoked inside the `mod bindings` block after `generate!`.

## Run per host

Each host runs the same `artifacts/spike.component.wasm` and must demonstrate:

1. the component instantiates,
2. `round-trip` echoes label bytes plus body through the `ok` variant,
3. an empty label takes the `error` variant,
4. `entropy(32)` returns 32 non-zero bytes, proving wasi:random is linked,
5. `clock()` returns a positive value, proving wasi:clocks is linked.

### Node

```sh
cd hosts/node
npm install
npm run spike
```

Pass, 2026-11-18, jco 1.42.0, Node 24, preview2-shim auto-wired. Findings
recorded in `run.mjs`'s header comment. Transpile runs through the CLI:
`jco transpile <component> -o out --name spike`. The `transpile()` JS API
failed inside its vendored bindgen. WASI imports auto-map to
`@bytecodealliance/preview2-shim` subpaths with no `--map` flags. Exports land
at `spike.probe` with camelCase functions. Variants arrive as `{ tag, val }`,
u64 results as `bigint`, byte lists as `Uint8Array`.

### .NET

```sh
cd hosts/dotnet
export DOTNET_CLI_HOME=$PWD/.dotnet-home   # sandbox workaround; host shells don't need it
dotnet run
```

Confirmed empirically on 2026-11-18. The released `Wasmtime` NuGet 50.0.1
restores fine but contains no component API. `Program.cs` fails with
`CS0103: 'Component' does not exist` and `CS1061: 'Store' does not contain
'GetComponentInstance'`, exactly as the research predicted. The component API
lives on the experimental branch tracked by
[bytecodealliance/wasmtime-dotnet#324][dotnet-issue]. Clone that branch, build
it, swap the `PackageReference` in `Spike.csproj` for a `ProjectReference`,
then fill in the record, list, and variant plumbing marked `TODO(spike)` in
`Program.cs`. The .NET host stays blocked until that branch matures, or until
someone hand-writes a typed layer over whatever it ships next.

[dotnet-issue]: https://github.com/bytecodealliance/wasmtime-dotnet/issues/324

### Java

**Pass, 2026-11-18**, on endive-cm `999-SNAPSHOT` built from source, released
Endive 1.2.0, JDK 11, against the same `spike.component.wasm`.

The route is the untyped one: `WasiPreview2.instantiate` satisfies
whatever WASI imports the component declares, then
`exportedInstance("datadog:spike/probe@0.1.0").export(name).apply(values)`
calls the exports with canonical-ABI Java values. Record for the migration:
records are `Map<String, Object>`, variants `VariantValue.of(label, payload)`,
`list<u8>` is `ByteList.of(byte[])`, `u64` is `BigInteger`, and `u32` arguments
must be `Long` (`Integer` covers only `u16`/`s32`). No generated bindings and
no authoring world are needed for a WASI-supplied guest, which dissolves the
imports-composition question.

Build notes. The sandbox blocks Maven Central, so the build ran offline
against the host-populated `~/.m2`: the cached endive-cm artifacts and the
IntelliJ-bundled Maven could not be combined (`_remote.repositories`
bookkeeping rejected the cached plugins in offline mode), so the host
compiles with plain `javac --release 11` and a classpath glob of
`run/endive`, `io/netty`, and `com/fasterxml/jackson` from `~/.m2`. With
central access, `mvn package` and `mvn exec:java` in `hosts/java` work the
same. One prerequisite held: endive-cm's `999-SNAPSHOT` install must run
with `JAVA_HOME` pointing at a JDK 11.

AOT, answered from source since the compiler jar is only on Maven Central:
the build-time compiler's `Generator` calls Endive's core-module
`Parser.parse`, so it rejects component binaries by construction. The AOT
path that remains is `ComponentStore(machineFactory)`, the same hook the
remote-config PoC's AOT jar uses, plus the embedded core module, which is
reachable in-process through `CoreModuleSection.module()`. Turning that into
AOT requires getting the core module to the compiler as bytes, whether by a
serializer for that `WasmModule` or by extraction tooling that does not ship
today. Untested end to end; it is a real path, not a promise.

## Results

Record outcomes here as the spikes run. Each cell is `pass`, `fail` with a
link to the error, or `blocked` with why.

| Host | Instantiates | Round-trip | Error variant | WASI linked | Notes |
|---|---|---|---|---|---|
| Node 24 (jco 1.42.0) | pass | pass | pass | pass | built-in WebAssembly engine, no native deps |
| .NET 11 SDK (wasmtime-dotnet NuGet 50.0.1) | blocked | blocked | blocked | blocked | no component API in released package |
| Java 11 (endive-cm 999-SNAPSHOT source build) | pass | pass | pass | pass | untyped route, no generated bindings |

| Question | Answer | Evidence |
|---|---|---|
| Guest builds via cargo-component / wit-bindgen 0.63.0 | yes, without cargo-component. wasm32-wasip2 emits the component directly | `./scripts/build-guest.sh`, 61 KiB artifact |
| jco preview2-shim wiring, exact invocation that worked | CLI transpile; WASI auto-mapped to shim subpaths | `run.mjs` header, node spike pass |
| wasmtime-dotnet component API | absent from released NuGet 50.0.1, errors CS0103 and CS1061 | build output above; needs the #324 branch |
| endive-cm instantiation API, module and entry points | executed and passing: `ComponentParser`, `WasiPreview2`, `ComponentStore`, untyped exports | `hosts/java/Main.java`, java spike pass |
| Endive AOT on components | no: the compiler parses core modules only, source-verified. `ComponentStore(machineFactory)` plus in-process core-module access is the remaining path, untested | endive `Generator.java`, endive-cm `ComponentStore.java` |

These results gate three decisions, in order. Which host migrates first, per
the migration plan: Node and Java are proven, .NET waits on the wasmtime
component API. The Java track runs on endive-cm, accepting a source-build
snapshot dependency, with AOT resolved later through the machineFactory path
or upstream compiler support. Whether WIT resources are in scope or deferred
for the .NET host.

## Not in scope for this spike

WIT `resource` types: incomplete in wasmtime-dotnet, unproven in endive-cm.
WIT async and WASI 0.3: excluded from endive-cm's conformance corpus,
experimental in jco, not in the released .NET package. Any remote-config
semantics: the migration phases cover those once this gate passes.
