//! Shared by the operator read tests here and `bossctl`'s switch tests.

use boss_client_operator::OperatorRuntime;
use boss_protocol::{AppUpdatePhase, AppUpdateResult, EngineToAppRequest, EngineToAppResponse, FrontendRequest};
use boss_work_db::WorkDb;
use tonic::Status;

pub mod review_fixture;

/// An [`OperatorRuntime`] over one database.
pub struct TestRuntime {
    pub db: WorkDb,
}

#[async_trait::async_trait]
impl OperatorRuntime for TestRuntime {
    fn read_db(&self) -> Result<WorkDb, Box<Status>> {
        self.db
            .query_connection()
            .map_err(|error| Box::new(Status::internal(error.to_string())))
    }

    fn admit_local_request(&self, _peer_pid: Option<i32>, _request: &FrontendRequest) -> Result<(), Box<Status>> {
        Ok(())
    }

    fn host_db(&self) -> WorkDb {
        self.db.clone()
    }

    fn host_provisioning_enabled(&self) -> bool {
        false
    }

    async fn provision_host(&self, _id: &str, _ssh_target: &str) -> boss_protocol::WrapperPushOutcome {
        boss_protocol::WrapperPushOutcome::Skipped {
            reason: "unused in read tests".into(),
        }
    }

    async fn send_to_app(
        &self,
        _request: EngineToAppRequest,
        _wait: std::time::Duration,
    ) -> Result<EngineToAppResponse, Box<Status>> {
        Ok(EngineToAppResponse::AppUpdate {
            result: Ok(AppUpdateResult {
                status: AppUpdatePhase::UpToDate,
                from: Some("1.0.0".into()),
                to: None,
                attempt: None,
                reason: None,
                app_version: "1.0.0".into(),
            }),
        })
    }

    fn engine_version(&self) -> String {
        "1.0.0".into()
    }
}
