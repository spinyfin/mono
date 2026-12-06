//! Carry answered decisions to progression or restart an ordinary worker.

use super::*;

/// Test shorthand for [`restart_after_answer_from`] answered by a human with no
/// socket provenance.
#[cfg(test)]
pub(crate) fn restart_after_answer(
    pending: &mut PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    task: &Task,
    question: &OperatorQuestionView,
    block: &str,
    now: &str,
) -> Result<bool> {
    Ok(restart_after_answer_from(
        pending,
        tx,
        task,
        question,
        block,
        RestartOptions::new(now, false),
        crate::task_status_audit::WriteAttribution {
            actor: boss_protocol::LAST_STATUS_ACTOR_HUMAN,
            provenance: None,
        },
    )?
    .minted)
}

/// Result of [`restart_after_answer_from`]: whether a ready execution was
/// minted, and the work item to launch through the pause when the asking
/// run was force-launched.
pub(crate) struct RestartAfterAnswer {
    pub minted: bool,
    pub dispatch_work_item_id: Option<String>,
}

impl RestartAfterAnswer {
    pub(crate) fn none() -> Self {
        Self {
            minted: false,
            dispatch_work_item_id: None,
        }
    }
}

/// Move the answered task back to Todo with `block` appended to its brief and
/// carry the answer to the next worker. Returns whether a ready execution was
/// minted for it to start now.
/// Progression questions instead restore the stuck state for the next progression run.
///
/// When the asking run was admitted by an operator force launch (see
/// `work_executions.force_launched`), `dispatch_work_item_id` is the answered
/// task so the caller can launch it through `ExecutionCoordinator::launch_answered_work`.
///
/// A task still gated by prerequisites (a conflict revision queued behind
/// another writer on the same PR is the common case) cannot be started
/// explicitly: that request is refused, which would roll the whole answer back
/// and leave the question open. Such a task is parked as `blocked` /
/// `dependency` with a waiting execution, matching revision insert and
/// prerequisite approval, so the dependency cascade promotes it on the
/// event path when the gate clears.
///
/// `attribution` supplies the ledger actor/basis and `last_status_actor`.
pub(crate) fn restart_after_answer_from(
    pending: &mut PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    task: &Task,
    question: &OperatorQuestionView,
    block: &str,
    options: RestartOptions<'_>,
    attribution: crate::task_status_audit::WriteAttribution<'_>,
) -> Result<RestartAfterAnswer> {
    let RestartOptions {
        now,
        suppress_start,
        background_admission,
        resume_by_disposition,
        force_ordinary_start,
    } = options;
    let description = format!("{}{block}", task.description);
    // Re-running as-is preserves even a title-only item's empty brief; it
    // is not a request to clear the description. Validate actual edits.
    if description != task.description {
        crate::description_guard::validate_description_update(&task.description, &description, false)?;
    }
    let actor = attribution.actor;
    let basis = attribution.basis("restart_after_answer");
    if crate::question_lookup::item_has_open_operator_question(tx, &task.id)? {
        let remaining_detail = crate::question_lookup::open_question_blocked_detail(tx, &task.id)?;
        crate::task_status_audit::execute(
            tx,
            &basis,
            actor,
            "UPDATE tasks
             SET description = ?2,
                 status = 'blocked',
                 blocked_reason = 'awaiting_operator_answer',
                 blocked_detail = COALESCE(?5, blocked_detail),
                 autostart = 0,
                 last_status_actor = ?4,
                 updated_at = ?3
             WHERE id = ?1 AND deleted_at IS NULL AND status NOT IN ('done', 'archived')",
            params![task.id, description, now, actor, remaining_detail],
        )?;
        stage_task_board_change(pending, tx, &task.id)?;
        return Ok(RestartAfterAnswer::none());
    }
    // Progression consumes its own policy answers; ordinary dispatch must not
    // replace it unless the chosen disposition is an owner-executable "do this,
    // then start" or the owner explicitly selected a `resume` disposition on an
    // action/disposition card for an item without a primary PR in review.
    let asked_by_progression =
        query_execution(tx, &question.execution_id)?.is_some_and(|asking| asking.kind == ExecutionKind::Progression);
    let has_pr = crate::dispatch_admission::primary_pr_awaits_review(tx, &task.id)?;
    // An item that owns a delivered PR goes back to review whatever the chosen
    // action was: an explicit start would be refused for it and queue no
    // continuation. Otherwise, progression consumes its own policy answers
    // unless the chosen disposition is an owner-executable "do this, then
    // start" or the owner explicitly selected a `resume` disposition.
    if asked_by_progression && (has_pr || (!force_ordinary_start && !resume_by_disposition)) {
        let restore = |property: &str| crate::prerequisite_decisions::prior_value(tx, &task.id, property);
        let status = if has_pr {
            "in_review".to_owned()
        } else {
            restore("status")?.unwrap_or_else(|| task.status.as_str().into())
        };
        let reason = if has_pr { None } else { restore("blocked_reason")? };
        let autostart = restore("autostart")?.unwrap_or_else(|| "0".into());
        crate::task_status_audit::execute(
            tx,
            &basis,
            actor,
            "UPDATE tasks SET description = ?2, status = ?5, blocked_reason = ?6,
             blocked_detail = NULL, dispatch_failed_reason = ?7, autostart = ?8,
             last_status_actor = ?4, updated_at = ?3 WHERE id = ?1
             AND deleted_at IS NULL AND status NOT IN ('done', 'archived')",
            params![
                task.id,
                description,
                now,
                actor,
                status,
                reason,
                restore("dispatch_failed_reason")?,
                autostart
            ],
        )?;
        crate::dep_helpers::maybe_engine_unblock_dependent(pending, tx, &task.id, now)?;
        return Ok(RestartAfterAnswer::none());
    }
    let clear_resume_halt = resume_by_disposition && !background_admission;
    if clear_resume_halt {
        crate::task_status_audit::execute(
            tx,
            &basis,
            actor,
            "UPDATE tasks SET description = ?2, status = 'todo', blocked_reason = NULL,
             blocked_detail = NULL, dispatch_failed_reason = NULL, dispatch_failed_error = NULL,
             dispatch_failed_at = NULL, autostart = 1, last_status_actor = ?4, updated_at = ?3 WHERE id = ?1",
            params![task.id, description, now, actor],
        )?;
    } else {
        crate::task_status_audit::execute(
            tx,
            &basis,
            actor,
            "UPDATE tasks SET description = ?2, status = 'todo', blocked_reason = NULL,
             blocked_detail = NULL, autostart = 1, last_status_actor = ?4, updated_at = ?3 WHERE id = ?1",
            params![task.id, description, now, actor],
        )?;
    }
    if !parking::upkeep_eligible(tx, &task.id)? {
        let stop_card_design_restart =
            crate::prerequisite_question::stop_card_design_restart_policy(tx, task, question)?;
        anyhow::ensure!(
            !stop_card_design_restart.allow_bound_pr,
            "Cannot queue a re-run for {} because it is not eligible for upkeep.",
            task.id
        );
        return Ok(RestartAfterAnswer::none());
    }
    if clear_resume_halt {
        crate::dispatch_admission::resolve_deliberate_park_attention(tx, &task.id)?;
    }
    if !deps::gating_prereqs_for(tx, &task.id)?.is_empty() {
        maybe_engine_block_dependent(pending, tx, &task.id, now)?;
        let task = query_task(tx, &task.id).require("task", &task.id)?;
        if task.kind == TaskKind::Revision {
            // An owner's answer that may start, or a background coordinator
            // answer (a recorded decision with ordinary admission), re-opens
            // a retired spawning attempt so the continuation survives the
            // reconciler's retired-attempt gate once the prerequisite clears.
            if !suppress_start || background_admission {
                reopen_retired_spawning_attempt_after_decision(tx, &task)?;
            }
            if retired_spawning_attempt(tx, &task)?.is_none() {
                reconcile_revision_execution(pending, tx, &mut ExecutionReconcileResult::default(), &task)?;
            }
        } else {
            crate::prerequisite_question::queue_gated_execution(tx, &task, question)?;
        }
        crate::prerequisite_question::stamp_answered_waiting(tx, &task.id)?;
        if background_admission {
            return Ok(RestartAfterAnswer::none());
        }
        let dispatch_work_item_id = crate::prerequisite_question::inherit_force_launch_continuation(
            tx,
            &task.id,
            &question.execution_id,
            suppress_start,
        )?;
        return Ok(RestartAfterAnswer {
            minted: false,
            dispatch_work_item_id,
        });
    }
    crate::prerequisite_question::continue_after_answer(pending, tx, task, question, options, attribution)
}
