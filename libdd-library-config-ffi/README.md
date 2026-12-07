# libdd-library-config-ffi

C-compatible FFI bindings for libdd-library-config.

## Overview

`libdd-library-config-ffi` provides Foreign Function Interface (FFI) bindings that expose the functionality of `libdd-library-config` to C and other non-Rust languages.

The `config-core` feature exposes a startup resolver that accepts the same
[configuration requests](../libdd-config-core/README.md) as the WASI reactor.
Enable the `config-core` feature on the release builder to include this API
in the C distribution. This also selects the required library and header in
a build with default features disabled. The release builder deduplicates
shared types across the installed headers and defines `DDOG_HAS_CONFIG_CORE`
in `library-config.h`.
Use `ddog_config_core_new_portable` to select the same parsing rules as the
WASI reactor. `ddog_config_core_new` accepts explicit compatibility policies
for legacy tracer clients.
The caller owns the resolver and releases it with `ddog_config_core_drop`.
Each request borrows its input and returns an owned string or error. Use the
corresponding `common.h` drop function after consuming the result.
