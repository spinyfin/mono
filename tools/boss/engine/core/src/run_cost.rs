//! Incremental per-run cost capture from provider transcript JSONL.
//!
//! Hook payloads identify the execution and supply the transcript path, but
//! the token and duration records themselves live in that transcript. This
//! cache keeps one incremental tail per execution, folds newly appended
//! records into a cumulative snapshot, and lets the dispatcher persist that
//! snapshot on every hook. Persisting before any completion gate is
//! intentional: a run that is later orphaned still retains the spend observed
//! up to its last hook.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::Mutex;

use crate::transcript_tail::{TailError, TranscriptTail};
use context_shape::{CallContext, ContextShape};
use tool_classes::ToolCallAccumulator;

pub(crate) use boss_engine_storage_values::RunCostSnapshot;

/// Outcome of [`RunCostCapture::capture_and_persist`].
///
/// Transient failures (I/O, SQLite busy) must be retried so a later drain can
/// still persist usage. Permanent failures (containment refusal, a halted or
/// unreadable generation) must not hold the projector cursor.
#[derive(Debug)]
pub enum CaptureError {
    Transient(String),
    Permanent(String),
}

impl CaptureError {
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Transient(_))
    }
}

impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transient(message) | Self::Permanent(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for CaptureError {}

impl From<TailError> for CaptureError {
    fn from(error: TailError) -> Self {
        match error {
            TailError::Io(error) => {
                let message = format!("transcript io: {error}");
                if io_error_is_permanent(&error) {
                    Self::Permanent(message)
                } else {
                    Self::Transient(message)
                }
            }
            TailError::Containment(message) => Self::Permanent(format!("transcript containment: {message}")),
            TailError::Utf8(error) => Self::Permanent(format!("transcript bytes are not valid utf-8: {error}")),
            TailError::Json { error, line } => {
                Self::Permanent(format!("transcript line is not valid JSON: {error} (line: {line:?})"))
            }
        }
    }
}

mod context_shape;
mod kiro_context;
fn io_error_is_permanent(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::PermissionDenied
            | io::ErrorKind::IsADirectory
            | io::ErrorKind::NotADirectory
            | io::ErrorKind::InvalidInput
            | io::ErrorKind::InvalidData
            | io::ErrorKind::Unsupported
    )
}

fn capture_error_from_custody(error: anyhow::Error) -> CaptureError {
    if error.downcast_ref::<crate::hub::projection::CustodyRefused>().is_some() {
        CaptureError::Permanent(error.to_string())
    } else {
        CaptureError::Transient(error.to_string())
    }
}

mod active_time;
pub use active_time::TurnSettlement;
#[cfg(test)]
mod active_time_tests;
mod native;
mod round_attribution;
mod tool_classes;
#[cfg(test)]
mod turn_timing_tests;

pub(crate) use boss_cost_report::SYNTHETIC_MODEL;

/// Where a capture's parent transcript came from, which decides whether its
/// sibling `<stem>/subagents` directory can be found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentSource {
    /// The Claude-advertised path; the subagents directory sits beside it.
    Local,
    /// A flattened hub-custody copy of the parent only; sidechain transcripts
    /// are not carried through custody, so they cannot be counted.
    HubCopy,
}

#[derive(Debug, Clone, Default, bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct MessageUsage {
    pub(crate) output_tokens: i64,
    pub(crate) input_tokens: i64,
    /// `Some(0)` when the provider explicitly reports zero cache writes
    /// (Claude); `None` when the provider does not report cache writes (Codex
    /// against OpenAI, where `TokenUsage` stamps a struct-default zero or omits
    /// the key).
    pub(crate) cache_creation_tokens: Option<i64>,
    pub(crate) cache_read_tokens: i64,
    pub(crate) cache_creation_5m_tokens: i64,
    pub(crate) cache_creation_1h_tokens: i64,
    pub(crate) cache_creation_ttl_split_known: bool,
}

/// Decode one Claude assistant `message.usage` object.
pub(crate) fn decode_claude_message_usage(usage: &serde_json::Map<String, Value>) -> MessageUsage {
    let cache_creation_tokens = field(usage.get("cache_creation_input_tokens"));
    let ttl_split = usage.get("cache_creation").and_then(Value::as_object);
    MessageUsage {
        output_tokens: field(usage.get("output_tokens")),
        input_tokens: field(usage.get("input_tokens")),
        cache_creation_tokens: Some(cache_creation_tokens),
        cache_read_tokens: field(usage.get("cache_read_input_tokens")),
        cache_creation_5m_tokens: ttl_split
            .map(|split| field(split.get("ephemeral_5m_input_tokens")))
            .unwrap_or(0),
        cache_creation_1h_tokens: ttl_split
            .map(|split| field(split.get("ephemeral_1h_input_tokens")))
            .unwrap_or(0),
        // A zero cache write needs no pricing allocation. For a non-zero
        // write, NULL split columns are preferable to pretending an absent
        // breakdown was all one TTL.
        cache_creation_ttl_split_known: cache_creation_tokens == 0 || ttl_split.is_some(),
    }
}

/// The observed model of a Claude assistant message: trimmed, non-empty and
/// never the synthetic placeholder.
pub(crate) fn observed_claude_model(message: &serde_json::Map<String, Value>) -> Option<String> {
    message
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty() && *model != SYNTHETIC_MODEL)
        .map(str::to_owned)
}

/// Provider facts shared by worker and coordinator capture.
pub(crate) enum ClaudeRecord {
    Assistant {
        message_id: String,
        timestamp: Option<i64>,
        model: Option<String>,
        usage: Option<MessageUsage>,
    },
    TurnDuration {
        key: Option<String>,
        timestamp: Option<i64>,
        duration_ms: i64,
    },
}

pub(crate) fn merge_claude_chunk(existing: &mut Option<MessageUsage>, incoming: Option<MessageUsage>) {
    if incoming.is_some() {
        *existing = incoming;
    }
}

pub(crate) fn decode_claude_record(value: &Value) -> Option<ClaudeRecord> {
    let timestamp = value
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(boss_engine_utils::iso8601::parse_iso8601_lenient);
    match value.get("type").and_then(Value::as_str)? {
        "assistant" => {
            let message = value.get("message")?.as_object()?;
            // Claude Code `<synthetic>` assistant rows are harness error/status
            // placeholders (rate limit, overload, abort), never model calls.
            if message.get("model").and_then(Value::as_str).map(str::trim) == Some(SYNTHETIC_MODEL) {
                return None;
            }
            let message_id = message.get("id")?.as_str()?.trim();
            if message_id.is_empty() {
                return None;
            }
            Some(ClaudeRecord::Assistant {
                message_id: message_id.into(),
                timestamp,
                model: observed_claude_model(message),
                usage: message
                    .get("usage")
                    .and_then(Value::as_object)
                    .map(decode_claude_message_usage),
            })
        }
        "system" if value.get("subtype").and_then(Value::as_str) == Some("turn_duration") => {
            Some(ClaudeRecord::TurnDuration {
                key: value
                    .get("uuid")
                    .and_then(Value::as_str)
                    .filter(|key| !key.is_empty())
                    .map(str::to_owned),
                timestamp,
                duration_ms: value
                    .get("durationMs")
                    .or_else(|| value.get("duration_ms"))
                    .and_then(nonnegative_i64)?,
            })
        }
        _ => None,
    }
}

#[derive(Debug, Default, bon::Builder)]
#[builder(on(String, into))]
struct CostAccumulator {
    native: native::NativeUsage,
    /// Call-by-call context size and compactions of this transcript alone.
    /// Never merged across transcripts: a subagent's context is its own, and the
    /// run's context shape is the parent session's.
    context: ContextShape,
    /// Per-class tool-call counts, first-written result byte lengths, and poll
    /// yield / wall-clock gaps, and the tokens of the rounds those calls caused,
    /// for Claude, Codex and Antigravity transcripts.
    tool_calls: ToolCallAccumulator,
    provider_usage: std::collections::BTreeMap<String, Value>,
    model: Option<String>,
    observed_models: BTreeSet<String>,
    saw_subagent_delegation: bool,
    messages: HashMap<String, Option<MessageUsage>>,
    codex_usage_by_transcript: HashMap<PathBuf, MessageUsage>,
    codex_turns: std::collections::HashSet<String>,
    /// Distinct Codex model calls from top-level `token_usage_record` rows,
    /// keyed by `(transcript_path, response_id)`.
    codex_usage_record_calls: BTreeSet<(PathBuf, String)>,
    /// Distinct Codex model calls from `event_msg/token_count` rows carrying an
    /// `info` object, used when no `token_usage_record` rows are present.
    codex_token_count_calls: BTreeSet<(PathBuf, String)>,
    active_time: active_time::ActiveTime,
}

impl CostAccumulator {
    fn ingest(&mut self, transcript_path: &Path, value: &Value, capture_provider_usage: bool) {
        self.native.ingest(transcript_path, value);
        self.active_time.ingest(value);
        self.ingest_context_shape(value);
        self.tool_calls.ingest(transcript_path, value);
        // Raw provider objects are only consumed by pr_review_guide_attempts.
        // Ordinary executions still fold token totals below; skip the clone
        // and per-run cache of unused JSON.
        if capture_provider_usage {
            if value.get("type").and_then(Value::as_str) == Some("assistant")
                && let Some(id) = value.pointer("/message/id").and_then(Value::as_str)
                && let Some(usage) = value.pointer("/message/usage").filter(|usage| usage.is_object())
            {
                self.provider_usage.insert(format!("claude:{id}"), usage.clone());
            }
            if value.get("type").and_then(Value::as_str) == Some("event_msg")
                && value.pointer("/payload/type").and_then(Value::as_str) == Some("token_count")
                && value
                    .pointer("/payload/info/total_token_usage")
                    .is_some_and(Value::is_object)
                && let Some(info) = value.pointer("/payload/info").filter(|info| info.is_object())
            {
                self.provider_usage
                    .insert(format!("codex:{}", transcript_path.display()), info.clone());
            }
        }
        if value.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            self.saw_subagent_delegation = true;
        }
        match value.get("type").and_then(Value::as_str) {
            Some("assistant") => self.ingest_assistant(value),
            Some("turn_context") => {
                if let Some(model) = value
                    .pointer("/payload/model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|model| !model.is_empty() && *model != SYNTHETIC_MODEL)
                {
                    self.model = Some(model.to_owned());
                    self.observed_models.insert(model.to_owned());
                }
            }
            Some("event_msg") => self.ingest_codex_event(transcript_path, value),
            Some("token_usage_record") => self.ingest_codex_usage_record(transcript_path, value),
            _ => {}
        }
    }

    /// Feed the dialects whose records are not otherwise parsed here. Claude
    /// calls and Codex calls are read where their usage is, in
    /// [`Self::ingest_assistant`] and [`Self::ingest_codex_event`].
    fn ingest_context_shape(&mut self, value: &Value) {
        self.context.kiro.observe(value);
        if let Some((prompt_id, call)) = native::grok_call_context(value) {
            self.context.observe_grok_turn(&prompt_id, call);
        }
        if let Some((step_index, call)) = native::planner_call_context(value) {
            self.context.observe_agy_step(step_index, call);
        }
        if let Some(uuid) = claude_compact_boundary_uuid(value) {
            self.context.observe_claude_compaction(uuid);
        }
        if value.get("type").and_then(Value::as_str) == Some("compacted") {
            self.context
                .observe_codex_compacted_item(value.get("timestamp").and_then(Value::as_str));
        }
    }

    fn ingest_assistant(&mut self, value: &Value) {
        let Some(message) = value.get("message").and_then(Value::as_object) else {
            return;
        };
        if let Some(content) = message.get("content").and_then(Value::as_array)
            && content.iter().any(|block| {
                block.get("type").and_then(Value::as_str) == Some("tool_use")
                    && matches!(block.get("name").and_then(Value::as_str), Some("Task" | "Agent"))
            })
        {
            self.saw_subagent_delegation = true;
        }
        let Some(ClaudeRecord::Assistant {
            message_id,
            model,
            usage,
            ..
        }) = decode_claude_record(value)
        else {
            return;
        };
        // Reserve the message id in transcript order even when a record omits
        // `usage`, so an absent-usage first call is not replaced by the second
        // and a later absent-usage call makes the peak unknown; a later
        // usage-bearing split record fills it in, and a later usage-less split
        // record never erases a known one.
        if let Some(call) = claude_main_call(value) {
            match call.usage_context {
                Some(context) => self.context.observe_claude_call(&message_id, context),
                None => self.context.reserve_claude_call(&message_id),
            }
        }

        if let Some(model) = model {
            self.model = Some(model.clone());
            self.observed_models.insert(model);
        }
        merge_claude_chunk(self.messages.entry(message_id).or_default(), usage);
    }

    fn ingest_codex_usage_record(&mut self, transcript_path: &Path, value: &Value) {
        let Some(key) = codex_usage_record_key(value) else {
            return;
        };
        self.codex_usage_record_calls
            .insert((transcript_path.to_owned(), key.clone()));
        match value.pointer("/payload/usage").and_then(Value::as_object) {
            Some(usage) => self.context.observe_codex_usage_record(&key, codex_call_context(usage)),
            None => self.context.reserve_codex_usage_record(&key),
        }
    }

    fn ingest_codex_event(&mut self, transcript_path: &Path, value: &Value) {
        match value.pointer("/payload/type").and_then(Value::as_str) {
            Some("token_count") => {
                if let Some(key) = codex_token_count_key(value) {
                    self.codex_token_count_calls
                        .insert((transcript_path.to_owned(), key.clone()));
                    // `last_token_usage` is the call that just finished; its
                    // `input_tokens` already contains the cached reads, so it
                    // is the whole prompt.
                    if let Some(last) = value
                        .pointer("/payload/info/last_token_usage")
                        .and_then(Value::as_object)
                    {
                        self.context.observe_codex_legacy_call(&key, codex_call_context(last));
                    }
                }
                let Some(usage) = value.pointer("/payload/info/total_token_usage") else {
                    return;
                };
                self.codex_usage_by_transcript
                    .insert(transcript_path.to_owned(), decode_codex_message_usage(usage));
            }
            Some("context_compacted") => self
                .context
                .observe_codex_compaction_event(value.get("timestamp").and_then(Value::as_str)),
            Some("task_complete") => {
                let Some(turn_id) = value.pointer("/payload/turn_id").and_then(Value::as_str) else {
                    return;
                };
                self.codex_turns.insert(turn_id.to_owned());
            }
            _ => {}
        }
    }

    fn snapshot(&self) -> Option<RunCostSnapshot> {
        let calls_captured = self.native.snapshot().is_none() || self.tool_calls.saw_antigravity();
        let tool_calls_json = (!self.native.has_kiro_credits() && calls_captured)
            .then(|| self.tool_calls.snapshot_json())
            .flatten();
        let mut snapshot = match self.usage_snapshot() {
            Some(snapshot) => snapshot,
            None if tool_calls_json.is_some() => RunCostSnapshot {
                model_mixed: self.observed_models.len() > 1,
                model: self.model.clone(),
                ..Default::default()
            },
            None => return None,
        };
        let figures = self.context.figures();
        snapshot.first_call_context_tokens = figures.first_call_context_tokens;
        snapshot.first_call_cache_write_tokens = figures.first_call_cache_write_tokens;
        snapshot.peak_context_tokens = figures.peak_context_tokens;
        snapshot.compactions = figures.compactions;
        snapshot.tool_calls_json = tool_calls_json;
        Some(snapshot)
    }

    /// The token, round and duration part of [`Self::snapshot`].
    fn usage_snapshot(&self) -> Option<RunCostSnapshot> {
        if let Some(snapshot) = self.native.snapshot() {
            return Some(snapshot);
        }
        if self.messages.is_empty()
            && self.codex_turns.is_empty()
            && self.codex_usage_record_calls.is_empty()
            && self.codex_token_count_calls.is_empty()
            && self.codex_usage_by_transcript.is_empty()
            && self.active_time.total().is_none()
        {
            return None;
        }

        let usages: Vec<&MessageUsage> = self
            .messages
            .values()
            .filter_map(Option::as_ref)
            .chain(self.codex_usage_by_transcript.values())
            .collect();
        let saw_usage = !usages.is_empty();
        let sum =
            |f: fn(&MessageUsage) -> i64| usages.iter().fold(0_i64, |total, usage| total.saturating_add(f(usage)));
        let cache_creation_tokens = saw_usage
            .then(|| {
                usages.iter().try_fold(0_i64, |total, usage| {
                    usage.cache_creation_tokens.map(|n| total.saturating_add(n))
                })
            })
            .flatten();
        let ttl_split_known =
            cache_creation_tokens.is_some() && usages.iter().all(|usage| usage.cache_creation_ttl_split_known);
        let codex_calls = if !self.codex_usage_record_calls.is_empty() {
            self.codex_usage_record_calls.len()
        } else {
            self.codex_token_count_calls.len()
        };

        Some(RunCostSnapshot {
            provider_usage_json: (!self.provider_usage.is_empty())
                .then(|| serde_json::to_string(&self.provider_usage).expect("usage objects serialize")),
            full_replacement: false,
            model_mixed: self.observed_models.len() > 1,
            usage_unavailable: None,
            model: self.model.clone(),
            output_tokens: saw_usage.then(|| sum(|usage| usage.output_tokens)),
            input_tokens: saw_usage.then(|| sum(|usage| usage.input_tokens)),
            cache_creation_tokens,
            cache_read_tokens: saw_usage.then(|| sum(|usage| usage.cache_read_tokens)),
            cache_creation_5m_tokens: (saw_usage && ttl_split_known)
                .then(|| sum(|usage| usage.cache_creation_5m_tokens)),
            cache_creation_1h_tokens: (saw_usage && ttl_split_known)
                .then(|| sum(|usage| usage.cache_creation_1h_tokens)),
            cache_creation_ttl_split_known: saw_usage.then_some(ttl_split_known),
            rounds: Some((self.messages.len() + codex_calls) as i64),
            agent_active_ms: self.active_time.total(),
            ..Default::default()
        })
    }

    fn provider_credit_records(&self) -> Vec<boss_engine_storage_values::provider_credits::ProviderCreditRecord> {
        self.native.provider_credit_records()
    }

    fn merge_from_scoped(&mut self, scope: &str, other: &Self) {
        self.native.merge_from(&other.native);
        self.tool_calls.merge_from(&other.tool_calls);
        self.provider_usage.extend(other.provider_usage.clone());
        if let Some(model) = other.model.as_ref() {
            self.model = Some(model.clone());
        }
        self.observed_models.extend(other.observed_models.iter().cloned());
        self.saw_subagent_delegation |= other.saw_subagent_delegation;
        for (message_id, usage) in &other.messages {
            match usage {
                Some(usage) => {
                    self.messages.insert(message_id.clone(), Some(usage.clone()));
                }
                None => {
                    self.messages.entry(message_id.clone()).or_insert(None);
                }
            }
        }
        self.codex_usage_by_transcript
            .extend(other.codex_usage_by_transcript.clone());
        self.codex_turns.extend(other.codex_turns.iter().cloned());
        self.codex_usage_record_calls
            .extend(other.codex_usage_record_calls.iter().cloned());
        self.codex_token_count_calls
            .extend(other.codex_token_count_calls.iter().cloned());
        self.active_time.merge_from_scoped(scope, &other.active_time);
    }
}

fn codex_reported_cache_write_value(value: Option<&Value>) -> Option<i64> {
    value.and_then(nonnegative_i64).filter(|&n| n > 0)
}

/// Preserve Codex's gross input convention for the shared report normalizer.
/// OpenAI does not report cache writes: the runtime's default zero is unknown.
pub(crate) fn decode_codex_message_usage(usage: &Value) -> MessageUsage {
    MessageUsage {
        output_tokens: field(usage.get("output_tokens")),
        input_tokens: field(usage.get("input_tokens")),
        cache_creation_tokens: codex_reported_cache_write_value(usage.get("cache_write_input_tokens")),
        cache_read_tokens: field(usage.get("cached_input_tokens")),
        ..Default::default()
    }
}

/// The prompt of one Codex call: `input_tokens` already contains cached reads,
/// so it is the whole prompt. Cache writes are not reported by OpenAI (`None`),
/// unless a non-OpenAI Responses backend emits a positive `cache_write_input_tokens`.
fn codex_call_context(usage: &serde_json::Map<String, Value>) -> CallContext {
    CallContext {
        context_tokens: usage.get("input_tokens").and_then(nonnegative_i64),
        cache_write_tokens: codex_reported_cache_write_value(usage.get("cache_write_input_tokens")),
    }
}

/// Stable deduplication key for a top-level Codex `token_usage_record`:
/// prefers `payload.response_id`, falling back to `ordinal` or `timestamp`.
fn codex_usage_record_key(value: &Value) -> Option<String> {
    if let Some(id) = value
        .pointer("/payload/response_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    {
        return Some(id.to_owned());
    }
    if let Some(ordinal) = value.get("ordinal").and_then(nonnegative_i64) {
        return Some(format!("ordinal:{ordinal}"));
    }
    value
        .get("timestamp")
        .and_then(Value::as_str)
        .filter(|ts| !ts.is_empty())
        .map(|ts| format!("ts:{ts}"))
}

/// Stable deduplication key for an `event_msg/token_count` carrying an `info`
/// object (events with `info: null` are not model calls). Prefers `timestamp`,
/// falling back to the cumulative/last usage tuple so synthetic records without
/// timestamps still deduplicate on replay.
fn codex_token_count_key(value: &Value) -> Option<String> {
    let info = value.pointer("/payload/info").and_then(Value::as_object)?;
    if let Some(ts) = value
        .get("timestamp")
        .and_then(Value::as_str)
        .filter(|ts| !ts.is_empty())
    {
        return Some(format!("ts:{ts}"));
    }
    for (prefix, key) in [("total", "total_token_usage"), ("last", "last_token_usage")] {
        if let Some(usage) = info.get(key).and_then(Value::as_object) {
            return Some(format!(
                "{prefix}:{}:{}:{}:{}",
                field(usage.get("input_tokens")),
                field(usage.get("cached_input_tokens")),
                field(usage.get("cache_write_input_tokens")),
                field(usage.get("output_tokens")),
            ));
        }
    }
    None
}

/// A top-level Claude assistant record that is a real model call.
///
/// A synthesized assistant record is not a model call, and a sidechain record
/// belongs to a subagent's own context, so neither yields one. Worker run
/// capture and coordinator capture both read calls through this one rule, which
/// is what keeps their peak-context figures comparable.
pub(crate) struct ClaudeMainCall {
    /// The call's prompt, when the record carries a `usage` object; `None` for
    /// a record that omits `usage` (the call happened, its size is not given).
    usage_context: Option<CallContext>,
}

impl ClaudeMainCall {
    /// Size of the prompt this call sent, or `None` when this record does not
    /// expose it (no `usage` object, or one missing a token class).
    pub(crate) fn context_tokens(&self) -> Option<i64> {
        self.usage_context.and_then(|context| context.context_tokens)
    }

    /// Whether the record carried a `usage` object. A usage-less record still
    /// reserves a call, but never overwrites a known observation.
    pub(crate) fn has_usage(&self) -> bool {
        self.usage_context.is_some()
    }
}

/// Reads a record's call, or `None` when it is not a top-level model call.
pub(crate) fn claude_main_call(value: &Value) -> Option<ClaudeMainCall> {
    let message = value.get("message")?.as_object()?;
    if value.get("isSidechain").and_then(Value::as_bool) == Some(true)
        || message.get("model").and_then(Value::as_str).map(str::trim) == Some(SYNTHETIC_MODEL)
    {
        return None;
    }
    Some(ClaudeMainCall {
        usage_context: message.get("usage").and_then(Value::as_object).map(claude_call_context),
    })
}

/// Whether a record is a top-level (non-sidechain) `compact_boundary`.
pub(crate) fn claude_compact_boundary_uuid(value: &Value) -> Option<Option<&str>> {
    (value.get("type").and_then(Value::as_str) == Some("system")
        && value.get("subtype").and_then(Value::as_str) == Some("compact_boundary")
        && value.get("isSidechain").and_then(Value::as_bool) != Some(true))
    .then(|| value.get("uuid").and_then(Value::as_str))
}

/// The prompt of one Claude call: fresh input plus cache writes plus cache
/// reads. A call missing any of the three has an unknown prompt size rather
/// than a smaller one.
fn claude_call_context(usage: &serde_json::Map<String, Value>) -> CallContext {
    let count = |key: &str| usage.get(key).and_then(nonnegative_i64);
    let cache_write_tokens = count("cache_creation_input_tokens");
    CallContext {
        context_tokens: count("input_tokens")
            .zip(cache_write_tokens)
            .zip(count("cache_read_input_tokens"))
            .map(|((fresh, written), read)| fresh.saturating_add(written).saturating_add(read)),
        cache_write_tokens,
    }
}

pub(crate) fn field(value: Option<&Value>) -> i64 {
    value.and_then(nonnegative_i64).unwrap_or(0)
}

pub(crate) fn nonnegative_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .filter(|value| *value >= 0)
        .or_else(|| value.as_u64().and_then(|value| i64::try_from(value).ok()))
}

#[derive(Debug)]
struct TranscriptCostTail {
    tail: TranscriptTail,
    containment_root: Option<PathBuf>,
    accumulator: CostAccumulator,
    accumulator_generation: u64,
    initial_poll_succeeded: bool,
}

impl TranscriptCostTail {
    fn new(transcript_path: &Path, containment_root: Option<&Path>) -> Result<Self, CaptureError> {
        let tail = match containment_root {
            Some(root) => TranscriptTail::new_contained(transcript_path.to_owned(), root.to_owned())?,
            None => TranscriptTail::new(transcript_path.to_owned()),
        };
        Ok(Self {
            tail,
            containment_root: containment_root.map(Path::to_owned),
            accumulator: CostAccumulator::default(),
            accumulator_generation: 0,
            initial_poll_succeeded: false,
        })
    }
}

#[derive(Debug, Default, bon::Builder)]
struct RunCostTail {
    tails: BTreeMap<PathBuf, TranscriptCostTail>,
    parent_path: Option<PathBuf>,
    subagents_unreadable_reason: Option<String>,
    claude_subagents_incomplete: bool,
    warned_subagents_reason: Option<String>,
    capture_provider_usage: Option<bool>,
    /// Set whenever a transcript is reconstructed from scratch (first
    /// successful poll after engine start/`forget`, containment reset, or
    /// detected truncation) and cleared only after `sync_provider_credits`
    /// commits, so stale rows cannot survive restarts or transient DB failures.
    pending_credit_replacement: bool,
    /// Same durable reconciliation flag for `run_turn_timings` /
    /// `run_turn_timing_captures`.
    pending_turn_timing_replacement: bool,
}

struct PollFileOutcome {
    full_replacement: bool,
    reconcile: bool,
}

impl RunCostTail {
    async fn poll_file(
        &mut self,
        path: &Path,
        containment_root: Option<&Path>,
        capture_provider_usage: bool,
        limit: u64,
    ) -> Result<PollFileOutcome, CaptureError> {
        let replace = match self.tails.get(path) {
            Some(state)
                if state.containment_root.is_some() && state.containment_root.as_deref() != containment_root =>
            {
                return Err(CaptureError::Permanent(format!(
                    "refusing transcript containment downgrade or root change for {}",
                    path.display()
                )));
            }
            Some(state) => state.containment_root.as_deref() != containment_root,
            None => false,
        };
        if replace || !self.tails.contains_key(path) {
            let tail = TranscriptCostTail::new(path, containment_root)?;
            self.tails.insert(path.to_owned(), tail);
        }
        let state = self
            .tails
            .get_mut(path)
            .expect("transcript cost tail was just inserted");
        let values = state.tail.poll_through(limit).await?;
        let is_initial = !state.initial_poll_succeeded;
        state.initial_poll_succeeded = true;
        let mut full_replacement = replace;
        if state.tail.generation() != state.accumulator_generation {
            state.accumulator = CostAccumulator::default();
            state.accumulator_generation = state.tail.generation();
            full_replacement = true;
        }
        for value in values {
            state.accumulator.ingest(path, &value, capture_provider_usage);
        }
        if let Some(session_json) = read_kiro_session_json(path, containment_root).await {
            state.accumulator.native.observe_kiro_session_json(path, &session_json);
            state.accumulator.context.kiro.observe_session(&session_json);
        }
        Ok(PollFileOutcome {
            full_replacement,
            reconcile: full_replacement || is_initial,
        })
    }

    async fn poll(
        &mut self,
        transcript_path: &Path,
        containment_root: Option<&Path>,
        capture_provider_usage: bool,
        limit: u64,
        subagent_source: SubagentSource,
    ) -> Result<bool, CaptureError> {
        self.parent_path = Some(transcript_path.to_owned());
        let grok_sidecar = subagent_source == SubagentSource::Local
            && transcript_path.file_name().and_then(|name| name.to_str()) == Some("updates.jsonl");
        let bedrock_sidecar = subagent_source == SubagentSource::Local && is_opencode_journal(transcript_path);
        let sidecar_path = transcript_path.with_file_name(if bedrock_sidecar { "usage.jsonl" } else { "usage.json" });
        let sidecar_present =
            (grok_sidecar || bedrock_sidecar) && tokio::fs::try_exists(&sidecar_path).await.unwrap_or(false);
        let primary_absent = transcript_absent(transcript_path);

        let mut full_replacement = false;
        if primary_absent && sidecar_present {
            self.ensure_parent_accumulator(transcript_path);
        } else {
            match self
                .poll_file(transcript_path, containment_root, capture_provider_usage, limit)
                .await
            {
                Ok(outcome) => {
                    full_replacement = outcome.full_replacement;
                    if outcome.reconcile {
                        self.pending_credit_replacement = true;
                        self.pending_turn_timing_replacement = true;
                    }
                }
                Err(error) if sidecar_present => {
                    tracing::debug!(
                        transcript_path = %transcript_path.display(),
                        %error,
                        "primary transcript unreadable; recovering usage from sidecar"
                    );
                    self.ensure_parent_accumulator(transcript_path);
                }
                Err(error) => return Err(error),
            }
        }

        if grok_sidecar {
            self.poll_grok_usage_sidecar(transcript_path, containment_root).await;
        }
        if bedrock_sidecar && sidecar_present {
            let outcome = self
                .poll_file(&sidecar_path, containment_root, capture_provider_usage, u64::MAX)
                .await?;
            full_replacement |= outcome.full_replacement;
        }

        let mut unreadable_reason = None;
        let (is_claude, saw_subagent_delegation) = self
            .tails
            .get(transcript_path)
            .map(|state| {
                (
                    !state.accumulator.messages.is_empty(),
                    state.accumulator.saw_subagent_delegation,
                )
            })
            .unwrap_or((false, false));
        let mut subagent_paths = Vec::new();
        if is_claude {
            match subagent_source {
                SubagentSource::HubCopy => {
                    if saw_subagent_delegation {
                        unreadable_reason = Some(
                            "Subagent transcripts are not carried through spoke custody; usage excludes delegated subagent work"
                                .to_owned(),
                        );
                    }
                }
                SubagentSource::Local => match enumerate_subagent_transcripts(transcript_path).await {
                    // A parent that delegated but has no child transcripts on
                    // disk lost (or has not yet flushed) child work: its totals
                    // are parent-only lower bounds, never complete.
                    Ok(paths) if paths.is_empty() && saw_subagent_delegation => {
                        unreadable_reason = Some(
                            "Parent transcript delegated to subagents but no subagent transcripts are available; usage excludes delegated subagent work"
                                .to_owned(),
                        );
                    }
                    Ok(paths) => subagent_paths = paths,
                    Err(reason) => unreadable_reason = Some(reason),
                },
            }
        } else if subagent_source == SubagentSource::Local && agy_sessions_dir_and_cid(transcript_path).is_some() {
            match enumerate_agy_subagent_transcripts(transcript_path).await {
                Ok(paths) => subagent_paths = paths,
                Err(reason) => unreadable_reason = Some(reason),
            }
        }
        for subagent_path in subagent_paths {
            match self
                .poll_file(&subagent_path, containment_root, capture_provider_usage, u64::MAX)
                .await
            {
                Ok(outcome) => {
                    full_replacement |= outcome.full_replacement;
                    if outcome.reconcile {
                        self.pending_credit_replacement = true;
                        self.pending_turn_timing_replacement = true;
                    }
                }
                Err(error) => {
                    if unreadable_reason.is_none() {
                        unreadable_reason = Some(format!(
                            "Subagent transcript unreadable ({}): {error}",
                            subagent_path.display()
                        ));
                    }
                }
            }
        }
        self.claude_subagents_incomplete = is_claude && unreadable_reason.is_some();
        self.subagents_unreadable_reason = unreadable_reason;
        Ok(full_replacement)
    }

    fn subagents_unreadable_reason(&self) -> Option<&str> {
        self.subagents_unreadable_reason.as_deref()
    }

    fn combined_accumulator(&self) -> CostAccumulator {
        let mut combined = CostAccumulator::default();
        // Fold subagent tails first and the parent tail last so the parent's
        // observed model wins deterministically over any subagent model.
        for (path, state) in &self.tails {
            if self.parent_path.as_deref() == Some(path.as_path()) {
                continue;
            }
            let scope = self.subagent_scope(path);
            combined.merge_from_scoped(&scope, &state.accumulator);
        }
        if let Some(parent_path) = &self.parent_path
            && let Some(parent_state) = self.tails.get(parent_path)
        {
            combined.merge_from_scoped("", &parent_state.accumulator);
            // Usage sums every transcript; the context shape is the parent
            // session's alone, so a subagent's small or large prompt cannot
            // become the run's first call or peak.
            combined.context = parent_state.accumulator.context.clone();
        }
        combined
    }

    fn snapshot(&self) -> Option<RunCostSnapshot> {
        let combined = self.combined_accumulator();
        let mut snapshot = combined.snapshot();
        if let Some(reason) = &self.subagents_unreadable_reason {
            let snap = snapshot.get_or_insert_with(RunCostSnapshot::default);
            if snap.usage_unavailable.is_none() {
                snap.usage_unavailable = Some(reason.clone());
            }
        }
        snapshot
    }

    fn provider_credit_records(&self) -> Vec<boss_engine_storage_values::provider_credits::ProviderCreditRecord> {
        self.combined_accumulator().provider_credit_records()
    }

    fn subagent_scope(&self, path: &Path) -> String {
        if let Some(parent) = self.parent_path.as_deref()
            && let Some(dir) = subagents_dir_for_transcript(parent)
            && let Ok(rel) = path.strip_prefix(&dir)
        {
            return format!("subagent:{}", rel.to_string_lossy());
        }
        path.file_name()
            .map(|name| format!("subagent:{}", name.to_string_lossy()))
            .unwrap_or_else(|| format!("subagent:{}", path.display()))
    }

    /// Durable per-turn timing records across parent and subagent transcripts,
    /// paired with whether Claude subagent transcripts were unreadable/missing.
    ///
    /// Returns an empty payload for native drivers (Grok / Antigravity / Kiro)
    /// that do not report provider active-turn durations.
    fn turn_timing_payload(&self) -> (Vec<crate::work::RunTurnTimingRecord>, bool) {
        let combined = self.combined_accumulator();
        if combined.native.snapshot().is_some() || combined.native.has_kiro_credits() {
            return (Vec::new(), false);
        }
        let mut records = Vec::new();
        for (path, state) in &self.tails {
            let is_parent = self.parent_path.as_deref() == Some(path.as_path());
            let scope = if is_parent {
                String::new()
            } else {
                self.subagent_scope(path)
            };
            records.extend(state.accumulator.active_time.turn_timing_records(&scope, !is_parent));
        }
        (records, self.claude_subagents_incomplete)
    }

    fn ensure_parent_accumulator(&mut self, transcript_path: &Path) {
        self.tails
            .entry(transcript_path.to_owned())
            .or_insert_with(|| TranscriptCostTail {
                tail: TranscriptTail::new(transcript_path.to_owned()),
                containment_root: None,
                accumulator: CostAccumulator::default(),
                accumulator_generation: 0,
                initial_poll_succeeded: false,
            });
    }

    async fn poll_grok_usage_sidecar(&mut self, updates_path: &Path, containment_root: Option<&Path>) {
        let usage_path = updates_path.with_file_name("usage.json");
        let bytes = match crate::transcript_tail::raw::read_tail(&usage_path, containment_root, 4 * 1024 * 1024).await {
            Ok(bytes) => bytes,
            Err(_) => return,
        };
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            return;
        };
        self.ensure_parent_accumulator(updates_path);
        if let Some(state) = self.tails.get_mut(updates_path) {
            state.accumulator.native.ingest_grok_usage_file(updates_path, &value);
        }
    }
}

/// Best-effort read of Kiro's sibling `session.json` beside `messages.jsonl`
/// for observed `modelId` and optional CLI version, refusing symlinks or paths
/// outside `containment_root`.
async fn read_kiro_session_json(transcript_path: &Path, containment_root: Option<&Path>) -> Option<Value> {
    if transcript_path.file_name().and_then(|name| name.to_str()) != Some("messages.jsonl") {
        return None;
    }
    let session_json = transcript_path.parent()?.join("session.json");
    let meta = tokio::fs::symlink_metadata(&session_json).await.ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return None;
    }
    if let Some(root) = containment_root {
        let canonical_root = tokio::fs::canonicalize(root).await.ok()?;
        let canonical_file = tokio::fs::canonicalize(&session_json).await.ok()?;
        if !canonical_file.starts_with(&canonical_root) {
            return None;
        }
    }
    let bytes = tokio::fs::read(&session_json).await.ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn transcript_absent(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        Ok(meta) => !meta.is_file(),
        Err(_) => false,
    }
}

fn agy_sessions_dir_and_cid(transcript_path: &Path) -> Option<(PathBuf, std::ffi::OsString)> {
    if transcript_path.file_name().and_then(|n| n.to_str()) != Some("transcript_full.jsonl") {
        return None;
    }
    let logs_dir = transcript_path.parent()?;
    if logs_dir.file_name().and_then(|n| n.to_str()) != Some("logs") {
        return None;
    }
    let sys_dir = logs_dir.parent()?;
    if sys_dir.file_name().and_then(|n| n.to_str()) != Some(".system_generated") {
        return None;
    }
    let cid_dir = sys_dir.parent()?;
    let cid = cid_dir.file_name()?.to_os_string();
    let sessions_dir = cid_dir.parent()?.to_path_buf();
    Some((sessions_dir, cid))
}

async fn enumerate_agy_subagent_transcripts(transcript_path: &Path) -> Result<Vec<PathBuf>, String> {
    let Some((sessions_dir, parent_cid)) = agy_sessions_dir_and_cid(transcript_path) else {
        return Ok(Vec::new());
    };
    let mut entries = match tokio::fs::read_dir(&sessions_dir).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(format!(
                "Subagent transcript directory unreadable ({}): {error}",
                sessions_dir.display()
            ));
        }
    };
    let unreadable = |error: std::io::Error| {
        format!(
            "Subagent transcript directory unreadable ({}): {error}",
            sessions_dir.display()
        )
    };
    let mut paths = Vec::new();
    while let Some(entry) = entries.next_entry().await.map_err(unreadable)? {
        if entry.file_name() == parent_cid {
            continue;
        }
        let file_type = entry.file_type().await.map_err(unreadable)?;
        if !file_type.is_dir() {
            continue;
        }
        let candidate = entry
            .path()
            .join(".system_generated")
            .join("logs")
            .join("transcript_full.jsonl");
        if tokio::fs::try_exists(&candidate).await.unwrap_or(false) {
            paths.push(candidate);
        }
    }
    paths.sort();
    Ok(paths)
}

fn subagents_dir_for_transcript(transcript_path: &Path) -> Option<PathBuf> {
    let parent = transcript_path.parent()?;
    let stem = transcript_path.file_stem()?;
    if stem.is_empty() {
        return None;
    }
    Some(parent.join(stem).join("subagents"))
}

pub(crate) async fn enumerate_subagent_transcripts(transcript_path: &Path) -> Result<Vec<PathBuf>, String> {
    let Some(dir) = subagents_dir_for_transcript(transcript_path) else {
        return Ok(Vec::new());
    };
    let mut entries = match tokio::fs::read_dir(&dir).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(format!(
                "Subagent transcript directory unreadable ({}): {error}",
                dir.display()
            ));
        }
    };
    let unreadable =
        |error: std::io::Error| format!("Subagent transcript directory unreadable ({}): {error}", dir.display());
    let mut paths = Vec::new();
    while let Some(entry) = entries.next_entry().await.map_err(unreadable)? {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        let file_type = entry.file_type().await.map_err(unreadable)?;
        if !file_type.is_dir() {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}

static PROCESS_CAPTURE: OnceLock<Arc<RunCostCapture>> = OnceLock::new();

/// Grok's `Stop` / `StopFailure` / `StopCancelled` hooks run before
/// `turn_completed` is flushed to `updates.jsonl`. One follow-up poll after
/// this delay still records that row on a parked run.
pub const GROK_POST_HOOK_RECAPTURE_DELAY: Duration = Duration::from_millis(750);

/// Process-lifetime capture used by engine sweeps that have no `ServerState`.
/// Production `ServerState` holds the same `Arc` so live-hook capture and
/// teardown/sweep capture serialize on the same per-execution lock. Tests
/// that construct [`RunCostCapture::new`] get an isolated tail map.
pub fn process_run_cost_capture() -> &'static RunCostCapture {
    PROCESS_CAPTURE.get_or_init(|| Arc::new(RunCostCapture::new())).as_ref()
}

/// Shared process-lifetime handle cloned into production `ServerState`.
pub fn shared_run_cost_capture() -> Arc<RunCostCapture> {
    Arc::clone(PROCESS_CAPTURE.get_or_init(|| Arc::new(RunCostCapture::new())))
}

/// Incremental tails keyed by execution id, held on this instance.
#[derive(Default)]
pub struct RunCostCapture {
    tails: StdMutex<HashMap<String, Arc<Mutex<RunCostTail>>>>,
    delayed: StdMutex<HashMap<String, Vec<tokio::task::JoinHandle<()>>>>,
    #[cfg(any(test, feature = "test-support"))]
    persist_blocked: AtomicBool,
    #[cfg(any(test, feature = "test-support"))]
    credit_sync_blocked: AtomicBool,
}

/// Check a hub transcript against custody before opening it. Local paths have
/// no custody row and retain their ordinary filesystem semantics.
pub fn transcript_read_limit(db: &crate::work::WorkDb, path: &Path) -> Result<Option<u64>, CaptureError> {
    let root = boss_engine_driver::transcript_store::transcript_store_root()
        .map_err(|error| CaptureError::Permanent(error.to_string()))?;
    crate::hub::projection::Custody::new(db.clone(), root)
        .read_limit_at(path)
        .map_err(capture_error_from_custody)
}

impl RunCostCapture {
    pub fn new() -> Self {
        Self::default()
    }

    /// Hold [`Self::capture_and_persist`] in the transient-failure path so a
    /// later drain can replay the same transcript chunk.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_persist_blocked_for_test(&self, blocked: bool) {
        self.persist_blocked.store(blocked, Ordering::SeqCst);
    }

    /// Hold [`Self::capture_and_persist`] in the transient-failure path *after*
    /// polling the transcript (advancing the tail generation) and right before
    /// `sync_provider_credits` commits, so tests can verify pending credit
    /// replacement survives transient DB failures.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_credit_sync_blocked_for_test(&self, blocked: bool) {
        self.credit_sync_blocked.store(blocked, Ordering::SeqCst);
    }

    pub async fn capture_and_persist(
        &self,
        work_db: &crate::work::WorkDb,
        execution_id: &str,
        transcript_path: &Path,
        containment_root: Option<&Path>,
    ) -> Result<bool, CaptureError> {
        self.capture_and_persist_from(
            work_db,
            execution_id,
            transcript_path,
            containment_root,
            SubagentSource::Local,
        )
        .await
    }

    /// Like [`Self::capture_and_persist`], but states where the parent
    /// transcript came from so a hub-custody copy is not mistaken for the
    /// advertised path with a findable subagents directory.
    pub async fn capture_and_persist_from(
        &self,
        work_db: &crate::work::WorkDb,
        execution_id: &str,
        transcript_path: &Path,
        containment_root: Option<&Path>,
        subagent_source: SubagentSource,
    ) -> Result<bool, CaptureError> {
        self.capture_and_persist_from_inner(
            work_db,
            execution_id,
            transcript_path,
            containment_root,
            subagent_source,
            true,
        )
        .await
    }

    /// Like [`Self::capture_and_persist`], but a no-op when this execution has
    /// no in-memory tail (forgotten after teardown). Delayed Grok recapture
    /// uses this so a finished run cannot resurrect a leaked tail.
    pub async fn recapture_if_present(
        &self,
        work_db: &crate::work::WorkDb,
        execution_id: &str,
        transcript_path: &Path,
        containment_root: Option<&Path>,
    ) -> Result<bool, CaptureError> {
        self.capture_and_persist_from_inner(
            work_db,
            execution_id,
            transcript_path,
            containment_root,
            SubagentSource::Local,
            false,
        )
        .await
    }

    async fn capture_and_persist_from_inner(
        &self,
        work_db: &crate::work::WorkDb,
        execution_id: &str,
        transcript_path: &Path,
        containment_root: Option<&Path>,
        subagent_source: SubagentSource,
        insert_missing: bool,
    ) -> Result<bool, CaptureError> {
        #[cfg(any(test, feature = "test-support"))]
        if self.persist_blocked.load(Ordering::SeqCst) {
            return Err(CaptureError::Transient("run-cost persist blocked for test".to_owned()));
        }
        if is_opencode_journal(transcript_path)
            && work_db
                .get_metadata(boss_feature_flags::BEDROCK_USAGE_CAPTURE_FLAG)
                .map_err(|error| CaptureError::Transient(error.to_string()))?
                .as_deref()
                == Some("false")
        {
            return Ok(false);
        }
        let custody_limit = transcript_read_limit(work_db, transcript_path)?;
        // Determine hub-copy provenance centrally from custody so hook-triggered
        // captures (`persist_transcript_and_capture_cost`, cached-path hooks)
        // cannot treat a spoke custody transcript as `SubagentSource::Local`
        // and clear its incomplete marker.
        let subagent_source = if custody_limit.is_some() {
            SubagentSource::HubCopy
        } else {
            subagent_source
        };
        let limit = custody_limit.unwrap_or(u64::MAX);
        let state = {
            let mut guard = self.tails.lock().expect("run cost capture mutex poisoned");
            if insert_missing {
                guard
                    .entry(execution_id.to_owned())
                    .or_insert_with(|| Arc::new(Mutex::new(RunCostTail::default())))
                    .clone()
            } else {
                match guard.get(execution_id) {
                    Some(state) => state.clone(),
                    None => return Ok(false),
                }
            }
        };
        let mut state = state.lock().await;
        let capture_provider_usage = *state.capture_provider_usage.get_or_insert_with(|| {
            work_db
                .get_execution(execution_id)
                .ok()
                .is_some_and(|execution| execution.kind == boss_protocol::ExecutionKind::PrReviewGuide)
        });
        let full_replacement = state
            .poll(
                transcript_path,
                containment_root,
                capture_provider_usage,
                limit,
                subagent_source,
            )
            .await?;
        let current_reason = state.subagents_unreadable_reason().map(str::to_owned);
        if current_reason != state.warned_subagents_reason {
            if let Some(reason) = &current_reason {
                tracing::warn!(
                    execution_id,
                    transcript_path = %transcript_path.display(),
                    reason,
                    "subagent usage incomplete; recording partial usage as unavailable",
                );
            }
            state.warned_subagents_reason = current_reason;
        }
        let credit_records = state.provider_credit_records();
        let credit_full_replacement = full_replacement || state.pending_credit_replacement;
        let sync_credits = !credit_records.is_empty() || credit_full_replacement;
        let (turn_timing_records, subagents_incomplete) = state.turn_timing_payload();
        let turn_timing_full_replacement = full_replacement || state.pending_turn_timing_replacement;
        let sync_turn_timings = !turn_timing_records.is_empty() || subagents_incomplete || turn_timing_full_replacement;
        let mut wrote = false;
        if let Some(mut snapshot) = match state.snapshot() {
            Some(snapshot) => Some(snapshot),
            None if full_replacement => Some(RunCostSnapshot::default()),
            None => None,
        } {
            snapshot.full_replacement |= full_replacement;
            if is_opencode_journal(transcript_path) {
                // Keep Bedrock's established on-disk gross-input convention for
                // historical Codex runs and rollback. NativeUsage retains the
                // exact ConverseStream net counts; all report consumers subtract
                // cache reads once via normalise_run_tokens, yielding net input.
                snapshot.input_tokens = snapshot
                    .input_tokens
                    .zip(snapshot.cache_read_tokens)
                    .and_then(|(input, read)| input.checked_add(read));
            }
            // Keep the per-execution lock through the DB assignment so two hooks
            // cannot persist cumulative snapshots out of order.
            wrote |= work_db
                .set_run_cost_snapshot(execution_id, snapshot)
                .map_err(|error| CaptureError::Transient(error.to_string()))?;
        }
        if sync_credits {
            #[cfg(any(test, feature = "test-support"))]
            if self.credit_sync_blocked.load(Ordering::SeqCst) {
                return Err(CaptureError::Transient("credit sync blocked for test".to_owned()));
            }
            wrote |= work_db
                .sync_provider_credits(execution_id, &credit_records, credit_full_replacement)
                .map_err(|error| CaptureError::Transient(error.to_string()))?;
            state.pending_credit_replacement = false;
        }
        if sync_turn_timings {
            wrote |= work_db
                .sync_run_turn_timings(
                    execution_id,
                    &turn_timing_records,
                    subagents_incomplete,
                    turn_timing_full_replacement,
                )
                .map_err(|error| CaptureError::Transient(error.to_string()))?;
            state.pending_turn_timing_replacement = false;
        }
        Ok(wrote)
    }

    pub fn forget(&self, execution_id: &str) {
        if let Some(handles) = self
            .delayed
            .lock()
            .expect("run cost capture mutex poisoned")
            .remove(execution_id)
        {
            for handle in handles {
                handle.abort();
            }
        }
        self.tails
            .lock()
            .expect("run cost capture mutex poisoned")
            .remove(execution_id);
    }

    /// Track a delayed Grok recapture so [`Self::forget`] can abort it.
    pub fn track_delayed_recapture(&self, execution_id: &str, handle: tokio::task::JoinHandle<()>) {
        let mut delayed = self.delayed.lock().expect("run cost capture mutex poisoned");
        let handles = delayed.entry(execution_id.to_owned()).or_default();
        // Long runs fire this per hook; keep only recaptures still pending.
        handles.retain(|pending| !pending.is_finished());
        handles.push(handle);
    }

    /// Await delayed recapture tasks for one execution (tests).
    #[cfg(any(test, feature = "test-support"))]
    pub async fn drain_delayed_recapture(&self, execution_id: &str) {
        let handles = self
            .delayed
            .lock()
            .expect("run cost capture mutex poisoned")
            .remove(execution_id)
            .unwrap_or_default();
        for handle in handles {
            let _ = handle.await;
        }
    }

    /// Settlement state of the parent transcript's latest turn.
    /// Teardown uses this after capture to decide whether to drain a pending
    /// Claude native `turn_duration` row or interrupt a live open turn.
    pub async fn turn_settlement(&self, execution_id: &str) -> TurnSettlement {
        let state = self
            .tails
            .lock()
            .expect("run cost capture mutex poisoned")
            .get(execution_id)
            .cloned();
        let Some(state) = state else {
            return TurnSettlement::Settled;
        };
        let state = state.lock().await;
        state
            .parent_path
            .as_ref()
            .and_then(|path| state.tails.get(path))
            .map_or(TurnSettlement::Settled, |tail| {
                tail.accumulator.active_time.settlement()
            })
    }
}

fn is_opencode_journal(path: &Path) -> bool {
    path.file_name().and_then(|name| name.to_str()) == Some("acp-journal.jsonl")
}

/// Resolve or discover the primary transcript path and containment root for an
/// execution.
///
/// Prefers `work_runs.transcript_path` when already recorded. When no path was
/// recorded yet (for example a Codex worker that emits no hooks, or a Grok /
/// Antigravity worker that crashed or was stopped before its hook persisted),
/// scans the execution's isolated durable transcript containment root so no
/// completed model call is lost on teardown.
pub fn discover_execution_transcript_path(
    work_db: &crate::work::WorkDb,
    execution_id: &str,
) -> Option<(PathBuf, Option<PathBuf>)> {
    let driver = crate::driver_transcript::driver_for_spawned_execution(work_db, execution_id)?;
    let containment_root = driver.transcript_containment_root(execution_id).ok()?;
    if let Some(recorded) = work_db
        .transcript_path_for_execution(execution_id)
        .ok()
        .flatten()
        .filter(|path| !path.trim().is_empty())
    {
        return Some((PathBuf::from(recorded), containment_root));
    }
    let root = containment_root.as_ref()?;
    let (discovered, persist) = match driver.descriptor().harness {
        boss_engine_driver::HARNESS_GROK => {
            discover_grok_transcript_in_root(execution_id, root).map(|path| (path, true))?
        }
        boss_engine_driver::HARNESS_AGY => discover_agy_transcript_in_root(work_db, execution_id, root)?,
        boss_engine_driver::HARNESS_CODEX => discover_codex_transcript_in_root(work_db, execution_id, root)?,
        boss_engine_driver::HARNESS_OPENCODE => {
            let journal = root.join("acp-journal.jsonl");
            if !journal.exists() && !root.join("usage.jsonl").exists() {
                return None;
            }
            (journal, true)
        }
        _ => return None,
    };
    if persist {
        let _ = work_db.set_run_transcript_path_if_unset(execution_id, &discovered.to_string_lossy());
    }
    Some((discovered, containment_root))
}

fn discover_grok_transcript_in_root(execution_id: &str, root: &Path) -> Option<PathBuf> {
    if let Some((_, updates_path)) = boss_engine_driver::grok::session_files_for_run(execution_id)
        && (updates_path.exists() || updates_path.with_file_name("usage.json").exists())
    {
        return Some(updates_path);
    }
    let mut candidates = Vec::new();
    collect_files_bounded(root, 4, &mut candidates);
    for candidate in &candidates {
        if candidate.file_name().and_then(|n| n.to_str()) == Some("updates.jsonl") {
            return Some(candidate.clone());
        }
    }
    for candidate in &candidates {
        if candidate.file_name().and_then(|n| n.to_str()) == Some("usage.json") {
            return Some(candidate.with_file_name("updates.jsonl"));
        }
    }
    None
}

fn discover_agy_transcript_in_root(
    work_db: &crate::work::WorkDb,
    execution_id: &str,
    root: &Path,
) -> Option<(PathBuf, bool)> {
    if let Some(cid) = work_db
        .get_run_progress_session_identity(execution_id)
        .ok()
        .flatten()
        .filter(|id| !id.trim().is_empty())
    {
        let claimed = root
            .join(cid)
            .join(".system_generated")
            .join("logs")
            .join("transcript_full.jsonl");
        if claimed.exists() {
            return Some((claimed, true));
        }
    }
    let entries = std::fs::read_dir(root).ok()?;
    let mut found: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let candidate = entry
            .path()
            .join(".system_generated")
            .join("logs")
            .join("transcript_full.jsonl");
        if let Ok(meta) = std::fs::symlink_metadata(&candidate)
            && meta.is_file()
        {
            let started = agy_first_record_time(&candidate)
                .unwrap_or_else(|| meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH));
            found.push((started, candidate));
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    match found.len() {
        0 => None,
        1 => found.into_iter().next().map(|(_, path)| (path, true)),
        // Several conversations: the parent is the one whose first record is
        // earliest. Do not persist the heuristic; the parent keeps appending
        // after subagents finish, so mtime is not identity.
        _ => found.into_iter().next().map(|(_, path)| (path, false)),
    }
}

fn agy_first_record_time(path: &Path) -> Option<std::time::SystemTime> {
    let text = std::fs::read_to_string(path).ok()?;
    let line = text.lines().find(|line| !line.trim().is_empty())?;
    let value: Value = serde_json::from_str(line).ok()?;
    let stamp = value
        .get("created_at")
        .or_else(|| value.get("timestamp"))
        .and_then(Value::as_str)?;
    chrono::DateTime::parse_from_rfc3339(stamp)
        .ok()
        .map(|time| std::time::SystemTime::from(time.with_timezone(&chrono::Utc)))
}

fn discover_codex_transcript_in_root(
    work_db: &crate::work::WorkDb,
    execution_id: &str,
    root: &Path,
) -> Option<(PathBuf, bool)> {
    let workspace = work_db
        .get_execution(execution_id)
        .ok()?
        .workspace_path
        .filter(|path| !path.trim().is_empty())?;
    let ingress = crate::driver::AgentJsonlFileIngress {
        directory: root.to_owned(),
        filename_prefix: "rollout-".to_owned(),
        filename_suffix: ".jsonl".to_owned(),
        workspace_path: PathBuf::from(workspace),
    };
    let prepared = crate::driver::discovery::PreparedSource::with_baseline(ingress, HashSet::new()).ok()?;
    let scan = crate::driver::discovery::scan_once(&prepared).ok()?;
    match scan.matched.len() {
        1 => scan.matched.into_iter().next().map(|candidate| (candidate.path, true)),
        // Several validated rollouts: live ingress leaves this ambiguous rather
        // than binding the newest mtime. Final capture does the same.
        _ => None,
    }
}

fn collect_files_bounded(dir: &Path, max_depth: usize, out: &mut Vec<PathBuf>) {
    if max_depth == 0 || out.len() >= 256 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        if out.len() >= 256 {
            break;
        }
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if ft.is_file() {
            out.push(path);
        } else if ft.is_dir() {
            subdirs.push(path);
        }
    }
    subdirs.sort();
    for sub in subdirs {
        collect_files_bounded(&sub, max_depth - 1, out);
    }
}

/// Best-effort final transcript cost capture before an execution's driver state
/// is torn down. Ensures runs that fail, crash, time out, or are orphaned
/// without a live completion hook still persist every model call on disk.
pub async fn capture_final_run_cost_for_execution(
    work_db: &crate::work::WorkDb,
    execution_id: &str,
    capture: &RunCostCapture,
) {
    let db = work_db.clone();
    let id = execution_id.to_owned();
    let resolved = match tokio::task::spawn_blocking(move || discover_execution_transcript_path(&db, &id)).await {
        Ok(Some(pair)) => pair,
        Ok(None) | Err(_) => return,
    };
    let (path, containment_root) = resolved;
    let exists = tokio::fs::try_exists(&path).await.unwrap_or(false)
        || (path.file_name().and_then(|n| n.to_str()) == Some("updates.jsonl")
            && tokio::fs::try_exists(path.with_file_name("usage.json"))
                .await
                .unwrap_or(false));
    if !exists {
        return;
    }
    if let Err(error) = capture
        .capture_and_persist(work_db, execution_id, &path, containment_root.as_deref())
        .await
    {
        tracing::warn!(
            execution_id,
            transcript_path = %path.display(),
            %error,
            "best-effort final run cost capture skipped on error",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    #[test]
    fn assistant_records_replace_usage_by_message_id() {
        let mut accumulator = CostAccumulator::default();
        accumulator.ingest(
            Path::new("/tmp/transcript.jsonl"),
            &json!({
                "type": "assistant",
                "message": {
                    "id": "msg-1",
                    "model": "claude-opus",
                    "usage": {"input_tokens": 10, "output_tokens": 1}
                }
            }),
            true,
        );
        accumulator.ingest(
            Path::new("/tmp/transcript.jsonl"),
            &json!({
                "type": "assistant",
                "message": {
                    "id": "msg-1",
                    "model": "claude-opus",
                    "usage": {"input_tokens": 10, "output_tokens": 7}
                }
            }),
            true,
        );

        let snapshot = accumulator.snapshot().unwrap();
        assert_eq!(snapshot.rounds, Some(1));
        assert_eq!(snapshot.input_tokens, Some(10));
        assert_eq!(snapshot.output_tokens, Some(7));
        let provider_usage: Value = serde_json::from_str(&snapshot.provider_usage_json.unwrap()).unwrap();
        assert_eq!(
            provider_usage,
            json!({"claude:msg-1": {"input_tokens": 10, "output_tokens": 7}})
        );
    }

    #[test]
    fn provider_usage_is_omitted_unless_requested() {
        let mut accumulator = CostAccumulator::default();
        accumulator.ingest(
            Path::new("/tmp/transcript.jsonl"),
            &json!({
                "type": "assistant",
                "message": {
                    "id": "msg-1",
                    "model": "claude-opus",
                    "usage": {"input_tokens": 10, "output_tokens": 7}
                }
            }),
            false,
        );

        let snapshot = accumulator.snapshot().unwrap();
        assert_eq!(snapshot.input_tokens, Some(10));
        assert_eq!(snapshot.output_tokens, Some(7));
        assert_eq!(snapshot.provider_usage_json, None);
    }

    #[test]
    fn missing_turn_duration_remains_null() {
        let mut accumulator = CostAccumulator::default();
        accumulator.ingest(
            Path::new("/tmp/transcript.jsonl"),
            &json!({
                "type": "assistant",
                "message": {"id": "msg-1", "model": "claude-opus", "usage": {}}
            }),
            false,
        );

        assert_eq!(accumulator.snapshot().unwrap().agent_active_ms, None);
    }

    #[test]
    fn codex_native_records_capture_model_usage_rounds_and_duration() {
        let path = Path::new("/tmp/rollout.jsonl");
        let mut accumulator = CostAccumulator::default();
        accumulator.ingest(
            path,
            &json!({"type":"turn_context","payload":{"model":"gpt-5.6-terra"}}),
            true,
        );
        accumulator.ingest(
            path,
            &json!({"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{
                "input_tokens": 100,
                "cached_input_tokens": 80,
                "cache_write_input_tokens": 0,
                "output_tokens": 20
            }}}}),
            true,
        );
        accumulator.ingest(
            path,
            &json!({"type":"event_msg","payload":{
                "type":"task_complete",
                "turn_id":"turn-1",
                "duration_ms":321
            }}),
            true,
        );

        let snapshot = accumulator.snapshot().unwrap();
        assert_eq!(snapshot.model.as_deref(), Some("gpt-5.6-terra"));
        assert_eq!(snapshot.input_tokens, Some(100));
        assert_eq!(snapshot.cache_read_tokens, Some(80));
        assert_eq!(snapshot.output_tokens, Some(20));
        assert_eq!(snapshot.rounds, Some(1));
        assert_eq!(snapshot.agent_active_ms, Some(321));
    }

    #[tokio::test]
    async fn truncation_rebuilds_tokens_rounds_and_uuidless_durations() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("transcript.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"assistant","message":{"id":"old-1","model":"claude-opus","usage":{"input_tokens":100,"output_tokens":10}}}"#,
                "\n",
                r#"{"type":"assistant","message":{"id":"old-2","model":"claude-opus","usage":{"input_tokens":50,"output_tokens":5}}}"#,
                "\n",
                r#"{"type":"system","subtype":"turn_duration","durationMs":300}"#,
                "\n",
            ),
        )
        .unwrap();
        let mut tail = RunCostTail::default();
        assert!(
            !tail
                .poll(&path, None, false, u64::MAX, SubagentSource::Local)
                .await
                .unwrap()
        );
        let before = tail.snapshot().unwrap();
        assert_eq!(before.input_tokens, Some(150));
        assert_eq!(before.rounds, Some(2));
        assert_eq!(before.agent_active_ms, Some(300));

        std::fs::write(
            &path,
            concat!(
                r#"{"type":"assistant","message":{"id":"new","model":"claude-sonnet","usage":{"input_tokens":7,"output_tokens":2}}}"#,
                "\n",
                r#"{"type":"system","subtype":"turn_duration","durationMs":11}"#,
                "\n",
            ),
        )
        .unwrap();
        assert!(
            tail.poll(&path, None, false, u64::MAX, SubagentSource::Local)
                .await
                .unwrap()
        );
        let after = tail.snapshot().unwrap();
        assert_eq!(after.model.as_deref(), Some("claude-sonnet"));
        assert_eq!(after.input_tokens, Some(7));
        assert_eq!(after.output_tokens, Some(2));
        assert_eq!(after.rounds, Some(1));
        assert_eq!(after.agent_active_ms, Some(11));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn contained_cost_tail_rejects_symlink_replacement() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().unwrap();
        let root = dir.path().join("sessions");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("transcript.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"assistant","message":{"id":"safe","model":"claude-opus","usage":{"input_tokens":1}}}"#,
                "\n",
            ),
        )
        .unwrap();
        let outside = dir.path().join("outside.jsonl");
        std::fs::write(
            &outside,
            concat!(
                r#"{"type":"assistant","message":{"id":"stolen","model":"other","usage":{"input_tokens":999}}}"#,
                "\n",
            ),
        )
        .unwrap();

        let mut tail = RunCostTail::default();
        tail.poll(&path, Some(&root), false, u64::MAX, SubagentSource::Local)
            .await
            .unwrap();
        let downgrade_error = tail
            .poll(&path, None, false, u64::MAX, SubagentSource::Local)
            .await
            .unwrap_err();
        assert!(
            matches!(&downgrade_error, CaptureError::Permanent(message) if message.contains("containment downgrade")),
            "a contained cost tail must never become unrestricted: {downgrade_error}",
        );
        std::fs::remove_file(&path).unwrap();
        symlink(&outside, &path).unwrap();

        let error = tail
            .poll(&path, Some(&root), false, u64::MAX, SubagentSource::Local)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("transcript"),
            "contained run-cost tail must reject path replacement: {error}",
        );
        assert_eq!(tail.snapshot().unwrap().input_tokens, Some(1));
    }

    #[tokio::test]
    async fn claude_subagent_transcripts_are_folded_and_deduplicated_by_message_id() {
        let dir = TempDir::new().unwrap();
        let parent_path = dir.path().join("sess-1.jsonl");
        let subagents_dir = dir.path().join("sess-1").join("subagents");
        std::fs::create_dir_all(&subagents_dir).unwrap();

        std::fs::write(
            &parent_path,
            concat!(
                r#"{"type":"assistant","message":{"id":"msg-parent-1","model":"claude-opus-4-6","usage":{"input_tokens":100,"output_tokens":20,"cache_creation_input_tokens":50,"cache_read_input_tokens":200}}}"#,
                "\n",
                r#"{"type":"assistant","message":{"id":"msg-shared","model":"claude-opus-4-6","usage":{"input_tokens":30,"output_tokens":5,"cache_creation_input_tokens":10,"cache_read_input_tokens":40}}}"#,
                "\n",
                r#"{"type":"system","subtype":"turn_duration","uuid":"turn-p1","durationMs":1000}"#,
                "\n",
            ),
        )
        .unwrap();

        // Subagent 1 shares `msg-shared` with the parent and adds `msg-sub-1`.
        std::fs::write(
            subagents_dir.join("agent-a.jsonl"),
            concat!(
                r#"{"type":"assistant","message":{"id":"msg-shared","model":"claude-haiku-4-5","usage":{"input_tokens":30,"output_tokens":5,"cache_creation_input_tokens":10,"cache_read_input_tokens":40}}}"#,
                "\n",
                r#"{"type":"assistant","message":{"id":"msg-sub-1","model":"claude-haiku-4-5","usage":{"input_tokens":40,"output_tokens":10,"cache_creation_input_tokens":15,"cache_read_input_tokens":60}}}"#,
                "\n",
                r#"{"type":"system","subtype":"turn_duration","uuid":"turn-s1","durationMs":250}"#,
                "\n",
            ),
        )
        .unwrap();

        // Subagent 2 adds `msg-sub-2`.
        std::fs::write(
            subagents_dir.join("agent-b.jsonl"),
            concat!(
                r#"{"type":"assistant","message":{"id":"msg-sub-2","model":"claude-sonnet-4-6","usage":{"input_tokens":25,"output_tokens":8,"cache_creation_input_tokens":5,"cache_read_input_tokens":15}}}"#,
                "\n",
                r#"{"type":"system","subtype":"turn_duration","uuid":"turn-s2","durationMs":150}"#,
                "\n",
            ),
        )
        .unwrap();

        // Non-jsonl sidecar metadata files must be ignored.
        std::fs::write(subagents_dir.join("agent-a.meta.json"), r#"{"agentType":"Explore"}"#).unwrap();

        let mut tail = RunCostTail::default();
        tail.poll(&parent_path, None, false, u64::MAX, SubagentSource::Local)
            .await
            .unwrap();
        assert_eq!(tail.subagents_unreadable_reason(), None);

        let snapshot = tail.snapshot().unwrap();
        // Deduplicated sum: msg-parent-1 + msg-shared + msg-sub-1 + msg-sub-2
        assert_eq!(snapshot.input_tokens, Some(100 + 30 + 40 + 25));
        assert_eq!(snapshot.output_tokens, Some(20 + 5 + 10 + 8));
        assert_eq!(snapshot.cache_creation_tokens, Some(50 + 10 + 15 + 5));
        assert_eq!(snapshot.cache_read_tokens, Some(200 + 40 + 60 + 15));
        assert_eq!(snapshot.rounds, Some(4));
        assert_eq!(snapshot.agent_active_ms, Some(1000 + 250 + 150));
        // Subagents ran on haiku and sonnet, so no single model prices the total.
        assert!(snapshot.model_mixed);
        assert_eq!(snapshot.usage_unavailable, None);
    }

    #[tokio::test]
    async fn subagents_on_the_parent_model_keep_a_single_model_label() {
        let dir = TempDir::new().unwrap();
        let parent_path = dir.path().join("sess-same.jsonl");
        let subagents_dir = dir.path().join("sess-same").join("subagents");
        std::fs::create_dir_all(&subagents_dir).unwrap();
        std::fs::write(
            &parent_path,
            concat!(
                r#"{"type":"assistant","message":{"id":"p","model":"claude-opus-4-6","usage":{"input_tokens":1}}}"#,
                "\n",
            ),
        )
        .unwrap();
        std::fs::write(
            subagents_dir.join("agent-a.jsonl"),
            concat!(
                r#"{"type":"assistant","message":{"id":"s","model":"<synthetic>","usage":{"input_tokens":2}}}"#,
                "\n",
                r#"{"type":"assistant","message":{"id":"s2","model":"claude-opus-4-6","usage":{"input_tokens":3}}}"#,
                "\n",
            ),
        )
        .unwrap();
        let mut tail = RunCostTail::default();
        tail.poll(&parent_path, None, false, u64::MAX, SubagentSource::Local)
            .await
            .unwrap();
        let snapshot = tail.snapshot().unwrap();
        assert!(!snapshot.model_mixed);
        assert_eq!(snapshot.model.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(snapshot.input_tokens, Some(4));
        assert_eq!(snapshot.rounds, Some(2));
    }

    #[tokio::test]
    async fn hub_copy_of_delegated_claude_transcript_is_marked_incomplete() {
        let dir = TempDir::new().unwrap();
        let parent_path = dir.path().join("transcript-abc.jsonl");
        std::fs::write(
            &parent_path,
            concat!(
                r#"{"type":"assistant","message":{"id":"p","model":"claude-opus-4-6","content":[{"type":"tool_use","id":"tu-1","name":"Agent","input":{"prompt":"explore"}}],"usage":{"input_tokens":1}}}"#,
                "\n",
            ),
        )
        .unwrap();
        let mut tail = RunCostTail::default();
        tail.poll(&parent_path, None, false, u64::MAX, SubagentSource::HubCopy)
            .await
            .unwrap();
        let snapshot = tail.snapshot().unwrap();
        assert!(
            snapshot
                .usage_unavailable
                .as_deref()
                .is_some_and(|reason| reason.contains("spoke custody"))
        );
        assert_eq!(snapshot.input_tokens, Some(1));

        // Sidechain records in a hub copy also trigger the incomplete marker.
        let sidechain_path = dir.path().join("transcript-sidechain.jsonl");
        std::fs::write(
            &sidechain_path,
            concat!(
                r#"{"type":"assistant","isSidechain":true,"message":{"id":"p-sc","model":"claude-opus-4-6","usage":{"input_tokens":2}}}"#,
                "\n",
            ),
        )
        .unwrap();
        let mut sidechain_tail = RunCostTail::default();
        sidechain_tail
            .poll(&sidechain_path, None, false, u64::MAX, SubagentSource::HubCopy)
            .await
            .unwrap();
        assert!(
            sidechain_tail
                .snapshot()
                .unwrap()
                .usage_unavailable
                .as_deref()
                .is_some_and(|reason| reason.contains("spoke custody"))
        );
    }

    #[tokio::test]
    async fn hub_copy_of_claude_transcript_without_delegation_stays_complete() {
        let dir = TempDir::new().unwrap();
        let parent_path = dir.path().join("transcript-no-sub.jsonl");
        std::fs::write(
            &parent_path,
            concat!(
                r#"{"type":"assistant","message":{"id":"p","model":"claude-opus-4-6","content":[{"type":"tool_use","id":"tu-1","name":"Bash","input":{"command":"ls"}}],"usage":{"input_tokens":4}}}"#,
                "\n",
            ),
        )
        .unwrap();
        let mut tail = RunCostTail::default();
        tail.poll(&parent_path, None, false, u64::MAX, SubagentSource::HubCopy)
            .await
            .unwrap();
        let snapshot = tail.snapshot().unwrap();
        assert_eq!(snapshot.usage_unavailable, None);
        assert_eq!(snapshot.input_tokens, Some(4));
    }

    #[tokio::test]
    async fn mixed_model_survives_when_tails_converge_to_same_last_model() {
        let dir = TempDir::new().unwrap();
        let parent_path = dir.path().join("sess-converge.jsonl");
        let subagents_dir = dir.path().join("sess-converge").join("subagents");
        std::fs::create_dir_all(&subagents_dir).unwrap();

        let parent_turn_1 = concat!(
            r#"{"type":"assistant","message":{"id":"p1","model":"claude-opus-4-6","usage":{"input_tokens":100}}}"#,
            "\n",
        );
        std::fs::write(&parent_path, parent_turn_1).unwrap();
        std::fs::write(
            subagents_dir.join("agent-a.jsonl"),
            concat!(
                r#"{"type":"assistant","message":{"id":"s1","model":"claude-haiku-4-5","usage":{"input_tokens":20}}}"#,
                "\n",
            ),
        )
        .unwrap();

        let mut tail = RunCostTail::default();
        tail.poll(&parent_path, None, false, u64::MAX, SubagentSource::Local)
            .await
            .unwrap();
        let first = tail.snapshot().unwrap();
        assert!(first.model_mixed);
        assert_eq!(first.input_tokens, Some(120));

        // Poll 2: parent switches to haiku so both tails' last-seen model is haiku.
        // Cumulative usage still contains opus tokens, so model_mixed must stay true.
        let parent_turn_2 = concat!(
            r#"{"type":"assistant","message":{"id":"p2","model":"claude-haiku-4-5","usage":{"input_tokens":15}}}"#,
            "\n",
        );
        std::fs::write(&parent_path, format!("{parent_turn_1}{parent_turn_2}")).unwrap();
        tail.poll(&parent_path, None, false, u64::MAX, SubagentSource::Local)
            .await
            .unwrap();
        let second = tail.snapshot().unwrap();
        assert!(
            second.model_mixed,
            "mixed-model flag must remain set after parent converges to subagent's model"
        );
        assert_eq!(second.input_tokens, Some(135));

        // Truncating the parent to a single haiku record rebuilds its accumulator;
        // both tails now contain only haiku tokens in their current generations.
        std::fs::write(&parent_path, parent_turn_2).unwrap();
        assert!(
            tail.poll(&parent_path, None, false, u64::MAX, SubagentSource::Local)
                .await
                .unwrap()
        );
        let rebuilt = tail.snapshot().unwrap();
        assert!(!rebuilt.model_mixed);
        assert_eq!(rebuilt.model.as_deref(), Some("claude-haiku-4-5"));
        assert_eq!(rebuilt.input_tokens, Some(35));
    }

    #[tokio::test]
    async fn non_claude_transcripts_skip_subagent_enumeration() {
        let dir = TempDir::new().unwrap();
        let parent_path = dir.path().join("rollout.jsonl");
        std::fs::write(&parent_path, "{\"type\":\"event_msg\"}\n").unwrap();
        let mut tail = RunCostTail::default();
        tail.poll(&parent_path, None, false, u64::MAX, SubagentSource::HubCopy)
            .await
            .unwrap();
        assert_eq!(tail.subagents_unreadable_reason(), None);
    }

    #[tokio::test]
    async fn subagent_growth_between_polls_counts_without_double_counting() {
        let dir = TempDir::new().unwrap();
        let parent_path = dir.path().join("sess-grow.jsonl");
        let subagents_dir = dir.path().join("sess-grow").join("subagents");
        std::fs::create_dir_all(&subagents_dir).unwrap();
        std::fs::write(
            &parent_path,
            concat!(
                r#"{"type":"assistant","message":{"id":"p","model":"claude-opus-4-6","usage":{"input_tokens":1}}}"#,
                "\n",
            ),
        )
        .unwrap();
        let sub = subagents_dir.join("agent-a.jsonl");
        let first = concat!(
            r#"{"type":"assistant","message":{"id":"s1","model":"claude-opus-4-6","usage":{"input_tokens":10}}}"#,
            "\n",
        );
        std::fs::write(&sub, first).unwrap();
        // A directory named like a transcript must be skipped, not tailed.
        std::fs::create_dir_all(subagents_dir.join("odd.jsonl")).unwrap();

        let mut tail = RunCostTail::default();
        tail.poll(&parent_path, None, false, u64::MAX, SubagentSource::Local)
            .await
            .unwrap();
        assert_eq!(tail.snapshot().unwrap().input_tokens, Some(11));
        assert_eq!(tail.subagents_unreadable_reason(), None);

        let second = concat!(
            r#"{"type":"assistant","message":{"id":"s2","model":"claude-opus-4-6","usage":{"input_tokens":5}}}"#,
            "\n",
        );
        std::fs::write(&sub, format!("{first}{second}")).unwrap();
        tail.poll(&parent_path, None, false, u64::MAX, SubagentSource::Local)
            .await
            .unwrap();
        let snapshot = tail.snapshot().unwrap();
        assert_eq!(snapshot.input_tokens, Some(16));
        assert_eq!(snapshot.rounds, Some(3));
    }

    #[tokio::test]
    async fn failing_subagent_file_marks_incomplete_but_keeps_other_totals() {
        let dir = TempDir::new().unwrap();
        let parent_path = dir.path().join("sess-bad.jsonl");
        let subagents_dir = dir.path().join("sess-bad").join("subagents");
        std::fs::create_dir_all(&subagents_dir).unwrap();
        std::fs::write(
            &parent_path,
            concat!(
                r#"{"type":"assistant","message":{"id":"p","model":"claude-opus-4-6","usage":{"input_tokens":1}}}"#,
                "\n",
            ),
        )
        .unwrap();
        std::fs::write(
            subagents_dir.join("agent-a.jsonl"),
            concat!(
                r#"{"type":"assistant","message":{"id":"s1","model":"claude-opus-4-6","usage":{"input_tokens":10}}}"#,
                "\n",
            ),
        )
        .unwrap();
        // Invalid JSON is a permanent per-file failure without relying on
        // filesystem permission semantics.
        std::fs::write(subagents_dir.join("agent-b.jsonl"), "not json\n").unwrap();

        let mut tail = RunCostTail::default();
        tail.poll(&parent_path, None, false, u64::MAX, SubagentSource::Local)
            .await
            .unwrap();
        let snapshot = tail.snapshot().unwrap();
        assert!(
            snapshot
                .usage_unavailable
                .as_deref()
                .is_some_and(|reason| reason.contains("agent-b.jsonl"))
        );
        assert_eq!(snapshot.input_tokens, Some(11));
    }

    #[tokio::test]
    async fn missing_subagents_directory_preserves_parent_totals_without_error() {
        let dir = TempDir::new().unwrap();
        let parent_path = dir.path().join("sess-no-sub.jsonl");
        std::fs::write(
            &parent_path,
            concat!(
                r#"{"type":"assistant","message":{"id":"msg-1","model":"claude-opus-4-6","usage":{"input_tokens":12,"output_tokens":3}}}"#,
                "\n",
            ),
        )
        .unwrap();

        let mut tail = RunCostTail::default();
        tail.poll(&parent_path, None, false, u64::MAX, SubagentSource::Local)
            .await
            .unwrap();
        assert_eq!(tail.subagents_unreadable_reason(), None);

        let snapshot = tail.snapshot().unwrap();
        assert_eq!(snapshot.input_tokens, Some(12));
        assert_eq!(snapshot.output_tokens, Some(3));
        assert_eq!(snapshot.rounds, Some(1));
        assert_eq!(snapshot.usage_unavailable, None);
    }

    #[tokio::test]
    async fn unreadable_subagents_directory_marks_run_usage_incomplete() {
        let (dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_product(&db);
        let task = crate::test_support::create_test_chore(&db, &product, "unreadable subagents");
        let execution = crate::test_support::create_ready_chore_execution(&db, &task.id);
        db.create_run(
            boss_protocol::CreateRunInput::builder()
                .execution_id(&execution.id)
                .agent_id("worker")
                .status("completed")
                .build(),
        )
        .unwrap();

        let parent_path = dir.path().join("sess-unreadable.jsonl");
        std::fs::write(
            &parent_path,
            concat!(
                r#"{"type":"assistant","message":{"id":"msg-1","model":"claude-opus-4-6","usage":{"input_tokens":50,"output_tokens":9}}}"#,
                "\n",
            ),
        )
        .unwrap();
        // Make `<stem>/subagents` a regular file so `read_dir` fails
        // deterministically with ENOTDIR regardless of uid or chmod semantics,
        // and never leaves an uncleanable directory behind on panic.
        let session_dir = dir.path().join("sess-unreadable");
        std::fs::create_dir_all(&session_dir).unwrap();
        let subagents_path = session_dir.join("subagents");
        std::fs::write(&subagents_path, b"not a directory").unwrap();

        let capture = RunCostCapture::new();
        let persisted = capture
            .capture_and_persist(&db, &execution.id, &parent_path, None)
            .await
            .unwrap();
        assert!(persisted);

        let records = db.cost_records_for_window(0, i64::MAX).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].input_tokens, Some(50));
        assert_eq!(records[0].output_tokens, Some(9));
        let reason = records[0]
            .usage_unavailable
            .as_deref()
            .expect("unreadable subagents dir must set usage_unavailable");
        assert!(
            reason.contains("Subagent transcript directory unreadable"),
            "unexpected usage_unavailable reason: {reason}"
        );

        // Replacing the blocking file with a readable subagents directory on a
        // subsequent poll folds the subagent transcript and clears the marker.
        std::fs::remove_file(&subagents_path).unwrap();
        std::fs::create_dir_all(&subagents_path).unwrap();
        std::fs::write(
            subagents_path.join("agent-1.jsonl"),
            concat!(
                r#"{"type":"assistant","message":{"id":"msg-sub","model":"claude-haiku-4-5","usage":{"input_tokens":10,"output_tokens":2}}}"#,
                "\n",
            ),
        )
        .unwrap();
        capture
            .capture_and_persist(&db, &execution.id, &parent_path, None)
            .await
            .unwrap();
        let records = db.cost_records_for_window(0, i64::MAX).unwrap();
        assert_eq!(records[0].input_tokens, Some(60));
        assert_eq!(records[0].output_tokens, Some(11));
        assert_eq!(records[0].usage_unavailable, None);
    }

    #[test]
    fn permission_and_directory_io_errors_are_permanent() {
        for kind in [io::ErrorKind::PermissionDenied, io::ErrorKind::IsADirectory] {
            let error = CaptureError::from(TailError::Io(io::Error::from(kind)));
            assert!(
                !error.is_transient(),
                "{kind:?} on a hub transcript must not retry forever"
            );
        }
        let transient = CaptureError::from(TailError::Io(io::Error::from(io::ErrorKind::TimedOut)));
        assert!(transient.is_transient());
    }

    #[test]
    fn halted_and_invalid_custody_refusals_are_permanent() {
        for (state, reason) in [
            (boss_work_db::CustodyState::Halted, "a hole"),
            (boss_work_db::CustodyState::Invalid, "unusable"),
        ] {
            let error = capture_error_from_custody(anyhow::Error::from(crate::hub::projection::CustodyRefused {
                state,
                reason: reason.to_owned(),
            }));
            assert!(
                !error.is_transient(),
                "{state:?} custody must not hold the projector cursor"
            );
            assert!(error.to_string().contains(state.as_str()));
        }
    }
}

#[cfg(test)]
#[path = "run_cost/native_tests.rs"]
mod native_tests;

#[cfg(test)]
#[path = "run_cost/context_shape_tests.rs"]
mod context_shape_tests;
#[cfg(test)]
mod kiro_context_tests;

#[cfg(test)]
#[path = "run_cost/round_attribution_tests.rs"]
mod round_attribution_tests;
#[cfg(test)]
#[path = "run_cost/tool_classes_tests.rs"]
mod tool_classes_tests;
