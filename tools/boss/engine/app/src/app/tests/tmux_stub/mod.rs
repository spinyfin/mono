pub(crate) use super::super::test_api::tmux_stub::*;

pub(super) fn install_teardown(server: &super::ServerState, execution_id: &str, pane_pid: i64) {
    super::super::test_api::tmux_stub::install_teardown_inner(server, execution_id, pane_pid);
}

pub(super) fn seed_teardown(server: &super::ServerState) -> String {
    let product = boss_engine_runtime::test_support::create_product(&server.work_db);
    let item = boss_engine_runtime::test_support::create_active_chore(&server.work_db, &product, "tmux worker");
    let execution = boss_engine_runtime::test_support::create_old_execution(&server.work_db, &item);
    install_teardown(server, &execution, 4_194_303);
    execution
}
