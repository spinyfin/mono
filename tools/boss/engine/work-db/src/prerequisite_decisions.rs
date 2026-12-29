//! Reconsider prerequisite action decisions when their premise is satisfied.
use super::*;
use boss_protocol::{OwnerAction, ProgressionQuestionCriterion};

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS progression_question_prior_state (
        execution_id TEXT PRIMARY KEY REFERENCES work_executions(id) ON DELETE CASCADE,
        state_json TEXT NOT NULL
    )",
    )?;
    Ok(())
}

pub(crate) fn capture_prior(conn: &Connection, execution: &WorkExecution) -> Result<()> {
    let prior = crate::progression_ladder::capture_prior(conn, &execution.work_item_id)?;
    conn.execute(
        "INSERT OR IGNORE INTO progression_question_prior_state VALUES (?1, ?2)",
        params![execution.id, serde_json::to_string(&prior)?],
    )?;
    Ok(())
}

/// Read the state overwritten when a progression question parked an item.
/// Shared with the answer path so both restore the same audited operation.
pub(crate) fn prior_value(conn: &Connection, item: &str, property: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT old_value FROM task_status_audit WHERE work_item_id = ?1
         AND property = ?2 AND operation_id = (
             SELECT operation_id FROM task_status_audit
             WHERE work_item_id = ?1 AND property = 'blocked_reason'
               AND new_value IN ('awaiting_operator_answer', 'awaiting_gatekeeper')
               AND basis = 'progression_question'
             ORDER BY id DESC LIMIT 1) ORDER BY id DESC LIMIT 1",
            params![item, property],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten())
}

enum PriorHoldRestore {
    Snapshot(crate::progression_ladder::PriorState),
    LegacyAudit {
        status: String,
        reason: Option<String>,
        autostart: String,
        dispatch_failed_reason: Option<String>,
    },
}

/// Resolve the saved pre-question hold for a progression-asked card.
/// Prefers the execution-bound snapshot in `progression_question_prior_state`;
/// falls back to the latest `progression_question` audit entry for older cards,
/// refusing to restore (returning `None`) if the audit-derived state would be
/// `blocked` with no valid non-question reason.
fn load_prior_hold_restore(
    conn: &Connection,
    item: &str,
    task: &Task,
    execution_id: &str,
) -> Result<Option<PriorHoldRestore>> {
    let prior_json: Option<String> = conn
        .query_row(
            "SELECT state_json FROM progression_question_prior_state WHERE execution_id = ?1",
            [execution_id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(prior_json) = prior_json {
        return Ok(Some(PriorHoldRestore::Snapshot(serde_json::from_str(&prior_json)?)));
    }
    let has_audit: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_status_audit WHERE work_item_id = ?1
         AND property = 'blocked_reason' AND basis = 'progression_question'
         AND new_value IN ('awaiting_operator_answer', 'awaiting_gatekeeper'))",
        [item],
        |row| row.get(0),
    )?;
    if !has_audit {
        return Ok(None);
    }
    let status = prior_value(conn, item, "status")?.unwrap_or_else(|| "blocked".into());
    let reason = prior_value(conn, item, "blocked_reason")?;
    if status == "blocked"
        && matches!(
            reason.as_deref(),
            None | Some("awaiting_operator_answer" | "awaiting_gatekeeper")
        )
    {
        return Ok(None);
    }
    let autostart = prior_value(conn, item, "autostart")?.unwrap_or_else(|| (task.autostart as u8).to_string());
    let dispatch_failed_reason = prior_value(conn, item, "dispatch_failed_reason")?;
    Ok(Some(PriorHoldRestore::LegacyAudit {
        status,
        reason,
        autostart,
        dispatch_failed_reason,
    }))
}

fn apply_prior_hold_restore(
    conn: &Connection,
    item: &str,
    restore: PriorHoldRestore,
    archived_only: bool,
    now: &str,
) -> Result<()> {
    match restore {
        PriorHoldRestore::Snapshot(prior) => {
            crate::progression_ladder::restore_prior(
                conn,
                item,
                Some(&prior),
                true,
                crate::task_status_audit::WriteAttribution {
                    actor: "engine",
                    provenance: None,
                },
            )?;
        }
        PriorHoldRestore::LegacyAudit {
            status,
            reason,
            autostart,
            dispatch_failed_reason,
        } => {
            let detail = reason.as_ref().map(|reason| {
                if archived_only {
                    format!("The prerequisite was archived; the remaining hold is {reason}.")
                } else {
                    format!("The prerequisite completed; the remaining hold is {reason}.")
                }
            });
            // Older cards predate full snapshots. Recover the fields retained in
            // the audit and name any remaining hold rather than inventing approval.
            crate::task_status_audit::execute(
                conn,
                "prerequisite_decision_resolved",
                "engine",
                "UPDATE tasks SET status = ?2, blocked_reason = ?3, blocked_detail = ?4, autostart = ?5,
                 dispatch_failed_reason = ?6, last_status_actor = 'engine', updated_at = ?7,
                 progression_grace_waived_at = strftime('%s','now') WHERE id = ?1",
                params![item, status, reason, detail, autostart, dispatch_failed_reason, now],
            )?;
        }
    }
    Ok(())
}

fn has_other_queued_question(conn: &Connection, item: &str, excluding_question_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM operator_questions
         WHERE work_item_id = ?1 AND status = 'pending_gatekeeper' AND id <> ?2)",
        params![item, excluding_question_id],
        |row| row.get(0),
    )?)
}

fn promote_queued_decision(
    pending: &mut PendingEvents,
    conn: &Connection,
    item: &str,
    queued: &crate::gatekeeper::QueuedGatekeeperSnapshot,
    now: &str,
) -> Result<()> {
    // Another decision still owns the hold. Hand it the card before any
    // dependency release can dispatch work or withdraw its open question.
    crate::task_status_audit::execute(
        conn,
        "prerequisite_decision_next_question",
        "engine",
        "UPDATE tasks SET blocked_reason = 'awaiting_gatekeeper',
         blocked_detail = 'Waiting for the remaining decision to be evaluated', autostart = 0
         WHERE id = ?1",
        [item],
    )?;
    crate::gatekeeper::restore_and_promote_queued_questions_in_tx(conn, pending, item, queued, now)?;
    stage_task_board_change(pending, conn, item)?;
    Ok(())
}

/// The dependency cascade and recovery sweep share this transaction-local path.
/// Withdraw obsolete action questions, never choose an option on the owner's
/// behalf. Restore the earlier hold so normal dependency/CI/progression handling
/// can continue, including asking a new question if another decision is needed.
pub(crate) fn reconcile(
    pending: &mut PendingEvents,
    conn: &Connection,
    item: &str,
    now: &str,
) -> Result<DependencyUnblockOutcome> {
    let Some(task) = query_task(conn, item)?.filter(|task| {
        task.status == TaskStatus::Blocked
            && matches!(
                task.blocked_reason.as_deref(),
                Some("awaiting_operator_answer" | "awaiting_gatekeeper")
            )
    }) else {
        return Ok(DependencyUnblockOutcome::Nothing);
    };
    crate::blocked_handling::link_finished_prerequisites(conn, item, now)?;
    let satisfied_prerequisites: Vec<(String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT p.id, p.status FROM work_item_dependencies d JOIN tasks p ON p.id = d.prerequisite_id
             WHERE d.dependent_id = ?1 AND d.relation = 'blocks'
               AND ((p.status = 'done' AND p.deleted_at IS NULL) OR p.status = 'archived')",
        )?;
        stmt.query_map([item], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    if satisfied_prerequisites.is_empty() {
        return Ok(DependencyUnblockOutcome::Nothing);
    }
    for (prerequisite, prereq_status) in &satisfied_prerequisites {
        let Some((link_question_id, link_execution_id)) =
            crate::prerequisite_edge_resolution::peek_matching_link_question(conn, item, prerequisite)?
        else {
            continue;
        };
        let is_progression =
            query_execution(conn, &link_execution_id)?.is_some_and(|exec| exec.kind == ExecutionKind::Progression);
        let prior_restore = if is_progression {
            load_prior_hold_restore(conn, item, &task, &link_execution_id)?
        } else {
            None
        };
        if is_progression && prior_restore.is_none() && !has_other_queued_question(conn, item, &link_question_id)? {
            return Ok(DependencyUnblockOutcome::Nothing);
        }
        let Some(question) =
            crate::prerequisite_edge_resolution::close_matching_link_question(conn, item, prerequisite, now)?
        else {
            continue;
        };
        let queued = crate::gatekeeper::snapshot_queued_questions_for_item_in_tx(conn, item)?;
        if !queued.is_empty() {
            promote_queued_decision(pending, conn, item, &queued, now)?;
            return Ok(DependencyUnblockOutcome::DecisionReconciled);
        }
        if is_progression {
            if let Some(restore) = prior_restore {
                apply_prior_hold_restore(conn, item, restore, prereq_status == "archived", now)?;
            }
            stage_task_board_change(pending, conn, item)?;
            tracing::info!(
                work_item_id = item,
                question_id = %question.id,
                "resolved progression prerequisite wait after prerequisite settled; restored prior hold"
            );
            return Ok(DependencyUnblockOutcome::DecisionReconciled);
        }
        crate::prerequisite_edge_resolution::release_task_for_resolved_link_question(conn, item, now, "engine")?;
        maybe_engine_block_dependent(pending, conn, item, now)?;
        crate::prerequisite_edge_resolution::queue_after_edge(conn, item, &question)?;
        stage_task_board_change(pending, conn, item)?;
        let unblocked = deps::gating_prereqs_for(conn, item)?.is_empty();
        return Ok(if unblocked {
            DependencyUnblockOutcome::Unblocked
        } else {
            DependencyUnblockOutcome::DecisionReconciled
        });
    }
    let row: Option<(String, String, String)> = conn
        .query_row(
            "SELECT q.id, p.payload_json, q.execution_id FROM (
             SELECT id, proposal_id, execution_id, status, created_at FROM operator_questions
             WHERE work_item_id = ?1 AND status IN ('open', 'pending_gatekeeper')
             UNION ALL
             SELECT 'oq_prom_' || l.id, l.proposal_id, l.execution_id, 'open', l.created_at
             FROM operator_question_links l JOIN operator_questions canonical ON canonical.id = l.canonical_question_id
             WHERE l.work_item_id = ?1 AND l.status = 'open' AND canonical.status = 'open'
         ) q
         JOIN worker_proposals p ON p.id = q.proposal_id
         JOIN work_executions e ON e.id = q.execution_id AND e.kind = 'progression'
         ORDER BY (q.status = 'open') DESC, q.created_at, q.id LIMIT 1",
            [item],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((question_id, payload, execution_id)) = row else {
        return Ok(DependencyUnblockOutcome::Nothing);
    };
    if !matches!(
        boss_protocol::run_done_question_criterion(&payload),
        Some(ProgressionQuestionCriterion::HumanOnlyAction | ProgressionQuestionCriterion::VerbsExhausted)
    ) {
        return Ok(DependencyUnblockOutcome::Nothing);
    }
    let actions = boss_protocol::run_done_answer_actions(&payload).map_err(anyhow::Error::msg)?;
    let mut matched_done = false;
    let mut matched_archived = false;
    for bound in actions {
        let OwnerAction::Merge { item: target } = bound.action else {
            continue;
        };
        let target = crate::progression_verbs::resolve_target(conn, &target)?;
        for (prereq_id, prereq_status) in &satisfied_prerequisites {
            if prereq_id == &target {
                if prereq_status == "done" {
                    matched_done = true;
                } else if prereq_status == "archived" {
                    matched_archived = true;
                }
            }
        }
    }
    if !matched_done && !matched_archived {
        return Ok(DependencyUnblockOutcome::Nothing);
    }
    let archived_only = !matched_done && matched_archived;
    let withdrawn_reason = if archived_only {
        "prerequisite_archived"
    } else {
        "prerequisite_completed"
    };
    let prior_restore = load_prior_hold_restore(conn, item, &task, &execution_id)?;
    if prior_restore.is_none() && !has_other_queued_question(conn, item, &question_id)? {
        return Ok(DependencyUnblockOutcome::Nothing);
    }
    crate::prerequisite_edge_resolution::materialize_linked_question(conn, item, now)?;
    conn.execute(
        "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = ?2
         WHERE id = ?1 AND status IN ('open', 'pending_gatekeeper')",
        params![question_id, withdrawn_reason],
    )?;
    let queued = crate::gatekeeper::snapshot_queued_questions_for_item_in_tx(conn, item)?;
    if !queued.is_empty() {
        promote_queued_decision(pending, conn, item, &queued, now)?;
        return Ok(DependencyUnblockOutcome::DecisionReconciled);
    }
    if let Some(restore) = prior_restore {
        apply_prior_hold_restore(conn, item, restore, archived_only, now)?;
    }
    stage_task_board_change(pending, conn, item)?;
    tracing::info!(
        work_item_id = item,
        %question_id,
        withdrawn_reason,
        "withdrew prerequisite decision after prerequisite settled; restored prior hold"
    );
    Ok(DependencyUnblockOutcome::DecisionReconciled)
}
