# libdd-profiling-ng

This is `libdd-profiling-ng`, the next-generation ("ng") rewrite of the
profiling core. It's a separate crate so it can live beside `libdd-profiling`
during the transition and projects can depend on either.

Meant to pair with `libdd-profiling-ffi-ng`.

## Goals

The primary goal is to take stability very seriously. It does this by
avoiding patterns which can cause issues:

 - No panics in release builds. No cheating by aborting either.
    - Allocation failures are regular errors.
 - No thread spawning.
 - No thread-locals nor globals which need`Drop`. Ideally no thread-locals nor
   globals at all.
 - No signal handlers.
 - No `pthread_atfork` handlers, but has methods for callers to get any locks
   for thread-safe code.
 - Locks do not wait indefinitely; return a Busy error if needed.
    - Exception: fork preparation waits for the table's writer lock without
      a timeout. Callers must ensure that any thread holding the lock can
      continue running until it releases the lock.
 - No env var reads nor writes.
 - No hidden side-effects, like automatically reading `/proc`.
 - Few dependencies. We need all of the above items to hold across all deps and
   having a large dependency tree makes that difficult.

Enforcement of these things (where feasible) happens in the FFI crate.

### No Networking

Networking dependencies in Rust tend to violate our principles. They will spawn
threads for DNS lookup even when told to use the current thread. They will read
env vars to check for proxy settings. They will abort on allocation failure.

No networking benefits testing as we no longer need to mock networking stacks.
We also don't need to know about unix domain sockets, testing tokens, etc. Of
course, _something_ does need to know these things. There is a crate called
`libdd-http-client` which can be used. It currently has issues with allocation
failures leading to panics, threads, etc. You may consider using an HTTP client
from your SDK instead. Over time I hope we can rework the HTTP client as well,
but for now, it at least gives us a verifiable boundary by removing these
pieces from the profiling crate.
