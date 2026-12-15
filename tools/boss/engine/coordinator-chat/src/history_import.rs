//! SQLite-free parsing and redaction of existing coordinator transcripts.
//!
//! Three sources are normalized into plain [`ImportedSession`] records:
//! surviving `coordinator-chat/<generation_id>/` directories (the engine's
//! own reduced ACP generations), Claude Code's
//! `~/.claude/projects/<encoded-cwd>/*.jsonl`, and Codex rollout
//! `rollout-*.jsonl` files. The app crate resolves product attribution and
//! persists the records idempotently into `WorkDb`; this crate deliberately
//! has no `boss-work-db` dependency.
//!
//! Every text-bearing field is scrubbed through the exact known-credential
//! redactor and the fail-closed [`DefaultConversationRedactor`] before it can
//! enter an imported record. A message that redacts to nothing (a handoff
//! authorization or reset control prompt) is omitted, and an item whose
//! redaction fails is dropped rather than persisted unredacted.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;

use boss_engine_utils::iso8601::parse_iso8601_lenient;
use boss_protocol::{
    CoordinatorChatItem, CoordinatorChatItemKind, CoordinatorChatMessageItem, CoordinatorChatMessageRole,
    CoordinatorChatNoticeItem, CoordinatorChatNoticeKind, CoordinatorChatThoughtItem, CoordinatorChatToolKind,
    CoordinatorChatToolStatus, CoordinatorChatTurnBoundaryItem, CoordinatorChatTurnOrigin,
};
use regex::Regex;
use serde_json::Value;

use crate::conversation::{ConversationRedactor, DefaultConversationRedactor, RedactionError};
use crate::redact::CredentialRedactor;
use crate::reducer::DEFAULT_TOOL_TEXT_LIMIT;
use crate::retention::{Generation, GenerationStore};
use crate::snapshot::{UnsentDispatchPolicy, recover_from_files};

/// Source kind stored in `coordinator_history_sessions.source_kind`.
pub const SOURCE_KIND_CHAT_GENERATION: &str = "chat_generation";
pub const SOURCE_KIND_CLAUDE_TRANSCRIPT: &str = "claude_transcript";
pub const SOURCE_KIND_CODEX_TRANSCRIPT: &str = "codex_transcript";

/// Maximum length of the owner/reply excerpts stored on a turn.
pub const TURN_EXCERPT_MAX_CHARS: usize = 400;
/// Bound on the text indexed per item so one huge tool result cannot bloat
/// the perpetual FTS index.
const SEARCHABLE_TEXT_MAX_CHARS: usize = 16 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum HistoryImportError {
    #[error("history import io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("history import json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("history import redaction error: {0}")]
    Redaction(#[from] RedactionError),
    #[error("history import error: {0}")]
    Other(String),
}

/// One parsed session, ready for product attribution and persistence.
#[derive(Debug, Clone, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct ImportedSession {
    pub session_id: String,
    pub source_kind: String,
    pub generation_id: Option<String>,
    pub driver: String,
    pub spawn_token: Option<String>,
    pub start_reason: Option<String>,
    pub handoff_write_id: Option<String>,
    pub source_key: String,
    pub started_at_ms: u64,
    pub ended_at_ms: Option<u64>,
    pub turns: Vec<ImportedTurn>,
    /// `session_meta.payload.cwd` for Codex rollouts, used to keep the
    /// importer on the coordinator's own transcripts.
    pub cwd: Option<String>,
}

/// One turn span within an imported session.
#[derive(Debug, Clone, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct ImportedTurn {
    pub turn_uid: String,
    pub turn_seq: u64,
    pub compaction_before: bool,
    pub owner_excerpt: String,
    pub reply_excerpt: String,
    pub started_at_ms: u64,
    pub ended_at_ms: u64,
    pub reference_candidates: Vec<String>,
    pub items: Vec<ImportedItem>,
}

/// One redacted archived item, already serialized for storage.
#[derive(Debug, Clone, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct ImportedItem {
    pub item_uid: String,
    pub item_id: String,
    pub item_seq: u64,
    pub created_at_ms: u64,
    pub item_kind: String,
    pub item_json: String,
    pub searchable_text: String,
    pub client_message_id: Option<String>,
}

/// A turn's items before redaction, used by the live archiver as well as the
/// file importers.
#[derive(Debug, Clone)]
pub struct RawTurnSpan {
    pub turn_seq: u64,
    pub items: Vec<CoordinatorChatItem>,
    pub compaction_before: bool,
}

/// Split an ordered item list into turn spans. A `TurnBoundary` closes the
/// current span; a trailing span without a boundary is an in-progress turn and
/// is still returned so a crash cannot lose it.
pub fn split_turn_spans(items: &[CoordinatorChatItem]) -> Vec<RawTurnSpan> {
    let mut ordered: Vec<CoordinatorChatItem> = items.to_vec();
    ordered.sort_by(|a, b| a.seq.cmp(&b.seq).then_with(|| a.updated_seq.cmp(&b.updated_seq)));

    let mut spans = Vec::new();
    let mut current: Vec<CoordinatorChatItem> = Vec::new();
    let mut pending_compaction = false;
    let mut span_compaction = false;

    for item in ordered {
        let is_boundary = matches!(item.kind, CoordinatorChatItemKind::TurnBoundary(_));
        let is_compaction = matches!(
            &item.kind,
            CoordinatorChatItemKind::Notice(notice) if notice.notice_kind == CoordinatorChatNoticeKind::Compaction
        );
        if is_compaction {
            if current.iter().any(is_message) {
                pending_compaction = true;
            } else {
                span_compaction = true;
            }
        }
        current.push(item);
        if is_boundary {
            if !current.is_empty() {
                spans.push(RawTurnSpan {
                    turn_seq: spans.len() as u64,
                    items: std::mem::take(&mut current),
                    compaction_before: span_compaction,
                });
            }
            span_compaction = pending_compaction;
            pending_compaction = false;
        }
    }
    if !current.is_empty() {
        spans.push(RawTurnSpan {
            turn_seq: spans.len() as u64,
            items: current,
            compaction_before: span_compaction,
        });
    }
    spans
}

fn is_message(item: &CoordinatorChatItem) -> bool {
    matches!(item.kind, CoordinatorChatItemKind::Message(_))
}

/// Redact one item fail-closed. `Ok(None)` means the item is a control prompt
/// or otherwise unsafe to archive and must be omitted.
pub fn redact_history_item(
    item: &CoordinatorChatItem,
    known_secrets: &CredentialRedactor,
) -> Result<Option<CoordinatorChatItem>, RedactionError> {
    if matches!(
        &item.kind,
        CoordinatorChatItemKind::Message(message) if message.hidden_from_chat
    ) {
        return Ok(None);
    }

    let redactor = DefaultConversationRedactor::new();
    let mut out = item.clone();
    known_secrets.redact_item(&mut out);

    let required = |text: &str| redactor.redact_message(text, known_secrets);
    let optional = |text: &str| redactor.redact_message(text, known_secrets);

    match &mut out.kind {
        CoordinatorChatItemKind::Message(message) => {
            let Some(text) = required(&message.text)? else {
                return Ok(None);
            };
            message.text = text;
            message.sender = redact_optional_value(message.sender.take(), &optional)?;
            for image in &mut message.images {
                image.filename = redact_optional_value(image.filename.take(), &optional)?;
            }
        }
        CoordinatorChatItemKind::Thought(thought) => {
            let Some(text) = required(&thought.text)? else {
                return Ok(None);
            };
            thought.text = text;
        }
        CoordinatorChatItemKind::ToolCall(tool) => {
            tool.title = required(&tool.title)?.unwrap_or_default();
            tool.input = redact_optional_value(tool.input.take(), &optional)?;
            tool.output = redact_optional_value(tool.output.take(), &optional)?;
            tool.tool_name = redact_optional_value(tool.tool_name.take(), &optional)?;
            tool.non_execution_kind = redact_optional_value(tool.non_execution_kind.take(), &optional)?;
        }
        CoordinatorChatItemKind::PermissionRequest(permission) => {
            permission.title = required(&permission.title)?.unwrap_or_default();
            permission.input = redact_optional_value(permission.input.take(), &optional)?;
            for option in &mut permission.options {
                option.name = required(&option.name)?.unwrap_or_default();
            }
        }
        CoordinatorChatItemKind::Notice(notice) => {
            let Some(text) = required(&notice.text)? else {
                return Ok(None);
            };
            notice.text = text;
            notice.trigger = redact_optional_value(notice.trigger.take(), &optional)?;
        }
        CoordinatorChatItemKind::TurnBoundary(boundary) => {
            boundary.origin_detail = redact_optional_value(boundary.origin_detail.take(), &optional)?;
            boundary.error = redact_optional_value(boundary.error.take(), &optional)?;
            boundary.stop_reason = redact_optional_value(boundary.stop_reason.take(), &optional)?;
        }
        CoordinatorChatItemKind::Agent(agent) => {
            agent.name = required(&agent.name)?.unwrap_or_default();
            agent.latest_activity = redact_optional_value(agent.latest_activity.take(), &optional)?;
        }
        CoordinatorChatItemKind::Usage(usage) => {
            usage.model = redact_optional_value(usage.model.take(), &optional)?;
        }
        CoordinatorChatItemKind::Unknown => return Ok(None),
    }

    known_secrets.redact_item(&mut out);
    Ok(Some(out))
}

fn redact_optional_value(
    value: Option<String>,
    redact: &impl Fn(&str) -> Result<Option<String>, RedactionError>,
) -> Result<Option<String>, RedactionError> {
    match value {
        Some(text) => redact(&text),
        None => Ok(None),
    }
}

/// Build redacted, storage-ready turn spans from raw items.
pub fn archive_turn_spans(
    session_id: &str,
    items: &[CoordinatorChatItem],
    known_secrets: &CredentialRedactor,
) -> Vec<ImportedTurn> {
    let mut turns = Vec::new();
    for span in split_turn_spans(items) {
        let mut archived_items = Vec::new();
        let mut owner_excerpt = String::new();
        let mut reply_excerpt = String::new();
        let mut reference_candidates = Vec::new();
        let mut started_at_ms = u64::MAX;
        let mut ended_at_ms = 0u64;

        for item in &span.items {
            let redacted = match redact_history_item(item, known_secrets) {
                Ok(Some(redacted)) => redacted,
                Ok(None) => continue,
                Err(err) => {
                    tracing::warn!(?err, item_id = %item.id, "coordinator history: dropping unredactable item");
                    continue;
                }
            };
            started_at_ms = started_at_ms.min(redacted.ts_ms);
            ended_at_ms = ended_at_ms.max(redacted.ts_ms);
            if let CoordinatorChatItemKind::Message(message) = &redacted.kind {
                let excerpt = clip_chars(&message.text, TURN_EXCERPT_MAX_CHARS);
                match message.role {
                    CoordinatorChatMessageRole::Operator => {
                        if owner_excerpt.is_empty() {
                            owner_excerpt = excerpt;
                        }
                        reference_candidates.extend(extract_reference_candidates(&message.text));
                    }
                    CoordinatorChatMessageRole::Coordinator => {
                        reply_excerpt = excerpt;
                        reference_candidates.extend(extract_reference_candidates(&message.text));
                    }
                    _ => {}
                }
            }
            let searchable_text = searchable_text_for_item(&redacted);
            let kind = item_kind_str(&redacted).to_owned();
            let item_json = match serde_json::to_string(&redacted) {
                Ok(json) => json,
                Err(err) => {
                    tracing::warn!(?err, item_id = %redacted.id, "coordinator history: dropping unserializable item");
                    continue;
                }
            };
            let item_uid = format!("{session_id}:{}", redacted.id);
            let client_message_id = match &redacted.kind {
                CoordinatorChatItemKind::Message(message) => message.client_message_id.clone(),
                _ => None,
            };
            archived_items.push(ImportedItem {
                item_uid,
                item_id: redacted.id,
                item_seq: redacted.seq,
                created_at_ms: redacted.ts_ms,
                item_kind: kind,
                item_json,
                searchable_text,
                client_message_id,
            });
        }

        if archived_items.is_empty() {
            continue;
        }
        if started_at_ms == u64::MAX {
            started_at_ms = 0;
        }
        reference_candidates.sort();
        reference_candidates.dedup();
        turns.push(ImportedTurn {
            turn_uid: format!("{session_id}:turn:{}", span.turn_seq),
            turn_seq: span.turn_seq,
            compaction_before: span.compaction_before,
            owner_excerpt,
            reply_excerpt,
            started_at_ms,
            ended_at_ms,
            reference_candidates,
            items: archived_items,
        });
    }
    turns
}

/// Extract work-item/product selectors a turn explicitly mentions.
pub fn extract_reference_candidates(text: &str) -> Vec<String> {
    static PATTERNS: std::sync::LazyLock<Vec<Regex>> = std::sync::LazyLock::new(|| {
        [
            r"\b[a-z0-9][a-z0-9_-]*/[TP]\d+\b",
            r"\b(?:task|proj|product)_[A-Za-z0-9]+\b",
            r"\b[TP]\d+\b",
        ]
        .into_iter()
        .map(|pattern| Regex::new(pattern).expect("reference candidate regex"))
        .collect()
    });

    let mut found = Vec::new();
    for regex in PATTERNS.iter() {
        for matched in regex.find_iter(text) {
            let value = matched.as_str();
            if !found.iter().any(|existing| existing == value) {
                found.push(value.to_owned());
            }
        }
    }
    found
}

/// Concatenate the redacted text fields that make a useful FTS document.
pub fn searchable_text_for_item(item: &CoordinatorChatItem) -> String {
    let mut parts = Vec::new();
    match &item.kind {
        CoordinatorChatItemKind::Message(message) => parts.push(message.text.as_str()),
        CoordinatorChatItemKind::Thought(thought) => parts.push(thought.text.as_str()),
        CoordinatorChatItemKind::ToolCall(tool) => {
            parts.push(tool.title.as_str());
            if let Some(input) = tool.input.as_deref() {
                parts.push(input);
            }
            if let Some(output) = tool.output.as_deref() {
                parts.push(output);
            }
        }
        CoordinatorChatItemKind::PermissionRequest(permission) => {
            parts.push(permission.title.as_str());
            if let Some(input) = permission.input.as_deref() {
                parts.push(input);
            }
        }
        CoordinatorChatItemKind::Notice(notice) => parts.push(notice.text.as_str()),
        CoordinatorChatItemKind::Agent(agent) => {
            parts.push(agent.name.as_str());
            if let Some(activity) = agent.latest_activity.as_deref() {
                parts.push(activity);
            }
        }
        CoordinatorChatItemKind::TurnBoundary(boundary) => {
            if let Some(detail) = boundary.origin_detail.as_deref() {
                parts.push(detail);
            }
        }
        CoordinatorChatItemKind::Usage(_) | CoordinatorChatItemKind::Unknown => {}
    }
    clip_chars(&parts.join("\n"), SEARCHABLE_TEXT_MAX_CHARS)
}

/// Stable discriminator stored in `coordinator_history_items.item_kind`.
pub fn item_kind_str(item: &CoordinatorChatItem) -> &'static str {
    match &item.kind {
        CoordinatorChatItemKind::Message(_) => "message",
        CoordinatorChatItemKind::Thought(_) => "thought",
        CoordinatorChatItemKind::ToolCall(_) => "tool_call",
        CoordinatorChatItemKind::Agent(_) => "agent",
        CoordinatorChatItemKind::PermissionRequest(_) => "permission_request",
        CoordinatorChatItemKind::TurnBoundary(_) => "turn_boundary",
        CoordinatorChatItemKind::Notice(_) => "notice",
        CoordinatorChatItemKind::Usage(_) => "usage",
        CoordinatorChatItemKind::Unknown => "unknown",
    }
}

fn clip_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}

/// Import every surviving `coordinator-chat/<generation_id>/` directory.
pub fn import_generation_store(
    store_root: &Path,
    known_secrets: &CredentialRedactor,
) -> Result<Vec<ImportedSession>, HistoryImportError> {
    let store = GenerationStore::new(store_root.to_path_buf());
    let generations = store
        .list_generations()
        .map_err(|err| HistoryImportError::Other(format!("listing chat generations: {err}")))?;
    let mut sessions = Vec::new();
    for generation in generations {
        match import_generation(&generation, known_secrets) {
            Ok(Some(session)) => sessions.push(session),
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(
                    ?err,
                    generation = generation.id(),
                    "coordinator history: skipping unreadable generation"
                );
            }
        }
    }
    Ok(sessions)
}

fn import_generation(
    generation: &Generation,
    known_secrets: &CredentialRedactor,
) -> Result<Option<ImportedSession>, HistoryImportError> {
    let recovery = recover_from_files(
        &generation.wire_path(),
        Some(&generation.intent_path()),
        Some(&generation.snapshot_path()),
        known_secrets.clone(),
        DEFAULT_TOOL_TEXT_LIMIT,
        UnsentDispatchPolicy::DeferUntilLiveBoundary,
    )
    .map_err(|err| HistoryImportError::Other(format!("recovering {}: {err}", generation.id())))?;
    let items = recovery.reducer.items();
    if items.is_empty() {
        return Ok(None);
    }
    let session_id = format!("gen:{}", generation.id());
    let turns = archive_turn_spans(&session_id, items, known_secrets);
    if turns.is_empty() {
        return Ok(None);
    }
    let started_at_ms = turns.iter().map(|turn| turn.started_at_ms).min().unwrap_or(0);
    let ended_at_ms = turns.iter().map(|turn| turn.ended_at_ms).max();
    let driver = if generation.dir().join("codex-home").is_dir() {
        "codex"
    } else {
        "claude"
    };
    Ok(Some(ImportedSession {
        session_id,
        source_kind: SOURCE_KIND_CHAT_GENERATION.to_owned(),
        generation_id: Some(generation.id().to_owned()),
        driver: driver.to_owned(),
        spawn_token: None,
        start_reason: None,
        handoff_write_id: None,
        source_key: format!("gen:{}", generation.id()),
        started_at_ms,
        ended_at_ms,
        turns,
        cwd: None,
    }))
}

/// Parse one Claude Code session JSONL file.
pub fn import_claude_transcript_file(
    path: &Path,
    known_secrets: &CredentialRedactor,
) -> Result<Option<ImportedSession>, HistoryImportError> {
    let records = read_jsonl(path)?;
    if records.is_empty() {
        return Ok(None);
    }
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "transcript".to_owned());
    let session_id = format!("claude:{stem}");
    let first_uuid = records
        .iter()
        .find_map(|record| record.get("uuid").and_then(Value::as_str))
        .unwrap_or("no-uuid");
    let source_key = format!("claude:{}:{first_uuid}", path.display());
    let mut builder = TranscriptBuilder::new(&session_id);

    for record in &records {
        if record.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let ts_ms = record_ts_ms(record).unwrap_or_else(|| builder.last_ts_ms());
        match record.get("type").and_then(Value::as_str) {
            Some("user") => {
                let Some(message) = record.get("message") else {
                    continue;
                };
                let content = message.get("content").unwrap_or(&Value::Null);
                let (text, tool_results) = claude_user_content(content);
                if !tool_results.is_empty() {
                    builder.apply_tool_results(tool_results, ts_ms);
                }
                let trimmed = text.trim();
                if trimmed.is_empty()
                    || trimmed.starts_with("[Request interrupted")
                    || trimmed.starts_with("<local-command")
                {
                    continue;
                }
                builder.start_user_turn(trimmed, ts_ms);
            }
            Some("assistant") => {
                let Some(content) = record.get("message").and_then(|message| message.get("content")) else {
                    continue;
                };
                let Some(blocks) = content.as_array() else {
                    continue;
                };
                for block in blocks {
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(text) = block.get("text").and_then(Value::as_str) {
                                builder.push_coordinator_text(text, ts_ms);
                            }
                        }
                        Some("thinking") => {
                            if let Some(text) = block.get("thinking").and_then(Value::as_str) {
                                builder.push_thought(text, ts_ms);
                            }
                        }
                        Some("tool_use") => {
                            let id = block.get("id").and_then(Value::as_str).unwrap_or("tool");
                            let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                            let input = block
                                .get("input")
                                .map(|input| serde_json::to_string(input).unwrap_or_default())
                                .unwrap_or_default();
                            builder.push_tool_call(id, name, &input, ts_ms);
                        }
                        _ => {}
                    }
                }
            }
            Some("system") if record.get("subtype").and_then(Value::as_str) == Some("compact_boundary") => {
                builder.mark_compaction();
            }
            _ => {}
        }
    }
    builder.finish();
    builder.into_session(SOURCE_KIND_CLAUDE_TRANSCRIPT, "claude", None, source_key, known_secrets)
}

/// Parse one Codex rollout JSONL file.
pub fn import_codex_rollout_file(
    path: &Path,
    known_secrets: &CredentialRedactor,
) -> Result<Option<ImportedSession>, HistoryImportError> {
    let records = read_jsonl(path)?;
    if records.is_empty() {
        return Ok(None);
    }
    let mut thread_id = None;
    let mut session_cwd = None;
    for record in &records {
        if record.get("type").and_then(Value::as_str) == Some("session_meta") {
            thread_id = record
                .get("payload")
                .and_then(|payload| payload.get("id").or_else(|| payload.get("session_id")))
                .and_then(Value::as_str)
                .map(str::to_owned);
            session_cwd = record
                .get("payload")
                .and_then(|payload| payload.get("cwd"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            break;
        }
    }
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "rollout".to_owned());
    let session_id = format!("codex:{}", thread_id.as_deref().unwrap_or(&stem));
    let source_key = format!("codex:{}:{}", path.display(), thread_id.as_deref().unwrap_or(&stem));
    let mut builder = TranscriptBuilder::new(&session_id);

    for record in &records {
        let ts_ms = record_ts_ms(record).unwrap_or_else(|| builder.last_ts_ms());
        match record.get("type").and_then(Value::as_str) {
            Some("event_msg") => {
                let Some(payload) = record.get("payload") else {
                    continue;
                };
                match payload.get("type").and_then(Value::as_str) {
                    Some("task_started") => builder.start_autonomous_turn(ts_ms),
                    Some("task_complete") => builder.finish_turn(ts_ms),
                    Some("user_message") => {
                        if let Some(text) = payload.get("message").and_then(Value::as_str) {
                            builder.start_user_turn(text, ts_ms);
                        }
                    }
                    Some("agent_message") => {
                        // `response_item.message` carries the authoritative
                        // assistant text; the event is a duplicate.
                    }
                    _ => {}
                }
            }
            Some("response_item") => {
                let Some(payload) = record.get("payload") else {
                    continue;
                };
                match payload.get("type").and_then(Value::as_str) {
                    Some("message") => {
                        if payload.get("role").and_then(Value::as_str) != Some("assistant") {
                            continue;
                        }
                        let text = payload.get("content").map(content_text).unwrap_or_default();
                        if !text.trim().is_empty() {
                            builder.push_coordinator_text(&text, ts_ms);
                        }
                    }
                    Some("function_call") => {
                        let call_id = payload.get("call_id").and_then(Value::as_str).unwrap_or("call");
                        let name = payload.get("name").and_then(Value::as_str).unwrap_or("tool");
                        let input = payload.get("arguments").and_then(Value::as_str).unwrap_or_default();
                        builder.push_tool_call(call_id, name, input, ts_ms);
                    }
                    Some("custom_tool_call") => {
                        let call_id = payload.get("call_id").and_then(Value::as_str).unwrap_or("call");
                        let name = payload.get("name").and_then(Value::as_str).unwrap_or("tool");
                        let input = payload.get("input").and_then(Value::as_str).unwrap_or_default();
                        builder.push_tool_call(call_id, name, input, ts_ms);
                    }
                    Some("function_call_output") | Some("custom_tool_call_output") => {
                        let call_id = payload.get("call_id").and_then(Value::as_str).unwrap_or_default();
                        let output = payload.get("output").map(content_text).unwrap_or_default();
                        builder.apply_tool_result(call_id, &output, false, ts_ms);
                    }
                    _ => {}
                }
            }
            Some("compacted") => builder.mark_compaction(),
            _ => {}
        }
    }
    builder.finish();
    builder
        .into_session(SOURCE_KIND_CODEX_TRANSCRIPT, "codex", None, source_key, known_secrets)
        .map(|mut session| {
            if let Some(session) = session.as_mut() {
                session.cwd = session_cwd;
            }
            session
        })
}

/// Import every `*.jsonl` Claude transcript in one project directory.
pub fn import_claude_transcript_dir(
    dir: &Path,
    known_secrets: &CredentialRedactor,
) -> Result<Vec<ImportedSession>, HistoryImportError> {
    let mut sessions = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(sessions),
        Err(err) => return Err(err.into()),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        match import_claude_transcript_file(&path, known_secrets) {
            Ok(Some(session)) => sessions.push(session),
            Ok(None) => {}
            Err(err) => tracing::warn!(?err, path = %path.display(), "coordinator history: bad Claude transcript"),
        }
    }
    Ok(sessions)
}

/// Recursively import `rollout-*.jsonl` files beneath a Codex sessions root.
pub fn import_codex_rollout_tree(
    root: &Path,
    known_secrets: &CredentialRedactor,
) -> Result<Vec<ImportedSession>, HistoryImportError> {
    let mut sessions = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
            if !name.starts_with("rollout-") || !name.ends_with(".jsonl") {
                continue;
            }
            match import_codex_rollout_file(&path, known_secrets) {
                Ok(Some(session)) => sessions.push(session),
                Ok(None) => {}
                Err(err) => tracing::warn!(?err, path = %path.display(), "coordinator history: bad Codex rollout"),
            }
        }
    }
    Ok(sessions)
}

fn read_jsonl(path: &Path) -> Result<Vec<Value>, HistoryImportError> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let mut records = Vec::new();
    for line in BufReader::new(file).lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(trimmed) {
            Ok(value) => records.push(value),
            Err(_) => continue,
        }
    }
    Ok(records)
}

fn record_ts_ms(record: &Value) -> Option<u64> {
    let secs = record
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(parse_iso8601_lenient)?;
    u64::try_from(secs).ok().map(|secs| secs.saturating_mul(1000))
}

fn content_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| {
                if let Some(text) = block.as_str() {
                    return Some(text.to_owned());
                }
                block
                    .get("text")
                    .or_else(|| block.get("output_text"))
                    .or_else(|| block.get("input_text"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
    }
}

fn claude_user_content(content: &Value) -> (String, Vec<(String, String, bool)>) {
    match content {
        Value::String(text) => (text.clone(), Vec::new()),
        Value::Array(blocks) => {
            let mut text = Vec::new();
            let mut results = Vec::new();
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(value) = block.get("text").and_then(Value::as_str) {
                            text.push(value.to_owned());
                        }
                    }
                    Some("tool_result") => {
                        let id = block
                            .get("tool_use_id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let output = block.get("content").map(content_text).unwrap_or_default();
                        let is_error = block.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                        results.push((id, output, is_error));
                    }
                    _ => {}
                }
            }
            (text.join("\n"), results)
        }
        _ => (String::new(), Vec::new()),
    }
}

/// Accumulates parsed items for one transcript and closes turn spans.
#[derive(bon::Builder)]
struct TranscriptBuilder {
    session_id: String,
    items: Vec<CoordinatorChatItem>,
    tool_indexes: HashMap<String, usize>,
    next_seq: u64,
    last_ts_ms: u64,
    pending_compaction: bool,
    turn_open: bool,
}

impl TranscriptBuilder {
    fn new(session_id: &str) -> Self {
        Self {
            session_id: session_id.to_owned(),
            items: Vec::new(),
            tool_indexes: HashMap::new(),
            next_seq: 0,
            last_ts_ms: 0,
            pending_compaction: false,
            turn_open: false,
        }
    }

    fn last_ts_ms(&self) -> u64 {
        self.last_ts_ms
    }

    fn bump_seq(&mut self) -> u64 {
        self.next_seq += 1;
        self.next_seq
    }

    fn push(&mut self, id: String, ts_ms: u64, kind: CoordinatorChatItemKind) -> u64 {
        let seq = self.bump_seq();
        self.last_ts_ms = self.last_ts_ms.max(ts_ms);
        self.items.push(CoordinatorChatItem {
            id,
            seq,
            updated_seq: seq,
            ts_ms,
            kind,
        });
        seq
    }

    fn ensure_turn_open(&mut self) {
        if !self.turn_open {
            self.turn_open = true;
        }
    }

    fn has_open_content(&self) -> bool {
        self.turn_open
            && self
                .items
                .last()
                .is_some_and(|item| !matches!(item.kind, CoordinatorChatItemKind::TurnBoundary(_)))
    }

    fn start_user_turn(&mut self, text: &str, ts_ms: u64) {
        if self.has_open_content() {
            self.finish_turn(ts_ms);
        } else {
            self.turn_open = false;
        }
        self.turn_open = true;
        if self.pending_compaction {
            self.pending_compaction = false;
            self.push(
                format!("compact-{}", self.next_seq + 1),
                ts_ms,
                CoordinatorChatItemKind::Notice(CoordinatorChatNoticeItem {
                    notice_kind: CoordinatorChatNoticeKind::Compaction,
                    text: "Context compacted".to_owned(),
                    post_tokens: None,
                    pre_tokens: None,
                    trigger: None,
                }),
            );
        }
        self.push(
            format!("user-{}", self.next_seq + 1),
            ts_ms,
            CoordinatorChatItemKind::Message(
                CoordinatorChatMessageItem::builder()
                    .role(CoordinatorChatMessageRole::Operator)
                    .text(text)
                    .build(),
            ),
        );
    }

    fn start_autonomous_turn(&mut self, ts_ms: u64) {
        if self.has_open_content() {
            self.finish_turn(ts_ms);
        } else {
            self.turn_open = false;
        }
        self.turn_open = true;
        if self.pending_compaction {
            self.pending_compaction = false;
            self.push(
                format!("compact-{}", self.next_seq + 1),
                ts_ms,
                CoordinatorChatItemKind::Notice(CoordinatorChatNoticeItem {
                    notice_kind: CoordinatorChatNoticeKind::Compaction,
                    text: "Context compacted".to_owned(),
                    post_tokens: None,
                    pre_tokens: None,
                    trigger: None,
                }),
            );
        }
    }

    fn mark_compaction(&mut self) {
        self.finish_turn(self.last_ts_ms);
        self.pending_compaction = true;
    }

    fn push_coordinator_text(&mut self, text: &str, ts_ms: u64) {
        if text.trim().is_empty() {
            return;
        }
        self.ensure_turn_open();
        self.push(
            format!("msg-{}", self.next_seq + 1),
            ts_ms,
            CoordinatorChatItemKind::Message(
                CoordinatorChatMessageItem::builder()
                    .role(CoordinatorChatMessageRole::Coordinator)
                    .text(text)
                    .build(),
            ),
        );
    }

    fn push_thought(&mut self, text: &str, ts_ms: u64) {
        if text.trim().is_empty() {
            return;
        }
        self.ensure_turn_open();
        self.push(
            format!("thought-{}", self.next_seq + 1),
            ts_ms,
            CoordinatorChatItemKind::Thought(CoordinatorChatThoughtItem { text: text.to_owned() }),
        );
    }

    fn push_tool_call(&mut self, call_id: &str, name: &str, input: &str, ts_ms: u64) {
        self.ensure_turn_open();
        let seq = self.push(
            format!("tool-{}", self.next_seq + 1),
            ts_ms,
            CoordinatorChatItemKind::ToolCall(
                boss_protocol::CoordinatorChatToolCallItem::builder()
                    .tool_call_id(call_id)
                    .title(name)
                    .tool_name(name)
                    .tool_kind(tool_kind_for_name(name))
                    .status(CoordinatorChatToolStatus::InProgress)
                    .input(input)
                    .build(),
            ),
        );
        self.tool_indexes.insert(call_id.to_owned(), (seq - 1) as usize);
    }

    fn apply_tool_results(&mut self, results: Vec<(String, String, bool)>, ts_ms: u64) {
        for (id, output, is_error) in results {
            self.apply_tool_result(&id, &output, is_error, ts_ms);
        }
    }

    fn apply_tool_result(&mut self, call_id: &str, output: &str, is_error: bool, ts_ms: u64) {
        let Some(index) = self.tool_indexes.get(call_id).copied() else {
            return;
        };
        let updated_seq = self.bump_seq();
        self.last_ts_ms = self.last_ts_ms.max(ts_ms);
        if let Some(item) = self.items.get_mut(index)
            && let CoordinatorChatItemKind::ToolCall(tool) = &mut item.kind
        {
            tool.output = Some(output.to_owned());
            tool.status = if is_error {
                CoordinatorChatToolStatus::Failed
            } else {
                CoordinatorChatToolStatus::Completed
            };
            item.updated_seq = updated_seq;
        }
    }

    fn finish_turn(&mut self, ts_ms: u64) {
        if !self.turn_open {
            return;
        }
        let has_content = self.has_open_content();
        self.turn_open = false;
        if !has_content {
            return;
        }
        let seq = self.bump_seq();
        self.last_ts_ms = self.last_ts_ms.max(ts_ms);
        self.items.push(CoordinatorChatItem {
            id: format!("turn-{seq}"),
            seq,
            updated_seq: seq,
            ts_ms: self.last_ts_ms,
            kind: CoordinatorChatItemKind::TurnBoundary(CoordinatorChatTurnBoundaryItem {
                agent_initiated: false,
                error: None,
                origin: Some(CoordinatorChatTurnOrigin::Human),
                stop_reason: Some("end_turn".to_owned()),
                origin_detail: None,
            }),
        });
    }

    fn finish(&mut self) {
        self.finish_turn(self.last_ts_ms);
    }

    fn into_session(
        self,
        source_kind: &str,
        driver: &str,
        generation_id: Option<String>,
        source_key: String,
        known_secrets: &CredentialRedactor,
    ) -> Result<Option<ImportedSession>, HistoryImportError> {
        if self.items.is_empty() {
            return Ok(None);
        }
        let turns = archive_turn_spans(&self.session_id, &self.items, known_secrets);
        if turns.is_empty() {
            return Ok(None);
        }
        let started_at_ms = turns.iter().map(|turn| turn.started_at_ms).min().unwrap_or(0);
        let ended_at_ms = turns.iter().map(|turn| turn.ended_at_ms).max();
        Ok(Some(ImportedSession {
            session_id: self.session_id,
            source_kind: source_kind.to_owned(),
            generation_id,
            driver: driver.to_owned(),
            spawn_token: None,
            start_reason: None,
            handoff_write_id: None,
            source_key,
            started_at_ms,
            ended_at_ms,
            turns,
            cwd: None,
        }))
    }
}

fn tool_kind_for_name(name: &str) -> CoordinatorChatToolKind {
    let lower = name.to_ascii_lowercase();
    if lower.contains("read") {
        CoordinatorChatToolKind::Read
    } else if lower.contains("edit") || lower.contains("write") {
        CoordinatorChatToolKind::Edit
    } else if lower.contains("grep") || lower.contains("glob") || lower.contains("search") {
        CoordinatorChatToolKind::Search
    } else if lower.contains("fetch") || lower.contains("web") {
        CoordinatorChatToolKind::Fetch
    } else if lower.contains("bash") || lower.contains("exec") || lower.contains("shell") {
        CoordinatorChatToolKind::Execute
    } else if lower.contains("think") {
        CoordinatorChatToolKind::Think
    } else {
        CoordinatorChatToolKind::Other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret() -> &'static str {
        "handoff-write-secret-0123456789abcdef"
    }

    fn redact(text: &str) -> Option<String> {
        DefaultConversationRedactor::new()
            .redact_message(text, &CredentialRedactor::new(secret()))
            .unwrap()
    }

    #[test]
    fn control_prompts_are_omitted_and_credentials_are_scrubbed() {
        let control = CoordinatorChatItem {
            id: "user-1".into(),
            seq: 1,
            updated_seq: 1,
            ts_ms: 1,
            kind: CoordinatorChatItemKind::Message(
                CoordinatorChatMessageItem::builder()
                    .role(CoordinatorChatMessageRole::Engine)
                    .text(format!("[Boss handoff authorization id=abc] {}", secret()))
                    .build(),
            ),
        };
        assert!(
            redact_history_item(&control, &CredentialRedactor::new(secret()))
                .unwrap()
                .is_none()
        );

        let operator = CoordinatorChatItem {
            id: "user-2".into(),
            seq: 2,
            updated_seq: 2,
            ts_ms: 2,
            kind: CoordinatorChatItemKind::Message(
                CoordinatorChatMessageItem::builder()
                    .role(CoordinatorChatMessageRole::Operator)
                    .text(format!("please use --authorization {} now", secret()))
                    .build(),
            ),
        };
        let redacted = redact_history_item(&operator, &CredentialRedactor::new(secret()))
            .unwrap()
            .expect("operator message must survive");
        let CoordinatorChatItemKind::Message(message) = &redacted.kind else {
            panic!("expected message");
        };
        assert!(!message.text.contains(secret()));
        assert!(message.text.contains("[redacted]"));
        assert_eq!(redact("[Boss reset request id=r1] do it"), None);
    }

    #[test]
    fn claude_transcript_parses_turns_tools_compaction_and_references() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session-1.jsonl");
        let lines = [
            serde_json::json!({
                "type": "user",
                "uuid": "u1",
                "timestamp": "2026-12-01T10:00:00Z",
                "message": {"role": "user", "content": "Fix mono/T42 please"}
            }),
            serde_json::json!({
                "type": "assistant",
                "uuid": "a1",
                "timestamp": "2026-12-01T10:00:05Z",
                "message": {"role": "assistant", "content": [
                    {"type": "text", "text": "I will inspect it."},
                    {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls"}}
                ]}
            }),
            serde_json::json!({
                "type": "user",
                "uuid": "u2",
                "timestamp": "2026-12-01T10:00:06Z",
                "message": {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": "Cargo.toml"}
                ]}
            }),
            serde_json::json!({
                "type": "system",
                "subtype": "compact_boundary",
                "uuid": "c1",
                "timestamp": "2026-12-01T10:00:07Z"
            }),
            serde_json::json!({
                "type": "user",
                "uuid": "u3",
                "timestamp": "2026-12-01T10:01:00Z",
                "message": {"role": "user", "content": "Now check task_abc123"}
            }),
            serde_json::json!({
                "type": "assistant",
                "uuid": "a2",
                "timestamp": "2026-12-01T10:01:05Z",
                "message": {"role": "assistant", "content": [
                    {"type": "text", "text": "Done."}
                ]}
            }),
        ];
        std::fs::write(
            &path,
            lines.iter().map(|line| line.to_string()).collect::<Vec<_>>().join("\n"),
        )
        .unwrap();

        let session = import_claude_transcript_file(&path, &CredentialRedactor::new(secret()))
            .unwrap()
            .expect("session");
        assert_eq!(session.source_kind, SOURCE_KIND_CLAUDE_TRANSCRIPT);
        assert_eq!(session.driver, "claude");
        assert_eq!(session.turns.len(), 2, "compaction must not create a turn of its own");
        assert!(session.turns[1].compaction_before);
        assert_eq!(session.turns[0].items[0].item_kind, "message");
        let tool = session.turns[0]
            .items
            .iter()
            .find(|item| item.item_kind == "tool_call")
            .expect("tool call");
        assert!(tool.item_json.contains("Cargo.toml"));
        assert!(
            session.turns[0]
                .reference_candidates
                .iter()
                .any(|candidate| candidate == "mono/T42")
        );
        assert!(
            session.turns[1]
                .reference_candidates
                .iter()
                .any(|candidate| candidate == "task_abc123")
        );
        assert_eq!(session.turns[0].owner_excerpt, "Fix mono/T42 please");
        assert_eq!(session.turns[0].reply_excerpt, "I will inspect it.");
        assert_eq!(session.turns[1].reply_excerpt, "Done.");
    }

    #[test]
    fn codex_rollout_parses_user_assistant_tools_and_task_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout-2026-12-01T10-00-00-thread-1.jsonl");
        let lines = [
            serde_json::json!({
                "timestamp": "2026-12-01T10:00:00Z",
                "type": "session_meta",
                "payload": {"id": "thread-1", "cwd": "/tmp"}
            }),
            serde_json::json!({
                "timestamp": "2026-12-01T10:00:01Z",
                "type": "event_msg",
                "payload": {"type": "task_started", "turn_id": "t1"}
            }),
            serde_json::json!({
                "timestamp": "2026-12-01T10:00:02Z",
                "type": "event_msg",
                "payload": {"type": "user_message", "message": "Ship proj_abc"}
            }),
            serde_json::json!({
                "timestamp": "2026-12-01T10:00:03Z",
                "type": "response_item",
                "payload": {"type": "message", "role": "assistant", "content": [
                    {"type": "output_text", "text": "On it."}
                ]}
            }),
            serde_json::json!({
                "timestamp": "2026-12-01T10:00:04Z",
                "type": "response_item",
                "payload": {"type": "function_call", "call_id": "call-1", "name": "exec_command", "arguments": "{\"cmd\":\"ls\"}"}
            }),
            serde_json::json!({
                "timestamp": "2026-12-01T10:00:05Z",
                "type": "response_item",
                "payload": {"type": "function_call_output", "call_id": "call-1", "output": "ok"}
            }),
            serde_json::json!({
                "timestamp": "2026-12-01T10:00:06Z",
                "type": "event_msg",
                "payload": {"type": "task_complete", "turn_id": "t1"}
            }),
        ];
        std::fs::write(
            &path,
            lines.iter().map(|line| line.to_string()).collect::<Vec<_>>().join("\n"),
        )
        .unwrap();

        let session = import_codex_rollout_file(&path, &CredentialRedactor::new(secret()))
            .unwrap()
            .expect("session");
        assert_eq!(session.session_id, "codex:thread-1");
        assert_eq!(session.driver, "codex");
        assert_eq!(session.turns.len(), 1);
        assert_eq!(session.turns[0].owner_excerpt, "Ship proj_abc");
        assert_eq!(session.turns[0].reply_excerpt, "On it.");
        assert!(
            session.turns[0]
                .reference_candidates
                .iter()
                .any(|candidate| candidate == "proj_abc")
        );
        let tool = session.turns[0]
            .items
            .iter()
            .find(|item| item.item_kind == "tool_call")
            .expect("tool call");
        assert!(tool.item_json.contains("\"output\":\"ok\""));
    }

    #[test]
    fn generation_store_import_reads_native_wire_journal() {
        let dir = tempfile::tempdir().unwrap();
        let store = GenerationStore::new(dir.path().to_path_buf());
        let generation = store.create().unwrap();
        // Minimal ACP session: one prompt, one assistant chunk, one response.
        let records = [
            (
                "to_agent",
                serde_json::json!({"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"s","prompt":[]}}),
            ),
            (
                "from_agent",
                serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","messageId":"m1","content":{"type":"text","text":"imported reply"}}}}),
            ),
            (
                "from_agent",
                serde_json::json!({"jsonrpc":"2.0","id":1,"result":{"stopReason":"end_turn"}}),
            ),
        ];
        let mut wire = String::new();
        for (index, (dir, record)) in records.iter().enumerate() {
            let seq = index as u64 + 1;
            wire.push_str(
                &serde_json::json!({
                    "seq": seq,
                    "ts_ms": 1_795_000_000_000u64 + seq,
                    "dir": dir,
                    "line": record.to_string(),
                })
                .to_string(),
            );
            wire.push('\n');
        }
        std::fs::write(generation.wire_path(), wire).unwrap();

        let sessions = import_generation_store(dir.path(), &CredentialRedactor::new(secret())).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].source_kind, SOURCE_KIND_CHAT_GENERATION);
        assert_eq!(sessions[0].session_id, format!("gen:{}", generation.id()));
        assert_eq!(sessions[0].turns.len(), 1);
        assert_eq!(sessions[0].turns[0].reply_excerpt, "imported reply");
    }
}
