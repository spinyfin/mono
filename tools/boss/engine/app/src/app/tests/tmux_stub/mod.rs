pub(crate) use super::super::test_api::tmux_stub::*;

pub(super) fn install_teardown(server: &super::ServerState, execution_id: &str, pane_pid: i64) {
    super::super::test_api::tmux_stub::install_teardown_inner(server, execution_id, pane_pid);
}

pub(super) fn seed_teardown(server: &super::ServerState) -> String {
    super::super::test_api::tmux_stub::seed_teardown_inner(server)
}
