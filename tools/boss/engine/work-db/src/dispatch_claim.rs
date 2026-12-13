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

pub(crate) fn claim_execution_in_tx(
    conn: &Connection,
    pending: &mut PendingEvents,
    execution_id: &str,
) -> Result<DispatchClaimOutcome> {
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

/// Atomically move a `ready` or `claimed` execution back to `waiting_dependency`.
/// When `blocker_id` names the gating prerequisite, persists `waiting_dependency`
/// and that blocker so diagnose, CLI, and cards report the real wait instead of
/// leaving a stale startup phase (`dispatching` / `preparing_workspace`). When
/// `blocker_id` is `None`, clears any stale dispatch-wait columns.
pub(crate) fn demote_execution_to_waiting_dependency_on(
    conn: &Connection,
    execution_id: &str,
    blocker_id: Option<&str>,
) -> Result<bool> {
    let affected = if let Some(blocker_id) = blocker_id {
        let now = now_string();
        let reason = boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_WAITING_DEPENDENCY;
        conn.execute(
            "UPDATE work_executions
             SET status = 'waiting_dependency',
                 dispatch_wait_since = CASE
                     WHEN dispatch_wait_reason IS ?2 AND dispatch_wait_blocker_id IS ?4 THEN dispatch_wait_since
                     ELSE ?3
                 END,
                 dispatch_wait_reason = ?2,
                 dispatch_wait_blocker_id = ?4
             WHERE id = ?1
               AND status IN ('ready', 'claimed')",
            params![execution_id, reason, now, blocker_id],
        )?
    } else {
        conn.execute(
            "UPDATE work_executions
             SET status = 'waiting_dependency',
                 dispatch_wait_reason = NULL,
                 dispatch_wait_since = NULL,
                 dispatch_wait_blocker_id = NULL
             WHERE id = ?1
               AND status IN ('ready', 'claimed')",
            params![execution_id],
        )?
    };
    Ok(affected > 0)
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
    {
        return Ok(false);
    }
    let prereqs = deps::gating_prereqs_for(conn, &execution.work_item_id)?;
    if prereqs.is_empty() {
        return Ok(false);
    }
    // Unlike background reconciliation, this is the owner of the claim.
    if !demote_execution_to_waiting_dependency_on(conn, execution_id, prereqs.first().map(String::as_str))? {
        return Ok(false);
    }
    let demoted = query_execution(conn, execution_id).require("execution", execution_id)?;
    stage_execution_status_changed(pending, &demoted);
    Ok(true)
}
