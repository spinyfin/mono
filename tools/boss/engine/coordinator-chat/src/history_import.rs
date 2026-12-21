//! SQLite-free history redaction, turn segmentation, and transcript importers.
//!
//! Keeps `boss-engine-coordinator-chat` completely free of any `boss-work-db`
//! dependency: this module parses and fail-closed redacts live/archived
//! [`CoordinatorChatItem`] streams, surviving `coordinator-chat/<generation>/`
//! directories, Claude Code coordinator transcripts
//! (`~/.claude/projects/<encoded-cwd>/*.jsonl`), and Codex rollout transcripts
//! (`rollout-*.jsonl`) into plain [`ImportedHistorySession`] records. The
//! engine's `app/coordinator_history.rs` attributes products against `WorkDb`
//! and persists these records idempotently.

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::UNIX_EPOCH;

use boss_engine_utils::string_clip::floor_char_boundary;
use boss_protocol::{
    CoordinatorChatItem, CoordinatorChatItemKind, CoordinatorChatMessageItem, CoordinatorChatMessageRole,
    CoordinatorChatNoticeItem, CoordinatorChatNoticeKind, CoordinatorChatPermissionResolution,
    CoordinatorChatThoughtItem, CoordinatorChatToolCallItem, CoordinatorChatToolKind, CoordinatorChatToolStatus,
    CoordinatorChatTurnBoundaryItem,
};
use regex::Regex;
use serde_json::Value;

use crate::conversation::{
    AUTHORIZATION_MARKER_PREFIX, ConversationRedactor, RESET_REQUEST_MARKER_PREFIX, RedactionError,
};
use crate::redact::{CredentialRedactor, REDACTED_PLACEHOLDER};
use crate::reducer::{DEFAULT_TOOL_TEXT_LIMIT, is_codex_agent};
use crate::retention::{Generation, GenerationStore};
use crate::snapshot::{UnsentDispatchPolicy, recover_from_files};
use crate::turns::strip_wire_header;

pub const SOURCE_KIND_CHAT_GENERATION: &str = "chat_generation";
pub const SOURCE_KIND_CLAUDE_TRANSCRIPT: &str = "claude_transcript";
pub const SOURCE_KIND_CODEX_TRANSCRIPT: &str = "codex_transcript";

/// Maximum Unicode scalar values retained for `owner_excerpt` and `reply_excerpt`.
pub const MAX_TURN_EXCERPT_CHARS: usize = 400;

/// Maximum bytes of combined redacted turn text passed to product/entity attribution.
const MAX_COMBINED_TURN_TEXT_BYTES: usize = 32 * 1024;

/// Failure returned while importing or fail-closed redacting coordinator history.
#[derive(Debug, thiserror::Error)]
pub enum HistoryImportError {
    #[error("failed reading history source: {0}")]
    Io(#[from] io::Error),
    #[error("fail-closed redaction error: {0}")]
    Redaction(#[from] RedactionError),
    #[error("history recovery error: {0}")]
    Storage(String),
}

/// Plain entity selectors and redacted text extracted from a turn so the engine
/// can attribute products and referenced work items against `WorkDb` without
/// coupling `boss-engine-coordinator-chat` to SQLite.
#[derive(Debug, Clone, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct ExtractedTurnReferences {
    /// Product-qualified short-id mentions (`slug`, `'T'` or `'P'`, number).
    #[builder(default)]
    pub qualified_short_ids: Vec<(String, char, i64)>,
    /// Unqualified short-id mentions (`'T'` or `'P'`, number).
    #[builder(default)]
    pub bare_short_ids: Vec<(char, i64)>,
    /// Canonical `task_<id>` mentions.
    #[builder(default)]
    pub canonical_task_ids: Vec<String>,
    /// Canonical `proj_<id>` mentions.
    #[builder(default)]
    pub canonical_project_ids: Vec<String>,
    /// Pull request numbers referenced via `#<n>` or `/pull/<n>`.
    #[builder(default)]
    pub pr_numbers: Vec<u64>,
    /// Design document relative paths (`docs/designs/*.md`).
    #[builder(default)]
    pub design_doc_paths: Vec<String>,
    /// Bounded redacted text across the turn for product slug / repo matching.
    #[builder(default)]
    pub combined_text: String,
}

/// One redacted historical item ready for persistence.
#[derive(Debug, Clone, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct ImportedHistoryItem {
    pub item_uid: String,
    pub item_id: String,
    pub item_seq: u64,
    pub created_at_ms: u64,
    pub item_kind: &'static str,
    pub item: CoordinatorChatItem,
    #[builder(default)]
    pub searchable_text: String,
}

/// One redacted turn span ready for product attribution and persistence.
#[derive(Debug, Clone, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct ImportedHistoryTurn {
    pub turn_uid: String,
    pub turn_seq: u64,
    #[builder(default)]
    pub compaction_before: bool,
    pub client_message_id: Option<String>,
    #[builder(default)]
    pub owner_excerpt: String,
    #[builder(default)]
    pub reply_excerpt: String,
    pub started_at_ms: u64,
    pub ended_at_ms: u64,
    #[builder(default)]
    pub items: Vec<ImportedHistoryItem>,
    #[builder(default)]
    pub references: ExtractedTurnReferences,
}

/// One imported or live-segmented coordinator session ready for persistence.
#[derive(Debug, Clone, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct ImportedHistorySession {
    pub session_id: String,
    pub source_kind: &'static str,
    pub generation_id: Option<String>,
    pub provider_session_id: Option<String>,
    /// Populated for `chat_generation` so callers can copy generation-local
    /// prompt images into `<state_root>/coordinator-chat-media/`.
    pub generation_dir: Option<PathBuf>,
    pub driver: String,
    pub source_key: String,
    pub started_at_ms: u64,
    pub ended_at_ms: Option<u64>,
    #[builder(default)]
    pub turns: Vec<ImportedHistoryTurn>,
    /// Prompt item id to thread filter, recovered from the generation's files.
    #[builder(default)]
    pub prompt_threads: std::collections::BTreeMap<String, String>,
}

pub use boss_engine_utils::{claude_projects_dir, encode_claude_project_dir_name};

/// Deterministic `chs_<16-hex>` session id derived from `source_key` using two
/// independent 64-bit FNV-1a passes so re-imports always produce identical ids
/// across Rust releases and platforms without extra dependencies.
pub fn deterministic_session_id(source_key: &str) -> String {
    let hi = fnv1a64(0xcbf2_9ce4_8422_2325, source_key.as_bytes());
    let lo = fnv1a64(0xaf63_dc4c_8601_ec8c, source_key.as_bytes());
    format!("chs_{hi:08x}{lo:08x}")
}

fn fnv1a64(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn control_prefixes_lower() -> [String; 2] {
    [
        AUTHORIZATION_MARKER_PREFIX
            .strip_suffix(" id=")
            .unwrap_or(AUTHORIZATION_MARKER_PREFIX)
            .to_ascii_lowercase(),
        RESET_REQUEST_MARKER_PREFIX
            .strip_suffix(" id=")
            .unwrap_or(RESET_REQUEST_MARKER_PREFIX)
            .to_ascii_lowercase(),
    ]
}

fn is_control_prompt_text(text: &str) -> bool {
    let lower = text.trim_start().to_ascii_lowercase();
    control_prefixes_lower().iter().any(|prefix| lower.starts_with(prefix))
}

fn item_kind_slug(kind: &CoordinatorChatItemKind) -> Option<&'static str> {
    match kind {
        CoordinatorChatItemKind::Message(_) => Some("message"),
        CoordinatorChatItemKind::Thought(_) => Some("thought"),
        CoordinatorChatItemKind::ToolCall(_) => Some("tool_call"),
        CoordinatorChatItemKind::Agent(_) => Some("agent"),
        CoordinatorChatItemKind::PermissionRequest(_) => Some("permission_request"),
        CoordinatorChatItemKind::TurnBoundary(_) => Some("turn_boundary"),
        CoordinatorChatItemKind::Notice(_) => Some("notice"),
        CoordinatorChatItemKind::Usage(_) | CoordinatorChatItemKind::Unknown => None,
    }
}

fn clip_chars(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let clipped: String = chars.by_ref().take(max_chars).collect();
    clipped
}

fn bound_tool_text(text: String, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text;
    }
    let prefix: String = text.chars().take(limit).collect();
    format!("{prefix}\n[truncated]")
}

fn redact_optional_field(
    value: Option<String>,
    redactor: &dyn ConversationRedactor,
    known_secrets: &CredentialRedactor,
) -> Result<Option<String>, RedactionError> {
    let Some(raw) = value else {
        return Ok(None);
    };
    if raw.trim().is_empty() {
        return Ok(None);
    }
    redactor.redact_message(&raw, known_secrets)
}

fn redact_required_label(
    raw: &str,
    redactor: &dyn ConversationRedactor,
    known_secrets: &CredentialRedactor,
) -> Result<String, RedactionError> {
    if raw.trim().is_empty() {
        return Ok(String::new());
    }
    Ok(redactor
        .redact_message(raw, known_secrets)?
        .unwrap_or_else(|| REDACTED_PLACEHOLDER.to_owned()))
}

/// Scrub every text-bearing field of `item` fail-closed through both
/// `known_secrets` (`CredentialRedactor`) and `redactor`
/// (`DefaultConversationRedactor`), omitting hidden engine control prompts and
/// ephemeral `Usage`/`Unknown` telemetry items.
pub fn redact_item_for_history(
    mut item: CoordinatorChatItem,
    redactor: &dyn ConversationRedactor,
    known_secrets: &CredentialRedactor,
) -> Result<Option<CoordinatorChatItem>, RedactionError> {
    if item_kind_slug(&item.kind).is_none() {
        return Ok(None);
    }
    known_secrets.redact_item(&mut item);

    match &mut item.kind {
        CoordinatorChatItemKind::Message(msg) => {
            if msg.hidden_from_chat || is_control_prompt_text(&msg.text) {
                return Ok(None);
            }
            for image in &mut msg.images {
                image.filename = redact_optional_field(image.filename.take(), redactor, known_secrets)?;
            }
            msg.sender = redact_optional_field(msg.sender.take(), redactor, known_secrets)?;
            if msg.text.trim().is_empty() {
                if msg.images.is_empty() {
                    return Ok(None);
                }
                msg.text.clear();
            } else {
                let Some(redacted) = redactor.redact_message(&msg.text, known_secrets)? else {
                    return Ok(None);
                };
                msg.text = redacted;
            }
        }
        CoordinatorChatItemKind::Thought(thought) => {
            let Some(redacted) = redactor.redact_message(&thought.text, known_secrets)? else {
                return Ok(None);
            };
            thought.text = redacted;
        }
        CoordinatorChatItemKind::ToolCall(tool) => {
            tool.title = clip_chars(&redact_required_label(&tool.title, redactor, known_secrets)?, 160);
            tool.tool_name = redact_optional_field(tool.tool_name.take(), redactor, known_secrets)?;
            tool.input = redact_optional_field(tool.input.take(), redactor, known_secrets)?
                .map(|v| bound_tool_text(v, DEFAULT_TOOL_TEXT_LIMIT));
            tool.output = redact_optional_field(tool.output.take(), redactor, known_secrets)?
                .map(|v| bound_tool_text(v, DEFAULT_TOOL_TEXT_LIMIT));
            tool.non_execution_kind = redact_optional_field(tool.non_execution_kind.take(), redactor, known_secrets)?;
        }
        CoordinatorChatItemKind::Agent(agent) => {
            agent.name = redact_required_label(&agent.name, redactor, known_secrets)?;
            agent.latest_activity = redact_optional_field(agent.latest_activity.take(), redactor, known_secrets)?;
        }
        CoordinatorChatItemKind::PermissionRequest(perm) => {
            perm.title = redact_required_label(&perm.title, redactor, known_secrets)?;
            perm.input = redact_optional_field(perm.input.take(), redactor, known_secrets)?
                .map(|v| bound_tool_text(v, DEFAULT_TOOL_TEXT_LIMIT));
            for option in &mut perm.options {
                option.name = redact_required_label(&option.name, redactor, known_secrets)?;
            }
            if let CoordinatorChatPermissionResolution::Selected { option_name, .. } = &mut perm.resolution {
                *option_name = redact_optional_field(option_name.take(), redactor, known_secrets)?;
            }
        }
        CoordinatorChatItemKind::TurnBoundary(boundary) => {
            boundary.origin_detail = redact_optional_field(boundary.origin_detail.take(), redactor, known_secrets)?;
            boundary.error = redact_optional_field(boundary.error.take(), redactor, known_secrets)?;
            boundary.stop_reason = redact_optional_field(boundary.stop_reason.take(), redactor, known_secrets)?;
        }
        CoordinatorChatItemKind::Notice(notice) => {
            let Some(redacted) = redactor.redact_message(&notice.text, known_secrets)? else {
                return Ok(None);
            };
            notice.text = redacted;
            notice.trigger = redact_optional_field(notice.trigger.take(), redactor, known_secrets)?;
        }
        CoordinatorChatItemKind::Usage(_) | CoordinatorChatItemKind::Unknown => return Ok(None),
    }

    // Defense-in-depth post-redaction check over the full serialized item.
    let encoded = serde_json::to_string(&item)
        .map_err(|err| RedactionError::Failed(format!("failed serializing redacted item: {err}")))?;
    if !known_secrets.is_empty() && known_secrets.redact_str(&encoded) != encoded {
        return Err(RedactionError::Failed(
            "known session credential survived history item redaction".to_owned(),
        ));
    }
    let lower = encoded.to_ascii_lowercase();
    for prefix in control_prefixes_lower() {
        if lower.contains(&prefix) {
            return Err(RedactionError::Failed(format!(
                "control marker `{prefix}` survived history item redaction"
            )));
        }
    }

    Ok(Some(item))
}

fn searchable_text_for_item(item: &CoordinatorChatItem) -> String {
    match &item.kind {
        CoordinatorChatItemKind::Message(msg) => msg.text.clone(),
        CoordinatorChatItemKind::Thought(thought) => thought.text.clone(),
        CoordinatorChatItemKind::ToolCall(tool) => {
            let mut parts = Vec::new();
            if !tool.title.is_empty() {
                parts.push(tool.title.as_str());
            }
            if let Some(input) = tool.input.as_deref()
                && !input.is_empty()
            {
                parts.push(input);
            }
            if let Some(output) = tool.output.as_deref()
                && !output.is_empty()
            {
                parts.push(output);
            }
            parts.join("\n")
        }
        CoordinatorChatItemKind::Agent(agent) => match agent.latest_activity.as_deref() {
            Some(activity) if !activity.is_empty() => format!("{} {activity}", agent.name),
            _ => agent.name.clone(),
        },
        CoordinatorChatItemKind::PermissionRequest(perm) => match perm.input.as_deref() {
            Some(input) if !input.is_empty() => format!("{} {input}", perm.title),
            _ => perm.title.clone(),
        },
        CoordinatorChatItemKind::Notice(notice) => notice.text.clone(),
        CoordinatorChatItemKind::TurnBoundary(boundary) => boundary.error.clone().unwrap_or_default(),
        CoordinatorChatItemKind::Usage(_) | CoordinatorChatItemKind::Unknown => String::new(),
    }
}

#[derive(bon::Builder)]
struct ReferencePatterns {
    qualified_short: Regex,
    bare_short: Regex,
    canonical_task: Regex,
    canonical_project: Regex,
    pr_hash: Regex,
    pr_url: Regex,
    design_doc: Regex,
}

fn reference_patterns() -> &'static ReferencePatterns {
    static PATTERNS: OnceLock<ReferencePatterns> = OnceLock::new();
    PATTERNS.get_or_init(|| ReferencePatterns {
        qualified_short: Regex::new(r"\b([a-z0-9][a-z0-9_-]{0,48})/([TP])([1-9][0-9]{0,6})\b").unwrap(),
        bare_short: Regex::new(r"(?:^|[^A-Za-z0-9_/-])([TP])([1-9][0-9]{0,6})\b").unwrap(),
        canonical_task: Regex::new(r"\b(task_[A-Za-z0-9_-]{4,64})\b").unwrap(),
        canonical_project: Regex::new(r"\b(proj_[A-Za-z0-9_-]{4,64})\b").unwrap(),
        pr_hash: Regex::new(r"(?i)(?:\bPR\s*#|(?:^|[\s(\[])#)([1-9][0-9]{0,6})\b").unwrap(),
        pr_url: Regex::new(r"/pull/([1-9][0-9]{0,6})\b").unwrap(),
        design_doc: Regex::new(r"\b([A-Za-z0-9_./-]*docs/designs/[A-Za-z0-9_.-]+\.md)\b").unwrap(),
    })
}

/// Extract plain selector/entity mentions from redacted text across a turn.
pub fn extract_turn_references(items: &[ImportedHistoryItem]) -> ExtractedTurnReferences {
    let mut combined = String::new();
    for item in items {
        if item.searchable_text.is_empty() {
            continue;
        }
        if combined.len() >= MAX_COMBINED_TURN_TEXT_BYTES {
            break;
        }
        if !combined.is_empty() {
            combined.push('\n');
        }
        let remaining = MAX_COMBINED_TURN_TEXT_BYTES.saturating_sub(combined.len());
        if item.searchable_text.len() <= remaining {
            combined.push_str(&item.searchable_text);
        } else {
            let cut = floor_char_boundary(&item.searchable_text, remaining);
            combined.push_str(&item.searchable_text[..cut]);
        }
    }

    extract_text_references(&combined)
}

/// Extract selector/entity mentions from one piece of redacted text.
pub fn extract_text_references(combined: &str) -> ExtractedTurnReferences {
    let patterns = reference_patterns();
    let mut qualified_set: BTreeSet<(String, char, i64)> = BTreeSet::new();
    for caps in patterns.qualified_short.captures_iter(combined) {
        let slug = caps[1].to_ascii_lowercase();
        let prefix = caps[2].chars().next().unwrap_or('T');
        if let Ok(num) = caps[3].parse::<i64>() {
            qualified_set.insert((slug, prefix, num));
        }
    }

    let mut bare_set: BTreeSet<(char, i64)> = BTreeSet::new();
    for caps in patterns.bare_short.captures_iter(combined) {
        let prefix = caps[1].chars().next().unwrap_or('T');
        if let Ok(num) = caps[2].parse::<i64>() {
            bare_set.insert((prefix, num));
        }
    }

    let mut canonical_tasks: BTreeSet<String> = BTreeSet::new();
    for caps in patterns.canonical_task.captures_iter(combined) {
        canonical_tasks.insert(caps[1].to_owned());
    }

    let mut canonical_projects: BTreeSet<String> = BTreeSet::new();
    for caps in patterns.canonical_project.captures_iter(combined) {
        canonical_projects.insert(caps[1].to_owned());
    }

    let mut prs: BTreeSet<u64> = BTreeSet::new();
    for caps in patterns.pr_hash.captures_iter(combined) {
        if let Ok(num) = caps[1].parse::<u64>() {
            prs.insert(num);
        }
    }
    for caps in patterns.pr_url.captures_iter(combined) {
        if let Ok(num) = caps[1].parse::<u64>() {
            prs.insert(num);
        }
    }

    let mut docs: BTreeSet<String> = BTreeSet::new();
    for caps in patterns.design_doc.captures_iter(combined) {
        docs.insert(caps[1].to_owned());
    }

    ExtractedTurnReferences {
        qualified_short_ids: qualified_set.into_iter().collect(),
        bare_short_ids: bare_set.into_iter().collect(),
        canonical_task_ids: canonical_tasks.into_iter().collect(),
        canonical_project_ids: canonical_projects.into_iter().collect(),
        pr_numbers: prs.into_iter().collect(),
        design_doc_paths: docs.into_iter().collect(),
        combined_text: combined.to_string(),
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct TurnAccumulator {
    compaction_before: bool,
    client_message_id: Option<String>,
    owner_excerpt: String,
    reply_excerpt: String,
    started_at_ms: u64,
    ended_at_ms: u64,
    has_non_boundary: bool,
    has_assistant_or_tool_activity: bool,
    items: Vec<ImportedHistoryItem>,
}

impl TurnAccumulator {
    fn new(compaction_before: bool) -> Self {
        Self {
            compaction_before,
            client_message_id: None,
            owner_excerpt: String::new(),
            reply_excerpt: String::new(),
            started_at_ms: u64::MAX,
            ended_at_ms: 0,
            has_non_boundary: false,
            has_assistant_or_tool_activity: false,
            items: Vec::new(),
        }
    }

    fn push(&mut self, session_id: &str, item: CoordinatorChatItem) {
        let Some(item_kind) = item_kind_slug(&item.kind) else {
            return;
        };
        let ts_ms = item.ts_ms;
        if ts_ms < self.started_at_ms {
            self.started_at_ms = ts_ms;
        }
        if ts_ms > self.ended_at_ms {
            self.ended_at_ms = ts_ms;
        }
        match &item.kind {
            CoordinatorChatItemKind::Message(msg) => {
                self.has_non_boundary = true;
                match msg.role {
                    CoordinatorChatMessageRole::Operator => {
                        if self.client_message_id.is_none() {
                            self.client_message_id = msg.client_message_id.clone();
                        }
                        if self.owner_excerpt.is_empty() && !msg.text.is_empty() {
                            self.owner_excerpt = clip_chars(&msg.text, MAX_TURN_EXCERPT_CHARS);
                        }
                    }
                    CoordinatorChatMessageRole::Coordinator => {
                        self.has_assistant_or_tool_activity = true;
                        if !msg.text.is_empty() {
                            self.reply_excerpt = clip_chars(&msg.text, MAX_TURN_EXCERPT_CHARS);
                        }
                    }
                    CoordinatorChatMessageRole::Engine
                    | CoordinatorChatMessageRole::Peer
                    | CoordinatorChatMessageRole::Unknown => {}
                }
            }
            CoordinatorChatItemKind::Thought(_)
            | CoordinatorChatItemKind::ToolCall(_)
            | CoordinatorChatItemKind::Agent(_)
            | CoordinatorChatItemKind::PermissionRequest(_) => {
                self.has_non_boundary = true;
                self.has_assistant_or_tool_activity = true;
            }
            CoordinatorChatItemKind::Notice(_) => {
                self.has_non_boundary = true;
            }
            CoordinatorChatItemKind::TurnBoundary(_) => {}
            CoordinatorChatItemKind::Usage(_) | CoordinatorChatItemKind::Unknown => return,
        }
        let searchable_text = searchable_text_for_item(&item);
        let item_uid = format!("{session_id}:{}", item.id);
        self.items.push(ImportedHistoryItem {
            item_uid,
            item_id: item.id.clone(),
            item_seq: item.seq,
            created_at_ms: ts_ms,
            item_kind,
            item,
            searchable_text,
        });
    }

    fn finish_with_policy(
        self,
        session_id: &str,
        turn_seq: u64,
        allow_boundary_only: bool,
    ) -> Option<ImportedHistoryTurn> {
        if (!allow_boundary_only && !self.has_non_boundary) || self.items.is_empty() {
            return None;
        }
        let started_at_ms = if self.started_at_ms == u64::MAX {
            0
        } else {
            self.started_at_ms
        };
        let ended_at_ms = self.ended_at_ms.max(started_at_ms);
        let references = extract_turn_references(&self.items);
        Some(ImportedHistoryTurn {
            turn_uid: format!("{session_id}:turn:{turn_seq}"),
            turn_seq,
            compaction_before: self.compaction_before,
            client_message_id: self.client_message_id,
            owner_excerpt: self.owner_excerpt,
            reply_excerpt: self.reply_excerpt,
            started_at_ms,
            ended_at_ms,
            items: self.items,
            references,
        })
    }

    fn finish(self, session_id: &str, turn_seq: u64) -> Option<ImportedHistoryTurn> {
        self.finish_with_policy(session_id, turn_seq, false)
    }
}

/// Fail-closed redact and segment an ordered stream of [`CoordinatorChatItem`]s
/// into durable turn spans for `session_id`.
///
/// Compaction notices (`CoordinatorChatNoticeKind::Compaction`) close any open
/// turn and set `compaction_before = true` on the immediately following
/// conversational turn. Engine control prompts (`hidden_from_chat` or
/// `[Boss handoff authorization ...]` / `[Boss reset request ...]`) are
/// omitted, and any redaction error aborts fail-closed.
pub fn build_archived_turns_from_items(
    session_id: &str,
    items: &[CoordinatorChatItem],
    redactor: &dyn ConversationRedactor,
    known_secrets: &CredentialRedactor,
) -> Result<Vec<ImportedHistoryTurn>, RedactionError> {
    build_archived_turns_with_redaction(session_id, items, |raw| {
        redact_item_for_history(raw.clone(), redactor, known_secrets)
    })
}

/// Segment ordered items using a fail-closed redaction callback. Callers can
/// cache redacted items while retaining the same segmentation rules.
pub fn build_archived_turns_with_redaction(
    session_id: &str,
    items: &[CoordinatorChatItem],
    redact: impl FnMut(&CoordinatorChatItem) -> Result<Option<CoordinatorChatItem>, RedactionError>,
) -> Result<Vec<ImportedHistoryTurn>, RedactionError> {
    build_segments_with_redaction(session_id, items, false, redact)
}

/// Whether `item` is an engine work notice, appended under a stable key
/// whenever its work changes, including while an unrelated turn is running.
pub(crate) fn is_work_notice(item: &CoordinatorChatItem) -> bool {
    matches!(item.kind, CoordinatorChatItemKind::Notice(_)) && item.id.starts_with("intent-notice-key-")
}

fn push_standalone(
    session_id: &str,
    item: CoordinatorChatItem,
    turns: &mut Vec<ImportedHistoryTurn>,
    next_turn_seq: &mut u64,
) {
    let mut turn = TurnAccumulator::new(false);
    turn.push(session_id, item);
    if let Some(turn) = turn.finish(session_id, *next_turn_seq) {
        turns.push(turn);
        *next_turn_seq += 1;
    }
}

/// Shared turn segmenter used by both history archiving and live attribution.
/// When `include_boundary_only_autonomous` is true, an agent-initiated
/// `TurnBoundary` with no preceding items in an open turn is retained as a
/// single-item span so attribution preserves its origin metadata without
/// altering history archive policy.
pub(crate) fn build_segments_with_redaction(
    session_id: &str,
    items: &[CoordinatorChatItem],
    include_boundary_only_autonomous: bool,
    mut redact: impl FnMut(&CoordinatorChatItem) -> Result<Option<CoordinatorChatItem>, RedactionError>,
) -> Result<Vec<ImportedHistoryTurn>, RedactionError> {
    let mut turns: Vec<ImportedHistoryTurn> = Vec::new();
    let mut next_turn_seq: u64 = 1;
    let mut current: Option<TurnAccumulator> = None;
    let mut pending_compaction_before = false;

    // Work notices that arrived while a turn was open. They are numbered after
    // that turn, so its uid does not move when a notice lands inside it.
    let mut deferred_notices: Vec<CoordinatorChatItem> = Vec::new();

    let flush = |current: &mut Option<TurnAccumulator>,
                 turns: &mut Vec<ImportedHistoryTurn>,
                 next_turn_seq: &mut u64,
                 deferred_notices: &mut Vec<CoordinatorChatItem>| {
        if let Some(acc) = current.take()
            && let Some(turn) = acc.finish(session_id, *next_turn_seq)
        {
            turns.push(turn);
            *next_turn_seq += 1;
        }
        for notice in deferred_notices.drain(..) {
            push_standalone(session_id, notice, turns, next_turn_seq);
        }
    };

    for raw in items {
        let Some(item) = redact(raw)? else {
            continue;
        };
        if item_kind_slug(&item.kind).is_none() {
            continue;
        }

        let is_compaction_notice = matches!(
            &item.kind,
            CoordinatorChatItemKind::Notice(n) if n.notice_kind == CoordinatorChatNoticeKind::Compaction
        );
        if is_compaction_notice {
            // Attach compaction notice to the closing turn (or emit it as a
            // notice-only turn if none was open) and flag the NEXT turn as
            // `compaction_before = true`.
            if let Some(acc) = current.as_mut() {
                acc.push(session_id, item);
                flush(&mut current, &mut turns, &mut next_turn_seq, &mut deferred_notices);
            } else {
                push_standalone(session_id, item, &mut turns, &mut next_turn_seq);
            }
            pending_compaction_before = true;
            continue;
        }

        let is_prompt_start = matches!(
            &item.kind,
            CoordinatorChatItemKind::Message(msg)
                if matches!(
                    msg.role,
                    CoordinatorChatMessageRole::Operator
                        | CoordinatorChatMessageRole::Engine
                        | CoordinatorChatMessageRole::Peer
                )
        );
        if is_prompt_start
            && current
                .as_ref()
                .is_some_and(|acc| acc.has_assistant_or_tool_activity || !acc.owner_excerpt.is_empty())
        {
            flush(&mut current, &mut turns, &mut next_turn_seq, &mut deferred_notices);
        }

        let is_turn_boundary = matches!(item.kind, CoordinatorChatItemKind::TurnBoundary(_));
        if is_turn_boundary {
            if let Some(acc) = current.as_mut() {
                acc.push(session_id, item);
                flush(&mut current, &mut turns, &mut next_turn_seq, &mut deferred_notices);
            } else if include_boundary_only_autonomous
                && matches!(
                    &item.kind,
                    CoordinatorChatItemKind::TurnBoundary(boundary) if boundary.agent_initiated
                )
            {
                let mut boundary_turn = TurnAccumulator::new(false);
                boundary_turn.push(session_id, item);
                if let Some(turn) = boundary_turn.finish_with_policy(session_id, next_turn_seq, true) {
                    turns.push(turn);
                    next_turn_seq += 1;
                }
            }
            continue;
        }

        // A work notice reports on other work, so it never joins the open turn
        // and does not end it.
        if is_work_notice(&item) && current.is_some() {
            deferred_notices.push(item);
            continue;
        }

        // Standalone non-compaction notices when no turn is open get their own turn
        // without stealing `pending_compaction_before` from the next real turn.
        if current.is_none() && matches!(item.kind, CoordinatorChatItemKind::Notice(_)) {
            push_standalone(session_id, item, &mut turns, &mut next_turn_seq);
            continue;
        }

        let acc = current.get_or_insert_with(|| {
            let compaction = std::mem::take(&mut pending_compaction_before);
            TurnAccumulator::new(compaction)
        });
        acc.push(session_id, item);
    }

    flush(&mut current, &mut turns, &mut next_turn_seq, &mut deferred_notices);
    Ok(turns)
}

/// Recover and redact one surviving `<state_root>/coordinator-chat/<gen_id>/`
/// directory into an [`ImportedHistorySession`].
pub fn import_chat_generation(
    generation: &Generation,
    redactor: &dyn ConversationRedactor,
    known_secrets: &CredentialRedactor,
) -> Result<Option<ImportedHistorySession>, HistoryImportError> {
    if !generation.wire_path().is_file() && !generation.intent_path().is_file() {
        return Ok(None);
    }
    let recovery = recover_from_files(
        &generation.wire_path(),
        Some(&generation.intent_path()),
        Some(&generation.snapshot_path()),
        known_secrets.clone(),
        DEFAULT_TOOL_TEXT_LIMIT,
        UnsentDispatchPolicy::DeferUntilLiveBoundary,
    )
    .map_err(|err| HistoryImportError::Storage(format!("recovering generation {}: {err}", generation.id())))?;

    let session_id = format!("gen:{}", generation.id());
    let turns = build_archived_turns_from_items(&session_id, recovery.reducer.items(), redactor, known_secrets)?;
    let driver = if generation.dir().join("codex-home").is_dir()
        || is_codex_agent(recovery.reducer.state().agent_name.as_deref())
    {
        "codex".to_owned()
    } else if let Some(agent_name) = recovery
        .reducer
        .state()
        .agent_name
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        if agent_name.to_ascii_lowercase().contains("claude") {
            "claude".to_owned()
        } else {
            agent_name.trim().to_ascii_lowercase()
        }
    } else {
        "unknown".to_owned()
    };

    let fallback_ms = GenerationStore::last_activity_ms(generation).unwrap_or(0);
    let started_at_ms = turns
        .first()
        .map(|t| t.started_at_ms)
        .filter(|&ts| ts > 0)
        .unwrap_or(fallback_ms);
    let ended_at_ms = turns
        .last()
        .map(|t| t.ended_at_ms)
        .filter(|&ts| ts > 0)
        .or((fallback_ms > 0).then_some(fallback_ms));

    Ok(Some(ImportedHistorySession {
        source_key: session_id.clone(),
        session_id,
        source_kind: SOURCE_KIND_CHAT_GENERATION,
        generation_id: Some(generation.id().to_owned()),
        provider_session_id: recovery.reducer.state().session_id.clone(),
        generation_dir: Some(generation.dir().to_path_buf()),
        driver,
        started_at_ms,
        ended_at_ms,
        turns,
        prompt_threads: recovery.reducer.thread_bindings().by_prompt_item,
    }))
}

/// Discover and import all surviving non-live ACP generations under `store`,
/// sorted chronologically.
pub fn discover_and_import_chat_generations<'a>(
    store: &GenerationStore,
    skip_generation_id: Option<&'a str>,
    redactor: &'a dyn ConversationRedactor,
    known_secrets: &'a CredentialRedactor,
    enabled: &'a dyn Fn() -> bool,
) -> Box<dyn Iterator<Item = Result<ImportedHistorySession, (String, HistoryImportError)>> + 'a> {
    let generations = match store.list_generations() {
        Ok(list) => list,
        Err(err) => {
            return Box::new(std::iter::once(Err((
                store.root().display().to_string(),
                HistoryImportError::Io(err),
            ))));
        }
    };
    Box::new(
        generations
            .into_iter()
            .take_while(move |_| enabled())
            .filter_map(move |generation| {
                if skip_generation_id.is_some_and(|skip| skip == generation.id()) {
                    return None;
                }
                match import_chat_generation(&generation, redactor, known_secrets) {
                    Ok(Some(session)) => Some(Ok(session)),
                    Ok(None) => None,
                    Err(err) => Some(Err((generation.id().to_owned(), err))),
                }
            }),
    )
}

/// Infer a [`CoordinatorChatToolKind`] from a Claude or Codex tool name.
fn infer_tool_kind(name: &str) -> CoordinatorChatToolKind {
    let lower = name.to_ascii_lowercase();
    if lower.contains("bash") || lower.contains("exec") || lower.contains("shell") || lower.contains("command") {
        CoordinatorChatToolKind::Execute
    } else if lower.contains("read") || lower.contains("view") {
        CoordinatorChatToolKind::Read
    } else if lower.contains("edit") || lower.contains("write") || lower.contains("patch") {
        CoordinatorChatToolKind::Edit
    } else if lower.contains("glob") || lower.contains("grep") || lower.contains("search") || lower.contains("find") {
        CoordinatorChatToolKind::Search
    } else if lower.contains("fetch") || lower.contains("web") {
        CoordinatorChatToolKind::Fetch
    } else {
        CoordinatorChatToolKind::Other
    }
}

fn tool_title_from_input(name: &str, input: Option<&Value>) -> String {
    if let Some(obj) = input.and_then(Value::as_object) {
        for key in ["command", "cmd", "file_path", "path", "pattern", "query", "url"] {
            if let Some(val) = obj.get(key).and_then(Value::as_str)
                && !val.trim().is_empty()
            {
                return val.to_owned();
            }
        }
    }
    name.to_owned()
}

fn value_to_tool_text(val: &Value) -> Option<String> {
    match val {
        Value::Null => None,
        Value::String(s) => (!s.trim().is_empty()).then(|| s.clone()),
        other => serde_json::to_string(other).ok().filter(|s| !s.is_empty()),
    }
}

fn file_mtime_ms(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Parse an ISO-8601 / RFC-3339 timestamp string (e.g. `2026-12-14T21:58:48.123Z`
/// or with `±HH:MM` offset) into Unix epoch milliseconds.
pub use boss_engine_utils::iso8601::parse_iso8601_to_epoch_ms;

fn extract_claude_tool_result_text(content: Option<&Value>) -> String {
    let Some(val) = content else {
        return String::new();
    };
    if let Some(s) = val.as_str() {
        return s.to_owned();
    }
    if let Some(arr) = val.as_array() {
        return arr
            .iter()
            .filter_map(|block| {
                let bt = block.get("type").and_then(Value::as_str).unwrap_or("text");
                (bt == "text")
                    .then(|| block.get("text").and_then(Value::as_str))
                    .flatten()
            })
            .collect::<Vec<_>>()
            .join("\n");
    }
    String::new()
}

/// Parse and fail-closed redact one Claude Code coordinator session JSONL file
/// (`~/.claude/projects/<encoded-cwd>/<session>.jsonl`).
pub fn import_claude_transcript(
    path: &Path,
    redactor: &dyn ConversationRedactor,
    known_secrets: &CredentialRedactor,
) -> Result<Option<ImportedHistorySession>, HistoryImportError> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Ok(None);
    }
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let fallback_ts_ms = file_mtime_ms(path);

    let mut provider_session_id = None;
    let mut first_record_uuid: Option<String> = None;
    let mut raw_items: Vec<CoordinatorChatItem> = Vec::new();
    let mut tool_idx_by_id: HashMap<String, usize> = HashMap::new();
    let mut seq: u64 = 1;
    let mut last_ts_ms = fallback_ts_ms;

    for line_res in reader.lines() {
        let line = line_res?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(obj) = value.as_object() else {
            continue;
        };
        if provider_session_id.is_none() {
            provider_session_id = obj.get("sessionId").and_then(Value::as_str).map(str::to_owned);
        }
        if first_record_uuid.is_none() {
            first_record_uuid = obj
                .get("uuid")
                .or_else(|| obj.get("sessionId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
        }
        let ts_ms = obj
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_iso8601_to_epoch_ms)
            .unwrap_or(last_ts_ms);
        if ts_ms > 0 {
            last_ts_ms = ts_ms;
        }

        let Some(rec_type) = obj.get("type").and_then(Value::as_str) else {
            continue;
        };

        match rec_type {
            "system" => {
                let subtype = obj.get("subtype").and_then(Value::as_str);
                if subtype == Some("compact_boundary") {
                    let meta = obj.get("compactMetadata").or_else(|| obj.get("compact_metadata"));
                    let pre_tokens = meta
                        .and_then(|m| m.get("preTokens").or_else(|| m.get("pre_tokens")))
                        .and_then(Value::as_u64);
                    let post_tokens = meta
                        .and_then(|m| m.get("postTokens").or_else(|| m.get("post_tokens")))
                        .and_then(Value::as_u64);
                    let trigger = meta
                        .and_then(|m| m.get("trigger"))
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    raw_items.push(CoordinatorChatItem {
                        id: format!("claude-notice-{seq}"),
                        seq,
                        updated_seq: seq,
                        ts_ms,
                        kind: CoordinatorChatItemKind::Notice(CoordinatorChatNoticeItem {
                            notice_kind: CoordinatorChatNoticeKind::Compaction,
                            text: "Context compacted".to_owned(),
                            pre_tokens,
                            post_tokens,
                            trigger,
                        }),
                    });
                    seq += 1;
                }
            }
            "user" => {
                if obj.get("isMeta").and_then(Value::as_bool) == Some(true)
                    || obj.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
                {
                    continue;
                }
                let content = obj
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .or_else(|| obj.get("content"));
                let Some(content) = content else {
                    continue;
                };
                if let Some(text) = content.as_str().map(strip_wire_header) {
                    if !text.trim().is_empty() {
                        raw_items.push(CoordinatorChatItem {
                            id: format!("claude-user-{seq}"),
                            seq,
                            updated_seq: seq,
                            ts_ms,
                            kind: CoordinatorChatItemKind::Message(
                                CoordinatorChatMessageItem::builder()
                                    .role(CoordinatorChatMessageRole::Operator)
                                    .text(text)
                                    .build(),
                            ),
                        });
                        seq += 1;
                    }
                } else if let Some(blocks) = content.as_array() {
                    let mut user_texts = Vec::new();
                    for block in blocks {
                        let bt = block.get("type").and_then(Value::as_str).unwrap_or("text");
                        match bt {
                            "tool_result" => {
                                let tool_use_id = block
                                    .get("tool_use_id")
                                    .or_else(|| block.get("toolUseId"))
                                    .and_then(Value::as_str);
                                let output = extract_claude_tool_result_text(block.get("content"));
                                let is_error = block
                                    .get("is_error")
                                    .or_else(|| block.get("isError"))
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                if let Some(tid) = tool_use_id
                                    && let Some(&idx) = tool_idx_by_id.get(tid)
                                    && let CoordinatorChatItemKind::ToolCall(tool) = &mut raw_items[idx].kind
                                {
                                    if !output.is_empty() {
                                        tool.output = Some(output);
                                    }
                                    tool.status = if is_error {
                                        CoordinatorChatToolStatus::Failed
                                    } else {
                                        CoordinatorChatToolStatus::Completed
                                    };
                                    raw_items[idx].updated_seq = seq;
                                    seq += 1;
                                }
                            }
                            "text" => {
                                if let Some(t) = block.get("text").and_then(Value::as_str)
                                    && !t.trim().is_empty()
                                {
                                    user_texts.push(t);
                                }
                            }
                            _ => {}
                        }
                    }
                    let joined = user_texts.join("\n");
                    let user_text = strip_wire_header(&joined);
                    if !user_text.is_empty() {
                        raw_items.push(CoordinatorChatItem {
                            id: format!("claude-user-{seq}"),
                            seq,
                            updated_seq: seq,
                            ts_ms,
                            kind: CoordinatorChatItemKind::Message(
                                CoordinatorChatMessageItem::builder()
                                    .role(CoordinatorChatMessageRole::Operator)
                                    .text(user_text)
                                    .build(),
                            ),
                        });
                        seq += 1;
                    }
                }
            }
            "assistant" => {
                let content = obj
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .or_else(|| obj.get("content"));
                let Some(content) = content else {
                    continue;
                };
                if let Some(text) = content.as_str() {
                    if !text.trim().is_empty() {
                        raw_items.push(CoordinatorChatItem {
                            id: format!("claude-asst-{seq}"),
                            seq,
                            updated_seq: seq,
                            ts_ms,
                            kind: CoordinatorChatItemKind::Message(
                                CoordinatorChatMessageItem::builder()
                                    .role(CoordinatorChatMessageRole::Coordinator)
                                    .text(text)
                                    .build(),
                            ),
                        });
                        seq += 1;
                    }
                } else if let Some(blocks) = content.as_array() {
                    for block in blocks {
                        let bt = block.get("type").and_then(Value::as_str).unwrap_or("text");
                        match bt {
                            "text" => {
                                if let Some(t) = block.get("text").and_then(Value::as_str)
                                    && !t.trim().is_empty()
                                {
                                    raw_items.push(CoordinatorChatItem {
                                        id: format!("claude-asst-{seq}"),
                                        seq,
                                        updated_seq: seq,
                                        ts_ms,
                                        kind: CoordinatorChatItemKind::Message(
                                            CoordinatorChatMessageItem::builder()
                                                .role(CoordinatorChatMessageRole::Coordinator)
                                                .text(t)
                                                .build(),
                                        ),
                                    });
                                    seq += 1;
                                }
                            }
                            "thinking" => {
                                if let Some(t) = block.get("thinking").and_then(Value::as_str)
                                    && !t.trim().is_empty()
                                {
                                    raw_items.push(CoordinatorChatItem {
                                        id: format!("claude-thought-{seq}"),
                                        seq,
                                        updated_seq: seq,
                                        ts_ms,
                                        kind: CoordinatorChatItemKind::Thought(CoordinatorChatThoughtItem {
                                            text: t.to_owned(),
                                        }),
                                    });
                                    seq += 1;
                                }
                            }
                            "tool_use" => {
                                let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                                let call_id = block
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned)
                                    .unwrap_or_else(|| format!("claude-call-{seq}"));
                                let input_val = block.get("input");
                                let title = tool_title_from_input(name, input_val);
                                let input = input_val.and_then(value_to_tool_text);
                                let idx = raw_items.len();
                                tool_idx_by_id.insert(call_id.clone(), idx);
                                raw_items.push(CoordinatorChatItem {
                                    id: format!("claude-tool-{seq}"),
                                    seq,
                                    updated_seq: seq,
                                    ts_ms,
                                    kind: CoordinatorChatItemKind::ToolCall(
                                        CoordinatorChatToolCallItem::builder()
                                            .tool_call_id(call_id)
                                            .title(title)
                                            .tool_kind(infer_tool_kind(name))
                                            .status(CoordinatorChatToolStatus::Completed)
                                            .tool_name(name)
                                            .maybe_input(input)
                                            .build(),
                                    ),
                                });
                                seq += 1;
                            }
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if raw_items.is_empty() {
        return Ok(None);
    }

    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let source_key = format!(
        "claude:{}:{}",
        canonical.display(),
        first_record_uuid.unwrap_or_default()
    );
    let session_id = deterministic_session_id(&source_key);
    let turns = build_archived_turns_from_items(&session_id, &raw_items, redactor, known_secrets)?;
    if turns.is_empty() {
        return Ok(None);
    }

    let started_at_ms = turns
        .first()
        .map(|t| t.started_at_ms)
        .filter(|&ts| ts > 0)
        .unwrap_or(fallback_ts_ms);
    let ended_at_ms = turns
        .last()
        .map(|t| t.ended_at_ms)
        .filter(|&ts| ts > 0)
        .or((fallback_ts_ms > 0).then_some(fallback_ts_ms));

    Ok(Some(ImportedHistorySession {
        session_id,
        source_kind: SOURCE_KIND_CLAUDE_TRANSCRIPT,
        generation_id: None,
        provider_session_id,
        generation_dir: None,
        driver: "claude".to_owned(),
        source_key,
        started_at_ms,
        ended_at_ms,
        turns,
        prompt_threads: Default::default(),
    }))
}

/// Discover and import all root `*.jsonl` Claude Code transcripts in
/// `projects_dir` (non-recursive so nested subagent transcripts are skipped).
pub fn discover_and_import_claude_transcripts<'a>(
    projects_dir: &Path,
    redactor: &'a dyn ConversationRedactor,
    known_secrets: &'a CredentialRedactor,
    enabled: &'a dyn Fn() -> bool,
) -> Box<dyn Iterator<Item = Result<ImportedHistorySession, (PathBuf, HistoryImportError)>> + 'a> {
    let entries = match fs::read_dir(projects_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Box::new(std::iter::empty()),
        Err(err) => {
            return Box::new(std::iter::once(Err((
                projects_dir.to_path_buf(),
                HistoryImportError::Io(err),
            ))));
        }
    };
    let mut paths = Vec::new();
    for entry in entries {
        if !enabled() {
            break;
        }
        let Ok(entry) = entry else {
            continue;
        };
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        if let Ok(meta) = fs::symlink_metadata(&path)
            && meta.is_file()
        {
            paths.push(path);
        }
    }
    paths.sort();

    Box::new(
        paths
            .into_iter()
            .take_while(move |_| enabled())
            .filter_map(
                move |path| match import_claude_transcript(&path, redactor, known_secrets) {
                    Ok(Some(session)) => Some(Ok(session)),
                    Ok(None) => None,
                    Err(err) => Some(Err((path, err))),
                },
            ),
    )
}

use boss_engine_codex_rollout::{
    canonical_rollout_tool_call, canonical_rollout_tool_output, extract_text_blocks as extract_codex_text_content,
};

fn extract_codex_tool_output(val: Option<&Value>) -> (String, bool) {
    let output = canonical_rollout_tool_output(val.unwrap_or(&Value::Null));
    (output.body, output.is_error)
}

fn paths_match(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// Parse and fail-closed redact one Codex rollout JSONL file (`rollout-*.jsonl`).
///
/// When `filter_cwd` is `Some(expected)`, sessions whose `session_meta.payload.cwd`
/// is missing or does not match `expected` are skipped so shared Codex homes
/// never import unrelated non-coordinator rollouts.
pub fn import_codex_transcript(
    path: &Path,
    filter_cwd: Option<&Path>,
    redactor: &dyn ConversationRedactor,
    known_secrets: &CredentialRedactor,
) -> Result<Option<ImportedHistorySession>, HistoryImportError> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Ok(None);
    }
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let fallback_ts_ms = file_mtime_ms(path);

    let mut session_uuid: Option<String> = None;
    let mut session_cwd: Option<PathBuf> = None;
    let mut raw_items: Vec<CoordinatorChatItem> = Vec::new();
    let mut tool_idx_by_call_id: HashMap<String, usize> = HashMap::new();
    let mut seq: u64 = 1;
    let mut last_ts_ms = fallback_ts_ms;
    let mut pending_agent_message: Option<(u64, String)> = None;
    let mut saw_response_assistant_in_turn = false;

    let flush_pending_agent = |pending: &mut Option<(u64, String)>,
                               saw_response: &mut bool,
                               raw_items: &mut Vec<CoordinatorChatItem>,
                               seq: &mut u64| {
        if let Some((ts_ms, text)) = pending.take()
            && !*saw_response
            && !text.trim().is_empty()
        {
            raw_items.push(CoordinatorChatItem {
                id: format!("codex-asst-{}", *seq),
                seq: *seq,
                updated_seq: *seq,
                ts_ms,
                kind: CoordinatorChatItemKind::Message(
                    CoordinatorChatMessageItem::builder()
                        .role(CoordinatorChatMessageRole::Coordinator)
                        .text(text)
                        .build(),
                ),
            });
            *seq += 1;
        }
        *saw_response = false;
    };

    for line_res in reader.lines() {
        let line = line_res?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(obj) = value.as_object() else {
            continue;
        };
        let Some(rec_type) = obj.get("type").and_then(Value::as_str) else {
            continue;
        };
        let ts_ms = obj
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_iso8601_to_epoch_ms)
            .unwrap_or(last_ts_ms);
        if ts_ms > 0 {
            last_ts_ms = ts_ms;
        }
        let Some(payload) = obj.get("payload").and_then(Value::as_object) else {
            continue;
        };

        match rec_type {
            "session_meta" => {
                if session_uuid.is_none() {
                    session_uuid = payload
                        .get("session_id")
                        .or_else(|| payload.get("id"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                }
                if session_cwd.is_none() {
                    session_cwd = payload
                        .get("cwd")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(PathBuf::from);
                }
                if let Some(expected) = filter_cwd
                    && let Some(actual) = session_cwd.as_deref()
                    && !paths_match(actual, expected)
                {
                    return Ok(None);
                }
            }
            "event_msg" => {
                let Some(event_type) = payload.get("type").and_then(Value::as_str) else {
                    continue;
                };
                match event_type {
                    "user_message" => {
                        flush_pending_agent(
                            &mut pending_agent_message,
                            &mut saw_response_assistant_in_turn,
                            &mut raw_items,
                            &mut seq,
                        );
                        if let Some(text) = payload.get("message").and_then(Value::as_str).map(strip_wire_header)
                            && !text.trim().is_empty()
                        {
                            raw_items.push(CoordinatorChatItem {
                                id: format!("codex-user-{seq}"),
                                seq,
                                updated_seq: seq,
                                ts_ms,
                                kind: CoordinatorChatItemKind::Message(
                                    CoordinatorChatMessageItem::builder()
                                        .role(CoordinatorChatMessageRole::Operator)
                                        .text(text)
                                        .build(),
                                ),
                            });
                            seq += 1;
                        }
                    }
                    "agent_message" => {
                        if let Some(text) = payload.get("message").and_then(Value::as_str)
                            && !text.trim().is_empty()
                        {
                            pending_agent_message = Some((ts_ms, text.to_owned()));
                        }
                    }
                    "context_compacted" | "compaction" => {
                        flush_pending_agent(
                            &mut pending_agent_message,
                            &mut saw_response_assistant_in_turn,
                            &mut raw_items,
                            &mut seq,
                        );
                        raw_items.push(CoordinatorChatItem {
                            id: format!("codex-notice-{seq}"),
                            seq,
                            updated_seq: seq,
                            ts_ms,
                            kind: CoordinatorChatItemKind::Notice(CoordinatorChatNoticeItem {
                                notice_kind: CoordinatorChatNoticeKind::Compaction,
                                text: "Context compacted".to_owned(),
                                pre_tokens: None,
                                post_tokens: None,
                                trigger: None,
                            }),
                        });
                        seq += 1;
                    }
                    "task_complete" => {
                        flush_pending_agent(
                            &mut pending_agent_message,
                            &mut saw_response_assistant_in_turn,
                            &mut raw_items,
                            &mut seq,
                        );
                        raw_items.push(CoordinatorChatItem {
                            id: format!("codex-turn-{seq}"),
                            seq,
                            updated_seq: seq,
                            ts_ms,
                            kind: CoordinatorChatItemKind::TurnBoundary(CoordinatorChatTurnBoundaryItem {
                                agent_initiated: false,
                                error: None,
                                origin: None,
                                stop_reason: Some("completed".to_owned()),
                                origin_detail: None,
                            }),
                        });
                        seq += 1;
                    }
                    "turn_aborted" => {
                        flush_pending_agent(
                            &mut pending_agent_message,
                            &mut saw_response_assistant_in_turn,
                            &mut raw_items,
                            &mut seq,
                        );
                        let reason = payload
                            .get("reason")
                            .and_then(Value::as_str)
                            .unwrap_or("interrupted")
                            .to_owned();
                        raw_items.push(CoordinatorChatItem {
                            id: format!("codex-turn-{seq}"),
                            seq,
                            updated_seq: seq,
                            ts_ms,
                            kind: CoordinatorChatItemKind::TurnBoundary(CoordinatorChatTurnBoundaryItem {
                                agent_initiated: false,
                                error: None,
                                origin: None,
                                stop_reason: Some(reason),
                                origin_detail: None,
                            }),
                        });
                        seq += 1;
                    }
                    _ => {}
                }
            }
            "response_item" => {
                let Some(item_type) = payload.get("type").and_then(Value::as_str) else {
                    continue;
                };
                match item_type {
                    "message" => {
                        if payload.get("role").and_then(Value::as_str) != Some("assistant") {
                            continue;
                        }
                        let Some(content) = payload.get("content").and_then(Value::as_array) else {
                            continue;
                        };
                        let text = extract_codex_text_content(content);
                        if !text.trim().is_empty() {
                            saw_response_assistant_in_turn = true;
                            pending_agent_message = None;
                            raw_items.push(CoordinatorChatItem {
                                id: format!("codex-asst-{seq}"),
                                seq,
                                updated_seq: seq,
                                ts_ms,
                                kind: CoordinatorChatItemKind::Message(
                                    CoordinatorChatMessageItem::builder()
                                        .role(CoordinatorChatMessageRole::Coordinator)
                                        .text(text)
                                        .build(),
                                ),
                            });
                            seq += 1;
                        }
                    }
                    "reasoning" => {
                        if let Some(summary) = payload.get("summary").and_then(Value::as_array) {
                            let text = summary
                                .iter()
                                .filter_map(|b| b.get("text").and_then(Value::as_str))
                                .collect::<Vec<_>>()
                                .join("\n");
                            if !text.trim().is_empty() {
                                raw_items.push(CoordinatorChatItem {
                                    id: format!("codex-thought-{seq}"),
                                    seq,
                                    updated_seq: seq,
                                    ts_ms,
                                    kind: CoordinatorChatItemKind::Thought(CoordinatorChatThoughtItem { text }),
                                });
                                seq += 1;
                            }
                        }
                    }
                    "custom_tool_call" | "function_call" => {
                        let Some(call) = canonical_rollout_tool_call(item_type, payload) else {
                            continue;
                        };
                        let name = call.tool_name.as_str();
                        let call_id = call.call_id.unwrap_or_else(|| format!("codex-call-{seq}"));
                        let input = value_to_tool_text(&call.tool_input);
                        let title = tool_title_from_input(name, Some(&call.tool_input));
                        let idx = raw_items.len();
                        tool_idx_by_call_id.insert(call_id.clone(), idx);
                        raw_items.push(CoordinatorChatItem {
                            id: format!("codex-tool-{seq}"),
                            seq,
                            updated_seq: seq,
                            ts_ms,
                            kind: CoordinatorChatItemKind::ToolCall(
                                CoordinatorChatToolCallItem::builder()
                                    .tool_call_id(call_id)
                                    .title(title)
                                    .tool_kind(infer_tool_kind(name))
                                    .status(CoordinatorChatToolStatus::Completed)
                                    .tool_name(name)
                                    .maybe_input(input)
                                    .build(),
                            ),
                        });
                        seq += 1;
                    }
                    "custom_tool_call_output" | "function_call_output" => {
                        let call_id = payload.get("call_id").and_then(Value::as_str);
                        let (output, is_error) = extract_codex_tool_output(payload.get("output"));
                        if let Some(cid) = call_id
                            && let Some(&idx) = tool_idx_by_call_id.get(cid)
                            && let CoordinatorChatItemKind::ToolCall(tool) = &mut raw_items[idx].kind
                        {
                            if !output.is_empty() {
                                tool.output = Some(output);
                            }
                            tool.status = if is_error {
                                CoordinatorChatToolStatus::Failed
                            } else {
                                CoordinatorChatToolStatus::Completed
                            };
                            raw_items[idx].updated_seq = seq;
                            seq += 1;
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    flush_pending_agent(
        &mut pending_agent_message,
        &mut saw_response_assistant_in_turn,
        &mut raw_items,
        &mut seq,
    );

    if let Some(expected) = filter_cwd {
        match session_cwd.as_deref() {
            Some(actual) if paths_match(actual, expected) => {}
            _ => return Ok(None),
        }
    }

    if raw_items.is_empty() {
        return Ok(None);
    }

    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let source_key = format!("codex:{}:{}", canonical.display(), session_uuid.unwrap_or_default());
    let session_id = deterministic_session_id(&source_key);
    let turns = build_archived_turns_from_items(&session_id, &raw_items, redactor, known_secrets)?;
    if turns.is_empty() {
        return Ok(None);
    }

    let started_at_ms = turns
        .first()
        .map(|t| t.started_at_ms)
        .filter(|&ts| ts > 0)
        .unwrap_or(fallback_ts_ms);
    let ended_at_ms = turns
        .last()
        .map(|t| t.ended_at_ms)
        .filter(|&ts| ts > 0)
        .or((fallback_ts_ms > 0).then_some(fallback_ts_ms));

    Ok(Some(ImportedHistorySession {
        session_id,
        source_kind: SOURCE_KIND_CODEX_TRANSCRIPT,
        generation_id: None,
        provider_session_id: None,
        generation_dir: None,
        driver: "codex".to_owned(),
        source_key,
        started_at_ms,
        ended_at_ms,
        turns,
        prompt_threads: Default::default(),
    }))
}

/// Walk `<codex_home>/{sessions,archived_sessions}` (skipping symlinks) for
/// `rollout-*.jsonl` transcripts and import each matching `filter_cwd`.
pub fn discover_and_import_codex_transcripts<'a>(
    codex_home: &Path,
    filter_cwd: Option<&'a Path>,
    redactor: &'a dyn ConversationRedactor,
    known_secrets: &'a CredentialRedactor,
    enabled: &'a dyn Fn() -> bool,
) -> Box<dyn Iterator<Item = Result<ImportedHistorySession, (PathBuf, HistoryImportError)>> + 'a> {
    match fs::symlink_metadata(codex_home) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Box::new(std::iter::empty()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Box::new(std::iter::empty()),
        Err(err) => {
            return Box::new(std::iter::once(Err((
                codex_home.to_path_buf(),
                HistoryImportError::Io(err),
            ))));
        }
    }
    let mut dirs = vec![codex_home.join("sessions"), codex_home.join("archived_sessions")];
    let mut files = Vec::new();
    while let Some(dir) = dirs.pop() {
        if !enabled() {
            break;
        }
        let meta = match fs::symlink_metadata(&dir) {
            Ok(m) => m,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => continue,
        };
        if !meta.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(emeta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if emeta.is_dir() {
                dirs.push(path);
            } else if emeta.is_file()
                && entry.file_name().to_string_lossy().starts_with("rollout-")
                && path.extension().and_then(|e| e.to_str()) == Some("jsonl")
            {
                files.push(path);
            }
        }
    }
    files.sort();

    Box::new(
        files
            .into_iter()
            .take_while(move |_| enabled())
            .filter_map(
                move |path| match import_codex_transcript(&path, filter_cwd, redactor, known_secrets) {
                    Ok(Some(session)) => Some(Ok(session)),
                    Ok(None) => None,
                    Err(err) => Some(Err((path, err))),
                },
            ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::DefaultConversationRedactor;
    use boss_protocol::CoordinatorChatMessageImage;

    #[test]
    fn tool_title_redacts_credentials_before_clipping() {
        let secret = "handoff-credential-straddling-the-limit";
        let command = format!("{}{}", "x".repeat(150), secret);
        let title = tool_title_from_input("Bash", Some(&serde_json::json!({"command":command})));
        let item = CoordinatorChatItem {
            id: "tool".into(),
            seq: 1,
            updated_seq: 1,
            ts_ms: 1,
            kind: CoordinatorChatItemKind::ToolCall(
                CoordinatorChatToolCallItem::builder()
                    .tool_call_id("call")
                    .title(title)
                    .tool_kind(CoordinatorChatToolKind::Execute)
                    .status(CoordinatorChatToolStatus::Completed)
                    .build(),
            ),
        };
        let item = redact_item_for_history(
            item,
            &DefaultConversationRedactor::new(),
            &CredentialRedactor::new(secret),
        )
        .unwrap()
        .unwrap();
        let CoordinatorChatItemKind::ToolCall(tool) = item.kind else {
            panic!("tool");
        };
        assert!(!tool.title.contains("handoff-"));
        assert!(tool.title.chars().count() <= 161);
    }

    #[test]
    fn codex_failed_output_uses_shared_normalization() {
        for value in [
            serde_json::json!({"output":"failed", "exit_code":7}),
            serde_json::json!("{\"output\":\"failed\",\"exit_code\":7}"),
            serde_json::json!([{"type":"text","text":"{\"output\":\"failed\",\"exit_code\":7}"}]),
        ] {
            assert_eq!(extract_codex_tool_output(Some(&value)), ("failed".into(), true));
        }
    }

    struct AlwaysFailRedactor;
    impl ConversationRedactor for AlwaysFailRedactor {
        fn redact_message(&self, _text: &str, _secrets: &CredentialRedactor) -> Result<Option<String>, RedactionError> {
            Err(RedactionError::Failed("simulated failure".to_owned()))
        }
    }

    #[test]
    fn encodes_claude_project_dir_matching_claude_code_convention() {
        let dir = claude_projects_dir(
            Path::new("/Users/alice/.claude"),
            Path::new("/Users/alice/Library/Application Support/Boss/coordinator-session"),
        );
        assert_eq!(
            dir,
            PathBuf::from(
                "/Users/alice/.claude/projects/-Users-alice-Library-Application-Support-Boss-coordinator-session"
            )
        );
    }

    #[test]
    fn iso8601_parser_handles_utc_fractional_and_offsets() {
        assert_eq!(parse_iso8601_to_epoch_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso8601_to_epoch_ms("1970-01-01T00:00:01.25Z"), Some(1250));
        assert_eq!(
            parse_iso8601_to_epoch_ms("2026-12-14T22:00:00-06:00"),
            Some(1_797_307_200_000)
        );
        assert_eq!(parse_iso8601_to_epoch_ms("not-a-timestamp"), None);
    }

    #[test]
    fn redacts_secrets_omits_control_prompts_and_preserves_image_only_messages() {
        let secrets = CredentialRedactor::new("secret-write-token-xyz".to_owned());
        let redactor = DefaultConversationRedactor::new();
        let items = vec![
            CoordinatorChatItem {
                id: "ctrl-1".into(),
                seq: 1,
                updated_seq: 1,
                ts_ms: 1000,
                kind: CoordinatorChatItemKind::Message(
                    CoordinatorChatMessageItem::builder()
                        .role(CoordinatorChatMessageRole::Engine)
                        .text("[Boss handoff authorization id=req-1] token=secret-write-token-xyz")
                        .hidden_from_chat(true)
                        .build(),
                ),
            },
            CoordinatorChatItem {
                id: "ctrl-2".into(),
                seq: 2,
                updated_seq: 2,
                ts_ms: 1005,
                kind: CoordinatorChatItemKind::Message(
                    CoordinatorChatMessageItem::builder()
                        .role(CoordinatorChatMessageRole::Operator)
                        .text("[Boss reset request id=r2] please write handoff")
                        .build(),
                ),
            },
            CoordinatorChatItem {
                id: "user-3".into(),
                seq: 3,
                updated_seq: 3,
                ts_ms: 2000,
                kind: CoordinatorChatItemKind::Message(
                    CoordinatorChatMessageItem::builder()
                        .role(CoordinatorChatMessageRole::Operator)
                        .text("Check mono/T12 with token secret-write-token-xyz and github_pat_1234567890abcdefghijkl")
                        .client_message_id("cm-3")
                        .build(),
                ),
            },
            CoordinatorChatItem {
                id: "msg-4".into(),
                seq: 4,
                updated_seq: 4,
                ts_ms: 2100,
                kind: CoordinatorChatItemKind::Message(
                    CoordinatorChatMessageItem::builder()
                        .role(CoordinatorChatMessageRole::Coordinator)
                        .text("Looked at proj_alpha and #42")
                        .build(),
                ),
            },
            CoordinatorChatItem {
                id: "turn-5".into(),
                seq: 5,
                updated_seq: 5,
                ts_ms: 2200,
                kind: CoordinatorChatItemKind::TurnBoundary(CoordinatorChatTurnBoundaryItem {
                    agent_initiated: false,
                    error: None,
                    origin: None,
                    stop_reason: Some("end_turn".into()),
                    origin_detail: None,
                }),
            },
            CoordinatorChatItem {
                id: "img-6".into(),
                seq: 6,
                updated_seq: 6,
                ts_ms: 3000,
                kind: CoordinatorChatItemKind::Message(
                    CoordinatorChatMessageItem::builder()
                        .role(CoordinatorChatMessageRole::Operator)
                        .text("")
                        .images(vec![
                            CoordinatorChatMessageImage::builder()
                                .path("images/1-0.image")
                                .mime_type("image/png")
                                .filename("shot-secret-write-token-xyz.png")
                                .byte_len(128)
                                .build(),
                        ])
                        .build(),
                ),
            },
        ];

        let turns = build_archived_turns_from_items("gen:g1", &items, &redactor, &secrets).unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].turn_uid, "gen:g1:turn:1");
        assert_eq!(turns[0].client_message_id.as_deref(), Some("cm-3"));
        assert!(!turns[0].owner_excerpt.contains("secret-write-token-xyz"));
        assert!(!turns[0].owner_excerpt.contains("github_pat_"));
        assert!(turns[0].owner_excerpt.contains(REDACTED_PLACEHOLDER));
        assert_eq!(
            turns[0].references.qualified_short_ids,
            vec![("mono".to_owned(), 'T', 12)]
        );
        assert_eq!(turns[0].references.canonical_project_ids, vec!["proj_alpha".to_owned()]);
        assert_eq!(turns[0].references.pr_numbers, vec![42]);

        assert_eq!(turns[1].turn_uid, "gen:g1:turn:2");
        assert_eq!(turns[1].items.len(), 1);
        match &turns[1].items[0].item.kind {
            CoordinatorChatItemKind::Message(msg) => {
                assert_eq!(msg.images.len(), 1);
                assert!(
                    !msg.images[0]
                        .filename
                        .as_deref()
                        .unwrap()
                        .contains("secret-write-token-xyz")
                );
            }
            other => panic!("expected image message, got {other:?}"),
        }

        // Redactor failure fails closed.
        let err = build_archived_turns_from_items("gen:g1", &items, &AlwaysFailRedactor, &secrets).unwrap_err();
        assert!(err.to_string().contains("simulated failure"));
    }

    #[test]
    fn imports_claude_transcript_with_tools_compaction_and_redaction() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sess-1.jsonl");
        let lines = [
            r#"{"type":"user","uuid":"u1","timestamp":"2026-12-10T10:00:00.000Z","message":{"content":"Check mono/T12 using api_key=\"super-secret-value\""}}"#,
            r#"{"type":"assistant","uuid":"a1","timestamp":"2026-12-10T10:00:02.000Z","message":{"content":[{"type":"tool_use","id":"tu1","name":"Bash","input":{"command":"boss task show mono/T12 --authorization secret-tok"}},{"type":"text","text":"Checked it."}]}}"#,
            r#"{"type":"user","uuid":"u2","timestamp":"2026-12-10T10:00:03.000Z","message":{"content":[{"type":"tool_result","tool_use_id":"tu1","content":"ok task_abc123","is_error":false}]}}"#,
            r#"{"type":"system","subtype":"compact_boundary","uuid":"c1","timestamp":"2026-12-10T10:05:00.000Z","compactMetadata":{"preTokens":120000,"postTokens":18000,"trigger":"auto"}}"#,
            r#"{"type":"user","uuid":"u3","isCompactSummary":true,"timestamp":"2026-12-10T10:05:01.000Z","message":{"content":"Synthetic summary"}}"#,
            r#"{"type":"user","uuid":"u4","timestamp":"2026-12-10T10:06:00.000Z","message":{"content":"After compaction follow-up"}}"#,
            r#"{"type":"assistant","uuid":"a2","timestamp":"2026-12-10T10:06:02.000Z","message":{"content":[{"type":"text","text":"Continuing cleanly."}]}}"#,
        ];
        fs::write(&file, lines.join("\n")).unwrap();

        let redactor = DefaultConversationRedactor::new();
        let secrets = CredentialRedactor::new("secret-tok".to_owned());
        let imported = import_claude_transcript(&file, &redactor, &secrets)
            .unwrap()
            .expect("session imported");
        assert_eq!(imported.source_kind, SOURCE_KIND_CLAUDE_TRANSCRIPT);
        assert_eq!(imported.driver, "claude");
        assert!(imported.source_key.ends_with(":u1"));
        assert_eq!(imported.turns.len(), 2);
        assert!(!imported.turns[0].compaction_before);
        assert!(imported.turns[1].compaction_before);
        assert_eq!(imported.turns[1].owner_excerpt, "After compaction follow-up");
        let serialized = serde_json::to_string(&imported.turns[0].items[0].item).unwrap();
        assert!(!serialized.contains("super-secret-value"));
        let tool_serialized = serde_json::to_string(&imported.turns[0].items[1].item).unwrap();
        assert!(!tool_serialized.contains("secret-tok"));
        assert!(tool_serialized.contains("task_abc123"));
        assert_eq!(imported.turns[0].references.canonical_task_ids, vec!["task_abc123"]);
    }

    #[test]
    fn imports_codex_rollout_respecting_cwd_filter_and_deduping_assistant_reply() {
        let dir = tempfile::tempdir().unwrap();
        let coord_cwd = dir.path().join("coord-dir");
        fs::create_dir_all(&coord_cwd).unwrap();
        let sessions_dir = dir.path().join("codex-home/sessions/2026/12/14");
        fs::create_dir_all(&sessions_dir).unwrap();

        let matching = sessions_dir.join("rollout-coord.jsonl");
        let matching_lines = [
            serde_json::json!({"timestamp":"2026-12-14T12:00:00.000Z","type":"session_meta","payload":{"session_id":"codex-s1","cwd":coord_cwd.to_string_lossy()}}).to_string(),
            r#"{"timestamp":"2026-12-14T12:00:01.000Z","type":"event_msg","payload":{"type":"user_message","message":"Inspect flunge/P4"}}"#.to_owned(),
            r#"{"timestamp":"2026-12-14T12:00:02.000Z","type":"response_item","payload":{"type":"function_call","call_id":"call_1","name":"exec_command","arguments":"{\"cmd\":\"echo hi\"}"}}"#.to_owned(),
            r#"{"timestamp":"2026-12-14T12:00:03.000Z","type":"response_item","payload":{"type":"function_call_output","call_id":"call_1","output":"{\"output\":\"hi\",\"metadata\":{\"exit_code\":0}}"}}"#.to_owned(),
            r#"{"timestamp":"2026-12-14T12:00:04.000Z","type":"event_msg","payload":{"type":"agent_message","message":"Inspected flunge/P4."}}"#.to_owned(),
            r#"{"timestamp":"2026-12-14T12:00:04.100Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Inspected flunge/P4."}]}}"#.to_owned(),
            r#"{"timestamp":"2026-12-14T12:00:05.000Z","type":"event_msg","payload":{"type":"task_complete"}}"#.to_owned(),
        ];
        fs::write(&matching, matching_lines.join("\n")).unwrap();

        let other = sessions_dir.join("rollout-other.jsonl");
        let other_lines = [
            r#"{"timestamp":"2026-12-14T12:00:00.000Z","type":"session_meta","payload":{"session_id":"codex-s2","cwd":"/tmp/unrelated"}}"#,
            r#"{"timestamp":"2026-12-14T12:00:01.000Z","type":"event_msg","payload":{"type":"user_message","message":"Unrelated chat"}}"#,
        ];
        fs::write(&other, other_lines.join("\n")).unwrap();

        let redactor = DefaultConversationRedactor::new();
        let results = discover_and_import_codex_transcripts(
            &dir.path().join("codex-home"),
            Some(&coord_cwd),
            &redactor,
            &CredentialRedactor::none(),
            &|| true,
        )
        .collect::<Vec<_>>();
        assert_eq!(results.len(), 1);
        let imported = results.into_iter().next().unwrap().unwrap();
        assert_eq!(imported.source_kind, SOURCE_KIND_CODEX_TRANSCRIPT);
        assert_eq!(imported.driver, "codex");
        assert!(imported.source_key.ends_with(":codex-s1"));
        assert_eq!(imported.turns.len(), 1);
        let assistant_msgs = imported.turns[0]
            .items
            .iter()
            .filter(|i| {
                matches!(
                    &i.item.kind,
                    CoordinatorChatItemKind::Message(m) if m.role == CoordinatorChatMessageRole::Coordinator
                )
            })
            .count();
        assert_eq!(assistant_msgs, 1, "must not duplicate agent_message and response_item");
        assert_eq!(
            imported.turns[0].references.qualified_short_ids,
            vec![("flunge".to_owned(), 'P', 4)]
        );
    }
}
