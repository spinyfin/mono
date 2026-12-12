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
        // Persist a failed-decision audit even when allocation is refused, so
        // launch composition records why the row cannot run. Other errors
        // roll the transaction back.
        if result.is_ok()
            || result.as_ref().err().is_some_and(|err| {
                err.downcast_ref::<DriverAllocationRefused>().is_some() || err.is::<DriverAllocationWait>()
            })
        {
            tx.commit()?;
        }
        result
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
                        record_execution_driver_decision(
                            conn,
                            execution_id,
                            &execution.work_item_id,
                            &decision,
                            &now_string(),
                            &wait.drivers,
                        )?;
                    }
                }
                if let Some(refused) = err.downcast_ref::<DriverAllocationRefused>() {
                    let failed = DriverDecision::allocation_failed(refused.split_at_decision);
                    stamp_allocated_driver(conn, execution_id, &failed)?;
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
    // Launch deferral parks with source `driver_quota` or `driver_cli_admission` while keeping the
    // previous Allocation/pin decision. When the driver returns, refresh
    // produces the same decision; clear the stale wait label before the
    // equality early return so the card is no longer "Waiting for quota".
    conn.execute(
        "UPDATE work_executions SET dispatch_not_before=NULL, dispatch_not_before_source=NULL, dispatch_wait_reason=NULL
         WHERE id=?1 AND dispatch_not_before_source IN (?2, ?3, ?4)",
        params![
            execution_id,
            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_DRIVER_QUOTA,
            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION,
            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_KIRO_CONCURRENCY
        ],
    )?;
    if previous.as_ref() == Some(&decision) {
        stamp_allocated_driver(conn, execution_id, &decision)?;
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
