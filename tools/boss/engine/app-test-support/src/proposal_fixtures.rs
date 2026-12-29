//! Shared request and worker fixtures for proposal suites.

pub use crate::database_fixtures::{
    new_execution_with_repo, review_classification, review_report_payload, task_status,
};
use crate::proposal_contract::ProposalServer;
use crate::proposal_fakes::*;
use crate::session_fixtures::make_session_sink;
use crate::worker_helpers::register_working_worker;
use boss_protocol::{FrontendEvent, FrontendRequest, ProposalKind, ProposalSubmissionError, WorkerProposal};
use serde_json::{Value, json};
use std::sync::Arc;

/// A product, chore, and `ready` execution, with this process registered as
/// the worker running that execution — i.e. the state a live worker session
/// presents to the engine.
pub struct WorkerFixture<S: ProposalServer> {
    pub server_state: Arc<S>,
    pub _dir: tempfile::TempDir,
    pub execution_id: String,
    pub work_item_id: String,
    pub peer_pid: libc::pid_t,
}

impl<S: ProposalServer> Default for WorkerFixture<S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<S: ProposalServer> WorkerFixture<S> {
    pub fn new() -> Self {
        let fx = Self::with_state(S::with_pr_state_checker(Arc::new(
            boss_work_db::FakePrStateChecker::always(boss_work_db::PrOpenState::Open),
        )));
        // Legacy seam tests select each consumer independently; protocol acceptance
        // tests use with_state and production defaults.
        fx.server_state
            .set_fixture_flag("worker_terminal_protocol", false)
            .unwrap();
        fx
    }

    pub fn new_running() -> Self {
        Self::new().running()
    }

    pub fn running(self) -> Self {
        self.server_state
            .work_db()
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

    pub fn with_state((server_state, dir): (Arc<S>, tempfile::TempDir)) -> Self {
        let (execution_id, work_item_id) = new_execution(&server_state, "Cleanup");
        let peer_pid = std::process::id() as libc::pid_t;
        server_state.worker_registry().register(peer_pid, execution_id.clone());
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
pub fn new_execution(server_state: &dyn crate::worker_fixture::WorkerFixture, chore_name: &str) -> (String, String) {
    new_execution_with_repo(
        server_state.work_db(),
        chore_name,
        boss_engine_runtime::test_support::TEST_REPO_REMOTE_URL,
    )
}

/// Drive one proposal verb through its handler and return the reply.
/// Uses the production request router, including peer attribution.
pub async fn call_with_peer(
    state: &dyn ProposalServer,
    peer_pid: Option<libc::pid_t>,
    req: FrontendRequest,
) -> FrontendEvent {
    let sink = make_session_sink();
    let handler = state.dispatch_fixture_request(sink.clone(), peer_pid, req);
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

pub async fn submit<S: ProposalServer>(fx: &WorkerFixture<S>, kind: ProposalKind, payload: Value) -> FrontendEvent {
    call_with_peer(
        fx.server_state.as_ref(),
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

pub use crate::database_fixtures::EmptyProposalWorkspace;

/// Build one live (`running`) `chore_implementation` execution against a
/// fake app runtime — the shape a `run_done` declaration is actually
/// submitted against (unlike a review-batch leaf/supervisor, most kinds
/// declaring `run_done` are plain implementation workers with no batch
/// machinery at all).
pub fn live_chore_execution<S: ProposalServer>() -> (Arc<S>, tempfile::TempDir, String, String) {
    live_chore_execution_with_pr_status::<S>(boss_engine_completion::PrStatus::None)
}

pub fn prepare_workspace_teardown(state: &dyn crate::worker_fixture::WorkerFixture, execution: &str) {
    boss_engine_runtime::test_support::preserve_test_workspace(state.work_db(), execution);
    register_working_worker(state, execution, 1);
    super::tmux_stub::install_teardown(state, execution, 4_194_303);
}

pub fn live_chore_execution_with_pr_status<S: ProposalServer>(
    status: boss_engine_completion::PrStatus,
) -> (Arc<S>, tempfile::TempDir, String, String) {
    // Model a worker that reports its published PR before declaring delivery.
    // Verify its execution branch without reaching GitHub from the sandbox.
    // This fixture tests proposal lifecycle, not the jj subprocess. Supply
    // the same explicit empty-workspace evidence as the completion fixtures.
    let report_url = match &status {
        boss_engine_completion::PrStatus::Fresh { url } => Some(url.clone()),
        _ => None,
    };
    let verifier = Arc::new(SettableHeadRefVerifier::default());
    let (server_state, dir) = S::with_pr_detector(
        Arc::new(FixedPrDetector(status)),
        Some(Arc::new(EmptyProposalWorkspace)),
        Some(verifier.clone()),
    );
    let (execution_id, work_item_id) = seed_live_chore(server_state.as_ref(), dir.path(), &verifier, report_url);
    (server_state, dir, execution_id, work_item_id)
}

/// Bind a PR to `work_item_id` directly — the same shortcut
/// Review fixtures take for their batch status column, since
/// standing up a real PR-open flow first is not the point of these tests.
pub fn set_task_pr_url(server_state: &dyn crate::worker_fixture::WorkerFixture, work_item_id: &str, pr_url: &str) {
    server_state
        .work_db()
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = ?2 WHERE id = ?1",
            rusqlite::params![work_item_id, pr_url],
        )
        .unwrap();
}

pub fn chore_named(
    state: &dyn crate::worker_fixture::WorkerFixture,
    product_id: &str,
    name: &str,
) -> Vec<boss_protocol::Task> {
    state
        .work_db()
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

pub fn question_task(state: &dyn crate::worker_fixture::WorkerFixture, id: &str) -> boss_protocol::Task {
    match state.work_db().get_work_item(id).unwrap() {
        boss_work_db::WorkItem::Task(task) | boss_work_db::WorkItem::Chore(task) => task,
        other => panic!("expected a task or chore, got {other:?}"),
    }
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

/// Seed the lifecycle after construction without compiling its recipe in the app.
fn seed_live_chore(
    state: &dyn ProposalServer,
    workspace_path: &std::path::Path,
    verifier: &SettableHeadRefVerifier,
    report_url: Option<String>,
) -> (String, String) {
    // Every test using this fixture exercises the `run_done` synchronous
    // finalize path, which `handle_submit_proposal` only takes with both
    // halves of the seam's kill switch on — see
    // `finalize_run_done_declaration`'s gate in `app::proposals`.
    state.set_fixture_flag("worker_proposals", true).unwrap();
    state.set_fixture_flag("run_done_proposals_seam", true).unwrap();
    let (execution_id, work_item_id) =
        new_execution_with_repo(state.work_db(), "Run-done target", "https://github.com/example/repo");
    verifier.set_head_ref(&format!("boss/{execution_id}"));
    state
        .work_db()
        .start_execution_run(
            &execution_id,
            "worker",
            "repo",
            "lease-run-done",
            "workspace-run-done",
            workspace_path.to_str().unwrap(),
        )
        .unwrap();
    if let Some(url) = report_url {
        boss_engine_completion::tests::report_pr_created(state.work_db(), &execution_id, &url);
    }
    state
        .worker_registry()
        .register(std::process::id() as libc::pid_t, execution_id.clone());
    (execution_id, work_item_id)
}
