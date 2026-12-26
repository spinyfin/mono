//! The progression branch of `boss propose done` (design 2.4 and 2.5).
//!
//! A progression run ends by declaring how it ended, and the declaration is the
//! run's only disposition:
//!
//! | `done` | disposition | meaning |
//! | --- | --- | --- |
//! | `--outcome delivered` | `progressed` | the run acted, or diagnosed and left the item to the work it created |
//! | `--outcome no-changes-needed` | `no_action` | the run judged the item not stuck in a way any verb addresses; files nothing |
//! | `--outcome blocked --question … --criterion …` | `asked` | the owner was asked one specific question |
//! | (finalization, work resumed) | `withdrawn` | a question was filed then withdrawn; it never reached the owner |
//!
//! There is no PR to resolve (the run holds no checkout), so `delivered` and
//! `no-changes-needed` finish the run without looking for one. A bare `blocked`
//! is refused: a human-needed outcome has to be a specific question. A run that
//! ends without any declaration is `failed` with `error_text = 'no disposition'`.
//!
//! Three refusals are worth naming, because each closes a way for an agent to
//! wave an item through. (The merge-queue CI evidence gate is not one of them: it
//! demands rebased build evidence a checkout-free run cannot produce, so it
//! governs only the runs that push code, and `queue_ci_evidence::attempt_for_execution`
//! leaves a progression run outside it, even on an item with a failing queue check.)
//!
//! - **a bare `blocked`**, since an attention nobody reads is the failure this
//!   project exists to end;
//! - **a question with no `--criterion`**, since the report audits which of the
//!   four numbered reasons each progression question cited;
//! - **`no-changes-needed` on a declared-blocker item** (`deliberate_park`, or a
//!   `worker_failed` produced by `declared_blocked` / `nudge_breaker`): the worker
//!   said it needed something, so the run must act on that (a `redispatch`
//!   carrying the evidence it is stale, a mechanical fix) or ask.

use crate::*;
use boss_protocol::{ProgressionDisposition, RunDoneOutcome, RunDoneProposalPayload, run_done_question_criterion};

/// Why a progression `done` declaration is refused, in words for the agent; `None`
/// when it may be recorded. The caller (`apply_run_done`) stores the refusal as a
/// rejected proposal, which `boss propose done` renders as the command's error.
pub(crate) fn refuse_progression_done(
    conn: &Connection,
    execution: &WorkExecution,
    payload: &RunDoneProposalPayload,
    payload_json: &str,
) -> Result<Option<String>> {
    match payload.outcome {
        RunDoneOutcome::Delivered => Ok(None),
        RunDoneOutcome::WaitingPrerequisites => {
            Ok(Some("only an implementation run can wait for prerequisites".into()))
        }
        RunDoneOutcome::NoChangesNeeded => {
            let Some(task) = query_task(conn, &execution.work_item_id)? else {
                return Ok(None);
            };
            if declared_blocker(conn, &task)? {
                return Ok(Some(
                    "no-changes-needed is refused for an item whose last worker declared a blocker: the worker \
                     said it needed something, so either `redispatch` with a brief addendum quoting the blocker \
                     and the evidence it is stale, fix the mechanical gap with `precursor`, `archive-revision` or \
                     `undepend`, or ask the owner one specific question"
                        .to_owned(),
                ));
            }
            Ok(None)
        }
        RunDoneOutcome::Blocked => {
            if let Some((id, status)) =
                crate::progression_verbs::live_or_pending_execution(conn, &execution.work_item_id)?
            {
                return Ok(Some(format!(
                    "work has resumed ({id}, {status}); a stale progression question cannot park it"
                )));
            }
            if payload.question.is_none() {
                return Ok(Some(
                    "a progression run that needs the owner must ask one specific question; a bare `blocked` is \
                     refused. Re-run `done --outcome blocked` with `--question`, `--answer-type`, `--explanation` \
                     and `--criterion`, or end with `delivered` or `no-changes-needed` if no human is needed"
                        .to_owned(),
                ));
            }
            if run_done_question_criterion(payload_json).is_none() {
                return Ok(Some(
                    "a progression question must cite why it may be asked: add `--criterion 1|2|3|4` (1 the action \
                     is human-only, 2 every direct verb is spent or refused, 3 a decision only the owner can make, \
                     4 the evidence contradicts itself)"
                        .to_owned(),
                ));
            }
            // One open or pending-gatekeeper question per item, and never a second on top of someone else's.
            let other: Option<String> = conn
                .query_row(
                    "SELECT execution_id FROM operator_questions
                     WHERE work_item_id = ?1 AND status IN ('open', 'pending_gatekeeper')
                       AND COALESCE(execution_id, '') <> ?2 LIMIT 1",
                    params![execution.work_item_id, execution.id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            if other.is_some() {
                return Ok(Some(
                    "this item already has an open question to the owner; progression never asks a second one on \
                     top of it"
                        .to_owned(),
                ));
            }
            Ok(None)
        }
    }
}

/// A declared-blocker item (design 2.9): `deliberate_park`, or a `worker_failed`
/// whose producer is `declared_blocked` or `nudge_breaker`. The same definition
/// the brief uses when it renders the worker's own words.
fn declared_blocker(conn: &Connection, task: &Task) -> Result<bool> {
    if task.dispatch_failed_reason.as_deref() == Some("deliberate_park") {
        return Ok(true);
    }
    let open_decision: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM operator_questions WHERE work_item_id = ?1
                       AND status IN ('open', 'pending_gatekeeper'))",
        [&task.id],
        |row| row.get(0),
    )?;
    if !open_decision
        && crate::stopped_work_continuation::enabled(conn)?
        && conn.query_row(
            &format!(
                "SELECT {}",
                crate::stopped_work_continuation::unaddressed_blocked_stop_sql("?1")
            ),
            [&task.id],
            |row| row.get::<_, bool>(0),
        )?
    {
        return Ok(true);
    }
    if task.blocked_reason.as_deref() != Some("worker_failed") {
        return Ok(false);
    }
    let basis = crate::stuck_report::latest_basis(conn, &task.id, "blocked_reason")?;
    Ok(matches!(basis.as_deref(), Some("declared_blocked" | "nudge_breaker")))
}

/// Record the disposition a `done` outcome earns, in the transaction that stamps
/// the declaration, so the two can never disagree. A re-declaration overwrites.
pub(crate) fn record_disposition(conn: &Connection, execution_id: &str, outcome: RunDoneOutcome) -> Result<()> {
    conn.execute(
        "UPDATE work_executions SET progression_disposition = ?2 WHERE id = ?1",
        params![execution_id, ProgressionDisposition::for_outcome(outcome).as_str()],
    )?;
    Ok(())
}

/// Park the item on the question the run asked: `blocked: awaiting_operator_answer`
/// with the question text as its detail. The question supersedes the halt the
/// item was stuck in, so a `deliberate_park` / `nudge_breaker` attention is
/// resolved and any dispatch-failure stamp is cleared; the question is the one
/// hold, and the owner's answer restarts the item.
fn park_item_on_question(conn: &Connection, execution: &WorkExecution) -> Result<bool> {
    if crate::progression_verbs::live_or_pending_execution(conn, &execution.work_item_id)?.is_some() {
        conn.execute(
            "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'work_resumed'
             WHERE execution_id = ?1 AND status IN ('open', 'pending_gatekeeper')",
            [&execution.id],
        )?;
        crate::gatekeeper::supersede_active_events_for_execution_in_tx(conn, &execution.id, &now_string())?;
        conn.execute(
            "UPDATE operator_question_links SET status = 'withdrawn', withdrawn_reason = 'work_resumed'
             WHERE execution_id = ?1 AND status = 'open'",
            [&execution.id],
        )?;
        return Ok(true);
    }
    let question_row: Option<(String, String)> = match conn
        .query_row(
            "SELECT json_extract(question_json, '$.text'), status FROM operator_questions
             WHERE execution_id = ?1 AND status IN ('open', 'pending_gatekeeper')
             ORDER BY created_at DESC, id DESC LIMIT 1",
            [&execution.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
    {
        Some(pair) => Some(pair),
        None => crate::question_dedup::open_linked_question_text_for_execution(conn, &execution.id)?
            .map(|text| (text, "open".to_owned())),
    };
    let Some((question, status)) = question_row else {
        // Superseded or withdrawn: there is nothing for the item to wait on.
        return Ok(true);
    };
    let blocked_reason = if status == "pending_gatekeeper" {
        boss_protocol::BLOCKED_REASON_AWAITING_GATEKEEPER
    } else {
        "awaiting_operator_answer"
    };
    crate::prerequisite_decisions::capture_prior(conn, execution)?;
    park_awaiting_reason(
        conn,
        &execution.work_item_id,
        &question,
        blocked_reason,
        "progression_question",
    )?;
    Ok(false)
}

enum DeclaredSplitOutcome {
    Applied,
    Question,
    AttentionFiled,
}

/// Apply a declared over-limit split from the applied `run_done` payload
/// before the run tries to park on a question that was never stored.
fn auto_apply_declared_over_limit_split(
    pending: &mut PendingEvents,
    tx: &mut rusqlite::Transaction<'_>,
    execution: &WorkExecution,
    execution_id: &str,
    attentions: &mut Vec<(boss_protocol::Attention, boss_protocol::AttentionGroup)>,
) -> Result<DeclaredSplitOutcome> {
    let declaration: Option<(String, String)> = tx
        .query_row(
            "SELECT id, payload_json FROM worker_proposals
             WHERE execution_id = ?1 AND kind = 'run_done' AND state = 'applied'
             ORDER BY created_at DESC, id DESC LIMIT 1",
            [execution_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((proposal_id, payload_json)) = declaration else {
        return Ok(DeclaredSplitOutcome::Question);
    };
    let payload: RunDoneProposalPayload = match serde_json::from_str(&payload_json) {
        Ok(payload) => payload,
        Err(_) => return Ok(DeclaredSplitOutcome::Question),
    };
    let Some(question) = payload.question.as_ref() else {
        return Ok(DeclaredSplitOutcome::Question);
    };
    if question.answer_type.over_limit_split().is_none() {
        return Ok(DeclaredSplitOutcome::Question);
    }
    let Some(task) = query_task(tx, &execution.work_item_id)? else {
        return Ok(DeclaredSplitOutcome::Question);
    };
    let now = now_string();
    if crate::prerequisite_question::try_auto_apply_over_limit_split(pending, tx, &task, execution_id, question, &now)?
        .is_some()
    {
        return Ok(DeclaredSplitOutcome::Applied);
    }
    // Retain a failed split as an answerable question instead of treating the
    // missing question row as a withdrawn declaration.
    if let crate::pr_flow::QuestionInsertOutcome::Opened(_) =
        crate::pr_flow::insert_question_with_liveness(tx, execution_id, &proposal_id, question, None, None, attentions)?
    {
        return Ok(DeclaredSplitOutcome::Question);
    }
    attentions.push(crate::attentions::worker_questions::create_in_tx(
        tx,
        &task,
        execution_id,
        question,
    )?);
    Ok(DeclaredSplitOutcome::AttentionFiled)
}

/// Move `item_id` to `blocked: awaiting_operator_answer` with `question` as its
/// detail, superseding the halt it was stuck in: a dispatch-failure stamp is
/// cleared and a `deliberate_park` attention is resolved, because the question
/// is the one hold. Shared by the question a progression run asks and the one
/// the engine files when the escalation ladder runs out
/// (`progression_ladder`), so both park an item the same way. `basis` is the
/// ledger basis recorded on the write.
pub(crate) fn park_awaiting_answer(conn: &Connection, item_id: &str, question: &str, basis: &str) -> Result<()> {
    park_awaiting_reason(conn, item_id, question, "awaiting_operator_answer", basis)
}

fn park_awaiting_reason(
    conn: &Connection,
    item_id: &str,
    question: &str,
    blocked_reason: &str,
    basis: &str,
) -> Result<()> {
    crate::task_status_audit::execute(
        conn,
        basis,
        boss_protocol::LAST_STATUS_ACTOR_PROGRESSION,
        "UPDATE tasks
         SET status = 'blocked', blocked_reason = ?5, blocked_detail = ?2,
             blocked_attempt_id = NULL, autostart = 0,
             dispatch_failed_reason = NULL, dispatch_failed_error = NULL, dispatch_failed_at = NULL,
             last_status_actor = ?4, updated_at = ?3
         WHERE id = ?1 AND deleted_at IS NULL AND status NOT IN ('done', 'archived')",
        params![
            item_id,
            question,
            now_string(),
            boss_protocol::LAST_STATUS_ACTOR_PROGRESSION,
            blocked_reason,
        ],
    )?;
    crate::dispatch_admission::resolve_deliberate_park_attention(conn, item_id)?;
    Ok(())
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// The disposition a progression execution recorded when it declared `done`,
    /// or `None` when it has not (or is not a progression run).
    pub fn progression_disposition(&self, execution_id: &str) -> Result<Option<ProgressionDisposition>> {
        let conn = self.connect()?;
        let raw: Option<String> = conn
            .query_row(
                "SELECT progression_disposition FROM work_executions WHERE id = ?1",
                [execution_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        raw.map(|value| value.parse::<ProgressionDisposition>().map_err(anyhow::Error::msg))
            .transpose()
    }

    /// Finish a progression run that declared `done`: when it asked, park the item
    /// on the question, then complete the execution and its run. One transaction,
    /// so an `asked` run is never completed with the item left unparked. Never
    /// touches a PR, a lease or a checkout (the run holds none). Idempotent:
    /// `Ok(None)` when the execution is already terminal. An execution with no
    /// recorded disposition is an error; the caller fails it as `no disposition`
    /// instead.
    pub fn finish_progression_declared(&self, execution_id: &str) -> Result<Option<ProgressionCompletion>> {
        self.finish_progression_or_timeout(execution_id, None)
    }

    /// Resolve the current declaration or fail the deadline under one write lock.
    pub fn finish_progression_at_deadline(
        &self,
        execution_id: &str,
        reason: &str,
    ) -> Result<Option<ProgressionCompletion>> {
        self.finish_progression_or_timeout(execution_id, Some(reason))
    }

    fn finish_progression_or_timeout(
        &self,
        execution_id: &str,
        timeout_reason: Option<&str>,
    ) -> Result<Option<ProgressionCompletion>> {
        let mut conn = self.connect()?;
        let mut tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let execution = query_execution(&tx, execution_id).require("execution", execution_id)?;
        if execution.status.is_terminal() {
            return Ok(None);
        }
        anyhow::ensure!(
            execution.kind == ExecutionKind::Progression,
            "execution {execution_id} is a `{}` run, not a progression run",
            execution.kind
        );
        let disposition: Option<String> = tx.query_row(
            "SELECT progression_disposition FROM work_executions WHERE id = ?1",
            [execution_id],
            |row| row.get(0),
        )?;
        if disposition.is_none()
            && let Some(reason) = timeout_reason
        {
            let updated = crate::progression_candidates::fail_progression_in_transaction(&tx, execution_id, reason)?;
            let mut pending = PendingEvents::new();
            stage_execution_terminal(&mut pending, &tx, execution_id, &updated.work_item_id)?;
            commit_and_publish(tx, pending, self.event_bus())?;
            return Ok(Some(ProgressionCompletion {
                execution: updated,
                attentions: Vec::new(),
            }));
        }
        let disposition = disposition
            .context("progression run has no recorded disposition")?
            .parse::<ProgressionDisposition>()
            .map_err(anyhow::Error::msg)?;
        let mut pending = PendingEvents::new();
        let mut attentions = Vec::new();
        if disposition == ProgressionDisposition::Asked {
            let auto_applied =
                auto_apply_declared_over_limit_split(&mut pending, &mut tx, &execution, execution_id, &mut attentions)?;
            if matches!(auto_applied, DeclaredSplitOutcome::Applied) {
                tx.execute(
                    "UPDATE work_executions SET progression_disposition = ?2 WHERE id = ?1",
                    params![execution_id, ProgressionDisposition::Progressed.as_str()],
                )?;
            } else if matches!(auto_applied, DeclaredSplitOutcome::Question) && park_item_on_question(&tx, &execution)?
            {
                tx.execute(
                    "UPDATE work_executions SET progression_disposition = ?2 WHERE id = ?1",
                    params![execution_id, ProgressionDisposition::Withdrawn.as_str()],
                )?;
            }
            stage_task_board_change(&mut pending, &tx, &execution.work_item_id)?;
        }
        let summary: Option<String> = tx
            .query_row(
                "SELECT json_extract(payload_json, '$.summary') FROM worker_proposals
                 WHERE execution_id = ?1 AND kind = 'run_done' AND state = 'applied'
                 ORDER BY created_at DESC, id DESC LIMIT 1",
                [execution_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let now = now_string();
        tx.execute(
            "UPDATE work_runs
             SET status = 'completed',
                 result_summary = COALESCE(?2, result_summary),
                 finished_at = COALESCE(finished_at, ?3)
             WHERE execution_id = ?1 AND finished_at IS NULL",
            params![execution_id, summary, now],
        )?;
        let completion_source = if timeout_reason.is_some() {
            boss_protocol::execution_completion_source::PROGRESSION_DEADLINE
        } else {
            boss_protocol::execution_completion_source::PROPOSAL
        };
        tx.execute(
            "UPDATE work_executions
             SET status = 'completed',
                 finished_at = ?2,
                 completion_source = COALESCE(?3, completion_source)
             WHERE id = ?1",
            params![execution_id, now, completion_source],
        )?;
        let updated = query_execution(&tx, execution_id).require("execution", execution_id)?;
        stage_execution_terminal(&mut pending, &tx, execution_id, &updated.work_item_id)?;
        if disposition == ProgressionDisposition::Asked {
            // Completion may race the interval between filing and parking the
            // question. Recheck after the asking run is terminal, so a released
            // dependent can receive its continuation immediately.
            maybe_engine_unblock_dependent(&mut pending, &tx, &updated.work_item_id, &now)?;
        }
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(Some(ProgressionCompletion {
            execution: updated,
            attentions,
        }))
    }
}
