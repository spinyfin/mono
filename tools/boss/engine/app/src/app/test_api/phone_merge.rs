//! Access the production board adapter without exposing private server state.
use super::*;

pub struct TestBoardRuntime {
    runtime: Arc<dyn boss_client_grpc::BoardRuntime>,
    pub auth: boss_client_auth::ClientAuthStore,
}

impl std::ops::Deref for TestBoardRuntime {
    type Target = dyn boss_client_grpc::BoardRuntime;

    fn deref(&self) -> &Self::Target {
        self.runtime.as_ref()
    }
}

impl TestServer {
    pub fn board_runtime(&self) -> TestBoardRuntime {
        let (runtime, auth) = super::super::server::client_grpc::test_board_runtime(self.inner.clone());
        TestBoardRuntime { runtime, auth }
    }
}
