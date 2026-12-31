// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use anyhow::ensure;
use function_name::named;

use libdd_ffe::rules_based::{Configuration, UniversalFlagConfig};
use libdd_types_ffi::{Result, wrap_with_ffi_result};

use crate::{BorrowedStr, Handle};

/// Creates a new Configuration from JSON bytes.
///
/// # Ownership
///
/// The caller must call `ddog_ffe_configuration_drop` to release resources allocated for
/// configuration.
///
/// # Safety
///
/// - `json_bytes` must point to valid memory.
#[unsafe(no_mangle)]
#[named]
#[must_use]
pub unsafe extern "C" fn ddog_ffe_configuration_new(
    json_bytes: BorrowedStr,
) -> Result<Handle<Configuration>> {
    wrap_with_ffi_result!({
        ensure!(!json_bytes.ptr.is_null(), "json_str must not be NULL");

        // SAFETY: the caller must ensure that it's a valid pointer, we also checked for null
        let json_bytes = unsafe { json_bytes.as_bytes() }.to_vec();

        let configuration =
            Configuration::from_server_response(UniversalFlagConfig::from_json(json_bytes)?);

        Ok(Handle::from(configuration))
    })
}

/// Frees a Configuration.
///
/// # Safety
///
/// `config` must be a valid Configuration handle created by `ddog_ffe_configuration_new`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_ffe_configuration_drop(config: *mut Handle<Configuration>) {
    // SAFETY: the caller must ensure that config is a valid handle
    unsafe { Handle::free(config) };
}

/// Get the config-level `observeFullEvaluationData` flag.
///
/// Opt-in boolean for emitting full flag evaluation data from SDKs to Datadog. Flag evaluation data
/// may contain PII; defaults to `false` for privacy.
///
/// # Safety
///
/// `config` must be a valid `Configuration` handle created by `ddog_ffe_configuration_new`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_ffe_configuration_get_observe_full_evaluation_data(
    config: Handle<Configuration>,
) -> bool {
    // SAFETY: the caller must ensure that config is a valid handle.
    unsafe { config.as_ref() }.observe_full_evaluation_data()
}

/// Get the stable ID of the feature flag environment.
///
/// Returns an empty string for legacy configurations without an environment ID.
/// The returned string borrows from `config` and must not outlive it.
///
/// # Safety
///
/// `config` must be a valid `Configuration` handle created by `ddog_ffe_configuration_new`.
#[unsafe(no_mangle)]
// allow(ffi-panic-boundary): borrows an existing string without allocating. Requires a live
// handle; `Handle::as_ref` can panic on a null handle.
pub unsafe extern "C" fn ddog_ffe_configuration_get_environment_id(
    config: Handle<Configuration>,
) -> BorrowedStr {
    // SAFETY: the caller must ensure that config is a valid handle.
    match unsafe { config.as_ref() }.environment_id() {
        // SAFETY: the returned value borrows from the live configuration.
        Some(id) => unsafe { BorrowedStr::borrow_from_str(id) },
        None => BorrowedStr::empty(),
    }
}

/// Get the name of the feature flag environment.
///
/// The returned string borrows from `config` and must not outlive it.
///
/// # Safety
///
/// `config` must be a valid `Configuration` handle created by `ddog_ffe_configuration_new`.
#[unsafe(no_mangle)]
// allow(ffi-panic-boundary): borrows an existing string without allocating. Requires a live
// handle; `Handle::as_ref` can panic on a null handle.
pub unsafe extern "C" fn ddog_ffe_configuration_get_environment_name(
    config: Handle<Configuration>,
) -> BorrowedStr {
    // SAFETY: the caller must ensure that config is a valid handle.
    let environment = unsafe { config.as_ref() }.environment();
    // SAFETY: the returned value borrows from the live configuration.
    unsafe { BorrowedStr::borrow_from_str(environment) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a configuration handle through the real FFI entry point, reads the flag back through
    /// the FFI getter, then releases the handle.
    fn observe_full_evaluation_data_via_ffi(json: &str) -> bool {
        // `json` outlives this call, so the borrowed pointer stays valid.
        let borrowed = BorrowedStr {
            ptr: json.as_ptr(),
            len: json.len(),
        };

        // SAFETY: `borrowed` points to valid memory.
        let result = unsafe { ddog_ffe_configuration_new(borrowed) };
        let mut handle = match result {
            Result::Ok(handle) => handle,
            Result::Err(err) => panic!("configuration must parse: {err:?}"),
        };

        // The getter takes the handle by value, which C callers do without giving up ownership.
        // `Handle` is `#[repr(transparent)]` and has no `Drop`, so a bitwise copy is sound here and
        // lets us still drop the original exactly once below.
        // SAFETY: `handle` was just created by `ddog_ffe_configuration_new`.
        let handle_copy = unsafe { std::ptr::read(&handle) };

        // SAFETY: `handle_copy` refers to the live configuration created above.
        let observe =
            unsafe { ddog_ffe_configuration_get_observe_full_evaluation_data(handle_copy) };

        // SAFETY: `handle` is still valid and is freed exactly once.
        unsafe { ddog_ffe_configuration_drop(&mut handle) };

        observe
    }

    fn config_json(observe_field: &str) -> String {
        format!(
            r#"
              {{
                "createdAt": "2024-07-18T00:00:00Z",
                "environment": {{ "name": "test" }}
                {observe_field},
                "flags": {{}}
              }}
            "#
        )
    }

    #[test]
    fn ffi_getter_returns_true_when_field_is_true() {
        let json = config_json(r#", "observeFullEvaluationData": true"#);
        assert!(observe_full_evaluation_data_via_ffi(&json));
    }

    #[test]
    fn ffi_getter_returns_false_when_field_is_false() {
        let json = config_json(r#", "observeFullEvaluationData": false"#);
        assert!(!observe_full_evaluation_data_via_ffi(&json));
    }

    #[test]
    fn ffi_getter_returns_false_when_field_is_absent() {
        let json = config_json("");
        assert!(!observe_full_evaluation_data_via_ffi(&json));
    }

    /// A malformed value must not fail configuration creation through the FFI boundary.
    #[test]
    fn ffi_getter_returns_false_when_field_is_malformed() {
        for value in ["null", "1", "0", "\"true\"", "[]", "{}"] {
            let json = config_json(&format!(", \"observeFullEvaluationData\": {value}"));
            assert!(
                !observe_full_evaluation_data_via_ffi(&json),
                "value={value}"
            );
        }
    }

    fn environment_identity_via_ffi(json: &str) -> (String, String) {
        let borrowed = BorrowedStr {
            ptr: json.as_ptr(),
            len: json.len(),
        };
        // SAFETY: `borrowed` points to the live input string.
        let result = unsafe { ddog_ffe_configuration_new(borrowed) };
        let mut handle = match result {
            Result::Ok(handle) => handle,
            Result::Err(err) => panic!("configuration must parse: {err:?}"),
        };
        // SAFETY: Handle has no Drop; both copies borrow the same live configuration.
        let id_handle = unsafe { std::ptr::read(&handle) };
        // SAFETY: Handle has no Drop; both copies borrow the same live configuration.
        let name_handle = unsafe { std::ptr::read(&handle) };
        // SAFETY: both copied handles refer to the live configuration.
        let id = unsafe { ddog_ffe_configuration_get_environment_id(id_handle) };
        // SAFETY: both copied handles refer to the live configuration.
        let name = unsafe { ddog_ffe_configuration_get_environment_name(name_handle) };
        let id = if id.len == 0 {
            String::new()
        } else {
            // SAFETY: the returned view borrows from the live configuration and is non-empty.
            String::from_utf8(unsafe { id.as_bytes() }.to_vec()).unwrap()
        };
        // SAFETY: the returned views borrow from the configuration, which remains live here.
        let name = String::from_utf8(unsafe { name.as_bytes() }.to_vec()).unwrap();
        // SAFETY: free the original handle exactly once after copying the borrowed strings.
        unsafe { ddog_ffe_configuration_drop(&mut handle) };
        (id, name)
    }

    #[test]
    fn ffi_exposes_current_and_legacy_environment_identity() {
        let current = r#"{
            "createdAt":"2026-01-01T00:00:00Z",
            "environment":{"id":"11111111-1111-4111-8111-111111111111","name":"Production"},
            "flags":{}
        }"#;
        assert_eq!(
            environment_identity_via_ffi(current),
            (
                "11111111-1111-4111-8111-111111111111".to_owned(),
                "Production".to_owned(),
            )
        );

        let legacy = r#"{
            "createdAt":"2026-01-01T00:00:00Z",
            "environment":{"name":"Legacy"},
            "flags":{}
        }"#;
        assert_eq!(
            environment_identity_via_ffi(legacy),
            (String::new(), "Legacy".to_owned())
        );
    }
}
