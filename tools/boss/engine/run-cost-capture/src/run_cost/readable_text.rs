//! Tracks whether any non-whitespace assistant message text arrived in a
//! run's parent transcript or ACP wire journal.
//!
//! Reasoning/thought chunks and tool calls count as assistant turn activity
//! (`saw_assistant_output = true`), never as readable message text: a run
//! whose assistant turns contain only blank `"\n\n"` message chunks,
//! thoughts, and tool calls records `Some(false)`, while a transcript with no
//! observed assistant output yet (or a lost journal where only a usage sidecar
//! remains) records `None`.

use std::path::Path;

use serde_json::Value;

use super::SYNTHETIC_MODEL;

#[derive(Debug, Clone, Default)]
pub(super) struct ReadableTextTracker {
    acp_root_session: Option<String>,
    saw_assistant_output: bool,
    saw_readable_text: bool,
}

impl ReadableTextTracker {
    pub(super) fn ingest(&mut self, path: &Path, value: &Value) {
        if matches!(
            path.file_name().and_then(|name| name.to_str()),
            Some("usage.jsonl" | "usage.json")
        ) {
            return;
        }
        if value.get("line").and_then(Value::as_str).is_some() {
            self.ingest_acp_wire_record(value);
            return;
        }
        if value.get("method").and_then(Value::as_str) == Some("session/update") {
            if let Some(update) = value.pointer("/params/update") {
                self.ingest_acp_update(update);
            }
            return;
        }
        match value.get("type").and_then(Value::as_str) {
            Some("assistant") => self.ingest_claude_assistant(value),
            Some("response_item") => self.ingest_codex_response_item(value),
            Some("event_msg") => self.ingest_codex_event_msg(value),
            Some("PLANNER_RESPONSE") => self.ingest_agy_planner(value),
            _ => {}
        }
    }

    pub(super) fn verdict(&self) -> Option<bool> {
        self.saw_assistant_output.then_some(self.saw_readable_text)
    }

    fn ingest_acp_wire_record(&mut self, record: &Value) {
        if record.get("invalid").is_some_and(|v| !v.is_null()) {
            return;
        }
        if record.get("dir").and_then(Value::as_str) != Some("from_agent") {
            return;
        }
        let Some(line) = record.get("line").and_then(Value::as_str) else {
            return;
        };
        let Ok(frame) = serde_json::from_str::<Value>(line) else {
            return;
        };
        if let Some(session_id) = frame
            .pointer("/result/sessionId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            self.acp_root_session.get_or_insert_with(|| session_id.to_owned());
            return;
        }
        if frame.get("method").and_then(Value::as_str) == Some("session/update") {
            let session_id = frame.pointer("/params/sessionId").and_then(Value::as_str);
            let is_root = match (&self.acp_root_session, session_id) {
                (Some(root), Some(sid)) => root == sid,
                _ => true,
            };
            if !is_root {
                return;
            }
            if let Some(update) = frame.pointer("/params/update") {
                self.ingest_acp_update(update);
            }
        } else if frame.get("method").is_none() && frame.pointer("/result/stopReason").is_some() {
            self.saw_assistant_output = true;
        }
    }

    fn ingest_acp_update(&mut self, update: &Value) {
        match update.get("sessionUpdate").and_then(Value::as_str) {
            Some("agent_message_chunk") => {
                self.saw_assistant_output = true;
                if update
                    .pointer("/content/text")
                    .and_then(Value::as_str)
                    .is_some_and(has_non_whitespace)
                {
                    self.saw_readable_text = true;
                }
            }
            Some("agent_thought_chunk" | "tool_call" | "tool_call_update" | "turn_completed") => {
                self.saw_assistant_output = true;
            }
            _ => {}
        }
    }

    fn ingest_claude_assistant(&mut self, value: &Value) {
        if value.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            return;
        }
        let model = value
            .pointer("/message/model")
            .or_else(|| value.get("model"))
            .and_then(Value::as_str)
            .map(str::trim);
        if model == Some(SYNTHETIC_MODEL) {
            return;
        }
        let content = value.pointer("/message/content").or_else(|| value.get("content"));
        let Some(blocks) = content.and_then(Value::as_array) else {
            return;
        };
        self.saw_assistant_output = true;
        if blocks.iter().any(|block| {
            block.get("type").and_then(Value::as_str).unwrap_or("text") == "text"
                && block
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(has_non_whitespace)
        }) {
            self.saw_readable_text = true;
        }
    }

    fn ingest_codex_response_item(&mut self, value: &Value) {
        let Some(payload) = value.get("payload").and_then(Value::as_object) else {
            return;
        };
        match payload.get("type").and_then(Value::as_str) {
            Some("message") if payload.get("role").and_then(Value::as_str) == Some("assistant") => {
                self.saw_assistant_output = true;
                if payload.get("content").and_then(Value::as_array).is_some_and(|blocks| {
                    blocks.iter().any(|block| {
                        matches!(block.get("type").and_then(Value::as_str), Some("output_text" | "text"))
                            && block
                                .get("text")
                                .and_then(Value::as_str)
                                .is_some_and(has_non_whitespace)
                    })
                }) {
                    self.saw_readable_text = true;
                }
            }
            Some("function_call" | "custom_tool_call" | "reasoning") => {
                self.saw_assistant_output = true;
            }
            _ => {}
        }
    }

    fn ingest_codex_event_msg(&mut self, value: &Value) {
        if value.pointer("/payload/type").and_then(Value::as_str) == Some("agent_message") {
            self.saw_assistant_output = true;
            if value
                .pointer("/payload/message")
                .and_then(Value::as_str)
                .is_some_and(has_non_whitespace)
            {
                self.saw_readable_text = true;
            }
        }
    }

    fn ingest_agy_planner(&mut self, value: &Value) {
        let status = value.get("status").and_then(Value::as_str);
        if status.is_some_and(|s| s != "DONE")
            && value.get("input_tokens").is_none()
            && value.get("output_tokens").is_none()
        {
            return;
        }
        if let Some(response) = value.get("response").and_then(Value::as_str) {
            self.saw_assistant_output = true;
            if has_non_whitespace(response) {
                self.saw_readable_text = true;
            }
        } else if value.get("tool_calls").is_some()
            || value.get("toolCalls").is_some()
            || value.get("output_tokens").is_some()
        {
            self.saw_assistant_output = true;
        }
    }
}

fn has_non_whitespace(text: &str) -> bool {
    !text.trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn wire(seq: u64, dir: &str, frame: Value) -> Value {
        json!({
            "seq": seq,
            "ts_ms": 1_798_266_384_000_u64 + seq,
            "dir": dir,
            "line": frame.to_string(),
        })
    }

    #[test]
    fn blank_only_acp_journal_records_false_and_readable_chunk_flips_to_true() {
        let path = Path::new("/tmp/acp-journal.jsonl");
        let mut tracker = ReadableTextTracker::default();
        assert_eq!(tracker.verdict(), None, "before assistant activity, arrival is unknown");

        tracker.ingest(
            path,
            &wire(
                1,
                "to_agent",
                json!({"jsonrpc": "2.0", "id": 1, "method": "session/new", "params": {"cwd": "/ws"}}),
            ),
        );
        tracker.ingest(
            path,
            &wire(
                2,
                "from_agent",
                json!({"jsonrpc": "2.0", "id": 1, "result": {"sessionId": "ses_root"}}),
            ),
        );
        assert_eq!(tracker.verdict(), None, "handshake alone is not assistant output");

        // Five blank two-newline chunks and tool calls, matching the silent Bedrock recordings.
        for seq in 3..8 {
            tracker.ingest(
                path,
                &wire(
                    seq,
                    "from_agent",
                    json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": "ses_root",
                            "update": {
                                "sessionUpdate": "agent_message_chunk",
                                "messageId": format!("msg_{seq}"),
                                "content": {"type": "text", "text": "\n\n"}
                            }
                        }
                    }),
                ),
            );
        }
        tracker.ingest(
            path,
            &wire(
                8,
                "from_agent",
                json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": "ses_root",
                        "update": {
                            "sessionUpdate": "tool_call",
                            "toolCallId": "call_1",
                            "title": "bash",
                            "status": "completed",
                            "rawInput": {"command": "pwd"}
                        }
                    }
                }),
            ),
        );
        // Subagent child prose must not count as root worker communication.
        tracker.ingest(
            path,
            &wire(
                9,
                "from_agent",
                json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": "ses_child",
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "messageId": "msg_child",
                            "content": {"type": "text", "text": "subagent internal output"}
                        }
                    }
                }),
            ),
        );
        assert_eq!(
            tracker.verdict(),
            Some(false),
            "blank-only root messages and tool calls must record readable_text_arrived=false"
        );

        // Once a root readable chunk arrives, verdict becomes Some(true).
        tracker.ingest(
            path,
            &wire(
                10,
                "from_agent",
                json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": "ses_root",
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "messageId": "msg_final",
                            "content": {"type": "text", "text": "Completed checks."}
                        }
                    }
                }),
            ),
        );
        assert_eq!(tracker.verdict(), Some(true));
    }

    #[test]
    fn usage_sidecars_leave_verdict_unknown() {
        let mut tracker = ReadableTextTracker::default();
        tracker.ingest(
            Path::new("/tmp/usage.jsonl"),
            &json!({"session_id": "s", "message_id": "m", "part_id": "p", "input_tokens": 10, "output_tokens": 5}),
        );
        assert_eq!(tracker.verdict(), None);
    }
}
