//! Turn timing from driver records, never from execution or capture wall time.
//!
//! Claude print sessions omit `system/turn_duration`: use the user prompt and
//! terminal assistant timestamps. Codex interruptions emit `turn_aborted`
//! rather than `task_complete`; pair that boundary with `task_started`.
//! Native durations supersede timestamp-derived durations for the same turn.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::work::{RunTurnTimingRecord, TurnDurationSource, TurnTimingProvider, TurnTimingStatus};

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

#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
struct Turn {
    provider: Option<TurnTimingProvider>,
    start: Option<i64>,
    end: Option<i64>,
    duration: Option<i64>,
    duration_source: TurnDurationSource,
    parent_turn_id: Option<String>,
    is_nested: bool,
    native: bool,
    state: TurnState,
}

impl Default for Turn {
    fn default() -> Self {
        Self {
            provider: None,
            start: None,
            end: None,
            duration: None,
            duration_source: TurnDurationSource::None,
            parent_turn_id: None,
            is_nested: false,
            native: false,
            state: TurnState::Open,
        }
    }
}

#[derive(Debug, Clone)]
struct AnonymousTurn {
    duration: i64,
    end: Option<i64>,
    is_nested: bool,
}

#[derive(Debug, Clone)]
struct TurnMeta {
    provider: Option<TurnTimingProvider>,
    is_nested: bool,
    parent_turn_id: Option<String>,
}

impl TurnMeta {
    fn claude(value: &Value) -> Self {
        Self {
            provider: Some(TurnTimingProvider::Claude),
            is_nested: value.get("isSidechain").and_then(Value::as_bool) == Some(true),
            parent_turn_id: None,
        }
    }

    fn agy() -> Self {
        Self {
            provider: None,
            is_nested: false,
            parent_turn_id: None,
        }
    }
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
    anonymous_turns: Vec<AnonymousTurn>,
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
                    self.close(
                        &id,
                        TurnMeta::claude(value),
                        value,
                        None,
                        TurnState::ClosedAwaitingNative,
                    );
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
        let is_nested = value.get("isSidechain").and_then(Value::as_bool) == Some(true);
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
            self.close(
                &key,
                TurnMeta::claude(value),
                value,
                Some(duration),
                TurnState::ClosedFinal,
            );
        } else {
            self.anonymous_turns.push(AnonymousTurn {
                duration,
                end: timestamp_ms(value),
                is_nested,
            });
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
        let meta = TurnMeta::claude(value);
        let interrupted = |text: &str| text.starts_with("[Request interrupted by user");
        if content.as_str().is_some_and(interrupted)
            || content.as_array().is_some_and(|blocks| {
                blocks
                    .iter()
                    .any(|block| block.get("text").and_then(Value::as_str).is_some_and(interrupted))
            })
        {
            if let Some(id) = self.current.claude.current_turn.clone() {
                self.close(&id, meta, value, None, TurnState::ClosedFinal);
            }
            return;
        }
        if let Some(id) = value.get("uuid").and_then(Value::as_str) {
            let key = format!("claude:{id}");
            self.start(&key, meta, value);
            self.current.claude.current_turn = Some(key);
        }
    }

    fn codex_event(&mut self, value: &Value) {
        let kind = value.pointer("/payload/type").and_then(Value::as_str);
        if !matches!(kind, Some("task_started" | "task_complete" | "turn_aborted")) {
            return;
        }
        let raw_turn_id = value
            .pointer("/payload/turn_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        let key = raw_turn_id
            .map(|id| format!("codex:{id}"))
            .or_else(|| self.current.codex.clone());
        let Some(key) = key else { return };
        let parent_raw = value
            .pointer("/payload/turn_attribution/parent_turn_id")
            .or_else(|| value.pointer("/payload/parent_turn_id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        let parent_turn_id = parent_raw.map(|id| format!("codex:{id}"));
        let root_raw = value
            .pointer("/payload/turn_attribution/root_turn_id")
            .or_else(|| value.pointer("/payload/root_turn_id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        let is_nested =
            parent_turn_id.is_some() || raw_turn_id.zip(root_raw).is_some_and(|(turn_id, root)| root != turn_id);
        let meta = TurnMeta {
            provider: Some(TurnTimingProvider::Codex),
            is_nested,
            parent_turn_id,
        };
        if kind == Some("task_started") {
            self.start(&key, meta, value);
            self.current.codex = Some(key);
        } else {
            self.close(
                &key,
                meta,
                value,
                value.pointer("/payload/duration_ms").and_then(nonnegative_i64),
                TurnState::ClosedFinal,
            );
            // If a nested child turn closes while its recorded parent turn is
            // still open, restore `current.codex` to that parent so settlement
            // reflects the still-open outer turn (without affecting independent
            // sibling turns).
            if self.current.codex.as_deref() == Some(key.as_str())
                && let Some(parent_key) = self.turns.get(&key).and_then(|turn| turn.parent_turn_id.clone())
                && self
                    .turns
                    .get(&parent_key)
                    .is_some_and(|parent| parent.state == TurnState::Open)
            {
                self.current.codex = Some(parent_key);
            }
        }
    }

    fn agy_user(&mut self, value: &Value) {
        let index = value.get("step_index").and_then(nonnegative_i64).unwrap_or(0);
        let key = format!("agy:{index}");
        self.start(&key, TurnMeta::agy(), value);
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
            self.close(&key, TurnMeta::agy(), value, None, TurnState::ClosedFinal);
            self.current.agy = Some(key);
        } else {
            self.start(&key, TurnMeta::agy(), value);
            self.current.agy = Some(key);
        }
    }

    fn start(&mut self, id: &str, meta: TurnMeta, value: &Value) {
        let turn = self.turns.entry(id.to_owned()).or_default();
        if turn.provider.is_none() {
            turn.provider = meta.provider;
        }
        if meta.is_nested {
            turn.is_nested = true;
        }
        if turn.parent_turn_id.is_none() {
            turn.parent_turn_id = meta.parent_turn_id;
        }
        if turn.start.is_none() {
            turn.start = timestamp_ms(value);
        }
    }

    fn close(&mut self, id: &str, meta: TurnMeta, value: &Value, native: Option<i64>, state: TurnState) {
        let turn = self.turns.entry(id.to_owned()).or_default();
        if turn.provider.is_none() {
            turn.provider = meta.provider;
        }
        if meta.is_nested {
            turn.is_nested = true;
        }
        if turn.parent_turn_id.is_none() {
            turn.parent_turn_id = meta.parent_turn_id;
        }
        let event_ts = timestamp_ms(value);
        if let Some(duration) = native {
            if let Some(ts) = event_ts {
                turn.end = Some(ts);
            }
            turn.duration = Some(duration);
            turn.duration_source = TurnDurationSource::Native;
            turn.native = true;
            turn.state = TurnState::ClosedFinal;
        } else if !turn.native {
            if let Some(ts) = event_ts {
                turn.end = Some(ts);
            }
            turn.state = state;
            let duration = turn
                .start
                .zip(event_ts)
                .and_then(|(start, end)| end.checked_sub(start).filter(|duration| *duration >= 0));
            if duration.is_some() {
                turn.duration = duration;
                turn.duration_source = TurnDurationSource::BoundaryFallback;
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
        if measured.peek().is_none() && self.anonymous_turns.is_empty() {
            return None;
        }
        let anonymous_sum = self
            .anonymous_turns
            .iter()
            .fold(0_i64, |acc, turn| acc.saturating_add(turn.duration));
        Some(measured.fold(anonymous_sum, i64::saturating_add))
    }

    /// Export durable per-turn timing records for Claude and Codex turns.
    ///
    /// Preserves only provider-emitted boundaries (`start_wall_unix_ms`,
    /// `end_wall_unix_ms`); missing timestamps remain `None` and are never
    /// invented from `duration_ms`. Antigravity turns (`provider == None`) are
    /// skipped because native drivers do not report active turn durations.
    pub(super) fn turn_timing_records(&self, transcript_scope: &str, force_nested: bool) -> Vec<RunTurnTimingRecord> {
        let mut out = Vec::with_capacity(self.turns.len() + self.anonymous_turns.len());
        for (turn_id, turn) in &self.turns {
            let Some(provider) = turn.provider else {
                continue;
            };
            let (status, duration_ms, duration_source) = match turn.state {
                TurnState::Open => (TurnTimingStatus::Open, None, TurnDurationSource::None),
                TurnState::ClosedAwaitingNative | TurnState::ClosedFinal => match turn.duration {
                    Some(duration) => (
                        TurnTimingStatus::ClosedMeasured,
                        Some(duration),
                        match turn.duration_source {
                            TurnDurationSource::None => TurnDurationSource::BoundaryFallback,
                            other => other,
                        },
                    ),
                    None => (TurnTimingStatus::ClosedUntimed, None, TurnDurationSource::None),
                },
            };
            out.push(
                RunTurnTimingRecord::builder()
                    .transcript_scope(transcript_scope)
                    .turn_id(turn_id)
                    .provider(provider)
                    .maybe_parent_turn_id(turn.parent_turn_id.clone())
                    .is_nested(force_nested || turn.is_nested)
                    .status(status)
                    .maybe_duration_ms(duration_ms)
                    .duration_source(duration_source)
                    .maybe_start_wall_unix_ms(turn.start)
                    .maybe_end_wall_unix_ms(turn.end)
                    .build(),
            );
        }
        for (idx, anon) in self.anonymous_turns.iter().enumerate() {
            out.push(
                RunTurnTimingRecord::builder()
                    .transcript_scope(transcript_scope)
                    .turn_id(format!("claude:anon:{idx}"))
                    .provider(TurnTimingProvider::Claude)
                    .is_nested(force_nested || anon.is_nested)
                    .status(TurnTimingStatus::ClosedMeasured)
                    .duration_ms(anon.duration)
                    .duration_source(TurnDurationSource::Native)
                    .maybe_end_wall_unix_ms(anon.end)
                    .build(),
            );
        }
        out
    }

    pub(super) fn merge_from_scoped(&mut self, scope: &str, other: &Self) {
        if scope.is_empty() {
            self.turns.extend(other.turns.clone());
        } else {
            for (turn_id, turn) in &other.turns {
                self.turns.insert(format!("{scope}\0{turn_id}"), turn.clone());
            }
        }
        self.anonymous_turns.extend(other.anonymous_turns.iter().cloned());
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
