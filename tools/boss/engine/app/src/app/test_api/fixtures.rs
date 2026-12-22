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

/// [`boss_engine_completion::PrDetector`] stub returning one canned status.
pub struct FixedPrDetector(pub boss_engine_completion::PrStatus);

#[async_trait::async_trait]
impl boss_engine_completion::PrDetector for FixedPrDetector {
    async fn detect_pr(
        &self,
        _repo_remote_url: &str,
        _expected_branch: &str,
    ) -> anyhow::Result<boss_engine_completion::PrStatus> {
        Ok(self.0.clone())
    }
}

/// [`boss_engine_completion::BranchVerifier`] stub whose `fetch_pr_head_ref`
/// answers a branch the test sets after it knows the execution id.
#[derive(Default)]
pub struct SettableHeadRefVerifier {
    head_ref: std::sync::Mutex<Option<String>>,
}

impl SettableHeadRefVerifier {
    pub fn set_head_ref(&self, branch: &str) {
        *self.head_ref.lock().unwrap() = Some(branch.to_owned());
    }
}

#[async_trait::async_trait]
impl boss_engine_completion::BranchVerifier for SettableHeadRefVerifier {
    async fn fetch_pr_head_ref(&self, _repo_slug: &str, _pr_number: u64) -> anyhow::Result<String> {
        self.head_ref
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| anyhow::anyhow!("head ref not configured"))
    }
    async fn fetch_pr_head_oid(&self, _: &str, _: u64) -> anyhow::Result<String> {
        Ok("oid".into())
    }
    async fn fetch_pr_head_oid_fresh(&self, _: &str, _: u64) -> anyhow::Result<String> {
        Ok("oid".into())
    }
    async fn fetch_diff_line_count(&self, _: &str, _: &str, _: &str) -> anyhow::Result<u64> {
        Ok(999)
    }
    async fn fetch_pr_base_ref(&self, _: &str, _: u64) -> anyhow::Result<String> {
        Ok("main".into())
    }
    async fn fetch_diff_signature(&self, _: &str, _: &str, _: &str) -> anyhow::Result<String> {
        Ok("sig".into())
    }
    async fn fetch_pr_title_and_body(&self, _: &str, _: u64) -> anyhow::Result<(String, String)> {
        Ok((String::new(), String::new()))
    }
}

pub struct EmptyProposalWorkspace;

#[async_trait::async_trait]
impl boss_engine_completion::WorkspaceDiffVerifier for EmptyProposalWorkspace {
    async fn is_workspace_contribution_empty(&self, _path: &std::path::Path) -> anyhow::Result<bool> {
        Ok(true)
    }
}

pub(in crate::app) fn new_execution_state(server_state: &ServerState, chore_name: &str) -> (String, String) {
    new_execution_with_repo_state(
        server_state,
        chore_name,
        boss_engine_runtime::test_support::TEST_REPO_REMOTE_URL,
    )
}

pub fn new_execution(server: &TestServer, chore_name: &str) -> (String, String) {
    new_execution_state(&server.inner, chore_name)
}

pub(in crate::app) fn new_execution_with_repo_state(
    server_state: &ServerState,
    chore_name: &str,
    repo: &str,
) -> (String, String) {
    let db = &server_state.work_db;
    let product = boss_engine_runtime::test_support::create_test_product_with_repo(db, "Boss", Some(repo));
    let chore = boss_engine_runtime::test_support::create_test_chore(db, product.id, chore_name);
    let execution = boss_engine_runtime::test_support::create_ready_chore_execution(db, chore.id.clone());
    (execution.id, chore.id)
}

pub fn new_execution_with_repo(server: &TestServer, chore_name: &str, repo: &str) -> (String, String) {
    new_execution_with_repo_state(&server.inner, chore_name, repo)
}

pub(in crate::app) fn task_status_state(server_state: &ServerState, work_item_id: &str) -> boss_protocol::TaskStatus {
    match server_state.work_db.get_work_item(work_item_id).unwrap() {
        boss_work_db::WorkItem::Task(task) | boss_work_db::WorkItem::Chore(task) => task.status,
        other => panic!("expected a task/chore, got {other:?}"),
    }
}

pub fn task_status(server: &TestServer, work_item_id: &str) -> boss_protocol::TaskStatus {
    task_status_state(&server.inner, work_item_id)
}

pub fn review_classification() -> boss_protocol::ReviewClassification {
    boss_protocol::ReviewClassification::builder()
        .changed_files(vec!["src/lib.rs".to_owned()])
        .complexity_flags(vec![])
        .has_production_code(true)
        .metadata_missing(vec![])
        .production_languages(vec![boss_protocol::ReviewLanguageBucket::Rust])
        .profile(boss_protocol::ReviewProfile::Light)
        .subsystem_buckets(vec!["src".to_owned()])
        .build()
}

pub fn review_report_payload(batch_id: &str, target_sha: &str) -> serde_json::Value {
    serde_json::json!({
        "batch_id": batch_id,
        "target_sha": target_sha,
        "report": {
            "batch_id": batch_id,
            "pr_url": "https://github.com/example/repo/pull/42",
            "target_sha": target_sha,
            "phase": "pre_merge",
            "summary": "Clean.",
            "coverage": {"files_inspected": [], "files_omitted": [], "limitations": []},
            "findings": []
        }
    })
}
