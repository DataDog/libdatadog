// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use build_common::generate_and_configure_header;

fn main() {
    let header_name = "trace-semantics.h";
    generate_and_configure_header(header_name);
}
