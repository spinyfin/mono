//! Worker-settings healing runs without holding the frontend accept loop.
//!
//! Request handlers do not read the settings files being rewritten. Dispatch
//! stays gated until healing finishes so a spawn cannot race that rewrite.
//! Lease reaping and guide recovery are awaited before their consumers start.

use super::*;
use std::path::PathBuf;
use tokio::task::JoinHandle;

/// Sweep worker `settings.json` files onto this build's stable `boss-event`
/// path. Returns a handle so the recovery gate can wait without holding
/// accept. `None` when `boss-event` was not resolved (nothing to heal).
pub(super) fn spawn_worker_settings_heal(
    server_state: &Arc<ServerState>,
    stable_boss_event_path: Option<PathBuf>,
) -> Option<JoinHandle<()>> {
    let stable_boss_event_path = stable_boss_event_path?;
    let worker_settings_dir = boss_engine_runtime::worker_setup::worker_settings_dir();
    tracing::info!(
        dir = %worker_settings_dir.display(),
        new_path = %stable_boss_event_path.display(),
        "healing boss-event path in worker settings files",
    );
    let state = server_state.clone();
    *state.background_startup.write().unwrap() = Some(boss_engine_runtime::startup_timing::StartupTimeline::begin(
        "background_startup",
    ));
    Some(boss_task_scope::spawn(async move {
        if let Err(err) = tokio::task::spawn_blocking(move || {
            boss_engine_runtime::worker_setup::heal_worker_settings_json(&worker_settings_dir, &stable_boss_event_path);
        })
        .await
        {
            tracing::warn!(?err, "engine startup: worker-settings heal task failed");
        }
        if let Some(timeline) = state.background_startup.write().unwrap().as_mut() {
            timeline.mark("worker_settings_heal");
        }
    }))
}

/// Reap prior-engine leases before any poller, watcher, or request can
/// acquire a short lease in this process.
pub(super) async fn reap_ladder_leases(server_state: &Arc<ServerState>) {
    let count =
        boss_engine_runtime::ladder_lease_reap::reap_orphaned_rung1_leases(server_state.cube_client.as_ref()).await;
    if count > 0 {
        tracing::warn!(count, "engine startup: reaped orphaned conflict-ladder leases");
    }
}

/// Recover guides before dispatch or frontend snapshots can observe their rows.
pub(super) async fn recover_review_guides(
    server_state: &Arc<ServerState>,
    post_bind: &mut boss_engine_runtime::startup_timing::StartupTimeline,
) {
    let recovery_state = server_state.clone();
    match tokio::task::spawn_blocking(move || {
        boss_engine_runtime::review_guide_validation::recover_orphaned_submissions(&recovery_state.work_db)
    })
    .await
    {
        Ok(Ok(report)) if !report.is_empty() => tracing::info!(
            published = ?report.published, skipped = ?report.skipped,
            "engine startup: recovered review-guide submissions",
        ),
        Ok(Ok(_)) => {}
        Ok(Err(err)) => tracing::warn!(?err, "engine startup: review-guide submission recovery failed"),
        Err(err) => tracing::warn!(?err, "engine startup: review-guide submission recovery task failed"),
    }
    post_bind.mark("review_guide_submission_recovery");
    let state = server_state.clone();
    if let Err(err) = tokio::task::spawn_blocking(move || {
        state.reenqueue_pre_start_failed_review_guides(&boss_work_db::GhPrStateChecker)
    })
    .await
    {
        tracing::warn!(?err, "engine startup: review-guide re-enqueue task failed");
    }
    post_bind.mark("review_guide_reenqueue");
}

/// Lift the startup-recovery dispatch gate. When worker-settings heal is
/// still running, wait for it so a spawn cannot race the settings rewrite;
/// the accept loop does not wait.
pub(super) fn lift_recovery_gate_after_heal(
    server_state: &Arc<ServerState>,
    heal: Option<JoinHandle<()>>,
) -> Option<JoinHandle<()>> {
    let coordinator = server_state.execution_coordinator.clone();
    let state = server_state.clone();
    if let Some(heal) = heal {
        Some(boss_task_scope::spawn(async move {
            let _ = heal.await;
            coordinator.set_startup_recovery_pending(false);
            coordinator.kick();
            if let Some(timeline) = state.background_startup.write().unwrap().as_mut() {
                timeline.mark("dispatch_gate_lifted");
            }
        }))
    } else {
        coordinator.set_startup_recovery_pending(false);
        coordinator.kick();
        None
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::test_server_state;
    use super::*;
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn dispatch_gate_waits_for_heal_and_exposes_completion() {
        let (state, _dir) = test_server_state();
        state.execution_coordinator.set_startup_recovery_pending(true);
        *state.background_startup.write().unwrap() = Some(boss_engine_runtime::startup_timing::StartupTimeline::begin(
            "background_startup",
        ));
        let (release, wait) = oneshot::channel();
        let healing_state = state.clone();
        let heal = tokio::spawn(async move {
            wait.await.unwrap();
            healing_state
                .background_startup
                .write()
                .unwrap()
                .as_mut()
                .unwrap()
                .mark("worker_settings_heal");
        });
        let gate = lift_recovery_gate_after_heal(&state, Some(heal)).unwrap();
        tokio::task::yield_now().await;
        assert!(state.execution_coordinator.startup_recovery_pending());
        assert!(
            build_engine_health_report(&state)
                .background_startup
                .unwrap()
                .steps
                .is_empty()
        );
        release.send(()).unwrap();
        gate.await.unwrap();
        assert!(!state.execution_coordinator.startup_recovery_pending());
        let report = build_engine_health_report(&state);
        let ledger = report.background_startup.unwrap();
        let heal = ledger.steps.iter().find(|s| s.name == "worker_settings_heal").unwrap();
        let gate = ledger.steps.iter().find(|s| s.name == "dispatch_gate_lifted").unwrap();
        assert!(gate.since_phase_start_ms >= heal.since_phase_start_ms);
        let wire = serde_json::to_value(FrontendEvent::EngineHealthResult {
            report: build_engine_health_report(&state),
        })
        .unwrap();
        assert_eq!(wire["report"]["background_startup"]["phase"], "background_startup");
    }

    #[tokio::test]
    async fn dispatch_gate_lifts_immediately_without_heal() {
        let (state, _dir) = test_server_state();
        state.execution_coordinator.set_startup_recovery_pending(true);
        assert!(lift_recovery_gate_after_heal(&state, None).is_none());
        assert!(!state.execution_coordinator.startup_recovery_pending());
    }

    #[tokio::test]
    async fn dispatch_gate_lifts_when_heal_panics() {
        let (state, _dir) = test_server_state();
        state.execution_coordinator.set_startup_recovery_pending(true);
        let heal = tokio::spawn(async { panic!("simulated heal panic") });
        lift_recovery_gate_after_heal(&state, Some(heal))
            .unwrap()
            .await
            .unwrap();
        assert!(!state.execution_coordinator.startup_recovery_pending());
    }
}
