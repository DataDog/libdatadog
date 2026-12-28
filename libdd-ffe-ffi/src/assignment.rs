// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use std::ffi::{CStr, c_char};
use std::pin::Pin;

use libdd_ffe::rules_based as ffe;
use libdd_ffe::rules_based::{
    Assignment, AssignmentReason, AssignmentValue, Configuration, EvaluationContext,
    EvaluationError, Str, now,
};

use crate::Handle;

/// Opaque type representing a result of evaluation.
pub struct ResolutionDetails {
    // Pin the result to keep borrowed feature pointers stable.
    inner: Pin<Box<ResolutionInner>>,
    // memoizing some fields, so we can hand off references to them:
    error_message: Option<String>,
    // Stable backing values for `flag_metadata`. This fixed-capacity vector must not be modified
    // while the corresponding borrowed pointers are exposed through the FFI.
    #[allow(dead_code)]
    flag_metadata_backing: Vec<(&'static str, Str)>,
    flag_metadata: Vec<KeyValue<BorrowedStr, BorrowedStr>>,
    dependencies: Vec<ffe::EvaluationRecord>,
    // Environment identity of the evaluated configuration, copied onto dependency results.
    environment: Option<(Option<Str>, Str)>,
    // Views of the selected split's features, borrowing from the pinned assignment. Empty (and
    // unallocated) when the split has no features.
    features: Vec<Feature>,
    // Backing storage for every feature's `destinations` array, laid out contiguously so each
    // feature can borrow a (ptr, count) slice into it.
    // Read only through the raw pointers stored in `features`; must not be dropped or shrunk
    // while the handle lives.
    #[allow(dead_code)]
    feature_destinations: Vec<BorrowedStr>,
}

struct ResolutionInner {
    result: Result<Assignment, EvaluationError>,
}

impl ResolutionDetails {
    fn new(value: Result<Assignment, EvaluationError>) -> ResolutionDetails {
        Self::new_with_environment(value, None)
    }

    fn new_with_environment(
        value: Result<Assignment, EvaluationError>,
        environment: Option<(Option<Str>, Str)>,
    ) -> ResolutionDetails {
        // `Str` is optimized for cheap cloning, so the snapshot shares the UFC strings without
        // copying their contents.
        let inner = Box::pin(ResolutionInner { result: value });

        let error_message = inner.result.as_ref().err().map(|err| err.to_string());

        let mut flag_metadata_backing = Vec::with_capacity(3);
        if let Ok(value) = inner.result.as_ref() {
            flag_metadata_backing.push(("__dd_allocation_key", value.allocation_key.clone()));
        }
        if let Some((id, name)) = environment.clone() {
            flag_metadata_backing.push((
                "__dd_environment_id",
                id.unwrap_or_else(|| Str::from_static_str("")),
            ));
            flag_metadata_backing.push(("__dd_environment_name", name));
        }
        let flag_metadata = flag_metadata_backing
            .iter()
            .map(|(key, value)| KeyValue {
                key: BorrowedStr::borrow_static(key),
                // SAFETY: the backing strings are owned by ResolutionDetails and are never
                // modified while their borrowed pointers are exposed through the FFI.
                value: unsafe { BorrowedStr::borrow_from_str(value.as_str()) },
            })
            .collect();

        let (features, feature_destinations) = Self::borrow_features(inner.result.as_ref());

        ResolutionDetails {
            inner,
            error_message,
            flag_metadata_backing,
            flag_metadata,
            dependencies: Vec::new(),
            environment,
            features,
            feature_destinations,
        }
    }

    fn borrow_features(
        result: Result<&Assignment, &EvaluationError>,
    ) -> (Vec<Feature>, Vec<BorrowedStr>) {
        let Ok(assignment) = result else {
            return (Vec::new(), Vec::new());
        };
        let source = assignment.features_slice();
        if source.is_empty() {
            return (Vec::new(), Vec::new());
        }

        let total_destinations: usize = source
            .iter()
            .map(|feature| feature.destinations.len())
            .sum();
        // SAFETY: the same borrow-from-pinned-assignment discipline as `flag_metadata` above.
        // All destination strings are borrowed up front, so the pointers handed out below stay
        // valid: the Vec is never reallocated after this loop.
        let mut feature_destinations = Vec::with_capacity(total_destinations);
        for feature in source.iter() {
            for destination in feature.destinations.iter() {
                // SAFETY: borrows from the pinned assignment, which ResolutionDetails owns.
                feature_destinations
                    .push(unsafe { BorrowedStr::borrow_from_str(destination.as_str()) });
            }
        }

        let mut offset = 0;
        let features = source
            .iter()
            .map(|feature| {
                let count = feature.destinations.len();
                let destinations = BorrowedStrArray {
                    elements: if count == 0 {
                        std::ptr::null()
                    } else {
                        feature_destinations[offset..offset + count].as_ptr()
                    },
                    count,
                };
                offset += count;
                Feature {
                    // SAFETY: see above.
                    key: unsafe { BorrowedStr::borrow_from_str(feature.key.as_str()) },
                    value: match &feature.value {
                        libdd_ffe::rules_based::FeatureValue::String(s) => {
                            // SAFETY: borrows from the pinned assignment, which ResolutionDetails
                            // owns.
                            FeatureValue::String(unsafe {
                                BorrowedStr::borrow_from_str(s.as_str())
                            })
                        }
                        libdd_ffe::rules_based::FeatureValue::Number(n) => FeatureValue::Float(*n),
                        libdd_ffe::rules_based::FeatureValue::Boolean(b) => {
                            FeatureValue::Boolean(*b)
                        }
                    },
                    destinations,
                }
            })
            .collect();

        (features, feature_destinations)
    }
}
impl From<Assignment> for ResolutionDetails {
    fn from(value: Assignment) -> Self {
        ResolutionDetails::new(Ok(value))
    }
}
impl From<EvaluationError> for ResolutionDetails {
    fn from(value: EvaluationError) -> Self {
        ResolutionDetails::new(Err(value))
    }
}
impl From<Result<Assignment, EvaluationError>> for ResolutionDetails {
    fn from(value: Result<Assignment, EvaluationError>) -> Self {
        ResolutionDetails::new(value)
    }
}
impl AsRef<Result<Assignment, EvaluationError>> for ResolutionDetails {
    fn as_ref(&self) -> &Result<Assignment, EvaluationError> {
        &self.inner.result
    }
}

#[repr(C)]
pub enum ExpectedFlagType {
    String,
    Integer,
    Float,
    Boolean,
    Object,
    Number,
    Any,
}
impl From<ExpectedFlagType> for ffe::ExpectedFlagType {
    fn from(value: ExpectedFlagType) -> ffe::ExpectedFlagType {
        match value {
            ExpectedFlagType::String => ffe::ExpectedFlagType::String,
            ExpectedFlagType::Integer => ffe::ExpectedFlagType::Integer,
            ExpectedFlagType::Float => ffe::ExpectedFlagType::Float,
            ExpectedFlagType::Boolean => ffe::ExpectedFlagType::Boolean,
            ExpectedFlagType::Object => ffe::ExpectedFlagType::Object,
            ExpectedFlagType::Number => ffe::ExpectedFlagType::Number,
            ExpectedFlagType::Any => ffe::ExpectedFlagType::Any,
        }
    }
}

#[repr(C)]
pub enum FlagType {
    Unknown,
    String,
    Integer,
    Float,
    Boolean,
    Object,
}

impl From<ffe::FlagType> for FlagType {
    fn from(value: ffe::FlagType) -> Self {
        match value {
            ffe::FlagType::String => FlagType::String,
            ffe::FlagType::Integer => FlagType::Integer,
            ffe::FlagType::Float => FlagType::Float,
            ffe::FlagType::Boolean => FlagType::Boolean,
            ffe::FlagType::Object => FlagType::Object,
        }
    }
}

#[derive(Debug, PartialEq)]
#[repr(C)]
pub enum ErrorCode {
    Ok,
    TypeMismatch,
    ParseError,
    FlagNotFound,
    TargetingKeyMissing,
    InvalidContext,
    ProviderNotReady,
    General,
}

#[repr(C)]
pub enum Reason {
    Static,
    Default,
    TargetingMatch,
    Split,
    Disabled,
    Error,
    Unknown,
}

/// Evaluates a feature flag.
///
/// # Ownership
///
/// The caller must call `ddog_ffe_assignment_drop` on the returned value to free resources.
///
/// # Safety
///
/// - `config` must be a valid `Configuration` handle
/// - `flag_key` must be a valid C string
/// - `context` must be a valid `EvaluationContext` handle
#[unsafe(no_mangle)]
#[must_use]
pub unsafe extern "C" fn ddog_ffe_get_assignment(
    config: Handle<Configuration>,
    flag_key: *const c_char,
    expected_type: ExpectedFlagType,
    context: Handle<EvaluationContext>,
) -> Handle<ResolutionDetails> {
    // SAFETY: this function has the same handle and string requirements.
    unsafe {
        ddog_ffe_get_assignment_with_options(
            config,
            flag_key,
            expected_type,
            context,
            EvaluationOptions::default(),
        )
    }
}

/// Optional behavior selected by the SDK at provider construction.
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct EvaluationOptions {
    pub experimentation_opt_out_immediate: bool,
}

/// SDK-selected handling of a subject's experimentation opt-out timestamp.
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub enum ExperimentationOptOutMode {
    /// Ignore the subject's opt-out attribute.
    #[default]
    Disabled,
    /// Exclude exposure-logging allocations immediately.
    Immediate,
    /// Exclude allocations activated at or after opt-out, or with unknown activation.
    FutureExperimentsOnly,
}

impl From<ExperimentationOptOutMode> for ffe::ExperimentationOptOutMode {
    fn from(mode: ExperimentationOptOutMode) -> Self {
        match mode {
            ExperimentationOptOutMode::Disabled => Self::Disabled,
            ExperimentationOptOutMode::Immediate => Self::Immediate,
            ExperimentationOptOutMode::FutureExperimentsOnly => Self::FutureExperimentsOnly,
        }
    }
}

/// Evaluate a flag with optional subject experimentation exclusion.
///
/// # Ownership
/// The caller must free the returned handle with `ddog_ffe_assignment_drop`.
///
/// # Safety
/// `config` and `context` must be valid handles. `flag_key` must be a valid
/// NUL-terminated string.
#[unsafe(no_mangle)]
#[must_use]
pub unsafe extern "C" fn ddog_ffe_get_assignment_with_options(
    config: Handle<Configuration>,
    flag_key: *const c_char,
    expected_type: ExpectedFlagType,
    context: Handle<EvaluationContext>,
    options: EvaluationOptions,
) -> Handle<ResolutionDetails> {
    let mode = if options.experimentation_opt_out_immediate {
        ExperimentationOptOutMode::Immediate
    } else {
        ExperimentationOptOutMode::Disabled
    };
    // SAFETY: this function has the same handle and string requirements.
    unsafe {
        ddog_ffe_get_assignment_with_opt_out_mode(config, flag_key, expected_type, context, mode)
    }
}

/// Evaluate a flag with SDK-selected experimentation opt-out behavior.
///
/// # Ownership
/// The caller must free the returned handle with `ddog_ffe_assignment_drop`.
///
/// # Safety
/// `config` and `context` must be valid handles. `flag_key` must be a valid
/// NUL-terminated string. `mode` must be a valid enum value.
#[unsafe(no_mangle)]
#[must_use]
pub unsafe extern "C" fn ddog_ffe_get_assignment_with_opt_out_mode(
    config: Handle<Configuration>,
    flag_key: *const c_char,
    expected_type: ExpectedFlagType,
    context: Handle<EvaluationContext>,
    mode: ExperimentationOptOutMode,
) -> Handle<ResolutionDetails> {
    catch_assignment_panic(|| {
        // SAFETY: the caller provides valid handles and a valid string.
        unsafe { get_assignment_with_mode(config, flag_key, expected_type, context, mode) }
    })
}

// Other FFI crates have private catch_panic! macros tied to their own error types.
// Keep this boundary's handle ownership and redacted error conversion together.
fn catch_assignment_panic(
    evaluate: impl FnOnce() -> Handle<ResolutionDetails>,
) -> Handle<ResolutionDetails> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(evaluate)).unwrap_or_else(|_| {
        Handle::new(
            EvaluationError::Internal(Str::from_static_str("feature flag evaluation failed"))
                .into(),
        )
    })
}

unsafe fn get_assignment_with_mode(
    config: Handle<Configuration>,
    flag_key: *const c_char,
    expected_type: ExpectedFlagType,
    context: Handle<EvaluationContext>,
    mode: ExperimentationOptOutMode,
) -> Handle<ResolutionDetails> {
    // SAFETY: the caller must ensure that configuration handle is valid.
    let config = unsafe { config.as_ref() };
    let environment = config.environment_identity();
    let with_environment = |result| {
        Handle::new(ResolutionDetails::new_with_environment(
            result,
            Some(environment.clone()),
        ))
    };

    if flag_key.is_null() {
        return with_environment(Err(EvaluationError::Internal(Str::from_static_str(
            "ddog_ffe_get_assignment: flag_key must not be NULL",
        ))));
    }

    // SAFETY: the caller must ensure that context handle is valid
    let context = unsafe { context.as_ref() };

    // SAFETY: we checked that flag_key is not NULL.
    let Ok(flag_key) = unsafe { CStr::from_ptr(flag_key) }.to_str() else {
        return with_environment(Err(EvaluationError::Internal(Str::from_static_str(
            "ddog_ffe_get_assignment: flag_key is not a valid UTF-8 string",
        ))));
    };

    // Catch here as well as in `catch_assignment_panic`, so that the error keeps its environment.
    let Ok(evaluation) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        config.eval_flag_with_trace(
            flag_key,
            context,
            expected_type.into(),
            now(),
            ffe::EvaluationOptions {
                experimentation_opt_out_mode: mode.into(),
            },
        )
    })) else {
        return with_environment(Err(EvaluationError::Internal(Str::from_static_str(
            "feature flag evaluation failed",
        ))));
    };

    let mut details = ResolutionDetails::new_with_environment(evaluation.result, Some(environment));
    details.dependencies = evaluation.evaluations;
    Handle::new(details)
}

/// Number of distinct prerequisite flags reached while evaluating this root, including transitive
/// prerequisites and those on rules that did not match; excludes the root. Indices follow
/// completion order. Always 0 for handles returned by `ddog_ffe_assignment_get_dependency_result`.
/// # Safety
/// `assignment` must be a live handle.
#[unsafe(no_mangle)]
// allow(ffi-panic-boundary): reads the length of an owned vector. Requires a live handle;
// `Handle::as_ref` can panic on a null handle.
pub unsafe extern "C" fn ddog_ffe_assignment_get_dependency_count(
    assignment: Handle<ResolutionDetails>,
) -> usize {
    // SAFETY: caller guarantees a live handle.
    unsafe { assignment.as_ref() }.dependencies.len()
}

/// Prerequisite key, borrowed until the root assignment is freed; empty for an invalid index.
/// # Safety
/// `assignment` must be a live handle.
#[unsafe(no_mangle)]
// allow(ffi-panic-boundary): bounds-checked lookup and borrowing do not allocate. Requires a live
// handle; `Handle::as_ref` can panic on a null handle.
pub unsafe extern "C" fn ddog_ffe_assignment_get_dependency_key(
    assignment: Handle<ResolutionDetails>,
    index: usize,
) -> BorrowedStr {
    // SAFETY: caller guarantees a live handle.
    match unsafe { assignment.as_ref() }.dependencies.get(index) {
        // SAFETY: caller retains the root assignment throughout the borrow.
        Some(record) => unsafe { BorrowedStr::borrow_from_str(&record.flag_key) },
        None => BorrowedStr::empty(),
    }
}

/// Whether this prerequisite contributed to the root's successful assignment.
/// Returns false for an invalid index.
/// This does not override the prerequisite's `do_log` or SDK consent and deduplication.
/// # Safety
/// `assignment` must be a live handle.
#[unsafe(no_mangle)]
// allow(ffi-panic-boundary): bounds-checked lookup of a boolean does not allocate. Requires a live
// handle; `Handle::as_ref` can panic on a null handle.
pub unsafe extern "C" fn ddog_ffe_assignment_get_dependency_exposure_eligible(
    assignment: Handle<ResolutionDetails>,
    index: usize,
) -> bool {
    // SAFETY: caller guarantees a live handle.
    unsafe { assignment.as_ref() }
        .dependencies
        .get(index)
        .is_some_and(|record| record.exposure_eligible)
}

/// Copies a prerequisite result into an independently owned handle, including errors.
/// Free it with `ddog_ffe_assignment_drop`. Invalid indices return a General error.
/// # Safety
/// `assignment` must be a live handle.
#[unsafe(no_mangle)]
#[must_use]
pub unsafe extern "C" fn ddog_ffe_assignment_get_dependency_result(
    assignment: Handle<ResolutionDetails>,
    index: usize,
) -> Handle<ResolutionDetails> {
    catch_assignment_panic(|| {
        // SAFETY: caller guarantees a live handle.
        let root = unsafe { assignment.as_ref() };
        let result = root
            .dependencies
            .get(index)
            .map(|record| record.result.clone())
            .unwrap_or_else(|| {
                Err(EvaluationError::Internal(Str::from_static_str(
                    "invalid prerequisite index",
                )))
            });
        Handle::new(ResolutionDetails::new_with_environment(
            result,
            root.environment.clone(),
        ))
    })
}

#[repr(C)]
pub enum VariantValue {
    /// Evaluation did not produce any value.
    None,
    String(BorrowedStr),
    Integer(i64),
    Float(f64),
    Boolean(bool),
    Object(BorrowedStr),
}

/// Value of a feature attached to the selected split.
#[repr(C)]
pub enum FeatureValue {
    /// The string is not NUL-terminated; see `BorrowedStr`.
    String(BorrowedStr),
    Float(f64),
    Boolean(bool),
}

/// A borrowed array of `BorrowedStr`. `elements` is NULL when `count` is `0`.
#[repr(C)]
pub struct BorrowedStrArray {
    pub elements: *const BorrowedStr,
    pub count: usize,
}

/// A feature attached to the selected split.
#[repr(C)]
pub struct Feature {
    pub key: BorrowedStr,
    pub value: FeatureValue,
    pub destinations: BorrowedStrArray,
}

/// A borrowed array of `Feature`. `elements` is NULL when `count` is `0`.
#[repr(C)]
pub struct FeatureArray {
    pub elements: *const Feature,
    pub count: usize,
}

/// A string that has been borrowed. Beware that it is NOT nul-terminated!
///
/// # Ownership
///
/// This string is non-owning. You must not free `ptr`.
///
/// # Safety
///
/// - The string is not NUL-terminated, it can only be used with API that accept the len as an
///   additional parameter.
/// - The value must not be used after the value it borrowed from has been moved, modified, or
///   freed.
#[repr(C)]
pub struct BorrowedStr {
    /// May be NULL if `len` is `0`.
    pub ptr: *const u8,
    pub len: usize,
}
impl BorrowedStr {
    #[inline]
    pub(crate) unsafe fn as_bytes(&self) -> &[u8] {
        // SAFETY: the caller must ensure that ptr and len are valid.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

#[repr(C)]
pub struct KeyValue<K, V> {
    pub key: K,
    pub value: V,
}
#[repr(C)]
pub struct ArrayMap<K, V> {
    pub elements: *const KeyValue<K, V>,
    pub count: usize,
}
impl<K, V> ArrayMap<K, V> {
    /// # Safety
    /// - The returned value must not outlive `slice`.
    unsafe fn borrow_from_slice(slice: &[KeyValue<K, V>]) -> ArrayMap<K, V> {
        ArrayMap {
            elements: slice.as_ptr(),
            count: slice.len(),
        }
    }
}

impl BorrowedStr {
    /// Borrow string from `s`.
    ///
    /// # Safety
    ///
    /// - The returned value must non outlive `s`.
    /// - `s` must not be modified while `BorrowedStr` is alive.
    #[inline]
    pub(crate) unsafe fn borrow_from_str(s: &str) -> BorrowedStr {
        BorrowedStr {
            ptr: s.as_ptr(),
            len: s.len(),
        }
    }

    /// Borrow string from `s`.
    #[inline]
    fn borrow_static(s: &'static str) -> BorrowedStr {
        // SAFETY: static string outlives any scope, so borrowing from it is safe.
        unsafe { BorrowedStr::borrow_from_str(s) }
    }

    #[inline]
    pub(crate) const fn empty() -> BorrowedStr {
        BorrowedStr {
            ptr: std::ptr::null(),
            len: 0,
        }
    }
}

/// Get value produced by evaluation.
///
/// # Ownership
///
/// The returned `VariantValue` borrows from `assignment`. It must not be used after `assignment` is
/// freed.
///
/// # Safety
/// `assignment` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_ffe_assignment_get_value(
    assignment: Handle<ResolutionDetails>,
) -> VariantValue {
    // SAFETY: the caller must ensure that assignment is valid.
    match unsafe { assignment.as_ref() }.as_ref() {
        Ok(assignment) => match &assignment.value {
            AssignmentValue::String(s) => {
                // SAFETY: caller is required to not use return value after freeing
                // `assignment`.
                VariantValue::String(unsafe { BorrowedStr::borrow_from_str(s.as_str()) })
            }
            AssignmentValue::Integer(v) => VariantValue::Integer(*v),
            AssignmentValue::Float(v) => VariantValue::Float(*v),
            AssignmentValue::Boolean(v) => VariantValue::Boolean(*v),
            AssignmentValue::Json { value: _, raw } => {
                // SAFETY: caller is required to not use return value after freeing
                // `assignment`.
                VariantValue::Object(unsafe { BorrowedStr::borrow_from_str(raw.get()) })
            }
        },
        _ => VariantValue::None,
    }
}

/// Get variant key produced by evaluation. Returns `NULL` if evaluation did not produce any value.
///
/// # Ownership
///
/// The returned string borrows from `assignment`. It must not be used after `assignment` is
/// freed.
///
/// # Safety
/// `assignment` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_ffe_assignment_get_variant(
    assignment: Handle<ResolutionDetails>,
) -> BorrowedStr {
    // SAFETY: the caller must ensure that assignment is valid.
    match unsafe { assignment.as_ref() }.as_ref() {
        Ok(assignment) =>
        // SAFETY: caller is required to not use return value after freeing `assignment`.
        unsafe { BorrowedStr::borrow_from_str(&assignment.variation_key) },
        _ => BorrowedStr::empty(),
    }
}

/// Get allocation key produced by evaluation. Returns `NULL` if evaluation did not produce any
/// value.
///
/// # Ownership
///
/// The returned string borrows from `assignment`. It must not be used after `assignment` is
/// freed.
///
/// # Safety
/// `assignment` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_ffe_assignment_get_allocation_key(
    assignment: Handle<ResolutionDetails>,
) -> BorrowedStr {
    // SAFETY: the caller must ensure that assignment is valid.
    match unsafe { assignment.as_ref() }.as_ref() {
        // SAFETY: caller is required to not use return value after freeing
        // `assignment`.
        Ok(assignment) => unsafe {
            BorrowedStr::borrow_from_str(assignment.allocation_key.as_str())
        },
        _ => BorrowedStr::empty(),
    }
}

/// # Safety
/// `assignment` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_ffe_assignment_get_reason(
    assignment: Handle<ResolutionDetails>,
) -> Reason {
    // SAFETY: the caller must ensure that assignment is valid
    Reason::from(unsafe { assignment.as_ref() })
}
impl From<&ResolutionDetails> for Reason {
    fn from(value: &ResolutionDetails) -> Self {
        match value.as_ref() {
            Ok(assignment) => assignment.reason.into(),
            Err(EvaluationError::FlagDisabled) => Reason::Disabled,
            Err(EvaluationError::DefaultAllocationNull) => Reason::Default,
            Err(_) => Reason::Error,
        }
    }
}
impl From<AssignmentReason> for Reason {
    fn from(value: AssignmentReason) -> Self {
        match value {
            AssignmentReason::TargetingMatch => Reason::TargetingMatch,
            AssignmentReason::Split => Reason::Split,
            AssignmentReason::Default => Reason::Default,
            AssignmentReason::Static => Reason::Static,
            AssignmentReason::Unknown => Reason::Unknown,
            // AssignmentReason is non-exhaustive; report future reasons as unknown.
            _ => Reason::Unknown,
        }
    }
}

/// # Safety
/// `assignment` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_ffe_assignment_get_error_code(
    assignment: Handle<ResolutionDetails>,
) -> ErrorCode {
    // SAFETY: the caller must ensure that assignment is valid
    ErrorCode::from(unsafe { assignment.as_ref() })
}
impl From<&ResolutionDetails> for ErrorCode {
    fn from(value: &ResolutionDetails) -> Self {
        match value.as_ref() {
            Ok(_) => ErrorCode::Ok,
            Err(err) => ErrorCode::from(err),
        }
    }
}
impl From<&EvaluationError> for ErrorCode {
    fn from(value: &EvaluationError) -> Self {
        match value {
            EvaluationError::TypeMismatch { .. } => ErrorCode::TypeMismatch,
            EvaluationError::TargetingKeyMissing => ErrorCode::TargetingKeyMissing,
            EvaluationError::InvalidContext => ErrorCode::InvalidContext,
            EvaluationError::ConfigurationParseError => ErrorCode::ParseError,
            EvaluationError::FlagConfigurationInvalid => ErrorCode::ParseError,
            EvaluationError::ConfigurationMissing => ErrorCode::ProviderNotReady,
            EvaluationError::FlagUnrecognizedOrDisabled => ErrorCode::FlagNotFound,
            EvaluationError::FlagDisabled => ErrorCode::Ok,
            EvaluationError::DefaultAllocationNull => ErrorCode::Ok,
            EvaluationError::Internal(_) => ErrorCode::General,
            _ => ErrorCode::General,
        }
    }
}

/// # Safety
/// `assignment` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_ffe_assignment_get_error_message(
    assignment: Handle<ResolutionDetails>,
) -> BorrowedStr {
    // SAFETY: the caller must ensure that assignment is valid
    let assignment = unsafe { assignment.as_ref() };
    match assignment.error_message.as_ref() {
        // SAFETY: the caller must not use returned value after assignment is freed.
        Some(s) => unsafe { BorrowedStr::borrow_from_str(s.as_str()) },
        None => BorrowedStr::empty(),
    }
}

/// Get the serial_id produced by evaluation.
///
/// Returns `None` if the assignment has no serial_id or evaluation did not produce any value.
///
/// # Safety
/// `assignment` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_ffe_assignment_get_serial_id(
    assignment: Handle<ResolutionDetails>,
) -> libdd_types_ffi::Option<i32> {
    // SAFETY: the caller must ensure that assignment handle is valid.
    match unsafe { assignment.as_ref() }.as_ref() {
        Ok(a) => a.serial_id.into(),
        Err(_) => libdd_types_ffi::Option::None,
    }
}

/// # Safety
/// `assignment` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_ffe_assignment_get_do_log(
    assignment: Handle<ResolutionDetails>,
) -> bool {
    // SAFETY: the caller must ensure that assignment handle is valid.
    match unsafe { assignment.as_ref() }.as_ref() {
        Ok(a) => a.do_log,
        Err(_) => false,
    }
}

/// # Safety
/// `assignment` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_ffe_assignnment_get_flag_metadata(
    assignment: Handle<ResolutionDetails>,
) -> ArrayMap<BorrowedStr, BorrowedStr> {
    // SAFETY: the caller must ensure that assignment is valid
    let a = unsafe { assignment.as_ref() };
    // SAFETY: the caller must ensure that returned value is not used after `assignment` is freed.
    unsafe { ArrayMap::borrow_from_slice(&a.flag_metadata) }
}

/// Get the features attached to the selected split.
///
/// Entries with unsupported value types, empty keys or no non-empty destinations are absent
/// from the array. On a repeated key only the first valid feature is present. Destinations pass
/// through unfiltered; the caller decides what to do with unknown values.
///
/// # Ownership
///
/// The returned array borrows from `assignment`. It must not be used after `assignment` is
/// freed.
///
/// # Safety
/// `assignment` must be a valid handle.
// allow(ffi-panic-boundary): only reads a pointer and a length from the handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_ffe_assignment_get_features(
    assignment: Handle<ResolutionDetails>,
) -> FeatureArray {
    // SAFETY: the caller must ensure that assignment is valid
    let a = unsafe { assignment.as_ref() };
    if a.features.is_empty() {
        FeatureArray {
            elements: std::ptr::null(),
            count: 0,
        }
    } else {
        // SAFETY: the caller must not use returned value after `assignment` is freed.
        FeatureArray {
            elements: a.features.as_ptr(),
            count: a.features.len(),
        }
    }
}

/// Frees an Assignment handle.
///
/// # Safety
/// - `assignment` must be a valid Assignment handle
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_ffe_assignment_drop(assignment: *mut Handle<ResolutionDetails>) {
    // SAFETY: the caller must ensure that assignment is valid
    unsafe { Handle::free(assignment) }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, sync::Arc};

    use super::*;
    use libdd_ffe::rules_based::{AssignmentReason, Feature as FfeFeature};

    #[test]
    fn unknown_assignment_reason_is_preserved_by_ffi() {
        assert!(matches!(
            Reason::from(AssignmentReason::Unknown),
            Reason::Unknown
        ));
    }

    fn assignment_with_features(features: Vec<FfeFeature>) -> ResolutionDetails {
        ResolutionDetails::from(Assignment {
            value: AssignmentValue::String(Str::from("on")),
            variation_key: Str::from("on"),
            allocation_key: Str::from("static"),
            reason: AssignmentReason::Static,
            serial_id: Some(7),
            do_log: true,
            features: (!features.is_empty()).then(|| features.into()),
        })
    }

    fn ffe_feature(
        key: &str,
        value: libdd_ffe::rules_based::FeatureValue,
        destinations: &[&str],
    ) -> FfeFeature {
        FfeFeature {
            key: Str::from(key),
            value,
            destinations: destinations.iter().map(|d| Str::from(*d)).collect(),
        }
    }

    fn borrowed(s: &BorrowedStr) -> &str {
        // SAFETY: test-only view over a BorrowedStr constructed from a valid &str.
        std::str::from_utf8(unsafe { s.as_bytes() }).unwrap()
    }

    #[test]
    fn prerequisite_handles_preserve_errors_eligibility_and_ownership() {
        let json = br#"{
          "createdAt":"2026-01-01T00:00:00Z","environment":{"name":"test"},
          "flags":{
            "parent":{"key":"parent","enabled":true,"variationType":"BOOLEAN",
              "variations":{"on":{"key":"on","value":true}},
              "allocations":[{"key":"parent-allocation","doLog":true,"splits":[{"variationKey":"on","shards":[]}]}]},
            "root":{"key":"root","enabled":true,"variationType":"BOOLEAN",
              "variations":{"on":{"key":"on","value":true}},
              "allocations":[{"key":"root-allocation","rules":[{"conditions":[
                {"flagEvaluation":{"key":"parent"},"operator":"ONE_OF","value":["on"]},
                {"flagEvaluation":{"key":"parent"},"operator":"ONE_OF","value":["on"]}
              ]}],"splits":[{"variationKey":"on","shards":[]}]}]}
          }}"#;
        for prerequisite in ["parent", "missing", "disabled", "unassigned"] {
            let wire = String::from_utf8(json.to_vec()).unwrap().replace(
                "\"flagEvaluation\":{\"key\":\"parent\"}",
                &format!("\"flagEvaluation\":{{\"key\":\"{prerequisite}\"}}"),
            );
            let wire = match prerequisite {
                "disabled" | "unassigned" => {
                    wire.replace("\"parent\"", &format!("\"{prerequisite}\""))
                }
                _ => wire,
            };
            let wire = match prerequisite {
                "disabled" => wire.replacen("\"enabled\":true", "\"enabled\":false", 1),
                "unassigned" => wire.replace("\"key\":\"parent-allocation\",", "\"key\":\"parent-allocation\",\"rules\":[{\"conditions\":[{\"attribute\":\"country\",\"operator\":\"ONE_OF\",\"value\":[\"US\"]}]}],"),
                _ => wire,
            };
            let config = Configuration::from_server_response(
                ffe::UniversalFlagConfig::from_json(wire.into_bytes()).unwrap(),
            );
            let context = EvaluationContext::new(Some("subject".into()), Default::default());
            let trace = config.eval_flag_with_trace(
                "root",
                &context,
                ffe::ExpectedFlagType::Boolean,
                now(),
                Default::default(),
            );
            let mut details = ResolutionDetails::new(trace.result);
            details.dependencies = trace.evaluations;
            let mut root = Handle::new(details);
            // SAFETY: the handle copies are borrowed only until root is freed below.
            let count_handle = unsafe { std::ptr::read(&root) };
            assert_eq!(
                // SAFETY: count_handle borrows the live root.
                unsafe { ddog_ffe_assignment_get_dependency_count(count_handle) },
                1
            );
            // SAFETY: this copy borrows the live root.
            let key_handle = unsafe { std::ptr::read(&root) };
            // SAFETY: key_handle remains valid throughout this call.
            let key = unsafe { ddog_ffe_assignment_get_dependency_key(key_handle, 0) };
            assert_eq!(
                // SAFETY: the key is borrowed from the live root.
                unsafe { std::slice::from_raw_parts(key.ptr, key.len) },
                prerequisite.as_bytes()
            );
            // SAFETY: this copy borrows the live root.
            let eligibility_handle = unsafe { std::ptr::read(&root) };
            assert_eq!(
                // SAFETY: eligibility_handle remains valid throughout this call.
                unsafe {
                    ddog_ffe_assignment_get_dependency_exposure_eligible(eligibility_handle, 0)
                },
                prerequisite == "parent"
            );
            // SAFETY: this copy borrows the live root.
            let result_handle = unsafe { std::ptr::read(&root) };
            // SAFETY: result_handle is live; the returned copy owns its result independently.
            let mut dependency =
                unsafe { ddog_ffe_assignment_get_dependency_result(result_handle, 0) };
            // SAFETY: all root borrows ended.
            unsafe { ddog_ffe_assignment_drop(&mut root) };
            // SAFETY: the child owns its result and survives the root's destruction.
            let error_handle = unsafe { std::ptr::read(&dependency) };
            assert_eq!(
                // SAFETY: error_handle borrows the live child.
                unsafe { ddog_ffe_assignment_get_error_code(error_handle) },
                if prerequisite == "missing" {
                    ErrorCode::FlagNotFound
                } else {
                    ErrorCode::Ok
                }
            );
            if prerequisite == "parent" {
                // SAFETY: this copy borrows the live child.
                let allocation_handle = unsafe { std::ptr::read(&dependency) };
                // SAFETY: allocation_handle remains valid throughout the call.
                let allocation =
                    unsafe { ddog_ffe_assignment_get_allocation_key(allocation_handle) };
                assert_eq!(
                    // SAFETY: allocation borrows the still-live child.
                    unsafe { std::slice::from_raw_parts(allocation.ptr, allocation.len) },
                    b"parent-allocation"
                );
            }
            // SAFETY: all child borrows ended; free its owned copy once.
            unsafe { ddog_ffe_assignment_drop(&mut dependency) };
        }
    }

    #[test]
    fn entry_point_exposes_ordered_prerequisites_and_selected_path_eligibility() {
        // root's first allocation reads `a` and is rejected; the second reads `b`, which reads `c`.
        let json = br#"{"createdAt":"2026-01-01T00:00:00Z","environment":{"id":"env-1","name":"test"},"flags":{
          "root":{"key":"root","enabled":true,"variationType":"BOOLEAN",
            "variations":{"on":{"key":"on","value":true},"off":{"key":"off","value":false}},
            "allocations":[
              {"key":"rejected","doLog":true,"rules":[{"conditions":[{"flagEvaluation":{"key":"a"},"operator":"ONE_OF","value":["off"]}]}],"splits":[{"variationKey":"off","shards":[]}]},
              {"key":"selected","doLog":true,"rules":[{"conditions":[{"flagEvaluation":{"key":"b"},"operator":"ONE_OF","value":["on"]}]}],"splits":[{"variationKey":"on","shards":[]}]}]},
          "a":{"key":"a","enabled":true,"variationType":"BOOLEAN","variations":{"on":{"key":"on","value":true}},
            "allocations":[{"key":"a-allocation","doLog":true,"splits":[{"variationKey":"on","shards":[]}]}]},
          "b":{"key":"b","enabled":true,"variationType":"BOOLEAN","variations":{"on":{"key":"on","value":true}},
            "allocations":[{"key":"b-allocation","doLog":true,"rules":[{"conditions":[{"flagEvaluation":{"key":"c"},"operator":"ONE_OF","value":["on"]}]}],"splits":[{"variationKey":"on","shards":[]}]}]},
          "c":{"key":"c","enabled":true,"variationType":"BOOLEAN","variations":{"on":{"key":"on","value":true}},
            "allocations":[{"key":"c-allocation","doLog":true,"splits":[{"variationKey":"on","shards":[]}]}]}}}"#;
        let mut config = Handle::new(Configuration::from_server_response(
            ffe::UniversalFlagConfig::from_json(json.to_vec()).unwrap(),
        ));
        let mut context = Handle::new(EvaluationContext::new(
            Some("subject".into()),
            Default::default(),
        ));
        // SAFETY: the copy borrows config, which is freed below.
        let config_copy = unsafe { std::ptr::read(&config) };
        // SAFETY: the copy borrows context, which is freed below.
        let context_copy = unsafe { std::ptr::read(&context) };
        // SAFETY: both handles are live and the key is NUL-terminated.
        let mut root = unsafe {
            ddog_ffe_get_assignment(
                config_copy,
                c"root".as_ptr(),
                ExpectedFlagType::Boolean,
                context_copy,
            )
        };
        // SAFETY: each copy borrows root, which stays live until it is freed below.
        let r = || unsafe { std::ptr::read(&root) };
        assert_eq!(
            // SAFETY: root is live.
            unsafe { ddog_ffe_assignment_get_error_code(r()) },
            ErrorCode::Ok
        );
        let environment = [
            ("__dd_environment_id", "env-1"),
            ("__dd_environment_name", "test"),
        ];
        let has_environment = |details: &ResolutionDetails| {
            let metadata = metadata(details);
            environment
                .iter()
                .all(|(key, value)| metadata.get(key) == Some(value))
        };
        let root_copy = r();
        // SAFETY: root is live.
        assert!(has_environment(unsafe { root_copy.as_ref() }));
        // SAFETY: root is live.
        assert_eq!(unsafe { ddog_ffe_assignment_get_dependency_count(r()) }, 3);
        for (index, (key, eligible)) in [("a", false), ("c", true), ("b", true)]
            .into_iter()
            .enumerate()
        {
            // SAFETY: root is live, so the key borrow is valid for this iteration.
            let actual = unsafe { ddog_ffe_assignment_get_dependency_key(r(), index) };
            // SAFETY: actual borrows from the live root.
            assert_eq!(unsafe { actual.as_bytes() }, key.as_bytes());
            assert_eq!(
                // SAFETY: root is live.
                unsafe { ddog_ffe_assignment_get_dependency_exposure_eligible(r(), index) },
                eligible
            );
            // SAFETY: root is live; the child is freed below.
            let mut child = unsafe { ddog_ffe_assignment_get_dependency_result(r(), index) };
            // SAFETY: the copy borrows the live child.
            let child_count_copy = unsafe { std::ptr::read(&child) };
            assert_eq!(
                // SAFETY: child is live; child results do not retain prerequisite observations.
                unsafe { ddog_ffe_assignment_get_dependency_count(child_count_copy) },
                0
            );
            // SAFETY: the copy borrows the live child.
            let child_copy = unsafe { std::ptr::read(&child) };
            // SAFETY: child is live.
            let allocation = unsafe { ddog_ffe_assignment_get_allocation_key(child_copy) };
            assert_eq!(
                // SAFETY: allocation borrows from the live child.
                unsafe { allocation.as_bytes() },
                format!("{key}-allocation").as_bytes()
            );
            // SAFETY: child is live.
            assert!(has_environment(unsafe { child.as_ref() }));
            // SAFETY: child is freed once.
            unsafe { ddog_ffe_assignment_drop(&mut child) };
        }
        assert_eq!(
            // SAFETY: root is live.
            unsafe { ddog_ffe_assignment_get_dependency_key(r(), 3) }.len,
            0
        );
        // SAFETY: root is live.
        assert!(!unsafe { ddog_ffe_assignment_get_dependency_exposure_eligible(r(), 3) });
        // SAFETY: root is live; the invalid-index child is freed below.
        let mut invalid = unsafe { ddog_ffe_assignment_get_dependency_result(r(), 3) };
        // SAFETY: invalid is live.
        let details = unsafe { invalid.as_ref() };
        assert_eq!(ErrorCode::from(details), ErrorCode::General);
        assert_eq!(
            details.error_message.as_deref(),
            Some("internal error: invalid prerequisite index")
        );
        assert!(has_environment(details));
        // SAFETY: invalid is freed exactly once.
        unsafe { ddog_ffe_assignment_drop(&mut invalid) };
        // SAFETY: all root borrows ended; root is freed exactly once.
        unsafe { ddog_ffe_assignment_drop(&mut root) };
        // SAFETY: config is freed exactly once after the evaluation.
        unsafe { crate::configuration::ddog_ffe_configuration_drop(&mut config) };
        // SAFETY: context is freed exactly once after the evaluation.
        unsafe { crate::evaluation_context::ddog_ffe_evaluation_context_drop(&mut context) };
    }

    #[test]
    fn evaluation_panic_returns_owned_redacted_error() {
        let mut result = catch_assignment_panic(|| panic!("private context value"));
        // SAFETY: the returned handle is live until it is freed below.
        let details = unsafe { result.as_ref() };
        assert_eq!(ErrorCode::from(details), ErrorCode::General);
        assert_eq!(
            details.error_message.as_deref(),
            Some("internal error: feature flag evaluation failed")
        );
        assert!(details.flag_metadata.is_empty());
        // SAFETY: all borrows ended; free the owned result once.
        unsafe { ddog_ffe_assignment_drop(&mut result) };
    }

    #[test]
    fn entry_point_errors_keep_environment_identity() {
        for (environment, expected_id) in [
            (r#"{"id":"env-1","name":"test"}"#, "env-1"),
            (r#"{"name":"test"}"#, ""),
        ] {
            let json = format!(
                r#"{{"createdAt":"2026-01-01T00:00:00Z","environment":{environment},"flags":{{
                    "flag":{{"key":"flag","enabled":true,"variationType":"BOOLEAN",
                        "variations":{{"on":{{"key":"on","value":true}}}},
                        "allocations":[{{"key":"allocation","doLog":true,"splits":[{{"variationKey":"on","shards":[]}}]}}]}}}}}}"#
            );
            let mut config = Handle::new(Configuration::from_server_response(
                ffe::UniversalFlagConfig::from_json(json.into_bytes()).unwrap(),
            ));
            let mut context = Handle::new(EvaluationContext::new(
                Some("subject".into()),
                Default::default(),
            ));
            // Early errors (NULL and non-UTF-8 keys) and evaluation errors (unknown flag, type
            // mismatch) all keep the configuration's identity.
            for (key, expected_type) in [
                (std::ptr::null(), ExpectedFlagType::Boolean),
                (c"\xff".as_ptr(), ExpectedFlagType::Boolean),
                (c"unknown".as_ptr(), ExpectedFlagType::Boolean),
                (c"flag".as_ptr(), ExpectedFlagType::String),
            ] {
                // SAFETY: the copy borrows config, which is freed below.
                let config_copy = unsafe { std::ptr::read(&config) };
                // SAFETY: the copy borrows context, which is freed below.
                let context_copy = unsafe { std::ptr::read(&context) };
                // SAFETY: both handles are live; the key is NULL or NUL-terminated.
                let mut result = unsafe {
                    ddog_ffe_get_assignment(config_copy, key, expected_type, context_copy)
                };
                // SAFETY: result is live until it is freed below.
                let details = unsafe { result.as_ref() };
                assert!(details.as_ref().is_err());
                assert_eq!(
                    metadata(details),
                    HashMap::from([
                        ("__dd_environment_id", expected_id),
                        ("__dd_environment_name", "test"),
                    ])
                );
                // SAFETY: all borrows ended; result is freed exactly once.
                unsafe { ddog_ffe_assignment_drop(&mut result) };
            }
            // SAFETY: all evaluations completed; each handle is freed exactly once.
            unsafe { Handle::free(&mut context) };
            // SAFETY: as above.
            unsafe { Handle::free(&mut config) };
        }
    }

    fn metadata(details: &ResolutionDetails) -> HashMap<&str, &str> {
        details
            .flag_metadata
            .iter()
            .map(|entry| (borrowed(&entry.key), borrowed(&entry.value)))
            .collect()
    }

    #[test]
    fn evaluation_metadata_snapshots_environment_on_success_and_error() {
        let identity = Some((
            Some(Str::from("11111111-1111-4111-8111-111111111111")),
            Str::from("Production"),
        ));
        let assignment = Assignment {
            value: AssignmentValue::String(Str::from("on")),
            variation_key: Str::from("on"),
            allocation_key: Str::from("allocation"),
            reason: AssignmentReason::Static,
            serial_id: None,
            do_log: true,
            features: None,
        };
        let success = ResolutionDetails::new_with_environment(Ok(assignment), identity.clone());
        assert_eq!(
            metadata(&success),
            HashMap::from([
                ("__dd_allocation_key", "allocation"),
                (
                    "__dd_environment_id",
                    "11111111-1111-4111-8111-111111111111",
                ),
                ("__dd_environment_name", "Production"),
            ])
        );

        let error = ResolutionDetails::new_with_environment(
            Err(EvaluationError::ConfigurationMissing),
            identity,
        );
        assert_eq!(
            metadata(&error),
            HashMap::from([
                (
                    "__dd_environment_id",
                    "11111111-1111-4111-8111-111111111111",
                ),
                ("__dd_environment_name", "Production"),
            ])
        );
    }

    #[test]
    fn opt_out_modes_cross_the_ffi_boundary() {
        let wire = ffe::UniversalFlagConfig::from_json(
            br#"{
                "createdAt":"2026-10-19T00:00:00Z", "environment":{"name":"test"},
                "flags":{"feature":{
                    "key":"feature", "enabled":true, "variationType":"BOOLEAN",
                    "variations":{"on":{"key":"on","value":true},"off":{"key":"off","value":false}},
                    "allocations":[
                        {"key":"experiment","doLog":true,"randomizationActivatedAt":"2026-10-19T12:00:00Z",
                         "splits":[{"variationKey":"on","shards":[]}]},
                        {"key":"ordinary","doLog":false,"splits":[{"variationKey":"off","shards":[]}]}
                    ]
                }}
            }"#.to_vec(),
        )
        .unwrap();
        let mut config = Handle::new(Configuration::from_server_response(wire));
        for (cutoff, future_excluded) in [
            ("2026-10-19T11:59:59.999999999Z", true),
            ("2026-10-19T12:00:00Z", true),
            ("2026-10-19T12:00:00.000000001Z", false),
        ] {
            let mut context = Handle::new(EvaluationContext::new(
                Some("subject".into()),
                Arc::new(HashMap::from([(
                    "dd_experimentation_opt_out_at".into(),
                    ffe::Attribute::from(cutoff),
                )])),
            ));
            for (mode, excluded) in [
                (ExperimentationOptOutMode::Disabled, false),
                (ExperimentationOptOutMode::Immediate, true),
                (
                    ExperimentationOptOutMode::FutureExperimentsOnly,
                    future_excluded,
                ),
            ] {
                // SAFETY: handles have no Drop. Copies borrow live resources, as C callers do.
                // Each original handle is freed exactly once after its last use.
                let config_copy = unsafe { std::ptr::read(&config) };
                // SAFETY: the context stays live throughout this evaluation.
                let context_copy = unsafe { std::ptr::read(&context) };
                // SAFETY: both handles are live and the flag key is a static C string.
                let mut result = unsafe {
                    ddog_ffe_get_assignment_with_opt_out_mode(
                        config_copy,
                        c"feature".as_ptr(),
                        ExpectedFlagType::Boolean,
                        context_copy,
                        mode,
                    )
                };
                // SAFETY: the returned handle is live until the drop below.
                let details = unsafe { result.as_ref() };
                assert_eq!(ErrorCode::from(details), ErrorCode::Ok);
                let assignment = details.as_ref().as_ref().unwrap();
                assert_eq!(assignment.do_log, !excluded);
                assert_eq!(
                    assignment.allocation_key.as_str(),
                    if excluded { "ordinary" } else { "experiment" }
                );
                // SAFETY: the result is no longer borrowed and is freed once.
                unsafe { ddog_ffe_assignment_drop(&mut result) };
            }
            // SAFETY: these copies borrow the live resources; only the originals are freed.
            let config_copy = unsafe { std::ptr::read(&config) };
            // SAFETY: the context stays live through the existing boolean interface call.
            let context_copy = unsafe { std::ptr::read(&context) };
            // SAFETY: both handles are live and the flag key is a static C string.
            let mut result = unsafe {
                ddog_ffe_get_assignment_with_options(
                    config_copy,
                    c"feature".as_ptr(),
                    ExpectedFlagType::Boolean,
                    context_copy,
                    EvaluationOptions {
                        experimentation_opt_out_immediate: true,
                    },
                )
            };
            // SAFETY: the result stays live until the drop below.
            let details = unsafe { result.as_ref() };
            assert_eq!(ErrorCode::from(details), ErrorCode::Ok);
            assert!(!details.as_ref().as_ref().unwrap().do_log);
            // SAFETY: all result borrows ended; free each handle exactly once.
            unsafe { ddog_ffe_assignment_drop(&mut result) };
            // SAFETY: all calls using the context completed.
            unsafe { Handle::free(&mut context) };
        }
        // SAFETY: all calls completed and the configuration handle is still live.
        unsafe { Handle::free(&mut config) };
    }

    #[test]
    fn rejected_flag_is_exposed_as_parse_error() {
        let details = ResolutionDetails::from(EvaluationError::FlagConfigurationInvalid);

        assert!(matches!(Reason::from(&details), Reason::Error));
        assert_eq!(ErrorCode::from(&details), ErrorCode::ParseError);
    }

    #[test]
    fn invalid_opt_out_is_exposed_as_invalid_context() {
        let details = ResolutionDetails::from(EvaluationError::InvalidContext);
        assert!(matches!(Reason::from(&details), Reason::Error));
        assert_eq!(ErrorCode::from(&details), ErrorCode::InvalidContext);
    }

    #[test]
    fn features_are_borrowed_from_the_assignment() {
        let details = assignment_with_features(vec![
            ffe_feature(
                "holdout.key",
                libdd_ffe::rules_based::FeatureValue::String(Str::from("abc")),
                &["HOOK"],
            ),
            ffe_feature(
                "holdout.fraction",
                libdd_ffe::rules_based::FeatureValue::Number(0.5),
                &["HOOK", "SOME_NEW_DESTINATION"],
            ),
            ffe_feature(
                "holdout.enabled",
                libdd_ffe::rules_based::FeatureValue::Boolean(false),
                &["EXPOSURE"],
            ),
        ]);

        assert_eq!(details.features.len(), 3);
        assert_eq!(borrowed(&details.features[0].key), "holdout.key");
        match &details.features[0].value {
            FeatureValue::String(s) => assert_eq!(borrowed(s), "abc"),
            _ => panic!("expected string"),
        }
        match &details.features[1].value {
            FeatureValue::Float(f) => assert_eq!(*f, 0.5),
            _ => panic!("expected float"),
        }
        match &details.features[2].value {
            FeatureValue::Boolean(b) => assert!(!*b),
            _ => panic!("expected boolean"),
        }

        for (feature, expected) in details.features.iter().zip([
            &["HOOK"][..],
            &["HOOK", "SOME_NEW_DESTINATION"][..],
            &["EXPOSURE"][..],
        ]) {
            // SAFETY: the pointer and count come from borrow_features over a live handle.
            let destinations = unsafe {
                std::slice::from_raw_parts(
                    feature.destinations.elements,
                    feature.destinations.count,
                )
            };
            assert_eq!(destinations.len(), expected.len());
            for (destination, expected) in destinations.iter().zip(expected) {
                assert_eq!(borrowed(destination), *expected);
            }
        }

        let expected_elements = details.features.as_ptr();
        let mut handle = Handle::new(details);
        // SAFETY: Handle is a plain pointer wrapper; a bitwise copy is sound.
        let handle_copy = unsafe { std::ptr::read(&handle) };
        // SAFETY: the handle is valid; it is freed below.
        let features = unsafe { ddog_ffe_assignment_get_features(handle_copy) };
        assert_eq!(features.count, 3);
        assert_eq!(features.elements, expected_elements);
        // SAFETY: elements points at `count` live features owned by the handle.
        let first = unsafe { &*features.elements };
        assert_eq!(borrowed(&first.key), "holdout.key");

        // SAFETY: freeing the test handle.
        unsafe { ddog_ffe_assignment_drop(&mut handle) };
    }

    #[test]
    fn assignment_without_features_exposes_an_empty_array() {
        let details = assignment_with_features(vec![]);

        assert!(details.features.is_empty());
        assert!(details.feature_destinations.is_empty());

        let mut handle = Handle::new(details);
        // SAFETY: Handle is a plain pointer wrapper; a bitwise copy is sound.
        let handle_copy = unsafe { std::ptr::read(&handle) };
        // SAFETY: the handle is valid; the original is freed below.
        let features = unsafe { ddog_ffe_assignment_get_features(handle_copy) };
        assert_eq!(features.count, 0);
        assert!(features.elements.is_null());

        // SAFETY: freeing the test handle.
        unsafe { ddog_ffe_assignment_drop(&mut handle) };
    }

    #[test]
    fn error_result_exposes_an_empty_array() {
        let mut handle = Handle::new(ResolutionDetails::from(
            EvaluationError::ConfigurationMissing,
        ));
        // SAFETY: Handle is a plain pointer wrapper; a bitwise copy is sound.
        let handle_copy = unsafe { std::ptr::read(&handle) };
        // SAFETY: the handle is valid; the original is freed below.
        let features = unsafe { ddog_ffe_assignment_get_features(handle_copy) };
        assert_eq!(features.count, 0);
        assert!(features.elements.is_null());

        // SAFETY: freeing the test handle.
        unsafe { ddog_ffe_assignment_drop(&mut handle) };
    }
}
