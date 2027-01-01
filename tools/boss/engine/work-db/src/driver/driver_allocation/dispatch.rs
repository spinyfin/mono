//! Revalidate saved allocations at dispatch boundaries, never on hook reads.

use super::*;

#[work_db_boundary::instrument]
impl WorkDb {
    /// Prepare the durable routing decision immediately before composing a
    /// new launch. A share can be disabled while cube prepares the workspace,
    /// after the initial dispatch claim. Running workers keep their routing:
    /// ordinary decision reads never call this method.
    pub fn refresh_execution_driver_decision(&self, execution_id: &str) -> Result<Option<DriverDecision>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = refresh_execution_driver_decision_conn(&tx, execution_id);
        // Persist a failed-decision audit even when allocation is refused or
        // waiting, so launch composition records why the row cannot run. Other
        // errors roll the transaction back.
        match result {
            Ok(decision) => {
                tx.commit()?;
                Ok(decision)
            }
            Err(err) => {
                if let Some(slot_wait) = err.downcast_ref::<crate::DriverPacingSlotWait>() {
                    let wait = DriverAllocationWait::builder()
                        .drivers(slot_wait.drivers.clone())
                        .until_epoch_s(0)
                        .maybe_split(slot_wait.split)
                        .build();
                    tx.commit()?;
                    return Err(anyhow::Error::new(wait));
                }
                if err.downcast_ref::<DriverAllocationRefused>().is_some() || err.is::<DriverAllocationWait>() {
                    tx.commit()?;
                }
                Err(err)
            }
        }
    }
}

pub(crate) fn refresh_execution_driver_decision_conn(
    conn: &Connection,
    execution_id: &str,
) -> Result<Option<DriverDecision>> {
    let previous = get_execution_driver_decision_conn(conn, execution_id)?;
    let Some(execution) = query_execution(conn, execution_id)? else {
        return Ok(previous);
    };
    let routing =
        match decide_execution_driver_for_probe(conn, &execution.work_item_id, execution.kind, Some(execution_id)) {
            Ok(routing) => routing,
            Err(err) => {
                if let Some(wait) = err.downcast_ref::<DriverAllocationWait>() {
                    let parked = crate::driver_exhaustion::park_allocation(conn, execution_id, wait)?;
                    let decision = DriverDecision::allocation_wait(wait.split);
                    // A repeated admission wait changes nothing, so it must not
                    // rewrite the audit row on every evaluation.
                    if parked || wait.admission.is_none() || previous.as_ref() != Some(&decision) {
                        let routing = stamp_trial(
                            ProbeDriverRouting::new(decision, wait.drivers.clone()),
                            err.downcast_ref::<TrialAssignment>().copied(),
                        );
                        if record_execution_driver_decision_with_overflow(
                            conn,
                            execution_id,
                            &execution.work_item_id,
                            &now_string(),
                            &routing,
                        )? {
                            crate::route_shadow::mark_decision(conn, execution_id);
                        }
                    }
                }
                if let Some(slot_wait) = err.downcast_ref::<crate::DriverPacingSlotWait>() {
                    crate::driver_pacing::park_slot_wait(conn, execution_id, slot_wait)?;
                    if record_execution_driver_decision(
                        conn,
                        execution_id,
                        &execution.work_item_id,
                        &DriverDecision::allocation_wait(slot_wait.split),
                        &now_string(),
                        &slot_wait.drivers,
                    )? {
                        crate::route_shadow::mark_decision(conn, execution_id);
                    }
                }
                if let Some(refused) = err.downcast_ref::<DriverAllocationRefused>() {
                    let failed = DriverDecision::allocation_failed(refused.split_at_decision);
                    stamp_allocated_driver(conn, execution_id, &failed)?;
                    if previous.as_ref() != Some(&failed) {
                        if record_execution_driver_decision(
                            conn,
                            execution_id,
                            &execution.work_item_id,
                            &failed,
                            &now_string(),
                            &[],
                        )? {
                            crate::route_shadow::mark_decision(conn, execution_id);
                        }
                        tracing::info!(
                            execution_id,
                            ?previous,
                            ?failed,
                            "recorded allocation refusal before launch"
                        );
                    }
                }
                return Err(err);
            }
        };
    // Launch deferral parks with source `driver_quota` or `driver_cli_admission` while keeping the
    // previous Allocation/pin decision. When the driver returns, refresh
    // produces the same decision; clear the stale wait label before the
    // equality early return so the card is no longer "Waiting for quota".
    // Pacing slot waits have a null source plus an allocation_wait decision;
    // those also clear, including dispatch_wait_since, so the card is not stuck.
    let cleared_wait = conn.execute(
        "UPDATE work_executions
            SET dispatch_not_before = NULL,
                dispatch_not_before_source = NULL,
                dispatch_wait_reason = NULL,
                dispatch_wait_since = NULL
          WHERE id = ?1
            AND (dispatch_not_before_source IN (?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 OR (dispatch_not_before_source IS NULL AND ?9 = 1))",
        params![
            execution_id,
            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_DRIVER_QUOTA,
            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION,
            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_KIRO_CONCURRENCY,
            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_BEDROCK_CONCURRENCY,
            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_OPENROUTER_CONCURRENCY,
            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_BEDROCK_BUDGET,
            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_OPENROUTER_BUDGET,
            i32::from(previous.as_ref().is_some_and(|p| p.reason == REASON_ALLOCATION_WAIT)),
        ],
    )?;
    let previous_trial = conn
        .query_row(
            "SELECT json_extract(split_at_decision, '$.trial_key'),
                    json_extract(split_at_decision, '$.trial_arm')
               FROM execution_driver_decisions WHERE execution_id = ?1",
            [execution_id],
            |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()?
        .unwrap_or_default();
    if previous.as_ref() == Some(&routing.decision)
        && previous_trial.0.as_deref() == routing.trial_key
        && previous_trial.1.as_deref() == routing.trial_arm
    {
        stamp_allocated_driver(conn, execution_id, &routing.decision)?;
        if cleared_wait > 0 {
            crate::route_shadow::mark_decision(conn, execution_id);
        } else {
            crate::route_shadow::mark_decision_if_inputs_changed(conn, execution_id);
        }
        return Ok(Some(routing.decision));
    }
    let changed = record_execution_driver_decision_with_overflow(
        conn,
        execution_id,
        &execution.work_item_id,
        &now_string(),
        &routing,
    )?;
    if changed || cleared_wait > 0 {
        crate::route_shadow::mark_decision(conn, execution_id);
    } else {
        crate::route_shadow::mark_decision_if_inputs_changed(conn, execution_id);
    }
    tracing::info!(
        execution_id,
        ?previous,
        decision = ?routing.decision,
        "revalidated driver allocation before launch"
    );
    Ok(Some(routing.decision))
}
