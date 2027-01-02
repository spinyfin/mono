//! Lookup and answer resolution for work-item operator questions across executions.

use std::collections::HashSet;

use super::*;
use crate::mappers::{OPERATOR_QUESTION_RECORD_SELECT, map_question};
use crate::pr_flow::select_open_question_by_item_order_sql;
use boss_protocol::{
    OpenOperatorQuestionSummary, OperatorAnswer, OperatorQuestion, OperatorQuestionError, OperatorQuestionRecord,
    OperatorQuestionStatus,
};

/// Whether `work_item_id` currently has an open question (either directly in
/// `operator_questions` or via an open deduplication link in
/// `operator_question_links` whose canonical question is open).
pub(crate) fn item_has_open_operator_question(conn: &Connection, work_item_id: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM operator_questions
             WHERE work_item_id = ?1 AND status = 'open' AND COALESCE(question_kind, 'worker') = 'worker'
         ) OR EXISTS(
             SELECT 1 FROM operator_question_links l
             JOIN operator_questions q ON q.id = l.canonical_question_id
             WHERE l.work_item_id = ?1 AND l.status = 'open' AND q.status = 'open' AND COALESCE(q.question_kind, 'worker') = 'worker'
         )",
        [work_item_id],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

/// Whether `work_item_id` holds a `pending_gatekeeper` question or an active
/// gatekeeper evaluation that owns the task's `awaiting_gatekeeper` hold.
pub(crate) fn item_has_pending_gatekeeper_hold(conn: &Connection, work_item_id: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM operator_questions
             WHERE work_item_id = ?1 AND status = 'pending_gatekeeper'
         ) OR EXISTS(
             SELECT 1 FROM gatekeeper_events
             WHERE work_item_id = ?1
               AND state IN ('queued', 'evaluating')
               AND trigger_kind IN ('operator_question', 'declared_blocked')
         )",
        [work_item_id],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

/// Collect every distinct open question for `work_item_id` across all of its
/// executions (direct `operator_questions` rows plus open canonical questions
/// referenced by `operator_question_links`), ordered oldest first.
pub(crate) fn open_questions_for_item(conn: &Connection, work_item_id: &str) -> Result<Vec<OperatorQuestionRecord>> {
    let mut stmt = conn.prepare(&format!(
        "{OPERATOR_QUESTION_RECORD_SELECT}
         WHERE work_item_id = ?1 AND status = 'open' AND COALESCE(question_kind, 'worker') = 'worker'
         ORDER BY created_at ASC, id ASC"
    ))?;
    let mut open = collect_rows(stmt.query_map([work_item_id], map_question)?)?;
    drop(stmt);

    let mut seen: HashSet<String> = open.iter().map(|r| r.question.id.clone()).collect();
    let linked_ids: Vec<String> = {
        let mut link_stmt = conn.prepare(
            "SELECT canonical_question_id
             FROM operator_question_links
             WHERE work_item_id = ?1 AND status = 'open'
             ORDER BY created_at ASC, id ASC",
        )?;
        collect_rows(link_stmt.query_map([work_item_id], |row| row.get(0))?)?
    };
    if !linked_ids.is_empty() {
        let mut canon_stmt = conn.prepare(&format!(
            "{OPERATOR_QUESTION_RECORD_SELECT} WHERE id = ?1 AND status = 'open'"
        ))?;
        for canonical_id in linked_ids {
            if !seen.insert(canonical_id.clone()) {
                continue;
            }
            if let Some(record) = canon_stmt.query_row([&canonical_id], map_question).optional()? {
                open.push(record);
            }
        }
    }
    if open.is_empty() {
        let mut stmt = conn.prepare(&format!(
            "{OPERATOR_QUESTION_RECORD_SELECT} WHERE work_item_id = ?1 AND status = 'open'
             AND COALESCE(question_kind, 'worker') = 'candidate_review' ORDER BY created_at ASC, id ASC"
        ))?;
        open = collect_rows(stmt.query_map([work_item_id], map_question)?)?;
    }
    if open.is_empty() {
        let order = select_open_question_by_item_order_sql();
        open.extend(
            conn.query_row(
                &format!(
                    "{OPERATOR_QUESTION_RECORD_SELECT} WHERE work_item_id = ?1 AND status = 'open'
                     ORDER BY {order} LIMIT 1"
                ),
                [work_item_id],
                map_question,
            )
            .optional()?,
        );
    }
    Ok(open)
}

/// Blocked-detail text for `work_item_id`'s remaining open question (either its
/// own open card text or its open deduplication link summary).
pub(crate) fn open_question_blocked_detail(conn: &Connection, work_item_id: &str) -> Result<Option<String>> {
    let direct: Option<String> = conn
        .query_row(
            "SELECT json_extract(question_json, '$.text')
             FROM operator_questions
             WHERE work_item_id = ?1 AND status = 'open' AND COALESCE(question_kind, 'worker') = 'worker'
             ORDER BY created_at DESC, id DESC LIMIT 1",
            [work_item_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    if direct.is_some() {
        return Ok(direct);
    }
    crate::question_dedup::linked_blocked_detail_for_item(conn, work_item_id)
}

/// Blocked reasons on a `blocked` task that permit open-question resolution and
/// parking a promoted question onto `awaiting_operator_answer`.
pub(crate) const PARKABLE_QUESTION_BLOCKED_REASONS: &[&str] = &[
    "awaiting_operator_answer",
    boss_protocol::BLOCKED_REASON_AWAITING_GATEKEEPER,
    "worker_failed",
    "question_dismissed",
];

/// SQL `IN (...)` list derived from [`PARKABLE_QUESTION_BLOCKED_REASONS`].
pub(crate) fn parkable_question_blocked_reasons_sql() -> &'static str {
    static SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        let inner = PARKABLE_QUESTION_BLOCKED_REASONS
            .iter()
            .map(|reason| format!("'{reason}'"))
            .collect::<Vec<_>>()
            .join(", ");
        format!("({inner})")
    });
    SQL.as_str()
}

/// The most recent non-terminal execution (queued, ready, waiting_dependency,
/// claimed, running, waiting_human, etc.) on `work_item_id`, returning its
/// `(execution_id, status)`.
///
/// Progression executions count. This is a safety guard against rewriting
/// task status or minting a duplicate attempt while any in-flight work still
/// occupies the item. Dispatch's `query_live_execution_for_work_item`
/// excludes `kind = 'progression'` because it is looking for the governing
/// implementation worker to attach, which is a different question.
pub(crate) fn non_terminal_execution_for_item(
    conn: &Connection,
    work_item_id: &str,
) -> Result<Option<(String, String)>> {
    conn.query_row(
        &format!(
            "SELECT id, status FROM work_executions
             WHERE work_item_id = ?1
               AND status NOT IN ({})
             ORDER BY created_at DESC, id DESC
             LIMIT 1",
            crate::terminal_execution_statuses_sql()
        ),
        [work_item_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .map_err(Into::into)
}

/// A non-terminal execution that directly asked `question` or is linked to it
/// via an open `operator_question_links` row. Answering while the asking run is
/// still finalizing must refuse so finalization parks the item normally instead
/// of losing the answer and filing a duplicate fallback attention.
fn asking_non_terminal_execution(
    conn: &Connection,
    question: &OperatorQuestionRecord,
) -> Result<Option<(String, String)>> {
    let direct_exec = question.question.execution_id.trim();
    conn.query_row(
        &format!(
            "SELECT id, status FROM work_executions
             WHERE status NOT IN ({})
               AND (
                   (?1 != '' AND id = ?1)
                   OR id IN (
                       SELECT execution_id FROM operator_question_links
                       WHERE canonical_question_id = ?2 AND status = 'open' AND execution_id IS NOT NULL
                   )
               )
             ORDER BY created_at DESC, id DESC
             LIMIT 1",
            crate::terminal_execution_statuses_sql()
        ),
        params![direct_exec, question.question.id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .map_err(Into::into)
}

/// Answers that create, park, archive, rewrite, or otherwise mutate the item
/// beyond recording a resume. A live execution already owns the item, so these
/// must refuse rather than record success and drop the effect.
fn answer_mutates_item_beyond_resume(
    tx: &Connection,
    question: &OperatorQuestionRecord,
    proposal_id: &str,
    answer: &OperatorAnswer,
    disposition: Option<boss_protocol::ChoiceDisposition>,
) -> Result<bool> {
    use boss_protocol::{ChoiceDisposition, OperatorAnswerType};
    if disposition.is_some_and(|disposition| disposition != ChoiceDisposition::Resume) {
        return Ok(true);
    }
    if proposal_id == crate::finding_confirmation::RECOVERED_REVIEW_PROPOSAL
        && matches!(
            answer,
            OperatorAnswer::MultipleChoice { value }
                if crate::finding_confirmation::is_confirm_answer(value)
        )
    {
        return Ok(true);
    }
    if !proposal_id.is_empty() {
        let payload: Option<String> = tx
            .query_row(
                "SELECT payload_json FROM worker_proposals
                 WHERE id = ?1 AND kind = 'run_done'",
                [proposal_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(payload) = payload {
            let actions = match boss_protocol::run_done_answer_actions(&payload) {
                Ok(actions) => actions,
                Err(_) => return Ok(true),
            };
            if actions.iter().any(|bound| bound.applies_to(answer)) {
                return Ok(true);
            }
        }
    }
    if crate::progression_ladder::is_ladder_question(tx, &question.question.id)? {
        return Ok(true);
    }
    if crate::conflict_mismatch::attempt_for_question(tx, &question.question.id)?.is_some()
        || crate::deferred_scope_owner_gate::decision_for_question(tx, &question.question.id)?.is_some()
    {
        return Ok(true);
    }
    Ok(match &question.question.answer_type {
        OperatorAnswerType::CreatePrerequisiteTask { .. } | OperatorAnswerType::LinkPrerequisiteTask { .. } => {
            match answer {
                OperatorAnswer::YesNo { value: true } => true,
                OperatorAnswer::YesNo { value: false } => {
                    question.question.answer_type.no_authorizes_file_count_bypass()
                }
                _ => true,
            }
        }
        OperatorAnswerType::YesNo if question.complete_item_on_yes || question.ci_rerun_on_yes.is_some() => {
            matches!(answer, OperatorAnswer::YesNo { value: true })
        }
        OperatorAnswerType::YesNoWait { .. } if question.ci_rerun_on_yes.is_some() => {
            matches!(answer, OperatorAnswer::YesNo { value: true })
        }
        OperatorAnswerType::PerItemChoice { .. } => true,
        _ => false,
    })
}

/// If an execution that is being terminalized outside `record_worker_failure_or_question`
/// (`mark_execution_orphaned`, `fail_pane_parked_execution`) already durably
/// opened an operator question or queued a `pending_gatekeeper` question via
/// `apply_run_done`, park the task on that hold so an open question is never
/// stranded on an `active` task.
pub(crate) fn park_if_terminal_execution_left_question_in_tx(
    tx: &Connection,
    pending: &mut PendingEvents,
    execution_id: &str,
    work_item_id: &str,
    now: &str,
    basis_prefix: &str,
) -> Result<()> {
    if item_has_open_operator_question(tx, work_item_id)? {
        let question_text = open_question_blocked_detail(tx, work_item_id)?;
        let sql = format!(
            "UPDATE tasks
             SET status = 'blocked',
                 blocked_reason = 'awaiting_operator_answer',
                 blocked_detail = COALESCE(?2, blocked_detail),
                 autostart = 0,
                 last_status_actor = 'engine',
                 updated_at = ?3
             WHERE id = ?1
               AND deleted_at IS NULL
               AND (status IN ('active', 'todo')
                    OR (status = 'blocked' AND blocked_reason IN {parkable}))",
            parkable = parkable_question_blocked_reasons_sql()
        );
        crate::task_status_audit::execute(
            tx,
            &format!("{basis_prefix}_open_question"),
            boss_protocol::LAST_STATUS_ACTOR_ENGINE,
            &sql,
            params![work_item_id, question_text, now],
        )?;
        stage_task_board_change(pending, tx, work_item_id)?;
    } else if crate::gatekeeper::execution_has_pending_gatekeeper_question(tx, execution_id)? {
        crate::task_status_audit::execute(
            tx,
            &format!("{basis_prefix}_pending_gatekeeper"),
            boss_protocol::LAST_STATUS_ACTOR_ENGINE,
            "UPDATE tasks
             SET status = 'blocked',
                 blocked_reason = ?2,
                 autostart = 0,
                 last_status_actor = 'engine',
                 updated_at = ?3
             WHERE id = ?1 AND deleted_at IS NULL AND status IN ('active', 'todo')",
            params![work_item_id, boss_protocol::BLOCKED_REASON_AWAITING_GATEKEEPER, now],
        )?;
        stage_task_board_change(pending, tx, work_item_id)?;
    } else if query_task(tx, work_item_id)?.is_some_and(|task| {
        task.deleted_at.is_none()
            && task.status == TaskStatus::Blocked
            && task.blocked_reason.as_deref() == Some("awaiting_operator_answer")
    }) {
        let fallback_reason = if item_has_pending_gatekeeper_hold(tx, work_item_id)? {
            boss_protocol::BLOCKED_REASON_AWAITING_GATEKEEPER
        } else {
            "worker_failed"
        };
        crate::task_status_audit::execute(
            tx,
            &format!("{basis_prefix}_question_reconcile"),
            boss_protocol::LAST_STATUS_ACTOR_ENGINE,
            "UPDATE tasks
             SET blocked_reason = ?2,
                 last_status_actor = 'engine',
                 updated_at = ?3
             WHERE id = ?1 AND deleted_at IS NULL AND status = 'blocked' AND blocked_reason = 'awaiting_operator_answer'",
            params![work_item_id, fallback_reason, now],
        )?;
        stage_task_board_change(pending, tx, work_item_id)?;
    }
    Ok(())
}

/// Whether `task` is in a state where an `open` question on it may be answered
/// or dismissed. Normal parked cards sit at `blocked: awaiting_operator_answer`;
/// `active`, `todo`, and non-domain worker/gatekeeper holds are also accepted so
/// an open card shown in `boss task show` remains answerable if finalization is
/// still in flight or an earlier status write drifted. Domain holds (`dependency`,
/// `ci_failure`, `merge_conflict`, …), `in_review`, and terminal items refuse.
pub(crate) fn task_accepts_open_question_resolution(task: &Task) -> bool {
    matches!(task.status, TaskStatus::Active | TaskStatus::Todo)
        || (task.status == TaskStatus::Blocked
            && task
                .blocked_reason
                .as_deref()
                .is_some_and(|reason| PARKABLE_QUESTION_BLOCKED_REASONS.contains(&reason)))
}

fn ambiguous_error(work_item_id: &str, questions: Vec<OperatorQuestionRecord>) -> OperatorQuestionError {
    OperatorQuestionError::Ambiguous {
        work_item_id: work_item_id.to_owned(),
        questions: questions
            .into_iter()
            .map(|r| OpenOperatorQuestionSummary {
                id: r.question.id,
                execution_id: r.question.execution_id,
                text: r.question.text,
            })
            .collect(),
    }
}

fn resolve_linked_question(
    tx: &Connection,
    canonical_id: &str,
    link_status: &str,
) -> Result<Option<OperatorQuestionRecord>> {
    let Some(canonical) = tx
        .query_row(
            &format!("{OPERATOR_QUESTION_RECORD_SELECT} WHERE id = ?1"),
            [canonical_id],
            map_question,
        )
        .optional()?
    else {
        return Ok(None);
    };
    // A withdrawn link must never let a detached item answer or dismiss
    // another item's still-open canonical question. Closed canonical rows keep
    // their idempotent retry / Conflict reporting.
    if canonical.status == OperatorQuestionStatus::Open && link_status != "open" {
        return Err(OperatorQuestionError::Conflict {
            state: "withdrawn".into(),
            answer: None,
        }
        .into());
    }
    Ok(Some(canonical))
}

/// Resolve the target question for an answer or dismissal inside an `Immediate`
/// transaction.
///
/// - When `id` names a specific question (`operator_questions.id = id`), returns
///   that question directly (verifying `question_id_filter` when supplied).
/// - Otherwise treats `id` as a `work_item_id`, searching across all executions:
///   - With `question_id_filter`: matches that exact question on the item (or on
///     an `operator_question_links` row belonging to the item).
///   - Without `question_id_filter`: finds all open questions on the item. Errors
///     with [`OperatorQuestionError::Ambiguous`] listing them when more than one
///     open question exists. When none is open, reconciles a drifted
///     `pending_gatekeeper` row if the item already states
///     `blocked: awaiting_operator_answer`, or falls back to the latest closed
///     question for idempotent retry / `Conflict` reporting, or `NotFound`.
pub(crate) fn resolve_target_operator_question(
    tx: &Connection,
    id: &str,
    question_id_filter: Option<&str>,
) -> Result<OperatorQuestionRecord> {
    if let Some(by_question_id) = tx
        .query_row(
            &format!("{OPERATOR_QUESTION_RECORD_SELECT} WHERE id = ?1"),
            [id],
            map_question,
        )
        .optional()?
    {
        if question_id_filter.is_some_and(|expected| expected != by_question_id.question.id) {
            return Err(OperatorQuestionError::NotFound.into());
        }
        return Ok(by_question_id);
    }

    if let Some(expected_qid) = question_id_filter {
        if let Some(direct) = tx
            .query_row(
                &format!("{OPERATOR_QUESTION_RECORD_SELECT} WHERE work_item_id = ?1 AND id = ?2"),
                params![id, expected_qid],
                map_question,
            )
            .optional()?
        {
            return Ok(direct);
        }
        let linked: Option<(String, String)> = tx
            .query_row(
                "SELECT canonical_question_id, status FROM operator_question_links
                 WHERE work_item_id = ?1 AND canonical_question_id = ?2
                 ORDER BY (status = 'open') DESC, created_at DESC, id DESC LIMIT 1",
                params![id, expected_qid],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((canonical_id, link_status)) = linked {
            return resolve_linked_question(tx, &canonical_id, &link_status)?
                .ok_or_else(|| OperatorQuestionError::NotFound.into());
        }
        return Err(OperatorQuestionError::NotFound.into());
    }

    let mut open = open_questions_for_item(tx, id)?;
    if open.len() > 1 {
        return Err(ambiguous_error(id, open).into());
    }
    if let Some(single) = open.pop() {
        return Ok(single);
    }

    // If the item itself already displays `blocked: awaiting_operator_answer`
    // while its question row was left in `pending_gatekeeper`, promote the
    // oldest pending question so the item's advertised state and `answer <item>`
    // agree (consistent with `restore_and_promote_queued_questions_in_tx`).
    if query_task(tx, id)?.is_some_and(|task| {
        task.deleted_at.is_none()
            && task.status == TaskStatus::Blocked
            && task.blocked_reason.as_deref() == Some("awaiting_operator_answer")
    }) {
        let oldest_pending: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT id, gatekeeper_event_id
                 FROM operator_questions
                 WHERE work_item_id = ?1 AND status = 'pending_gatekeeper'
                 ORDER BY created_at ASC, id ASC
                 LIMIT 1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((oq_id, event_id)) = oldest_pending {
            let now = now_string();
            if crate::gatekeeper::promote_pending_question_to_open_in_tx(tx, event_id.as_deref(), id, &oq_id, &now)? {
                if let Some(ev_id) = event_id.as_deref() {
                    tx.execute(
                        "UPDATE gatekeeper_events
                         SET state = 'resolved',
                             disposition = 'superseded_by_operator',
                             resolved_at = COALESCE(resolved_at, ?2)
                         WHERE id = ?1 AND state IN ('queued', 'evaluating')",
                        params![ev_id, now],
                    )?;
                }
                if let Some(promoted) = tx
                    .query_row(
                        &format!("{OPERATOR_QUESTION_RECORD_SELECT} WHERE id = ?1"),
                        [&oq_id],
                        map_question,
                    )
                    .optional()?
                {
                    return Ok(promoted);
                }
            }
        }
    }

    let latest_direct = tx
        .query_row(
            &format!(
                "{OPERATOR_QUESTION_RECORD_SELECT}
                 WHERE work_item_id = ?1
                 ORDER BY {order} LIMIT 1",
                order = select_open_question_by_item_order_sql()
            ),
            [id],
            map_question,
        )
        .optional()?;
    let latest_link: Option<(String, String, String, String)> = tx
        .query_row(
            "SELECT created_at, id, canonical_question_id, status
             FROM operator_question_links
             WHERE work_item_id = ?1
             ORDER BY created_at DESC, id DESC LIMIT 1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    match (latest_direct, latest_link) {
        (Some(direct), Some((link_created_at, link_id, canonical_id, link_status))) => {
            if (link_created_at.as_str(), link_id.as_str())
                > (direct.question.asked_at.as_str(), direct.question.id.as_str())
                && let Some(linked) = resolve_linked_question(tx, &canonical_id, &link_status)?
            {
                Ok(linked)
            } else {
                Ok(direct)
            }
        }
        (Some(direct), None) => Ok(direct),
        (None, Some((_, _, canonical_id, link_status))) => resolve_linked_question(tx, &canonical_id, &link_status)?
            .ok_or_else(|| OperatorQuestionError::NotFound.into()),
        (None, None) => Err(OperatorQuestionError::NotFound.into()),
    }
}

/// The open question `id` (question id or work item id) names, without the
/// drift repair [`resolve_target_operator_question`] performs. Returns
/// `Ok(None)` when `id` is a work item with several open questions so the write
/// path reports [`OperatorQuestionError::Ambiguous`].
fn find_open_question(conn: &Connection, id: &str) -> Result<Option<OperatorQuestionRecord>> {
    let by_id = conn
        .query_row(
            &format!("{OPERATOR_QUESTION_RECORD_SELECT} WHERE id = ?1"),
            [id],
            map_question,
        )
        .optional()?;
    if let Some(question) = by_id {
        return Ok(Some(question).filter(|q| q.status == OperatorQuestionStatus::Open));
    }
    let mut open = open_questions_for_item(conn, id)?;
    if open.len() > 1 {
        return Ok(None);
    }
    Ok(open.pop())
}

/// Undo the coordinator display rewrite on a forwarded card so every mutation
/// path (answer persistence, brief-append blocks, resume wiring) sees the
/// stored worker prose and run summary. Non-forwarded cards are untouched:
/// their refreshed prose is what the owner saw and what history should keep.
fn restore_stored_prose(question: &mut OperatorQuestionRecord, stored: &OperatorQuestion) {
    let view = &mut question.question;
    let original = view
        .provenance
        .as_ref()
        .filter(|p| p.forwarded_rewrite)
        .map(|p| p.original_question.as_ref().and_then(|o| o.run_summary.clone()));
    if let Some(run_summary) = original {
        view.text = stored.text.clone();
        view.explanation = stored.explanation.clone();
        view.run_summary = run_summary;
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    pub fn list_operator_questions(&self, id: &str) -> Result<Vec<OperatorQuestionRecord>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(&format!(
            "{OPERATOR_QUESTION_RECORD_SELECT} WHERE id = ?1 OR work_item_id = ?1 ORDER BY created_at, id"
        ))?;
        let records = collect_rows(stmt.query_map([id], map_question)?)?;
        records
            .into_iter()
            .map(|record| crate::finding_confirmation::refresh_scope_question_record(&conn, record))
            .collect()
    }

    /// The selector is a question id or a canonical task id (RPC resolves short ids).
    ///
    /// `minted_execution` is true only when this call minted a ready execution
    /// (a first Yes on a plain question, or a first choice on a multiple-choice
    /// question); the caller must then kick the
    /// scheduler, since the transaction stages no dispatch wakeup of its own.
    /// It is false for No answers, for idempotent repeats, and for a
    /// prerequisite approval (the task is parked behind its prerequisite; the
    /// dependency cascade dispatches it later).
    ///
    /// Immediate, so two racing answers serialize on the write lock instead of
    /// failing at the read-to-write upgrade: the loser then reads the winner's
    /// `answered` row and is an idempotent repeat (or a `Conflict`).
    pub fn answer_operator_question(&self, id: &str, answer: OperatorAnswer) -> Result<OperatorAnswerOutcome> {
        self.answer_operator_question_with(id, answer, &GhPrStateChecker)
    }

    /// [`Self::answer_operator_question`] with the PR-state probe an answer may
    /// need: a *Rewrite* answer to an architectural-mismatch question creates a
    /// revision on the PR, and revision creation checks the PR is still open.
    pub fn answer_operator_question_with(
        &self,
        id: &str,
        answer: OperatorAnswer,
        pr_checker: &dyn PrStateChecker,
    ) -> Result<OperatorAnswerOutcome> {
        self.answer_operator_question_from(
            id,
            answer,
            pr_checker,
            boss_protocol::LAST_STATUS_ACTOR_HUMAN,
            None,
            false,
        )
    }

    /// [`Self::answer_operator_question_with`] with the resolved caller so an
    /// answer that re-enables autostart records who answered.
    pub fn answer_operator_question_from(
        &self,
        id: &str,
        answer: OperatorAnswer,
        pr_checker: &dyn PrStateChecker,
        actor: &str,
        provenance: Option<&str>,
        suppress_start: bool,
    ) -> Result<OperatorAnswerOutcome> {
        self.answer_operator_question_with_candidate_flags(id, answer, pr_checker, actor, provenance, suppress_start)
    }

    /// Look up the open operator question that `answer_operator_question*` would
    /// target for `id` (question id or work item id), without mutating state.
    /// Returns `Ok(None)` when `id` is a work item with several open questions
    /// so callers fall through to the write path's typed
    /// [`OperatorQuestionError::Ambiguous`].
    pub fn find_open_operator_question_for_answer(&self, id: &str) -> Result<Option<(OperatorQuestionRecord, Task)>> {
        let conn = self.connect()?;
        let Some(question) = find_open_question(&conn, id)? else {
            return Ok(None);
        };
        let Some(task) = query_task(&conn, &question.work_item_id)?.filter(|t| t.deleted_at.is_none()) else {
            return Ok(None);
        };
        Ok(Some((question, task)))
    }

    /// Withdraw a stale `ci_rerun_on_yes` card (for example when the PR head
    /// moved or the bound check can no longer be resolved), record a timeline
    /// note on its gatekeeper event, and return the blocked item to `in_review`
    /// so CI and the gatekeeper can re-evaluate.
    pub fn retire_stale_owner_ci_rerun_question(
        &self,
        question_id: &str,
        pr_url: &str,
        reason: &str,
        actor: &str,
        provenance: Option<&str>,
    ) -> Result<Option<Vec<String>>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(question) = tx
            .query_row(
                &format!("{OPERATOR_QUESTION_RECORD_SELECT} WHERE id = ?1"),
                [question_id],
                map_question,
            )
            .optional()?
        else {
            return Ok(None);
        };
        if question.status != OperatorQuestionStatus::Open || question.ci_rerun_on_yes.is_none() {
            return Ok(None);
        }
        let now = now_string();
        let changed = tx.execute(
            "UPDATE operator_questions
                SET status = 'withdrawn', withdrawn_reason = 'stale_ci_rerun'
              WHERE id = ?1 AND status = 'open'",
            [question_id],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        tx.execute(
            "UPDATE operator_question_links
                SET status = 'withdrawn',
                    withdrawn_reason = 'stale_ci_rerun',
                    resolved_at = ?2
              WHERE canonical_question_id = ?1 AND status = 'open'",
            params![question_id, now],
        )?;
        if let Some(event_id) = question
            .gatekeeper_event_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let detail = serde_json::json!({
                "scope": "event",
                "body": reason,
                "summary": reason,
                "owner_question_id": question_id,
                "pr_url": pr_url,
                "retired_stale_ci_rerun": true,
            });
            crate::gatekeeper::record_gatekeeper_action_in_tx(
                &tx,
                event_id,
                boss_protocol::GatekeeperActionKind::WriteNotes,
                &question.work_item_id,
                &detail.to_string(),
                &now,
            )?;
        }
        let mut pending = PendingEvents::new();
        let mut touched = vec![question.work_item_id.clone()];
        if let Some(task) = query_task(&tx, &question.work_item_id)?.filter(|t| t.deleted_at.is_none())
            && task.status == TaskStatus::Blocked
            && task.blocked_reason.as_deref() == Some("awaiting_operator_answer")
        {
            let mut exec_id = question.question.execution_id.clone();
            if exec_id.is_empty()
                && let Some(event_id) = question.gatekeeper_event_id.as_deref()
            {
                exec_id = tx
                    .query_row(
                        "SELECT execution_id FROM gatekeeper_events WHERE id = ?1",
                        [event_id],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()?
                    .unwrap_or_default();
            }
            let autostart = crate::gatekeeper_resolution::restored_autostart_after_ci_retry(&tx, &task, &exec_id)?;
            let basis = crate::task_status_audit::compose_basis("operator_question_stale_ci_rerun", provenance);
            crate::task_status_audit::execute(
                &tx,
                &basis,
                actor,
                "UPDATE tasks
                    SET status = 'in_review',
                        blocked_reason = NULL,
                        blocked_detail = NULL,
                        autostart = ?4,
                        last_status_actor = ?3,
                        updated_at = ?2
                  WHERE id = ?1 AND status = 'blocked' AND blocked_reason = 'awaiting_operator_answer'",
                params![task.id, now, actor, autostart],
            )?;
            if let Some(root_id) = crate::gatekeeper_mutations::complete_ci_retry_return_to_review(
                &tx,
                &mut pending,
                &task.id,
                pr_url.to_owned(),
                &basis,
                actor,
                &now,
            )? {
                touched.push(root_id);
            }
        }
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(Some(touched))
    }

    /// [`Self::answer_operator_question_from`] with runtime feature flags for
    /// candidate Raise-Yes task creation, deferred-scope classified routing,
    /// and owner-approved CI re-run execution.
    pub fn answer_operator_question_with_candidate_flags(
        &self,
        id: &str,
        answer: OperatorAnswer,
        pr_checker: &dyn PrStateChecker,
        actor: &str,
        provenance: Option<&str>,
        suppress_start: bool,
    ) -> Result<OperatorAnswerOutcome> {
        self.answer_operator_question_with_flags(
            id,
            answer,
            pr_checker,
            actor,
            provenance,
            AnswerFlags {
                suppress_start,
                post_merge_pr_metadata_followup_completion: true,
            },
        )
    }

    pub fn answer_operator_question_with_flags(
        &self,
        id: &str,
        answer: OperatorAnswer,
        pr_checker: &dyn PrStateChecker,
        actor: &str,
        provenance: Option<&str>,
        flags: AnswerFlags,
    ) -> Result<OperatorAnswerOutcome> {
        let AnswerFlags {
            suppress_start,
            post_merge_pr_metadata_followup_completion,
        } = flags;
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let question = resolve_target_operator_question(&tx, id, None)?;
        let mut question = crate::finding_confirmation::refresh_scope_question_record(&tx, question)?;
        let stored_json: String = tx.query_row(
            "SELECT question_json FROM operator_questions WHERE id = ?1",
            [&question.question.id],
            |row| row.get(0),
        )?;
        let stored: OperatorQuestion =
            serde_json::from_str(&stored_json).context("operator question_json is not valid")?;
        restore_stored_prose(&mut question, &stored);
        // An option named by its label ("Bypass limit") is the same answer as
        // the Yes/No it stands for, so a retry under either spelling is idempotent.
        let answer = question.question.answer_type.canonical_answer(answer);
        let answer = crate::finding_confirmation::canonicalize_confirmation_answer(&question.question, answer);
        let task = query_task(&tx, &question.work_item_id)?
            .filter(|task| task.deleted_at.is_none())
            .ok_or(OperatorQuestionError::NotFound)?;
        if question.status != OperatorQuestionStatus::Open {
            if question.status == OperatorQuestionStatus::Answered && question.answer.as_ref() == Some(&answer) {
                let mut unchanged = task;
                project_for_work_item_updated(&tx, &mut unchanged, "answer_operator_question");
                return Ok(OperatorAnswerOutcome::unchanged(task_to_item(unchanged)));
            }
            return Err(OperatorQuestionError::Conflict {
                state: match question.status {
                    OperatorQuestionStatus::PendingGatekeeper => "pending_gatekeeper",
                    OperatorQuestionStatus::Answered => "answered",
                    OperatorQuestionStatus::Dismissed => "dismissed",
                    _ => "withdrawn",
                }
                .into(),
                answer: question.answer,
            }
            .into());
        }
        let origin_gap = crate::origin_gaps::is_open_gap_question(&tx, &question.question.id)?;
        // A card about saved left-out work sits on an item that is in review or
        // done, and leaves that item where it is.
        let leftover = crate::left_out_work::is_leftover_question(&tx, &question.question.id)?;
        let beside_the_item = origin_gap || leftover;
        let candidate_raise = crate::candidate_review::is_open_raise_question(&tx, &question.question.id)?;
        let plan_correction = crate::project_plans::is_open_correction_question(&tx, &question.question.id)?;
        if !task_accepts_open_question_resolution(&task)
            && !candidate_raise
            && !beside_the_item
            && !crate::project_plans::is_open_plan_escalation_question(&tx, &question.question.id)?
            && !plan_correction
        {
            return Err(OperatorQuestionError::Conflict {
                state: task.status.to_string(),
                answer: None,
            }
            .into());
        }
        question
            .question
            .answer_type
            .check_answer(&answer)
            .map_err(|message| OperatorQuestionError::ValidationFailed { message })?;
        let canonical_proposal_id: String = tx
            .query_row(
                "SELECT proposal_id FROM operator_questions WHERE id = ?1",
                [&question.question.id],
                |row| row.get::<_, Option<String>>(0),
            )?
            .unwrap_or_default();
        // Origin-gap, leftover, plan-escalation, plan-correction, and candidate
        // Raise cards do not belong to the item's worker, so their effects still
        // apply while a live execution owns the item.
        let checks_live_execution = !beside_the_item
            && !crate::project_plans::is_open_plan_escalation_question(&tx, &question.question.id)?
            && !plan_correction
            && !candidate_raise
            && matches!(task.status, TaskStatus::Active | TaskStatus::Todo);
        if checks_live_execution && let Some((execution_id, status)) = asking_non_terminal_execution(&tx, &question)? {
            // Refuse while the asking run (direct or linked) is still finalizing
            // so the card stays open and finalization does not lose the answer.
            return Err(OperatorQuestionError::LiveExecution { execution_id, status }.into());
        }
        let live_execution = if checks_live_execution {
            non_terminal_execution_for_item(&tx, &task.id)?
        } else {
            None
        };
        let preserve_live_execution = live_execution.is_some();
        // Only the owner's choice of a structured item-local disposition acts on
        // the item; non-owner answerers and `resume` options resume as normal,
        // and label wording never affects which branch runs.
        let disposition = match &answer {
            OperatorAnswer::MultipleChoice { value } => {
                crate::operator_disposition::owner_choice_disposition(actor, &question.question, value)
            }
            _ => None,
        };
        if let Some((execution_id, status)) = live_execution.as_ref()
            && answer_mutates_item_beyond_resume(&tx, &question, &canonical_proposal_id, &answer, disposition)?
        {
            // The card belongs to an earlier run; a live execution already owns
            // the item. Refuse rather than mark the card answered and drop
            // park/archive, prerequisite, bound-action, mismatch, or ladder effects.
            return Err(OperatorQuestionError::LiveExecution {
                execution_id: execution_id.clone(),
                status: status.clone(),
            }
            .into());
        }
        let resolved_json = serde_json::to_string(&boss_protocol::OperatorQuestion {
            text: question.question.text.clone(),
            answer_type: question.question.answer_type.clone(),
            explanation: question.question.explanation.clone(),
        })?;
        tx.execute(
            "UPDATE operator_questions SET question_json = ?2 WHERE id = ?1",
            params![question.question.id, resolved_json],
        )?;
        let now = now_string();
        let answered_at = chrono::DateTime::from_timestamp(now.parse::<i64>()?, 0)
            .context("answer timestamp is outside the supported range")?;
        let changed = tx.execute(
            "UPDATE operator_questions SET status = 'answered', answer_json = ?2,
             answered_by = ?4, answered_at = ?3 WHERE id = ?1 AND status = 'open'",
            params![question.question.id, serde_json::to_string(&answer)?, now, actor],
        )?;
        anyhow::ensure!(changed == 1, "question transition lost inside its transaction");
        match &answer {
            OperatorAnswer::MultipleChoice { value } => {
                crate::finding_confirmation::record_answer(&tx, &question.question.id, value, &now)?;
            }
            OperatorAnswer::PerItemChoice { choices } => {
                crate::finding_confirmation::record_per_item_answer(&tx, &question.question.id, choices, &now)?;
            }
            OperatorAnswer::YesNo { .. } => {}
        }
        let mut pending = PendingEvents::new();
        let queued_behind = if candidate_raise || preserve_live_execution {
            None
        } else {
            Some(crate::gatekeeper::snapshot_queued_questions_for_item_in_tx(
                &tx, &task.id,
            )?)
        };
        // A plan-correction decision is about another task than its card's
        // own flow, so it is applied on its own and nothing restarts.
        if let OperatorAnswer::MultipleChoice { value } = &answer
            && let Some(effect) =
                crate::project_plans::answer_correction_in_tx(&tx, &mut pending, &question.question.id, value, &now)?
        {
            if let Some(queued_behind) = queued_behind.as_ref()
                && !queued_behind.is_empty()
            {
                crate::gatekeeper::restore_and_promote_queued_questions_in_tx(
                    &tx,
                    &mut pending,
                    &task.id,
                    queued_behind,
                    &now,
                )?;
            }
            let mut updated = query_task(&tx, &task.id).require("task", &task.id)?;
            project_for_work_item_updated(&tx, &mut updated, "answer_operator_question");
            commit_and_publish(tx, pending, &self.event_bus)?;
            return Ok(OperatorAnswerOutcome::builder()
                .item(task_to_item(updated))
                .touched_work_item_ids(effect.touched)
                .maybe_agent_note(effect.agent_note)
                .build());
        }
        let ctx = crate::question_dedup::ItemAnswerContext::builder()
            .pr_checker(pr_checker)
            .chosen(&answer)
            .maybe_disposition(disposition)
            .answered_at(answered_at)
            .now(&now)
            .actor(actor)
            .maybe_provenance(provenance)
            .suppress_start(suppress_start)
            .is_canonical(true)
            .post_merge_pr_metadata_followup_completion(post_merge_pr_metadata_followup_completion)
            .build();
        let mut effect = if preserve_live_execution {
            // An active/todo item with a non-terminal execution already has a
            // live or queued worker; a plain resume records the stale card
            // without rewriting task status or minting a duplicate execution.
            stage_task_board_change(&mut pending, &tx, &task.id)?;
            crate::question_dedup::ItemAnswerEffect::default()
        } else {
            crate::question_dedup::apply_item_answer_in_tx(
                self,
                &mut pending,
                &tx,
                crate::question_dedup::ItemAnswerTarget {
                    task: &task,
                    question: &question,
                    proposal_id: &canonical_proposal_id,
                },
                &ctx,
            )?
        };
        if !beside_the_item {
            let linked_ctx = crate::question_dedup::ItemAnswerContext::builder()
                .pr_checker(pr_checker)
                .chosen(&answer)
                .maybe_disposition(disposition)
                .maybe_existing_prerequisite_id(effect.prerequisite_work_item_id.as_deref())
                .answered_at(answered_at)
                .now(&now)
                .actor(actor)
                .maybe_provenance(provenance)
                .suppress_start(suppress_start)
                .is_canonical(false)
                .post_merge_pr_metadata_followup_completion(post_merge_pr_metadata_followup_completion)
                .build();
            let linked = crate::question_dedup::apply_answer_to_linked_items_in_tx(
                self,
                &mut pending,
                &tx,
                &question,
                &linked_ctx,
            )?;
            effect.merge(linked);
            if !candidate_raise
                && !preserve_live_execution
                && !item_has_open_operator_question(&tx, &question.work_item_id)?
            {
                crate::conflict_resume::apply_post_answer_resume_in_tx(
                    &mut pending,
                    &tx,
                    crate::conflict_resume::PostAnswerResumeInput::builder()
                        .work_item_id(&question.work_item_id)
                        .question(&question.question)
                        .proposal_id(&canonical_proposal_id)
                        .maybe_disposition(disposition)
                        .pr_checker(pr_checker)
                        .actor(actor)
                        .maybe_provenance(provenance)
                        .now(&now)
                        .suppress_start(ctx.suppress_start || ctx.background_admission)
                        .build(),
                    &mut effect,
                )?;
            }
        }
        if let Some(queued_behind) = queued_behind.as_ref()
            && !beside_the_item
            && disposition != Some(boss_protocol::ChoiceDisposition::Archive)
            && !queued_behind.is_empty()
        {
            crate::gatekeeper::restore_and_promote_queued_questions_in_tx(
                &tx,
                &mut pending,
                &task.id,
                queued_behind,
                &now,
            )?;
        }
        crate::deferred_scope_owner_gate::raise_pending_major_deferrals_after_question_close(
            &tx,
            &mut pending,
            &task.id,
        )?;
        let mut updated = query_task(&tx, &task.id).require("task", &task.id)?;
        project_for_work_item_updated(&tx, &mut updated, "answer_operator_question");
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(OperatorAnswerOutcome::builder()
            .item(task_to_item(updated))
            .minted_execution(effect.minted_execution)
            .maybe_prerequisite_work_item_id(effect.prerequisite_work_item_id)
            .touched_work_item_ids(effect.touched_work_item_ids)
            .maybe_dispatch_work_item_id(effect.dispatch_work_item_id)
            .stopped_execution_ids(effect.stopped_execution_ids)
            .build())
    }
}
