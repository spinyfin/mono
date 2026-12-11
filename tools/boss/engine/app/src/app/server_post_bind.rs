//! Post-bind work that request handlers do not wait on.
//!
//! These steps used to run on the frontend accept path. Isolated-engine
//! ledgers showed `worker_settings_heal` owning ~2s of a ~2–3s post-bind;
//! review-guide recovery and ladder-lease reap can also stall on cube/`gh`.
//! Health, products, and board handlers do not read that state, so the
//! accept loop starts without them. Dispatch stays gated until
//! `worker_settings_heal` finishes so a spawn cannot clobber a settings
//! file the sweep is rewriting.

use super::*;
use std::path::PathBuf;
use tokio::task::JoinHandle;

/// Sweep worker `settings.json` files onto this build's stable `boss-event`
/// path. Returns a handle so the recovery gate can wait without holding
/// accept. `None` when `boss-event` was not resolved (nothing to heal).
pub(super) fn spawn_worker_settings_heal(stable_boss_event_path: Option<PathBuf>) -> Option<JoinHandle<()>> {
    let stable_boss_event_path = stable_boss_event_path?;
    let worker_settings_dir = boss_engine_runtime::worker_setup::worker_settings_dir();
    tracing::info!(
        dir = %worker_settings_dir.display(),
        new_path = %stable_boss_event_path.display(),
        "healing boss-event path in worker settings files",
    );
    Some(boss_task_scope::spawn(async move {
        let started = std::time::Instant::now();
        if let Err(err) = tokio::task::spawn_blocking(move || {
            boss_engine_runtime::worker_setup::heal_worker_settings_json(&worker_settings_dir, &stable_boss_event_path);
        })
        .await
        {
            tracing::warn!(?err, "engine startup: worker-settings heal task failed");
        }
        tracing::info!(
            phase = "post_accept",
            step = "worker_settings_heal",
            step_ms = started.elapsed().as_millis() as u64,
            "startup timing",
        );
    }))
}

/// Reap cube workspace leases left by a prior engine's conflict-ladder
/// rung-1 attempt. Independent of in-flight execution reconcile; request
/// handlers do not read these leases.
pub(super) fn spawn_ladder_lease_reap(server_state: &Arc<ServerState>) {
    let cube_client = server_state.cube_client.clone();
    boss_task_scope::spawn(async move {
        let started = std::time::Instant::now();
        let ladder_leases_reaped =
            boss_engine_runtime::ladder_lease_reap::reap_orphaned_rung1_leases(cube_client.as_ref()).await;
        if ladder_leases_reaped > 0 {
            tracing::warn!(
                count = ladder_leases_reaped,
                "engine startup: reaped conflict-ladder rung-1 leases orphaned by a prior engine instance",
            );
        }
        tracing::info!(
            phase = "post_accept",
            step = "ladder_lease_reap",
            step_ms = started.elapsed().as_millis() as u64,
            "startup timing",
        );
    });
}

/// Publish guides stored as rejected proposals, then re-enqueue guides that
/// failed before start on an earlier build. Best-effort; a slow `gh` must
/// not hold the accept loop. Review-guide RPCs may briefly miss recovered
/// jobs until this finishes and kicks dispatch.
pub(super) fn spawn_review_guide_startup_recovery(server_state: Arc<ServerState>) {
    boss_task_scope::spawn(async move {
        let recovery_started = std::time::Instant::now();
        let recovery_state = server_state.clone();
        match tokio::task::spawn_blocking(move || {
            boss_engine_runtime::review_guide_validation::recover_orphaned_submissions(&recovery_state.work_db)
        })
        .await
        {
            Ok(Ok(report)) if !report.is_empty() => tracing::info!(
                published = report.published.len(),
                skipped = report.skipped.len(),
                published_ids = ?report.published,
                skipped_ids = ?report.skipped,
                "engine startup: recovered review-guide submissions that had been refused for a wrongly closed attempt",
            ),
            Ok(Ok(_)) => {}
            Ok(Err(err)) => tracing::warn!(?err, "engine startup: review-guide submission recovery failed"),
            Err(err) => tracing::warn!(?err, "engine startup: review-guide submission recovery task failed"),
        }
        tracing::info!(
            phase = "post_accept",
            step = "review_guide_submission_recovery",
            step_ms = recovery_started.elapsed().as_millis() as u64,
            "startup timing",
        );
        let reenqueue_started = std::time::Instant::now();
        if let Err(err) = tokio::task::spawn_blocking({
            let state = server_state.clone();
            move || state.reenqueue_pre_start_failed_review_guides(&boss_work_db::GhPrStateChecker)
        })
        .await
        {
            tracing::warn!(?err, "engine startup: review-guide re-enqueue task failed");
        }
        tracing::info!(
            phase = "post_accept",
            step = "review_guide_reenqueue",
            step_ms = reenqueue_started.elapsed().as_millis() as u64,
            "startup timing",
        );
        server_state.execution_coordinator.kick();
    });
}

/// Lift the startup-recovery dispatch gate. When worker-settings heal is
/// still running, wait for it so a spawn cannot race the settings rewrite;
/// the accept loop does not wait.
pub(super) fn lift_recovery_gate_after_heal(server_state: &Arc<ServerState>, heal: Option<JoinHandle<()>>) {
    let coordinator = server_state.execution_coordinator.clone();
    if let Some(heal) = heal {
        boss_task_scope::spawn(async move {
            let _ = heal.await;
            coordinator.set_startup_recovery_pending(false);
            coordinator.kick();
        });
    } else {
        coordinator.set_startup_recovery_pending(false);
        coordinator.kick();
    }
}
