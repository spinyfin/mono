//! Shared tmux doubles, with adapters for opaque and private app fixtures.

pub use boss_engine_app_test_support::tmux_stub::*;

/// Give a teardown fixture the same durable identity a successful spawn writes.
/// The scripted server verifies the token twice before the real process reap.
pub(in crate::app) fn install_teardown_inner(server: &crate::app::ServerState, execution_id: &str, pane_pid: i64) {
    let db = &server.work_db;
    if db.list_runs(execution_id).unwrap().is_empty() {
        db.create_run(
            boss_protocol::CreateRunInput::builder()
                .execution_id(execution_id)
                .agent_id("worker-1")
                .build(),
        )
        .unwrap();
    }
    let token = format!("token-{execution_id}");
    assert!(
        db.record_tmux_spawn_intent_for_execution(
            execution_id,
            boss_tmux::TEST_SOCKET_PATH,
            "boss-test-worker",
            &token
        )
        .unwrap()
    );
    assert!(
        db.record_tmux_session_created_for_execution(execution_id, &token, pane_pid)
            .unwrap()
    );
    let env = format!("BOSS_SPAWN_TOKEN={token}\n");
    let (tmux, runner) = fake_tmux([ok(&env), ok("0"), ok(&env), ok(""), ok("")]);
    if pane_pid > 1 && unsafe { libc::getpgid(pane_pid as i32) } > 0 {
        runner.own_process(pane_pid, &token);
    }
    server.set_tmux_override_for_test(tmux);
}

pub fn install_teardown(server: &super::TestServer, execution_id: &str, pane_pid: i64) {
    install_teardown_inner(&server.inner, execution_id, pane_pid);
}

pub(in crate::app) fn seed_teardown_inner(server: &crate::app::ServerState) -> String {
    let product = boss_engine_runtime::test_support::create_product(&server.work_db);
    let item = boss_engine_runtime::test_support::create_active_chore(&server.work_db, &product, "tmux worker");
    let execution = boss_engine_runtime::test_support::create_old_execution(&server.work_db, &item);
    install_teardown_inner(server, &execution, 4_194_303);
    execution
}

pub fn seed_teardown(server: &super::TestServer) -> String {
    seed_teardown_inner(&server.inner)
}
