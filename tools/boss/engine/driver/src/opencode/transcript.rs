//! ACP role projection with legacy Codex rollout support for standalone readers.

use super::progress::{JournalState, frame, record, text_blocks};
use crate::{AgentDriver, TranscriptSessionNormalizer};
use boss_acp_client::journal::Direction;
use serde_json::{Value, json};
use std::collections::HashSet;

pub struct OpencodeTranscriptSession {
    state: JournalState,
    legacy: Box<dyn TranscriptSessionNormalizer>,
    announced: HashSet<String>,
}

impl Default for OpencodeTranscriptSession {
    fn default() -> Self {
        Self {
            state: JournalState::default(),
            announced: HashSet::new(),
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
        let call_id = format!(
            "{}:{}",
            frame["params"]["sessionId"].as_str().unwrap_or_default(),
            update["toolCallId"].as_str().unwrap_or_default()
        );
        let mut entry = if record.dir == Direction::ToAgent && frame["method"] == "session/prompt" {
            json!({"type": "user", "content": [{"type": "text", "text": text_blocks(&frame["params"]["prompt"])}]})
        } else if record.dir == Direction::FromAgent && frame["method"] == "session/update" {
            match update["sessionUpdate"].as_str().unwrap_or_default() {
                "agent_message_chunk" if update["content"]["text"].as_str().is_some_and(|s| !s.trim().is_empty()) => {
                    json!({"type": "assistant", "content": [{"type": "text", "text": update["content"]["text"]}]})
                }
                "agent_thought_chunk" if update["content"]["text"].as_str().is_some_and(|s| !s.trim().is_empty()) => {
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
                    // Pending ACP calls have no arguments; status updates may
                    // repeat them. Keep progress events intact, but display a
                    // call only once its arguments have arrived.
                    if !tool_input.as_object().is_some_and(|input| !input.is_empty())
                        || !self.announced.insert(call_id.clone())
                    {
                        continue;
                    }
                    entry = json!({"type": "assistant", "content": [{"type": "tool_use", "id": call_id, "name": tool_name, "input": tool_input}]});
                }
                boss_protocol::WorkerEvent::PostToolUse {
                    tool_name,
                    tool_input,
                    tool_response,
                    ..
                } => {
                    self.announced.remove(&call_id);
                    entry = json!({"type": "tool_result", "tool_use_id": call_id, "tool_name": tool_name,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn wire(direction: Direction, frame: Value) -> Value {
        json!({"seq": 1, "ts_ms": 1000, "dir": direction, "line": frame.to_string()})
    }

    #[test]
    fn updates_wait_for_arguments_and_keep_parallel_results_identified() {
        let mut session = OpencodeTranscriptSession::default();
        session.normalize_transcript_entry(wire(Direction::ToAgent, json!({"id": 1, "method": "session/new"})));
        session.normalize_transcript_entry(wire(
            Direction::FromAgent,
            json!({"id": 1, "result": {"sessionId": "root"}}),
        ));
        let mut update = |session_id: &str, value: Value| {
            session.normalize_transcript_entry(wire(
                Direction::FromAgent,
                json!({"method": "session/update", "params": {"sessionId": session_id, "update": value}}),
            ))
        };
        for kind in ["agent_message_chunk", "agent_thought_chunk"] {
            assert!(update("root", json!({"sessionUpdate": kind, "content": {"text": ""}})).is_null());
        }
        assert!(update("root", json!({"sessionUpdate": "tool_call", "toolCallId": "call", "title": "write", "kind": "edit", "status": "pending", "rawInput": {}})).is_null());
        let args = json!({"sessionUpdate": "tool_call_update", "toolCallId": "call", "title": "Write file", "status": "in_progress", "rawInput": {"filePath": "/workspace/a.txt", "content": "hello"}});
        let call = update("root", args.clone());
        assert_eq!(call["content"][0]["name"], "Write");
        assert_eq!(call["content"][0]["input"]["file_path"], "/workspace/a.txt");
        assert!(update("root", args).is_null());
        let child = update(
            "child",
            json!({"sessionUpdate": "tool_call", "toolCallId": "call", "title": "bash", "rawInput": {"command": "pnpm --version"}}),
        );
        assert_ne!(child["content"][0]["id"], call["content"][0]["id"]);
        let child_result = update(
            "child",
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "call", "status": "failed", "content": [{"content": {"text": "guard refused"}}]}),
        );
        assert_eq!(child_result["tool_use_id"], child["content"][0]["id"]);
        assert_eq!(child_result["tool_input"]["command"], "pnpm --version");
        assert_eq!(child_result["is_error"], true);
        let result = update(
            "root",
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "call", "status": "completed", "rawOutput": {"output": "written"}}),
        );
        assert_eq!(result["tool_use_id"], call["content"][0]["id"]);
        assert_eq!(result["content"], "written");
    }
}
