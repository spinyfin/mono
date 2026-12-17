//! Shared teardown and provider-limit requeue after live recovery cannot continue.

use super::*;
use crate::driver::{ProviderLimitKind, ProviderLimitSignal, WorkerErrorClass};

/// Whether `transient_recovery` should hand a trailing provider-limit error to
/// [`requeue`] (feeding concurrency limiters and bounding Bedrock retries)
/// rather than consuming a generic transient retry slot.
pub(super) fn should_requeue(driver_name: &str, signal: &ProviderLimitSignal, now_epoch_secs: i64) -> bool {
    signal.worker_error_class(now_epoch_secs) == WorkerErrorClass::QuotaExhausted
        || (driver_name == boss_protocol::DRIVER_SLUG_BEDROCK && signal.kind == ProviderLimitKind::RateLimit)
}

pub(super) async fn requeue(
    cx: &RecoveryContext<'_>,
    execution: &WorkExecution,
    driver_name: &str,
    signal: &ProviderLimitSignal,
    now_epoch_secs: i64,
    outcome: &mut TransientRecoveryOutcome,
    occupancy: Option<&dyn WorkspaceOccupancy>,
) {
    requeue_inner::<false>(cx, execution, driver_name, signal, now_epoch_secs, outcome, occupancy).await;
}

/// Same as [`requeue`], but the live refusal already counted this stall.
pub(super) async fn requeue_already_observed(
    cx: &RecoveryContext<'_>,
    execution: &WorkExecution,
    driver_name: &str,
    signal: &ProviderLimitSignal,
    now_epoch_secs: i64,
    outcome: &mut TransientRecoveryOutcome,
    occupancy: Option<&dyn WorkspaceOccupancy>,
) {
    requeue_inner::<true>(cx, execution, driver_name, signal, now_epoch_secs, outcome, occupancy).await;
}

async fn requeue_inner<const ALREADY_OBSERVED: bool>(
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
    let detail = if signal.worker_error_class(now_epoch_secs) == WorkerErrorClass::QuotaExhausted {
        crate::driver::format_quota_terminal_detail(driver_name, signal)
    } else {
        signal.provider_message.clone()
    };
    let reason = format!("{driver_name} provider limit: {detail}");
    let requeue = if ALREADY_OBSERVED {
        work_db.requeue_provider_limit_already_observed(execution_id, driver_name, signal, now_epoch_secs, &reason)
    } else {
        work_db.requeue_provider_limit(execution_id, driver_name, signal, now_epoch_secs, &reason)
    };
    match requeue {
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
        Ok(ProviderLimitRequeue::RetryBudgetExhausted) => {
            tracing::warn!(
                execution_id,
                work_item_id = %execution.work_item_id,
                driver = driver_name,
                retries = execution.transient_failure_count,
                error = %signal.provider_message,
                "transient-recovery: provider-limit retry budget exhausted (not requeued)",
            );
            dispatch_events
                .emit(
                    DispatchEvent::new(Stage::TransientRecoveryExhausted, Outcome::Error, execution_id)
                        .with_work_item(&execution.work_item_id)
                        .with_details(serde_json::json!({"class": "provider_limit", "driver": driver_name,
                                "prior_attempts": execution.transient_failure_count,
                                "error": signal.provider_message})),
                )
                .await;
            outcome.escalated += 1;
            coordinator.kick();
        }
        Ok(ProviderLimitRequeue::AlreadySettled) => {}
        Err(err) => tracing::warn!(execution_id, ?err, "could not requeue provider-limited worker"),
    }
}
