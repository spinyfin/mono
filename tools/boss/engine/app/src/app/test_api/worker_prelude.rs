//! Vocabulary for the worker pane and probe suites.
pub use super::dispatch;
pub use super::worker_routes::ServerState;
pub use super::worker_routes::process_signals::*;
pub use super::worker_routes::worker_events::*;
pub use super::worker_routes::*;
pub use super::worker_routes::{executions, work_items, worker_events};
pub use super::{
    AppChannelHealth, AppChannelHealthSnapshot, Credentials, Dispatch, MemoryCredentialStore, SendToAppError,
    ServeDependencies, ServeOverrides, ServerStateOverrides, SessionEndReason, TestServer, engine_request_envelope,
    frontend_metrics, ideas, make_session_sink, products, projects, read_error_is_peer_disconnect, response_envelope,
    send_response, serve_with_overrides, session_end, test_credentials, topic_envelope,
};
pub use boss_engine_app_test_support::prelude::*;
pub use boss_engine_app_test_support::worker_helpers::register_idle_worker;
pub use boss_engine_app_test_support::{tmux_stub, worker_helpers::*};
pub use boss_engine_completion::{PaneReleaseOutcome, ProbeQueuer, WorkerPaneReleaser};
pub use boss_engine_runtime::config::RuntimeConfig;
pub use boss_engine_runtime::test_support::request_manual_execution;
pub use boss_protocol::*;
pub use boss_work_db::{ExecutionKind, ExecutionStatus, TaskStatus, WorkItem};
pub use std::collections::{HashMap, HashSet};
pub use std::path::{Path, PathBuf};
pub use std::sync::atomic::{AtomicU64, Ordering};
pub use tokio::io::AsyncWriteExt;
pub use tokio::time::timeout;

pub async fn handle_frontend_connection(
    stream: tokio::net::UnixStream,
    state: Arc<ServerState>,
    peer_pid: Option<libc::pid_t>,
) -> Result<()> {
    super::handle_frontend_connection(stream, state.as_ref().clone(), peer_pid).await
}

pub fn test_server_state_with_pr_state_checker(
    checker: Arc<dyn boss_work_db::PrStateChecker>,
) -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_overrides(
        ServerStateOverrides::builder()
            .cube_client(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsCube))
            .execution_runner(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner))
            .pr_state_checker(checker)
            .build(),
    )
}

pub fn test_server_state() -> (Arc<ServerState>, tempfile::TempDir) {
    let (state, dir) = ServerState::new();
    (Arc::new(state), dir)
}
pub fn test_server_state_with_fakes() -> (Arc<ServerState>, tempfile::TempDir) {
    let (state, dir) = ServerState::with_fakes();
    (Arc::new(state), dir)
}
pub fn test_server_state_with_overrides(overrides: ServerStateOverrides) -> (Arc<ServerState>, tempfile::TempDir) {
    let (state, dir) = ServerState::with_overrides(overrides);
    (Arc::new(state), dir)
}

pub fn test_server_state_with_fakes_and_pr_detector(
    pr_detector: Arc<dyn boss_engine_completion::PrDetector>,
    workspace_diff_verifier: Option<Arc<dyn boss_engine_completion::WorkspaceDiffVerifier>>,
) -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_overrides(
        ServerStateOverrides::builder()
            .cube_client(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsCube))
            .execution_runner(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner))
            .pr_detector(pr_detector)
            .pr_state_checker(Arc::new(
                boss_work_db::FakePrStateChecker::always(boss_work_db::PrOpenState::Open)
                    .with_base(boss_work_db::PrBaseVerdict::DefaultBranch),
            ))
            .maybe_workspace_diff_verifier(workspace_diff_verifier)
            .build(),
    )
}

pub fn dispatch_for(state: &Arc<ServerState>, sink: &Arc<SessionSink>) -> Dispatch {
    state.dispatch_ctx(sink, "session-test", "req-1")
}
