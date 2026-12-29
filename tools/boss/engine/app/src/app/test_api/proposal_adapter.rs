//! Opaque server operations used by test-only proposal recipes.
use super::*;
use boss_engine_app_test_support::proposal_contract::ProposalServer;

#[async_trait::async_trait]
impl ProposalServer for TestServer {
    fn with_pr_state_checker(checker: Arc<dyn boss_work_db::PrStateChecker>) -> (Arc<Self>, tempfile::TempDir) {
        proposal_server::test_server_state_with_pr_state_checker(checker)
    }

    type Session = super::session_adapter::Session;
    fn make_session() -> Self::Session {
        super::session_adapter::Session(super::session_adapter::make_session_sink())
    }
    fn with_live_chore_services() -> (
        Arc<Self>,
        tempfile::TempDir,
        Arc<boss_engine_app_test_support::proposal_fakes::HeadRef>,
    ) {
        let verifier = Arc::new(super::proposal_fakes::SettableHeadRefVerifier::default());
        let (state, dir) = proposal_server::test_server_state_with_fakes_pr_detector_and_verifier(
            Arc::new(super::proposal_fakes::FixedPrDetector(
                boss_engine_completion::PrStatus::None,
            )),
            Some(Arc::new(super::proposal_fakes::EmptyProposalWorkspace)),
            Some(verifier.clone()),
        );
        (state, dir, verifier.0.clone())
    }
    fn report_pr_created(&self, execution: &str, url: &str) {
        boss_engine_completion::tests::report_pr_created(&self.work_db, execution, url);
    }

    fn set_fixture_flag(&self, name: &str, enabled: bool) -> anyhow::Result<()> {
        self.feature_flags.set(name, enabled)
    }

    async fn dispatch_fixture_request(
        &self,
        sink: &Self::Session,
        peer_pid: Option<libc::pid_t>,
        request: FrontendRequest,
    ) {
        let ctx = self.dispatch_ctx_with_peer(&sink.0, "session-test", "req-1", peer_pid);
        dispatch_request(ctx, request, false).await;
    }
}
