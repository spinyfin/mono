//! Per-run tool-call class capture from Claude transcripts, Codex rollouts and
//! Antigravity transcripts.
//!
//! Runs in the same transcript pass as usage and context-shape capture. For
//! every tool call observed, assigns one of the eight
//! [`ToolCallClass`] buckets, measures the UTF-8 byte length of its tool result
//! when first written back into the transcript (distinct from carried tokens),
//! and for polls records the requested yield (`yield_time_ms` / timeout) and
//! observed wall-clock duration between call and output.
//!
//! Structured provider tools map directly. Shell commands (`Bash` on Claude,
//! `exec`/`exec_command`/`shell`/`shell_command` on Codex, `run_command` on
//! Antigravity) are classified by a
//! small, tested pattern table and explicitly marked approximate via
//! [`RunToolCalls::shell_classes_approximate`].
//!
//! The same pass feeds [`RoundAttribution`], which charges each model round's
//! tokens to the class of the call that caused it.
//!
//! Drivers whose transcripts are not captured here (Grok, Kiro) never mark this
//! accumulator active and keep `work_runs.tool_calls_json` NULL.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};

use boss_engine_codex_rollout::{
    CanonicalRolloutToolCall, canonical_rollout_tool_call, cell, coerce_command_to_string,
};
use boss_protocol::{RunToolCalls, ToolCallClass};
use serde_json::Value;

use super::round_attribution::{RoundAttribution, dominant};
use super::{ClaudeRecord, SYNTHETIC_MODEL, decode_claude_record, native, nonnegative_i64};

const MAX_SHELL_UNWRAP_DEPTH: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ObservedToolCall {
    class: ToolCallClass,
    shell_approximate: bool,
    timestamp_ms: Option<i64>,
    requested_yield_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ObservedToolResult {
    bytes: i64,
    timestamp_ms: Option<i64>,
    harness_wall_time_ms: Option<i64>,
}

/// Where an Antigravity transcript is: result rows carry no call id, so the
/// n-th result row after a planner step answers that step's n-th call.
#[derive(Debug, Clone, Copy)]
struct AgyStep {
    index: i64,
    calls: usize,
    results: usize,
}

#[derive(Debug, Clone, Default)]
struct AgyTranscripts {
    seen: bool,
    /// The last planner step of each transcript.
    steps: BTreeMap<PathBuf, AgyStep>,
}

/// Accumulates deduplicated tool calls and results from Claude, Codex or
/// Antigravity transcript lines.
#[derive(Debug, Clone, Default, bon::Builder)]
#[builder(on(String, into), builder_type(vis = "pub(self)"), start_fn(vis = "pub(self)"))]
pub(super) struct ToolCallAccumulator {
    /// Set once a real (non-synthetic) model call or tool call of a captured
    /// dialect is observed. Remains `false` for Grok and Kiro so
    /// `work_runs.tool_calls_json` stays NULL.
    saw_supported_dialect: bool,
    calls: BTreeMap<String, ObservedToolCall>,
    results: BTreeMap<String, ObservedToolResult>,
    agy: AgyTranscripts,
    rounds: RoundAttribution,
    compact_build: Option<super::compact_build::Receipts>,
}

impl ToolCallAccumulator {
    pub(super) fn ingest(&mut self, path: &Path, value: &Value) {
        match value.get("type").and_then(Value::as_str) {
            Some("assistant") => self.ingest_claude_assistant(path, value),
            Some("user") => self.ingest_claude_user(value),
            Some("tool_result") => self.ingest_claude_flat_tool_result(value),
            Some("response_item") => self.ingest_codex_response_item(path, value),
            Some("token_usage_record") => {
                if super::codex_usage_record_key(value).is_some() {
                    self.saw_supported_dialect = true;
                    self.rounds.observe_codex_usage_record(path, value);
                }
            }
            Some("event_msg") => match value.pointer("/payload/type").and_then(Value::as_str) {
                Some("token_count") if value.pointer("/payload/info").is_some_and(Value::is_object) => {
                    self.saw_supported_dialect = true;
                    self.rounds.observe_codex_token_count(path, value);
                }
                Some("task_started") => self.rounds.observe_codex_turn_start(path),
                _ => {}
            },
            Some("PLANNER_RESPONSE") => self.ingest_agy_planner(path, value),
            Some("USER_INPUT") => {
                self.agy.steps.remove(path);
                self.rounds.observe_agy_prompt(path);
            }
            Some(_) => self.ingest_agy_result(path, value),
            None => {}
        }
    }

    pub(super) fn saw_antigravity(&self) -> bool {
        self.agy.seen
    }

    pub(super) fn merge_from(&mut self, other: &Self) {
        self.saw_supported_dialect |= other.saw_supported_dialect;
        self.agy.seen |= other.agy.seen;
        self.rounds.merge_from(&other.rounds);
        if let Some(receipts) = &other.compact_build {
            self.compact_build.get_or_insert_default().merge(receipts);
        }
        for (id, call) in &other.calls {
            self.calls
                .entry(id.clone())
                .and_modify(|existing| {
                    if existing.timestamp_ms.is_none() {
                        existing.timestamp_ms = call.timestamp_ms;
                    }
                    if existing.requested_yield_ms.is_none() {
                        existing.requested_yield_ms = call.requested_yield_ms;
                    }
                })
                .or_insert_with(|| call.clone());
        }
        for (id, result) in &other.results {
            self.results
                .entry(id.clone())
                .and_modify(|existing| {
                    if existing.timestamp_ms.is_none() {
                        existing.timestamp_ms = result.timestamp_ms;
                    }
                    if existing.harness_wall_time_ms.is_none() {
                        existing.harness_wall_time_ms = result.harness_wall_time_ms;
                    }
                })
                .or_insert_with(|| result.clone());
        }
    }

    /// Reduce every observed tool call and correlated result into a
    /// [`RunToolCalls`], or `None` when no captured dialect was observed.
    pub(super) fn summarize(&self) -> Option<RunToolCalls> {
        if !self.saw_supported_dialect && self.calls.is_empty() {
            return None;
        }
        let mut summary = RunToolCalls::default();
        let mut poll_yield_sum: Option<i64> = None;
        let mut poll_wall_gap_sum: Option<i64> = None;
        let mut wait_wall_gap_sum: Option<i64> = None;

        for (id, call) in &self.calls {
            if call.shell_approximate {
                summary.shell_classes_approximate = true;
            }
            let bucket = summary.class_mut(call.class);
            bucket.calls = bucket.calls.saturating_add(1);
            if let Some(result) = self.results.get(id) {
                bucket.result_bytes = bucket.result_bytes.saturating_add(result.bytes);
                if matches!(call.class, ToolCallClass::Poll | ToolCallClass::Wait) {
                    let gap_ms = match (call.timestamp_ms, result.timestamp_ms) {
                        (Some(start), Some(end)) if end >= start => Some(end.saturating_sub(start)),
                        _ => result.harness_wall_time_ms,
                    };
                    if let Some(gap) = gap_ms {
                        let sum = if call.class == ToolCallClass::Poll {
                            &mut poll_wall_gap_sum
                        } else {
                            &mut wait_wall_gap_sum
                        };
                        *sum = Some(sum.unwrap_or(0).saturating_add(gap));
                    }
                }
            }
            if call.class == ToolCallClass::Poll
                && let Some(yield_ms) = call.requested_yield_ms
            {
                poll_yield_sum = Some(poll_yield_sum.unwrap_or(0).saturating_add(yield_ms));
            }
        }
        summary.poll_requested_yield_ms = poll_yield_sum;
        summary.poll_wall_gap_ms = poll_wall_gap_sum;
        summary.wait_wall_gap_ms = wait_wall_gap_sum;
        summary.round_tokens = self.rounds.summarize();
        summary.compact_build = self.compact_build.as_ref().map(super::compact_build::Receipts::summary);
        Some(summary)
    }

    pub(super) fn snapshot_json(&self) -> Option<String> {
        self.summarize().map(|summary| summary.encode_json())
    }

    fn ingest_claude_assistant(&mut self, path: &Path, value: &Value) {
        let Some(message) = value.get("message").and_then(Value::as_object) else {
            return;
        };
        if message.get("model").and_then(Value::as_str).map(str::trim) == Some(SYNTHETIC_MODEL) {
            return;
        }
        let message_id = message
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty());
        if message_id.is_some() {
            self.saw_supported_dialect = true;
        }
        let timestamp_ms = parse_timestamp_ms(value.get("timestamp").and_then(Value::as_str));
        let blocks = message.get("content").and_then(Value::as_array);
        let mut issued = None;
        for (index, block) in blocks.into_iter().flatten().enumerate() {
            if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                continue;
            }
            let Some(name) = block.get("name").and_then(Value::as_str) else {
                continue;
            };
            self.saw_supported_dialect = true;
            let input = block.get("input").unwrap_or(&Value::Null);
            let call_id = block
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(|id| format!("claude:{id}"))
                .unwrap_or_else(|| format!("claude:anon:{}:{index}", message_id.unwrap_or("unknown")));
            let (class, shell_approximate, requested_yield_ms) = classify_claude_tool(name, input);
            issued = dominant(issued, Some(class));
            self.record_call(
                call_id,
                ObservedToolCall {
                    class,
                    shell_approximate,
                    timestamp_ms,
                    requested_yield_ms,
                },
            );
        }
        if let Some(ClaudeRecord::Assistant { message_id, usage, .. }) = decode_claude_record(value) {
            self.rounds
                .observe_claude_message(path, value, &message_id, usage.as_ref(), issued);
        }
    }

    fn ingest_agy_planner(&mut self, path: &Path, value: &Value) {
        let Some((step, usage)) = native::planner_round(value) else {
            return;
        };
        self.saw_supported_dialect = true;
        self.agy.seen = true;
        let timestamp_ms = parse_timestamp_ms(value.get("created_at").and_then(Value::as_str));
        let calls = value.get("tool_calls").and_then(Value::as_array);
        let mut issued = None;
        for (index, call) in calls.into_iter().flatten().enumerate() {
            let name = call.get("name").and_then(Value::as_str).unwrap_or_default();
            let (class, shell_approximate, requested_yield_ms) =
                classify_agy_tool(name, call.get("args").unwrap_or(&Value::Null));
            issued = dominant(issued, Some(class));
            self.record_call(
                agy_call_id(path, step, index),
                ObservedToolCall {
                    class,
                    shell_approximate,
                    timestamp_ms,
                    requested_yield_ms,
                },
            );
        }
        self.agy.steps.insert(
            path.to_owned(),
            AgyStep {
                index: step,
                calls: calls.map_or(0, Vec::len),
                results: 0,
            },
        );
        self.rounds.observe_agy_planner(path, step, usage, issued);
    }

    /// A model-sourced row after a planner step that is not itself a planner
    /// step is the result of one of that step's calls.
    fn ingest_agy_result(&mut self, path: &Path, value: &Value) {
        if value.get("source").and_then(Value::as_str) != Some("MODEL") {
            return;
        }
        let Some(step) = self.agy.steps.get_mut(path).filter(|step| step.results < step.calls) else {
            return;
        };
        let id = agy_call_id(path, step.index, step.results);
        step.results += 1;
        let content = value.get("content").and_then(Value::as_str).unwrap_or_default();
        self.record_result(
            id,
            ObservedToolResult {
                bytes: i64::try_from(content.len()).unwrap_or(i64::MAX),
                timestamp_ms: parse_timestamp_ms(value.get("created_at").and_then(Value::as_str)),
                harness_wall_time_ms: None,
            },
        );
    }

    fn ingest_claude_user(&mut self, value: &Value) {
        let Some(content) = value.pointer("/message/content").and_then(Value::as_array) else {
            return;
        };
        let timestamp_ms = parse_timestamp_ms(value.get("timestamp").and_then(Value::as_str));
        for block in content {
            if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let Some(tool_use_id) = block
                .get("tool_use_id")
                .or_else(|| block.get("toolUseId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            let bytes = claude_tool_result_bytes(block.get("content"));
            self.compact_build
                .get_or_insert_default()
                .observe(block.get("content").unwrap_or(&Value::Null));
            self.record_result(
                format!("claude:{tool_use_id}"),
                ObservedToolResult {
                    bytes,
                    timestamp_ms,
                    harness_wall_time_ms: None,
                },
            );
        }
    }

    fn ingest_claude_flat_tool_result(&mut self, value: &Value) {
        let Some(tool_use_id) = value
            .get("tool_use_id")
            .or_else(|| value.get("toolUseId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            return;
        };
        let timestamp_ms = parse_timestamp_ms(value.get("timestamp").and_then(Value::as_str));
        let bytes = claude_tool_result_bytes(value.get("content"));
        self.compact_build
            .get_or_insert_default()
            .observe(value.get("content").unwrap_or(&Value::Null));
        self.record_result(
            format!("claude:{tool_use_id}"),
            ObservedToolResult {
                bytes,
                timestamp_ms,
                harness_wall_time_ms: None,
            },
        );
    }

    fn ingest_codex_response_item(&mut self, path: &Path, value: &Value) {
        let Some(payload) = value.get("payload").and_then(Value::as_object) else {
            return;
        };
        let Some(item_type) = payload.get("type").and_then(Value::as_str) else {
            return;
        };
        let timestamp_ms = parse_timestamp_ms(value.get("timestamp").and_then(Value::as_str));
        if boss_engine_codex_rollout::is_rollout_tool_call(item_type) {
            let Some(raw_name) = payload.get("name").and_then(Value::as_str) else {
                return;
            };
            let Some(canonical) = canonical_rollout_tool_call(item_type, payload) else {
                return;
            };
            self.saw_supported_dialect = true;
            let call_id = canonical
                .call_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(|id| format!("codex:{id}"))
                .unwrap_or_else(|| {
                    let ordinal = value
                        .get("ordinal")
                        .and_then(Value::as_i64)
                        .map(|n| n.to_string())
                        .unwrap_or_default();
                    let ts = value.get("timestamp").and_then(Value::as_str).unwrap_or_default();
                    format!("codex:anon:{ordinal}:{ts}:{raw_name}")
                });
            let (class, shell_approximate, requested_yield_ms) = classify_codex_tool(raw_name, &canonical);
            self.rounds.observe_codex_call(path, class);
            self.record_call(
                call_id,
                ObservedToolCall {
                    class,
                    shell_approximate,
                    timestamp_ms,
                    requested_yield_ms,
                },
            );
        } else if boss_engine_codex_rollout::is_rollout_tool_output(item_type) {
            let Some(call_id) = payload
                .get("call_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
            else {
                return;
            };
            let output = payload.get("output").unwrap_or(&Value::Null);
            self.compact_build.get_or_insert_default().observe(output);
            let flattened = boss_engine_codex_rollout::flatten_tool_output_text(output);
            let bytes = codex_tool_output_bytes(output, &flattened);
            let harness_wall_time_ms = cell::cell_output_wall_time_ms(&flattened);
            self.record_result(
                format!("codex:{call_id}"),
                ObservedToolResult {
                    bytes,
                    timestamp_ms,
                    harness_wall_time_ms,
                },
            );
        }
    }

    fn record_call(&mut self, id: String, call: ObservedToolCall) {
        self.calls
            .entry(id)
            .and_modify(|existing| {
                if existing.timestamp_ms.is_none() {
                    existing.timestamp_ms = call.timestamp_ms;
                }
                if existing.requested_yield_ms.is_none() {
                    existing.requested_yield_ms = call.requested_yield_ms;
                }
            })
            .or_insert(call);
    }

    fn record_result(&mut self, id: String, result: ObservedToolResult) {
        self.results
            .entry(id)
            .and_modify(|existing| {
                if existing.timestamp_ms.is_none() {
                    existing.timestamp_ms = result.timestamp_ms;
                }
                if existing.harness_wall_time_ms.is_none() {
                    existing.harness_wall_time_ms = result.harness_wall_time_ms;
                }
            })
            .or_insert(result);
    }
}

fn agy_call_id(path: &Path, step: i64, index: usize) -> String {
    format!("agy:{}:{step}:{index}", path.display())
}

fn parse_timestamp_ms(raw: Option<&str>) -> Option<i64> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

/// UTF-8 byte length of a Claude `tool_result` `content` payload when first
/// written back into the transcript.
fn claude_tool_result_bytes(content: Option<&Value>) -> i64 {
    let Some(content) = content else {
        return 0;
    };
    let bytes = match content {
        Value::Null => 0,
        Value::String(text) => text.len(),
        Value::Array(blocks) => blocks.iter().fold(0usize, |sum, block| {
            let block_len = match block {
                Value::String(text) => text.len(),
                Value::Object(obj) => obj.get("text").and_then(Value::as_str).map(str::len).unwrap_or(0),
                _ => 0,
            };
            sum.saturating_add(block_len)
        }),
        other => serde_json::to_string(other).map(|s| s.len()).unwrap_or(0),
    };
    i64::try_from(bytes).unwrap_or(i64::MAX)
}

/// UTF-8 byte length of a Codex `custom_tool_call_output` /
/// `function_call_output` payload when first written back into the rollout.
fn codex_tool_output_bytes(output: &Value, flattened: &str) -> i64 {
    let bytes = if !flattened.is_empty() {
        flattened.len()
    } else if let Value::Object(map) = output {
        if map.contains_key("text") {
            0
        } else {
            serde_json::to_string(output).map(|s| s.len()).unwrap_or(0)
        }
    } else {
        0
    };
    i64::try_from(bytes).unwrap_or(i64::MAX)
}

fn extract_requested_yield_ms(input: &Value, allow_timeout_field: bool) -> Option<i64> {
    input
        .get("yield_time_ms")
        .and_then(nonnegative_i64)
        .or_else(|| input.get("timeout_ms").and_then(nonnegative_i64))
        .or_else(|| {
            if allow_timeout_field && input.get("block").and_then(Value::as_bool) != Some(false) {
                input.get("timeout").and_then(nonnegative_i64)
            } else {
                None
            }
        })
}

/// Classify a Claude Code `tool_use` block.
pub(super) fn classify_claude_tool(name: &str, input: &Value) -> (ToolCallClass, bool, Option<i64>) {
    match name {
        "Read" | "NotebookRead" => (ToolCallClass::FileRead, false, None),
        "Grep" | "Glob" | "WebSearch" | "ToolSearch" => (ToolCallClass::Search, false, None),
        "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => (ToolCallClass::Edit, false, None),
        "Monitor" | "TaskOutput" | "BashOutput" => (
            ToolCallClass::Poll,
            false,
            extract_requested_yield_ms(input, name == "TaskOutput"),
        ),
        "Bash" => {
            let cmd = input.get("command").and_then(Value::as_str).unwrap_or("");
            (classify_shell_command(cmd), true, None)
        }
        _ => (ToolCallClass::Other, false, None),
    }
}

/// Classify one Antigravity `tool_calls` entry. The driver maps most native
/// names onto Claude's; the rest are matched here.
pub(super) fn classify_agy_tool(name: &str, args: &Value) -> (ToolCallClass, bool, Option<i64>) {
    match name {
        "view_file" => (ToolCallClass::FileRead, false, None),
        // Lists or prods background tasks.
        "manage_task" => (ToolCallClass::Poll, false, None),
        _ => {
            let (name, input) = boss_engine_driver::agy::canonical_tool_call(name, args);
            classify_claude_tool(&name, &input)
        }
    }
}

/// Classify a Codex rollout `custom_tool_call` / `function_call`.
pub(super) fn classify_codex_tool(
    raw_name: &str,
    canonical: &CanonicalRolloutToolCall,
) -> (ToolCallClass, bool, Option<i64>) {
    let dialect_name = cell::dialect_tool_name(raw_name);
    if cell::is_cell_wait_tool(dialect_name) || cell::is_write_stdin_tool(dialect_name) {
        return (
            ToolCallClass::Poll,
            false,
            extract_requested_yield_ms(&canonical.tool_input, false),
        );
    }
    match dialect_name {
        "exec" | "exec_command" => {
            if !canonical.issues_command {
                let script = canonical.tool_input.get("script").and_then(Value::as_str).unwrap_or("");
                if cell::script_is_continuation_only(script) {
                    return (
                        ToolCallClass::Poll,
                        false,
                        cell::write_stdin_yield_time_ms_from_script(script),
                    );
                }
                if cell::script_calls_tool(script, "apply_patch") {
                    return (ToolCallClass::Edit, false, None);
                }
                if cell::script_calls_tool(script, "setTimeout") {
                    return (ToolCallClass::Wait, false, None);
                }
                return (ToolCallClass::Other, false, None);
            }
            let cmd = canonical
                .tool_input
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("");
            (classify_shell_command(cmd), true, None)
        }
        "shell" | "shell_command" => {
            let value = canonical
                .tool_input
                .get("command")
                .or_else(|| canonical.tool_input.get("cmd"))
                .unwrap_or(&canonical.tool_input);
            let class = match value {
                Value::Array(items) => classify_shell_argv(items),
                other => classify_shell_command(&coerce_command_to_string(other)),
            };
            (class, true, None)
        }
        "apply_patch" => (ToolCallClass::Edit, false, None),
        "read_file" | "open_file" | "view_file" => (ToolCallClass::FileRead, false, None),
        "grep" | "grep_files" | "find_files" | "search" | "web_search" => (ToolCallClass::Search, false, None),
        "wait_agent" => (ToolCallClass::Wait, false, None),
        _ => (ToolCallClass::Other, false, None),
    }
}

// ── Approximate shell command classification table ────────────────────────

/// Assign one [`ToolCallClass`] to a shell command string using the tested
/// pattern table. Results are explicitly labelled approximate on the run.
pub(super) fn classify_shell_command(command: &str) -> ToolCallClass {
    classify_shell_command_depth(command, 0)
}

fn classify_shell_command_depth(command: &str, depth: usize) -> ToolCallClass {
    let mut best = ToolCallClass::Other;
    for segment in split_shell_segments(command) {
        let class = classify_shell_segment(&segment, depth);
        if class_priority(class) > class_priority(best) {
            best = class;
        }
    }
    best
}

/// Precedence when one compound shell command combines multiple segments (for
/// example `bazel test //foo | tail -n 40` -> `BuildOrTest`, `rg foo | head` ->
/// `Search`, `sleep 10 && gh pr checks` -> `CiWatch`), and when parallel calls of
/// different classes cause one model round.
pub(super) const fn class_priority(class: ToolCallClass) -> u8 {
    match class {
        ToolCallClass::Other => 0,
        ToolCallClass::FileRead => 1,
        ToolCallClass::Search => 2,
        ToolCallClass::Poll => 3,
        ToolCallClass::Wait => 4,
        ToolCallClass::Edit => 5,
        ToolCallClass::BuildOrTest => 6,
        ToolCallClass::CiWatch => 7,
    }
}

fn classify_shell_argv(items: &[Value]) -> ToolCallClass {
    let argv: Vec<String> = items
        .iter()
        .filter_map(|v| match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            Value::Bool(b) => Some(b.to_string()),
            _ => None,
        })
        .collect();
    let tokens = unwrap_prefixes(&argv);
    if let Some(first) = tokens.first()
        && matches!(command_basename(first), "sh" | "bash" | "zsh" | "dash")
        && let Some(script) = shell_c_script(&tokens[1..])
    {
        return classify_shell_command_depth(script, 1);
    }
    let joined = shlex::try_join(argv.iter().map(String::as_str)).unwrap_or_else(|_| argv.join(" "));
    classify_shell_command(&joined)
}

fn split_shell_segments(command: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = command.chars().collect();
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut pending_heredocs: VecDeque<(String, bool)> = VecDeque::new();

    while i < chars.len() {
        let ch = chars[i];
        if !in_single && ch == '\\' && i + 1 < chars.len() {
            current.push(ch);
            current.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            current.push(ch);
            i += 1;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            current.push(ch);
            i += 1;
            continue;
        }
        if !in_single && !in_double {
            if ch == '<' && i + 1 < chars.len() && chars[i + 1] == '<' && (i + 2 >= chars.len() || chars[i + 2] != '<')
            {
                if let Some(heredoc) = consume_heredoc_delimiter(&chars, &mut i, &mut current) {
                    pending_heredocs.push_back(heredoc);
                }
                continue;
            }
            let is_separator = match ch {
                ';' | '\n' | '|' => true,
                '&' => {
                    let prev_is_gt = i > 0 && chars[i - 1] == '>';
                    let next_is_gt = i + 1 < chars.len() && chars[i + 1] == '>';
                    !prev_is_gt && !next_is_gt
                }
                _ => false,
            };
            if is_separator {
                let trimmed = current.trim();
                if !trimmed.is_empty() {
                    segments.push(trimmed.to_owned());
                }
                current.clear();
                // Consume second char of `&&` or `||`.
                if (ch == '&' || ch == '|') && i + 1 < chars.len() && chars[i + 1] == ch {
                    i += 2;
                } else {
                    i += 1;
                }
                if ch == '\n' {
                    while let Some((delim, strip_tabs)) = pending_heredocs.pop_front() {
                        skip_heredoc_body(&chars, &mut i, &delim, strip_tabs);
                    }
                }
                continue;
            }
        }
        current.push(ch);
        i += 1;
    }
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        segments.push(trimmed.to_owned());
    }
    segments
}

fn consume_heredoc_delimiter(chars: &[char], i: &mut usize, current: &mut String) -> Option<(String, bool)> {
    current.push('<');
    current.push('<');
    *i += 2;
    let mut strip_tabs = false;
    if *i < chars.len() && chars[*i] == '-' {
        strip_tabs = true;
        current.push('-');
        *i += 1;
    }
    while *i < chars.len() && matches!(chars[*i], ' ' | '\t') {
        current.push(chars[*i]);
        *i += 1;
    }
    let mut delim = String::new();
    let mut q_single = false;
    let mut q_double = false;
    while *i < chars.len() {
        let ch = chars[*i];
        if !q_single && ch == '\\' && *i + 1 < chars.len() && chars[*i + 1] != '\n' {
            current.push(ch);
            current.push(chars[*i + 1]);
            delim.push(chars[*i + 1]);
            *i += 2;
            continue;
        }
        if ch == '\'' && !q_double {
            q_single = !q_single;
            current.push(ch);
            *i += 1;
            continue;
        }
        if ch == '"' && !q_single {
            q_double = !q_double;
            current.push(ch);
            *i += 1;
            continue;
        }
        if !q_single && !q_double && (ch.is_whitespace() || matches!(ch, ';' | '&' | '|' | '<' | '>' | '(' | ')')) {
            break;
        }
        current.push(ch);
        delim.push(ch);
        *i += 1;
    }
    (!delim.is_empty()).then_some((delim, strip_tabs))
}

fn skip_heredoc_body(chars: &[char], i: &mut usize, delim: &str, strip_tabs: bool) {
    while *i < chars.len() {
        let line_start = *i;
        while *i < chars.len() && chars[*i] != '\n' {
            *i += 1;
        }
        let mut line: String = chars[line_start..*i].iter().collect();
        if *i < chars.len() && chars[*i] == '\n' {
            *i += 1;
        }
        if line.ends_with('\r') {
            line.pop();
        }
        let candidate = if strip_tabs {
            line.trim_start_matches('\t')
        } else {
            line.as_str()
        };
        if candidate == delim {
            break;
        }
    }
}

#[derive(Debug, Default)]
struct ParsedSegment {
    tokens: Vec<String>,
    has_file_write_redirect: bool,
}

fn parse_shell_segment(segment: &str) -> ParsedSegment {
    let mut raw_tokens = Vec::new();
    let mut current = String::new();
    let mut has_token = false;
    let chars: Vec<char> = segment.chars().collect();
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;

    while i < chars.len() {
        let ch = chars[i];
        if !in_single && ch == '\\' && i + 1 < chars.len() {
            current.push(chars[i + 1]);
            has_token = true;
            i += 2;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            has_token = true;
            i += 1;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            has_token = true;
            i += 1;
            continue;
        }
        if !in_single && !in_double {
            if ch.is_whitespace() {
                if has_token {
                    raw_tokens.push(std::mem::take(&mut current));
                    has_token = false;
                }
                i += 1;
                continue;
            }
            if ch == '#' && !has_token {
                break;
            }
            if ch == '>' || ch == '<' {
                // Keep fd prefix like `2>` or `&>` attached to the operator.
                let is_fd_prefix = has_token
                    && (current == "&" || (!current.is_empty() && current.bytes().all(|b| b.is_ascii_digit())));
                if !is_fd_prefix && has_token {
                    raw_tokens.push(std::mem::take(&mut current));
                }
                current.push(ch);
                i += 1;
                if i < chars.len() && (chars[i] == ch || chars[i] == '&') {
                    current.push(chars[i]);
                    i += 1;
                    // Handle `2>&1` / `>&2`
                    while i < chars.len() && !chars[i].is_whitespace() {
                        current.push(chars[i]);
                        i += 1;
                    }
                }
                raw_tokens.push(std::mem::take(&mut current));
                has_token = false;
                continue;
            }
        }
        current.push(ch);
        has_token = true;
        i += 1;
    }
    if has_token {
        raw_tokens.push(current);
    }

    let mut parsed = ParsedSegment::default();
    let mut idx = 0;
    while idx < raw_tokens.len() {
        let tok = &raw_tokens[idx];
        if is_output_redirect_op(tok) {
            let target = raw_tokens.get(idx + 1).map(String::as_str);
            if !target.is_some_and(is_dev_null_or_fd) {
                parsed.has_file_write_redirect = true;
            }
            idx += 2;
            continue;
        }
        if is_attached_output_redirect(tok) {
            if !is_benign_attached_redirect(tok) {
                parsed.has_file_write_redirect = true;
            }
            idx += 1;
            continue;
        }
        if is_input_redirect_op(tok) {
            idx += 2;
            continue;
        }
        parsed.tokens.push(tok.clone());
        idx += 1;
    }
    parsed
}

fn is_output_redirect_op(tok: &str) -> bool {
    matches!(tok, ">" | ">>" | "1>" | "1>>" | "2>" | "2>>" | "&>" | "&>>")
}

fn is_input_redirect_op(tok: &str) -> bool {
    matches!(tok, "<" | "<<" | "<<<" | "<<-")
}

fn is_attached_output_redirect(tok: &str) -> bool {
    let stripped = tok.trim_start_matches(|c: char| c.is_ascii_digit() || c == '&');
    stripped.starts_with('>')
}

fn is_benign_attached_redirect(tok: &str) -> bool {
    let stripped = tok.trim_start_matches(|c: char| c.is_ascii_digit() || c == '&');
    let Some(rest) = stripped.strip_prefix(">>").or_else(|| stripped.strip_prefix('>')) else {
        return true;
    };
    rest.starts_with('&') || is_dev_null_or_fd(rest)
}

fn is_dev_null_or_fd(target: &str) -> bool {
    target == "/dev/null" || target.starts_with('&')
}

fn is_env_assignment(tok: &str) -> bool {
    let Some((name, _)) = tok.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name.bytes().enumerate().all(|(idx, b)| {
            if idx == 0 {
                b.is_ascii_alphabetic() || b == b'_'
            } else {
                b.is_ascii_alphanumeric() || b == b'_'
            }
        })
}

fn command_basename(token: &str) -> &str {
    token.rsplit('/').next().unwrap_or(token)
}

fn unwrap_prefixes(tokens: &[String]) -> &[String] {
    let mut slice = tokens;
    loop {
        let Some(first) = slice.first().map(String::as_str) else {
            return slice;
        };
        if matches!(first, "if" | "then" | "do" | "else" | "elif" | "!" | "{" | "(") || is_env_assignment(first) {
            slice = &slice[1..];
            continue;
        }
        let base = command_basename(first);
        match base {
            "env" => {
                let mut i = 1;
                while i < slice.len() {
                    let arg = slice[i].as_str();
                    if arg == "--" {
                        i += 1;
                        break;
                    }
                    if matches!(arg, "-u" | "-C" | "-S" | "--unset" | "--chdir") {
                        i = (i + 2).min(slice.len());
                        continue;
                    }
                    if arg.starts_with('-') || is_env_assignment(arg) {
                        i += 1;
                        continue;
                    }
                    break;
                }
                slice = &slice[i..];
            }
            "command" | "builtin" | "nohup" | "time" | "exec" => {
                let mut i = 1;
                while i < slice.len() && slice[i].starts_with('-') {
                    if slice[i] == "--" {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                slice = &slice[i..];
            }
            "nice" => {
                let mut i = 1;
                while i < slice.len() && slice[i].starts_with('-') {
                    if slice[i] == "-n" {
                        i = (i + 2).min(slice.len());
                    } else {
                        i += 1;
                    }
                }
                slice = &slice[i..];
            }
            "timeout" => {
                let mut i = 1;
                while i < slice.len() && slice[i].starts_with('-') {
                    if matches!(slice[i].as_str(), "-k" | "-s" | "--kill-after" | "--signal") {
                        i = (i + 2).min(slice.len());
                    } else {
                        i += 1;
                    }
                }
                // Skip duration positional argument.
                if i < slice.len() {
                    i += 1;
                }
                slice = &slice[i..];
            }
            "xargs" => {
                let mut i = 1;
                while i < slice.len() && slice[i].starts_with('-') {
                    if matches!(slice[i].as_str(), "-I" | "-n" | "-P" | "-L" | "-d" | "-E" | "-J") {
                        i = (i + 2).min(slice.len());
                    } else {
                        i += 1;
                    }
                }
                if i < slice.len() {
                    slice = &slice[i..];
                } else {
                    return slice;
                }
            }
            _ => return slice,
        }
    }
}

fn shell_c_script(args: &[String]) -> Option<&str> {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            break;
        }
        if !arg.starts_with('-') {
            break;
        }
        if arg == "-o" || arg == "+o" {
            i += 2;
            continue;
        }
        if !arg.starts_with("--") && arg[1..].contains('c') {
            return args.get(i + 1).map(String::as_str);
        }
        i += 1;
    }
    None
}

fn subcommands<'a>(args: &'a [String], value_flags: &[&str]) -> (Option<&'a str>, Option<&'a str>) {
    let mut first = None;
    let mut second = None;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            break;
        }
        if value_flags.contains(&arg) {
            i += 2;
            continue;
        }
        if arg.starts_with('-') {
            i += 1;
            continue;
        }
        if first.is_none() {
            first = Some(arg);
        } else {
            second = Some(arg);
            break;
        }
        i += 1;
    }
    (first, second)
}

fn classify_shell_segment(segment: &str, depth: usize) -> ToolCallClass {
    let parsed = parse_shell_segment(segment);
    let tokens = unwrap_prefixes(&parsed.tokens);
    let Some(first) = tokens.first() else {
        return if parsed.has_file_write_redirect {
            ToolCallClass::Edit
        } else {
            ToolCallClass::Other
        };
    };
    let cmd = command_basename(first);
    let args = &tokens[1..];

    if depth < MAX_SHELL_UNWRAP_DEPTH
        && matches!(cmd, "sh" | "bash" | "zsh" | "dash")
        && let Some(inner) = shell_c_script(args)
    {
        let inner_class = classify_shell_command_depth(inner, depth + 1);
        return if parsed.has_file_write_redirect && class_priority(ToolCallClass::Edit) > class_priority(inner_class) {
            ToolCallClass::Edit
        } else {
            inner_class
        };
    }

    let command_class = match cmd {
        // CI watch
        "gh" => match subcommands(args, &["-R", "--repo"]) {
            (Some("pr"), Some("checks")) | (Some("run"), Some("watch" | "view" | "list")) => ToolCallClass::CiWatch,
            _ => ToolCallClass::Other,
        },
        "bk" | "buildkite" => match subcommands(args, &["-p", "--pipeline"]) {
            (Some("build"), Some("watch" | "view")) => ToolCallClass::CiWatch,
            _ => ToolCallClass::Other,
        },

        // Build or test (and format/fix subcommands under the same driver binaries)
        "bazel" | "bazelisk" => match subcommands(args, &["--output_base", "--output_user_root", "--bazelrc"]) {
            (Some("query" | "cquery" | "aquery"), _) => ToolCallClass::Search,
            _ => ToolCallClass::BuildOrTest,
        },
        "checkleft" => match subcommands(args, &["--config", "--root"]) {
            (Some("fix"), _) => ToolCallClass::Edit,
            _ => ToolCallClass::BuildOrTest,
        },
        "cargo" => match subcommands(args, &["--manifest-path", "-p", "--package"]) {
            (Some("fmt"), _) => ToolCallClass::Edit,
            _ => ToolCallClass::BuildOrTest,
        },
        "go" => match subcommands(args, &[]) {
            (Some("test" | "build" | "vet"), _) => ToolCallClass::BuildOrTest,
            (Some("fmt"), _) => ToolCallClass::Edit,
            _ => ToolCallClass::Other,
        },
        "swift" => match subcommands(args, &["--package-path"]) {
            (Some("test" | "build"), _) => ToolCallClass::BuildOrTest,
            _ => ToolCallClass::Other,
        },
        "npm" | "yarn" | "pnpm" | "bun" => match subcommands(args, &["--prefix", "-C", "--cwd"]) {
            (Some("test" | "build" | "lint" | "typecheck" | "check"), _) => ToolCallClass::BuildOrTest,
            (Some("run"), Some(script))
                if script.contains("test")
                    || script.contains("build")
                    || script.contains("lint")
                    || script.contains("check")
                    || script.contains("typecheck") =>
            {
                ToolCallClass::BuildOrTest
            }
            (Some("run"), Some(script)) if script.contains("fmt") || script.contains("format") => ToolCallClass::Edit,
            _ => ToolCallClass::Other,
        },
        "python" | "python3" => {
            let mut is_test_runner = false;
            for pair in args.windows(2) {
                if pair[0] == "-m" && matches!(pair[1].as_str(), "pytest" | "unittest" | "mypy" | "ruff" | "compileall")
                {
                    is_test_runner = true;
                    break;
                }
            }
            if is_test_runner {
                ToolCallClass::BuildOrTest
            } else {
                ToolCallClass::Other
            }
        }
        "rustc" | "clippy-driver" | "pytest" | "mypy" | "ruff" | "flake8" | "eslint" | "tsc" | "jest" | "vitest"
        | "mocha" | "make" | "gmake" | "cmake" | "ninja" | "ctest" | "xcodebuild" | "gradle" | "gradlew" | "mvn" => {
            ToolCallClass::BuildOrTest
        }

        // Wait
        "sleep" | "wait" => ToolCallClass::Wait,

        // Poll
        "tmux" => match subcommands(args, &["-L", "-S", "-f"]) {
            (Some("capture-pane" | "list-panes" | "list-sessions" | "has-session"), _) => ToolCallClass::Poll,
            _ => ToolCallClass::Other,
        },
        "kill" if args.iter().any(|arg| arg == "-0") => ToolCallClass::Poll,

        // Edit
        "apply_patch" | "patch" | "rustfmt" | "gofmt" | "prettier" | "clang-format" | "swiftformat" | "black"
        | "isort" | "shfmt" | "buildifier" | "tee" | "mv" | "cp" | "rm" | "mkdir" | "rmdir" | "touch" | "chmod"
        | "chown" | "ln" | "truncate" | "install" => ToolCallClass::Edit,
        "sed" => {
            let in_place = args.iter().any(|arg| {
                arg == "-i"
                    || arg == "--in-place"
                    || arg.starts_with("--in-place=")
                    || (arg.starts_with("-i") && !arg.starts_with("--"))
            });
            if in_place {
                ToolCallClass::Edit
            } else {
                ToolCallClass::FileRead
            }
        }
        "perl" => {
            let in_place = args
                .iter()
                .any(|arg| arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('i'));
            if in_place {
                ToolCallClass::Edit
            } else {
                ToolCallClass::Other
            }
        }

        // Search
        "rg" | "ripgrep" | "grep" | "egrep" | "fgrep" | "ag" | "ack" | "fd" | "fdfind" | "find" | "ls" | "ll"
        | "la" | "tree" | "locate" | "which" | "whereis" | "type" => ToolCallClass::Search,

        // VCS read/search vs other
        "git" => match subcommands(args, &["-C", "--git-dir", "--work-tree", "-c"]) {
            (Some("grep" | "ls-files" | "ls-tree"), _) => ToolCallClass::Search,
            (
                Some("show" | "diff" | "log" | "status" | "blame" | "branch" | "rev-parse" | "cat-file" | "shortlog"),
                _,
            ) => ToolCallClass::FileRead,
            _ => ToolCallClass::Other,
        },
        "jj" => match subcommands(args, &["-R", "--repository", "--config", "--color"]) {
            (Some("file"), Some("list" | "search")) => ToolCallClass::Search,
            (Some("file"), Some("show" | "annotate")) => ToolCallClass::FileRead,
            (Some("op" | "operation"), Some("log" | "show")) => ToolCallClass::FileRead,
            (Some("diff" | "log" | "status" | "st" | "show" | "evolog"), _) => ToolCallClass::FileRead,
            _ => ToolCallClass::Other,
        },

        // File read
        "cat" | "head" | "tail" | "nl" | "bat" | "less" | "more" | "wc" | "stat" | "file" | "readlink" | "realpath"
        | "cut" | "awk" | "gawk" | "jq" | "yq" | "strings" | "hexdump" | "xxd" | "od" | "diff" | "cmp" | "comm"
        | "sort" | "uniq" | "tr" | "fold" | "column" => ToolCallClass::FileRead,

        _ => ToolCallClass::Other,
    };

    if parsed.has_file_write_redirect && class_priority(ToolCallClass::Edit) > class_priority(command_class) {
        ToolCallClass::Edit
    } else {
        command_class
    }
}
