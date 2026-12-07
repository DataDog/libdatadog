// Copyright 2024-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#[repr(C)]
pub enum DemangleOptions {
    Complete,
    NameOnly,
}

libdd_common_ffi::impl_c_enum_conversions!(DemangleOptions: Complete, NameOnly);
