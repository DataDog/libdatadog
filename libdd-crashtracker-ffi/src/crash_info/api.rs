// Copyright 2024-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use function_name::named;
use libdd_crashtracker::CrashInfo;
use libdd_types::Endpoint;
use libdd_types_ffi::{Handle, ToInner, VoidResult, wrap_with_void_ffi_result};

/// # Safety
/// The `crash_info` can be null, but if non-null it must point to a Builder made by this module,
/// which has not previously been dropped.
#[unsafe(no_mangle)]
#[must_use]
#[named]
pub unsafe extern "C" fn ddog_crasht_CrashInfo_demangle_names(
    mut crash_info: *mut Handle<CrashInfo>,
) -> VoidResult {
    unsafe {
        wrap_with_void_ffi_result!({
            crash_info.to_inner_mut()?.demangle_names()?;
        })
    }
}

/// # Safety
/// The `builder` can be null, but if non-null it must point to a Frame
/// made by this module, which has not previously been dropped.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_crasht_CrashInfo_drop(builder: *mut Handle<CrashInfo>) {
    unsafe {
        // Technically, this function has been designed so if it's double-dropped
        // then it's okay, but it's not something that should be relied on.
        if !builder.is_null() {
            drop((*builder).try_take())
        }
    }
}

/// # Safety
/// The `crash_info` can be null, but if non-null it must point to a Builder made by this module,
/// which has not previously been dropped.
#[unsafe(no_mangle)]
#[must_use]
#[named]
#[cfg(unix)]
pub unsafe extern "C" fn ddog_crasht_CrashInfo_normalize_ips(
    mut crash_info: *mut Handle<CrashInfo>,
    pid: u32,
) -> VoidResult {
    unsafe {
        wrap_with_void_ffi_result!({
            crash_info.to_inner_mut()?.normalize_ips(pid)?;
        })
    }
}

/// # Safety
/// The `crash_info` can be null, but if non-null it must point to a Builder made by this module,
/// which has not previously been dropped.
#[unsafe(no_mangle)]
#[must_use]
#[named]
#[cfg(unix)]
pub unsafe extern "C" fn ddog_crasht_CrashInfo_resolve_names(
    mut crash_info: *mut Handle<CrashInfo>,
    pid: u32,
) -> VoidResult {
    unsafe {
        wrap_with_void_ffi_result!({
            crash_info.to_inner_mut()?.resolve_names(pid)?;
        })
    }
}

/// # Safety
/// The `crash_info` can be null, but if non-null it must point to a Builder made by this module,
/// which has not previously been dropped.
/// This function will:
// - resolve frame names
// - normalize IPs
// Difference between this function and the two functions above is that this function
// is tailored for performance. It makes sure that required resources between normalize_ips and
// resolve_names are shared and reused, which is not the case when calling the two functions
// separately.
// While this is more efficient, it means that you are forced to do both operations, and you are not
// able to do only one of them.
#[unsafe(no_mangle)]
#[must_use]
#[named]
#[cfg(unix)]
pub unsafe extern "C" fn ddog_crasht_CrashInfo_enrich_callstacks(
    mut crash_info: *mut Handle<CrashInfo>,
    pid: u32,
) -> VoidResult {
    unsafe {
        wrap_with_void_ffi_result!({
            crash_info.to_inner_mut()?.enrich_callstacks(pid)?;
        })
    }
}

/// # Safety
/// The `crash_info` can be null, but if non-null it must point to a Builder made by this module,
/// which has not previously been dropped.
/// The CharSlice must be valid.
#[unsafe(no_mangle)]
#[must_use]
#[named]
pub unsafe extern "C" fn ddog_crasht_CrashInfo_upload_to_endpoint(
    mut crash_info: *mut Handle<CrashInfo>,
    endpoint: Option<&Endpoint>,
) -> VoidResult {
    unsafe {
        wrap_with_void_ffi_result!({
            let endpoint = endpoint
                .ok_or_else(|| anyhow::anyhow!("no endpoint provided to upload the crash info"))?;
            crash_info.to_inner_mut()?.upload_to_endpoint(endpoint)?;
        })
    }
}
