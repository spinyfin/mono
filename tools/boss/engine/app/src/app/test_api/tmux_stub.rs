//! Shared tmux doubles, with adapters for opaque and private app fixtures.

pub use boss_engine_app_test_support::tmux_stub::*;

/// Give a teardown fixture the same durable identity a successful spawn writes.
/// The scripted server verifies the token twice before the real process reap.
pub(in crate::app) fn install_teardown_inner(server: &crate::app::ServerState, execution_id: &str, pane_pid: i64) {
    boss_engine_app_test_support::tmux_stub::install_teardown(server, execution_id, pane_pid);
}

pub fn install_teardown(server: &super::TestServer, execution_id: &str, pane_pid: i64) {
    install_teardown_inner(&server.inner, execution_id, pane_pid);
}

pub(in crate::app) fn seed_teardown_inner(server: &crate::app::ServerState) -> String {
    boss_engine_app_test_support::tmux_stub::seed_teardown(server)
}

pub fn seed_teardown(server: &super::TestServer) -> String {
    seed_teardown_inner(&server.inner)
}
