//! Continuations promised by a worker-stop decision must exist before commit.
use super::*;

pub(crate) fn enabled_sql() -> String {
    format!(
        "COALESCE((SELECT value != 'false' FROM metadata WHERE key = '{}'), 1)",
        boss_feature_flags::STOPPED_WORK_CONTINUATION_FLAG,
    )
}

pub(crate) fn enabled(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(&format!("SELECT {}", enabled_sql()), [], |row| row.get(0))?)
}

/// True when the item's latest own attempt declared itself blocked and no later
/// continuation revision of the item has run since. `item` is a SQL expression
/// for the item id. Shared by the redispatch guard and the progression
/// declared-blocker gate so both agree on what a standing stop is.
pub(crate) fn unaddressed_blocked_stop_sql(item: &str) -> String {
    format!(
        "COALESCE((SELECT x.run_done_outcome = 'blocked'
                          AND NOT EXISTS(SELECT 1 FROM work_executions c JOIN tasks ct ON ct.id = c.work_item_id
                                         WHERE ct.parent_task_id = {item} AND ct.kind = 'revision'
                                           AND ct.deleted_at IS NULL
                                           AND c.created_at > x.created_at
                                           AND (c.status IN ('ready', 'queued', 'claimed', 'running', 'waiting_human', 'waiting_dependency')
                                                OR c.started_at IS NOT NULL
                                                OR EXISTS(SELECT 1 FROM work_runs cr WHERE cr.execution_id = c.id)))
                   FROM work_executions x
                   WHERE x.work_item_id = {item} AND x.kind != 'progression'
                   ORDER BY x.created_at DESC, x.id DESC LIMIT 1), 0)"
    )
}

/// A continuation that is held on purpose (parked, ineligible, not queueable),
/// as opposed to a transient failure that a retry may clear.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct ContinuationHold(pub(crate) String);

/// A terminal attempt is not a dispatch wait. Automatic work with no successor
/// or decision needs repair; merely labelling it `run_ended` hides that fault.
pub(crate) fn missing_continuation_sql(item: &str) -> String {
    format!(
        "({item}.status = 'todo' AND CAST({item}.autostart AS INTEGER) = 1
          AND COALESCE({item}.deferred, 0) = 0 AND {item}.blocked_reason IS NULL
          AND {item}.parked_at IS NULL AND COALESCE({item}.human_driven, 0) = 0
          AND {enabled}
          AND EXISTS(SELECT 1 FROM work_executions ended WHERE ended.work_item_id = {item}.id
                     AND ended.kind != 'progression' AND ended.status IN ('failed', 'completed', 'abandoned', 'cancelled'))
          AND NOT EXISTS(SELECT 1 FROM work_executions remint
                         WHERE remint.id = (SELECT latest.id FROM work_executions latest
                           WHERE latest.work_item_id = {item}.id AND latest.kind != 'progression'
                           ORDER BY latest.created_at DESC, latest.id DESC LIMIT 1)
                           AND ({remintable}))
          AND NOT EXISTS(SELECT 1 FROM work_executions live JOIN tasks owner ON owner.id = live.work_item_id
                         WHERE (owner.id = {item}.id OR owner.parent_task_id = {item}.id)
                           AND live.kind != 'progression'
                           AND live.status IN ('ready', 'queued', 'claimed', 'running', 'waiting_human', 'waiting_dependency'))
          AND NOT EXISTS(SELECT 1 FROM operator_questions q WHERE q.work_item_id = {item}.id
                         AND q.status IN ('open', 'pending_gatekeeper'))
          AND NOT EXISTS(SELECT 1 FROM work_item_dependencies d CROSS JOIN tasks p ON p.id = d.prerequisite_id
                         WHERE d.dependent_id = {item}.id AND d.relation = 'blocks'
                           AND p.deleted_at IS NULL AND p.status NOT IN ('done', 'archived')))",
        enabled = enabled_sql(),
        remintable = crate::dispatch_helpers::abandoned_never_started_sql("remint"),
    )
}

/// Use exactly the ownership rule that refuses an ordinary implementation start.
pub(crate) fn needs_revision(conn: &Connection, task: &Task) -> Result<bool> {
    crate::dispatch_admission::primary_pr_awaits_review(conn, &task.id)
}

pub(crate) fn require_queued(conn: &Connection, id: &str, previous_execution: &str) -> Result<()> {
    let queued: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM work_executions WHERE work_item_id = ?1 AND id != ?2
         AND kind = ?3 AND status IN ('ready', 'queued', 'waiting_dependency', 'claimed', 'running'))",
        params![id, previous_execution, execution_kind_for_work_item(conn, id)?.as_str()],
        |row| row.get(0),
    )?;
    if !queued {
        return Err(ContinuationHold(
            "The replacement run could not be queued. The stop question has been kept; resolve the dispatch hold before continuing."
                .into(),
        )
        .into());
    }
    Ok(())
}

/// A re-brief may queue a revision of the asking item's PR. This is the
/// same work, not an independently filed follow-up requiring a blocks edge.
pub(crate) fn is_coordinator_continuation(
    conn: &Connection,
    event: &boss_protocol::GatekeeperEvent,
    id: &str,
    detail: &serde_json::Value,
) -> Result<bool> {
    if !enabled(conn)? || !matches!(detail["disposition"].as_str(), Some("re_briefed" | "pushed_back")) {
        return Ok(false);
    }
    let task = query_task(conn, id)?.context("Missing continuation")?;
    if task.kind != TaskKind::Revision || task.parent_task_id.as_deref() != Some(&event.work_item_id) {
        return Ok(false);
    }
    let parent = query_task(conn, &event.work_item_id)?.context("Missing continuation parent")?;
    if !needs_revision(conn, &parent)? || parent.product_id != task.product_id {
        return Ok(false);
    }
    // New revision rows inherit the branch through their execution; the task
    // itself receives a PR binding only when the worker publishes.
    let execution = query_latest_execution_for_work_item(conn, id)?.context("Missing continuation execution")?;
    if execution.pr_url != parent.pr_url {
        return Ok(false);
    }
    require_queued(conn, id, &event.execution_id)?;
    Ok(true)
}

/// Reuse revision creation's PR checks, chain sequencing and execution insert.
/// The caller owns the transaction: any refusal preserves the brief and question.
pub(crate) fn queue_revision(
    conn: &Connection,
    pending: &mut PendingEvents,
    task: &Task,
    checker: &dyn PrStateChecker,
    actor: &str,
    stopped_execution: &str,
    trigger: boss_protocol::CreationTrigger,
) -> Result<String> {
    if !parking::upkeep_eligible(conn, &task.id)? {
        return Err(ContinuationHold("Work is parked or otherwise ineligible for continuation.".into()).into());
    }
    let reason: Option<String> = conn
        .query_row(
            "SELECT json_extract(payload_json, '$.summary') FROM worker_proposals
         WHERE work_item_id = ?1 AND execution_id = ?2 AND kind = 'run_done' AND state = 'applied'
           AND json_extract(payload_json, '$.outcome') = 'blocked'
         ORDER BY created_at DESC, id DESC LIMIT 1",
            params![task.id, stopped_execution],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let description = match reason {
        Some(reason) => format!("{}\n\n## Previous worker's explanation\n\n{reason}", task.description),
        None => task.description.clone(),
    };
    let revision = crate::revision_helpers::assert_parent_revisable_and_insert_as_actor_with_provenance(
        pending,
        conn,
        CreateRevisionInput::builder()
            .parent_task_id(&task.id)
            .description(description)
            .depends_on(deps::gating_prereqs_for(conn, &task.id)?)
            .created_via(CREATED_VIA_ENGINE_AUTO)
            .build(),
        checker,
        actor,
        Some("stopped_work_continuation"),
        trigger,
    )?;
    require_queued(conn, &revision.id, "")?;
    crate::task_status_audit::execute(
        conn,
        "stopped_work_continuation",
        actor,
        "UPDATE tasks SET status = 'in_review', blocked_reason = NULL, blocked_detail = NULL,
         autostart = 0, last_status_actor = ?2, updated_at = ?3 WHERE id = ?1",
        params![task.id, actor, now_string()],
    )?;
    stage_task_board_change(pending, conn, &revision.id)?;
    stage_task_board_change(pending, conn, &task.id)?;
    Ok(revision.id)
}

/// Old re-brief transactions could retire the question without creating a run.
/// Restore the decision, rather than retrying the worker's failed attempt.
pub(crate) fn recover_stranded(conn: &Connection, pending: &mut PendingEvents) -> Result<usize> {
    if !enabled(conn)? {
        return Ok(0);
    }
    let rows = {
        let mut stmt = conn.prepare(
            "SELECT t.id, q.id, q.question_json FROM tasks t
             JOIN work_executions e ON e.id = (
               SELECT x.id FROM work_executions x WHERE x.work_item_id = t.id AND x.kind != 'progression'
               ORDER BY x.created_at DESC, x.id DESC LIMIT 1)
             JOIN operator_questions q ON q.execution_id = e.id
             JOIN gatekeeper_events g ON g.operator_question_id = q.id
             WHERE t.status = 'todo' AND t.autostart = 1 AND t.deleted_at IS NULL
               AND t.parked_at IS NULL AND t.deferred = 0 AND COALESCE(t.human_driven, 0) = 0
               AND t.blocked_reason IS NULL AND e.status = 'failed' AND e.run_done_outcome = 'blocked'
               AND q.status = 'withdrawn' AND q.withdrawn_reason = 'gatekeeper_replaced'
               AND g.disposition IN ('re_briefed', 'pushed_back')
               AND NOT EXISTS(SELECT 1 FROM operator_questions open WHERE open.work_item_id = t.id
                 AND open.status IN ('open', 'pending_gatekeeper'))
               AND NOT EXISTS(SELECT 1 FROM work_executions live JOIN tasks owner ON owner.id = live.work_item_id
                 WHERE (owner.id = t.id OR owner.parent_task_id = t.id)
                   AND live.status IN ('ready', 'queued', 'running', 'claimed', 'waiting_human', 'waiting_dependency'))
             LIMIT 50",
        )?;
        stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut count = 0;
    for (id, question_id, json) in rows {
        if !deps::gating_prereqs_for(conn, &id)?.is_empty() {
            continue;
        }
        let task = query_task(conn, &id)?.context("Missing stranded work")?;
        let mut question: boss_protocol::OperatorQuestion = serde_json::from_str(&json)?;
        let action = if needs_revision(conn, &task)? {
            "Continue on PR"
        } else {
            "Edit brief and re-run"
        };
        question.answer_type = boss_protocol::OperatorAnswerType::multiple_choice(vec![
            boss_protocol::OperatorChoiceOption::new(action, boss_protocol::ChoiceDisposition::Resume),
            boss_protocol::OperatorChoiceOption::new("Park", boss_protocol::ChoiceDisposition::Park),
        ]);
        question.explanation = format!(
            "Context:\nThe worker could not finish. The brief was changed, but its replacement run was never queued.\n{action}:\nReview and edit the instructions before continuing.\nPark:\nKeep the work without starting another run.\nRecommendation:\nReview the stopped worker's reason before continuing.\nDetails:\n{}",
            question.explanation
        );
        conn.execute(
            "UPDATE operator_questions SET status = 'open', withdrawn_reason = NULL, question_json = ?2 WHERE id = ?1",
            params![question_id, serde_json::to_string(&question)?],
        )?;
        crate::task_status_audit::execute(
            conn,
            "missing_continuation_recovery",
            "engine",
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer', autostart = 0,
             last_status_actor = 'engine', updated_at = ?2 WHERE id = ?1",
            params![id, now_string()],
        )?;
        stage_task_board_change(pending, conn, &id)?;
        count += 1;
    }
    Ok(count)
}

/// Preserve a saved owner brief even when continuation admission refuses it.
pub(crate) fn resume_owner_revision(
    tx: &rusqlite::Transaction<'_>,
    pending: &mut PendingEvents,
    task: &Task,
    checker: &dyn PrStateChecker,
    actor: &str,
    question: &boss_protocol::OperatorQuestionView,
) -> Result<()> {
    tx.execute_batch("SAVEPOINT owner_continuation")?;
    let mut staged = PendingEvents::new();
    match queue_revision(
        tx,
        &mut staged,
        task,
        checker,
        actor,
        &question.execution_id,
        boss_protocol::CreationTrigger::DirectRequest {
            actor: actor.to_owned(),
            created_via: "stopped_work_continuation".to_owned(),
        },
    ) {
        Ok(_) => {
            tx.execute_batch("RELEASE owner_continuation")?;
            pending.append(staged);
        }
        Err(error) => {
            tx.execute_batch("ROLLBACK TO owner_continuation; RELEASE owner_continuation")?;
            crate::declared_incomplete::reopen_decision(tx, pending, task, actor, "continuation_unavailable")?;
            let mut question = question.clone();
            let is_hold = error.downcast_ref::<crate::RevisionGateError>().is_some()
                || error.downcast_ref::<ContinuationHold>().is_some();
            if is_hold {
                question.answer_type =
                    boss_protocol::OperatorAnswerType::multiple_choice(vec![boss_protocol::OperatorChoiceOption::new(
                        "Park",
                        boss_protocol::ChoiceDisposition::Park,
                    )]);
                question.explanation = format!(
                    "Context:\nYour edited brief was saved. Continuation is unavailable: {error:#}\nPark:\nKeep this work and its saved instructions without starting another run.\nRecommendation:\nPark until the continuation hold is resolved.\nDetails:\n{}",
                    question.explanation,
                );
            } else {
                // A transient failure (PR lookup, database) keeps the original
                // choices so the owner can retry once it clears.
                // The notice lives inside the Context section so the card keeps
                // its structured layout; a later failure replaces it.
                const NOTICE: &str = "Retry notice: ";
                let stored = question.explanation.clone();
                let body = stored.strip_prefix("Context:\n").unwrap_or(&stored);
                let body = match body.strip_prefix(NOTICE) {
                    Some(rest) => rest.split_once('\n').map_or("", |(_, tail)| tail),
                    None => body,
                };
                let detail = format!("{error:#}").replace('\n', " ");
                question.explanation = format!(
                    "Context:\n{NOTICE}your edited brief was saved, but continuing failed just now ({detail}). Choose the continue option again to retry.\n{body}",
                );
            }
            // Store the strict question shape, not the view: the row is parsed
            // back as an `OperatorQuestion`, which rejects view-only fields.
            let stored = boss_protocol::OperatorQuestion {
                text: question.text.clone(),
                answer_type: question.answer_type.clone(),
                explanation: question.explanation.clone(),
            };
            tx.execute(
                "UPDATE operator_questions SET question_json = ?2 WHERE id = ?1",
                params![question.id, serde_json::to_string(&stored)?],
            )?;
        }
    }
    Ok(())
}
