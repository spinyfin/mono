//! ACP role projection with legacy Codex rollout support for standalone readers.

use super::progress::{JournalState, frame, record, text_blocks};
use crate::{AgentDriver, TranscriptSessionNormalizer};
use boss_acp_client::journal::Direction;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChunkStreamKind {
    Message,
    Thought,
}

struct ActiveChunkStream {
    id: String,
    kind: ChunkStreamKind,
    message_id: Option<String>,
    started_ts_ms: u64,
    text: String,
}

pub struct OpencodeTranscriptSession {
    state: JournalState,
    legacy: Box<dyn TranscriptSessionNormalizer>,
    announced: HashSet<String>,
    streams: HashMap<String, ActiveChunkStream>,
    next_stream_seq: u64,
}

impl Default for OpencodeTranscriptSession {
    fn default() -> Self {
        Self {
            state: JournalState::default(),
            announced: HashSet::new(),
            streams: HashMap::new(),
            next_stream_seq: 0,
            legacy: crate::CodexDriver::default()
                .transcript_session()
                .expect("Codex transcript session"),
        }
    }
}

impl OpencodeTranscriptSession {
    fn push_chunk(
        &mut self,
        session_id: &str,
        kind: ChunkStreamKind,
        message_id: Option<&str>,
        chunk_text: &str,
        ts_ms: u64,
    ) -> (Value, u64) {
        let incoming_id = message_id.filter(|id| !id.is_empty()).map(str::to_owned);
        let reset = match self.streams.get(session_id) {
            None => true,
            Some(active) if active.kind != kind => true,
            Some(active) => match (&active.message_id, &incoming_id) {
                (Some(prev), Some(next)) => prev != next,
                _ => false,
            },
        };
        if reset {
            self.next_stream_seq += 1;
            let prefix = match kind {
                ChunkStreamKind::Message => "msg",
                ChunkStreamKind::Thought => "thought",
            };
            self.streams.insert(
                session_id.to_owned(),
                ActiveChunkStream {
                    id: format!("{prefix}:{session_id}:{}", self.next_stream_seq),
                    kind,
                    message_id: incoming_id,
                    started_ts_ms: ts_ms,
                    text: String::new(),
                },
            );
        } else if let Some(active) = self.streams.get_mut(session_id)
            && active.message_id.is_none()
        {
            active.message_id = incoming_id;
        }

        let active = self.streams.get_mut(session_id).expect("stream just inserted");
        active.text.push_str(chunk_text);
        let started_ts_ms = active.started_ts_ms;
        if active.text.trim().is_empty() {
            return (Value::Null, started_ts_ms);
        }
        let entry = match kind {
            ChunkStreamKind::Message => json!({
                "type": "assistant",
                "content": [{"type": "text", "id": active.id, "text": active.text}],
            }),
            ChunkStreamKind::Thought => json!({
                "type": "assistant",
                "content": [{"type": "thinking", "id": active.id, "thinking": active.text}],
            }),
        };
        (entry, started_ts_ms)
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
        let session_id = frame["params"]["sessionId"].as_str().unwrap_or_default();
        if self.state.root.is_none() && frame["method"] == "session/update" && !session_id.is_empty() {
            // A tail window (`bossctl agents transcript --lines N`) can omit
            // the opening `session/new` handshake; seed `root` so tool calls
            // in the window still decode and separate surrounding prose.
            self.state.root = Some(session_id.to_owned());
        }
        let events = self.state.decode(&raw, None).unwrap_or_default();
        let update = &frame["params"]["update"];
        let call_id = format!("{session_id}:{}", update["toolCallId"].as_str().unwrap_or_default());
        let mut entry_ts_ms = record.ts_ms;
        let mut entry = if record.dir == Direction::ToAgent && frame["method"] == "session/prompt" {
            self.streams.remove(session_id);
            json!({"type": "user", "content": [{"type": "text", "text": text_blocks(&frame["params"]["prompt"])}]})
        } else if record.dir == Direction::FromAgent && frame["method"] == "session/update" {
            match update["sessionUpdate"].as_str().unwrap_or_default() {
                "agent_message_chunk" => match update["content"]["text"].as_str() {
                    Some(text) => {
                        let (entry, started_ts_ms) = self.push_chunk(
                            session_id,
                            ChunkStreamKind::Message,
                            update["messageId"].as_str(),
                            text,
                            record.ts_ms,
                        );
                        entry_ts_ms = started_ts_ms;
                        entry
                    }
                    None => Value::Null,
                },
                "agent_thought_chunk" => match update["content"]["text"].as_str() {
                    Some(text) => {
                        let (entry, started_ts_ms) = self.push_chunk(
                            session_id,
                            ChunkStreamKind::Thought,
                            update["messageId"].as_str(),
                            text,
                            record.ts_ms,
                        );
                        entry_ts_ms = started_ts_ms;
                        entry
                    }
                    None => Value::Null,
                },
                "tool_call" | "tool_call_update" | "compaction" | "notice" => {
                    self.streams.remove(session_id);
                    Value::Null
                }
                _ => Value::Null,
            }
        } else if record.dir == Direction::FromAgent && frame.get("method").is_none() {
            self.streams.clear();
            if frame.get("error").is_some() {
                json!({"type": "system", "is_error": true, "message": crate::redact_diagnostic(&frame["error"].to_string())})
            } else {
                Value::Null
            }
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
            if let Some(timestamp) = i64::try_from(entry_ts_ms)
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

    #[test]
    fn joins_chunks_by_message_id_keeps_spaces_and_separates_around_tool_calls() {
        let mut session = OpencodeTranscriptSession::default();
        let line_630: Value = serde_json::from_str(
            r#"{"seq":630,"ts_ms":1798266384081,"dir":"from_agent","line":"{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"ses_x\",\"update\":{\"sessionUpdate\":\"agent_message_chunk\",\"messageId\":\"msg_2b107658b001j0XjwO7QMxll8W\",\"content\":{\"type\":\"text\",\"text\":\"` field.\\n- Targeted Baz\"}}}}"} "#
                .trim(),
        )
        .unwrap();
        let line_631: Value = serde_json::from_str(
            r#"{"seq":631,"ts_ms":1798266384092,"dir":"from_agent","line":"{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"ses_x\",\"update\":{\"sessionUpdate\":\"agent_message_chunk\",\"messageId\":\"msg_2b107658b001j0XjwO7QMxll8W\",\"content\":{\"type\":\"text\",\"text\":\"el tests passed; all required Buildkite\"}}}}"} "#
                .trim(),
        )
        .unwrap();

        let first = session.normalize_transcript_entry(line_630);
        let second = session.normalize_transcript_entry(line_631);
        assert_eq!(first["content"][0]["id"], second["content"][0]["id"]);
        assert_eq!(first["timestamp"], "2026-12-26T06:26:24.081Z");
        assert_eq!(second["timestamp"], "2026-12-26T06:26:24.081Z");
        assert_eq!(
            second["content"][0]["text"],
            "` field.\n- Targeted Bazel tests passed; all required Buildkite"
        );

        // Space-only and trailing chunks preserve exact spacing after joining.
        let space_chunk = json!({
            "seq": 632,
            "ts_ms": 1798266384100_u64,
            "dir": Direction::FromAgent,
            "line": json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "ses_x",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "messageId": "msg_2b107658b001j0XjwO7QMxll8W",
                        "content": {"type": "text", "text": " "}
                    }
                }
            })
            .to_string(),
        });
        let third = session.normalize_transcript_entry(space_chunk);
        assert_eq!(third["content"][0]["id"], first["content"][0]["id"]);
        let fourth = session.normalize_transcript_entry(json!({
            "seq": 633,
            "ts_ms": 1798266384135_u64,
            "dir": Direction::FromAgent,
            "line": json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "ses_x",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "messageId": "msg_2b107658b001j0XjwO7QMxll8W",
                        "content": {"type": "text", "text": "checks are green.\n- No findings"}
                    }
                }
            })
            .to_string(),
        }));
        assert_eq!(fourth["content"][0]["id"], first["content"][0]["id"]);
        assert_eq!(
            fourth["content"][0]["text"],
            "` field.\n- Targeted Bazel tests passed; all required Buildkite checks are green.\n- No findings"
        );

        // A tool call separates two messages even when opencode reuses the same messageId.
        let tool = session.normalize_transcript_entry(wire(
            Direction::FromAgent,
            json!({
                "method": "session/update",
                "params": {
                    "sessionId": "ses_x",
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "call-1",
                        "title": "bash",
                        "status": "in_progress",
                        "rawInput": {"command": "pwd"}
                    }
                }
            }),
        ));
        assert_eq!(tool["content"][0]["type"], "tool_use");

        let after_tool = session.normalize_transcript_entry(wire(
            Direction::FromAgent,
            json!({
                "method": "session/update",
                "params": {
                    "sessionId": "ses_x",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "messageId": "msg_2b107658b001j0XjwO7QMxll8W",
                        "content": {"type": "text", "text": "Done."}
                    }
                }
            }),
        ));
        assert_ne!(after_tool["content"][0]["id"], first["content"][0]["id"]);
        assert_eq!(after_tool["content"][0]["text"], "Done.");
    }

    #[test]
    fn blank_chunks_stay_hidden_until_non_whitespace_arrives() {
        let mut session = OpencodeTranscriptSession::default();
        let chunk = |kind: &str, msg_id: &str, text: &str| {
            wire(
                Direction::FromAgent,
                json!({
                    "method": "session/update",
                    "params": {
                        "sessionId": "ses_blank",
                        "update": {
                            "sessionUpdate": kind,
                            "messageId": msg_id,
                            "content": {"type": "text", "text": text}
                        }
                    }
                }),
            )
        };
        assert!(
            session
                .normalize_transcript_entry(chunk("agent_message_chunk", "m1", "\n"))
                .is_null()
        );
        assert!(
            session
                .normalize_transcript_entry(chunk("agent_message_chunk", "m1", "\n"))
                .is_null()
        );
        assert!(
            session
                .normalize_transcript_entry(chunk("agent_thought_chunk", "t1", "\n\n"))
                .is_null()
        );

        // Leading whitespace in a real message survives once words arrive.
        assert!(
            session
                .normalize_transcript_entry(chunk("agent_message_chunk", "m2", "  "))
                .is_null()
        );
        let joined = session.normalize_transcript_entry(chunk("agent_message_chunk", "m2", "indented"));
        assert_eq!(joined["content"][0]["text"], "  indented");
    }
}
