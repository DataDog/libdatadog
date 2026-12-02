// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Phase-0 spike guest: a WASI 0.2-line component exporting the `probe`
//! interface from `wit/spike.wit`. See the spike README for what each host
//! must prove against this component.

mod bindings {
    use super::Probe;
    wit_bindgen::generate!({
        path: "../wit",
        with: {
            "wasi:random/random@0.2.0": generate,
            "wasi:clocks/monotonic-clock@0.2.0": generate,
            "wasi:io/poll@0.2.0": generate,
        },
    });
    export!(Probe);
}

use bindings::exports::datadog::spike::probe::{Guest, Outcome, Request};

/// Matches the remote-config PoC's per-buffer ceiling closely enough to
/// exercise the error arm in every host.
const MAX_BODY: usize = 1 << 20;

struct Probe;

impl Guest for Probe {
    fn round_trip(request: Request) -> Outcome {
        if request.label.is_empty() {
            return Outcome::Error("empty label".into());
        }
        if request.body.len() > MAX_BODY {
            return Outcome::Error("body exceeds 1 MiB".into());
        }
        let mut echoed: Vec<u8> = request.label.into_bytes();
        echoed.extend_from_slice(&request.body);
        Outcome::Ok(echoed)
    }

    fn entropy(length: u32) -> Vec<u8> {
        bindings::wasi::random::random::get_random_bytes(u64::from(length))
    }

    fn clock() -> u64 {
        bindings::wasi::clocks::monotonic_clock::now()
    }
}
