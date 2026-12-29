//! Opaque server operations used by test-only proposal recipes.
use super::*;
use boss_engine_app_test_support::proposal_contract::ProposalServer;

#[async_trait::async_trait]
impl ProposalServer for TestServer {
    fn with_pr_state_checker(checker: Arc<dyn boss_work_db::PrStateChecker>) -> (Arc<Self>, tempfile::TempDir) {
        proposal_server::test_server_state_with_pr_state_checker(checker)
    }

    fn with_pr_detector(
        detector: Arc<dyn boss_engine_completion::PrDetector>,
        workspace: Option<Arc<dyn boss_engine_completion::WorkspaceDiffVerifier>>,
        verifier: Option<Arc<dyn boss_engine_completion::BranchVerifier>>,
    ) -> (Arc<Self>, tempfile::TempDir) {
        proposal_server::test_server_state_with_fakes_pr_detector_and_verifier(detector, workspace, verifier)
    }

    fn set_fixture_flag(&self, name: &str, enabled: bool) -> anyhow::Result<()> {
        self.feature_flags.set(name, enabled)
    }

    async fn dispatch_fixture_request(
        &self,
        sink: Arc<SessionSink>,
        peer_pid: Option<libc::pid_t>,
        request: FrontendRequest,
    ) {
        let ctx = self.dispatch_ctx_with_peer(&sink, "session-test", "req-1", peer_pid);
        dispatch_request(ctx, request, false).await;
    }
}

impl From<boss_engine_app_test_support::server_services::FixtureServices> for ServerStateOverrides {
    fn from(services: boss_engine_app_test_support::server_services::FixtureServices) -> Self {
        Self {
            cube_client: services.cube_client,
            execution_runner: services.execution_runner,
            branch_verifier: services.branch_verifier,
            workspace_diff_verifier: services.workspace_diff_verifier,
            source_packet_collector: services.source_packet_collector,
            pr_detector: services.pr_detector,
            pr_state_checker: services.pr_state_checker,
            ..Default::default()
        }
    }
}
