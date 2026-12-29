//! Shared worker/tmux fixture helpers for independent app suites.
//!
//! Overlapping worker, probe, and tmux helpers delegate to
//! `boss_engine_app_test_support` through [`boss_engine_app_test_support::worker_fixture::WorkerFixture`].
//! State-taking `*_state` helpers stay `pub(in crate::app)` for in-crate tests;
//! public `TestServer` wrappers keep the existing independent-suite API.

use super::super::ServerState;
use super::TestServer;
use super::tmux_stub;
use boss_engine_app_test_support::{probe_helpers, worker_helpers, worker_shared};
use boss_rpc_session_queue::session_queue::SessionSink;
use std::sync::Arc;

/// Register `run_id` → `slot_id` and seed live state at
/// [`boss_protocol::WorkerActivity::Idle`] so typed-input helpers accept text.
pub(in crate::app) fn register_idle_worker_state(server_state: &ServerState, run_id: &str, slot_id: u8) {
    super::register_idle_worker_handles(
        &server_state.worker_registry,
        &server_state.live_worker_states,
        run_id,
        slot_id,
    );
}

/// Register `run_id` → `slot_id` and seed live state at Idle.
pub fn register_idle_worker(server: &TestServer, run_id: &str, slot_id: u8) {
    register_idle_worker_state(&server.inner, run_id, slot_id);
}

pub(in crate::app) fn register_idle_worker_with_driver_state(
    server_state: &ServerState,
    slot_id: u8,
    driver: Option<&str>,
) -> String {
    worker_helpers::register_idle_worker_with_driver(server_state, slot_id, driver)
}

pub fn register_idle_worker_with_driver(server: &TestServer, slot_id: u8, driver: Option<&str>) -> String {
    register_idle_worker_with_driver_state(&server.inner, slot_id, driver)
}

pub(in crate::app) fn register_tmux_identity_for_state(
    server_state: &ServerState,
    execution_id: &str,
    session_name: &str,
    spawn_token: &str,
) {
    worker_helpers::register_tmux_identity_for_test(server_state, execution_id, session_name, spawn_token);
}

pub fn register_tmux_identity_for_test(server: &TestServer, execution_id: &str, session_name: &str, spawn_token: &str) {
    register_tmux_identity_for_state(&server.inner, execution_id, session_name, spawn_token);
}

pub(in crate::app) fn install_live_tmux_delivery_for_state(
    server_state: &ServerState,
    run_id: &str,
    slot_id: u8,
    session_name: &str,
) -> Arc<tmux_stub::RecordingPaneRunner> {
    worker_helpers::install_live_tmux_delivery(server_state, run_id, slot_id, session_name)
}

pub fn install_live_tmux_delivery(
    server: &TestServer,
    run_id: &str,
    slot_id: u8,
    session_name: &str,
) -> Arc<tmux_stub::RecordingPaneRunner> {
    install_live_tmux_delivery_for_state(&server.inner, run_id, slot_id, session_name)
}

pub(in crate::app) fn register_working_worker_state(server_state: &ServerState, run_id: &str, slot_id: u8) {
    worker_helpers::register_working_worker(server_state, run_id, slot_id);
}

pub fn register_working_worker(server: &TestServer, run_id: &str, slot_id: u8) {
    register_working_worker_state(&server.inner, run_id, slot_id);
}

pub(in crate::app) fn register_working_worker_with_driver_state(
    server_state: &ServerState,
    slot_id: u8,
    driver: Option<&str>,
) -> String {
    worker_helpers::register_working_worker_with_driver(server_state, slot_id, driver)
}

pub fn register_working_worker_with_driver(server: &TestServer, slot_id: u8, driver: Option<&str>) -> String {
    register_working_worker_with_driver_state(&server.inner, slot_id, driver)
}

pub(in crate::app) fn register_spawning_worker_with_driver_state(
    server_state: &ServerState,
    slot_id: u8,
    driver: Option<&str>,
) -> String {
    worker_helpers::register_spawning_worker_with_driver(server_state, slot_id, driver)
}

pub fn register_spawning_worker_with_driver(server: &TestServer, slot_id: u8, driver: Option<&str>) -> String {
    register_spawning_worker_with_driver_state(&server.inner, slot_id, driver)
}

pub(in crate::app) fn execution_id_with_driver_state(server_state: &ServerState, driver: Option<&str>) -> String {
    worker_helpers::execution_id_with_driver(server_state, driver)
}

pub fn execution_id_with_driver(server: &TestServer, driver: Option<&str>) -> String {
    execution_id_with_driver_state(&server.inner, driver)
}

pub(in crate::app) fn resume_into_long_tool_call_state(server_state: &ServerState, slot_id: u8) {
    worker_helpers::resume_into_long_tool_call(server_state, slot_id);
}

pub fn resume_into_long_tool_call(server: &TestServer, slot_id: u8) {
    resume_into_long_tool_call_state(&server.inner, slot_id);
}

/// Every shipped pane driver takes mid-turn input, so a test about one that
/// does not uses Grok with the kill switch that takes it away.
pub(in crate::app) fn refuse_mid_turn_input_on_grok_state(server_state: &ServerState) {
    server_state
        .feature_flags
        .set(boss_feature_flags::GROK_MID_TURN_DELIVERY_FLAG, false)
        .unwrap();
}

pub fn refuse_mid_turn_input_on_grok(server: &TestServer) {
    refuse_mid_turn_input_on_grok_state(&server.inner);
}

pub(in crate::app) fn park_once_interrupted_state(
    server_state: &ServerState,
    runner: &Arc<tmux_stub::RecordingPaneRunner>,
    slot_id: u8,
) -> tokio::task::JoinHandle<()> {
    probe_helpers::park_once_interrupted(server_state, runner, slot_id)
}

pub fn park_once_interrupted(
    server: &TestServer,
    runner: &Arc<tmux_stub::RecordingPaneRunner>,
    slot_id: u8,
) -> tokio::task::JoinHandle<()> {
    park_once_interrupted_state(&server.inner, runner, slot_id)
}

pub(in crate::app) async fn answer_list_hosted_panes_state(
    server_state: &ServerState,
    sink: &SessionSink,
    hosted: Vec<(String, u8)>,
) {
    worker_shared::answer_list_hosted_panes(server_state, sink, hosted).await;
}

pub async fn answer_list_hosted_panes(server: &TestServer, sink: &SessionSink, hosted: Vec<(String, u8)>) {
    answer_list_hosted_panes_state(&server.inner, sink, hosted).await;
}

pub use boss_engine_app_test_support::proposal_fakes::{FixedPrDetector, SettableHeadRefVerifier};

pub use boss_engine_app_test_support::database_fixtures::{
    EmptyProposalWorkspace, review_classification, review_report_payload,
};
pub(in crate::app) use boss_engine_app_test_support::database_fixtures::{
    new_execution_state, new_execution_with_repo_state, task_status_state,
};

pub fn new_execution(server: &TestServer, chore_name: &str) -> (String, String) {
    new_execution_state(server, chore_name)
}
pub fn new_execution_with_repo(server: &TestServer, chore_name: &str, repo: &str) -> (String, String) {
    new_execution_with_repo_state(server, chore_name, repo)
}
pub fn task_status(server: &TestServer, work_item_id: &str) -> boss_protocol::TaskStatus {
    task_status_state(server, work_item_id)
}
