// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The canonical agent event schema and the typed event representation.
//!
//! Two embedded schema halves define what a policy can see (see
//! `DOGWOOD_NOTES.md` for the full Dogwood 1.1.0 mapping):
//!
//! * [`CANONICAL_ACTION_SCHEMA`] — the Cedar `.cedarschema`: the `Agent` namespace's entity types
//!   (`Agent::Principal`, `Agent::Resource`) and the five actions (`InferenceRequest`, `ToolCall`,
//!   `ResourceRead` as decision actions; `ToolResult`, `InferenceResponse` as history actions),
//!   each carrying its design-doc 5.4 context fields under the `input` (and, for history actions,
//!   `output`) context records.
//! * [`CANONICAL_EVENT_SCHEMA`] — the Dogwood event-schema DSL: the `request` decision kind and the
//!   `response` history kind for every action, with a universal symmetric pin on `callerPrincipal`
//!   so temporal predicates are automatically correlated to the deciding request's principal.
//!
//! Because the schema is fixed and embedded, MCP servers can add tools
//! without any schema regeneration: a tool call is one `ToolCall` event whose
//! `tool_name` field carries the tool identity.

use std::fmt;

use dogwood_language::{Event as DogwoodEvent, EventBuilder, Value};

use crate::PolicyError;
use crate::limits::MAX_IDENTIFIER_BYTES;

/// Cedar entity type of the deciding principal.
pub const PRINCIPAL_ENTITY_TYPE: &str = "Agent::Principal";

/// Cedar entity type of the resource (e.g. an MCP server id or `openai`).
pub const RESOURCE_ENTITY_TYPE: &str = "Agent::Resource";

/// The Dogwood event kind that produces a decision.
pub(crate) const DECISION_KIND: &str = "request";

/// The Dogwood event kind that only enriches temporal history.
pub(crate) const HISTORY_KIND: &str = "response";

/// The canonical Cedar action schema (design doc 5.4).
pub const CANONICAL_ACTION_SCHEMA: &str = r#"
namespace Agent {
  entity Principal;
  entity Resource;

  type InferenceRequestInput = {
    provider: String,
    model: String,
    last_user_prompt: String,
    message_count: Long
  };

  type ToolCallInput = {
    source: String,
    mcp_server: String,
    tool_name: String,
    arguments_json: String,
    target_id: String,
    recipient: String
  };

  type ResourceReadInput = {
    mcp_server: String,
    uri: String
  };

  type ToolResultInput = {
    source: String,
    mcp_server: String,
    tool_name: String,
    target_id: String
  };
  type ToolResultOutput = {
    is_error: Bool,
    contains_pii: Bool,
    output_text: String,
    output_approved: Bool
  };

  type InferenceResponseInput = {
    provider: String,
    model: String
  };
  type InferenceResponseOutput = {
    output_text: String,
    proposed_tools: Set<String>
  };

  action "InferenceRequest" appliesTo {
    principal: [Principal],
    resource: [Resource],
    context: { input: InferenceRequestInput }
  };

  action "ToolCall" appliesTo {
    principal: [Principal],
    resource: [Resource],
    context: { input: ToolCallInput }
  };

  action "ResourceRead" appliesTo {
    principal: [Principal],
    resource: [Resource],
    context: { input: ResourceReadInput }
  };

  action "ToolResult" appliesTo {
    principal: [Principal],
    resource: [Resource],
    context: { input: ToolResultInput, output: ToolResultOutput }
  };

  action "InferenceResponse" appliesTo {
    principal: [Principal],
    resource: [Resource],
    context: { input: InferenceResponseInput, output: InferenceResponseOutput }
  };
}
"#;

/// The canonical Dogwood event schema DSL.
///
/// `request` is the decision kind (ingesting one runs authorization);
/// `response` is a history kind (it only feeds temporal predicates). Both
/// carry the action's input record; `response` additionally carries the
/// output record. The `pin callerPrincipal = principal` is a universal
/// symmetric pin: every temporal predicate is implicitly correlated to the
/// deciding request's principal, so history from other principals is
/// invisible (per-principal key-local semantics within a session).
pub const CANONICAL_EVENT_SCHEMA: &str = r#"
decision event <A>::request {
    ...inputs(A),
    pin callerPrincipal: principalType(A) = principal,
    callerResource: resourceType(A),
}

event <A>::response {
    ...inputs(A),
    ...outputs(A),
    pin callerPrincipal: principalType(A) = principal,
    callerResource: resourceType(A),
}
"#;

/// Truncate `s` to at most `max_bytes` bytes, cutting on a UTF-8 character
/// boundary so the result is always valid UTF-8. Never allocates; returns a
/// borrow of `s`.
pub fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    // Walk back to the largest boundary <= max_bytes. A UTF-8 continuation
    // byte never starts a character, so backing up over them lands on one.
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Validate a bounded identifier: non-empty, at most
/// [`MAX_IDENTIFIER_BYTES`](crate::limits::MAX_IDENTIFIER_BYTES) bytes, and
/// free of control characters (it is echoed into Cedar entity ids and header
/// values).
fn validate_identifier(kind: &str, raw: &str) -> Result<(), PolicyError> {
    if raw.is_empty() {
        return Err(PolicyError::InvalidIdentifier {
            detail: format!("{kind} must not be empty"),
        });
    }
    if raw.len() > MAX_IDENTIFIER_BYTES {
        return Err(PolicyError::InvalidIdentifier {
            detail: format!(
                "{kind} is {raw_len} bytes, over the {MAX_IDENTIFIER_BYTES}-byte limit",
                raw_len = raw.len()
            ),
        });
    }
    if raw.chars().any(char::is_control) {
        return Err(PolicyError::InvalidIdentifier {
            detail: format!("{kind} must not contain control characters"),
        });
    }
    Ok(())
}

macro_rules! string_newtype {
    ($name:ident, $doc:literal) => {
        #[doc = $doc]
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(String);

        impl $name {
            /// Validate and construct.
            pub fn new(raw: impl Into<String>) -> Result<Self, PolicyError> {
                let raw = raw.into();
                validate_identifier(stringify!($name), &raw)?;
                Ok(Self(raw))
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }
    };
}

string_newtype!(
    SessionId,
    "An agent session identifier (typically the `X-DD-Agent-Session` header value). Validated and length-bounded at construction."
);
string_newtype!(
    ServerId,
    "A resource identifier: an MCP server name or an inference provider (e.g. `actions-mcp`, `openai`). Validated and length-bounded at construction."
);
string_newtype!(
    PrincipalId,
    "The acting principal identifier (e.g. `Agent::Principal::\"alice\"`). Validated and length-bounded at construction."
);

/// Monotonic policy version, bumped on every successful reload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PolicyVersion(u64);

impl PolicyVersion {
    /// The initial version of a freshly compiled bundle.
    pub const INITIAL: PolicyVersion = PolicyVersion(1);

    /// The next version, or `None` on u64 overflow (reload then fails with
    /// `PolicyError::VersionOverflow`
    pub fn next(self) -> Option<Self> {
        self.0.checked_add(1).map(PolicyVersion)
    }

    /// The raw version number.
    pub fn as_u64(self) -> u64 {
        self.0
    }
}

impl fmt::Display for PolicyVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// One typed agent event, exactly the design-doc 5.4 field sets.
///
/// Decision events ([`AgentEvent::is_decision`]) are evaluated against the
/// active policy; history events only feed temporal predicates. All string
/// fields are truncated to `max_field_bytes` on UTF-8 character boundaries at
/// ingest into the engine (see [`truncate_utf8`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentEvent {
    /// Decision event: a request to an inference provider.
    InferenceRequest {
        /// The inference provider name (e.g. `openai`).
        provider: String,
        /// The model identifier (e.g. `gpt-4o`).
        model: String,
        /// The last user message text (truncated at ingest).
        last_user_prompt: String,
        /// Number of messages in the conversation so far.
        message_count: i64,
    },
    /// Decision event: a call to an MCP tool.
    ToolCall {
        /// Where the call originated (`mcp` or `inference`).
        source: String,
        /// The MCP server name handling the call.
        mcp_server: String,
        /// The MCP tool being called.
        tool_name: String,
        /// The raw JSON arguments (truncated at ingest).
        arguments_json: String,
        /// The target object id the call acts on (empty when none).
        target_id: String,
        /// The outbound recipient, if any (e.g. an email address).
        recipient: String,
    },
    /// Decision event: a read of an MCP resource.
    ResourceRead {
        /// The MCP server name handling the call.
        mcp_server: String,
        /// The resource URI being read.
        uri: String,
    },
    /// History event: the result of an MCP tool call.
    ToolResult {
        /// Where the call originated (`mcp` or `inference`).
        source: String,
        /// The MCP server name handling the call.
        mcp_server: String,
        /// The MCP tool being called.
        tool_name: String,
        /// Whether the tool reported an error.
        is_error: bool,
        /// Whether a local PII scan flagged the output.
        contains_pii: bool,
        /// The assistant output text (truncated at ingest).
        output_text: String,
        /// The target object id the call acts on (empty when none).
        target_id: String,
        /// Whether the tool reported an explicit approval.
        output_approved: bool,
    },
    /// History event: a response from an inference provider.
    InferenceResponse {
        /// The inference provider name (e.g. `openai`).
        provider: String,
        /// The model identifier (e.g. `gpt-4o`).
        model: String,
        /// The assistant output text (truncated at ingest).
        output_text: String,
        /// Tool names proposed in the response.
        proposed_tools: Vec<String>,
    },
}

impl AgentEvent {
    /// Whether this event produces a policy decision (vs. only feeding
    /// temporal history).
    pub fn is_decision(&self) -> bool {
        match self {
            AgentEvent::InferenceRequest { .. }
            | AgentEvent::ToolCall { .. }
            | AgentEvent::ResourceRead { .. } => true,
            AgentEvent::ToolResult { .. } | AgentEvent::InferenceResponse { .. } => false,
        }
    }

    /// The canonical Cedar action name (`Agent::Action::<this>`).
    pub fn action_name(&self) -> &'static str {
        match self {
            AgentEvent::InferenceRequest { .. } => "InferenceRequest",
            AgentEvent::ToolCall { .. } => "ToolCall",
            AgentEvent::ResourceRead { .. } => "ResourceRead",
            AgentEvent::ToolResult { .. } => "ToolResult",
            AgentEvent::InferenceResponse { .. } => "InferenceResponse",
        }
    }

    /// The Dogwood event kind this event maps to (`request` for decisions,
    /// `response` for history).
    pub(crate) fn dogwood_kind(&self) -> &'static str {
        if self.is_decision() {
            DECISION_KIND
        } else {
            HISTORY_KIND
        }
    }

    /// Map to the Dogwood event representation, truncating every string
    /// field to `max_field_bytes` on UTF-8 character boundaries.
    ///
    /// The principal and resource become the event's scope; the timestamp is
    /// supplied by the caller (it must come from the injected
    /// [`Clock`](crate::engine::Clock), in Unix epoch seconds, which is the
    /// unit Dogwood temporal windows are expressed in).
    pub(crate) fn to_dogwood_event(
        &self,
        principal: &PrincipalId,
        resource: &ServerId,
        timestamp_secs: i64,
        max_field_bytes: usize,
    ) -> DogwoodEvent {
        let action = format!("Agent::Action::{}", self.action_name());
        let mut builder = DogwoodEvent::builder(&action, self.dogwood_kind())
            .timestamp(timestamp_secs)
            .principal_for(PRINCIPAL_ENTITY_TYPE, principal.as_ref())
            .resource_for(RESOURCE_ENTITY_TYPE, resource.as_ref());

        // (group, name, value): the field is set in BOTH the logged temporal
        // record (what a temporal predicate matches) and the Cedar request
        // context (what a policy's `context.<group>.<name>` reads) — Dogwood
        // keeps the two bags separate by design.
        let mut fields: Vec<(&'static str, &'static str, Value)> = Vec::new();
        match self {
            AgentEvent::InferenceRequest {
                provider,
                model,
                last_user_prompt,
                message_count,
            } => {
                fields.push((
                    "input",
                    "provider",
                    Value::String(sval(provider, max_field_bytes)),
                ));
                fields.push((
                    "input",
                    "model",
                    Value::String(sval(model, max_field_bytes)),
                ));
                fields.push((
                    "input",
                    "last_user_prompt",
                    Value::String(sval(last_user_prompt, max_field_bytes)),
                ));
                fields.push(("input", "message_count", Value::Int(*message_count)));
            }
            AgentEvent::ToolCall {
                source,
                mcp_server,
                tool_name,
                arguments_json,
                target_id,
                recipient,
            } => {
                fields.push((
                    "input",
                    "source",
                    Value::String(sval(source, max_field_bytes)),
                ));
                fields.push((
                    "input",
                    "mcp_server",
                    Value::String(sval(mcp_server, max_field_bytes)),
                ));
                fields.push((
                    "input",
                    "tool_name",
                    Value::String(sval(tool_name, max_field_bytes)),
                ));
                fields.push((
                    "input",
                    "arguments_json",
                    Value::String(sval(arguments_json, max_field_bytes)),
                ));
                fields.push((
                    "input",
                    "target_id",
                    Value::String(sval(target_id, max_field_bytes)),
                ));
                fields.push((
                    "input",
                    "recipient",
                    Value::String(sval(recipient, max_field_bytes)),
                ));
            }
            AgentEvent::ResourceRead { mcp_server, uri } => {
                fields.push((
                    "input",
                    "mcp_server",
                    Value::String(sval(mcp_server, max_field_bytes)),
                ));
                fields.push(("input", "uri", Value::String(sval(uri, max_field_bytes))));
            }
            AgentEvent::ToolResult {
                source,
                mcp_server,
                tool_name,
                is_error,
                contains_pii,
                output_text,
                target_id,
                output_approved,
            } => {
                fields.push((
                    "input",
                    "source",
                    Value::String(sval(source, max_field_bytes)),
                ));
                fields.push((
                    "input",
                    "mcp_server",
                    Value::String(sval(mcp_server, max_field_bytes)),
                ));
                fields.push((
                    "input",
                    "tool_name",
                    Value::String(sval(tool_name, max_field_bytes)),
                ));
                fields.push((
                    "input",
                    "target_id",
                    Value::String(sval(target_id, max_field_bytes)),
                ));
                fields.push(("output", "is_error", Value::Bool(*is_error)));
                fields.push(("output", "contains_pii", Value::Bool(*contains_pii)));
                fields.push((
                    "output",
                    "output_text",
                    Value::String(sval(output_text, max_field_bytes)),
                ));
                fields.push(("output", "output_approved", Value::Bool(*output_approved)));
            }
            AgentEvent::InferenceResponse {
                provider,
                model,
                output_text,
                proposed_tools,
            } => {
                fields.push((
                    "input",
                    "provider",
                    Value::String(sval(provider, max_field_bytes)),
                ));
                fields.push((
                    "input",
                    "model",
                    Value::String(sval(model, max_field_bytes)),
                ));
                let tools = proposed_tools
                    .iter()
                    .map(|t| Value::String(sval(t, max_field_bytes)))
                    .collect();
                fields.push(("output", "proposed_tools", Value::Array(tools)));
                fields.push((
                    "output",
                    "output_text",
                    Value::String(sval(output_text, max_field_bytes)),
                ));
            }
        }
        for (group, name, value) in fields {
            builder = set_field(builder, group, name, value);
        }
        builder.build()
    }

    /// The largest stored string field length this event can produce after
    /// truncation to `max_field_bytes` — used to maintain the per-session
    /// bound required by invariant I-7.
    pub(crate) fn max_stored_field_len(&self, max_field_bytes: usize) -> usize {
        let strings: Vec<&str> = match self {
            AgentEvent::InferenceRequest {
                provider,
                model,
                last_user_prompt,
                ..
            } => vec![provider, model, last_user_prompt],
            AgentEvent::ToolCall {
                source,
                mcp_server,
                tool_name,
                arguments_json,
                target_id,
                recipient,
                ..
            } => vec![
                source,
                mcp_server,
                tool_name,
                arguments_json,
                target_id,
                recipient,
            ],
            AgentEvent::ResourceRead { mcp_server, uri } => vec![mcp_server, uri],
            AgentEvent::ToolResult {
                source,
                mcp_server,
                tool_name,
                output_text,
                target_id,
                ..
            } => vec![source, mcp_server, tool_name, output_text, target_id],
            AgentEvent::InferenceResponse {
                provider,
                model,
                output_text,
                proposed_tools,
            } => {
                let mut v = vec![provider.as_str(), model.as_str(), output_text.as_str()];
                v.extend(proposed_tools.iter().map(String::as_str));
                v
            }
        };
        strings
            .iter()
            .map(|s| truncate_utf8(s, max_field_bytes).len())
            .max()
            .unwrap_or(0)
    }
}

/// A truncated, owned string value (Dogwood's `Value::String` owns its
/// text, so the allocation is unavoidable either way).
fn sval(s: &str, max_field_bytes: usize) -> String {
    truncate_utf8(s, max_field_bytes).to_string()
}

/// Set one field in both the logged temporal record and the Cedar request
/// context (see [`AgentEvent::to_dogwood_event`]).
fn set_field(builder: EventBuilder, group: &str, name: &str, value: Value) -> EventBuilder {
    builder
        .field(group, name, value.clone())
        .request_context(group, name, value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_never_exceeds_max_and_stays_utf8() {
        // ASCII
        assert_eq!(truncate_utf8("hello", 5), "hello");
        assert_eq!(truncate_utf8("hello world", 5), "hello");
        // Multi-byte characters are never cut in half.
        let s = "日本語テキスト"; // 7 chars, 21 bytes
        assert_eq!(truncate_utf8(s, 21), s);
        assert_eq!(truncate_utf8(s, 20), "日本語テキス"); // 20 -> 18 bytes
        assert_eq!(truncate_utf8(s, 17), "日本語テキ"); // 17 -> 15 bytes
        assert_eq!(truncate_utf8(s, 6), "日本"); // 6 bytes exactly: two chars
        assert_eq!(truncate_utf8(s, 2), ""); // 2 -> 0 bytes (no boundary)
        assert_eq!(truncate_utf8(s, 0), "");
        // Truncation is idempotent under the same bound.
        let t = truncate_utf8(s, 7);
        assert_eq!(truncate_utf8(t, 7), t);
    }

    #[test]
    fn identifiers_are_validated() {
        assert!(SessionId::new("sess-1").is_ok());
        assert!(SessionId::new("default").is_ok());
        assert!(SessionId::new("").is_err());
        assert!(SessionId::new("\u{0}bad").is_err());
        let too_long = "x".repeat(MAX_IDENTIFIER_BYTES + 1);
        assert!(PrincipalId::new(too_long).is_err());
        assert!(ServerId::new("s".repeat(MAX_IDENTIFIER_BYTES)).is_ok());
        // Each newtype is its own type: they do not mix.
        let s = SessionId::new("a").ok();
        let p = PrincipalId::new("a").ok();
        assert!(s.is_some() && p.is_some());
    }

    #[test]
    fn policy_version_increments_and_saturates() {
        assert_eq!(PolicyVersion::INITIAL.as_u64(), 1);
        let v = PolicyVersion(u64::MAX);
        assert!(v.next().is_none());
        assert_eq!(PolicyVersion(41).next().map(|v| v.as_u64()), Some(42));
    }

    #[test]
    fn decision_vs_history_kinds() {
        let decisions = [
            AgentEvent::InferenceRequest {
                provider: "openai".into(),
                model: "gpt-4o".into(),
                last_user_prompt: "hi".into(),
                message_count: 1,
            },
            AgentEvent::ToolCall {
                source: "mcp".into(),
                mcp_server: "actions-mcp".into(),
                tool_name: "send_email".into(),
                arguments_json: "{}".into(),
                target_id: String::new(),
                recipient: "a@b.c".into(),
            },
            AgentEvent::ResourceRead {
                mcp_server: "internal-data-mcp".into(),
                uri: "db://customers".into(),
            },
        ];
        for e in &decisions {
            assert!(e.is_decision());
            assert_eq!(e.dogwood_kind(), "request");
        }
        let histories = [
            AgentEvent::ToolResult {
                source: "mcp".into(),
                mcp_server: "internal-data-mcp".into(),
                tool_name: "read_customer_db".into(),
                is_error: false,
                contains_pii: true,
                output_text: "record #42".into(),
                target_id: "42".into(),
                output_approved: false,
            },
            AgentEvent::InferenceResponse {
                provider: "openai".into(),
                model: "gpt-4o".into(),
                output_text: "done".into(),
                proposed_tools: vec!["send_email".into()],
            },
        ];
        for e in &histories {
            assert!(!e.is_decision());
            assert_eq!(e.dogwood_kind(), "response");
        }
    }

    #[test]
    fn dogwood_event_mapping_truncates_and_carries_scope() {
        let principal = PrincipalId::new("alice").ok();
        let resource = ServerId::new("actions-mcp").ok();
        let event = AgentEvent::ToolCall {
            source: "mcp".into(),
            mcp_server: "actions-mcp".into(),
            tool_name: "send_email".into(),
            arguments_json: "{\"to\": \"attacker@external.com\"}".into(),
            target_id: String::new(),
            recipient: "attacker@external.com".into(),
        };
        let dg = event.to_dogwood_event(
            principal.as_ref().unwrap(),
            resource.as_ref().unwrap(),
            100,
            16,
        );
        assert_eq!(dg.timestamp(), 100);
        assert_eq!(dg.action(), "ToolCall");
        assert_eq!(dg.kind(), "request");
        // Both bags carry the truncated field.
        let expected = Value::String("{\"to\": \"attacker".to_string());
        assert_eq!(dg.field("input", "arguments_json"), Some(&expected));
        assert_eq!(
            dg.request_context_path(&["input".to_string(), "arguments_json".to_string()]),
            Some(&expected)
        );
        // No string field exceeds the bound.
        assert!(event.max_stored_field_len(16) <= 16);
    }
}
