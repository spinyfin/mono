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
/// autostart flag controls automatic implementation/design admission.
/// `continuation_admitted` carries revocable execution-scoped admission for
/// explicit starts, progression redispatches, and active-item recovery until a
/// later pause, Backlog move, or human-driven mark revokes it. Historical
/// `owner_started_at` provenance is kept separately for supersede checks.
/// Parking holds every kind.
pub(crate) fn work_item_admission_sql(execution: &str, task: &str) -> String {
    let parked = parking::parked_task_sql(task);
    format!(
        "({task}.id IS NULL OR (NOT {parked} AND (
            {execution}.kind IN ('pr_review', 'pr_review_guide', 'progression', 'answer_agent', 'automation_triage', 'ci_remediation', 'conflict_resolution')
            OR {task}.autostart = 1
            OR {execution}.continuation_admitted = 1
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
    let updated = conn.execute(
        "UPDATE work_executions
         SET status = 'ready',
             dispatch_wait_reason = CASE WHEN dispatch_wait_reason IN
                 ('dispatching', 'leasing_workspace', 'preparing_workspace') THEN NULL ELSE dispatch_wait_reason END,
             dispatch_wait_since = CASE WHEN dispatch_wait_reason IN
                 ('dispatching', 'leasing_workspace', 'preparing_workspace') THEN NULL ELSE dispatch_wait_since END
         WHERE id = ?1 AND status = 'claimed'",
        [execution_id],
    )?;
    if updated > 0 {
        let held = query_execution(conn, execution_id).require("execution", execution_id)?;
        stage_execution_status_changed(pending, &held);
    }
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

/// Prior explicit-start stamp columns captured before a forced or board launch
/// so a refused or rolled-back launch restores the row without leaving a
/// durable admission grant behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplicitStartStampSnapshot {
    pub owner_started_at: Option<String>,
    pub continuation_admitted: bool,
    pub created_via: Option<String>,
}

pub(crate) fn snapshot_explicit_start_stamp(
    conn: &Connection,
    execution_id: &str,
) -> Result<ExplicitStartStampSnapshot> {
    conn.query_row(
        "SELECT owner_started_at, continuation_admitted = 1, created_via
         FROM work_executions WHERE id = ?1",
        [execution_id],
        |row| {
            Ok(ExplicitStartStampSnapshot {
                owner_started_at: row.get(0)?,
                continuation_admitted: row.get(1)?,
                created_via: row.get(2)?,
            })
        },
    )
    .optional()?
    .ok_or_else(|| anyhow::anyhow!("execution {execution_id} not found"))
}

pub(crate) fn restore_explicit_start_stamp(
    conn: &Connection,
    execution_id: &str,
    snapshot: &ExplicitStartStampSnapshot,
) -> Result<()> {
    conn.execute(
        "UPDATE work_executions
         SET owner_started_at = ?2,
             continuation_admitted = ?3,
             created_via = ?4
         WHERE id = ?1",
        params![
            execution_id,
            snapshot.owner_started_at,
            i64::from(snapshot.continuation_admitted),
            snapshot.created_via,
        ],
    )?;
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
    /// Atomically stamp explicit operator forced-launch intent and claim
    /// `execution_id`. If the claim is rejected, already held, or refused by
    /// driver allocation, the prior explicit-start columns are restored in the
    /// same transaction so a refused launch never leaves a durable grant.
    pub fn claim_execution_for_forced_dispatch(
        &self,
        execution_id: &str,
    ) -> Result<(DispatchClaimOutcome, Option<ExplicitStartStampSnapshot>)> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let snapshot = snapshot_explicit_start_stamp(&tx, execution_id)?;
        crate::dispatch_helpers::stamp_owner_or_board_start(&tx, execution_id)?;
        let mut pending = PendingEvents::new();
        match claim_execution_in_tx(&tx, &mut pending, execution_id) {
            Ok(DispatchClaimOutcome::Won) => {
                commit_and_publish(tx, pending, self.event_bus())?;
                Ok((DispatchClaimOutcome::Won, Some(snapshot)))
            }
            Ok(outcome) => {
                restore_explicit_start_stamp(&tx, execution_id, &snapshot)?;
                commit_and_publish(tx, pending, self.event_bus())?;
                Ok((outcome, None))
            }
            Err(err) if err.downcast_ref::<crate::DriverAllocationRefused>().is_some() => {
                restore_explicit_start_stamp(&tx, execution_id, &snapshot)?;
                tx.commit()?;
                Err(err)
            }
            Err(err) => Err(err),
        }
    }

    /// Undo a forced-dispatch claim when worker reservation fails after
    /// [`Self::claim_execution_for_forced_dispatch`] won the claim, restoring
    /// both `claimed -> ready` and the prior explicit-start columns atomically.
    pub fn release_forced_dispatch_claim(
        &self,
        execution_id: &str,
        snapshot: &ExplicitStartStampSnapshot,
    ) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated = tx.execute(
            "UPDATE work_executions
             SET status = 'ready',
                 dispatch_wait_reason = CASE WHEN dispatch_wait_reason IN
                     ('dispatching', 'leasing_workspace', 'preparing_workspace') THEN NULL ELSE dispatch_wait_reason END,
                 dispatch_wait_since = CASE WHEN dispatch_wait_reason IN
                     ('dispatching', 'leasing_workspace', 'preparing_workspace') THEN NULL ELSE dispatch_wait_since END
             WHERE id = ?1 AND status = 'claimed'",
            [execution_id],
        )?;
        if updated > 0 {
            restore_explicit_start_stamp(&tx, execution_id, snapshot)?;
        }
        tx.commit()?;
        Ok(updated > 0)
    }

    /// Snapshot an execution's explicit-start admission stamp before a
    /// pause-bypass request mutates it, so a refused bypass can restore an
    /// existing held row without leaving a durable grant behind.
    pub fn snapshot_explicit_start_stamp_for_execution(
        &self,
        execution_id: &str,
    ) -> Result<ExplicitStartStampSnapshot> {
        let conn = self.connect()?;
        snapshot_explicit_start_stamp(&conn, execution_id)
    }

    /// Restore a previously snapshotted explicit-start stamp if `execution_id`
    /// is still unclaimed (`queued`, `ready`, or `waiting_dependency`).
    pub fn restore_explicit_start_stamp_if_unclaimed(
        &self,
        execution_id: &str,
        snapshot: &ExplicitStartStampSnapshot,
    ) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated = tx.execute(
            "UPDATE work_executions
             SET owner_started_at = ?2,
                 continuation_admitted = ?3,
                 created_via = ?4
             WHERE id = ?1 AND status IN ('queued', 'ready', 'waiting_dependency')",
            params![
                execution_id,
                snapshot.owner_started_at,
                i64::from(snapshot.continuation_admitted),
                snapshot.created_via,
            ],
        )?;
        tx.commit()?;
        Ok(updated > 0)
    }
}
