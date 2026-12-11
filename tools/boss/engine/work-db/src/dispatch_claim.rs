//! Durable ready-to-claimed admission shared by queued and board launches.
use super::*;

/// A prerequisite arrived while workspace setup was in progress. This is an
/// admission hold, not a failed spawn attempt.
#[derive(Debug)]
pub struct PrerequisiteDispatchHold;

impl std::fmt::Display for PrerequisiteDispatchHold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("execution is waiting for prerequisites and cannot start a run")
    }
}

impl std::error::Error for PrerequisiteDispatchHold {}

/// The owner withdrew admission while an execution was waiting or provisioning.
#[derive(Debug, thiserror::Error)]
#[error("execution is held by its work item's dispatch settings")]
pub struct WorkItemDispatchHold;

/// Shared by queue selection and the transactional claim/start backstops.
/// Review and administrative runs have their own lifecycle; the single-shot
/// autostart flag controls implementation/design admission. A started run can
/// carry admission into crash recovery until a later pause revokes it. Parking
/// holds every kind.
pub(crate) fn work_item_admission_sql(execution: &str, task: &str) -> String {
    let parked = parking::parked_task_sql(task);
    format!(
        "({task}.id IS NULL OR (NOT {parked} AND (
            {execution}.kind IN ('pr_review', 'pr_review_guide', 'progression', 'answer_agent', 'automation_triage', 'ci_remediation', 'conflict_resolution')
            OR {task}.autostart = 1
            OR {execution}.owner_started_at IS NOT NULL
            OR ({execution}.continuation_admitted = 1 AND {task}.status <> 'todo')
        )))"
    )
}

pub(crate) fn hold_unadmitted_execution(
    conn: &Connection,
    pending: &mut PendingEvents,
    execution_id: &str,
) -> Result<bool> {
    if work_item_admits_execution(conn, execution_id)? {
        return Ok(false);
    }
    conn.execute(
        "UPDATE work_executions SET status = 'ready' WHERE id = ?1 AND status = 'claimed'",
        [execution_id],
    )?;
    let held = query_execution(conn, execution_id).require("execution", execution_id)?;
    stage_execution_status_changed(pending, &held);
    Ok(true)
}

pub(crate) fn work_item_admits_execution(conn: &Connection, execution_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        &format!(
            "SELECT {} FROM work_executions e LEFT JOIN tasks t ON t.id = e.work_item_id WHERE e.id = ?1",
            work_item_admission_sql("e", "t")
        ),
        [execution_id],
        |row| row.get(0),
    )?)
}

/// Whether an interrupted run carries continuation admission into a crash-recovery successor.
pub(crate) fn continuation_admitted_for_recovery(conn: &Connection, execution_id: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT e.continuation_admitted = 1 AND t.status = 'active'
             FROM work_executions e JOIN tasks t ON t.id = e.work_item_id WHERE e.id = ?1",
            [execution_id],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(false))
}

/// Restore single-shot autostart for a preempted automation victim unless it was paused while running.
pub(crate) fn rearm_preempted_autostart_if_admitted(
    conn: &Connection,
    victim_execution_id: &str,
    work_item_id: &str,
    actor: &str,
) -> Result<()> {
    let victim_admitted = conn
        .query_row(
            "SELECT continuation_admitted = 1 FROM work_executions WHERE id = ?1",
            [victim_execution_id],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(false);
    if victim_admitted {
        crate::task_status_audit::execute(
            conn,
            "preemption_requeue",
            actor,
            "UPDATE tasks SET autostart = 1 WHERE id = ?1",
            [work_item_id],
        )?;
    }
    Ok(())
}

/// A Backlog move withdraws every pending execution in the same transaction.
pub(crate) fn cancel_pending_for_backlog(
    conn: &Connection,
    pending: &mut PendingEvents,
    work_item_id: &str,
) -> Result<()> {
    let ids = conn
        .prepare("SELECT id FROM work_executions WHERE work_item_id = ?1 AND status IN ('queued', 'ready', 'waiting_dependency', 'claimed')")?
        .query_map([work_item_id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in ids {
        executions_runs::cancel_execution_in_tx(
            conn,
            pending,
            &id,
            CancelExecutionOpts {
                reason: Some("work item moved to Backlog".to_owned()),
                queued_only: true,
                record_failure_reason: false,
            },
        )?;
    }
    Ok(())
}

pub(crate) fn claim_execution_in_tx(
    conn: &Connection,
    pending: &mut PendingEvents,
    execution_id: &str,
) -> Result<DispatchClaimOutcome> {
    if hold_unadmitted_execution(conn, pending, execution_id)? {
        return Ok(DispatchClaimOutcome::Rejected);
    }
    if demote_gated_execution(conn, pending, execution_id)? {
        return Ok(DispatchClaimOutcome::Rejected);
    }
    // Provider holds must survive explicit claim requests too. Other backoff
    // sources retain their existing scheduler-level admission policy.
    let updated = conn.execute(
        "UPDATE work_executions SET status = 'claimed' WHERE id = ?1 AND status = 'ready' AND (COALESCE(dispatch_not_before_source, '') NOT IN (?2, ?3, ?4, ?5) OR dispatch_not_before IS NULL OR CAST(dispatch_not_before AS INTEGER) <= CAST(strftime('%s','now') AS INTEGER)) AND NOT EXISTS (SELECT 1 FROM pr_review_batch_members m JOIN pr_review_batches b ON b.id = m.batch_id WHERE m.execution_id = work_executions.id AND b.quota_parked_reason IS NOT NULL)",
        params![
            execution_id,
            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_DRIVER_QUOTA,
            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT,
            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION,
            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_KIRO_CONCURRENCY,
        ],
    )?;
    if updated > 0 {
        let is_review_pool = query_execution(conn, execution_id)?
            .is_some_and(|e| matches!(e.kind, ExecutionKind::PrReview | ExecutionKind::PrReviewGuide));
        // Queued executions may predate a driver being set to zero.
        // An allocation error rolls back the claim instead of spawning
        // on an excluded driver or leaving a stranded claimed row. The
        // failed-decision audit is committed without the claim so the
        // row stays `ready` and still names the launch exclusions.
        match crate::driver_allocation::dispatch::refresh_execution_driver_decision_conn(conn, execution_id) {
            Ok(Some(decision)) => {
                if let Some(driver) = decision.driver {
                    let reserved = if is_review_pool {
                        crate::driver_exhaustion::reserve_review_probe(conn, execution_id, &driver)?
                    } else {
                        crate::driver_exhaustion::reserve_probe(conn, execution_id, &driver)?
                    };
                    if reserved && let Some(claimed) = query_execution(conn, execution_id)? {
                        // A probe hold changes the displayed availability.
                        stage_execution_status_changed(pending, &claimed);
                    }
                }
            }
            Ok(None) => {}
            Err(err) if err.is::<DriverAllocationWait>() => return Ok(DispatchClaimOutcome::Rejected),
            Err(err) if err.downcast_ref::<crate::DriverAllocationRefused>().is_some() => {
                conn.execute(
                    "UPDATE work_executions SET status = 'ready' WHERE id = ?1 AND status = 'claimed'",
                    [execution_id],
                )?;
                return Err(err);
            }
            Err(err) => return Err(err),
        }
    }
    if updated > 0 {
        return Ok(DispatchClaimOutcome::Won);
    }
    let execution = query_execution(conn, execution_id).require("execution", execution_id)?;
    Ok(match execution.status {
        ExecutionStatus::Claimed => DispatchClaimOutcome::AlreadyHeld,
        _ => DispatchClaimOutcome::Rejected,
    })
}

/// Final admission runs in the same write transaction as claim/start. A
/// checkout-free diagnostic run must still be able to inspect blocked work.
pub(crate) fn demote_gated_execution(
    conn: &Connection,
    pending: &mut PendingEvents,
    execution_id: &str,
) -> Result<bool> {
    let execution = query_execution(conn, execution_id).require("execution", execution_id)?;
    if !matches!(execution.status, ExecutionStatus::Ready | ExecutionStatus::Claimed)
        || !execution.kind.holds_cube_lease()
        || deps::gating_prereqs_for(conn, &execution.work_item_id)?.is_empty()
    {
        return Ok(false);
    }
    // Unlike background reconciliation, this is the owner of the claim.
    conn.execute(
        "UPDATE work_executions SET status = 'waiting_dependency' WHERE id = ?1 AND status IN ('ready', 'claimed')",
        [execution_id],
    )?;
    let demoted = query_execution(conn, execution_id).require("execution", execution_id)?;
    stage_execution_status_changed(pending, &demoted);
    Ok(true)
}

impl WorkDb {
    /// Record explicit operator forced-launch intent before claiming `execution_id`.
    pub fn record_operator_forced_start(&self, execution_id: &str) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        crate::dispatch_helpers::stamp_owner_or_board_start(&tx, execution_id)?;
        tx.commit()?;
        Ok(())
    }
}
