//! Decisions for a worker that explicitly could not finish.
//!
//! Applies to any autostart or active row, including manually started work,
//! revisions and policy stops. Human-driven rows are never touched.
use super::*;
use crate::gatekeeper::{GatekeeperIngressOutcome, GatekeeperTxSinks, task_description_sha256};
use crate::gatekeeper_guard::{ACTOR, refuse};
use crate::prerequisite_question::RestartOptions;
use boss_protocol::{
    ChoiceDisposition, DECLARED_INCOMPLETE_DETAIL_PREFIX, DECLARED_INCOMPLETE_QUESTION_ID_PREFIX,
    GatekeeperDisposition, GatekeeperRefusal as Refusal, OperatorAnswerType, OperatorQuestion, OperatorQuestionView,
};

pub const DECLARED_INCOMPLETE_DECISIONS_FLAG: &str = "declared_incomplete_decisions";

/// Metadata key mirroring the `forwarded_card_decision` feature flag.
pub const FORWARDED_CARD_DECISION_FLAG: &str = "forwarded_card_decision";

/// Engine-authored headline for a bare declared-incomplete stop card.
pub const GENERIC_STOP_HEADLINE: &str = "The worker could not finish. What should happen next?";

const GENERIC_STOP_RECOMMENDATION: &str = "Review the worker's explanation before choosing";
const GENERIC_STOP_FORWARD_REFUSAL: &str = "Do not forward the generic worker-stop card. Rewrite --question and --explanation to the real decision, your recommendation, and what each existing button will do. If a more specific question is already open, resolve with --outcome answer (no --answer).";
const EXISTING_QUESTION_FORWARD_REFUSAL: &str = "This item already has a more specific open question. Do not forward a second generic stop card beside it. Resolve with --outcome answer (no --answer) to leave that question.";

/// Missing metadata keeps the requirement on (default-on kill switch).
pub(crate) fn forward_requires_decision(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [FORWARDED_CARD_DECISION_FLAG],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

/// True when a forwarded headline is still the generic "what next" stop card.
pub(crate) fn is_generic_stop_headline(text: &str) -> bool {
    let text = text.trim().to_lowercase();
    text == GENERIC_STOP_HEADLINE.to_lowercase()
        || text.ends_with("what next?")
        || text.ends_with("what should happen next?")
        || (text.contains("could not finish") && text.contains("what should happen next"))
}

/// Reason to refuse a forwarded stop card that does not state a real decision.
pub(crate) fn generic_stop_rewrite_reason(text: &str, explanation: &str) -> Option<&'static str> {
    if is_generic_stop_headline(text) || explanation.contains(GENERIC_STOP_RECOMMENDATION) {
        Some(GENERIC_STOP_FORWARD_REFUSAL)
    } else {
        None
    }
}

/// Another already-open owner question on the same item, excluding `pending_id`.
pub(crate) fn other_visible_question_id(
    conn: &Connection,
    work_item_id: &str,
    pending_id: &str,
) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT id FROM operator_questions
             WHERE work_item_id = ?1 AND id != ?2 AND status = 'open'
               AND COALESCE(question_kind, 'worker') NOT IN ('candidate_review', 'origin_gap')
             ORDER BY created_at ASC, id ASC LIMIT 1",
            params![work_item_id, pending_id],
            |row| row.get(0),
        )
        .optional()?)
}

pub(crate) fn existing_question_forward_refusal() -> &'static str {
    EXISTING_QUESTION_FORWARD_REFUSAL
}

fn validate_forward_rewrite(
    text: &str,
    explanation: &str,
    answer_type: &OperatorAnswerType,
) -> std::result::Result<(), String> {
    boss_protocol::validate_gatekeeper_card_prose(text, explanation)?;
    let submitted = OperatorQuestion {
        text: text.to_owned(),
        explanation: explanation.to_owned(),
        answer_type: answer_type.clone(),
    };
    if let Some((_, message)) = boss_protocol::question_internal_id_error(&submitted) {
        return Err(message);
    }
    Ok(())
}

/// Rewrite a forwarded stop card, or restore the stored decision when the
/// kill switch is off. Per-item scope cards stay as built.
pub(crate) fn apply_forward_text(
    conn: &Connection,
    work_item_id: &str,
    question: &OperatorQuestionView,
    submitted_text: String,
    submitted_explanation: String,
    assessment: &str,
) -> Result<(String, String, bool)> {
    let declared_incomplete = is_decision(question);
    let require_decision = declared_incomplete && forward_requires_decision(conn)?;
    let immutable = crate::finding_confirmation::is_per_item_scope_decision(&question.answer_type)
        || (declared_incomplete && !require_decision);
    let rewrites_enabled = crate::forwarded_question::rewrites_enabled(conn)?;
    if (immutable || declared_incomplete) && rewrites_enabled {
        validate_forward_rewrite(&submitted_text, &submitted_explanation, &question.answer_type)
            .map_err(|e| refuse(Refusal::InvalidResolution, e))?;
    }
    if immutable {
        let mut explanation = question.explanation.clone();
        if declared_incomplete {
            explanation = with_assessment(&explanation, assessment);
        }
        return Ok((question.text.clone(), explanation, true));
    }
    if declared_incomplete {
        if let Some(reason) = generic_stop_rewrite_reason(&submitted_text, &submitted_explanation) {
            return Err(refuse(Refusal::InvalidResolution, reason));
        }
        if other_visible_question_id(conn, work_item_id, &question.id)?.is_some() {
            return Err(refuse(Refusal::InvalidResolution, existing_question_forward_refusal()));
        }
    }
    Ok((submitted_text, submitted_explanation, false))
}

/// True when `--outcome answer` without `--answer` should drop the generic
/// pending stop card and leave the item's already-open question.
pub(crate) fn points_to_existing_question(conn: &Connection, event: &boss_protocol::GatekeeperEvent) -> Result<bool> {
    let Some(id) = event.operator_question_id.as_deref() else {
        return Ok(false);
    };
    if !id.starts_with(DECLARED_INCOMPLETE_QUESTION_ID_PREFIX) || !forward_requires_decision(conn)? {
        return Ok(false);
    }
    Ok(other_visible_question_id(conn, &event.work_item_id, id)?.is_some())
}

pub(crate) fn restore_awaiting_answer(tx: &rusqlite::Transaction<'_>, work_item_id: &str, now: &str) -> Result<()> {
    crate::task_status_audit::execute(
        tx,
        "declared_incomplete_existing_question",
        ACTOR,
        "UPDATE tasks SET blocked_reason = 'awaiting_operator_answer', blocked_detail = NULL,
         last_status_actor = ?2, updated_at = ?3
         WHERE id = ?1 AND blocked_reason = 'awaiting_gatekeeper'",
        params![work_item_id, ACTOR, now],
    )?;
    Ok(())
}

impl WorkDb {
    /// Whether forwarding a stopped worker requires a decision rewrite.
    pub fn forwarded_card_decision_enabled(&self) -> Result<bool> {
        let conn = self.connect()?;
        forward_requires_decision(&conn)
    }

    /// Mirror `forwarded_card_decision` into the transactional read model.
    pub fn set_forwarded_card_decision(&self, enabled: bool) -> Result<()> {
        self.connect()?.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![FORWARDED_CARD_DECISION_FLAG, enabled.to_string()],
        )?;
        Ok(())
    }
}

/// Replace only the recommendation; retain the worker evidence verbatim.
pub(crate) fn with_assessment(explanation: &str, assessment: &str) -> String {
    let Some((context, rest)) = explanation.split_once("\nRecommendation:\n") else {
        return explanation.to_owned();
    };
    let Some((_, details)) = rest.split_once("\nDetails:\n") else {
        return explanation.to_owned();
    };
    format!("{context}\nRecommendation:\n{assessment}\nDetails:\n{details}")
}

pub(crate) const EDITING_BRIEF: &str = "awaiting_brief_edit";

pub(crate) fn enabled(conn: &Connection) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [DECLARED_INCOMPLETE_DECISIONS_FLAG],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .as_deref()
        != Some("false"))
}

pub(crate) fn is_decision(question: &OperatorQuestionView) -> bool {
    question.id.starts_with(DECLARED_INCOMPLETE_QUESTION_ID_PREFIX)
}

pub(crate) fn holds_dispatch(task: &Task) -> bool {
    task.blocked_reason.as_deref() == Some(EDITING_BRIEF)
        || (task.blocked_reason.as_deref() == Some("awaiting_gatekeeper")
            && task
                .blocked_detail
                .as_deref()
                .is_some_and(|detail| detail.starts_with(DECLARED_INCOMPLETE_DETAIL_PREFIX)))
}

fn already_retried(conn: &Connection, task: &Task) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM gatekeeper_events e JOIN gatekeeper_actions a ON a.gatekeeper_event_id = e.id
         WHERE e.work_item_id = ?1 AND e.task_description_sha256 = ?2
           AND json_extract(a.detail_json, '$.resolution.outcome') = 'rerun')",
        params![task.id, task_description_sha256(&task.description)],
        |row| row.get(0),
    )?)
}

/// True when a blocked declaration from this item must go straight to the
/// owner: its unchanged brief already had its one coordinator rerun.
pub(crate) fn repeat_needs_owner(conn: &Connection, work_item_id: &str) -> Result<bool> {
    if !enabled(conn)? {
        return Ok(false);
    }
    match query_task(conn, work_item_id)? {
        Some(task) => already_retried(conn, &task),
        None => Ok(false),
    }
}

/// Drop `summary` wherever the composed `diagnostic` carries it as its own
/// blank-line-separated block, so that the card shows the explanation once.
fn without_summary(diagnostic: &str, summary: &str) -> String {
    let needle = summary.trim();
    let mut rest = diagnostic.trim().to_owned();
    if needle.is_empty() {
        return rest;
    }
    let block = rest.match_indices(needle).find_map(|(start, _)| {
        let before = rest[..start].trim_end_matches([' ', '\t']);
        let after = &rest[start + needle.len()..];
        let gap = &after[..after.len() - after.trim_start().len()];
        let starts_block = before.is_empty() || before.ends_with("\n\n");
        let ends_block = after.trim().is_empty() || gap.contains("\n\n");
        (starts_block && ends_block).then_some((start, start + needle.len()))
    });
    if let Some((start, end)) = block {
        let remaining = [rest[..start].trim_end(), rest[end..].trim_start()];
        rest = remaining
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        return without_summary(&rest, summary);
    }
    rest
}

/// Settle the stop of `work_item_id`'s latest run with `question_id`, a
/// decision that was pending when the run declared itself blocked: once it is
/// made there is nothing left to ask about that stop. Records the run on the
/// question, which both paths that raise a stop card check. Returns the run.
pub(crate) fn settle_stop_with_question_in_tx(
    conn: &Connection,
    work_item_id: &str,
    question_id: &str,
) -> Result<Option<String>> {
    let stopped: Option<String> = conn
        .query_row(
            "SELECT CASE WHEN status = 'failed' AND run_done_outcome = 'blocked' THEN id END
             FROM work_executions
             WHERE work_item_id = ?1 AND kind <> 'progression'
             ORDER BY created_at DESC, id DESC LIMIT 1",
            [work_item_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    if let Some(execution_id) = &stopped {
        conn.execute(
            "UPDATE operator_questions SET execution_id = ?2 WHERE id = ?1 AND COALESCE(execution_id, '') = ''",
            params![question_id, execution_id],
        )?;
    }
    Ok(stopped)
}

/// Returns the hold reason when a decision was created. The terminal write and
/// decision share a transaction, so a crash cannot leave a failed run without it.
pub(crate) fn raise_in_tx(
    tx: &rusqlite::Transaction<'_>,
    execution_id: &str,
    route_to_coordinator: bool,
    diagnostic: Option<&str>,
    sinks: &mut GatekeeperTxSinks<'_>,
) -> Result<Option<String>> {
    if !enabled(tx)? {
        return Ok(None);
    }
    let execution = query_execution(tx, execution_id)?.context("missing declared-incomplete execution")?;
    // Dispatch consumes the one-shot autostart bit when a run becomes active.
    let Some(task) = query_task(tx, &execution.work_item_id)?.filter(|task| {
        task.deleted_at.is_none()
            && (task.autostart || task.status == TaskStatus::Active)
            && task.parked_at.is_none()
            && matches!(task.status, TaskStatus::Active | TaskStatus::Todo)
    }) else {
        return Ok(None);
    };
    if work_item_is_human_driven(tx, &task.id)? {
        return Ok(None);
    }
    let proposal: Option<(String, String)> = tx
        .query_row(
            "SELECT id, json_extract(payload_json, '$.summary') FROM worker_proposals
         WHERE execution_id = ?1 AND kind = 'run_done' AND state = 'applied'
           AND json_extract(payload_json, '$.outcome') = 'blocked'
           AND json_extract(payload_json, '$.question') IS NULL
         ORDER BY created_at DESC, id DESC LIMIT 1",
            [execution_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((proposal_id, summary)) = proposal else {
        return Ok(None);
    };
    // Keep companion blocker declarations and engine diagnostics alongside the
    // submitted summary; they can explain an external failure in more detail.
    let diagnostic = diagnostic
        .or(task.blocked_detail.as_deref())
        .or(execution.last_error.as_deref())
        .unwrap_or("");
    let diagnostic = &without_summary(diagnostic, &summary);
    let details = if diagnostic.is_empty() {
        summary.clone()
    } else {
        format!("{summary}\n\nExecution diagnostic:\n{diagnostic}")
    };
    let supplemental = if diagnostic.is_empty() {
        String::new()
    } else {
        format!("Execution diagnostic:\n{diagnostic}\n\n")
    };
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM operator_questions WHERE execution_id = ?1)",
        [execution_id],
        |row| row.get(0),
    )?;
    if exists {
        return Ok(None);
    }
    let continuation = crate::stopped_work_continuation::enabled(tx)?;
    let needs_revision = continuation && crate::stopped_work_continuation::needs_revision(tx, &task)?;
    let question = OperatorQuestion {
        text: "The worker could not finish. What should happen next?".into(),
        answer_type: OperatorAnswerType::multiple_choice(vec![
            boss_protocol::OperatorChoiceOption::new("Re-run as is", ChoiceDisposition::Restart),
            boss_protocol::OperatorChoiceOption::new("Edit brief and re-run", ChoiceDisposition::Resume),
            boss_protocol::OperatorChoiceOption::new("Park", ChoiceDisposition::Park),
        ]),
        explanation: format!(
            "Context:\nThe worker stopped because it could not complete the work. Re-run as is queues a new run with the current brief. Edit brief and re-run opens the brief editor; saving a changed brief queues the run. Park keeps the row without starting more work.\nRecommendation:\nReview the worker's explanation before choosing whether the brief needs to change.\nDetails:\n{supplemental}Worker explanation (verbatim):\n{summary}"
        ),
    };
    let question = if needs_revision {
        let action = "Continue on PR";
        let consequence = "Add instructions to the brief; saving creates a revision that continues on the same PR.";
        OperatorQuestion {
            text: question.text,
            answer_type: OperatorAnswerType::multiple_choice(vec![
                boss_protocol::OperatorChoiceOption::new(action, ChoiceDisposition::Resume),
                boss_protocol::OperatorChoiceOption::new("Park", ChoiceDisposition::Park),
            ]),
            explanation: format!(
                "Context:\nThe worker stopped because it could not finish.\n{action}:\n{consequence}\nPark:\nKeep the work without starting another run.\nRecommendation:\nReview the worker's explanation and add instructions that address the reason it stopped.\nDetails:\n{supplemental}Worker explanation (verbatim):\n{summary}"
            ),
        }
    } else {
        question
    };
    let payload =
        serde_json::json!({"declared_incomplete": true, "summary": summary, "question": question}).to_string();
    let repeated = already_retried(tx, &task)?;
    let ingress = crate::gatekeeper::ingress_operator_question_in_tx(
        tx,
        execution_id,
        &proposal_id,
        &question,
        &payload,
        None,
        sinks,
    )?;
    let (event_id, question_id) = match ingress {
        GatekeeperIngressOutcome::Queued {
            event_id,
            operator_question_id: Some(id),
        }
        | GatekeeperIngressOutcome::Passthrough {
            event_id,
            operator_question_id: Some(id),
            ..
        } => (event_id, id),
        _ => return Ok(None),
    };
    let id = format!("{DECLARED_INCOMPLETE_QUESTION_ID_PREFIX}{question_id}");
    tx.execute(
        "UPDATE operator_questions SET id = ?2 WHERE id = ?1",
        params![question_id, id],
    )?;
    tx.execute(
        "UPDATE gatekeeper_events SET operator_question_id = ?2,
         result_question_id = CASE WHEN result_question_id = ?3 THEN ?2 ELSE result_question_id END WHERE id = ?1",
        params![event_id, id, question_id],
    )?;
    if repeated || !route_to_coordinator {
        crate::gatekeeper::promote_gatekeeper_event_passthrough_in_tx(
            tx,
            sinks.pending,
            &event_id,
            if repeated {
                GatekeeperDisposition::PassthroughLoopCap
            } else {
                GatekeeperDisposition::PassthroughUnavailable
            },
            &now_string(),
            Some(if repeated {
                "The coordinator already retried this brief; the owner must decide."
            } else {
                "The background coordinator is disabled."
            }),
        )?;
    }
    let pending: bool = tx.query_row(
        "SELECT status = 'pending_gatekeeper' FROM operator_questions WHERE id = ?1",
        [&id],
        |row| row.get(0),
    )?;
    let reason = if pending {
        "awaiting_gatekeeper"
    } else {
        "awaiting_operator_answer"
    };
    crate::task_status_audit::execute(
        tx,
        "declared_incomplete_decision",
        "engine",
        "UPDATE tasks SET status = 'blocked', blocked_reason = ?2, blocked_detail = ?3,
         autostart = 0, last_status_actor = 'engine', updated_at = ?4 WHERE id = ?1",
        params![
            task.id,
            reason,
            format!("{DECLARED_INCOMPLETE_DETAIL_PREFIX}{details}"),
            now_string()
        ],
    )?;
    Ok(Some(reason.into()))
}

pub(crate) fn restart_in_tx(
    pending: &mut PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    task: &Task,
    question: &OperatorQuestionView,
    actor: &str,
    background: bool,
) -> Result<crate::pr_flow::question_restart::RestartAfterAnswer> {
    crate::pr_flow::restart_after_answer_from(
        pending,
        tx,
        task,
        question,
        "",
        RestartOptions::new(&now_string(), false).with_background_admission(background),
        crate::task_status_audit::WriteAttribution {
            actor,
            provenance: Some("declared_incomplete_decision"),
        },
    )
}

pub(crate) fn begin_edit(tx: &Connection, task: &Task, question: &OperatorQuestionView, actor: &str) -> Result<()> {
    anyhow::ensure!(
        actor == boss_protocol::LAST_STATUS_ACTOR_HUMAN,
        "Only the owner can choose to edit the brief."
    );
    crate::task_status_audit::execute(
        tx,
        "declared_incomplete_edit",
        actor,
        "UPDATE tasks SET status = 'blocked', blocked_reason = ?2, autostart = 0,
         blocked_detail = ?5, last_status_actor = ?3, updated_at = ?4 WHERE id = ?1",
        params![
            task.id,
            EDITING_BRIEF,
            actor,
            now_string(),
            format!(
                "{DECLARED_INCOMPLETE_DETAIL_PREFIX}{}",
                question
                    .run_summary
                    .as_deref()
                    .or_else(|| question
                        .provenance
                        .as_ref()
                        .and_then(|provenance| provenance.original_question.as_ref())
                        .and_then(|original| original.run_summary.as_deref()))
                    .unwrap_or("Review the worker's explanation before editing.")
            )
        ],
    )?;
    Ok(())
}

pub(crate) fn resolve_coordinator_in_tx(
    tx: &rusqlite::Transaction<'_>,
    pending: &mut PendingEvents,
    event: &boss_protocol::GatekeeperEvent,
    question: &OperatorQuestionView,
    rerun: bool,
) -> Result<()> {
    anyhow::ensure!(enabled(tx)?, "Declared-incomplete decisions are disabled.");
    anyhow::ensure!(
        is_decision(question),
        "This action requires a declared-incomplete decision."
    );
    let task = query_task(tx, &event.work_item_id)?.context("Decision task missing")?;
    anyhow::ensure!(
        task.blocked_reason.as_deref() == Some("awaiting_gatekeeper") && task.parked_at.is_none(),
        "The row is no longer awaiting coordinator review."
    );
    anyhow::ensure!(
        !rerun || !crate::stopped_work_continuation::enabled(tx)?,
        "The worker stopped with a recorded reason. Re-brief with instructions addressing that reason or forward the decision; do not restart the same attempt unchanged."
    );
    anyhow::ensure!(
        !rerun || !already_retried(tx, &task)?,
        "This unchanged brief was already retried; forward to the owner."
    );
    tx.execute(
        "UPDATE operator_questions SET status = 'answered', answered_by = ?4,
        answer_json = ?2, answered_at = ?3 WHERE id = ?1 AND status = 'pending_gatekeeper'",
        params![
            question.id,
            serde_json::to_string(&boss_protocol::OperatorAnswer::MultipleChoice {
                value: if rerun { "Re-run as is" } else { "Park" }.into(),
            })?,
            now_string(),
            crate::gatekeeper_guard::ACTOR
        ],
    )?;
    if rerun {
        restart_in_tx(pending, tx, &task, question, crate::gatekeeper_guard::ACTOR, true)?;
    } else {
        let root = if task.kind == TaskKind::Revision {
            chain_helpers::chain_root(tx, &task.id)?
        } else {
            task.id.clone()
        };
        crate::parking::set_task_parked(
            tx,
            pending,
            &root,
            true,
            Some("Coordinator parked declared-incomplete work"),
            crate::gatekeeper_guard::ACTOR,
            &now_string(),
        )?;
        crate::task_status_audit::execute(
            tx,
            "declared_incomplete_park",
            crate::gatekeeper_guard::ACTOR,
            "UPDATE tasks SET status = 'todo', blocked_reason = NULL, blocked_detail = NULL, autostart = 0,
             updated_at = ?2 WHERE id = ?1",
            params![task.id, now_string()],
        )?;
    }
    stage_task_board_change(pending, tx, &task.id)?;
    Ok(())
}

impl WorkDb {
    /// Repair previously stranded autostart rows on the existing recovery pass.
    /// Only the latest ordinary execution qualifies, and each decision is unique
    /// to its execution. Explicit starts, owner holds and live runs win.
    pub fn reconcile_declared_incomplete_decisions(&self, background_coordinator: bool) -> Result<usize> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !enabled(&tx)? {
            return Ok(0);
        }
        let executions = {
            let mut stmt = tx.prepare(
                "SELECT e.id FROM tasks t JOIN work_executions e ON e.id = (
                SELECT x.id FROM work_executions x WHERE x.work_item_id = t.id AND x.kind <> 'progression'
                ORDER BY x.created_at DESC, x.id DESC LIMIT 1)
                WHERE t.status IN ('todo', 'active') AND (t.autostart = 1 OR t.status = 'active') AND t.deleted_at IS NULL
                  AND t.parked_at IS NULL AND COALESCE(t.human_driven, 0) = 0
                  AND e.status = 'failed' AND e.run_done_outcome = 'blocked'
                  AND EXISTS(SELECT 1 FROM worker_proposals p WHERE p.execution_id = e.id AND p.kind = 'run_done'
                    AND p.state = 'applied' AND json_extract(p.payload_json, '$.outcome') = 'blocked'
                    AND json_extract(p.payload_json, '$.question') IS NULL)
                  AND NOT EXISTS(SELECT 1 FROM operator_questions q WHERE q.execution_id = e.id)
                  AND NOT EXISTS(SELECT 1 FROM work_executions live WHERE live.work_item_id = t.id
                    AND live.status IN ('ready', 'queued', 'running', 'claimed', 'waiting_human', 'waiting_dependency'))
                ORDER BY e.created_at DESC, e.id DESC
                LIMIT 50",
            )?;
            stmt.query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut pending = PendingEvents::new();
        let mut preserved = Vec::new();
        let mut count = crate::stopped_work_continuation::recover_stranded(&tx, &mut pending)?;
        for execution in executions {
            if raise_in_tx(
                &tx,
                &execution,
                background_coordinator,
                None,
                &mut GatekeeperTxSinks {
                    pending: &mut pending,
                    preserved_attentions: &mut preserved,
                },
            )?
            .is_some()
            {
                let execution = query_execution(&tx, &execution)?.context("Execution disappeared")?;
                stage_task_board_change(&mut pending, &tx, &execution.work_item_id)?;
                count += 1;
            }
        }
        self.commit_pending(tx, pending)?;
        Ok(count)
    }
}

pub(crate) fn resume_after_edit(
    tx: &rusqlite::Transaction<'_>,
    pending: &mut PendingEvents,
    before: &Task,
    task: &Task,
    actor: &str,
    brief_submitted: bool,
    checker: &dyn PrStateChecker,
) -> Result<()> {
    if before.blocked_reason.as_deref() != Some(EDITING_BRIEF)
        || task.blocked_reason.as_deref() != Some(EDITING_BRIEF)
        || actor != boss_protocol::LAST_STATUS_ACTOR_HUMAN
    {
        return Ok(());
    }
    if before.description == task.description {
        // Saving the brief unchanged is how the editor is cancelled.
        if brief_submitted {
            reopen_decision(tx, pending, task, actor, "declared_incomplete_edit_cancelled")?;
        }
        return Ok(());
    }
    anyhow::ensure!(
        !task.description.trim().is_empty(),
        "The edited brief must not be empty."
    );
    if !parking::upkeep_eligible(tx, &task.id)?
        && task.kind == TaskKind::Design
        && crate::dispatch_admission::primary_pr_awaits_review(tx, &task.id)?
        && crate::project_plans::design_plan_answer_restart_enabled(tx)?
    {
        // Keep the owner's edited brief instead of rolling back update_task,
        // and put the decision back in front of the owner until un-parked.
        reopen_decision(tx, pending, task, actor, "declared_incomplete_edit_parked")?;
        return Ok(());
    }
    if crate::stopped_work_continuation::enabled(tx)? && crate::stopped_work_continuation::needs_revision(tx, task)? {
        let question = answered_decision(tx, &task.id)?;
        crate::stopped_work_continuation::resume_owner_revision(tx, pending, task, checker, actor, &question)?;
        return Ok(());
    }
    let question = answered_decision(tx, &task.id)?;
    restart_in_tx(pending, tx, task, &question, actor, false)?;
    if crate::stopped_work_continuation::enabled(tx)? {
        crate::stopped_work_continuation::require_queued(tx, &task.id, &question.execution_id)?;
    }
    stage_task_board_change(pending, tx, &task.id)?;
    Ok(())
}

/// Whether `work_item_id` is a design with an answered declared-incomplete
/// `Restart` or brief-saved `Resume` decision that still owes a follow-up run.
/// Used so recovery of a dead stop-card re-run on a PR-bound design stays
/// permitted instead of being refused as a duplicate primary implementation.
pub(crate) fn restart_decision_owes_a_run(conn: &Connection, work_item_id: &str) -> Result<bool> {
    let Some(task) = query_task(conn, work_item_id)? else {
        return Ok(false);
    };
    if task.kind != TaskKind::Design || task.blocked_reason.as_deref() == Some(EDITING_BRIEF) {
        return Ok(false);
    }
    let record = conn
        .query_row(
            &format!(
                "{} WHERE work_item_id = ?1 AND id LIKE ?2 || '%' AND status = 'answered'
                 ORDER BY answered_at DESC, id DESC LIMIT 1",
                crate::mappers::OPERATOR_QUESTION_RECORD_SELECT
            ),
            params![work_item_id, DECLARED_INCOMPLETE_QUESTION_ID_PREFIX],
            crate::mappers::map_question,
        )
        .optional()?;
    let Some(record) = record else {
        return Ok(false);
    };
    let disposition = match record.answer {
        Some(boss_protocol::OperatorAnswer::MultipleChoice { ref value }) => {
            record.question.answer_type.choice_disposition(value)
        }
        _ => None,
    };
    let requires_queued_run = match disposition {
        Some(ChoiceDisposition::Restart) => false,
        Some(ChoiceDisposition::Resume) => true,
        _ => return Ok(false),
    };
    let Some(answered_at) = record.answered_at else {
        return Ok(false);
    };
    // A newer declared-incomplete card (open, pending gatekeeper, answered, or
    // dismissed/withdrawn) supersedes the earlier decision.
    let superseded: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM operator_questions
             WHERE work_item_id = ?1
               AND id LIKE ?2 || '%'
               AND id != ?3
               AND (
                   created_at > ?4
                   OR (
                       created_at = ?4
                       AND rowid > (SELECT rowid FROM operator_questions WHERE id = ?3)
                   )
               )
         )",
        params![
            work_item_id,
            DECLARED_INCOMPLETE_QUESTION_ID_PREFIX,
            record.question.id,
            answered_at,
        ],
        |row| row.get(0),
    )?;
    if superseded {
        return Ok(false);
    }
    // A never-started row the engine withdrew on its own (park cancel or
    // deferral abandon) is not an owner decision; the re-run is still owed.
    let latest_run: Option<(String, Option<String>, bool)> = conn
        .query_row(
            "SELECT we.status, we.run_done_outcome,
                    (we.status = 'cancelled'
                       AND we.started_at IS NULL
                       AND EXISTS (SELECT 1 FROM parking_cancelled_executions pce
                                   WHERE pce.execution_id = we.id))
                    OR (we.status = 'abandoned'
                       AND we.started_at IS NULL
                       AND NOT EXISTS (SELECT 1 FROM work_runs wr
                                       WHERE wr.execution_id = we.id))
             FROM work_executions we
             WHERE we.work_item_id = ?1
               AND we.kind = 'project_design'
               AND we.id != ?3
               AND COALESCE(we.finished_at, we.created_at) >= ?2
             ORDER BY we.created_at DESC, we.rowid DESC
             LIMIT 1",
            params![work_item_id, answered_at, record.question.execution_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    match latest_run {
        None => Ok(!requires_queued_run),
        Some((_, _, true)) => Ok(true),
        Some((status, run_done_outcome, false)) => {
            let parsed = status.parse::<boss_protocol::ExecutionStatus>().ok();
            match parsed {
                Some(boss_protocol::ExecutionStatus::Orphaned) => Ok(true),
                Some(boss_protocol::ExecutionStatus::Failed) => Ok(run_done_outcome.as_deref() != Some("blocked")),
                Some(s) if !s.is_terminal() => Ok(true),
                _ => Ok(false),
            }
        }
    }
}

fn answered_decision(conn: &Connection, task_id: &str) -> Result<OperatorQuestionView> {
    let record = conn.query_row(
        &format!(
            "{} WHERE work_item_id = ?1 AND id LIKE ?2 || '%' AND status = 'answered'
             ORDER BY answered_at DESC LIMIT 1",
            crate::mappers::OPERATOR_QUESTION_RECORD_SELECT
        ),
        params![task_id, DECLARED_INCOMPLETE_QUESTION_ID_PREFIX],
        crate::mappers::map_question,
    )?;
    Ok(record.question)
}

/// Put the decision back in front of the owner after a cancelled brief edit
/// or a brief edit saved while the design is parked.
pub(crate) fn reopen_decision(
    tx: &rusqlite::Transaction<'_>,
    pending: &mut PendingEvents,
    task: &Task,
    actor: &str,
    basis: &str,
) -> Result<()> {
    let question = answered_decision(tx, &task.id)?;
    crate::task_status_audit::execute(
        tx,
        basis,
        actor,
        "UPDATE tasks SET blocked_reason = 'awaiting_operator_answer', last_status_actor = ?2, updated_at = ?3
         WHERE id = ?1",
        params![task.id, actor, now_string()],
    )?;
    tx.execute(
        "UPDATE operator_questions SET status = 'open', answered_by = NULL, answer_json = NULL, answered_at = NULL
         WHERE id = ?1",
        [&question.id],
    )?;
    stage_task_board_change(pending, tx, &task.id)?;
    Ok(())
}

#[cfg(test)]
#[path = "declared_incomplete_tests.rs"]
mod tests;
