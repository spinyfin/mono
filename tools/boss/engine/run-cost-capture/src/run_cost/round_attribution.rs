//! Ties each model round's token usage to the tool call that caused it.
//!
//! A tool call ends a model round, and the next round in the same conversation
//! exists to read its result. So round *n + 1* is charged to the calls round *n*
//! issued. This module keeps the rounds of each conversation in transcript order
//! and answers that question; the dialect readers in [`super::tool_classes`]
//! feed it.
//!
//! | Driver | Round | Calls a round issued |
//! | --- | --- | --- |
//! | Claude | one `message.id` | its own `tool_use` blocks |
//! | Codex | one `token_usage_record`, or one `token_count` that advances the total | calls logged since the previous usage row |
//! | Antigravity | one `PLANNER_RESPONSE` step | its own `tool_calls` |
//!
//! Grok reports usage per turn, covering many rounds, and Kiro reports credits,
//! so neither has rounds to attribute and neither appears here.
//!
//! A round is charged whole. When parallel calls of different classes caused it,
//! the class with the highest [`class_priority`] takes it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use boss_protocol::{RoundTokens, ToolCallClass, ToolClassTokens};
use serde_json::Value;

use super::tool_classes::class_priority;
use super::{MessageUsage, codex_token_count_key, codex_usage_record_key, decode_codex_message_usage};

/// One conversation within a transcript: rounds in different lanes never cause
/// each other.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Dialect {
    /// Subagent records may be inline in a parent transcript; each subagent is
    /// its own conversation.
    Claude {
        sidechain: Option<String>,
    },
    CodexUsageRecord,
    CodexTokenCount,
    Agy,
}

#[derive(Debug, Clone)]
struct Round {
    key: String,
    usage: Option<RoundTokens>,
    /// Highest-precedence class among the calls this round issued.
    issued: Option<ToolCallClass>,
    /// A new prompt opened this round, so earlier calls did not cause it.
    starts_turn: bool,
}

#[derive(Debug, Clone, Default)]
struct Lane {
    rounds: Vec<Round>,
    index: BTreeMap<String, usize>,
    /// A prompt was seen since the last round.
    turn_started: bool,
    /// Codex logs a round's calls before its usage row, so they wait here.
    pending: Option<ToolCallClass>,
    token_counts: TokenCounts,
}

#[derive(Debug, Clone, Default)]
struct TokenCounts {
    /// Cumulative usage at the last `token_count` row.
    running_total: RoundTokens,
    /// Rows that repeated the previous total and are not rounds.
    repeated: BTreeSet<String>,
}

impl Lane {
    /// The round with `key`, appended when new. Reading a known round again (a
    /// replay, or another chunk of the same message) never reorders it.
    fn round(&mut self, key: &str) -> &mut Round {
        let starts_turn = std::mem::take(&mut self.turn_started);
        let next = self.rounds.len();
        let index = *self.index.entry(key.to_owned()).or_insert(next);
        if index == next {
            self.rounds.push(Round {
                key: key.to_owned(),
                usage: None,
                issued: None,
                starts_turn,
            });
        }
        &mut self.rounds[index]
    }

    /// Close a Codex round: its calls are the ones logged since the last one.
    fn close_codex_round(&mut self, key: &str, usage: Option<RoundTokens>) {
        let issued = self.pending.take();
        let known = self.index.contains_key(key);
        let round = self.round(key);
        if !known {
            round.usage = usage;
            round.issued = issued;
        }
    }

    fn start_turn(&mut self) {
        self.turn_started = true;
        self.pending = None;
    }

    /// Each round with the class of the call that caused it.
    fn causes(&self) -> impl Iterator<Item = (&Round, Option<ToolCallClass>)> {
        let issued_before = std::iter::once(None).chain(self.rounds.iter().map(|round| round.issued));
        self.rounds
            .iter()
            .zip(issued_before)
            .map(|(round, issued)| (round, issued.filter(|_| !round.starts_turn)))
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct RoundAttribution {
    lanes: BTreeMap<(PathBuf, Dialect), Lane>,
}

impl RoundAttribution {
    fn lane(&mut self, path: &Path, dialect: Dialect) -> &mut Lane {
        self.lanes.entry((path.to_owned(), dialect)).or_default()
    }

    /// One record of a Claude message: a message may be split across records.
    pub(super) fn observe_claude_message(
        &mut self,
        path: &Path,
        record: &Value,
        message_id: &str,
        usage: Option<&MessageUsage>,
        issued: Option<ToolCallClass>,
    ) {
        let sidechain = (record.get("isSidechain").and_then(Value::as_bool) == Some(true)).then(|| {
            record
                .get("agentId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        });
        let round = self.lane(path, Dialect::Claude { sidechain }).round(message_id);
        if let Some(usage) = usage {
            round.usage = Some(net_input_tokens(usage));
        }
        round.issued = dominant(round.issued, issued);
    }

    pub(super) fn observe_codex_call(&mut self, path: &Path, class: ToolCallClass) {
        for dialect in [Dialect::CodexUsageRecord, Dialect::CodexTokenCount] {
            let lane = self.lane(path, dialect);
            lane.pending = dominant(lane.pending, Some(class));
        }
    }

    pub(super) fn observe_codex_turn_start(&mut self, path: &Path) {
        for dialect in [Dialect::CodexUsageRecord, Dialect::CodexTokenCount] {
            self.lane(path, dialect).start_turn();
        }
    }

    pub(super) fn observe_codex_usage_record(&mut self, path: &Path, record: &Value) {
        let Some(key) = codex_usage_record_key(record) else {
            return;
        };
        let usage = record
            .pointer("/payload/usage")
            .filter(|usage| usage.is_object())
            .map(gross_input_tokens);
        self.lane(path, Dialect::CodexUsageRecord)
            .close_codex_round(&key, usage);
    }

    /// `token_count` is also re-emitted without a new model call (for example to
    /// refresh rate limits), repeating the previous total. Those rows are not
    /// rounds. A `last_token_usage` larger than the total's own advance cannot be
    /// trusted, so that round's tokens stay unattributed.
    pub(super) fn observe_codex_token_count(&mut self, path: &Path, record: &Value) {
        let Some(key) = codex_token_count_key(record) else {
            return;
        };
        let usage_at = |pointer: &str| {
            record
                .pointer(pointer)
                .filter(|usage| usage.is_object())
                .map(gross_input_tokens)
        };
        let last = usage_at("/payload/info/last_token_usage");
        let total = usage_at("/payload/info/total_token_usage");
        let lane = self.lane(path, Dialect::CodexTokenCount);
        if lane.token_counts.repeated.contains(&key) {
            return;
        }
        if lane.index.contains_key(&key) {
            lane.close_codex_round(&key, None);
            return;
        }
        let usage = match total {
            None => last,
            Some(total) => {
                let previous = std::mem::replace(&mut lane.token_counts.running_total, total);
                if total == previous && !lane.rounds.is_empty() {
                    lane.token_counts.repeated.insert(key);
                    return;
                }
                let advance = if previous.tokens_fit_within(&total) {
                    RoundTokens {
                        rounds: 1,
                        ..total.remainder(&previous)
                    }
                } else {
                    total
                };
                last.filter(|last| last.tokens_fit_within(&advance))
            }
        };
        lane.close_codex_round(&key, usage);
    }

    pub(super) fn observe_agy_planner(
        &mut self,
        path: &Path,
        step_index: i64,
        usage: Option<RoundTokens>,
        issued: Option<ToolCallClass>,
    ) {
        let round = self.lane(path, Dialect::Agy).round(&step_index.to_string());
        round.usage = usage.or(round.usage);
        round.issued = dominant(round.issued, issued);
    }

    pub(super) fn observe_agy_prompt(&mut self, path: &Path) {
        self.lane(path, Dialect::Agy).start_turn();
    }

    pub(super) fn merge_from(&mut self, other: &Self) {
        for (key, lane) in &other.lanes {
            self.lanes.entry(key.clone()).or_insert_with(|| lane.clone());
        }
    }

    /// Attributed tokens, or `None` when no round carried usage.
    pub(super) fn summarize(&self) -> Option<ToolClassTokens> {
        // A resumed or forked Claude session copies earlier messages into a
        // second transcript. The run total counts each message id once, so does
        // this, keeping the copy that still has its causing call before it.
        let mut claude: BTreeMap<&str, (RoundTokens, Option<ToolCallClass>)> = BTreeMap::new();
        let mut rounds: Vec<(RoundTokens, Option<ToolCallClass>)> = Vec::new();
        for ((path, dialect), lane) in &self.lanes {
            if *dialect == Dialect::CodexTokenCount && self.has_usage_records(path) {
                continue;
            }
            for (round, cause) in lane.causes() {
                let Some(usage) = round.usage else {
                    continue;
                };
                if matches!(dialect, Dialect::Claude { .. }) {
                    let entry = claude.entry(&round.key).or_insert((usage, cause));
                    entry.1 = entry.1.or(cause);
                } else {
                    rounds.push((usage, cause));
                }
            }
        }
        rounds.extend(claude.into_values());
        if rounds.is_empty() {
            return None;
        }
        let mut tokens = ToolClassTokens::default();
        for (usage, cause) in rounds {
            match cause {
                Some(class) => tokens.by_class.entry(class).or_default().add(&usage),
                None => tokens.no_tool_call.add(&usage),
            }
        }
        Some(tokens)
    }

    /// A rollout with usage records repeats them as `token_count` events.
    fn has_usage_records(&self, path: &Path) -> bool {
        self.lanes
            .get(&(path.to_owned(), Dialect::CodexUsageRecord))
            .is_some_and(|lane| !lane.rounds.is_empty())
    }
}

pub(super) fn dominant(a: Option<ToolCallClass>, b: Option<ToolCallClass>) -> Option<ToolCallClass> {
    a.into_iter().chain(b).max_by_key(|class| class_priority(*class))
}

fn net_input_tokens(usage: &MessageUsage) -> RoundTokens {
    RoundTokens {
        rounds: 1,
        input: usage.input_tokens,
        output: usage.output_tokens,
        cache_creation: usage.cache_creation_tokens.unwrap_or(0),
        cache_read: usage.cache_read_tokens,
    }
}

/// Codex `input_tokens` contains its cached reads; the attributed figure is the
/// fresh input, matching how run totals are normalised when read.
fn gross_input_tokens(usage: &Value) -> RoundTokens {
    let usage = net_input_tokens(&decode_codex_message_usage(usage));
    RoundTokens {
        input: usage.input.saturating_sub(usage.cache_read).max(0),
        ..usage
    }
}
