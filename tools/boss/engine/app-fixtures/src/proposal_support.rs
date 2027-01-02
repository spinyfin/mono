//! Proposal fixture recipes, server constructors, probe helpers, and prelude.

pub mod proposal_server {
    pub use crate::proposal_fakes::{FixedPrDetector, PerPrHeadRefVerifier, SettableHeadRefVerifier};
    pub use crate::test_server::{TestServer as ServerState, TestServer, test_credentials};
    pub use boss_engine_app::app::test_api::{Credentials, ServerStateOverrides};
    use std::sync::Arc;

    /// Build a `ServerState` backed by a throwaway on-disk DB. The returned
    /// `TempDir` must be kept alive for as long as the `ServerState` is used —
    /// dropping it deletes the backing `state.db`.
    pub fn test_server_state() -> (Arc<ServerState>, tempfile::TempDir) {
        test_server_state_with_overrides(ServerStateOverrides::default())
    }

    pub fn test_server_state_with_flag_registries(
        flags: Vec<boss_feature_flags::FeatureFlagSpec>,
        experiments: Vec<boss_feature_flags::ExperimentSpec>,
    ) -> (Arc<ServerState>, tempfile::TempDir) {
        let mut overrides = ServerStateOverrides::default();
        overrides.feature_flag_registries = Some((flags, experiments));
        test_server_state_with_overrides(overrides)
    }

    pub fn test_server_state_with_overrides(overrides: ServerStateOverrides) -> (Arc<ServerState>, tempfile::TempDir) {
        test_server_state_with_credentials(overrides, test_credentials())
    }

    pub fn test_server_state_with_credentials(
        overrides: ServerStateOverrides,
        credentials: Credentials,
    ) -> (Arc<ServerState>, tempfile::TempDir) {
        let (server, dir) = TestServer::with_credentials(overrides, credentials);
        (Arc::new(server), dir)
    }

    /// Like [`test_server_state`], but wires
    /// [`boss_engine_runtime::test_support::AlwaysSucceedsCube`] /
    /// [`boss_engine_runtime::test_support::AlwaysSucceedsRunner`] in place of the
    /// production `CommandCubeClient` / `PaneSpawnRunner`. Use this for any
    /// app-level test that drives a dispatch far enough to reach a real
    /// `drain_ready_queue` claim — the production collaborators shell out to
    /// the real `cube` binary and spawn a real pane, which makes such a test
    /// both side-effecting and dependent on host state (pool/capability/
    /// scheduling) rather than deterministic.
    pub fn test_server_state_with_fakes() -> (Arc<ServerState>, tempfile::TempDir) {
        let (server, dir) = TestServer::with_fakes();
        (Arc::new(server), dir)
    }

    /// Build a server with deterministic PR state for comment submission.
    pub fn test_server_state_with_pr_state_checker(
        checker: Arc<dyn boss_work_db::PrStateChecker>,
    ) -> (Arc<ServerState>, tempfile::TempDir) {
        let (server, temp) = crate::test_server::test_server_state_with_pr_state_checker(checker);
        (Arc::new(server), temp)
    }

    /// Like [`test_server_state_with_fakes`], but also swaps in a fake
    /// [`boss_engine_completion::BranchVerifier`] so a test that drives a real
    /// `ServerState` through the production events-socket dispatch path (rather
    /// than calling a completion-handler method directly) can make the GitHub
    /// head-fetch fail deterministically. This reproduces an unreachable
    /// completion seam without a live network call and without relying on the
    /// test sandbox's `gh` process-exec denial to fail the call for us.
    pub fn test_server_state_with_source_collector(
        collector: boss_engine_completion::review_guide_capture::SourcePacketCollector,
        branch_verifier: Arc<dyn boss_engine_completion::BranchVerifier>,
    ) -> (Arc<ServerState>, tempfile::TempDir) {
        test_server_state_with_overrides(crate::test_server::source_collector_overrides(
            collector,
            branch_verifier,
        ))
    }

    /// Like [`test_server_state_with_fakes`], but supplies a fake
    /// [`boss_engine_completion::PrDetector`] so a test that drives the `run_done`
    /// delivery path through the real RPC handler gets a deterministic
    /// branch-keyed detection result instead of the sandbox's denied `gh`
    /// process-exec (which the engine correctly reads as "GitHub unreachable",
    /// not as "no PR"). `workspace_diff_verifier` likewise replaces the
    /// jj-subprocess workspace check when a test supplies explicit evidence.
    pub fn test_server_state_with_fakes_and_pr_detector(
        pr_detector: Arc<dyn boss_engine_completion::PrDetector>,
        workspace_diff_verifier: Option<Arc<dyn boss_engine_completion::WorkspaceDiffVerifier>>,
    ) -> (Arc<ServerState>, tempfile::TempDir) {
        test_server_state_with_fakes_pr_detector_and_verifier(pr_detector, workspace_diff_verifier, None)
    }

    pub fn test_server_state_with_fakes_pr_detector_and_verifier(
        pr_detector: Arc<dyn boss_engine_completion::PrDetector>,
        workspace_diff_verifier: Option<Arc<dyn boss_engine_completion::WorkspaceDiffVerifier>>,
        branch_verifier: Option<Arc<dyn boss_engine_completion::BranchVerifier>>,
    ) -> (Arc<ServerState>, tempfile::TempDir) {
        test_server_state_with_overrides(crate::test_server::fakes_pr_detector_overrides(
            pr_detector,
            workspace_diff_verifier,
            branch_verifier,
        ))
    }

    pub fn test_server_state_with_fakes_and_branch_verifier(
        branch_verifier: Arc<dyn boss_engine_completion::BranchVerifier>,
    ) -> (Arc<ServerState>, tempfile::TempDir) {
        test_server_state_with_fakes_branch_verifier_and_pr_state(branch_verifier, None)
    }

    pub fn test_server_state_with_fakes_branch_verifier_and_pr_state(
        branch_verifier: Arc<dyn boss_engine_completion::BranchVerifier>,
        pr_state_checker: Option<Arc<dyn boss_work_db::PrStateChecker>>,
    ) -> (Arc<ServerState>, tempfile::TempDir) {
        let temp = tempfile::tempdir().unwrap();
        let cfg = crate::service_adapters::config_at(temp.path());
        let state = ServerState::from_config(
            cfg,
            crate::service_adapters::with_branch_verifier(branch_verifier, pr_state_checker),
        );
        (Arc::new(state), temp)
    }

    /// Register a worker with activity at
    /// [`boss_protocol::WorkerActivity::Working`] (a PreToolUse with no
    /// balancing Stop). Used to assert the typed-input guard refuses
    /// mid-turn injection.
    pub fn register_working_worker(server_state: &ServerState, run_id: &str, slot_id: u8) {
        boss_engine_app_test_support::worker_helpers::register_working_worker(server_state, run_id, slot_id);
    }
}

pub mod proposal_fixtures {
    use super::proposal_server::ServerState;
    pub use crate::proposal_fakes::EmptyProposalWorkspace;
    use boss_engine_app::app::test_api::Dispatch;
    use boss_protocol::{FrontendEvent, FrontendRequest, ProposalKind};
    use boss_rpc_session_queue::session_queue::SessionSink;
    use serde_json::Value;
    use std::sync::Arc;

    pub type WorkerFixture = boss_engine_app_test_support::proposal_fixtures::WorkerFixture<ServerState>;
    pub use boss_engine_app_test_support::proposal_fixtures::{
        FILE_COUNT_SPLIT_NAME, file_count_split_payload, file_count_split_payload_with, listed,
        new_execution_with_repo, rejected, review_classification, review_report_payload, submit_request,
        submit_request_keyed, submitted, task_status,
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
        let verifier = Arc::new(crate::proposal_fakes::SettableHeadRefVerifier::default());
        let server = super::proposal_server::test_server_state_with_fakes_pr_detector_and_verifier(
            Arc::new(crate::proposal_fakes::FixedPrDetector(status)),
            Some(Arc::new(crate::proposal_fakes::EmptyProposalWorkspace)),
            Some(verifier.clone()),
        );
        boss_engine_app_test_support::proposal_fixtures::live_chore_execution_with_server(
            server,
            &verifier.0,
            report_url,
        )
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
}

pub mod proposal_probes {
    pub use boss_engine_app::app::test_api::proposal_probes::TestProbeRecord;
    use boss_protocol::ProbeDeliveryState;
    use std::sync::Arc;

    pub async fn handle_undelivered_project_plan_review_probe(
        server: Arc<crate::TestServer>,
        run: String,
        id: String,
        state: ProbeDeliveryState,
        detail: Option<String>,
    ) {
        boss_engine_app::app::test_api::proposal_probes::handle_undelivered_project_plan_review_probe(
            Arc::new(server.as_inner().clone()),
            run,
            id,
            state,
            detail,
        )
        .await;
    }

    pub fn install_live_tmux_delivery(
        server: &crate::TestServer,
        run_id: &str,
        slot_id: u8,
        session_name: &str,
    ) -> Arc<crate::tmux_stub::RecordingPaneRunner> {
        crate::fixtures::install_live_tmux_delivery(server, run_id, slot_id, session_name)
    }
}

pub mod proposal_prelude {
    pub use boss_engine_completion::{CompletionFixtureExt, SourcePacketCollectorFixtureExt};
    pub use boss_engine_runtime::{
        CoordinatorFixtureExt, LiveWorkerFixtureExt, RunCostFixtureExt, SessionQueueFixtureExt, SessionSinkFixtureExt,
        WorkerPoolFixtureExt, frontend_metrics,
    };

    pub use super::proposal_fixtures::*;
    pub use super::proposal_server::*;
    pub use crate::background_confinement;
    pub use crate::handle_frontend_connection;
    pub use crate::session_adapter::make_session_sink;
    pub use crate::tmux_stub;
    pub use anyhow::Result;
    pub use boss_engine_app::app::test_api::{
        Dispatch, PeerClass, ServeDependencies, ServeOverrides, handle_request, serve_with_overrides, worker_events,
    };
    pub use boss_engine_runtime::config::RuntimeConfig;
    pub use boss_engine_runtime::events_socket::peer_pid;
    pub use boss_engine_runtime::test_support::*;
    pub use boss_event_bus::{Event, EventBus, EventKind, TopicFilter};
    pub use boss_execution_contracts::CubeClient;
    pub use boss_protocol::{
        FrontendEvent, FrontendEventEnvelope, FrontendRequest, ProbeDeliveryState, TopicEventPayload, WorkerEvent,
    };
    pub use boss_rpc_session_queue::session_queue::*;
    pub use boss_work_db::{ExecutionKind, ExecutionStatus, Task, TaskStatus, WorkDb, WorkItem};
    pub use std::path::{Path, PathBuf};
    pub use std::sync::atomic::Ordering;
    pub use std::sync::{Arc, Mutex as StdMutex};
    pub use std::time::{Duration, Instant};
    pub use tokio::net::UnixStream;
    pub use tokio::sync::oneshot;
    pub use tokio::time::timeout;
}
