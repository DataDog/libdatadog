// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use libdd_types_ffi::CharSlice;
use std::borrow::Cow;
use std::collections::hash_map;
use std::mem::transmute;
// Alias to prevent cbindgen panic
use crate::data::{InvalidProbe, Probe};
use libdd_live_debugger::debugger_defs::{
    Capture as DebuggerCaptureAlias, Capture, Captures, DebuggerData, DebuggerPayload, Diagnostics,
    DiagnosticsError, Entry, Fields, ProbeMetadata, ProbeMetadataLocation, ProbeStatus, Snapshot,
    SnapshotEvaluationError, SnapshotStackFrame, Throwable, Value as DebuggerValueAlias,
};
use libdd_live_debugger::sender::generate_new_id;
use libdd_live_debugger::{
    add_excluded_name, add_redacted_name, add_redacted_type, is_redacted_name, is_redacted_type,
};
use libdd_types_ffi::slice::AsBytes;

#[repr(C)]
pub enum FieldType {
    STATIC,
    ARG,
    LOCAL,
}

#[repr(C)]
pub struct CaptureValue<'a> {
    pub r#type: CharSlice<'a>,
    pub value: CharSlice<'a>,
    pub fields: Option<Box<Fields<'a>>>,
    pub elements: Vec<DebuggerValue<'a>>,
    pub entries: Vec<Entry<'a>>,
    pub is_null: bool,
    pub truncated: bool,
    pub not_captured_reason: CharSlice<'a>,
    pub size: u64,
}

impl<'a> From<CaptureValue<'a>> for DebuggerValueAlias<'a> {
    fn from(val: CaptureValue<'a>) -> Self {
        DebuggerValueAlias {
            r#type: val.r#type.to_utf8_lossy(),
            value: if val.value.is_empty() {
                None
            } else {
                Some(val.value.to_utf8_lossy())
            },
            fields: if let Some(boxed) = val.fields {
                *boxed
            } else {
                Fields::default()
            },
            elements: unsafe {
                transmute::<Vec<DebuggerValue<'_>>, Vec<DebuggerValueAlias<'_>>>(val.elements)
            }, // SAFETY: is transparent
            entries: val.entries,
            is_null: val.is_null,
            truncated: val.truncated,
            not_captured_reason: if val.not_captured_reason.is_empty() {
                None
            } else {
                Some(val.not_captured_reason.to_utf8_lossy())
            },
            size: (val.size != 0).then_some(val.size),
        }
    }
}

/// cbindgen:no-export
#[repr(transparent)]
pub struct DebuggerValue<'a>(DebuggerValueAlias<'a>);
/// cbindgen:no-export
#[repr(transparent)]
pub struct DebuggerCapture<'a>(DebuggerCaptureAlias<'a>);

#[repr(C)]
pub struct ExceptionSnapshot<'a> {
    pub data: *mut DebuggerPayload<'a>,
    pub capture: *mut DebuggerCapture<'a>,
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_create_exception_snapshot<'a>(
    buffer: &mut Vec<DebuggerPayload<'a>>,
    service: CharSlice<'a>,
    language: CharSlice<'a>,
    id: CharSlice<'a>,
    exception_id: CharSlice<'a>,
    exception_hash: CharSlice<'a>,
    frame_index: u32,
    type_name: CharSlice<'a>,
    method_name: CharSlice<'a>,
    timestamp: u64,
) -> *mut DebuggerCapture<'a> {
    let snapshot = DebuggerPayload {
        service: service.to_utf8_lossy(),
        ddsource: Cow::Borrowed("dd_debugger"),
        timestamp,
        message: None,
        process_tags: None,
        debugger: DebuggerData::Snapshot(Snapshot {
            captures: Some(Captures {
                r#return: Some(Capture::default()),
                ..Default::default()
            }),
            probe: Some(ProbeMetadata {
                id: Default::default(),
                location: ProbeMetadataLocation {
                    method: if method_name.is_empty() {
                        None
                    } else {
                        Some(method_name.to_utf8_lossy())
                    },
                    r#type: if type_name.is_empty() {
                        None
                    } else {
                        Some(type_name.to_utf8_lossy())
                    },
                    ..Default::default()
                },
            }),
            language: language.to_utf8_lossy(),
            id: id.to_utf8_lossy(),
            exception_id: Some(exception_id.to_utf8_lossy()),
            exception_hash: Some(exception_hash.to_utf8_lossy()),
            frame_index: Some(frame_index),
            timestamp,
            ..Default::default()
        }),
    };
    buffer.push(snapshot);

    #[allow(clippy::unwrap_used)]
    let DebuggerData::Snapshot(ref mut snapshot) = buffer.last_mut().unwrap().debugger else {
        unreachable!();
    };

    #[allow(clippy::unwrap_used)]
    unsafe {
        transmute(
            snapshot
                .captures
                .as_mut()
                .unwrap()
                .r#return
                .as_mut()
                .unwrap(),
        )
    }
}

/// Returns a mutable pointer to the last DebuggerPayload in the Vec.
/// Used to push stack frames to exception replay snapshots after creation.
#[unsafe(no_mangle)]
pub extern "C" fn ddog_vec_last_debugger_payload<'a>(
    buffer: &'a mut Vec<DebuggerPayload<'a>>,
) -> Option<&'a mut DebuggerPayload<'a>> {
    buffer.last_mut()
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_create_log_probe_snapshot<'a>(
    probe: &'a Probe,
    message: Option<&CharSlice<'a>>,
    service: CharSlice<'a>,
    language: CharSlice<'a>,
    timestamp: u64,
    process_tags: CharSlice<'a>,
) -> Box<DebuggerPayload<'a>> {
    Box::new(DebuggerPayload {
        service: service.to_utf8_lossy(),
        ddsource: Cow::Borrowed("dd_debugger"),
        timestamp,
        message: message.map(|m| m.to_utf8_lossy()),
        debugger: DebuggerData::Snapshot(Snapshot {
            captures: Some(Captures {
                ..Default::default()
            }),
            language: language.to_utf8_lossy(),
            id: Cow::Owned(generate_new_id().as_hyphenated().to_string()),
            probe: Some(probe.into()),
            timestamp,
            ..Default::default()
        }),
        process_tags: if process_tags.is_empty() {
            None
        } else {
            Some(process_tags.to_utf8_lossy())
        },
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_update_payload_message<'a>(
    payload: &mut DebuggerPayload<'a>,
    message: CharSlice<'a>,
) {
    payload.message = Some(message.to_utf8_lossy());
}

#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_snapshot_entry<'a>(
    payload: &mut DebuggerPayload<'a>,
) -> *mut DebuggerCapture<'a> {
    unsafe {
        let DebuggerData::Snapshot(ref mut snapshot) = payload.debugger else {
            unreachable!();
        };

        #[allow(clippy::unwrap_used)]
        transmute(
            snapshot
                .captures
                .as_mut()
                .unwrap()
                .entry
                .insert(Capture::default()),
        )
    }
}

#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_snapshot_lines<'a>(
    payload: &mut DebuggerPayload<'a>,
    line: u32,
) -> *mut DebuggerCapture<'a> {
    unsafe {
        let DebuggerData::Snapshot(ref mut snapshot) = payload.debugger else {
            unreachable!();
        };

        #[allow(clippy::unwrap_used)]
        transmute(
            match snapshot.captures.as_mut().unwrap().lines.entry(line) {
                hash_map::Entry::Occupied(e) => e.into_mut(),
                hash_map::Entry::Vacant(e) => e.insert(Capture::default()),
            },
        )
    }
}

#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_snapshot_exit<'a>(
    payload: &mut DebuggerPayload<'a>,
) -> *mut DebuggerCapture<'a> {
    unsafe {
        let DebuggerData::Snapshot(ref mut snapshot) = payload.debugger else {
            unreachable!();
        };

        #[allow(clippy::unwrap_used)]
        transmute(
            snapshot
                .captures
                .as_mut()
                .unwrap()
                .r#return
                .insert(Capture::default()),
        )
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_snapshot_redacted_name(name: CharSlice) -> bool {
    is_redacted_name(name.as_bytes())
}

#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_snapshot_add_redacted_name(name: CharSlice) {
    unsafe { add_redacted_name(name.as_bytes()) }
}

#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_snapshot_add_excluded_name(name: CharSlice) {
    unsafe { add_excluded_name(name.as_bytes()) }
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_snapshot_redacted_type(name: CharSlice) -> bool {
    is_redacted_type(name.as_bytes())
}

#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ddog_snapshot_add_redacted_type(name: CharSlice) {
    unsafe { add_redacted_type(name.as_bytes()) }
}

#[unsafe(no_mangle)]
#[allow(improper_ctypes_definitions)]
pub extern "C" fn ddog_snapshot_set_throwable<'a, 'b: 'a>(
    capture: &mut DebuggerCapture<'a>,
    throwable_type: CharSlice<'b>,
    message: CharSlice<'b>,
) {
    capture.0.throwable = Some(Throwable {
        r#type: throwable_type.to_utf8_lossy(),
        message: message.to_utf8_lossy(),
        stacktrace: Vec::new(),
    });
}

#[unsafe(no_mangle)]
#[allow(improper_ctypes_definitions)]
pub extern "C" fn ddog_snapshot_throwable_add_frame<'a, 'b: 'a>(
    capture: &mut DebuggerCapture<'a>,
    file: CharSlice<'b>,
    function: CharSlice<'b>,
    line: i64,
) {
    if let Some(throwable) = &mut capture.0.throwable {
        throwable.stacktrace.push(SnapshotStackFrame {
            file_name: file.to_utf8_lossy(),
            function: function.to_utf8_lossy(),
            line_number: line,
            column_number: None,
        });
    }
}

#[unsafe(no_mangle)]
#[allow(improper_ctypes_definitions)]
pub extern "C" fn ddog_snapshot_add_capture_fields<'a, 'b: 'a, 'c: 'a>(
    capture: &mut DebuggerCapture<'a>,
    name: CharSlice<'b>,
    value: CaptureValue<'c>,
) {
    capture
        .0
        .capture_expressions
        .insert(name.to_utf8_lossy(), value.into());
}

#[unsafe(no_mangle)]
#[allow(improper_ctypes_definitions)] // Vec has a fixed size, and we care only about that here
pub extern "C" fn ddog_snapshot_add_field<'a, 'b: 'a, 'c: 'a>(
    capture: &mut DebuggerCapture<'a>,
    r#type: FieldType,
    name: CharSlice<'b>,
    value: CaptureValue<'c>,
) {
    let fields = match r#type {
        FieldType::STATIC => &mut capture.0.static_fields,
        FieldType::ARG => &mut capture.0.arguments,
        FieldType::LOCAL => &mut capture.0.locals,
    };
    fields.insert(name.to_utf8_lossy(), value.into());
}

#[unsafe(no_mangle)]
#[allow(improper_ctypes_definitions)] // Vec has a fixed size, and we care only about that here
pub extern "C" fn ddog_capture_value_add_element<'a, 'b: 'a>(
    value: &mut CaptureValue<'a>,
    element: CaptureValue<'b>,
) {
    value.elements.push(DebuggerValue(element.into()));
}

#[unsafe(no_mangle)]
#[allow(improper_ctypes_definitions)] // Vec has a fixed size, and we care only about that here
pub extern "C" fn ddog_capture_value_add_entry<'a, 'b: 'a, 'c: 'a>(
    value: &mut CaptureValue<'a>,
    key: CaptureValue<'b>,
    element: CaptureValue<'c>,
) {
    value.entries.push(Entry(key.into(), element.into()));
}

#[unsafe(no_mangle)]
#[allow(improper_ctypes_definitions)] // Vec has a fixed size, and we care only about that here
pub extern "C" fn ddog_capture_value_add_field<'a, 'b: 'a, 'c: 'a>(
    value: &mut CaptureValue<'a>,
    key: CharSlice<'b>,
    element: CaptureValue<'c>,
) {
    let fields = match value.fields {
        None => {
            value.fields = Some(Box::default());

            #[allow(clippy::unwrap_used)]
            value.fields.as_mut().unwrap()
        }
        Some(ref mut f) => f,
    };
    fields.insert(key.to_utf8_lossy(), element.into());
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_snapshot_format_new_uuid(buf: &mut [u8; 36]) {
    generate_new_id().as_hyphenated().encode_lower(buf);
}

fn ddog_snapshot_push_stack_frame_internal<'a, 'b: 'a, 'c: 'a>(
    payload: &mut DebuggerPayload<'a>,
    file_name: CharSlice<'b>,
    function_name: CharSlice<'c>,
    type_name: CharSlice<'c>,
    line_number: i64,
    column_number: Option<i64>,
) {
    let DebuggerData::Snapshot(ref mut snapshot) = payload.debugger else {
        unreachable!();
    };

    let function_name = function_name.to_utf8_lossy();
    snapshot.stack.push(SnapshotStackFrame {
        file_name: file_name.to_utf8_lossy(),
        function: if !type_name.is_empty() {
            Cow::Owned(format!("{}::{}", type_name.to_utf8_lossy(), function_name))
        } else {
            function_name
        },
        line_number,
        column_number,
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_snapshot_push_stack_frame<'a, 'b: 'a, 'c: 'a>(
    payload: &mut DebuggerPayload<'a>,
    file_name: CharSlice<'b>,
    function_name: CharSlice<'c>,
    type_name: CharSlice<'c>,
    line_number: i64,
) {
    ddog_snapshot_push_stack_frame_internal(
        payload,
        file_name,
        function_name,
        type_name,
        line_number,
        None,
    )
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_snapshot_push_stack_frame_with_column<'a, 'b: 'a, 'c: 'a>(
    payload: &mut DebuggerPayload<'a>,
    file_name: CharSlice<'b>,
    function_name: CharSlice<'c>,
    type_name: CharSlice<'c>,
    line_number: i64,
    column_number: i64,
) {
    ddog_snapshot_push_stack_frame_internal(
        payload,
        file_name,
        function_name,
        type_name,
        line_number,
        Some(column_number),
    )
}

#[unsafe(no_mangle)]
#[allow(clippy::ptr_arg)]
pub extern "C" fn ddog_evaluation_error_first_msg(
    vec: &Vec<SnapshotEvaluationError>,
) -> CharSlice<'_> {
    CharSlice::from(vec[0].message.as_str())
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_evaluation_error_drop(_: Box<Vec<SnapshotEvaluationError>>) {}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_evaluation_error_snapshot<'a>(
    probe: &'a Probe,
    service: CharSlice<'a>,
    language: CharSlice<'a>,
    errors: Box<Vec<SnapshotEvaluationError>>,
    timestamp: u64,
) -> Box<DebuggerPayload<'a>> {
    Box::new(DebuggerPayload {
        service: service.to_utf8_lossy(),
        ddsource: Cow::Borrowed("dd_debugger"),
        timestamp,
        message: Some(Cow::Owned(format!(
            "Evaluation errors for probe id {}",
            probe.id
        ))),
        debugger: DebuggerData::Snapshot(Snapshot {
            language: language.to_utf8_lossy(),
            id: Cow::Owned(generate_new_id().as_hyphenated().to_string()),
            probe: Some(probe.into()),
            timestamp,
            evaluation_errors: *errors,
            ..Default::default()
        }),
        process_tags: None,
    })
}

pub fn serialize_debugger_payload(payload: &DebuggerPayload) -> String {
    #[allow(clippy::unwrap_used)]
    serde_json::to_string(payload).unwrap()
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_serialize_debugger_payload(
    payload: &DebuggerPayload,
    callback: extern "C" fn(CharSlice),
) {
    let payload = serialize_debugger_payload(payload);
    callback(CharSlice::from(payload.as_str()))
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_drop_debugger_payload(_: Box<DebuggerPayload>) {}

/// The exception type of the diagnostics of a probe whose definition is invalid.
const INVALID_PROBE_EXCEPTION_TYPE: &str = "INVALID_PROBE_DEFINITION";

/// Creates the diagnostics payload reporting the status of a probe.
pub fn ddog_debugger_diagnostics_create_unboxed<'a>(
    probe: &'a Probe,
    service: Cow<'a, str>,
    runtime_id: Cow<'a, str>,
    timestamp: u64,
) -> DebuggerPayload<'a> {
    let mut diagnostics = Diagnostics {
        probe_id: probe.id.to_utf8_lossy(),
        probe_version: probe.version,
        status: probe.status,
        runtime_id,
        ..Default::default()
    };
    match probe.status {
        ProbeStatus::Error => {
            diagnostics.exception = Some(DiagnosticsError {
                r#type: probe.status_exception.to_utf8_lossy(),
                message: probe.status_msg.to_utf8_lossy(),
                stacktrace: if !probe.status_stacktrace.is_empty() {
                    Some(probe.status_stacktrace.to_utf8_lossy())
                } else {
                    None
                },
            });
        }
        ProbeStatus::Warning => diagnostics.details = Some(probe.status_msg.to_utf8_lossy()),
        _ => {}
    }
    let message = if !probe.diagnostic_msg.is_empty() {
        Some(probe.diagnostic_msg.to_utf8_lossy())
    } else {
        None
    };
    diagnostics_payload(diagnostics, message, service, timestamp)
}

/// Creates the diagnostics payload reporting the ERROR status of a probe whose definition is
/// invalid.
pub fn ddog_invalid_probe_diagnostics_create_unboxed<'a>(
    probe: &'a InvalidProbe,
    service: Cow<'a, str>,
    runtime_id: Cow<'a, str>,
    timestamp: u64,
) -> DebuggerPayload<'a> {
    let diagnostics = Diagnostics {
        probe_id: probe.id.to_utf8_lossy(),
        probe_version: probe.version,
        status: ProbeStatus::Error,
        runtime_id,
        exception: Some(DiagnosticsError {
            r#type: Cow::Borrowed(INVALID_PROBE_EXCEPTION_TYPE),
            message: probe.error.to_utf8_lossy(),
            stacktrace: None,
        }),
        ..Default::default()
    };
    diagnostics_payload(diagnostics, None, service, timestamp)
}

/// Wraps diagnostics into a payload. Without an explicit `message`, the payload message describes
/// the status of the diagnostics.
fn diagnostics_payload<'a>(
    diagnostics: Diagnostics<'a>,
    message: Option<Cow<'a, str>>,
    service: Cow<'a, str>,
    timestamp: u64,
) -> DebuggerPayload<'a> {
    let message = message.unwrap_or_else(|| {
        Cow::Owned(match diagnostics.status {
            ProbeStatus::Received => {
                format!("Received definition for probe {}", diagnostics.probe_id)
            }
            ProbeStatus::Installed | ProbeStatus::Emitting => {
                format!("Instrumented probe {}", diagnostics.probe_id)
            }
            ProbeStatus::Blocked => {
                format!("Instrumentation denied for probe {}", diagnostics.probe_id)
            }
            #[allow(clippy::unwrap_used)]
            ProbeStatus::Error => format!(
                "Encountered error while instrumenting probe {}: {}",
                diagnostics.probe_id,
                diagnostics.exception.as_ref().unwrap().message
            ),
            #[allow(clippy::unwrap_used)]
            ProbeStatus::Warning => format!(
                "Probe {} warning: {}",
                diagnostics.probe_id,
                diagnostics.details.as_ref().unwrap()
            ),
        })
    });
    DebuggerPayload {
        service,
        ddsource: Cow::Borrowed("dd_debugger"),
        timestamp,
        message: Some(message),
        debugger: DebuggerData::Diagnostics(diagnostics),
        process_tags: None,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_debugger_diagnostics_create<'a>(
    probe: &'a Probe,
    service: CharSlice<'a>,
    runtime_id: CharSlice<'a>,
    timestamp: u64,
) -> Box<DebuggerPayload<'a>> {
    Box::new(ddog_debugger_diagnostics_create_unboxed(
        probe,
        service.to_utf8_lossy(),
        runtime_id.to_utf8_lossy(),
        timestamp,
    ))
}

#[unsafe(no_mangle)]
pub extern "C" fn ddog_debugger_diagnostics_set_parent_id<'a>(
    payload: &mut DebuggerPayload<'a>,
    parent_id: CharSlice<'a>,
) {
    let DebuggerData::Diagnostics(ref mut diagnostics) = payload.debugger else {
        unreachable!();
    };
    diagnostics.parent_id = Some(parent_id.to_utf8_lossy());
}

#[cfg(test)]
mod tests {
    use super::{
        ddog_debugger_diagnostics_create_unboxed, ddog_invalid_probe_diagnostics_create_unboxed,
    };
    use crate::data::{InvalidProbe, Probe};
    use libdd_live_debugger::debugger_defs::{DebuggerData, DebuggerPayload, ProbeStatus};
    use libdd_live_debugger::{LiveDebuggingData, parse_json};
    use std::borrow::Cow;

    fn error_diagnostics_exception(stacktrace: &'static str) -> serde_json::Value {
        let json = r#"{
  "id": "method-probe",
  "type": "LOG_PROBE",
  "where": { "typeName": "Foo", "methodName": "bar" },
  "segments": []
}"#;
        let LiveDebuggingData::Probe(probe) = parse_json(json).unwrap() else {
            unreachable!();
        };
        let mut ffi_probe: Probe = (&probe).into();
        ffi_probe.status = ProbeStatus::Error;
        ffi_probe.status_msg = "Method does not exist on the given class".into();
        ffi_probe.status_exception = "METHOD_NOT_FOUND".into();
        ffi_probe.status_stacktrace = stacktrace.into();
        let payload = ddog_debugger_diagnostics_create_unboxed(
            &ffi_probe,
            Cow::Borrowed("service"),
            Cow::Borrowed("runtime-id"),
            1,
        );
        let mut payload = serde_json::to_value(&payload).unwrap();
        payload["debugger"]["diagnostics"]["exception"].take()
    }

    #[test]
    fn test_error_diagnostics_carry_the_probe_stacktrace() {
        assert_eq!(
            error_diagnostics_exception("at bar()"),
            serde_json::json!({
                "type": "METHOD_NOT_FOUND",
                "message": "Method does not exist on the given class",
                "stacktrace": "at bar()"
            })
        );
    }

    #[test]
    fn test_error_diagnostics_without_probe_stacktrace_have_no_stacktrace() {
        assert_eq!(
            error_diagnostics_exception(""),
            serde_json::json!({
                "type": "METHOD_NOT_FOUND",
                "message": "Method does not exist on the given class"
            })
        );
    }

    fn invalid_probe_diagnostics_json() -> Vec<u8> {
        let probe = libdd_live_debugger::InvalidProbe {
            id: "probe-id".to_string(),
            version: 2,
            error: "Missing where for Probe".to_string(),
        };
        let ffi_probe: InvalidProbe = (&probe).into();
        let payload = ddog_invalid_probe_diagnostics_create_unboxed(
            &ffi_probe,
            Cow::Borrowed("service"),
            Cow::Borrowed("runtime-id"),
            1,
        );
        serde_json::to_vec(&payload).unwrap()
    }

    #[test]
    fn test_invalid_probe_diagnostics_report_error_status() {
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&invalid_probe_diagnostics_json()).unwrap(),
            serde_json::json!({
                "service": "service",
                "ddsource": "dd_debugger",
                "timestamp": 1,
                "message": "Encountered error while instrumenting probe probe-id: Missing where for Probe",
                "debugger": {
                    "diagnostics": {
                        "probeId": "probe-id",
                        "runtimeId": "runtime-id",
                        "probeVersion": 2,
                        "status": "ERROR",
                        "exception": {
                            "type": "INVALID_PROBE_DEFINITION",
                            "message": "Missing where for Probe"
                        }
                    }
                }
            })
        );
    }

    #[test]
    fn test_error_diagnostics_without_stacktrace_parse_back_into_a_debugger_payload() {
        let json = invalid_probe_diagnostics_json();
        let payload: DebuggerPayload = serde_json::from_slice(&json).unwrap();
        let DebuggerData::Diagnostics(diagnostics) = payload.debugger else {
            unreachable!();
        };
        let exception = diagnostics.exception.unwrap();
        assert_eq!(exception.r#type, "INVALID_PROBE_DEFINITION");
        assert_eq!(exception.stacktrace, None);
    }
}
