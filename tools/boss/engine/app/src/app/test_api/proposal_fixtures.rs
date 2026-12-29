//! Concrete adapters for the shared test-only proposal fixtures.
use super::Dispatch;
use super::proposal_server::*;
use boss_protocol::{FrontendEvent, FrontendRequest, ProposalKind};
use boss_rpc_session_queue::session_queue::SessionSink;
use serde_json::Value;
use std::sync::Arc;

pub type WorkerFixture = boss_engine_app_test_support::proposal_fixtures::WorkerFixture<ServerState>;
pub use boss_engine_app_test_support::proposal_fixtures::{
    FILE_COUNT_SPLIT_NAME, file_count_split_payload, file_count_split_payload_with, listed, new_execution_with_repo,
    rejected, review_classification, review_report_payload, submit_request, submit_request_keyed, submitted,
    task_status,
};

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

pub fn new_execution(server_state: &Arc<ServerState>, chore_name: &str) -> (String, String) {
    boss_engine_app_test_support::proposal_fixtures::new_execution(server_state, chore_name)
}

pub async fn call_with_peer(
    state: &Arc<ServerState>,
    peer_pid: Option<libc::pid_t>,
    req: FrontendRequest,
) -> FrontendEvent {
    boss_engine_app_test_support::proposal_fixtures::call_with_peer(state.as_ref(), peer_pid, req).await
}

pub async fn submit(fx: &WorkerFixture, kind: ProposalKind, payload: Value) -> FrontendEvent {
    boss_engine_app_test_support::proposal_fixtures::submit::<ServerState>(fx, kind, payload).await
}

pub fn live_chore_execution() -> (Arc<ServerState>, tempfile::TempDir, String, String) {
    boss_engine_app_test_support::proposal_fixtures::live_chore_execution::<ServerState>()
}

pub fn prepare_workspace_teardown(state: &Arc<ServerState>, execution: &str) {
    boss_engine_app_test_support::proposal_fixtures::prepare_workspace_teardown(state, execution)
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
    let verifier = Arc::new(super::proposal_fakes::SettableHeadRefVerifier::default());
    let server = super::proposal_server::test_server_state_with_fakes_pr_detector_and_verifier(
        Arc::new(super::proposal_fakes::FixedPrDetector(status)),
        Some(Arc::new(super::proposal_fakes::EmptyProposalWorkspace)),
        Some(verifier.clone()),
    );
    boss_engine_app_test_support::proposal_fixtures::live_chore_execution_with_server(server, &verifier.0, report_url)
}

pub fn set_task_pr_url(server_state: &Arc<ServerState>, work_item_id: &str, pr_url: &str) {
    boss_engine_app_test_support::proposal_fixtures::set_task_pr_url(server_state, work_item_id, pr_url)
}

pub fn chore_named(state: &ServerState, product_id: &str, name: &str) -> Vec<boss_protocol::Task> {
    boss_engine_app_test_support::proposal_fixtures::chore_named(state, product_id, name)
}

pub fn question_task(state: &ServerState, id: &str) -> boss_protocol::Task {
    boss_engine_app_test_support::proposal_fixtures::question_task(state, id)
}

pub use super::proposal_fakes::EmptyProposalWorkspace;
