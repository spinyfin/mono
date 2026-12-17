//! Worker-settings healing runs without holding the frontend accept loop.
//!
//! Request handlers do not read the settings files being rewritten. Dispatch
//! stays gated until healing finishes so a spawn cannot race that rewrite.
//! Lease reaping and guide recovery are awaited before their consumers start.
//!
//! Fixture engines (`isolation.is_test_fixture`) skip the stable `boss-event`
//! install, the settings heal, and the ladder-lease reap. Those steps write
//! under `$HOME` / `$TMPDIR` and talk to the real cube pool, which a
//! `--socket-path` fixture still inherits. Fixture worker spawns also omit
//! the stable-bin-dir candidate so hooks resolve this checkout's build
//! instead of the installed engine's shim.

use super::*;
use std::path::{Path, PathBuf};
use tokio::task::JoinHandle;

/// Stable-bin-dir candidate for spawn-time `boss-event` resolution.
///
/// Production engines install the shim into the state-root `bin` and keep
/// resolving it there. Fixture engines inherit the production `$HOME`, so
/// that candidate is the installed engine's copy — they pass `None` and let
/// resolution fall through to their own runfiles / bazel-bin build.
pub(super) fn boss_event_stable_bin_dir(is_test_fixture: bool) -> Option<PathBuf> {
    stable_bin_dir_for(is_test_fixture, boss_log_files::default_state_root().as_deref())
}

/// Pure form of [`boss_event_stable_bin_dir`] so the fixture rule is testable
/// without the process-global `$HOME` / test state root.
fn stable_bin_dir_for(is_test_fixture: bool, state_root: Option<&Path>) -> Option<PathBuf> {
    if is_test_fixture {
        return None;
    }
    state_root.map(|root| root.join("bin"))
}

/// Copy this build's `boss-event` into `$HOME/Library/Application Support/Boss/bin`
/// so hook paths baked into worker settings survive a `bazel clean`.
///
/// Resolution skips the stable-bin-dir candidate (pass `None`) so we copy
/// from the original source rather than re-copying a previous install.
/// Missing `boss-event` logs a warning and returns `None`; the first worker
/// spawn then hard-fails instead of baking a bare name.
///
/// Fixture engines return `None` without touching disk: they inherit the
/// real `$HOME`, so the copy would replace the installed engine's shim.
pub(super) fn install_stable_boss_event(is_test_fixture: bool) -> Option<PathBuf> {
    if is_test_fixture {
        tracing::info!("test-fixture mode: skipping stable boss-event install");
        return None;
    }
    let engine_path = std::env::current_exe().unwrap_or_default();
    let workspace_dir = std::env::var_os("BUILD_WORKSPACE_DIRECTORY").map(PathBuf::from);
    let env_override = std::env::var_os("BOSS_EVENT_BIN").map(PathBuf::from);
    let boss_bin_dir = std::env::var_os("BOSS_BIN_DIR").map(PathBuf::from);
    match boss_execution_runner::resolve_boss_event_binary(
        &engine_path,
        workspace_dir.as_deref(),
        env_override.as_deref(),
        boss_bin_dir.as_deref(),
        None,
    ) {
        Some(current_shim) => {
            if let Some(home) = std::env::var_os("HOME") {
                let stable_bin_dir = PathBuf::from(home).join("Library/Application Support/Boss/bin");
                match boss_execution_runner::install_boss_event_to_stable_bin(&current_shim, &stable_bin_dir) {
                    Ok(stable) => {
                        tracing::info!(
                            stable_path = %stable.display(),
                            source_path = %current_shim.display(),
                            "boss-event installed to stable bin dir",
                        );
                        Some(stable)
                    }
                    Err(err) => {
                        tracing::warn!(
                            ?err,
                            source_path = %current_shim.display(),
                            "failed to install boss-event to stable bin dir; \
                             new workers will use the resolved path",
                        );
                        Some(current_shim)
                    }
                }
            } else {
                Some(current_shim)
            }
        }
        None => {
            tracing::warn!(
                "boss-event binary not found at engine startup (checked BOSS_EVENT_BIN, \
                 BOSS_BIN_DIR, runfiles, bazel-bin, and engine-sibling); \
                 skipping stable-install and settings heal. \
                 Worker spawns will hard-fail until boss-event is resolvable."
            );
            None
        }
    }
}

/// Sweep worker `settings.json` files onto this build's stable `boss-event`
/// path. Returns a handle so the recovery gate can wait without holding
/// accept. `None` when `boss-event` was not resolved (nothing to heal) or
/// when this is a fixture engine (the inherited `$TMPDIR` is the production
/// worker-settings directory).
pub(super) fn spawn_worker_settings_heal(
    server_state: &Arc<ServerState>,
    stable_boss_event_path: Option<PathBuf>,
    is_test_fixture: bool,
) -> Option<JoinHandle<()>> {
    if is_test_fixture {
        tracing::info!("test-fixture mode: skipping worker-settings heal");
        return None;
    }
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
///
/// Fixture engines skip this: the reap lists the real cube pool and matches
/// by hostname, so it can force-release a live production engine's in-flight
/// short lease.
pub(super) async fn reap_ladder_leases(server_state: &Arc<ServerState>, is_test_fixture: bool) {
    if is_test_fixture {
        tracing::info!("test-fixture mode: skipping ladder lease reap");
        return;
    }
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
        boss_engine_runtime::review_guide_validation::recover_orphaned_submissions(
            &recovery_state.work_db,
            boss_review_guide::ConciseCheckPolicy::from_concise_enabled(
                recovery_state
                    .feature_flags
                    .is_enabled(boss_feature_flags::REVIEW_GUIDE_CONCISE_FORMAT_FLAG),
            ),
        )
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

    #[test]
    fn fixture_engine_does_not_install_stable_boss_event() {
        assert!(
            install_stable_boss_event(true).is_none(),
            "a fixture must not copy boss-event into $HOME/Library/Application Support/Boss/bin"
        );
    }

    #[test]
    fn fixture_engine_omits_stable_bin_dir_from_spawn_resolution() {
        let dir = tempfile::TempDir::new().unwrap();
        let engine = dir.path().join("engine");
        std::fs::write(&engine, b"").unwrap();

        // An installed engine's shim under the state-root bin dir.
        let state_root = dir.path().join("state-root");
        let stable_bin = state_root.join("bin");
        std::fs::create_dir_all(&stable_bin).unwrap();
        let installed_shim = stable_bin.join("boss-event");
        std::fs::write(&installed_shim, b"installed").unwrap();

        // The fixture's own checkout build, in runfiles beside the engine.
        let checkout_shim = dir
            .path()
            .join("engine.runfiles/_main/tools/boss/event-shim/boss-event");
        std::fs::create_dir_all(checkout_shim.parent().unwrap()).unwrap();
        std::fs::write(&checkout_shim, b"fixture").unwrap();

        let stable = stable_bin_dir_for(true, Some(&state_root));
        assert!(
            stable.is_none(),
            "a fixture must not resolve boss-event from the state root's bin directory"
        );
        let resolved = boss_execution_runner::resolve_boss_event_binary(&engine, None, None, None, stable.as_deref());
        assert_eq!(
            resolved.as_deref(),
            Some(checkout_shim.as_path()),
            "a fixture must fall through to its own checkout build"
        );

        // The same state root is the production candidate: the assertion
        // above only means something if passing it would pick the installed
        // shim.
        let production_stable = stable_bin_dir_for(false, Some(&state_root));
        assert_eq!(production_stable.as_deref(), Some(stable_bin.as_path()));
        let production_resolved =
            boss_execution_runner::resolve_boss_event_binary(&engine, None, None, None, production_stable.as_deref());
        assert_eq!(production_resolved.as_deref(), Some(installed_shim.as_path()));
    }

    #[tokio::test]
    async fn fixture_engine_does_not_heal_worker_settings() {
        let (state, _dir) = test_server_state();
        assert!(
            spawn_worker_settings_heal(&state, Some(PathBuf::from("/stable/boss-event")), true).is_none(),
            "a fixture must not rewrite worker settings.json files under the inherited TMPDIR"
        );
    }

    struct RecordsWorkspaceList {
        listed: std::sync::atomic::AtomicBool,
    }

    boss_execution_contracts::stub_cube_client! { RecordsWorkspaceList {
        async fn list_workspaces(&self) -> anyhow::Result<Vec<boss_execution_contracts::CubeWorkspaceStatus>> {
            self.listed.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(Vec::new())
        }
    } }

    #[tokio::test]
    async fn fixture_engine_does_not_reap_ladder_leases() {
        let cube = std::sync::Arc::new(RecordsWorkspaceList {
            listed: std::sync::atomic::AtomicBool::new(false),
        });
        let (state, _dir) = super::super::tests::test_server_state_with_overrides(super::super::ServerStateOverrides {
            cube_client: Some(cube.clone()),
            ..Default::default()
        });
        reap_ladder_leases(&state, true).await;
        assert!(
            !cube.listed.load(std::sync::atomic::Ordering::SeqCst),
            "a fixture must not list the real cube pool for ladder-lease reap"
        );
    }
}
