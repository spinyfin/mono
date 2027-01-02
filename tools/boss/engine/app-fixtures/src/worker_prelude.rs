//! Vocabulary for the worker pane and probe suites.

pub use crate::TestServer as ServerState;
pub use crate::TestServer;
pub use crate::{MemoryCredentialStore, test_credentials, tmux_stub};
pub use boss_engine_app::app::test_api::dispatch;
pub use boss_engine_app::app::test_api::worker_routes::process_signals::*;
pub use boss_engine_app::app::test_api::worker_routes::worker_events::*;
pub use boss_engine_app::app::test_api::worker_routes::{
    self, FocusPaneError, InterruptPaneError, OpenDocumentError, PaneInjectOutcome, PaneInputPosture, PaneSendFailure,
    PeerClass, ProbeDispatchOutcome, RevealItemError, RpcTier, SendInputError, build_chore_update_message, executions,
    live_worker_broadcast, pane_ops, panes, parked_delivery, probe_deadline, probe_interrupt, probe_reply_text, probes,
    proposals, readoption, task_update_notice, tmux_teardown, transcript_persist, work_items, worker_events,
};
pub use boss_engine_app::app::test_api::{
    AppChannelHealth, AppChannelHealthSnapshot, Credentials, Dispatch, SendToAppError, ServeDependencies,
    ServeOverrides, ServerStateOverrides, SessionEndReason, ideas, products, projects, read_error_is_peer_disconnect,
    send_response, serve_with_overrides, session_end,
};
pub use boss_engine_app_test_support::prelude::*;
pub use boss_engine_app_test_support::session_fixtures::{engine_request_envelope, response_envelope, topic_envelope};
pub use boss_engine_app_test_support::worker_helpers::*;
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
    crate::test_server::handle_frontend_connection(stream, state.as_ref().clone(), peer_pid).await
}

pub fn test_server_state_with_pr_state_checker(
    checker: Arc<dyn boss_work_db::PrStateChecker>,
) -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_overrides(crate::service_adapters::with_pr_state_checker(checker))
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
    test_server_state_with_overrides(crate::service_adapters::with_pr_detector(
        pr_detector,
        workspace_diff_verifier,
        None,
    ))
}

pub fn dispatch_for(state: &Arc<ServerState>, sink: &Arc<SessionSink>) -> Dispatch {
    state.dispatch_ctx(sink, "session-test", "req-1")
}

pub use crate::proposal_fakes::FixedPrDetector;
pub use crate::session_adapter::make_session_sink;
pub use boss_execution_contracts::ExecutionPublisher;
pub use boss_rpc_session_queue::session_queue::*;

pub use boss_engine_completion::{CompletionFixtureExt, SourcePacketCollectorFixtureExt};
pub use boss_engine_runtime::{
    CoordinatorFixtureExt, LiveWorkerFixtureExt, RunCostFixtureExt, SessionQueueFixtureExt, SessionSinkFixtureExt,
    WorkerPoolFixtureExt, frontend_metrics,
};
