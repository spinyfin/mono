//! Shared worker, tmux, and database fixture forwarding for independent app suites.

use std::sync::Arc;

use crate::{TestServer, tmux_stub};
use boss_engine_app_test_support::{probe_helpers, worker_helpers, worker_shared};
use boss_rpc_session_queue::session_queue::SessionSink;

pub use crate::proposal_fakes::{FixedPrDetector, SettableHeadRefVerifier};
pub use boss_engine_app_test_support::database_fixtures::{review_classification, review_report_payload};
pub fn register_idle_worker_handles(
    registry: &boss_engine_runtime::worker_registry::WorkerRegistry,
    states: &boss_engine_live_worker_state::LiveWorkerStateRegistry,
    run: &str,
    slot: u8,
) {
    registry.register_run_slot(run, slot);
    states.register_spawn(slot, run.to_owned(), "claude-opus-4-7", 0, None);
    states.set_activity_for_test(slot, boss_protocol::WorkerActivity::Idle);
    assert_eq!(
        states.get(slot).unwrap().activity,
        boss_protocol::WorkerActivity::Idle,
        "register_idle_worker precondition: slot must be Idle"
    );
}

pub fn register_idle_worker(server: &TestServer, run_id: &str, slot_id: u8) {
    register_idle_worker_handles(&server.worker_registry, &server.live_worker_states, run_id, slot_id);
}

pub fn register_idle_worker_with_driver(server: &TestServer, slot_id: u8, driver: Option<&str>) -> String {
    worker_helpers::register_idle_worker_with_driver(server, slot_id, driver)
}

pub fn register_tmux_identity_for_test(server: &TestServer, execution_id: &str, session_name: &str, spawn_token: &str) {
    worker_helpers::register_tmux_identity_for_test(server, execution_id, session_name, spawn_token);
}

pub fn install_live_tmux_delivery(
    server: &TestServer,
    run_id: &str,
    slot_id: u8,
    session_name: &str,
) -> Arc<tmux_stub::RecordingPaneRunner> {
    worker_helpers::install_live_tmux_delivery(server, run_id, slot_id, session_name)
}

pub fn register_working_worker(server: &TestServer, run_id: &str, slot_id: u8) {
    worker_helpers::register_working_worker(server, run_id, slot_id);
}

pub fn register_working_worker_with_driver(server: &TestServer, slot_id: u8, driver: Option<&str>) -> String {
    worker_helpers::register_working_worker_with_driver(server, slot_id, driver)
}

pub fn register_spawning_worker_with_driver(server: &TestServer, slot_id: u8, driver: Option<&str>) -> String {
    worker_helpers::register_spawning_worker_with_driver(server, slot_id, driver)
}

pub fn execution_id_with_driver(server: &TestServer, driver: Option<&str>) -> String {
    worker_helpers::execution_id_with_driver(server, driver)
}

pub fn resume_into_long_tool_call(server: &TestServer, slot_id: u8) {
    worker_helpers::resume_into_long_tool_call(server, slot_id);
}

pub fn park_once_interrupted(
    server: &TestServer,
    runner: &Arc<tmux_stub::RecordingPaneRunner>,
    slot_id: u8,
) -> tokio::task::JoinHandle<()> {
    probe_helpers::park_once_interrupted(server, runner, slot_id)
}

pub async fn answer_list_hosted_panes(server: &TestServer, sink: &SessionSink, hosted: Vec<(String, u8)>) {
    worker_shared::answer_list_hosted_panes(server, &crate::session_adapter::Session(sink), hosted).await;
}

pub fn new_execution(server: &TestServer, chore_name: &str) -> (String, String) {
    boss_engine_app_test_support::database_fixtures::new_execution_state(server, chore_name)
}

pub fn new_execution_with_repo(server: &TestServer, chore_name: &str, repo: &str) -> (String, String) {
    boss_engine_app_test_support::database_fixtures::new_execution_with_repo_state(server, chore_name, repo)
}

pub fn task_status(server: &TestServer, work_item_id: &str) -> boss_protocol::TaskStatus {
    boss_engine_app_test_support::database_fixtures::task_status_state(server, work_item_id)
}

pub use crate::proposal_fakes::EmptyProposalWorkspace;
