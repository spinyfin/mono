//! Kiro transcript normalisation: the native `messages.jsonl` dialect
//! written to `$KIRO_HOME/sessions/<workspace-key>/<session-id>/` into the
//! canonical redactable shape `boss_engine_live_status_redact` and the
//! live-status summariser expect (`tool_name` / `tool_input` at the top
//! level and a `tool_result.content`; `content[].type` of `text` or
//! `tool_use` with `name` + `input`).
//!
//! CLI 3.8.1 / KAS 0.66.145 records are `{id, timestamp, payload:{type,…}}`.
//! That layout is the measured baseline for the admitted version, not an
//! upstream contract. Payload types observed in the terminal qualification
//! (`tools/boss/docs/investigations/kiro-driver-artifacts/terminal-evidence.jsonl`)
//! and the usage follow-up: `user`, `assistant`, `tool_call`, `tool_result`,
//! `pending_interaction`, `interaction_resolved`, `ContextualHookInvoked`,
//! `turn_start`, `turn_end`, `usage_summary`, `session_metadata`.
//!
//! `tool_call` and `tool_result` arrive as separate records, joined only by
//! `toolCallId`. [`KiroTranscriptSession`] owns that join, scoped to one
//! tail, matching the bounded `HashMap` + eviction `VecDeque` shape
//! `codex/progress.rs`'s `CodexTranscriptSession` and `grok/transcript.rs`
//! use on their own wires.
//!
//! Approval and pending-interaction rows stay evidence of what was asked
//! and how it was answered. They are never `AwaitingInputSignal`. Credits
//! stay credits (`unit: credit`, `creditSplit` main/auxiliary/delegated)
//! and are never converted to tokens or dollars.

use std::collections::{HashMap, VecDeque};

use serde_json::{Map, Value, json};

use crate::TranscriptSessionNormalizer;

use super::profile::canonical_kiro_tool_name;

/// Bound on in-flight tool calls tracked by [`KiroTranscriptSession`].
/// Sized to match Codex/Grok's transcript-correlator cap so eviction is a
/// tail event rather than something an ordinary long session runs into.
const MAX_TRACKED_KIRO_CALLS: usize = 4096;

struct PendingToolCall {
    tool_name: String,
    tool_input: Value,
}

enum NativePayload {
    User {
        text: String,
    },
    Assistant {
        text: String,
    },
    ToolCall {
        call_id: String,
        tool_name: String,
        tool_input: Value,
    },
    ToolResult {
        call_id: String,
        content: String,
        is_error: bool,
    },
    PendingInteraction {
        interaction_type: Option<String>,
        call_id: Option<String>,
    },
    InteractionResolved {
        outcome: Option<String>,
        selected: Option<String>,
        call_id: Option<String>,
    },
    UsageSummary {
        payload: Value,
    },
    CreditSplit {
        value: Value,
    },
    SessionMetadata {
        key: Option<String>,
        value: Value,
    },
    Hook {
        name: Option<String>,
        status: Option<String>,
        exit_code: Option<Value>,
    },
    TurnBoundary {
        kind: &'static str,
        stop_reason: Option<String>,
        turn_id: Option<String>,
    },
    Error {
        message: String,
    },
    Canonical,
    Unknown {
        kind: String,
    },
}

fn payload_of(raw: &Value) -> Option<&Value> {
    match raw.get("payload") {
        Some(payload) if payload.is_object() => Some(payload),
        _ => raw.as_object().map(|_| raw),
    }
}

fn text_of(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn opt_str(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn canonical_tool_input(native_tool: &str, raw_input: Value) -> Value {
    let mut map = match raw_input {
        Value::Object(map) => map,
        other => {
            let mut map = Map::new();
            if !other.is_null() {
                map.insert("value".to_owned(), other);
            }
            map
        }
    };
    map.entry("kiro_tool_name".to_owned())
        .or_insert_with(|| json!(native_tool));
    if !map.contains_key("file_path") {
        let path = map
            .get("targetFile")
            .or_else(|| map.get("path"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(path) = path {
            map.insert("file_path".to_owned(), json!(path));
        }
    }
    if native_tool == "execute_bash" && !map.contains_key("command") {
        let command = map.get("commandToExecute").or_else(|| map.get("cmd")).cloned();
        if let Some(command) = command {
            map.insert("command".to_owned(), command);
        }
    }
    Value::Object(map)
}

fn tool_input_from_call(payload: &Value) -> Value {
    let raw = payload
        .get("args")
        .or_else(|| payload.get("input"))
        .or_else(|| payload.get("arguments"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    canonical_tool_input(payload.get("toolName").and_then(Value::as_str).unwrap_or(""), raw)
}

fn tool_result_content(payload: &Value) -> String {
    for key in ["content", "result", "output", "text"] {
        let text = payload.get(key).map(text_of).unwrap_or_default();
        if !text.is_empty() {
            return text;
        }
    }
    if let Some(markers) = payload.get("markers").and_then(Value::as_array) {
        let joined = markers.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n");
        if !joined.is_empty() {
            return joined;
        }
    }
    serde_json::to_string(payload).unwrap_or_default()
}

fn tool_result_is_error(payload: &Value) -> bool {
    payload
        .get("is_error")
        .and_then(Value::as_bool)
        .or_else(|| payload.get("success").and_then(Value::as_bool).map(|ok| !ok))
        .unwrap_or_else(|| {
            matches!(
                payload.get("status").and_then(Value::as_str),
                Some("error" | "denied" | "failed")
            )
        })
}

fn parse_native_payload(raw: &Value) -> NativePayload {
    let Some(payload) = payload_of(raw) else {
        return NativePayload::Unknown {
            kind: "non-object".to_owned(),
        };
    };
    // Already-canonical rows (live-status / post-hoc identity callers) pass through.
    // Native `user` records carry `content`, not `text`; only the canonical
    // reshape uses top-level `text`.
    if raw.get("payload").is_none() {
        match payload.get("type").and_then(Value::as_str) {
            Some("user") if payload.get("text").is_some() => return NativePayload::Canonical,
            Some("assistant" | "tool_result" | "system")
                if payload.get("content").is_some()
                    || payload.get("tool_name").is_some()
                    || payload
                        .get("message")
                        .and_then(|message| message.get("content"))
                        .is_some() =>
            {
                return NativePayload::Canonical;
            }
            _ => {}
        }
    }
    let kind = payload.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "user" => NativePayload::User {
            text: text_of(payload.get("content").unwrap_or(&Value::Null)),
        },
        "assistant" => NativePayload::Assistant {
            text: text_of(payload.get("content").unwrap_or(&Value::Null)),
        },
        "tool_call" => NativePayload::ToolCall {
            call_id: opt_str(payload, "toolCallId").unwrap_or_default(),
            tool_name: opt_str(payload, "toolName").unwrap_or_default(),
            tool_input: tool_input_from_call(payload),
        },
        "tool_result" => NativePayload::ToolResult {
            call_id: opt_str(payload, "toolCallId").unwrap_or_default(),
            content: tool_result_content(payload),
            is_error: tool_result_is_error(payload),
        },
        "pending_interaction" => NativePayload::PendingInteraction {
            interaction_type: opt_str(payload, "interactionType"),
            call_id: opt_str(payload, "toolCallId"),
        },
        "interaction_resolved" => NativePayload::InteractionResolved {
            outcome: opt_str(payload, "outcome"),
            selected: opt_str(payload, "selectedOption"),
            call_id: opt_str(payload, "toolCallId"),
        },
        "usage_summary" => NativePayload::UsageSummary {
            payload: payload.clone(),
        },
        "session_metadata" if payload.get("key").and_then(Value::as_str) == Some("creditSplit") => {
            NativePayload::CreditSplit {
                value: payload.get("value").cloned().unwrap_or(Value::Null),
            }
        }
        // Some records (`displayError`) name themselves in `message`, not `key`.
        "session_metadata" => NativePayload::SessionMetadata {
            key: opt_str(payload, "key").or_else(|| opt_str(payload, "message")),
            value: payload.get("value").cloned().unwrap_or(Value::Null),
        },
        "ContextualHookInvoked" => NativePayload::Hook {
            name: opt_str(payload, "name"),
            status: opt_str(payload, "status"),
            exit_code: payload.get("exitCode").cloned(),
        },
        "turn_start" => NativePayload::TurnBoundary {
            kind: "turn_start",
            stop_reason: None,
            turn_id: opt_str(payload, "turnId"),
        },
        "turn_end" => NativePayload::TurnBoundary {
            kind: "turn_end",
            stop_reason: opt_str(payload, "stopReason"),
            turn_id: opt_str(payload, "turnId"),
        },
        "error" | "runError" => NativePayload::Error {
            message: payload
                .get("message")
                .or_else(|| payload.pointer("/data/message"))
                .and_then(Value::as_str)
                .unwrap_or("kiro reported an error")
                .to_owned(),
        },
        other => NativePayload::Unknown { kind: other.to_owned() },
    }
}

fn user_text(text: &str) -> Value {
    json!({"type": "user", "text": text})
}

fn assistant_text(text: &str) -> Value {
    json!({"type": "assistant", "content": [{"type": "text", "text": text}]})
}

fn lifecycle_system(subtype: &str, message: &str) -> Value {
    json!({"type": "system", "subtype": subtype, "message": message})
}

fn stamp(mut out: Value, raw: &Value) -> Value {
    // Preserve parent-turn correlation even when a bounded consumer tail no
    // longer includes the turn_start record from a long-running turn.
    if let Some(turn) = raw.pointer("/payload/turnId") {
        out["turnId"] = turn.clone();
    }
    if let Some(timestamp) = raw.get("timestamp") {
        out["timestamp"] = timestamp.clone();
    }
    if let Some(id) = raw.get("id") {
        out["id"] = id.clone();
    }
    out
}

/// Credential-redact the consumer-facing reshape. The native `messages.jsonl`
/// row is left untouched so resume can reread the source file.
fn redact_canonical(mut value: Value) -> Value {
    // Preserve the canonical input used by should_drop_entry. Suppress the
    // correlated output here as well so retained transcript renderers are safe.
    if boss_engine_live_status_redact::should_drop_entry(&value)
        && value.get("type").and_then(Value::as_str) == Some("tool_result")
    {
        value["content"] = json!(boss_engine_live_status_redact::REDACTED);
    }
    boss_engine_live_status_redact::redact_credential_values(&mut value);
    value
}

/// Per-tail correlation state for one Kiro transcript tail.
///
/// A registry driver may be shared by concurrent readers; this type is not
/// — the engine constructs one per tail (`KiroDriver::transcript_session`).
#[derive(Default)]
pub(super) struct KiroTranscriptSession {
    pending: HashMap<String, PendingToolCall>,
    order: VecDeque<String>,
}

impl KiroTranscriptSession {
    fn remember(&mut self, call_id: String, call: PendingToolCall) {
        if call_id.is_empty() {
            return;
        }
        if let std::collections::hash_map::Entry::Occupied(mut existing) = self.pending.entry(call_id.clone()) {
            existing.insert(call);
            return;
        }
        while self.pending.len() >= MAX_TRACKED_KIRO_CALLS {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.pending.remove(&oldest);
            tracing::error!(
                cap = MAX_TRACKED_KIRO_CALLS,
                "kiro messages.jsonl: evicting oldest in-flight tool_call — session has accumulated more than \
                 MAX_TRACKED_KIRO_CALLS abandoned/unresolved calls; the evicted call's eventual tool_result \
                 will be dropped as unmatched"
            );
        }
        self.pending.insert(call_id.clone(), call);
        self.order.push_back(call_id);
    }

    fn take(&mut self, call_id: &str) -> Option<PendingToolCall> {
        let call = self.pending.remove(call_id)?;
        if let Some(index) = self.order.iter().position(|known| known == call_id) {
            self.order.remove(index);
        }
        Some(call)
    }

    pub(super) fn normalize(&mut self, raw: Value) -> Value {
        let parsed = parse_native_payload(&raw);
        let out = match parsed {
            NativePayload::Canonical => return redact_canonical(raw),
            NativePayload::User { text } => user_text(&text),
            NativePayload::Assistant { text } => assistant_text(&text),
            NativePayload::ToolCall {
                call_id,
                tool_name,
                tool_input,
            } => {
                let pending = PendingToolCall {
                    tool_name: canonical_kiro_tool_name(&tool_name).to_owned(),
                    tool_input,
                };
                let normalized = json!({
                    "type": "assistant",
                    "content": [{"type": "tool_use", "name": &pending.tool_name, "input": &pending.tool_input}],
                });
                self.remember(call_id, pending);
                normalized
            }
            NativePayload::ToolResult {
                call_id,
                content,
                is_error,
            } => match self.take(&call_id) {
                Some(call) => json!({
                    "type": "tool_result",
                    "content": content,
                    "is_error": is_error,
                    "tool_name": call.tool_name,
                    "tool_input": call.tool_input,
                }),
                None => {
                    // A tail window or reset can hide a sensitive read call.
                    // Without its input, the result cannot be safely classified.
                    tracing::debug!(call_id, "kiro messages.jsonl: unmatched tool_result");
                    json!({
                        "type": "tool_result",
                        "content": "[output withheld: tool call unavailable]",
                        "is_error": is_error,
                    })
                }
            },
            NativePayload::PendingInteraction {
                interaction_type,
                call_id,
            } => {
                let kind = interaction_type.as_deref().unwrap_or("unknown");
                let mut out = lifecycle_system("pending_interaction", &format!("{kind} pending"));
                if let Some(kind) = interaction_type {
                    out["interactionType"] = json!(kind);
                }
                if let Some(call_id) = call_id {
                    out["toolCallId"] = json!(call_id);
                }
                out
            }
            NativePayload::InteractionResolved {
                outcome,
                selected,
                call_id,
            } => {
                let summary = match (outcome.as_deref(), selected.as_deref()) {
                    (Some(outcome), Some(selected)) => format!("{outcome}: {selected}"),
                    (Some(outcome), None) => outcome.to_owned(),
                    _ => "resolved".to_owned(),
                };
                let mut out = lifecycle_system("interaction_resolved", &summary);
                if let Some(outcome) = outcome {
                    out["outcome"] = json!(outcome);
                }
                if let Some(selected) = selected {
                    out["selectedOption"] = json!(selected);
                }
                if let Some(call_id) = call_id {
                    out["toolCallId"] = json!(call_id);
                }
                out
            }
            NativePayload::UsageSummary { payload } => {
                let mut out = lifecycle_system("usage_summary", "credits");
                out["unit"] = json!("credit");
                if let Some(summaries) = payload.get("promptTurnSummaries") {
                    out["promptTurnSummaries"] = summaries.clone();
                }
                if let Some(status) = payload.get("status") {
                    out["status"] = status.clone();
                }
                if let Some(turn_id) = payload.get("turnId") {
                    out["turnId"] = turn_id.clone();
                }
                out
            }
            NativePayload::CreditSplit { value } => {
                json!({
                    "type": "system",
                    "subtype": "credit_split",
                    "unit": "credit",
                    "credits": value,
                    "message": "creditSplit",
                })
            }
            NativePayload::SessionMetadata { key, value } => {
                let label = key.as_deref().unwrap_or("session_metadata");
                let mut out = lifecycle_system("session_metadata", label);
                if let Some(key) = key {
                    out["key"] = json!(key);
                }
                out["value"] = value;
                out
            }
            NativePayload::Hook {
                name,
                status,
                exit_code,
            } => {
                let label = name.as_deref().unwrap_or("unknown");
                let mut out = lifecycle_system("hook", &format!("hook ran: {label}"));
                if let Some(name) = name {
                    out["name"] = json!(name);
                }
                if let Some(status) = status {
                    out["status"] = json!(status);
                }
                if let Some(exit_code) = exit_code {
                    out["exitCode"] = exit_code;
                }
                out
            }
            NativePayload::TurnBoundary {
                kind,
                stop_reason,
                turn_id,
            } => {
                let message = match stop_reason.as_deref() {
                    Some(reason) => format!("{kind}: {reason}"),
                    None => kind.to_owned(),
                };
                let mut out = lifecycle_system(kind, &message);
                if let Some(turn_id) = turn_id {
                    out["turnId"] = json!(turn_id);
                }
                if let Some(stop_reason) = stop_reason {
                    out["stopReason"] = json!(stop_reason);
                }
                out
            }
            NativePayload::Error { message } => {
                json!({
                    "type": "system",
                    "subtype": "error",
                    "isApiErrorMessage": true,
                    "message": message,
                    "content": [{"type": "text", "text": message}],
                })
            }
            NativePayload::Unknown { kind } => {
                tracing::debug!(
                    payload_type = kind,
                    "kiro messages.jsonl: passing through unrecognised payload type"
                );
                return redact_canonical(raw);
            }
        };
        redact_canonical(stamp(out, &raw))
    }
}

impl TranscriptSessionNormalizer for KiroTranscriptSession {
    fn normalize_transcript_entry(&mut self, raw: Value) -> Value {
        self.normalize(raw)
    }
}

/// Reshape one native `messages.jsonl` record for a caller that does not
/// maintain cross-record state. The live-status tail instead calls
/// `KiroDriver::transcript_session`.
pub(super) fn normalize_native_record(raw: Value) -> Value {
    KiroTranscriptSession::default().normalize(raw)
}

#[cfg(test)]
#[path = "transcript_tests.rs"]
mod tests;
