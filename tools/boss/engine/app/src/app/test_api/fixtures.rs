//! Shared worker/tmux fixture helpers for independent app suites.
//!
//! State-taking `*_state` helpers are `pub(in crate::app)` so both the retained
//! in-crate `app::tests` modules and the public `TestServer` wrappers below
//! share one implementation without exposing `ServerState` outside the crate.

use super::super::ServerState;
use super::TestServer;
use super::handlers::tmux_stub;
use boss_engine_runtime::test_support::request_manual_execution;
use boss_protocol::{EngineToAppRequest, EngineToAppResponse, FrontendEvent, WorkerActivity, WorkerEvent};
use boss_rpc_session_queue::session_queue::SessionSink;
use std::sync::Arc;
use std::time::Duration;

/// Register `run_id` → `slot_id` and seed live state at
/// [`boss_protocol::WorkerActivity::Idle`] so typed-input helpers accept text.
pub(in crate::app) fn register_idle_worker_state(server_state: &ServerState, run_id: &str, slot_id: u8) {
    server_state.worker_registry.register_run_slot(run_id, slot_id);
    server_state
        .live_worker_states
        .register_spawn(slot_id, run_id.to_owned(), "claude-opus-4-7", 0, None);
    server_state
        .live_worker_states
        .set_activity_for_test(slot_id, WorkerActivity::Idle);
    assert_eq!(
        server_state.live_worker_states.get(slot_id).unwrap().activity,
        WorkerActivity::Idle,
        "register_idle_worker precondition: slot must be Idle",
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
    let execution_id = execution_id_with_driver_state(server_state, driver);
    register_idle_worker_state(server_state, &execution_id, slot_id);
    execution_id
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
    let db = server_state.work_db.as_ref();
    if db.list_runs(execution_id).unwrap().is_empty() {
        db.start_execution_run(execution_id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
            .expect("start_execution_run for tmux identity fixture");
    }
    assert!(
        db.record_tmux_spawn_intent_for_execution(execution_id, boss_tmux::SERVER_LABEL, session_name, spawn_token)
            .expect("record_tmux_spawn_intent_for_execution"),
    );
    assert!(
        db.record_tmux_session_created_for_execution(execution_id, spawn_token, 4242)
            .expect("record_tmux_session_created_for_execution"),
    );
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
    server_state
        .worker_registry
        .register_tmux_run_slot(run_id, slot_id, session_name);
    register_tmux_identity_for_state(server_state, run_id, session_name, tmux_stub::TEST_SPAWN_TOKEN);
    let runner = Arc::new(tmux_stub::RecordingPaneRunner::new(session_name));
    *server_state.pane.delivery_tmux_override.write().unwrap() = Some(tmux_stub::tmux_with_runner(runner.clone()));
    runner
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
    server_state.worker_registry.register_run_slot(run_id, slot_id);
    server_state
        .live_worker_states
        .register_spawn(slot_id, run_id.to_owned(), "claude-opus-4-7", 0, None);
    server_state.live_worker_states.apply_event(
        slot_id,
        &WorkerEvent::PreToolUse {
            session_id: "test-sess".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({}),
        },
    );
    assert_eq!(
        server_state.live_worker_states.get(slot_id).unwrap().activity,
        WorkerActivity::Working,
        "register_working_worker precondition: slot must be Working",
    );
}

pub fn register_working_worker(server: &TestServer, run_id: &str, slot_id: u8) {
    register_working_worker_state(&server.inner, run_id, slot_id);
}

pub(in crate::app) fn register_working_worker_with_driver_state(
    server_state: &ServerState,
    slot_id: u8,
    driver: Option<&str>,
) -> String {
    let execution_id = execution_id_with_driver_state(server_state, driver);
    register_working_worker_state(server_state, &execution_id, slot_id);
    execution_id
}

pub fn register_working_worker_with_driver(server: &TestServer, slot_id: u8, driver: Option<&str>) -> String {
    register_working_worker_with_driver_state(&server.inner, slot_id, driver)
}

pub(in crate::app) fn register_spawning_worker_with_driver_state(
    server_state: &ServerState,
    slot_id: u8,
    driver: Option<&str>,
) -> String {
    let execution_id = execution_id_with_driver_state(server_state, driver);
    server_state.worker_registry.register_run_slot(&execution_id, slot_id);
    server_state
        .live_worker_states
        .register_spawn(slot_id, execution_id.clone(), "claude-opus-4-7", 0, None);
    assert_eq!(
        server_state.live_worker_states.get(slot_id).unwrap().activity,
        WorkerActivity::Spawning,
        "register_spawning_worker_with_driver precondition: slot must be Spawning",
    );
    execution_id
}

pub fn register_spawning_worker_with_driver(server: &TestServer, slot_id: u8, driver: Option<&str>) -> String {
    register_spawning_worker_with_driver_state(&server.inner, slot_id, driver)
}

pub(in crate::app) fn execution_id_with_driver_state(server_state: &ServerState, driver: Option<&str>) -> String {
    let product = boss_engine_runtime::test_support::create_test_product_with_repo(
        &server_state.work_db,
        "probe-posture-product",
        Some("git@example.com:p.git"),
    );
    let chore =
        boss_engine_runtime::test_support::create_test_chore_manual(&server_state.work_db, product.id.clone(), "c");
    if let Some(driver) = driver {
        server_state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET driver = ?2 WHERE id = ?1",
                rusqlite::params![chore.id, driver],
            )
            .unwrap();
    }
    let execution = request_manual_execution(&server_state.work_db, chore.id.clone());
    server_state
        .work_db
        .record_execution_launch_config(
            &execution.id,
            driver.unwrap_or(boss_engine_effort::ENGINE_DEFAULT_DRIVER),
            "test-model",
            None,
        )
        .unwrap();
    execution.id
}

pub fn execution_id_with_driver(server: &TestServer, driver: Option<&str>) -> String {
    execution_id_with_driver_state(&server.inner, driver)
}

pub(in crate::app) fn resume_into_long_tool_call_state(server_state: &ServerState, slot_id: u8) {
    server_state.live_worker_states.apply_event(
        slot_id,
        &WorkerEvent::PreToolUse {
            session_id: "test-sess".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({}),
        },
    );
    assert_eq!(
        server_state.live_worker_states.get(slot_id).unwrap().activity,
        WorkerActivity::Working,
        "precondition: the slot must be mid-turn",
    );
}

pub fn resume_into_long_tool_call(server: &TestServer, slot_id: u8) {
    resume_into_long_tool_call_state(&server.inner, slot_id);
}

pub(in crate::app) fn park_once_interrupted_state(
    server_state: &ServerState,
    runner: &Arc<tmux_stub::RecordingPaneRunner>,
    slot_id: u8,
) -> tokio::task::JoinHandle<()> {
    let live = server_state.live_worker_states.clone();
    let runner = runner.clone();
    tokio::spawn(async move {
        for _ in 0..2000 {
            if runner.escape_presses() > 0 {
                live.apply_event(
                    slot_id,
                    &WorkerEvent::Stop {
                        session_id: "test-sess".into(),
                        stop_hook_active: false,
                        stop_reason: boss_protocol::StopReason::Interrupted,
                    },
                );
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        panic!("engine never sent an interrupt keystroke");
    })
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
    let envelope = tokio::time::timeout(Duration::from_secs(10), sink.next())
        .await
        .expect("ListHostedPanes request timed out")
        .expect("ListHostedPanes request");
    let request_id = match &envelope.payload {
        FrontendEvent::EngineRequest {
            request_id,
            request: EngineToAppRequest::ListHostedPanes(_),
        } => request_id.clone(),
        other => panic!("expected ListHostedPanes EngineRequest, got {other:?}"),
    };
    server_state
        .deliver_app_response(
            "session-app",
            &request_id,
            EngineToAppResponse::ListHostedPanes {
                result: Ok(boss_protocol::ListHostedPanesResult {
                    panes: hosted
                        .into_iter()
                        .map(|(run_id, slot_id)| boss_protocol::HostedPaneEntry {
                            run_id,
                            slot_id,
                            summary: None,
                            task_title: None,
                        })
                        .collect(),
                }),
            },
        )
        .await;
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
