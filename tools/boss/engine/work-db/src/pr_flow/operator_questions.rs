//! Operator-question storage: the `operator_questions` table migrations,
//! question insertion/withdrawal, and the `WorkDb` read/answer APIs.

use super::*;
use crate::prerequisite_question::RestartOptions;
use boss_protocol::{
    OperatorAnswer, OperatorQuestion, OperatorQuestionError, OperatorQuestionRecord, OperatorQuestionStatus,
    OperatorQuestionView,
};

#[path = "../question_dismissal.rs"]
pub(crate) mod question_dismissal;
#[path = "../question_restart.rs"]
pub(crate) mod question_restart;

/// Runtime feature flags and options that shape how an operator answer is
/// applied, grouped so the answer entry point stays under clippy's
/// `too_many_arguments` threshold.
#[derive(Debug, Clone, Copy, bon::Builder)]
#[builder(on(String, into))]
pub struct AnswerFlags {
    #[builder(default)]
    pub instruction_author: crate::design_instructions::InstructionAuthor,
    pub suppress_start: bool,
    pub candidate_decisions: bool,
    pub classified_routing: bool,
    pub owner_approved_ci_rerun: bool,
    pub post_merge_pr_metadata_followup_completion: bool,
}

pub(crate) const OPERATOR_QUESTION_STUCK_CLASSIFICATION_MIGRATION_ID: &str =
    "20261029_1807_operator_question_stuck_classification";

/// Records which stuck state a question was filed in, so the stuck report can
/// count questions by kind long after the item has moved on. Rows filed before
/// this column existed read as `unknown_legacy`.
pub(crate) fn migrate_operator_question_stuck_classification(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "operator_questions", "stuck_classification")? {
        conn.execute_batch(
            "ALTER TABLE operator_questions ADD COLUMN stuck_classification TEXT NOT NULL DEFAULT 'unknown_legacy'",
        )?;
    }
    Ok(())
}

// Durable questions attached to blocked completion declarations.
pub(crate) fn migrate_operator_questions(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS operator_questions (
            id TEXT PRIMARY KEY,
            work_item_id TEXT NOT NULL,
            execution_id TEXT NOT NULL,
            proposal_id TEXT NOT NULL,
            question_json TEXT NOT NULL,
            status TEXT NOT NULL CHECK (status IN ('open', 'answered', 'withdrawn')),
            answer_json TEXT,
            answered_by TEXT,
            answered_at TEXT,
            withdrawn_reason TEXT,
            created_at TEXT NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS operator_questions_one_open_per_item
            ON operator_questions(work_item_id) WHERE status = 'open';
        CREATE INDEX IF NOT EXISTS operator_questions_by_item
            ON operator_questions(work_item_id, created_at);
        DROP VIEW IF EXISTS open_operator_questions;
        CREATE VIEW open_operator_questions AS
            SELECT work_item_id, json_patch(question_json,
                json_object('id', id, 'asked_at', created_at, 'execution_id', execution_id,
                    'run_summary', (SELECT json_extract(payload_json, '$.summary') FROM worker_proposals
                        WHERE worker_proposals.id = operator_questions.proposal_id))) AS view_json
            FROM operator_questions WHERE status = 'open';
        CREATE TRIGGER IF NOT EXISTS operator_questions_task_override
        AFTER UPDATE OF status, blocked_reason, deleted_at ON tasks
        WHEN NEW.deleted_at IS NOT OLD.deleted_at
          OR NEW.status IS NOT OLD.status
          OR NEW.blocked_reason IS NOT OLD.blocked_reason
        BEGIN
            UPDATE operator_questions
            SET status = 'withdrawn', withdrawn_reason = CASE
                WHEN NEW.deleted_at IS NOT NULL THEN 'task_deleted'
                WHEN NEW.status != 'blocked' THEN 'status_edited'
                ELSE 'reason_edited' END
            WHERE work_item_id = NEW.id AND status = 'open'
              AND (NEW.deleted_at IS NOT NULL
                OR (NEW.status IS NOT OLD.status AND NEW.status != 'blocked')
                OR (NEW.blocked_reason IS NOT OLD.blocked_reason
                    AND NEW.blocked_reason IS NOT 'awaiting_operator_answer'));
        END;",
    )?;
    Ok(())
}

/// Priority order for open operator questions on one work item: worker cards
/// first, then candidate Raise cards, then origin-gap decisions. Shared
/// between `open_operator_questions` (as indexed point lookups, avoiding a
/// temp B-tree sort on board reads) and task-id lookups
/// (`select_open_question_by_item_order_sql`).
pub(crate) const OPEN_QUESTION_KIND_PRIORITY: &[&str] = &["worker", "candidate_review", "origin_gap"];

/// `WHERE` predicate for `open_operator_questions` derived from
/// [`OPEN_QUESTION_KIND_PRIORITY`] using indexed `COALESCE` point lookups so
/// board lane reads never sort in SQLite.
pub(crate) fn open_operator_questions_priority_filter_sql() -> String {
    let lookups: Vec<String> = OPEN_QUESTION_KIND_PRIORITY
        .iter()
        .map(|kind| {
            format!(
                "(SELECT id FROM operator_questions \
                  WHERE work_item_id = oq.work_item_id AND status = 'open' \
                    AND question_kind = '{kind}')"
            )
        })
        .collect();
    format!("oq.id = COALESCE({})", lookups.join(", "))
}

/// Newest open question ordered by [`OPEN_QUESTION_KIND_PRIORITY`] (worker,
/// then candidate Raise, then origin gap), then history.
pub(crate) fn select_open_question_by_item_order_sql() -> String {
    let whens: String = OPEN_QUESTION_KIND_PRIORITY
        .iter()
        .enumerate()
        .map(|(rank, kind)| format!("WHEN '{kind}' THEN {rank} "))
        .collect();
    let fallback = OPEN_QUESTION_KIND_PRIORITY.len();
    format!(
        "(status = 'open') DESC, CASE COALESCE(question_kind, 'worker') {whens}ELSE {fallback} END ASC, created_at DESC, id DESC"
    )
}

pub(crate) fn withdraw_questions(conn: &Connection, work_item_id: &str, reason: &str) -> Result<()> {
    conn.execute(
        &format!(
            "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = ?2
             WHERE work_item_id = ?1 AND status IN ('open', 'pending_gatekeeper')
               AND {worker}",
            worker = crate::review_retry::WORKER_QUESTION_PREDICATE_SQL
        ),
        params![work_item_id, reason],
    )?;
    crate::question_dedup::withdraw_links(conn, work_item_id, reason)?;
    Ok(())
}

#[doc(hidden)]
pub use test_support::insert_question;

/// Whether this work item can park on a question or an auto-applied split.
///
/// Active and Todo can. A task already blocked awaiting an operator answer
/// or the gatekeeper can too: the engine may re-raise a replacement
/// question while the task is still waiting on the human or on an in-flight
/// evaluation. A progression run is sent to an item that is already stuck,
/// so any non-terminal open item can park on its question; `progression_done`
/// moves the item when the run ends. Terminal rows, deleted rows, and domain
/// holds (`ci_failure`, `merge_conflict`, …) stay as they are.
pub(crate) fn question_parkable(task: &Task, execution_kind: ExecutionKind) -> bool {
    if task.deleted_at.is_some() {
        return false;
    }
    let progression_ask = execution_kind == ExecutionKind::Progression && !task.status.is_terminal();
    progression_ask
        || matches!(task.status, TaskStatus::Active | TaskStatus::Todo)
        || (task.status == TaskStatus::Blocked
            && matches!(
                task.blocked_reason.as_deref(),
                Some("awaiting_operator_answer" | boss_protocol::BLOCKED_REASON_AWAITING_GATEKEEPER)
            ))
}

/// Outcome of [`insert_question_with_liveness`].
pub(crate) enum QuestionInsertOutcome {
    /// A new open `operator_questions` row was inserted with this id.
    Opened(String),
    /// The item was linked to an existing open canonical question with this id.
    Linked(String),
    /// The item could not park on the question.
    NotParkable,
}

/// Persist the pre-transaction observation, rechecking durable eligibility, and
/// append any fallback attentions created while clearing a lingering
/// `pending_gatekeeper` row to `preserved_attentions` for post-commit
/// `AttentionCreated` publication.
///
/// Returns [`QuestionInsertOutcome::Opened`] with the inserted question id when
/// a new open row was created, [`QuestionInsertOutcome::Linked`] with the
/// canonical question id when `dedup_payload` is supplied and a matching open
/// question already exists on the same PR or parent chain, or
/// [`QuestionInsertOutcome::NotParkable`] when the task could not park on it.
pub(crate) fn insert_question_with_liveness(
    conn: &Connection,
    execution_id: &str,
    proposal_id: &str,
    question: &OperatorQuestion,
    worker: Option<&crate::stuck_report::QuestionWorkerObservation>,
    dedup_payload: Option<&serde_json::Value>,
    preserved_attentions: &mut Vec<(boss_protocol::Attention, boss_protocol::AttentionGroup)>,
) -> Result<QuestionInsertOutcome> {
    question
        .answer_type
        .validate_for_creation()
        .map_err(anyhow::Error::msg)?;
    let execution = query_execution(conn, execution_id).require("execution", execution_id)?;
    // Every work-item kind that can run a worker gets a question row: a
    // chore or followup that stops on a human decision is waiting on that
    // decision exactly like a task is, and the kanban card is the only
    // surface where this decision can be answered. The row is `open` only when
    // the item can actually park on it (see `record_worker_failure_or_question`).
    let Some(task) = query_task(conn, &execution.work_item_id)? else {
        return Ok(QuestionInsertOutcome::NotParkable);
    };
    // Open only when the item can actually park on the question. Shared with
    // over-limit auto-split so a helper execution cannot wipe a domain hold.
    let parkable = question_parkable(&task, execution.kind);
    if let Some(payload) = dedup_payload
        && let Some(linked) = crate::question_dedup::try_link_to_canonical_question(
            conn,
            None,
            &task,
            parkable,
            (execution_id, proposal_id),
            question,
            payload,
        )?
    {
        preserved_attentions.extend(linked.preserved_attentions);
        return Ok(QuestionInsertOutcome::Linked(linked.canonical_id));
    }
    let question_id = next_id("oq");
    let preserved = crate::gatekeeper::insert_question_row(
        conn,
        &task,
        (execution_id, proposal_id, &question_id),
        question,
        worker,
        (if parkable { "open" } else { "withdrawn" }, None),
    )?;
    preserved_attentions.extend(preserved);
    Ok(if parkable {
        QuestionInsertOutcome::Opened(question_id)
    } else {
        QuestionInsertOutcome::NotParkable
    })
}

pub(crate) use crate::mappers::{OPERATOR_QUESTION_RECORD_SELECT, map_question};

fn select_operator_question_for_answer(conn: &Connection, id: &str) -> Result<Option<OperatorQuestionRecord>> {
    let order = select_open_question_by_item_order_sql();
    let direct = conn
        .query_row(
            &format!(
                "{OPERATOR_QUESTION_RECORD_SELECT} WHERE id = ?1 OR work_item_id = ?1
                 ORDER BY {order} LIMIT 1"
            ),
            [id],
            map_question,
        )
        .optional()?;
    match direct {
        Some(q) if q.status == OperatorQuestionStatus::Open => Ok(Some(q)),
        other => {
            if let Some(canonical_id) = crate::question_dedup::open_canonical_question_id_for_item(conn, id)? {
                Ok(conn
                    .query_row(
                        &format!("{OPERATOR_QUESTION_RECORD_SELECT} WHERE id = ?1"),
                        [&canonical_id],
                        map_question,
                    )
                    .optional()?)
            } else {
                Ok(other)
            }
        }
    }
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
        self.answer_operator_question_with_candidate_flags(
            id,
            answer,
            pr_checker,
            actor,
            provenance,
            suppress_start,
            true,
            true,
        )
    }

    /// Look up the open operator question that `answer_operator_question*` would
    /// target for `id` (question id or work item id), without mutating state.
    pub fn find_open_operator_question_for_answer(&self, id: &str) -> Result<Option<(OperatorQuestionRecord, Task)>> {
        let conn = self.connect()?;
        let Some(question) =
            select_operator_question_for_answer(&conn, id)?.filter(|q| q.status == OperatorQuestionStatus::Open)
        else {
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
    #[allow(clippy::too_many_arguments)]
    pub fn answer_operator_question_with_candidate_flags(
        &self,
        id: &str,
        answer: OperatorAnswer,
        pr_checker: &dyn PrStateChecker,
        actor: &str,
        provenance: Option<&str>,
        suppress_start: bool,
        candidate_decisions: bool,
        classified_routing: bool,
    ) -> Result<OperatorAnswerOutcome> {
        self.answer_operator_question_with_flags(
            id,
            answer,
            pr_checker,
            actor,
            provenance,
            AnswerFlags::builder()
                .suppress_start(suppress_start)
                .candidate_decisions(candidate_decisions)
                .classified_routing(classified_routing)
                .owner_approved_ci_rerun(true)
                .post_merge_pr_metadata_followup_completion(true)
                .build(),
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
            instruction_author,
            suppress_start,
            candidate_decisions,
            classified_routing,
            owner_approved_ci_rerun,
            post_merge_pr_metadata_followup_completion,
        } = flags;
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let question = select_operator_question_for_answer(&tx, id)?.ok_or(OperatorQuestionError::NotFound)?;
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
        if (task.status != TaskStatus::Blocked || task.blocked_reason.as_deref() != Some("awaiting_operator_answer"))
            && !crate::candidate_review::is_open_raise_question(&tx, &question.question.id)?
            && !origin_gap
            && !crate::project_plans::is_open_plan_escalation_question(&tx, &question.question.id)?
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
        let resolved_json = serde_json::to_string(&OperatorQuestion {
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
        crate::design_instructions::capture_answer(&tx, &question.question.id, instruction_author)?;
        match &answer {
            OperatorAnswer::MultipleChoice { value } => {
                crate::finding_confirmation::record_answer(&tx, &question.question.id, value, &now)?;
            }
            OperatorAnswer::PerItemChoice { choices } => {
                crate::finding_confirmation::record_per_item_answer(&tx, &question.question.id, choices, &now)?;
            }
            OperatorAnswer::YesNo { .. } => {}
        }
        let canonical_proposal_id: String = tx
            .query_row(
                "SELECT proposal_id FROM operator_questions WHERE id = ?1",
                [&question.question.id],
                |row| row.get::<_, Option<String>>(0),
            )?
            .unwrap_or_default();
        let mut pending = PendingEvents::new();
        let queued_behind = crate::gatekeeper::snapshot_queued_questions_for_item_in_tx(&tx, &task.id)?;
        // Only the owner's choice of a structured item-local disposition acts on
        // the item; non-owner answerers and `resume` options resume as normal,
        // and label wording never affects which branch runs.
        let disposition = match &answer {
            OperatorAnswer::MultipleChoice { value } => {
                crate::operator_disposition::owner_choice_disposition(actor, &question.question, value)
            }
            _ => None,
        };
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
            .candidate_decisions(candidate_decisions)
            .classified_routing(classified_routing)
            .owner_approved_ci_rerun(owner_approved_ci_rerun)
            .post_merge_pr_metadata_followup_completion(post_merge_pr_metadata_followup_completion)
            .build();
        let mut effect = crate::question_dedup::apply_item_answer_in_tx(
            self,
            &mut pending,
            &tx,
            crate::question_dedup::ItemAnswerTarget {
                task: &task,
                question: &question,
                proposal_id: &canonical_proposal_id,
            },
            &ctx,
        )?;
        if !origin_gap {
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
        if !origin_gap && disposition != Some(boss_protocol::ChoiceDisposition::Archive) && !queued_behind.is_empty() {
            crate::gatekeeper::restore_and_promote_queued_questions_in_tx(
                &tx,
                &mut pending,
                &task.id,
                &queued_behind,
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

pub use crate::operator_answer_outcome::OperatorAnswerOutcome;
pub(crate) use crate::proposals::{
    authorization_block, choice_block, declined_block, file_count_bypass_authorization_block,
};

#[doc(hidden)]
mod test_support {
    use super::*;

    /// Insert a question without host observations in storage-only tests.
    #[doc(hidden)]
    pub fn insert_question(
        conn: &Connection,
        execution_id: &str,
        proposal_id: &str,
        question: &OperatorQuestion,
    ) -> Result<()> {
        let mut ignored = Vec::new();
        let _ = insert_question_with_liveness(
            conn,
            execution_id,
            proposal_id,
            question,
            None,
            Some(&crate::question_dedup::proposal_payload(conn, proposal_id)?),
            &mut ignored,
        )?;
        Ok(())
    }
}
