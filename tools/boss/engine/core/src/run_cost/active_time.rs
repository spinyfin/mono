//! Turn timing from driver records, never from execution or capture wall time.
//!
//! Claude print sessions omit `system/turn_duration`: use the user prompt and
//! terminal assistant timestamps. Codex interruptions emit `turn_aborted`
//! rather than `task_complete`; pair that boundary with `task_started`.
//! Native durations supersede timestamp-derived durations for the same turn.

use std::collections::BTreeMap;

use serde_json::Value;

use super::{ClaudeRecord, decode_claude_record, nonnegative_i64};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum TurnState {
    #[default]
    Open,
    /// Closed by a Claude assistant `end_turn`/`stop_sequence` row; in TUI
    /// mode a native `system/turn_duration` row may follow shortly.
    ClosedAwaitingNative,
    /// Closed with a final duration (native record, interrupt marker, or Codex boundary).
    ClosedFinal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnSettlement {
    /// No open turn and no pending native `turn_duration` record.
    Settled,
    /// Latest Claude turn closed via assistant `end_turn`/`stop_sequence`
    /// without a native `system/turn_duration` yet; a live pane may flush it shortly.
    AwaitingClaudeNative,
    /// Latest turn has an emitted start without a closing boundary.
    Open {
        /// Newest RFC3339 timestamp observed on any transcript record, if any.
        last_timestamp_ms: Option<i64>,
    },
}

#[derive(Debug, Clone, Default)]
pub(super) struct Turn {
    start: Option<i64>,
    duration: Option<i64>,
    native: bool,
    state: TurnState,
}

#[derive(Debug, Default)]
struct ClaudeState {
    current_turn: Option<String>,
    native_keys: BTreeMap<String, String>,
}

#[derive(Debug, Default)]
struct CurrentTurns {
    claude: ClaudeState,
    codex: Option<String>,
    agy: Option<String>,
}

#[derive(Debug, Default)]
pub(super) struct ActiveTime {
    turns: BTreeMap<String, Turn>,
    current: CurrentTurns,
    anonymous: Option<i64>,
    last_timestamp_ms: Option<i64>,
}

impl ActiveTime {
    pub(super) fn ingest(&mut self, value: &Value) {
        if let Some(ts) = timestamp_ms(value) {
            self.last_timestamp_ms = Some(self.last_timestamp_ms.map_or(ts, |prev| prev.max(ts)));
        }
        match value.get("type").and_then(Value::as_str) {
            Some("user") => self.claude_user(value),
            Some("assistant")
                if matches!(
                    value.pointer("/message/stop_reason").and_then(Value::as_str),
                    Some("end_turn" | "stop_sequence")
                ) =>
            {
                if let Some(id) = self.current.claude.current_turn.clone() {
                    self.close(&id, value, None, TurnState::ClosedAwaitingNative);
                }
            }
            Some("system") if value.get("subtype").and_then(Value::as_str) == Some("turn_duration") => {
                self.claude_turn_duration(value);
            }
            Some("event_msg") => self.codex_event(value),
            Some("USER_INPUT") => self.agy_user(value),
            Some("PLANNER_RESPONSE") => self.agy_planner(value),
            _ => {}
        }
    }

    fn claude_turn_duration(&mut self, value: &Value) {
        let Some(ClaudeRecord::TurnDuration {
            key: native_id,
            duration_ms: duration,
            ..
        }) = decode_claude_record(value)
        else {
            return;
        };
        let key = if let Some(ref id) = native_id {
            if let Some(existing) = self.current.claude.native_keys.get(id) {
                Some(existing.clone())
            } else {
                let candidate = self
                    .current
                    .claude
                    .current_turn
                    .as_ref()
                    .filter(|turn_key| !self.turns.get(turn_key.as_str()).is_some_and(|turn| turn.native));
                let key = candidate.cloned().unwrap_or_else(|| format!("claude:{id}"));
                self.current.claude.native_keys.insert(id.clone(), key.clone());
                Some(key)
            }
        } else {
            self.current
                .claude
                .current_turn
                .as_ref()
                .filter(|turn_key| !self.turns.get(turn_key.as_str()).is_some_and(|turn| turn.native))
                .cloned()
        };
        if let Some(key) = key {
            self.close(&key, value, Some(duration), TurnState::ClosedFinal);
        } else {
            self.anonymous = Some(self.anonymous.unwrap_or(0).saturating_add(duration));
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
            if let Some(id) = self.current.claude.current_turn.clone() {
                self.close(&id, value, None, TurnState::ClosedFinal);
            }
            return;
        }
        if let Some(id) = value.get("uuid").and_then(Value::as_str) {
            let key = format!("claude:{id}");
            self.start(&key, value);
            self.current.claude.current_turn = Some(key);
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
            .or_else(|| self.current.codex.clone());
        let Some(key) = key else { return };
        if kind == Some("task_started") {
            self.start(&key, value);
            self.current.codex = Some(key);
        } else {
            self.close(
                &key,
                value,
                value.pointer("/payload/duration_ms").and_then(nonnegative_i64),
                TurnState::ClosedFinal,
            );
        }
    }

    fn agy_user(&mut self, value: &Value) {
        let index = value.get("step_index").and_then(nonnegative_i64).unwrap_or(0);
        let key = format!("agy:{index}");
        self.start(&key, value);
        self.current.agy = Some(key);
    }

    fn agy_planner(&mut self, value: &Value) {
        if value
            .get("source")
            .and_then(Value::as_str)
            .is_some_and(|source| source != "MODEL")
        {
            return;
        }
        let status = value.get("status").and_then(Value::as_str).unwrap_or("");
        let terminal = status.eq_ignore_ascii_case("DONE")
            || status.eq_ignore_ascii_case("CANCELED")
            || status.eq_ignore_ascii_case("CANCELLED")
            || status.eq_ignore_ascii_case("ERROR");
        let key = self.current.agy.clone().unwrap_or_else(|| {
            let index = value.get("step_index").and_then(nonnegative_i64).unwrap_or(0);
            format!("agy:{index}")
        });
        if terminal {
            self.close(&key, value, None, TurnState::ClosedFinal);
            self.current.agy = Some(key);
        } else {
            self.start(&key, value);
            self.current.agy = Some(key);
        }
    }

    fn start(&mut self, id: &str, value: &Value) {
        let turn = self.turns.entry(id.to_owned()).or_default();
        if turn.start.is_none() {
            turn.start = timestamp_ms(value);
        }
    }

    fn close(&mut self, id: &str, value: &Value, native: Option<i64>, state: TurnState) {
        let turn = self.turns.entry(id.to_owned()).or_default();
        if let Some(duration) = native {
            turn.duration = Some(duration);
            turn.native = true;
            turn.state = TurnState::ClosedFinal;
        } else if !turn.native {
            turn.state = state;
            let duration = turn
                .start
                .zip(timestamp_ms(value))
                .and_then(|(start, end)| end.checked_sub(start).filter(|duration| *duration >= 0));
            if duration.is_some() {
                turn.duration = duration;
            }
        }
    }

    pub(super) fn settlement(&self) -> TurnSettlement {
        // An older truncated turn cannot still be running after the driver
        // has started a newer one. Only inspect the current turn per driver.
        let current_turns = self
            .current
            .claude
            .current_turn
            .iter()
            .chain(self.current.codex.iter())
            .chain(self.current.agy.iter())
            .filter_map(|id| self.turns.get(id));
        if current_turns.clone().any(|turn| turn.state == TurnState::Open) {
            return TurnSettlement::Open {
                last_timestamp_ms: self.last_timestamp_ms,
            };
        }
        if self
            .current
            .claude
            .current_turn
            .as_ref()
            .and_then(|id| self.turns.get(id))
            .is_some_and(|turn| turn.state == TurnState::ClosedAwaitingNative)
        {
            return TurnSettlement::AwaitingClaudeNative;
        }
        TurnSettlement::Settled
    }

    #[cfg(test)]
    pub(super) fn has_open_turn(&self) -> bool {
        matches!(self.settlement(), TurnSettlement::Open { .. })
    }

    pub(super) fn total(&self) -> Option<i64> {
        let mut measured = self
            .turns
            .values()
            .filter_map(|turn| turn.duration.filter(|_| turn.state != TurnState::Open))
            .peekable();
        if measured.peek().is_none() && self.anonymous.is_none() {
            return None;
        }
        Some(measured.fold(self.anonymous.unwrap_or(0), i64::saturating_add))
    }

    pub(super) fn merge_from(&mut self, other: &Self) {
        self.turns.extend(other.turns.clone());
        if let Some(other_anon) = other.anonymous {
            self.anonymous = Some(self.anonymous.unwrap_or(0).saturating_add(other_anon));
        }
        if let Some(other_ts) = other.last_timestamp_ms {
            self.last_timestamp_ms = Some(self.last_timestamp_ms.map_or(other_ts, |prev| prev.max(other_ts)));
        }
    }
}

fn timestamp_ms(value: &Value) -> Option<i64> {
    let raw = value
        .get("timestamp")
        .or_else(|| value.get("created_at"))
        .and_then(Value::as_str)?;
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|time| time.timestamp_millis())
}
