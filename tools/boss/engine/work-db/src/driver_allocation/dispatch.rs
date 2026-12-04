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
                    let wait = DriverAllocationWait {
                        drivers: slot_wait.drivers.clone(),
                        until_epoch_s: 0,
                        split: slot_wait.split,
                    };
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
                    crate::driver_exhaustion::park_allocation(conn, execution_id, wait)?;
                    record_execution_driver_decision(
                        conn,
                        execution_id,
                        &execution.work_item_id,
                        &DriverDecision::allocation_wait(wait.split),
                        &now_string(),
                        &wait.drivers,
                    )?;
                }
                if let Some(slot_wait) = err.downcast_ref::<crate::DriverPacingSlotWait>() {
                    crate::driver_pacing::park_slot_wait(conn, execution_id, slot_wait)?;
                    record_execution_driver_decision(
                        conn,
                        execution_id,
                        &execution.work_item_id,
                        &DriverDecision::allocation_wait(slot_wait.split),
                        &now_string(),
                        &[],
                    )?;
                }
                if let Some(refused) = err.downcast_ref::<DriverAllocationRefused>() {
                    let failed = DriverDecision::allocation_failed(refused.split_at_decision);
                    if previous.as_ref() != Some(&failed) {
                        record_execution_driver_decision(
                            conn,
                            execution_id,
                            &execution.work_item_id,
                            &failed,
                            &now_string(),
                            &[],
                        )?;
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
    let decision = routing.decision;
    // Launch deferral parks with source `driver_quota` while keeping the
    // previous Allocation/pin decision. When the driver returns, refresh
    // produces the same decision; clear the stale wait label before the
    // equality early return so the card is no longer "Waiting for quota".
    conn.execute(
        "UPDATE work_executions
            SET dispatch_not_before = NULL,
                dispatch_not_before_source = NULL,
                dispatch_wait_reason = NULL,
                dispatch_wait_since = NULL
          WHERE id = ?1
            AND (dispatch_not_before_source = ?2
                 OR (dispatch_not_before_source IS NULL AND ?3 = 1))",
        params![
            execution_id,
            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_DRIVER_QUOTA,
            i32::from(previous.as_ref().is_some_and(|p| p.reason == REASON_ALLOCATION_WAIT)),
        ],
    )?;
    if previous.as_ref() == Some(&decision) {
        return Ok(Some(decision));
    }
    record_execution_driver_decision(
        conn,
        execution_id,
        &execution.work_item_id,
        &decision,
        &now_string(),
        &routing.exhausted_drivers,
    )?;
    tracing::info!(
        execution_id,
        ?previous,
        ?decision,
        "revalidated driver allocation before launch"
    );
    Ok(Some(decision))
}
