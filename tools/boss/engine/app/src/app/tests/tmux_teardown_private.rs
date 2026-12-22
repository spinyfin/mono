use super::*;

/// Default hook ingress and lifecycle capture share the same tails and locks.
#[tokio::test]
async fn server_state_run_cost_capture_shares_tails_with_process_capture_by_default() {
    let (temp, db) = boss_work_db::test_support::open_db();
    let cfg = Arc::new(RuntimeConfig::from_parts(
        boss_engine_runtime::config::WorkConfig::builder()
            .cwd(temp.path().to_path_buf())
            .db_path(temp.path().join("state.db"))
            .build(),
        None,
    ));
    let state = ServerState::new_arc_with_app_pid_and_merge_probe(
        cfg,
        None,
        None,
        ServerStateOverrides {
            work_db: Some(db),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(std::ptr::eq(
        state.run_cost_capture.as_ref(),
        boss_engine_runtime::run_cost::process_run_cost_capture(),
    ));
    let (isolated, _dir) = test_server_state();
    assert!(!std::ptr::eq(
        isolated.run_cost_capture.as_ref(),
        boss_engine_runtime::run_cost::process_run_cost_capture(),
    ));
}
