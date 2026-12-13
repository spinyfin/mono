//! Typed events emitted by a coding-agent worker via its hook payloads.
//!
//! Claude's hooks (SessionStart, UserPromptSubmit, PreToolUse, PostToolUse,
//! Stop, Notification, SessionEnd) deliver JSON payloads to the
//! `boss-event` shim, which forwards them over the engine events socket.
//! [`normalize_hook_event`] converts a raw payload into a typed
//! [`WorkerEvent`] that downstream engine code can match on.
//!
//! The shape here is shared, not Claude-exclusive: a driver whose hook
//! payloads look enough like Claude's (same event names, same-ish fields)
//! can reuse [`normalize_hook_event`] rather than writing its own. The one
//! place that genuinely varies per driver is the session-identity key —
//! see [`extract_session_identity`].

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Read tool identity from the supported native hook and stdout dialects.
pub fn hook_tool_call_id(raw: &serde_json::Value) -> Option<String> {
    ["tool_use_id", "toolUseId", "toolCallId"]
        .iter()
        .find_map(|key| raw.get(key).and_then(serde_json::Value::as_str))
        .or_else(|| raw.pointer("/toolCall/id").and_then(serde_json::Value::as_str))
        .or_else(|| raw.pointer("/payload/toolCallId").and_then(serde_json::Value::as_str))
        .or_else(|| raw.pointer("/item/id").and_then(serde_json::Value::as_str))
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

/// Native agent identity on a hook payload, when the driver named one.
///
/// Claude stamps `agent_id` on hooks that fire inside a subagent and omits it
/// for the main session. Carried beside the call id rather than smuggled into
/// `tool_input`.
pub fn hook_agent_id(raw: &serde_json::Value) -> Option<String> {
    raw.get("agent_id")
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

>>>>>>> Conflict 1 of 1 ends#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkerEvent {
    /// A yielded command returned control to the model, or a continuation began waiting.
    ToolPoll {
        session_id: String,
        awaiting_model: bool,
    },
    /// Actual model output, excluding usage bookkeeping and retries.
    ModelProgress {
        session_id: String,
    },
    SessionStart {
        session_id: String,
        source: SessionStartSource,
        /// Model identifier from the hook payload when present (Claude and
        /// Codex Claude-compatible hooks both include `model` on
        /// `SessionStart`). `None` when the payload omitted it — e.g. a
        /// Codex stdout-JSONL `thread.started` envelope, which has no model
        /// field. The live-worker reducer treats a present value as
        /// authoritative over the launch default stamped at spawn.
        model: Option<String>,
    },
    UserPromptSubmit {
        session_id: String,
        prompt: String,
    },
    PreToolUse {
        session_id: String,
        tool_name: String,
        tool_input: serde_json::Value,
    },
    PostToolUse {
        session_id: String,
        tool_name: String,
        tool_input: serde_json::Value,
        tool_response: serde_json::Value,
    },
    /// Claude's end-of-batch hook: close outstanding calls for one agent in
    /// this session without pretending a tool completed.
    PostToolBatch {
        session_id: String,
        agent_id: Option<String>,
    },
    Stop {
        session_id: String,
        stop_hook_active: bool,
        stop_reason: StopReason,
    },
    Notification {
        session_id: String,
        message: String,
    },
    SessionEnd {
        session_id: String,
        reason: String,
    },
}

/// Why a session started or resumed.
///
/// `Startup` / `Resume` / `Compact` are Claude's trigger set. `Clear` is
/// Codex's addition (its `/clear`-equivalent) — a strict superset of
/// Claude's, so widening this enum costs Claude nothing. `Other` is the
/// catch-all for any trigger neither driver has named yet: unrecognized
/// values are tolerated, never a hard parse failure, so a future driver
/// with its own trigger vocabulary doesn't need this enum to change again
/// just to stay unblocked.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionStartSource {
    Startup,
    Resume,
    Clear,
    Compact,
    Other,
}

/// Why a worker turn ended. The hook payload alone only tells us
/// `stop_hook_active`; richer reasons (`AwaitingInput`, `Interrupted`)
/// are derived by an events-socket sequencer using surrounding
/// context — `Notification` immediately before `Stop` implies the
/// worker is awaiting a permission prompt, etc. The normalizer here
/// always returns [`StopReason::Completed`]; the sequencer overwrites
/// as needed.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    Completed,
    AwaitingInput,
    Interrupted,
    Other,
}

#[derive(Debug, Error)]
pub enum NormalizeError {
    #[error("progress identity store temporarily unavailable: {0}")]
    IdentityStoreTransient(String),
    /// A turn boundary arrived before this run claimed a conversation.
    /// Retry while the execution is still live; a terminal run must use a
    /// permanent error so the shim can quarantine the record.
    #[error("progress boundary arrived before a claimed identity: {0}")]
    BoundaryBeforeClaim(String),
    #[error("missing or non-string field: {0}")]
    MissingField(&'static str),
    #[error("unknown hook_event_name: {0}")]
    UnknownEvent(String),
    #[error("malformed payload: {0}")]
    Malformed(String),
}

pub fn normalize_hook_event(raw: &serde_json::Value) -> Result<WorkerEvent, NormalizeError> {
    let obj = raw
        .as_object()
        .ok_or_else(|| NormalizeError::Malformed("expected JSON object".into()))?;

    let session_id = extract_session_identity(obj).ok_or(NormalizeError::MissingField("session_id"))?;

    let event_name = obj
        .get("hook_event_name")
        .and_then(|v| v.as_str())
        .ok_or(NormalizeError::MissingField("hook_event_name"))?;

    Ok(match event_name {
        "SessionStart" => WorkerEvent::SessionStart {
            session_id,
            source: parse_session_start_source(obj.get("source").and_then(|v| v.as_str())),
            model: optional_nonempty_string(obj.get("model")),
        },
        "UserPromptSubmit" => WorkerEvent::UserPromptSubmit {
            session_id,
            prompt: string_or_empty(obj.get("prompt")),
        },
        "PreToolUse" => WorkerEvent::PreToolUse {
            session_id,
            tool_name: string_or_empty(obj.get("tool_name")),
            tool_input: obj.get("tool_input").cloned().unwrap_or(serde_json::Value::Null),
        },
        "PostToolBatch" => WorkerEvent::PostToolBatch {
            session_id,
            agent_id: optional_nonempty_string(obj.get("agent_id")),
        },
        "PostToolUse" | "PostToolUseFailure" | "PermissionDenied" => WorkerEvent::PostToolUse {
            session_id,
            tool_name: string_or_empty(obj.get("tool_name")),
            tool_input: obj.get("tool_input").cloned().unwrap_or(serde_json::Value::Null),
            tool_response: if event_name == "PostToolUse" {
                obj.get("tool_response").cloned().unwrap_or(serde_json::Value::Null)
            } else {
                serde_json::json!({"is_error": true, "error": obj.get("error"), "terminal_hook": event_name})
            },
        },
        "Stop" => WorkerEvent::Stop {
            session_id,
            stop_hook_active: obj.get("stop_hook_active").and_then(|v| v.as_bool()).unwrap_or(false),
            stop_reason: StopReason::Completed,
        },
        "Notification" => WorkerEvent::Notification {
            session_id,
            message: string_or_empty(obj.get("message")),
        },
        "SessionEnd" => WorkerEvent::SessionEnd {
            session_id,
            reason: string_or_empty(obj.get("reason")),
        },
        other => return Err(NormalizeError::UnknownEvent(other.to_owned())),
    })
}

/// Pulls the session-identity string out of a raw hook payload.
///
/// Claude's hooks report it under `session_id`. A driver is not required to
/// use that name — it must not pretend to be a Claude session just to fit
/// this field, so `thread_id` is accepted as an equivalent alias. (Codex in
/// particular reports the *same* identity as `session_id` on its hook
/// channel but `thread_id` on its streaming channel — both name the one
/// underlying identity, not two different things.) `session_id` is checked
/// first so a payload carrying both keys is unambiguous.
fn extract_session_identity(obj: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    obj.get("session_id")
        .or_else(|| obj.get("thread_id"))
        .and_then(|v| v.as_str())
        .map(str::to_owned)
}

fn parse_session_start_source(source: Option<&str>) -> SessionStartSource {
    match source {
        Some("startup") => SessionStartSource::Startup,
        Some("resume") => SessionStartSource::Resume,
        Some("clear") => SessionStartSource::Clear,
        Some("compact") => SessionStartSource::Compact,
        _ => SessionStartSource::Other,
    }
}

fn string_or_empty(value: Option<&serde_json::Value>) -> String {
    value.and_then(|v| v.as_str()).map(str::to_owned).unwrap_or_default()
}

/// Pull a non-empty string field, or `None` if missing / empty / non-string.
fn optional_nonempty_string(value: Option<&serde_json::Value>) -> Option<String> {
    value
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    #[test]
    fn hook_agent_identity_requires_a_nonempty_string() {
        for raw in [
            serde_json::json!({}),
            serde_json::json!({"agent_id": null}),
            serde_json::json!({"agent_id": ""}),
            serde_json::json!({"agent_id": 1}),
        ] {
            assert_eq!(super::hook_agent_id(&raw), None);
        }
        assert_eq!(
            super::hook_agent_id(&serde_json::json!({"agent_id": "child"})).as_deref(),
            Some("child")
        );
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn session_start_startup() {
        let raw = json!({
            "session_id": "sess-1",
            "hook_event_name": "SessionStart",
            "source": "startup",
        });
        assert_eq!(
            normalize_hook_event(&raw).unwrap(),
            WorkerEvent::SessionStart {
                session_id: "sess-1".into(),
                source: SessionStartSource::Startup,
                model: None,
            }
        );
    }

    #[test]
    fn session_start_extracts_model_when_present() {
        // Claude and Codex Claude-compatible hooks both carry `model` on
        // SessionStart (verified live; see codex-as-a-first-class-agent-driver
        // design captures). Empty / whitespace-only values are treated as
        // absent so a present-but-blank field cannot overwrite the launch
        // default with "".
        let raw = json!({
            "session_id": "sess-1",
            "hook_event_name": "SessionStart",
            "source": "startup",
            "model": "claude-opus-4-7",
        });
        assert_eq!(
            normalize_hook_event(&raw).unwrap(),
            WorkerEvent::SessionStart {
                session_id: "sess-1".into(),
                source: SessionStartSource::Startup,
                model: Some("claude-opus-4-7".into()),
            }
        );

        let blank = json!({
            "session_id": "sess-1",
            "hook_event_name": "SessionStart",
            "source": "startup",
            "model": "   ",
        });
        let WorkerEvent::SessionStart { model, .. } = normalize_hook_event(&blank).unwrap() else {
            panic!("expected SessionStart");
        };
        assert!(model.is_none());
    }

    #[test]
    fn session_start_resume() {
        let raw = json!({
            "session_id": "sess-1",
            "hook_event_name": "SessionStart",
            "source": "resume",
        });
        let WorkerEvent::SessionStart { source, .. } = normalize_hook_event(&raw).unwrap() else {
            panic!("expected SessionStart");
        };
        assert_eq!(source, SessionStartSource::Resume);
    }

    #[test]
    fn session_start_clear() {
        let raw = json!({
            "session_id": "sess-1",
            "hook_event_name": "SessionStart",
            "source": "clear",
        });
        let WorkerEvent::SessionStart { source, .. } = normalize_hook_event(&raw).unwrap() else {
            panic!("expected SessionStart");
        };
        assert_eq!(source, SessionStartSource::Clear);
    }

    #[test]
    fn session_start_unknown_source_defaults_to_other() {
        let raw = json!({
            "session_id": "sess-1",
            "hook_event_name": "SessionStart",
            "source": "weird-future-source",
        });
        let WorkerEvent::SessionStart { source, .. } = normalize_hook_event(&raw).unwrap() else {
            panic!("expected SessionStart");
        };
        assert_eq!(source, SessionStartSource::Other);
    }

    #[test]
    fn user_prompt_submit() {
        let raw = json!({
            "session_id": "sess-1",
            "hook_event_name": "UserPromptSubmit",
            "prompt": "ship the worker event normalizer",
        });
        assert_eq!(
            normalize_hook_event(&raw).unwrap(),
            WorkerEvent::UserPromptSubmit {
                session_id: "sess-1".into(),
                prompt: "ship the worker event normalizer".into(),
            }
        );
    }

    #[test]
    fn pre_tool_use_preserves_tool_input() {
        let raw = json!({
            "session_id": "sess-1",
            "hook_event_name": "PreToolUse",
            "tool_name": "Bash",
            "tool_input": { "command": "ls", "timeout": 5000 },
        });
        let WorkerEvent::PreToolUse {
            tool_name, tool_input, ..
        } = normalize_hook_event(&raw).unwrap()
        else {
            panic!("expected PreToolUse");
        };
        assert_eq!(tool_name, "Bash");
        assert_eq!(tool_input["command"], "ls");
        assert_eq!(tool_input["timeout"], 5000);
    }

    #[test]
    fn post_tool_use_preserves_input_and_response() {
        let raw = json!({
            "session_id": "sess-1",
            "hook_event_name": "PostToolUse",
            "tool_name": "Read",
            "tool_input": { "file_path": "/tmp/x" },
            "tool_response": { "content": "hello" },
        });
        let WorkerEvent::PostToolUse {
            tool_name,
            tool_input,
            tool_response,
            ..
        } = normalize_hook_event(&raw).unwrap()
        else {
            panic!("expected PostToolUse");
        };
        assert_eq!(tool_name, "Read");
        assert_eq!(tool_input["file_path"], "/tmp/x");
        assert_eq!(tool_response["content"], "hello");
    }

    #[test]
    fn post_tool_batch_is_its_own_event_and_keeps_agent_id() {
        let raw = json!({
            "session_id": "sess-1",
            "hook_event_name": "PostToolBatch",
            "agent_id": "child",
        });
        assert_eq!(
            normalize_hook_event(&raw).unwrap(),
            WorkerEvent::PostToolBatch {
                session_id: "sess-1".into(),
                agent_id: Some("child".into()),
            }
        );
        assert_eq!(hook_agent_id(&raw).as_deref(), Some("child"));
        let main = json!({
            "session_id": "sess-1",
            "hook_event_name": "PostToolBatch",
        });
        assert_eq!(
            normalize_hook_event(&main).unwrap(),
            WorkerEvent::PostToolBatch {
                session_id: "sess-1".into(),
                agent_id: None,
            }
        );
    }

    #[test]
    fn failed_and_denied_hooks_close_as_error_posts() {
        for name in ["PostToolUseFailure", "PermissionDenied"] {
            let raw = json!({
                "session_id": "sess-1",
                "hook_event_name": name,
                "tool_name": "Bash",
                "tool_input": { "command": "false" },
                "error": "denied",
            });
            let WorkerEvent::PostToolUse {
                session_id,
                tool_name,
                tool_input,
                tool_response,
            } = normalize_hook_event(&raw).unwrap()
            else {
                panic!("expected PostToolUse from {name}");
            };
            assert_eq!(session_id, "sess-1");
            assert_eq!(tool_name, "Bash");
            assert_eq!(tool_input["command"], "false");
            assert_eq!(tool_response["is_error"], true);
            assert_eq!(tool_response["terminal_hook"], name);
        }
    }

    #[test]
    fn stop_default_reason_is_completed() {
        let raw = json!({
            "session_id": "sess-1",
            "hook_event_name": "Stop",
            "stop_hook_active": false,
        });
        assert_eq!(
            normalize_hook_event(&raw).unwrap(),
            WorkerEvent::Stop {
                session_id: "sess-1".into(),
                stop_hook_active: false,
                stop_reason: StopReason::Completed,
            }
        );
    }

    #[test]
    fn stop_hook_active_passes_through() {
        let raw = json!({
            "session_id": "sess-1",
            "hook_event_name": "Stop",
            "stop_hook_active": true,
        });
        let WorkerEvent::Stop { stop_hook_active, .. } = normalize_hook_event(&raw).unwrap() else {
            panic!("expected Stop");
        };
        assert!(stop_hook_active);
    }

    #[test]
    fn notification_carries_message() {
        let raw = json!({
            "session_id": "sess-1",
            "hook_event_name": "Notification",
            "message": "Claude needs your permission",
        });
        assert_eq!(
            normalize_hook_event(&raw).unwrap(),
            WorkerEvent::Notification {
                session_id: "sess-1".into(),
                message: "Claude needs your permission".into(),
            }
        );
    }

    #[test]
    fn session_end_carries_reason() {
        let raw = json!({
            "session_id": "sess-1",
            "hook_event_name": "SessionEnd",
            "reason": "exit",
        });
        assert_eq!(
            normalize_hook_event(&raw).unwrap(),
            WorkerEvent::SessionEnd {
                session_id: "sess-1".into(),
                reason: "exit".into(),
            }
        );
    }

    #[test]
    fn thread_id_is_accepted_as_session_identity() {
        let raw = json!({
            "thread_id": "thread-1",
            "hook_event_name": "Stop",
            "stop_hook_active": false,
        });
        let WorkerEvent::Stop { session_id, .. } = normalize_hook_event(&raw).unwrap() else {
            panic!("expected Stop");
        };
        assert_eq!(session_id, "thread-1");
    }

    /// Pins the equivalence the trap in this task calls out explicitly: a
    /// driver reporting the same identity as `session_id` on one channel
    /// and `thread_id` on another must normalize to the same value, not two
    /// different sessions.
    #[test]
    fn session_id_and_thread_id_normalize_to_the_same_identity() {
        let via_session_id = json!({
            "session_id": "shared-identity",
            "hook_event_name": "Stop",
            "stop_hook_active": false,
        });
        let via_thread_id = json!({
            "thread_id": "shared-identity",
            "hook_event_name": "Stop",
            "stop_hook_active": false,
        });
        assert_eq!(
            normalize_hook_event(&via_session_id).unwrap(),
            normalize_hook_event(&via_thread_id).unwrap()
        );
    }

    #[test]
    fn session_id_wins_when_both_keys_are_present() {
        let raw = json!({
            "session_id": "sess-1",
            "thread_id": "thread-1",
            "hook_event_name": "Stop",
            "stop_hook_active": false,
        });
        let WorkerEvent::Stop { session_id, .. } = normalize_hook_event(&raw).unwrap() else {
            panic!("expected Stop");
        };
        assert_eq!(session_id, "sess-1");
    }

    #[test]
    fn missing_session_id_errors() {
        let raw = json!({ "hook_event_name": "Stop" });
        assert!(matches!(
            normalize_hook_event(&raw),
            Err(NormalizeError::MissingField("session_id"))
        ));
    }

    #[test]
    fn missing_hook_event_name_errors() {
        let raw = json!({ "session_id": "sess-1" });
        assert!(matches!(
            normalize_hook_event(&raw),
            Err(NormalizeError::MissingField("hook_event_name"))
        ));
    }

    #[test]
    fn unknown_event_errors() {
        let raw = json!({
            "session_id": "sess-1",
            "hook_event_name": "WeirdNewHook",
        });
        assert!(matches!(
            normalize_hook_event(&raw),
            Err(NormalizeError::UnknownEvent(name)) if name == "WeirdNewHook"
        ));
    }

    #[test]
    fn non_object_payload_errors() {
        let raw = json!("not an object");
        assert!(matches!(normalize_hook_event(&raw), Err(NormalizeError::Malformed(_))));
    }

    #[test]
    fn worker_event_round_trips_through_json() {
        let original = WorkerEvent::Stop {
            session_id: "sess-1".into(),
            stop_hook_active: false,
            stop_reason: StopReason::AwaitingInput,
        };
        let serialized = serde_json::to_string(&original).unwrap();
        let parsed: WorkerEvent = serde_json::from_str(&serialized).unwrap();
        assert_eq!(parsed, original);
    }
}
