//! Only the app operations needed by proposal fixture recipes.
use crate::proposal_fakes::HeadRef;
use crate::session_fixtures::FixtureSession;
use crate::worker_fixture::WorkerFixture;
use boss_protocol::FrontendRequest;
use std::sync::Arc;

#[async_trait::async_trait]
pub trait ProposalServer: WorkerFixture {
    fn with_pr_state_checker(checker: Arc<dyn boss_work_db::PrStateChecker>) -> (Arc<Self>, tempfile::TempDir)
    where
        Self: Sized;
    type Session: FixtureSession;
    fn make_session() -> Self::Session;
    /// Model a worker that reports its published PR before declaring delivery.
    /// Verify its execution branch without reaching GitHub from the sandbox.
    /// This fixture tests proposal lifecycle, not the jj subprocess. Supply
    /// the same explicit empty-workspace evidence as the completion fixtures.
    fn with_live_chore_services() -> (Arc<Self>, tempfile::TempDir, Arc<HeadRef>)
    where
        Self: Sized;
    fn report_pr_created(&self, execution: &str, url: &str);
    fn set_fixture_flag(&self, name: &str, enabled: bool) -> anyhow::Result<()>;
    async fn dispatch_fixture_request(
        &self,
        sink: &Self::Session,
        peer_pid: Option<libc::pid_t>,
        request: FrontendRequest,
    );
}
