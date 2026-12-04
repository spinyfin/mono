//! Turn timing from driver records, never from execution or capture wall time.
//!
//! Claude print sessions omit `system/turn_duration`: use the user prompt and
//! terminal assistant timestamps. Codex interruptions emit `turn_aborted`
//! rather than `task_complete`; pair that boundary with `task_started`.
//! Native durations supersede timestamp-derived durations for the same turn.

use std::collections::BTreeMap;

use serde_json::Value;

use super::{ClaudeRecord, decode_claude_record, nonnegative_i64};

#[derive(Debug, Clone, Default)]
pub(super) struct Turn {
    start: Option<i64>,
    duration: Option<i64>,
    native: bool,
    closed: bool,
}

#[derive(Debug, Default, bon::Builder)]
#[builder(on(String, into))]
pub(super) struct ActiveTime {
    turns: BTreeMap<String, Turn>,
    claude: Option<String>,
    codex: Option<String>,
    anonymous: i64,
    saw_anonymous: bool,
    claude_native_keys: BTreeMap<String, String>,
}

impl ActiveTime {
    pub(super) fn ingest(&mut self, value: &Value) {
        match value.get("type").and_then(Value::as_str) {
            Some("user") => self.claude_user(value),
            Some("assistant")
                if matches!(
                    value.pointer("/message/stop_reason").and_then(Value::as_str),
                    Some("end_turn" | "stop_sequence")
                ) =>
            {
                if let Some(id) = self.claude.clone() {
                    self.close(&id, value, None);
                }
            }
            Some("system") if value.get("subtype").and_then(Value::as_str) == Some("turn_duration") => {
                let Some(ClaudeRecord::TurnDuration {
                    key: native_id,
                    duration_ms: duration,
                    ..
                }) = decode_claude_record(value)
                else {
                    return;
                };
                let key = native_id
                    .as_ref()
                    .and_then(|id| self.claude_native_keys.get(id))
                    .cloned()
                    .or_else(|| self.claude.clone())
                    .or_else(|| native_id.as_ref().map(|id| format!("claude:{id}")));
                if let Some(key) = key {
                    if let Some(native_id) = native_id {
                        self.claude_native_keys.insert(native_id, key.clone());
                    }
                    self.close(&key, value, Some(duration));
                } else {
                    self.anonymous = self.anonymous.saturating_add(duration);
                    self.saw_anonymous = true;
                }
            }
            Some("event_msg") => self.codex_event(value),
            _ => {}
        }
    }

    fn claude_user(&mut self, value: &Value) {
        let Some(content) = value.pointer("/message/content") else {
            return;
        };
        // Tool replies and injected context are not inbound turns.
        if value.get("isMeta").and_then(Value::as_bool) == Some(true)
            || content.as_array().is_some_and(|blocks| {
                blocks
                    .iter()
                    .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
            })
        {
            return;
        }
        let interrupted = |text: &str| text.starts_with("[Request interrupted by user");
        if content.as_str().is_some_and(interrupted)
            || content.as_array().is_some_and(|blocks| {
                blocks
                    .iter()
                    .any(|block| block.get("text").and_then(Value::as_str).is_some_and(interrupted))
            })
        {
            if let Some(id) = self.claude.clone() {
                self.close(&id, value, None);
            }
            return;
        }
        if let Some(id) = value.get("uuid").and_then(Value::as_str) {
            let key = format!("claude:{id}");
            self.start(&key, value);
            self.claude = Some(key);
        }
    }

    fn codex_event(&mut self, value: &Value) {
        let kind = value.pointer("/payload/type").and_then(Value::as_str);
        if !matches!(kind, Some("task_started" | "task_complete" | "turn_aborted")) {
            return;
        }
        let key = value
            .pointer("/payload/turn_id")
            .and_then(Value::as_str)
            .map(|id| format!("codex:{id}"))
            .or_else(|| self.codex.clone());
        let Some(key) = key else { return };
        if kind == Some("task_started") {
            self.start(&key, value);
            self.codex = Some(key);
        } else {
            self.close(
                &key,
                value,
                value.pointer("/payload/duration_ms").and_then(nonnegative_i64),
            );
        }
    }

    fn start(&mut self, id: &str, value: &Value) {
        let turn = self.turns.entry(id.to_owned()).or_default();
        if turn.start.is_none() {
            turn.start = timestamp_ms(value);
        }
    }

    fn close(&mut self, id: &str, value: &Value, native: Option<i64>) {
        let turn = self.turns.entry(id.to_owned()).or_default();
        turn.closed = true;
        if let Some(duration) = native {
            turn.duration = Some(duration);
            turn.native = true;
        } else if !turn.native {
            let duration = turn
                .start
                .zip(timestamp_ms(value))
                .and_then(|(start, end)| end.checked_sub(start).filter(|duration| *duration >= 0));
            if duration.is_some() {
                turn.duration = duration;
            }
        }
    }

    pub(super) fn has_open_turn(&self) -> bool {
        // An older truncated turn cannot still be running after the driver
        // has started a newer one. Only interrupt the current turn at teardown.
        self.claude
            .iter()
            .chain(self.codex.iter())
            .filter_map(|id| self.turns.get(id))
            .any(|turn| !turn.closed)
    }

    pub(super) fn total(&self) -> Option<i64> {
        let measured = self
            .turns
            .values()
            .filter_map(|turn| turn.duration.filter(|_| turn.closed));
        if measured.clone().next().is_none() && !self.saw_anonymous {
            return None;
        }
        Some(measured.fold(self.anonymous, i64::saturating_add))
    }

    pub(super) fn merge_from(&mut self, other: &Self) {
        self.turns.extend(other.turns.clone());
        self.anonymous = self.anonymous.saturating_add(other.anonymous);
        self.saw_anonymous |= other.saw_anonymous;
    }
}

fn timestamp_ms(value: &Value) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value.get("timestamp")?.as_str()?)
        .ok()
        .map(|time| time.timestamp_millis())
}
