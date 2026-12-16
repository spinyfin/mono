//! ACP role projection with legacy Codex rollout support for standalone readers.

use super::progress::{JournalState, frame, record, text_blocks};
use crate::{AgentDriver, TranscriptSessionNormalizer};
use boss_acp_client::journal::Direction;
use serde_json::{Value, json};

pub struct OpencodeTranscriptSession {
    state: JournalState,
    legacy: Box<dyn TranscriptSessionNormalizer>,
}

impl Default for OpencodeTranscriptSession {
    fn default() -> Self {
        Self {
            state: JournalState::default(),
            legacy: crate::CodexDriver::default()
                .transcript_session()
                .expect("Codex transcript session"),
        }
    }
}

impl TranscriptSessionNormalizer for OpencodeTranscriptSession {
    fn normalize_transcript_entry(&mut self, raw: Value) -> Value {
        if raw.get("line").is_none() {
            return self.legacy.normalize_transcript_entry(raw);
        }
        let Ok(frame) = frame(&raw) else {
            return Value::Null;
        };
        let Ok(record) = record(&raw) else {
            return Value::Null;
        };
        let events = self.state.decode(&raw).unwrap_or_default();
        let update = &frame["params"]["update"];
        let mut entry = if record.dir == Direction::ToAgent && frame["method"] == "session/prompt" {
            json!({"type": "user", "content": [{"type": "text", "text": text_blocks(&frame["params"]["prompt"])}]})
        } else if record.dir == Direction::FromAgent && frame["method"] == "session/update" {
            match update["sessionUpdate"].as_str().unwrap_or_default() {
                "agent_message_chunk" => {
                    json!({"type": "assistant", "content": [{"type": "text", "text": update["content"]["text"]}]})
                }
                "agent_thought_chunk" => {
                    json!({"type": "assistant", "content": [{"type": "thinking", "thinking": update["content"]["text"]}]})
                }
                _ => Value::Null,
            }
        } else if record.dir == Direction::FromAgent && frame.get("error").is_some() {
            json!({"type": "system", "is_error": true, "message": crate::redact_diagnostic(&frame["error"].to_string())})
        } else {
            Value::Null
        };
        for event in events {
            match event {
                boss_protocol::WorkerEvent::PreToolUse {
                    tool_name, tool_input, ..
                } => {
                    entry = json!({"type": "assistant", "content": [{"type": "tool_use", "id": update["toolCallId"], "name": tool_name, "input": tool_input}]});
                }
                boss_protocol::WorkerEvent::PostToolUse {
                    tool_name,
                    tool_input,
                    tool_response,
                    ..
                } => {
                    entry = json!({"type": "tool_result", "tool_use_id": update["toolCallId"], "tool_name": tool_name,
                        "tool_input": tool_input, "content": tool_response["stdout"], "tool_result": {"content": tool_response["stdout"]},
                        "exit_code": tool_response["exit_code"], "is_error": tool_response["is_error"]});
                }
                _ => {}
            }
        }
        if entry.is_object() {
            // Canonical transcript parsing reads `timestamp` as a string.
            if let Some(timestamp) = i64::try_from(record.ts_ms)
                .ok()
                .and_then(chrono::DateTime::from_timestamp_millis)
            {
                entry["timestamp"] = json!(timestamp.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
            }
        }
        entry
    }
}
