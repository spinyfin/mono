//! Owner-decision gate for major deferred-scope declarations.
//!
//! Routine minor deferrals (`<= 50%` of a countable deliverable, or
//! declarations without parseable counts) keep the existing automatic
//! follow-up path. When a worker defers more than half of a countable
//! deliverable (`deferred / target > 50%`) or declares that the requirement
//! or target itself was revised or reduced, this module routes the
//! declaration to the repo owner as a multiple-choice question on the
//! originating item instead of automatically filing a follow-up.

use super::*;
use crate::prerequisite_question::RestartOptions;
use boss_protocol::{
    CreateRevisionInput, OperatorAnswerType, OperatorChoiceOption, OperatorQuestion, OperatorQuestionView,
};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

pub(crate) const MIGRATION_ID: &str = "20261213_0340_major_deferred_scope_owner_gate";

/// Owner choices offered on a major deferred-scope question.
pub const CHOICE_DO_THE_REST: &str = "Do the rest in this PR";
pub const CHOICE_SHIP_AND_FOLLOWUP: &str = "Ship this and file the rest as a follow-up";
pub const CHOICE_ACCEPT_PERMANENTLY: &str = "Accept the reduced scope permanently";

const CREATED_VIA_MAJOR_DEFERRED_SCOPE_CONTINUE_PREFIX: &str = "major-deferred-scope-continue:";

/// Countable scope ratio extracted from a deferred-scope declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeferredCounts {
    pub deferred: u64,
    pub target: u64,
}

impl DeferredCounts {
    pub const fn shipped(self) -> u64 {
        self.target.saturating_sub(self.deferred)
    }

    /// Strictly more than 50% deferred (`deferred / target > 0.5`).
    pub const fn is_major(self) -> bool {
        self.target > 0 && self.deferred <= self.target && self.deferred.saturating_mul(2) > self.target
    }
}

/// Structured result when a deferred-scope declaration qualifies for the
/// owner-decision gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MajorDeferralDetection {
    pub counts: Option<DeferredCounts>,
    pub requirement_revised: bool,
}

/// Durable tracking row for an owner decision raised by a major deferral.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct MajorDeferralDecision {
    pub question_id: String,
    pub proposal_id: String,
    pub execution_id: String,
    pub source_task_id: String,
    pub origin_task_id: String,
    pub marker_line: String,
    pub summary: String,
    pub reason: String,
    pub deferred_count: Option<u64>,
    pub target_count: Option<u64>,
    pub requirement_revised: bool,
    pub owner_choice: Option<String>,
}

/// Side effects returned when the owner answers a major deferred-scope question.
#[derive(Debug, Default)]
pub(crate) struct MajorDeferralAnswerEffect {
    pub minted_execution: bool,
    pub dispatch_work_item_id: Option<String>,
    pub touched_work_item_ids: Vec<String>,
}

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS deferred_scope_owner_decisions (
            question_id TEXT PRIMARY KEY REFERENCES operator_questions(id) ON DELETE CASCADE,
            proposal_id TEXT NOT NULL,
            execution_id TEXT NOT NULL,
            source_task_id TEXT NOT NULL REFERENCES tasks(id),
            origin_task_id TEXT NOT NULL REFERENCES tasks(id),
            marker_line TEXT NOT NULL,
            summary TEXT NOT NULL,
            reason TEXT NOT NULL,
            deferred_count INTEGER,
            target_count INTEGER,
            requirement_revised INTEGER NOT NULL DEFAULT 0,
            owner_choice TEXT,
            followup_task_id TEXT REFERENCES tasks(id),
            decided_at TEXT,
            created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS deferred_scope_owner_decisions_by_origin
            ON deferred_scope_owner_decisions(origin_task_id, owner_choice);",
    )?;
    Ok(())
}

/// Detect whether a deferred-scope declaration covers most of its deliverable
/// (`deferred / target > 50%`) or declares that the requirement/target itself
/// was revised or reduced.
///
/// Returns `None` for minor deferrals (`<= 50%`) and declarations without
/// parseable counts (when not revising/reducing the requirement), preserving
/// the existing automatic follow-up path.
pub fn detect_major_deferral(summary: &str, reason: &str) -> Option<MajorDeferralDetection> {
    let counts = parse_deferred_counts(summary).or_else(|| parse_deferred_counts(reason));
    let requirement_revised = detect_requirement_revised(summary) || detect_requirement_revised(reason);
    let major_by_count = counts.is_some_and(DeferredCounts::is_major);
    if major_by_count || requirement_revised {
        Some(MajorDeferralDetection {
            counts,
            requirement_revised,
        })
    } else {
        None
    }
}

/// Parse a countable deferral ratio (`N of M`, `N/M`, `N remaining of M`,
/// `N out of M`, etc.) from `text`. Returns `None` when no valid count pair
/// (`target > 0`, `deferred <= target`) is present.
pub fn parse_deferred_counts(text: &str) -> Option<DeferredCounts> {
    let mut candidates: Vec<(DeferredCounts, bool, bool)> = Vec::new();
    collect_of_counts(text, &mut candidates);
    collect_slash_counts(text, &mut candidates);
    if candidates.is_empty() {
        return None;
    }
    // Prefer a match explicitly tagged with a remainder word or not preceded by
    // a shipped/completed verb (e.g. "shipped 5 of 102; 97 of 102 remaining").
    if let Some((counts, _, _)) = candidates
        .iter()
        .find(|(_, is_remainder, is_shipped)| *is_remainder && !*is_shipped)
    {
        return Some(*counts);
    }
    if let Some((counts, _, _)) = candidates.iter().find(|(_, _, is_shipped)| !*is_shipped) {
        return Some(*counts);
    }
    Some(candidates[0].0)
}

fn parse_count_token(raw: &str) -> Option<u64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // Reject leading-zero fragments like `01/02` or `09/12` (dates / codes).
    if raw.len() > 1 && raw.starts_with('0') {
        return None;
    }
    raw.parse::<u64>().ok()
}

fn trim_word(raw: &str) -> &str {
    raw.trim_matches(|c: char| !c.is_ascii_alphanumeric())
}

fn is_shipped_prefix(word: &str) -> bool {
    matches!(
        word,
        "shipped"
            | "completed"
            | "finished"
            | "delivered"
            | "done"
            | "published"
            | "verified"
            | "implemented"
            | "covered"
            | "added"
            | "fixed"
            | "wrote"
            | "built"
    )
}

fn is_remainder_word(word: &str) -> bool {
    matches!(
        word,
        "remaining" | "left" | "unfilled" | "missing" | "deferred" | "pending" | "incomplete" | "unverified" | "open"
    )
}

fn is_of_qualifier(word: &str) -> bool {
    is_remainder_word(word)
        || matches!(
            word,
            "more"
                | "additional"
                | "extra"
                | "items"
                | "slots"
                | "entries"
                | "cases"
                | "tasks"
                | "files"
                | "pages"
                | "records"
                | "checks"
                | "tests"
                | "examples"
                | "comparisons"
                | "skills"
                | "rows"
                | "steps"
                | "sections"
                | "modules"
                | "endpoints"
                | "targets"
                | "docs"
                | "documents"
        )
}

fn collect_of_counts(text: &str, out: &mut Vec<(DeferredCounts, bool, bool)>) {
    let words: Vec<String> = text
        .split_whitespace()
        .map(|raw| trim_word(raw).to_ascii_lowercase())
        .filter(|w| !w.is_empty())
        .collect();

    for i in 0..words.len() {
        let Some(deferred) = parse_count_token(&words[i]) else {
            continue;
        };
        let mut cursor = i + 1;
        let mut has_remainder_qualifier = false;
        let mut qualifiers_seen = 0usize;
        while cursor < words.len() && qualifiers_seen < 2 && is_of_qualifier(&words[cursor]) {
            if is_remainder_word(&words[cursor]) {
                has_remainder_qualifier = true;
            }
            cursor += 1;
            qualifiers_seen += 1;
        }
        if cursor < words.len() && words[cursor] == "out" {
            cursor += 1;
        }
        if cursor >= words.len() || words[cursor] != "of" {
            continue;
        }
        cursor += 1;
        if cursor < words.len() && words[cursor] == "the" {
            cursor += 1;
        }
        if cursor >= words.len() {
            continue;
        }
        let Some(target) = parse_count_token(&words[cursor]) else {
            continue;
        };
        if target == 0 || deferred > target {
            continue;
        }
        let shipped_before = (i > 0 && is_shipped_prefix(&words[i - 1]))
            || (i > 1 && words[i - 1] == "only" && is_shipped_prefix(&words[i - 2]));
        let remainder_after = (cursor + 1..words.len().min(cursor + 6)).any(|j| is_remainder_word(&words[j]));
        out.push((
            DeferredCounts { deferred, target },
            has_remainder_qualifier || remainder_after,
            shipped_before,
        ));
    }
}

fn is_disallowed_slash_neighbor(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'/' | b'.' | b':')
}

fn collect_slash_counts(text: &str, out: &mut Vec<(DeferredCounts, bool, bool)>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'/' {
            i += 1;
            continue;
        }
        // Walk left over optional horizontal spaces to find N.
        let mut left_end = i;
        while left_end > 0 && bytes[left_end - 1] == b' ' {
            left_end -= 1;
        }
        let mut left_start = left_end;
        while left_start > 0 && bytes[left_start - 1].is_ascii_digit() {
            left_start -= 1;
        }
        // Walk right over optional horizontal spaces to find M.
        let mut right_start = i + 1;
        while right_start < bytes.len() && bytes[right_start] == b' ' {
            right_start += 1;
        }
        let mut right_end = right_start;
        while right_end < bytes.len() && bytes[right_end].is_ascii_digit() {
            right_end += 1;
        }

        let left_boundary_ok = left_start == 0 || !is_disallowed_slash_neighbor(bytes[left_start - 1]);
        let right_boundary_ok = right_end == bytes.len() || !is_disallowed_slash_neighbor(bytes[right_end]);
        if left_start < left_end && right_start < right_end && left_boundary_ok && right_boundary_ok {
            let left_str = &text[left_start..left_end];
            let right_str = &text[right_start..right_end];
            if let (Some(deferred), Some(target)) = (parse_count_token(left_str), parse_count_token(right_str))
                && target > 0
                && deferred <= target
            {
                let before_word = text[..left_start]
                    .split_whitespace()
                    .last()
                    .map(|w| trim_word(w).to_ascii_lowercase())
                    .unwrap_or_default();
                let after_words: Vec<String> = text[right_end..]
                    .split_whitespace()
                    .take(5)
                    .map(|w| trim_word(w).to_ascii_lowercase())
                    .collect();
                let shipped_before = is_shipped_prefix(&before_word);
                let remainder_context =
                    is_remainder_word(&before_word) || after_words.iter().any(|w| is_remainder_word(w));
                out.push((DeferredCounts { deferred, target }, remainder_context, shipped_before));
            }
        }
        i += 1;
    }
}

/// Detect whether `text` states that the requirement or target itself was
/// revised or reduced (for example, `"requirement revised"` or
/// `"revises the two-per-skill coverage requirement"`).
pub fn detect_requirement_revised(text: &str) -> bool {
    const MAX_WORD_DISTANCE: usize = 6;
    for clause in text.split(['.', ';', '\n', '!', '?']) {
        let words: Vec<String> = clause
            .split_whitespace()
            .map(|raw| trim_word(raw).to_ascii_lowercase())
            .filter(|w| !w.is_empty())
            .collect();
        let noun_positions: Vec<usize> = words
            .iter()
            .enumerate()
            .filter_map(|(idx, word)| is_requirement_noun(word).then_some(idx))
            .collect();
        if noun_positions.is_empty() {
            continue;
        }
        for (idx, word) in words.iter().enumerate() {
            let is_action = is_revision_or_reduction_word(word)
                || (matches!(word.as_str(), "scale" | "scaled" | "scales" | "scaling")
                    && words.get(idx + 1).is_some_and(|next| next == "back"));
            if !is_action {
                continue;
            }
            if noun_positions
                .iter()
                .any(|&noun_idx| idx.abs_diff(noun_idx) <= MAX_WORD_DISTANCE)
            {
                return true;
            }
        }
    }
    false
}

fn is_requirement_noun(word: &str) -> bool {
    matches!(
        word,
        "requirement"
            | "requirements"
            | "target"
            | "targets"
            | "deliverable"
            | "deliverables"
            | "quota"
            | "quotas"
            | "spec"
            | "specs"
            | "specification"
            | "specifications"
    )
}

fn is_revision_or_reduction_word(word: &str) -> bool {
    matches!(
        word,
        "revise"
            | "revised"
            | "revises"
            | "revising"
            | "revision"
            | "reduce"
            | "reduced"
            | "reduces"
            | "reducing"
            | "reduction"
            | "lower"
            | "lowered"
            | "lowers"
            | "lowering"
            | "relax"
            | "relaxed"
            | "relaxes"
            | "relaxing"
            | "cut"
            | "cutting"
            | "shrink"
            | "shrunk"
            | "shrinking"
            | "downscale"
            | "downscaled"
            | "downscaling"
            | "downgrade"
            | "downgraded"
            | "downgrading"
            | "narrow"
            | "narrowed"
            | "narrowing"
            | "trim"
            | "trimmed"
            | "trimming"
            | "halve"
            | "halved"
            | "halving"
    )
}

/// Scrub internal Boss identifiers (`exec_…`, `task_…`, `prp_…`, and short
/// numeric item ids) from worker-supplied text before embedding it in an
/// owner-facing question.
fn sanitize_owner_prose(raw: &str) -> String {
    let mut cleaned_words = Vec::new();
    for token in raw.split_whitespace() {
        if looks_like_internal_id(token) {
            continue;
        }
        cleaned_words.push(token);
    }
    let joined = cleaned_words.join(" ");
    if joined.is_empty() {
        "No additional detail provided.".to_owned()
    } else {
        joined
    }
}

fn looks_like_internal_id(token: &str) -> bool {
    let core = token.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-');
    if core.is_empty() {
        return false;
    }
    for prefix in [
        "exec_", "task_", "chore_", "rev_", "prp_", "oq_", "gk_", "chg_", "prod_", "proj_", "attn_", "run_",
    ] {
        if core.starts_with(prefix) && core.len() > prefix.len() {
            return true;
        }
    }
    // Internal short work-item ids (capital T or P followed by two or more digits).
    let bytes = core.as_bytes();
    if bytes.len() >= 3 && matches!(bytes[0], b'T' | b'P') && bytes[1..].iter().all(|b| b.is_ascii_digit()) {
        return true;
    }
    false
}

/// Build the plain-language multiple-choice owner question for a major deferral.
pub fn build_owner_question(summary: &str, reason: &str, detection: &MajorDeferralDetection) -> OperatorQuestion {
    let clean_summary = sanitize_owner_prose(summary);
    let clean_reason = sanitize_owner_prose(reason);

    let question = build_owner_question_inner(&clean_summary, &clean_reason, detection, false);
    if question.validate_no_cli_instructions().is_ok() {
        return question;
    }
    build_owner_question_inner(&clean_summary, &clean_reason, detection, true)
}

fn build_owner_question_inner(
    clean_summary: &str,
    clean_reason: &str,
    detection: &MajorDeferralDetection,
    move_worker_prose_to_details: bool,
) -> OperatorQuestion {
    let (text, context) = if let Some(counts) = detection.counts {
        let asked = counts.target;
        let deferred = counts.deferred;
        let shipped = counts.shipped();
        let text =
            format!("This work asked for {asked}, shipped {shipped}, and deferred {deferred}. How should we proceed?");
        let mut context = if move_worker_prose_to_details {
            format!(
                "What was asked: {asked}. What shipped: {shipped}. What is deferred: {deferred}.\n\n\
                 Worker's reason: see Details below."
            )
        } else {
            format!(
                "What was asked: {asked}. What shipped: {shipped}. What is deferred: {deferred} ({clean_summary}).\n\n\
                 Worker's reason: {clean_reason}"
            )
        };
        if detection.requirement_revised {
            context
                .push_str("\n\nThe worker also noted that the original requirement or target was revised or reduced.");
        }
        (text, context)
    } else {
        let text = "The worker revised or reduced the deliverable requirement instead of completing it as asked. How should we proceed?".to_owned();
        let context = if move_worker_prose_to_details {
            "The worker stated that the requirement or target itself was revised or reduced, which is a scope change for you to decide rather than an automatic follow-up. See Details below for the worker's note.".to_owned()
        } else {
            format!(
                "What is deferred: {clean_summary}\n\n\
                 Worker's reason: {clean_reason}\n\n\
                 The worker stated that the requirement or target itself was revised or reduced, which is a scope change for you to decide rather than an automatic follow-up."
            )
        };
        (text, context)
    };

    let mut explanation = format!(
        "Context:\n{context}\n\
         {CHOICE_DO_THE_REST}:\n\
         Resumes work on this pull request to finish the remaining scope under the same checks and limits.\n\
         {CHOICE_SHIP_AND_FOLLOWUP}:\n\
         Keeps what shipped and files the deferred remainder as a follow-up item.\n\
         {CHOICE_ACCEPT_PERMANENTLY}:\n\
         Keeps what shipped and accepts the reduced scope with no follow-up.\n\
         Recommendation:\n\
         Decide whether to finish the remaining scope in this pull request, split it into a follow-up, or accept the reduced scope permanently."
    );

    if move_worker_prose_to_details {
        explanation.push_str(&format!(
            "\nDetails:\nDeferred summary: {clean_summary}\nWorker's reason: {clean_reason}"
        ));
    }

    let choices = vec![
        CHOICE_DO_THE_REST.to_owned(),
        CHOICE_SHIP_AND_FOLLOWUP.to_owned(),
        CHOICE_ACCEPT_PERMANENTLY.to_owned(),
    ];
    let options = choices
        .iter()
        .map(|label| OperatorChoiceOption::resume(label.clone()))
        .collect();

    OperatorQuestion {
        text,
        answer_type: OperatorAnswerType::MultipleChoice {
            choices,
            options,
            scope_deferral: None,
        },
        explanation,
    }
}

/// Route a major deferred-scope declaration to the repo owner as a question on
/// the originating item instead of automatically creating a follow-up.
///
/// Returns `Ok(Some(question_id))` when the question was opened on the
/// originating item, or `Ok(None)` when the originating item is already
/// terminal/deleted (so the caller falls back to the normal follow-up path).
#[allow(clippy::too_many_arguments)]
pub(crate) fn route_major_deferral_to_owner_in_tx(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    preserved_attentions: &mut Vec<(boss_protocol::Attention, boss_protocol::AttentionGroup)>,
    execution_id: &str,
    proposal_id: &str,
    marker_line: &str,
    summary: &str,
    reason: &str,
    detection: &MajorDeferralDetection,
) -> Result<Option<String>> {
    let execution =
        crate::query_execution(tx, execution_id)?.with_context(|| format!("unknown execution: {execution_id}"))?;
    let source_task = crate::query_task(tx, &execution.work_item_id)?
        .with_context(|| format!("unknown source work item: {}", execution.work_item_id))?;
    let origin_id = crate::chain_helpers::chain_root(tx, &source_task.id)?;
    let origin_task =
        crate::query_task(tx, &origin_id)?.with_context(|| format!("unknown originating work item: {origin_id}"))?;
    if origin_task.deleted_at.is_some() || origin_task.status.is_terminal() {
        return Ok(None);
    }

    let question = build_owner_question(summary, reason, detection);
    question
        .answer_type
        .validate_for_creation()
        .map_err(anyhow::Error::msg)?;
    question.validate_no_cli_instructions().map_err(anyhow::Error::msg)?;

    let now = crate::now_string();
    preserved_attentions.extend(crate::gatekeeper::clear_pending_gatekeeper_for_item_in_tx(
        tx,
        &origin_task.id,
        Some(execution_id),
        &now,
    )?);

    // Replace any earlier open major-deferred-scope question on this origin so
    // the one-open-worker-question index stays valid if a worker submits twice.
    tx.execute(
        "UPDATE operator_questions
         SET status = 'withdrawn', withdrawn_reason = 'superseded_by_newer_deferred_scope'
         WHERE work_item_id = ?1
           AND status = 'open'
           AND id IN (SELECT question_id FROM deferred_scope_owner_decisions WHERE origin_task_id = ?1)",
        params![origin_task.id],
    )?;

    // If an unrelated open worker question already holds the origin's slot,
    // leave it intact and let the caller fall back rather than violating the
    // unique index or clobbering another owner question.
    let other_open_worker_question: bool = tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM operator_questions
             WHERE work_item_id = ?1 AND status = 'open' AND COALESCE(question_kind, 'worker') = 'worker'
         )",
        [&origin_task.id],
        |row| row.get(0),
    )?;
    if other_open_worker_question {
        return Ok(None);
    }

    // Park the originating item before inserting the open question so
    // `operator_questions_task_override` does not fire on the new row.
    crate::task_status_audit::execute(
        tx,
        "major_deferred_scope_owner_gate",
        boss_protocol::LAST_STATUS_ACTOR_ENGINE,
        "UPDATE tasks
         SET status = 'blocked',
             blocked_reason = 'awaiting_operator_answer',
             blocked_detail = ?2,
             autostart = 0,
             last_status_actor = ?3,
             updated_at = ?4
         WHERE id = ?1 AND deleted_at IS NULL AND status NOT IN ('done', 'archived')",
        params![
            origin_task.id,
            question.text,
            boss_protocol::LAST_STATUS_ACTOR_ENGINE,
            now
        ],
    )?;
    crate::dispatch_admission::resolve_deliberate_park_attention(tx, &origin_task.id)?;

    let question_id = crate::next_id("oq");
    let question_json = serde_json::to_string(&question)?;
    tx.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, withdrawn_reason, created_at, stuck_classification, question_kind)
         VALUES (?1, ?2, ?3, ?4, ?5, 'open', NULL, ?6, 'S8_operator_question', 'worker')",
        params![
            question_id,
            origin_task.id,
            execution_id,
            proposal_id,
            question_json,
            now,
        ],
    )?;

    tx.execute(
        "INSERT INTO deferred_scope_owner_decisions
         (question_id, proposal_id, execution_id, source_task_id, origin_task_id, marker_line,
          summary, reason, deferred_count, target_count, requirement_revised, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            question_id,
            proposal_id,
            execution_id,
            source_task.id,
            origin_task.id,
            marker_line,
            summary,
            reason,
            detection.counts.map(|c| c.deferred as i64),
            detection.counts.map(|c| c.target as i64),
            i64::from(detection.requirement_revised),
            now,
        ],
    )?;

    crate::stage_task_board_change(pending, tx, &origin_task.id)?;
    Ok(Some(question_id))
}

/// Look up the durable decision record for `question_id`, if this question was
/// raised by the major deferred-scope owner gate.
pub(crate) fn decision_for_question(conn: &Connection, question_id: &str) -> Result<Option<MajorDeferralDecision>> {
    conn.query_row(
        "SELECT question_id, proposal_id, execution_id, source_task_id, origin_task_id, marker_line,
                summary, reason, deferred_count, target_count, requirement_revised, owner_choice
         FROM deferred_scope_owner_decisions
         WHERE question_id = ?1",
        [question_id],
        |row| {
            Ok(MajorDeferralDecision {
                question_id: row.get(0)?,
                proposal_id: row.get(1)?,
                execution_id: row.get(2)?,
                source_task_id: row.get(3)?,
                origin_task_id: row.get(4)?,
                marker_line: row.get(5)?,
                summary: row.get(6)?,
                reason: row.get(7)?,
                deferred_count: row.get::<_, Option<i64>>(8)?.and_then(|v| u64::try_from(v).ok()),
                target_count: row.get::<_, Option<i64>>(9)?.and_then(|v| u64::try_from(v).ok()),
                requirement_revised: row.get::<_, i64>(10)? != 0,
                owner_choice: row.get(11)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

/// True when `work_item_id` currently has an open major deferred-scope owner
/// question awaiting a decision.
pub(crate) fn has_open_question_for_item(conn: &Connection, work_item_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(
             SELECT 1
             FROM deferred_scope_owner_decisions d
             JOIN operator_questions q ON q.id = d.question_id
             WHERE d.origin_task_id = ?1 AND q.status = 'open'
         )",
        [work_item_id],
        |row| row.get(0),
    )?)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// True when `work_item_id` (or its chain root) currently has an open
    /// major deferred-scope owner question awaiting a decision.
    pub fn has_open_major_deferred_scope_question(&self, work_item_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        if has_open_question_for_item(&conn, work_item_id)? {
            return Ok(true);
        }
        let root_id = crate::chain_helpers::chain_root(&conn, work_item_id)?;
        if root_id != work_item_id {
            return has_open_question_for_item(&conn, &root_id);
        }
        Ok(false)
    }
}

/// Apply the repo owner's choice on a major deferred-scope question.
#[allow(clippy::too_many_arguments)]
pub(crate) fn answer_in_tx(
    pending: &mut PendingEvents,
    tx: &Transaction<'_>,
    task: &Task,
    question: &OperatorQuestionView,
    decision: &MajorDeferralDecision,
    choice: &str,
    pr_checker: &dyn PrStateChecker,
    answered_at: DateTime<Utc>,
    restart_options: RestartOptions<'_>,
    attribution: crate::task_status_audit::WriteAttribution<'_>,
) -> Result<MajorDeferralAnswerEffect> {
    anyhow::ensure!(
        attribution.actor == boss_protocol::LAST_STATUS_ACTOR_HUMAN,
        "only the owner can answer a major deferred-scope decision"
    );

    let now = restart_options.now;
    let timestamp = answered_at.format("%Y-%m-%d %H:%M UTC").to_string();
    let mut effect = MajorDeferralAnswerEffect::default();
    let has_pr = task.pr_url.as_deref().map(str::trim).is_some_and(|u| !u.is_empty());

    match choice {
        CHOICE_DO_THE_REST => {
            tx.execute(
                "UPDATE deferred_scope_owner_decisions
                 SET owner_choice = ?2, decided_at = ?3
                 WHERE question_id = ?1",
                params![decision.question_id, choice, now],
            )?;
            let mut block = crate::proposals::choice_block(question, choice, &timestamp);
            block.push_str(
                "\nOwner instructed the worker to complete the remaining deferred scope in this PR under the same checks and limits.\n",
            );
            if has_pr {
                let description = format!("{}{block}", task.description);
                crate::description_guard::validate_description_update(&task.description, &description, false)?;
                let basis = attribution.basis("major_deferred_scope_do_the_rest");
                crate::task_status_audit::execute(
                    tx,
                    &basis,
                    attribution.actor,
                    "UPDATE tasks
                     SET description = ?2, status = 'in_review', blocked_reason = NULL,
                         blocked_detail = NULL, autostart = 0, last_status_actor = ?4, updated_at = ?3
                     WHERE id = ?1 AND deleted_at IS NULL",
                    params![task.id, description, now, attribution.actor],
                )?;
                let revision_brief = format!(
                    "The repo owner chose **{CHOICE_DO_THE_REST}** instead of deferring most of this deliverable.\n\n\
                     Complete the remaining deferred work in this pull request under the same checks and limits:\n\
                     - **Remaining scope:** {summary}\n\
                     - **Previous reason for deferring:** {reason}",
                    summary = decision.summary,
                    reason = decision.reason,
                );
                let revision_name = format!(
                    "Finish remaining scope: {}",
                    crate::workitems::truncate_chars(task.name.trim(), 80)
                );
                let revision = crate::revision_helpers::assert_parent_revisable_and_insert_as_actor_with_provenance(
                    pending,
                    tx,
                    CreateRevisionInput::builder()
                        .parent_task_id(task.id.clone())
                        .name(revision_name)
                        .description(revision_brief)
                        .autostart(!restart_options.suppress_start)
                        .created_via(format!(
                            "{CREATED_VIA_MAJOR_DEFERRED_SCOPE_CONTINUE_PREFIX}{}",
                            decision.question_id
                        ))
                        .maybe_effort_level(task.effort_level)
                        .build(),
                    pr_checker,
                    attribution.actor,
                    attribution.provenance,
                )?;
                crate::stage_task_board_change(pending, tx, &task.id)?;
                crate::stage_task_board_change(pending, tx, &revision.id)?;
                effect.minted_execution = !restart_options.suppress_start;
                effect.touched_work_item_ids.push(task.id.clone());
                effect.touched_work_item_ids.push(revision.id);
            } else {
                let restart = crate::pr_flow::question_restart::restart_after_answer_from(
                    pending,
                    tx,
                    task,
                    question,
                    &block,
                    restart_options,
                    attribution,
                )?;
                effect.minted_execution = restart.minted;
                effect.dispatch_work_item_id = restart.dispatch_work_item_id;
                effect.touched_work_item_ids.push(task.id.clone());
            }
        }
        CHOICE_SHIP_AND_FOLLOWUP => {
            let followup = crate::deferred_scope::create_followup_in_tx(
                tx,
                Some(pending),
                &decision.execution_id,
                &decision.proposal_id,
                &decision.marker_line,
            )?;
            tx.execute(
                "UPDATE deferred_scope_owner_decisions
                 SET owner_choice = ?2, followup_task_id = ?3, decided_at = ?4
                 WHERE question_id = ?1",
                params![decision.question_id, choice, followup.id, now],
            )?;
            let block = crate::proposals::choice_block(question, choice, &timestamp);
            unblock_origin_after_shipping_choice(
                pending,
                tx,
                task,
                &block,
                has_pr,
                "major_deferred_scope_ship_and_followup",
                now,
                attribution,
            )?;
            effect.touched_work_item_ids.push(task.id.clone());
            effect.touched_work_item_ids.push(followup.id);
        }
        CHOICE_ACCEPT_PERMANENTLY => {
            tx.execute(
                "UPDATE deferred_scope_owner_decisions
                 SET owner_choice = ?2, decided_at = ?3
                 WHERE question_id = ?1",
                params![decision.question_id, choice, now],
            )?;
            let mut block = crate::proposals::choice_block(question, choice, &timestamp);
            block.push_str("\nReduced scope permanently accepted by the repo owner; no follow-up filed.\n");
            unblock_origin_after_shipping_choice(
                pending,
                tx,
                task,
                &block,
                has_pr,
                "major_deferred_scope_accept_permanently",
                now,
                attribution,
            )?;
            effect.touched_work_item_ids.push(task.id.clone());
        }
        other => anyhow::bail!("unexpected choice `{other}` for major deferred-scope decision"),
    }

    Ok(effect)
}

#[allow(clippy::too_many_arguments)]
fn unblock_origin_after_shipping_choice(
    pending: &mut PendingEvents,
    tx: &Transaction<'_>,
    task: &Task,
    block: &str,
    has_pr: bool,
    basis_tag: &str,
    now: &str,
    attribution: crate::task_status_audit::WriteAttribution<'_>,
) -> Result<()> {
    let description = format!("{}{block}", task.description);
    crate::description_guard::validate_description_update(&task.description, &description, false)?;
    let has_live_execution =
        crate::query_latest_execution_for_work_item(tx, &task.id)?.is_some_and(|exec| exec.status.is_live());
    let next_status = if has_pr {
        "in_review"
    } else if has_live_execution {
        "active"
    } else {
        "todo"
    };
    let basis = attribution.basis(basis_tag);
    crate::task_status_audit::execute(
        tx,
        &basis,
        attribution.actor,
        "UPDATE tasks
         SET description = ?2, status = ?5, blocked_reason = NULL,
             blocked_detail = NULL, last_status_actor = ?4, updated_at = ?3
         WHERE id = ?1 AND deleted_at IS NULL AND status NOT IN ('done', 'archived')",
        params![task.id, description, now, attribution.actor, next_status],
    )?;
    if next_status == "in_review" {
        crate::cascade_dependents_after_prereq_status_change(pending, tx, &task.id, next_status, now)?;
    }
    crate::stage_task_board_change(pending, tx, &task.id)?;
    Ok(())
}

#[cfg(test)]
#[path = "deferred_scope_owner_gate_tests.rs"]
mod tests;
