//! Stop ownership must outlast hooks, pane probes, and engine restarts.
use super::*;
use boss_engine_runtime::test_support::*;
use boss_protocol::ExecutionStatus;

fn stopping_worker(server: &ServerState, pid: i64, with_tmux: bool) -> boss_protocol::WorkExecution {
    let db = &server.work_db;
    let product = create_product(db);
    let item = create_active_chore(db, &product, "idle worker");
    let id = create_spawned_execution(db, &item, pid);
    let before = db.get_execution(&id).unwrap();
    if with_tmux {
        super::tmux_stub::install_teardown(server, &id, pid);
    }
    db.mark_execution_stopping(&id, "stale-worker-auto-reap: idle", None)
        .unwrap();
    before
}

fn simulate_restart(server: &ServerState, id: &str) {
    server
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE execution_worker_stops SET owner = 'previous-engine' WHERE execution_id = ?1",
            [id],
        )
        .unwrap();
}

#[tokio::test]
async fn live_hook_during_stop_cannot_reclaim_worker() {
    let (server, _dir) = test_server_state();
    let before = stopping_worker(&server, i64::from(std::process::id()), false);
    let stopping = server.work_db.get_execution(&before.id).unwrap();
    assert_eq!(
        server.converge_terminal_execution(&stopping, "post_tool_use").await,
        "engine_stop"
    );
    assert_eq!(
        server.work_db.get_execution(&before.id).unwrap().status,
        ExecutionStatus::Orphaned
    );
    assert!(server.live_worker_states.snapshot().is_empty());
    assert!(server.work_db.worker_stop_recorded(&before.id).unwrap());
}

#[tokio::test]
async fn restart_retries_teardown_and_pane_death_preserves_original_reason() {
    let (server, _dir) = test_server_state();
    let before = stopping_worker(&server, 4_194_303, true);
    simulate_restart(&server, &before.id);
    let stopping = server.work_db.get_execution(&before.id).unwrap();
    assert_eq!(
        server
            .converge_terminal_execution(&stopping, "interrupted_worker_stop")
            .await,
        "engine_stop"
    );
    assert!(server.work_db.worker_stops_to_retry().unwrap().is_empty());
    assert!(
        server
            .work_db
            .tmux_identity_for_execution(&before.id)
            .unwrap()
            .is_none()
    );
    // A queued pane-death probe may still hold the pre-stop live snapshot.
    boss_engine_runtime::dead_pane_sweep::reconcile_if_pane_dead(
        &server.work_db,
        &boss_dispatch_events::NoopDispatchEventSink,
        &before,
        boss_engine_utils::epoch_time::now_epoch_secs() + 600,
        None,
        None,
    )
    .await;
    let after = server.work_db.get_execution(&before.id).unwrap();
    assert_eq!(after.status, ExecutionStatus::Orphaned);
    assert_eq!(after.last_error.as_deref(), Some("stale-worker-auto-reap: idle"));
    assert!(
        server
            .work_db
            .readopt_inferred_terminal_execution(&before.id, "late hook", None)
            .is_err()
    );
}

#[tokio::test]
async fn restart_after_identity_clear_keeps_completed_stop_protected() {
    let (server, _dir) = test_server_state();
    let before = stopping_worker(&server, 4_194_303, true);
    let identity = server.work_db.tmux_identity_for_execution(&before.id).unwrap().unwrap();
    server
        .work_db
        .clear_tmux_identity_for_execution(&before.id, &identity.spawn_token)
        .unwrap();
    simulate_restart(&server, &before.id);
    assert!(server.work_db.worker_stops_to_retry().unwrap().is_empty());
    let stopping = server.work_db.get_execution(&before.id).unwrap();
    assert_eq!(
        server.converge_terminal_execution(&stopping, "post_tool_use").await,
        "engine_stop"
    );
    assert_eq!(
        server.work_db.get_execution(&before.id).unwrap().last_error.as_deref(),
        Some("stale-worker-auto-reap: idle")
    );
}

#[tokio::test]
async fn failed_restart_teardown_allows_live_worker_to_be_readopted() {
    let (server, _dir) = test_server_state();
    // No durable tmux identity: teardown must fail closed without signalling.
    let before = stopping_worker(&server, i64::from(std::process::id()), false);
    simulate_restart(&server, &before.id);
    let stopping = server.work_db.get_execution(&before.id).unwrap();
    assert_eq!(
        server
            .converge_terminal_execution(&stopping, "interrupted_worker_stop")
            .await,
        "engine_stop"
    );
    assert!(!server.work_db.worker_stop_recorded(&before.id).unwrap());
    assert_eq!(
        server.converge_terminal_execution(&stopping, "post_tool_use").await,
        "readopt"
    );
    assert_eq!(
        server.work_db.get_execution(&before.id).unwrap().status,
        ExecutionStatus::Running
    );
}

#[tokio::test]
async fn kill_switch_restores_unrecorded_stop_policy() {
    let (server, _dir) = test_server_state();
    server.feature_flags.set("worker_stop_provenance", false).unwrap();
    assert!(!boss_engine_runtime::stale_worker_sweep::StaleWorkerReaper::record_worker_stop(server.as_ref()));
}

#[tokio::test]
async fn unconfirmed_stop_without_live_survivor_remains_retryable() {
    let (server, _dir) = test_server_state();
    let before = stopping_worker(&server, 4_194_303, false);
    simulate_restart(&server, &before.id);
    let stopping = server.work_db.get_execution(&before.id).unwrap();
    assert_eq!(
        server
            .converge_terminal_execution(&stopping, "interrupted_worker_stop")
            .await,
        "engine_stop"
    );
    assert!(server.work_db.worker_stop_recorded(&before.id).unwrap());
    assert_eq!(server.work_db.worker_stops_to_retry().unwrap(), vec![before.id.clone()]);
    assert!(
        server
            .work_db
            .readopt_inferred_terminal_execution(&before.id, "late hook", None)
            .is_err()
    );
    assert_eq!(
        server.work_db.get_execution(&before.id).unwrap().last_error.as_deref(),
        Some("stale-worker-auto-reap: idle")
    );
}
