//! Durable ready-to-claimed admission shared by queued and board launches.
use crate::*;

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
    conn: &rusqlite::Transaction<'_>,
    pending: &mut PendingEvents,
    execution_id: &str,
) -> Result<DispatchClaimOutcome> {
    let before = query_execution(conn, execution_id)?;
    // An item declared for a repository other than its product's never starts.
    // Hold it on the item so a ready row is not rejected on every pass.
    if let Some(execution) = before.as_ref()
        && let Some(mismatch) = crate::bg_cross_product_target::repo_mismatch(conn, &execution.work_item_id)?
    {
        tracing::warn!(
            execution_id,
            work_item_id = %execution.work_item_id,
            %mismatch,
            "dispatch refused: declared repository differs from the product's",
        );
        crate::bg_cross_product_target::hold_for_repo_mismatch(conn, pending, &execution.work_item_id, &mismatch)?;
        return Ok(DispatchClaimOutcome::Rejected);
    }
    if demote_gated_execution(conn, pending, execution_id)? {
        return Ok(DispatchClaimOutcome::Rejected);
    }
    // Provider holds must survive explicit claim requests too. Other backoff
    // sources retain their existing scheduler-level admission policy.
    let updated = conn.execute(
        "UPDATE work_executions SET status = 'claimed' WHERE id = ?1 AND status = 'ready' AND (COALESCE(dispatch_not_before_source, '') NOT IN (?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) OR dispatch_not_before IS NULL OR CAST(dispatch_not_before AS INTEGER) <= CAST(strftime('%s','now') AS INTEGER)) AND NOT EXISTS (SELECT 1 FROM pr_review_batch_members m JOIN pr_review_batches b ON b.id = m.batch_id WHERE m.execution_id = work_executions.id AND b.quota_parked_reason IS NOT NULL)",
        params![
            execution_id,
            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_DRIVER_QUOTA,
            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT,
            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION,
            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_KIRO_CONCURRENCY,
            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_BEDROCK_CONCURRENCY,
            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_OPENROUTER_CONCURRENCY,
            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_BEDROCK_BUDGET,
            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_OPENROUTER_BUDGET,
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
            Err(err) if err.is::<DriverAllocationWait>() || err.is::<crate::DriverPacingSlotWait>() => {
                if let Some(parked) = query_execution(conn, execution_id)?
                    && before.as_ref().is_none_or(|prev| {
                        prev.dispatch_wait_reason != parked.dispatch_wait_reason
                            || prev.dispatch_not_before != parked.dispatch_not_before
                    })
                {
                    stage_execution_status_changed(pending, &parked);
                }
                return Ok(DispatchClaimOutcome::Rejected);
            }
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
        crate::project_plans::correction::open_execution_correction_in_tx(conn, pending, execution_id)?;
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
