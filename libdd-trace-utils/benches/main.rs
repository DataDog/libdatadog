// Copyright 2024-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use criterion::criterion_main;

mod agentless_encoding;
mod otlp_encoding;
mod serialization;

criterion_main!(
    serialization::serialize_benches,
    agentless_encoding::agentless_encoding,
    otlp_encoding::otlp_benches,
);
