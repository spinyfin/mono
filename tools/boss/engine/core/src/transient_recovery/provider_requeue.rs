//! Shared teardown and provider-limit requeue after live recovery cannot continue.

use super::*;
use crate::driver::ProviderLimitSignal;

pub(super) async fn requeue(
    cx: &RecoveryContext<'_>,
    execution: &WorkExecution,
    driver_name: &str,
    signal: &ProviderLimitSignal,
    now_epoch_secs: i64,
    outcome: &mut TransientRecoveryOutcome,
    occupancy: Option<&dyn WorkspaceOccupancy>,
) {
    let execution_id = &execution.id;
    let RecoveryContext {
        work_db,
        reaper,
        cube_client,
        host_adapters,
        dispatch_events,
        coordinator,
        ..
    } = cx;
    let pane_outcome = release_slot(*reaper, execution_id).await;
    if pane_outcome != PaneReleaseOutcome::Reaped {
        tracing::info!(
            execution_id,
            ?pane_outcome,
            "quota-hit worker was not requeued this tick: pane release did not reap"
        );
        return;
    }
    release_predecessor_lease(work_db, *cube_client, *host_adapters, execution, occupancy).await;
    let reason = format!(
        "Requeued after {driver_name} provider limit: {}",
        crate::driver::format_quota_terminal_detail(driver_name, signal)
    );
    match work_db.requeue_provider_limit(execution_id, driver_name, signal, now_epoch_secs, &reason) {
        Ok(ProviderLimitRequeue::Requeued(_)) => {
            outcome.resumed += 1;
            dispatch_events
                .emit(
                    DispatchEvent::new(Stage::TransientRecovery, Outcome::Ok, execution_id)
                        .with_work_item(&execution.work_item_id)
                        .with_details(serde_json::json!({"class": "provider_limit", "driver": driver_name,
                        "reset_epoch_s": signal.reset_epoch_s, "error": signal.provider_message})),
                )
                .await;
            coordinator.kick();
        }
        Ok(ProviderLimitRequeue::OrphanedForRoleRecovery) => {
            dispatch_events
                .emit(
                    DispatchEvent::new(Stage::TransientRecovery, Outcome::Ok, execution_id)
                        .with_work_item(&execution.work_item_id)
                        .with_details(serde_json::json!({"class": "provider_limit", "driver": driver_name,
                                "action": "orphaned_for_role_recovery", "reset_epoch_s": signal.reset_epoch_s,
                                "error": signal.provider_message})),
                )
                .await;
            coordinator.kick();
        }
        Ok(ProviderLimitRequeue::AlreadySettled) => {}
        Err(err) => tracing::warn!(execution_id, ?err, "could not requeue provider-limited worker"),
    }
}
