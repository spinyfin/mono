//! Durable origin-gap storage for deferred scope that is blocked rather than
//! later work.
//!
//! A gap is not a task, candidate, or execution. It records that scope was not
//! delivered because of a structured blocker (access, credentials,
//! hardware/environment, an owner decision, or other), with a required summary,
//! reason, and unblock condition. Records are idempotent by source key and are
//! appended to the origin's description history in the same transaction.
//!
//! Owner-decision gaps reuse the operator-question surface: one compact
//! decision is open on the origin at a time, and additional owner-decision
//! gaps wait as pending records without displacing worker or candidate
//! questions. The structured decision must be supplied by the caller; the
//! engine never infers one from reason text.

use super::*;
use boss_protocol::{OperatorAnswer, OperatorAnswerType, OperatorQuestion};
use rusqlite::{Connection, params};

pub(crate) const MIGRATION_ID: &str = "20261213_0500_origin_gaps";
pub(crate) const QUESTION_KIND_ORIGIN_GAP: &str = "origin_gap";
pub const ORIGIN_GAP_MARKER: &str = "[origin-gap]";

pub use boss_protocol::DeferredScopeBlockerKind as BlockerKind;

/// One durable origin-gap record. `state` is `pending` while an owner-decision
/// gap waits for the origin's single origin-gap question slot, `open` while it
/// is current, and `answered`, `dismissed`, or `closed` once terminal.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct OriginGap {
    pub id: String,
    pub source_key: String,
    pub product_id: String,
    pub origin_task_id: String,
    pub chain_root_id: String,
    pub blocker_kind: BlockerKind,
    pub summary: String,
    pub reason: String,
    pub unblock_condition: String,
    pub execution_id: Option<String>,
    pub proposal_id: Option<String>,
    pub review_finding_id: Option<String>,
    pub state: String,
    pub question_id: Option<String>,
    pub question: Option<OperatorQuestion>,
    pub decision: Option<String>,
    pub decision_json: Option<String>,
    pub decision_note: Option<String>,
    pub decided_by: Option<String>,
    pub decided_at: Option<String>,
    pub closure_reason: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// Stable source-key intake for one origin gap. The engine resolves the
/// product, chain root, and provenance; it never creates work from this input.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct OriginGapIntake {
    pub source_key: String,
    pub origin_task_id: String,
    pub blocker_kind: BlockerKind,
    pub summary: String,
    pub reason: String,
    pub unblock_condition: String,
    pub execution_id: Option<String>,
    pub proposal_id: Option<String>,
    pub review_finding_id: Option<String>,
    /// Required for `owner_decision`, forbidden for the other blocker kinds.
    /// A real structured decision is never synthesized from `reason`.
    pub question: Option<OperatorQuestion>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OriginGapIntakeOutcome {
    Recorded(OriginGap),
    Existing(OriginGap),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OriginGapKindCount {
    pub blocker_kind: BlockerKind,
    pub count: i64,
}

const SELECT: &str = "SELECT id, source_key, product_id, origin_task_id, chain_root_id,
    blocker_kind, summary, reason, unblock_condition, execution_id, proposal_id,
    review_finding_id, state, question_id, question_json, decision, decision_json,
    decision_note, decided_by, decided_at, closure_reason, created_at, updated_at
    FROM origin_gaps";

fn parse_kind(raw: &str) -> rusqlite::Result<BlockerKind> {
    raw.parse().map_err(|error: String| {
        rusqlite::Error::FromSqlConversionFailure(
            5,
            rusqlite::types::Type::Text,
            std::io::Error::new(std::io::ErrorKind::InvalidData, error).into(),
        )
    })
}

fn map_gap(row: &rusqlite::Row<'_>) -> rusqlite::Result<OriginGap> {
    let question_json: Option<String> = row.get(14)?;
    let question = question_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                14,
                rusqlite::types::Type::Text,
                Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, error)),
            )
        })?;
    Ok(OriginGap {
        id: row.get(0)?,
        source_key: row.get(1)?,
        product_id: row.get(2)?,
        origin_task_id: row.get(3)?,
        chain_root_id: row.get(4)?,
        blocker_kind: parse_kind(&row.get::<_, String>(5)?)?,
        summary: row.get(6)?,
        reason: row.get(7)?,
        unblock_condition: row.get(8)?,
        execution_id: row.get(9)?,
        proposal_id: row.get(10)?,
        review_finding_id: row.get(11)?,
        state: row.get(12)?,
        question_id: row.get(13)?,
        question,
        decision: row.get(15)?,
        decision_json: row.get(16)?,
        decision_note: row.get(17)?,
        decided_by: row.get(18)?,
        decided_at: row.get(19)?,
        closure_reason: row.get(20)?,
        created_at: row.get(21)?,
        updated_at: row.get(22)?,
    })
}

fn require_text(value: &str, field: &str) -> Result<()> {
    anyhow::ensure!(!value.trim().is_empty(), "origin gap {field} is required");
    Ok(())
}

fn validate_decision(question: &OperatorQuestion) -> Result<()> {
    match &question.answer_type {
        OperatorAnswerType::YesNo => {}
        OperatorAnswerType::MultipleChoice { choices, options, .. } => {
            anyhow::ensure!(
                choices.len() >= 2 && options.len() >= 2,
                "an owner-decision gap needs at least two real alternatives"
            );
        }
        _ => anyhow::bail!("an owner-decision gap requires a yes/no or multiple-choice decision"),
    }
    boss_protocol::validate_gatekeeper_card(question).map_err(anyhow::Error::msg)?;
    question.validate_no_cli_instructions().map_err(anyhow::Error::msg)?;
    Ok(())
}

fn has_open_question(tx: &Connection, origin_task_id: &str) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM operator_questions
             WHERE work_item_id = ?1 AND status = 'open'
               AND COALESCE(question_kind, 'worker') = ?2
         )",
        params![origin_task_id, QUESTION_KIND_ORIGIN_GAP],
        |row| row.get(0),
    )?)
}

fn insert_question(tx: &Connection, work_item_id: &str, question: &OperatorQuestion, now: &str) -> Result<String> {
    let id = next_id("oq");
    tx.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, created_at, question_kind)
         VALUES (?1, ?2, NULL, NULL, ?3, 'open', ?4, ?5)",
        params![
            id,
            work_item_id,
            serde_json::to_string(question)?,
            now,
            QUESTION_KIND_ORIGIN_GAP
        ],
    )?;
    Ok(id)
}

fn append_history(tx: &Connection, work_item_id: &str, line: &str, now: &str) -> Result<()> {
    tx.execute(
        "UPDATE tasks SET description = description || ?2, updated_at = ?3 WHERE id = ?1",
        params![work_item_id, line, now],
    )?;
    Ok(())
}

fn recorded_line(gap: &OriginGap) -> String {
    let finding = gap
        .review_finding_id
        .as_deref()
        .map(|id| format!(" finding=\"{}\"", crate::deferred_scope::sanitize_marker_field(id)))
        .unwrap_or_default();
    format!(
        "\n\n{ORIGIN_GAP_MARKER} kind={} summary=\"{}\" reason=\"{}\" unblock=\"{}\" source=\"{}\" gap=\"{}\"{finding}",
        gap.blocker_kind.as_str(),
        crate::deferred_scope::sanitize_marker_field(&gap.summary),
        crate::deferred_scope::sanitize_marker_field(&gap.reason),
        crate::deferred_scope::sanitize_marker_field(&gap.unblock_condition),
        crate::deferred_scope::sanitize_marker_field(&gap.source_key),
        gap.id,
    )
}

fn decision_line(gap: &OriginGap, decision: &str, actor: &str, note: Option<&str>) -> String {
    let note = note
        .map(|note| format!(" note=\"{}\"", crate::deferred_scope::sanitize_marker_field(note)))
        .unwrap_or_default();
    format!(
        "\n\n{ORIGIN_GAP_MARKER} decision gap=\"{}\" decision=\"{}\" by=\"{}\"{note}",
        gap.id,
        crate::deferred_scope::sanitize_marker_field(decision),
        crate::deferred_scope::sanitize_marker_field(actor),
    )
}

fn get_by_source_key(tx: &Connection, source_key: &str) -> Result<Option<OriginGap>> {
    Ok(tx
        .query_row(&format!("{SELECT} WHERE source_key = ?1"), [source_key], map_gap)
        .optional()?)
}

pub(crate) fn gap_for_question(tx: &Connection, question_id: &str) -> Result<Option<OriginGap>> {
    Ok(tx
        .query_row(&format!("{SELECT} WHERE question_id = ?1"), [question_id], map_gap)
        .optional()?)
}

/// The owner question the run `execution_id` recorded against its own item:
/// the one still waiting for an answer, else one answered during the run.
pub(crate) fn gap_for_run(conn: &Connection, origin_task_id: &str, execution_id: &str) -> Result<Option<OriginGap>> {
    Ok(conn
        .query_row(
            &format!(
                "{SELECT} WHERE origin_task_id = ?1 AND execution_id = ?2 AND blocker_kind = 'owner_decision'
                   AND question_json IS NOT NULL AND state IN ('open', 'pending', 'answered')
                 ORDER BY CASE state WHEN 'open' THEN 0 WHEN 'pending' THEN 1 ELSE 2 END, created_at, id LIMIT 1"
            ),
            [origin_task_id, execution_id],
            map_gap,
        )
        .optional()?)
}

/// Whether the item still has another question waiting besides `gap_id`.
pub(crate) fn has_other_unanswered(conn: &Connection, origin_task_id: &str, gap_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM origin_gaps
         WHERE origin_task_id = ?1 AND id != ?2 AND state IN ('open', 'pending'))",
        [origin_task_id, gap_id],
        |row| row.get(0),
    )?)
}

/// Move `gap`'s question onto the stop card `card_id`: its own card is
/// withdrawn, so the owner sees the decision once.
pub(crate) fn adopt_card_in_tx(tx: &Connection, gap: &OriginGap, card_id: &str, now: &str) -> Result<()> {
    if let Some(own) = gap.question_id.as_deref() {
        tx.execute(
            "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'merged_into_stop_decision'
             WHERE id = ?1 AND status = 'open' AND COALESCE(question_kind, 'worker') = ?2",
            params![own, QUESTION_KIND_ORIGIN_GAP],
        )?;
    }
    tx.execute(
        "UPDATE origin_gaps SET question_id = ?2,
             state = CASE WHEN state = 'pending' THEN 'open' ELSE state END, updated_at = ?3
         WHERE id = ?1",
        params![gap.id, card_id, now],
    )?;
    Ok(())
}

/// A stop card can be withdrawn without its question being decided (a status
/// edit, for one). Give each such question its own card again, and return the
/// items that changed.
pub(crate) fn restore_orphaned_questions_in_tx(tx: &Connection) -> Result<Vec<String>> {
    let orphans: Vec<OriginGap> = tx
        .prepare(&format!(
            "{SELECT} WHERE state = 'open' AND question_json IS NOT NULL AND EXISTS(
                 SELECT 1 FROM operator_questions q WHERE q.id = origin_gaps.question_id
                   AND q.status = 'withdrawn' AND COALESCE(q.question_kind, 'worker') != ?1)
             ORDER BY created_at, id"
        ))?
        .query_map([QUESTION_KIND_ORIGIN_GAP], map_gap)?
        .collect::<rusqlite::Result<_>>()?;
    let now = now_string();
    let mut touched = Vec::with_capacity(orphans.len());
    for gap in orphans {
        tx.execute(
            "UPDATE origin_gaps SET state = 'pending', question_id = NULL, updated_at = ?2 WHERE id = ?1",
            params![gap.id, now],
        )?;
        promote_next_pending(tx, &gap.origin_task_id, &now)?;
        touched.push(gap.origin_task_id);
    }
    Ok(touched)
}

/// Gaps across one chain, newest first. Shared by [`WorkDb::origin_gaps_for_chain`]
/// and finding-confirmation linking.
pub(crate) fn origin_gaps_for_chain_in_tx(conn: &Connection, chain_root_id: &str) -> Result<Vec<OriginGap>> {
    let mut stmt = conn.prepare(&format!(
        "{SELECT} WHERE chain_root_id = ?1 ORDER BY created_at DESC, id DESC"
    ))?;
    Ok(stmt
        .query_map([chain_root_id], map_gap)?
        .collect::<rusqlite::Result<_>>()?)
}

fn closed_line(gap: &OriginGap, reason: &str) -> String {
    format!(
        "\n\n{ORIGIN_GAP_MARKER} closed gap=\"{}\" reason=\"{}\"",
        gap.id,
        crate::deferred_scope::sanitize_marker_field(reason),
    )
}

/// Close an origin gap from a scope-disposition "Fix in this PR" answer.
/// Withdraws its open question, records the cancellation, stages the origin
/// board change, and promotes the next pending owner-decision gap.
pub(crate) fn retire_origin_gap_in_transaction(
    pending: &mut PendingEvents,
    tx: &Connection,
    gap_id: &str,
    reason: &str,
) -> Result<bool> {
    let Some(gap) = tx
        .query_row(&format!("{SELECT} WHERE id = ?1"), [gap_id], map_gap)
        .optional()?
    else {
        return Ok(false);
    };
    if !matches!(gap.state.as_str(), "pending" | "open") {
        return Ok(false);
    }
    let now = now_string();
    tx.execute(
        "UPDATE origin_gaps
         SET state = 'closed', closure_reason = ?2, updated_at = ?3
         WHERE id = ?1 AND state IN ('pending', 'open')",
        params![gap_id, reason, now],
    )?;
    if let Some(qid) = &gap.question_id {
        tx.execute(
            "UPDATE operator_questions
             SET status = 'withdrawn', withdrawn_reason = 'scope_disposition_rejected'
             WHERE id = ?1 AND status IN ('open', 'pending_gatekeeper')
               AND COALESCE(question_kind, 'worker') = ?2",
            params![qid, QUESTION_KIND_ORIGIN_GAP],
        )?;
    }
    append_history(tx, &gap.origin_task_id, &closed_line(&gap, reason), &now)?;
    crate::stage_task_board_change(pending, tx, &gap.origin_task_id)?;
    promote_next_pending(tx, &gap.origin_task_id, &now)?;
    Ok(true)
}

/// Insert an open question for a pending owner-decision gap when the origin's
/// origin-gap slot is free. Returns the new question id.
fn promote_next_pending(tx: &Connection, origin_task_id: &str, now: &str) -> Result<Option<String>> {
    let live = query_task(tx, origin_task_id)?.is_some_and(|task| task.deleted_at.is_none());
    if !live || has_open_question(tx, origin_task_id)? {
        return Ok(None);
    }
    let next: Option<(String, String)> = tx
        .query_row(
            "SELECT id, question_json FROM origin_gaps
             WHERE origin_task_id = ?1 AND state = 'pending' AND blocker_kind = 'owner_decision'
               AND question_json IS NOT NULL
             ORDER BY created_at, id LIMIT 1",
            [origin_task_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((gap_id, question_json)) = next else {
        return Ok(None);
    };
    let question: OperatorQuestion = serde_json::from_str(&question_json)?;
    let question_id = insert_question(tx, origin_task_id, &question, now)?;
    tx.execute(
        "UPDATE origin_gaps SET state = 'open', question_id = ?2, updated_at = ?3 WHERE id = ?1",
        params![gap_id, question_id, now],
    )?;
    Ok(Some(question_id))
}

/// Record one gap without creating a task, candidate, or execution. Call inside
/// an immediate transaction so source-key idempotence holds under concurrency.
pub fn record_origin_gap_in_transaction(
    tx: &rusqlite::Transaction<'_>,
    input: &OriginGapIntake,
) -> Result<OriginGapIntakeOutcome> {
    require_text(&input.source_key, "source key")?;
    require_text(&input.summary, "summary")?;
    require_text(&input.reason, "reason")?;
    require_text(&input.unblock_condition, "unblock condition")?;
    if let Some(existing) = get_by_source_key(tx, &input.source_key)? {
        return Ok(OriginGapIntakeOutcome::Existing(existing));
    }
    match (&input.blocker_kind, &input.question) {
        (BlockerKind::OwnerDecision, Some(question)) => validate_decision(question)?,
        (BlockerKind::OwnerDecision, None) => {
            anyhow::bail!("an owner-decision gap requires a structured decision with real alternatives")
        }
        (_, Some(_)) => anyhow::bail!("only owner-decision gaps carry a question"),
        (_, None) => {}
    }
    let origin = query_task(tx, &input.origin_task_id)?
        .filter(|task| task.deleted_at.is_none())
        .context("origin gap origin must be a live task")?;
    let root_id = crate::chain_helpers::chain_root(tx, &origin.id)?;
    let root = query_task(tx, &root_id)?.context("origin gap chain root is missing")?;
    let now = now_string();
    let question_json = input.question.as_ref().map(serde_json::to_string).transpose()?;
    let mut gap = OriginGap {
        id: next_id("gap"),
        source_key: input.source_key.clone(),
        product_id: origin.product_id.clone(),
        origin_task_id: origin.id.clone(),
        chain_root_id: root.id.clone(),
        blocker_kind: input.blocker_kind,
        summary: input.summary.clone(),
        reason: input.reason.clone(),
        unblock_condition: input.unblock_condition.clone(),
        execution_id: input.execution_id.clone(),
        proposal_id: input.proposal_id.clone(),
        review_finding_id: input.review_finding_id.clone(),
        state: "open".to_owned(),
        question_id: None,
        question: input.question.clone(),
        decision: None,
        decision_json: None,
        decision_note: None,
        decided_by: None,
        decided_at: None,
        closure_reason: None,
        created_at: now.clone(),
        updated_at: now.clone(),
    };
    if input.blocker_kind == BlockerKind::OwnerDecision {
        let question = input.question.as_ref().expect("validated above");
        if has_open_question(tx, &origin.id)? {
            gap.state = "pending".to_owned();
        } else {
            gap.question_id = Some(insert_question(tx, &origin.id, question, &now)?);
        }
    }
    tx.execute(
        "INSERT INTO origin_gaps
         (id, source_key, product_id, origin_task_id, chain_root_id, blocker_kind,
          summary, reason, unblock_condition, execution_id, proposal_id, review_finding_id,
          state, question_id, question_json, decision, decision_json, decision_note,
          decided_by, decided_at, closure_reason, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                 NULL, NULL, NULL, NULL, NULL, NULL, ?16, ?16)",
        params![
            gap.id,
            gap.source_key,
            gap.product_id,
            gap.origin_task_id,
            gap.chain_root_id,
            gap.blocker_kind.as_str(),
            gap.summary,
            gap.reason,
            gap.unblock_condition,
            gap.execution_id,
            gap.proposal_id,
            gap.review_finding_id,
            gap.state,
            gap.question_id,
            question_json,
            now,
        ],
    )?;
    append_history(tx, &origin.id, &recorded_line(&gap), &now)?;
    Ok(OriginGapIntakeOutcome::Recorded(gap))
}

pub(crate) fn is_open_gap_question(tx: &Connection, question_id: &str) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM origin_gaps g
             JOIN operator_questions q ON q.id = g.question_id
             WHERE g.question_id = ?1 AND g.state = 'open' AND q.status = 'open'
               AND COALESCE(q.question_kind, 'worker') = ?2
         )",
        params![question_id, QUESTION_KIND_ORIGIN_GAP],
        |row| row.get(0),
    )?)
}

/// Record the owner's answer without restarting, dispatching, or archiving the
/// origin. Returns false when `question_id` is not a current origin-gap card.
pub(crate) fn answer_question_in_tx(
    pending: &mut PendingEvents,
    tx: &Connection,
    question_id: &str,
    answer: &OperatorAnswer,
    actor: &str,
    now: &str,
) -> Result<bool> {
    let Some(gap) = gap_for_question(tx, question_id)? else {
        return Ok(false);
    };
    if gap.state != "open" {
        return Ok(false);
    }
    let decision = match answer {
        OperatorAnswer::YesNo { value } => if *value { "Yes" } else { "No" }.to_owned(),
        OperatorAnswer::MultipleChoice { value } | OperatorAnswer::Text { value } => value.clone(),
        _ => return Ok(false),
    };
    let decision_json = serde_json::to_string(answer)?;
    tx.execute(
        "UPDATE origin_gaps
         SET state = 'answered', decision = ?2, decision_json = ?3,
             decided_by = ?4, decided_at = ?5, updated_at = ?5
         WHERE id = ?1 AND state = 'open'",
        params![gap.id, decision, decision_json, actor, now],
    )?;
    append_history(
        tx,
        &gap.origin_task_id,
        &decision_line(&gap, &decision, actor, None),
        now,
    )?;
    crate::stage_task_board_change(pending, tx, &gap.origin_task_id)?;
    promote_next_pending(tx, &gap.origin_task_id, now)?;
    Ok(true)
}

/// Dismissal closes the question without granting a decision. The gap remains
/// durable and the next pending owner-decision gap can take the slot.
pub(crate) fn dismiss_question_in_tx(
    tx: &Connection,
    question_id: &str,
    note: Option<&str>,
    actor: &str,
    now: &str,
) -> Result<bool> {
    let Some(gap) = gap_for_question(tx, question_id)? else {
        return Ok(false);
    };
    if gap.state != "open" {
        return Ok(false);
    }
    tx.execute(
        "UPDATE origin_gaps
         SET state = 'dismissed', decision = 'dismissed', decision_note = ?2,
             decided_by = ?3, decided_at = ?4, updated_at = ?4
         WHERE id = ?1 AND state = 'open'",
        params![gap.id, note, actor, now],
    )?;
    append_history(
        tx,
        &gap.origin_task_id,
        &decision_line(&gap, "dismissed", actor, note),
        now,
    )?;
    promote_next_pending(tx, &gap.origin_task_id, now)?;
    Ok(true)
}

fn install_question_surface(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "operator_questions", "question_kind")? {
        conn.execute_batch("ALTER TABLE operator_questions ADD COLUMN question_kind TEXT NOT NULL DEFAULT 'worker'")?;
    }
    // Origin-gap cards share the origin with worker cards and candidate raises
    // but keep their own one-open slot. They are also excluded from the generic
    // task-status withdrawal: completing the origin must not silently lose the
    // request.
    crate::schema_gatekeeper::install_operator_questions_task_override(
        conn,
        Some("COALESCE(question_kind, 'worker') NOT IN ('candidate_review', 'origin_gap')"),
    )?;
    conn.execute_batch(
        "DROP INDEX IF EXISTS operator_questions_one_open_per_item_kind;
         CREATE UNIQUE INDEX operator_questions_one_open_per_item_kind
             ON operator_questions(work_item_id, question_kind) WHERE status = 'open';",
    )?;
    let view_filter = crate::pr_flow::open_operator_questions_priority_filter_sql();
    crate::schema_gatekeeper::install_open_operator_questions_view(conn, Some(&view_filter))?;
    crate::question_dedup::install_canonical_withdrawn_trigger(
        conn,
        "q2.status = 'open' AND COALESCE(q2.question_kind, 'worker') = 'worker'",
    )?;
    // Recreate the gatekeeper event triggers after the question trigger so the
    // event override runs first (SQLite fires same-event triggers newest
    // first) and a human status edit remains `superseded_by_operator` rather
    // than being relabelled `question_withdrawn` by the nested question
    // trigger.
    crate::schema_gatekeeper::install_followup_proposals_trigger(conn, true)?;
    Ok(())
}

fn install_origin_deleted_trigger(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "DROP TRIGGER IF EXISTS origin_gaps_origin_deleted;
         CREATE TRIGGER origin_gaps_origin_deleted
         AFTER UPDATE OF deleted_at ON tasks
         WHEN NEW.deleted_at IS NOT NULL AND OLD.deleted_at IS NULL
         BEGIN
             -- Move a deleted revision's gaps to its live chain root. Move the
             -- open question only when the root has no open origin-gap card.
             UPDATE operator_questions
             SET work_item_id = (
                 SELECT g.chain_root_id FROM origin_gaps g
                 WHERE g.question_id = operator_questions.id
             )
             WHERE status = 'open'
               AND COALESCE(question_kind, 'worker') = 'origin_gap'
               AND work_item_id = NEW.id
               AND id IN (
                   SELECT g.question_id FROM origin_gaps g
                   WHERE g.origin_task_id = NEW.id
                     AND g.state = 'open'
                     AND g.chain_root_id != NEW.id
                     AND EXISTS (
                         SELECT 1 FROM tasks root
                         WHERE root.id = g.chain_root_id AND root.deleted_at IS NULL
                     )
                     AND NOT EXISTS (
                         SELECT 1 FROM operator_questions other
                         WHERE other.work_item_id = g.chain_root_id
                           AND other.status = 'open'
                           AND COALESCE(other.question_kind, 'worker') = 'origin_gap'
                     )
               );

             -- If the root already has an origin-gap card, this gap waits as
             -- pending instead of overwriting the unrelated open question.
             UPDATE operator_questions
             SET status = 'withdrawn', withdrawn_reason = 'origin_deleted'
             WHERE status = 'open'
               AND COALESCE(question_kind, 'worker') = 'origin_gap'
               AND work_item_id = NEW.id
               AND id IN (
                   SELECT g.question_id FROM origin_gaps g
                   WHERE g.origin_task_id = NEW.id
                     AND g.state = 'open'
                     AND g.chain_root_id != NEW.id
                     AND EXISTS (
                         SELECT 1 FROM tasks root
                         WHERE root.id = g.chain_root_id AND root.deleted_at IS NULL
                     )
                     AND EXISTS (
                         SELECT 1 FROM operator_questions other
                         WHERE other.work_item_id = g.chain_root_id
                           AND other.status = 'open'
                           AND COALESCE(other.question_kind, 'worker') = 'origin_gap'
                     )
               );
             UPDATE origin_gaps
             SET state = 'pending', question_id = NULL, updated_at = strftime('%s', 'now')
             WHERE origin_task_id = NEW.id
               AND state = 'open'
               AND question_id IN (
                   SELECT id FROM operator_questions
                   WHERE status = 'withdrawn' AND withdrawn_reason = 'origin_deleted'
                     AND work_item_id = NEW.id
               );

             UPDATE origin_gaps
             SET origin_task_id = chain_root_id, updated_at = strftime('%s', 'now')
             WHERE origin_task_id = NEW.id
               AND state IN ('pending', 'open')
               AND chain_root_id != NEW.id
               AND EXISTS (
                   SELECT 1 FROM tasks root
                   WHERE root.id = origin_gaps.chain_root_id AND root.deleted_at IS NULL
               );

             -- No live chain root remains: close the gap but keep its durable
             -- record, and close its open card without an answer.
             UPDATE operator_questions
             SET status = 'withdrawn', withdrawn_reason = 'task_deleted'
             WHERE status = 'open'
               AND COALESCE(question_kind, 'worker') = 'origin_gap'
               AND work_item_id = NEW.id
               AND id IN (
                   SELECT question_id FROM origin_gaps
                   WHERE origin_task_id = NEW.id AND state IN ('open', 'pending')
               );
             UPDATE origin_gaps
             SET state = 'closed', closure_reason = 'origin_deleted',
                 updated_at = strftime('%s', 'now')
             WHERE origin_task_id = NEW.id AND state IN ('open', 'pending');

             -- A root can be deleted while a live revision still carries the
             -- gap. Keep the revision as the live origin and chain root.
             UPDATE origin_gaps
             SET chain_root_id = origin_task_id, updated_at = strftime('%s', 'now')
             WHERE chain_root_id = NEW.id
               AND origin_task_id != NEW.id
               AND state IN ('open', 'pending')
               AND EXISTS (
                   SELECT 1 FROM tasks t
                   WHERE t.id = origin_gaps.origin_task_id AND t.deleted_at IS NULL
               );
             UPDATE operator_questions
             SET status = 'withdrawn', withdrawn_reason = 'task_deleted'
             WHERE status = 'open'
               AND COALESCE(question_kind, 'worker') = 'origin_gap'
               AND id IN (
                   SELECT question_id FROM origin_gaps
                   WHERE chain_root_id = NEW.id AND state IN ('open', 'pending')
               );
             UPDATE origin_gaps
             SET state = 'closed', closure_reason = 'origin_deleted',
                 updated_at = strftime('%s', 'now')
             WHERE chain_root_id = NEW.id AND state IN ('open', 'pending');
         END;",
    )?;
    Ok(())
}

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS origin_gaps (
            id TEXT PRIMARY KEY,
            source_key TEXT NOT NULL UNIQUE,
            product_id TEXT NOT NULL,
            origin_task_id TEXT NOT NULL,
            chain_root_id TEXT NOT NULL,
            blocker_kind TEXT NOT NULL CHECK (
                blocker_kind IN ('access', 'credentials', 'hardware_environment', 'owner_decision', 'other')
            ),
            summary TEXT NOT NULL,
            reason TEXT NOT NULL,
            unblock_condition TEXT NOT NULL,
            execution_id TEXT,
            proposal_id TEXT,
            review_finding_id TEXT,
            state TEXT NOT NULL CHECK (state IN ('pending', 'open', 'answered', 'dismissed', 'closed')),
            question_id TEXT,
            question_json TEXT,
            decision TEXT,
            decision_json TEXT,
            decision_note TEXT,
            decided_by TEXT,
            decided_at TEXT,
            closure_reason TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS origin_gaps_origin
             ON origin_gaps(origin_task_id, state, created_at);
         CREATE INDEX IF NOT EXISTS origin_gaps_chain_root
             ON origin_gaps(chain_root_id, state);
         CREATE INDEX IF NOT EXISTS origin_gaps_product_kind
             ON origin_gaps(product_id, blocker_kind, state);
         CREATE INDEX IF NOT EXISTS origin_gaps_question
             ON origin_gaps(question_id) WHERE question_id IS NOT NULL;",
    )?;
    install_question_surface(conn)?;
    install_origin_deleted_trigger(conn)?;
    Ok(())
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Record a durable origin gap. This is the only public intake path; it
    /// creates no work item, candidate, or execution.
    pub fn record_origin_gap(&self, input: &OriginGapIntake) -> Result<OriginGapIntakeOutcome> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let outcome = record_origin_gap_in_transaction(&tx, input)?;
        let mut pending = PendingEvents::new();
        let origin_task_id = match &outcome {
            OriginGapIntakeOutcome::Recorded(gap) | OriginGapIntakeOutcome::Existing(gap) => gap.origin_task_id.clone(),
        };
        crate::stage_task_board_change(&mut pending, &tx, &origin_task_id)?;
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(outcome)
    }

    pub fn origin_gap(&self, id: &str) -> Result<Option<OriginGap>> {
        let conn = self.connect()?;
        Ok(conn
            .query_row(&format!("{SELECT} WHERE id = ?1"), [id], map_gap)
            .optional()?)
    }

    /// Gaps recorded directly on this origin task, newest first.
    pub fn origin_gaps_for_origin(&self, origin_task_id: &str) -> Result<Vec<OriginGap>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(&format!(
            "{SELECT} WHERE origin_task_id = ?1 ORDER BY created_at DESC, id DESC"
        ))?;
        Ok(stmt
            .query_map([origin_task_id], map_gap)?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Gaps across one chain, including revisions that recorded against it.
    pub fn origin_gaps_for_chain(&self, chain_root_id: &str) -> Result<Vec<OriginGap>> {
        let conn = self.connect()?;
        origin_gaps_for_chain_in_tx(&conn, chain_root_id)
    }

    /// Current (open or pending) gaps across a product, grouped by blocker
    /// kind. Answered, dismissed, and closed records stay queryable by origin
    /// but no longer count as blockers.
    pub fn origin_gap_counts_by_blocker_kind(&self, product_id: &str) -> Result<Vec<OriginGapKindCount>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT blocker_kind, COUNT(*) FROM origin_gaps
             WHERE product_id = ?1 AND state IN ('open', 'pending')
             GROUP BY blocker_kind ORDER BY blocker_kind",
        )?;
        let rows = stmt.query_map([product_id], |row| {
            Ok(OriginGapKindCount {
                blocker_kind: parse_kind(&row.get::<_, String>(0)?)?,
                count: row.get(1)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Close a pending or open origin gap. Withdraws its owner question,
    /// records the cancellation, stages the origin board change, and
    /// promotes the next pending owner-decision gap. Terminal gaps are
    /// left unchanged.
    pub fn retire_origin_gap(&self, gap_id: &str, reason: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        let retired = retire_origin_gap_in_transaction(&mut pending, &tx, gap_id, reason)?;
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(retired)
    }
}

#[cfg(test)]
#[path = "origin_gaps_tests.rs"]
mod tests;
