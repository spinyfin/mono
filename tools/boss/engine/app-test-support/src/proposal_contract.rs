//! Only the app operations needed by proposal fixture recipes.
use crate::worker_fixture::WorkerFixture;
use boss_engine_completion::{BranchVerifier, PrDetector, WorkspaceDiffVerifier};
use boss_protocol::FrontendRequest;
use boss_rpc_session_queue::session_queue::SessionSink;
use std::sync::Arc;

#[async_trait::async_trait]
pub trait ProposalServer: WorkerFixture {
    fn with_pr_state_checker(checker: Arc<dyn boss_work_db::PrStateChecker>) -> (Arc<Self>, tempfile::TempDir)
    where
        Self: Sized;
    fn with_pr_detector(
        detector: Arc<dyn PrDetector>,
        workspace: Option<Arc<dyn WorkspaceDiffVerifier>>,
        verifier: Option<Arc<dyn BranchVerifier>>,
    ) -> (Arc<Self>, tempfile::TempDir)
    where
        Self: Sized;
    fn set_fixture_flag(&self, name: &str, enabled: bool) -> anyhow::Result<()>;
    async fn dispatch_fixture_request(
        &self,
        sink: Arc<SessionSink>,
        peer_pid: Option<libc::pid_t>,
        request: FrontendRequest,
    );
}
