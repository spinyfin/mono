//! Shared by the operator read tests here and `bossctl`'s switch tests.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use boss_client_operator::{OperatorRuntime, RetentionPassPolicy, RetentionPassReport, RetentionPassTarget};
use boss_feature_flags::FeatureFlagsStore;
use boss_protocol::{
    AppUpdatePhase, AppUpdateResult, EngineToAppRequest, EngineToAppResponse, FrontendEvent, FrontendRequest,
    MetricLiveEntry,
};
use boss_work_db::WorkDb;
use tonic::Status;

pub mod review_fixture;

/// The metrics and retention operations of an [`OperatorRuntime`], for a
/// [`TestRuntime`] that has to serve them.
#[async_trait::async_trait]
pub trait RuntimeExtension: Send + Sync {
    fn live_metrics(&self) -> Vec<MetricLiveEntry>;
    fn reset_live_metrics(&self, name: Option<&str>) -> (u64, u64);
    fn retention_pass_enabled(&self) -> bool;
    async fn run_retention_pass(
        &self,
        target: RetentionPassTarget,
        policy: Option<RetentionPassPolicy>,
        dry_run: bool,
    ) -> Result<RetentionPassReport, Box<Status>>;
    async fn dispatch_local_request(
        &self,
        _peer_pid: Option<i32>,
        _request: FrontendRequest,
    ) -> Result<FrontendEvent, Box<Status>> {
        Err(Box::new(Status::unimplemented(
            "local request dispatch is not configured",
        )))
    }
}

/// An [`OperatorRuntime`] over one database.
pub struct TestRuntime {
    pub db: WorkDb,
    reads: Option<Arc<AtomicUsize>>,
    flags: Option<Arc<FeatureFlagsStore>>,
    extension: Option<Arc<dyn RuntimeExtension>>,
}

impl TestRuntime {
    pub fn new(db: WorkDb) -> Self {
        Self {
            db,
            reads: None,
            flags: None,
            extension: None,
        }
    }

    pub fn with_read_counter(mut self, reads: Arc<AtomicUsize>) -> Self {
        self.reads = Some(reads);
        self
    }

    pub fn with_feature_flags(mut self, flags: Arc<FeatureFlagsStore>) -> Self {
        self.flags = Some(flags);
        self
    }

    pub fn with_extension(mut self, extension: Arc<dyn RuntimeExtension>) -> Self {
        self.extension = Some(extension);
        self
    }

    fn count_read(&self) {
        if let Some(reads) = &self.reads {
            reads.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[async_trait::async_trait]
impl OperatorRuntime for TestRuntime {
    fn read_db(&self) -> Result<WorkDb, Box<Status>> {
        self.count_read();
        self.db
            .query_connection()
            .map_err(|error| Box::new(Status::internal(error.to_string())))
    }

    fn admit_local_request(&self, _peer_pid: Option<i32>, _request: &FrontendRequest) -> Result<(), Box<Status>> {
        Ok(())
    }

    fn host_db(&self) -> WorkDb {
        self.count_read();
        self.db.clone()
    }

    fn host_provisioning_enabled(&self) -> bool {
        self.flags
            .as_ref()
            .is_some_and(|flags| flags.is_enabled(boss_feature_flags::OPERATOR_HOST_PROVISIONING_FLAG))
    }

    async fn provision_host(&self, _id: &str, _ssh_target: &str) -> boss_protocol::WrapperPushOutcome {
        boss_protocol::WrapperPushOutcome::Skipped {
            reason: "HOME unset; cannot determine control-socket dir".into(),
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

    fn live_metrics(&self) -> Vec<MetricLiveEntry> {
        self.extension
            .as_ref()
            .map_or_else(Vec::new, |extension| extension.live_metrics())
    }

    fn reset_live_metrics(&self, name: Option<&str>) -> (u64, u64) {
        self.extension
            .as_ref()
            .map_or((0, 0), |extension| extension.reset_live_metrics(name))
    }

    fn retention_pass_enabled(&self) -> bool {
        self.extension
            .as_ref()
            .is_none_or(|extension| extension.retention_pass_enabled())
    }

    async fn run_retention_pass(
        &self,
        target: RetentionPassTarget,
        policy: Option<RetentionPassPolicy>,
        dry_run: bool,
    ) -> Result<RetentionPassReport, Box<Status>> {
        match &self.extension {
            Some(extension) => extension.run_retention_pass(target, policy, dry_run).await,
            None => Err(Box::new(Status::unimplemented(
                "retention passes are not supported by this runtime",
            ))),
        }
    }

    async fn dispatch_local_request(
        &self,
        peer_pid: Option<i32>,
        request: FrontendRequest,
    ) -> Result<FrontendEvent, Box<Status>> {
        match &self.extension {
            Some(extension) => extension.dispatch_local_request(peer_pid, request).await,
            None => Err(Box::new(Status::unimplemented(
                "local request dispatch is not configured",
            ))),
        }
    }
}
