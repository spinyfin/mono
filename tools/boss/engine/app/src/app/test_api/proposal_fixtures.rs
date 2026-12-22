//! Shared request and worker fixtures for proposal suites.

use super::proposal_server::*;
use super::{Dispatch, make_session_sink};
use boss_protocol::{FrontendEvent, FrontendRequest, ProposalKind, ProposalSubmissionError, WorkerProposal};
use boss_protocol::{ReviewClassification, ReviewLanguageBucket, ReviewProfile};
use boss_rpc_session_queue::session_queue::SessionSink;
use serde_json::{Value, json};
use std::sync::Arc;

/// A product, chore, and `ready` execution, with this process registered as
/// the worker running that execution — i.e. the state a live worker session
/// presents to the engine.
pub struct WorkerFixture {
    pub server_state: Arc<ServerState>,
    pub _dir: tempfile::TempDir,
    pub execution_id: String,
    pub work_item_id: String,
    pub peer_pid: libc::pid_t,
}

impl Default for WorkerFixture {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkerFixture {
    pub fn new() -> Self {
        let fx = Self::with_state(test_server_state_with_pr_state_checker(Arc::new(
            boss_work_db::FakePrStateChecker::always(boss_work_db::PrOpenState::Open),
        )));
        // Legacy seam tests select each consumer independently; protocol acceptance
        // tests use with_state and production defaults.
        fx.server_state
            .feature_flags
            .set("worker_terminal_protocol", false)
            .unwrap();
        fx
    }

    pub fn new_running() -> Self {
        Self::new().running()
    }

    pub fn running(self) -> Self {
        self.server_state
            .work_db
            .start_execution_run(
                &self.execution_id,
                "worker-1",
                "mono",
                "lease-1",
                "workspace-1",
                self._dir.path().to_str().unwrap(),
            )
            .unwrap();
        prepare_workspace_teardown(&self.server_state, &self.execution_id);
        self
    }

    pub fn with_state((server_state, dir): (Arc<ServerState>, tempfile::TempDir)) -> Self {
        let (execution_id, work_item_id) = new_execution(&server_state, "Cleanup");
        let peer_pid = std::process::id() as libc::pid_t;
        server_state.worker_registry.register(peer_pid, execution_id.clone());
        Self {
            server_state,
            _dir: dir,
            execution_id,
            work_item_id,
            peer_pid,
        }
    }
}

/// Create a chore under a fresh product plus a `ready` execution for it,
/// returning `(execution_id, work_item_id)`.
pub fn new_execution(server_state: &Arc<ServerState>, chore_name: &str) -> (String, String) {
    new_execution_with_repo(
        &server_state.work_db,
        chore_name,
        boss_engine_runtime::test_support::TEST_REPO_REMOTE_URL,
    )
}

pub fn new_execution_with_repo(db: &boss_work_db::WorkDb, chore_name: &str, repo: &str) -> (String, String) {
    let product = boss_engine_runtime::test_support::create_test_product_with_repo(db, "Boss", Some(repo));
    let chore = boss_engine_runtime::test_support::create_test_chore(db, product.id, chore_name);
    let execution = boss_engine_runtime::test_support::create_ready_chore_execution(db, chore.id.clone());
    (execution.id, chore.id)
}

/// Build a per-request `Dispatch` the way `handle_frontend_connection` does
/// for a real socket frame, with `peer_pid` standing in for `SO_PEERCRED`.
pub fn dispatch_with_peer(
    state: &Arc<ServerState>,
    sink: &Arc<SessionSink>,
    peer_pid: Option<libc::pid_t>,
) -> Dispatch {
    let mut ctx = state.dispatch_ctx(sink, "session-test", "req-1");
    ctx.peer_pid = peer_pid;
    ctx
}

/// Drive one proposal verb through its handler and return the reply.
/// Uses the production request router, including peer attribution.
pub async fn call_with_peer(
    state: &Arc<ServerState>,
    peer_pid: Option<libc::pid_t>,
    req: FrontendRequest,
) -> FrontendEvent {
    let sink = make_session_sink();
    let ctx = dispatch_with_peer(state, &sink, peer_pid);
    let handler = super::dispatch_request(ctx, req, false);
    tokio::pin!(handler);
    let (response, handler_finished) = tokio::select! {
        response = sink.next() => (response.expect("handler must send a response"), false),
        _ = &mut handler => (sink.next().await.expect("handler must send a response"), true),
    };
    sink.complete_response_delivery(response.request_id.as_deref(), true);
    if !handler_finished {
        handler.await;
    }
    sink.close();
    assert!(sink.next().await.is_none(), "handler must send exactly one response");
    response.payload
}

pub fn submit_request(run_id: &str, kind: ProposalKind, payload: Value) -> FrontendRequest {
    FrontendRequest::SubmitProposal {
        run_id: run_id.to_owned(),
        kind,
        payload,
        idempotency_key: None,
    }
}

pub fn submit_request_keyed(run_id: &str, kind: ProposalKind, payload: Value, key: &str) -> FrontendRequest {
    FrontendRequest::SubmitProposal {
        run_id: run_id.to_owned(),
        kind,
        payload,
        idempotency_key: Some(key.to_owned()),
    }
}

pub async fn submit(fx: &WorkerFixture, kind: ProposalKind, payload: Value) -> FrontendEvent {
    call_with_peer(
        &fx.server_state,
        Some(fx.peer_pid),
        submit_request(&fx.execution_id, kind, payload),
    )
    .await
}

pub fn submitted(event: FrontendEvent) -> (WorkerProposal, bool) {
    match event {
        FrontendEvent::ProposalSubmitted {
            proposal,
            already_submitted,
        } => (proposal, already_submitted),
        FrontendEvent::ProposalRejected { error } => {
            panic!("expected a successful submission, got rejection: {error}")
        }
        other => panic!("expected ProposalSubmitted, got {other:?}"),
    }
}

pub fn rejected(event: FrontendEvent) -> ProposalSubmissionError {
    match event {
        FrontendEvent::ProposalRejected { error } => error,
        FrontendEvent::ProposalSubmitted { proposal, .. } => {
            panic!("expected a rejection, got a stored proposal {}", proposal.id)
        }
        other => panic!("expected ProposalRejected, got {other:?}"),
    }
}

/// Explicit empty-workspace evidence for proposal completion fixtures.
pub struct EmptyProposalWorkspace;

#[async_trait::async_trait]
impl boss_engine_completion::WorkspaceDiffVerifier for EmptyProposalWorkspace {
    async fn is_workspace_contribution_empty(&self, _path: &std::path::Path) -> anyhow::Result<bool> {
        Ok(true)
    }
}

/// Build one live (`running`) `chore_implementation` execution against a
/// fake app runtime — the shape a `run_done` declaration is actually
/// submitted against (unlike a review-batch leaf/supervisor, most kinds
/// declaring `run_done` are plain implementation workers with no batch
/// machinery at all).
pub fn live_chore_execution() -> (Arc<ServerState>, tempfile::TempDir, String, String) {
    live_chore_execution_with_pr_status(boss_engine_completion::PrStatus::None)
}

pub fn prepare_workspace_teardown(state: &Arc<ServerState>, execution: &str) {
    boss_engine_runtime::test_support::preserve_test_workspace(&state.work_db, execution);
    register_working_worker(state, execution, 1);
    super::tmux_stub::install_teardown(state, execution, 4_194_303);
}

pub fn live_chore_execution_with_pr_status(
    status: boss_engine_completion::PrStatus,
) -> (Arc<ServerState>, tempfile::TempDir, String, String) {
    // Model a worker that reports its published PR before declaring delivery.
    // Verify its execution branch without reaching GitHub from the sandbox.
    // This fixture tests proposal lifecycle, not the jj subprocess. Supply
    // the same explicit empty-workspace evidence as the completion fixtures.
    let report_url = match &status {
        boss_engine_completion::PrStatus::Fresh { url } => Some(url.clone()),
        _ => None,
    };
    let verifier = Arc::new(SettableHeadRefVerifier::default());
    let (server_state, dir) = test_server_state_with_fakes_pr_detector_and_verifier(
        Arc::new(FixedPrDetector(status)),
        Some(Arc::new(EmptyProposalWorkspace)),
        Some(verifier.clone()),
    );
    // Every test using this fixture exercises the `run_done` synchronous
    // finalize path, which `handle_submit_proposal` only takes with both
    // halves of the seam's kill switch on — see
    // `finalize_run_done_declaration`'s gate in `app::proposals`.
    server_state.feature_flags.set("worker_proposals", true).unwrap();
    server_state.feature_flags.set("run_done_proposals_seam", true).unwrap();
    let (execution_id, work_item_id) = new_execution_with_repo(
        &server_state.work_db,
        "Run-done target",
        "https://github.com/example/repo",
    );
    verifier.set_head_ref(&format!("boss/{execution_id}"));
    server_state
        .work_db
        .start_execution_run(
            &execution_id,
            "worker",
            "repo",
            "lease-run-done",
            "workspace-run-done",
            dir.path().to_str().unwrap(),
        )
        .unwrap();
    if let Some(url) = report_url {
        boss_engine_completion::tests::report_pr_created(&server_state.work_db, &execution_id, &url);
    }
    server_state
        .worker_registry
        .register(std::process::id() as libc::pid_t, execution_id.clone());
    (server_state, dir, execution_id, work_item_id)
}

/// Bind a PR to `work_item_id` directly — the same shortcut
/// Review fixtures take for their batch status column, since
/// standing up a real PR-open flow first is not the point of these tests.
pub fn set_task_pr_url(server_state: &Arc<ServerState>, work_item_id: &str, pr_url: &str) {
    server_state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = ?2 WHERE id = ?1",
            rusqlite::params![work_item_id, pr_url],
        )
        .unwrap();
}

pub fn task_status(db: &boss_work_db::WorkDb, work_item_id: &str) -> boss_protocol::TaskStatus {
    match db.get_work_item(work_item_id).unwrap() {
        boss_work_db::WorkItem::Task(task) | boss_work_db::WorkItem::Chore(task) => task.status,
        other => panic!("expected a task/chore, got {other:?}"),
    }
}

pub fn chore_named(state: &ServerState, product_id: &str, name: &str) -> Vec<boss_protocol::Task> {
    state
        .work_db
        .list_tasks(product_id, None, None, false)
        .unwrap()
        .into_iter()
        .filter(|task| task.name == name)
        .collect()
}

pub fn file_count_split_payload() -> Value {
    file_count_split_payload_with(48, 30, None)
}

pub fn file_count_split_payload_with(files: u32, limit: u32, clunky: Option<&str>) -> Value {
    let mut spec = json!({"files": files, "limit": limit});
    if let Some(reason) = clunky {
        spec["split_clunky_reason"] = json!(reason);
    }
    let explanation = if clunky.is_some() {
        format!(
            "Context:\nThe change is {files} files against a limit of {limit}.\nSplit:\nLand the first capability as its own PR, then finish the rest.\nBypass limit:\nKeep one PR with a one-time exception.\nRecommendation:\nI recommend Split because the first PR is a coherent cut."
        )
    } else {
        format!(
            "Context:\nThe change is {files} files against a limit of {limit}.\nRecommendation:\nLand the first capability as its own PR, then finish the rest."
        )
    };
    json!({"outcome":"blocked", "summary": format!("The change is {files} files against a limit of {limit}"), "question":{
        "answer_type":{"kind":"create_prerequisite_task",
            "name": FILE_COUNT_SPLIT_NAME,
            "brief":"Land the first capability as its own PR. The remainder stays on this task.",
            "file_count_bypass": spec},
        "explanation": explanation
    }})
}

pub const FILE_COUNT_SPLIT_NAME: &str = "Extract the first capability";

pub fn question_task(state: &ServerState, id: &str) -> boss_protocol::Task {
    match state.work_db.get_work_item(id).unwrap() {
        boss_work_db::WorkItem::Task(task) | boss_work_db::WorkItem::Chore(task) => task,
        other => panic!("expected a task or chore, got {other:?}"),
    }
}

pub fn review_classification() -> ReviewClassification {
    ReviewClassification::builder()
        .changed_files(vec!["src/lib.rs".to_owned()])
        .complexity_flags(vec![])
        .has_production_code(true)
        .metadata_missing(vec![])
        .production_languages(vec![ReviewLanguageBucket::Rust])
        .profile(ReviewProfile::Light)
        .subsystem_buckets(vec!["src".to_owned()])
        .build()
}

pub fn review_report_payload(batch_id: &str, target_sha: &str) -> Value {
    json!({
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

pub fn listed(event: FrontendEvent) -> (String, Vec<WorkerProposal>) {
    match event {
        FrontendEvent::ProposalsList {
            work_item_id,
            proposals,
        } => (work_item_id, proposals),
        FrontendEvent::ProposalRejected { error } => panic!("expected a listing, got rejection: {error}"),
        other => panic!("expected ProposalsList, got {other:?}"),
    }
}
