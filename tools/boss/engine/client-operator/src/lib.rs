//! Operator-only `boss.client.v1` gRPC services mounted alongside the core
//! client router. Kept separate from `client-grpc` so operator handlers evolve
//! without recompiling transport, TLS, or mobile stream code.

pub mod host_lifecycle;
pub mod settings_app_update;
pub mod settings_hosts;
pub mod work_catalog_service;

use std::sync::Arc;
use std::time::Duration;

use boss_client_grpc::{ExtraServices, MethodPolicy};
use boss_protocol::{EngineToAppRequest, EngineToAppResponse, FrontendRequest, WrapperPushOutcome};
use boss_protocol_client_operator::v1::settings_service_server::SettingsServiceServer;
use boss_protocol_client_operator::v1::work_catalog_service_server::WorkCatalogServiceServer;
use boss_work_db::WorkDb;
use tonic::Status;

pub use work_catalog_service::WorkCatalogServiceImpl;

/// Process-local engine surface used by operator gRPC handlers (implemented by
/// `engine/app` and by test doubles). `client-operator` never depends on
/// `engine/app`.
#[async_trait::async_trait]
pub trait OperatorRuntime: Send + Sync {
    /// Open a read connection for database-backed queries that do not queue
    /// behind the ordered request lane.
    fn read_db(&self) -> Result<WorkDb, Box<Status>>;

    /// Apply the legacy frontend socket's admission decision for an operator
    /// RPC carrying an internal [`FrontendRequest`].
    fn admit_local_request(&self, peer_pid: Option<i32>, request: &FrontendRequest) -> Result<(), Box<Status>>;

    /// The engine-owned writer, retaining its event bus and connection pool.
    fn host_db(&self) -> WorkDb;
    fn host_provisioning_enabled(&self) -> bool;
    async fn provision_host(&self, id: &str, ssh_target: &str) -> WrapperPushOutcome;

    /// Relay one engine→app request and wait up to `wait` for the reply.
    /// Transport failures are already mapped to gRPC statuses by the
    /// `engine/app` adapter (`FAILED_PRECONDITION` when no app is
    /// registered, `DEADLINE_EXCEEDED` when the app is too old to answer).
    async fn send_to_app(
        &self,
        request: EngineToAppRequest,
        wait: Duration,
    ) -> Result<EngineToAppResponse, Box<Status>>;

    /// Stamped engine version (`1.0.N` or `1.0.N-dev-<sha>`). Filled onto
    /// app-update status replies so `bossctl update` can confirm the new
    /// engine came up, not only that the app relaunched.
    fn engine_version(&self) -> String;
}

/// Operator services and their composed caller policies.
pub struct OperatorServices {
    runtime: Arc<dyn OperatorRuntime>,
}

impl OperatorServices {
    pub fn new(runtime: Arc<dyn OperatorRuntime>) -> Self {
        Self { runtime }
    }

    /// Policies for every operator RPC registered by this crate.
    pub fn all_policies() -> Vec<MethodPolicy> {
        let mut policies = Vec::new();
        policies.extend_from_slice(work_catalog_service::POLICIES);
        policies.extend_from_slice(settings_hosts::POLICIES);
        policies.extend_from_slice(settings_app_update::POLICIES);
        policies
    }
}

impl ExtraServices for OperatorServices {
    fn policies(&self) -> Vec<MethodPolicy> {
        Self::all_policies()
    }

    fn register(&self, builder: &mut tonic::service::RoutesBuilder, max_frame_bytes: Option<usize>) {
        let mut work_catalog = WorkCatalogServiceServer::new(WorkCatalogServiceImpl::new(self.runtime.clone()));
        if let Some(limit) = max_frame_bytes {
            work_catalog = work_catalog
                .max_decoding_message_size(limit)
                .max_encoding_message_size(limit);
        }
        builder.add_service(work_catalog);
        let mut settings = SettingsServiceServer::new(settings_hosts::SettingsServiceImpl::new(self.runtime.clone()));
        if let Some(limit) = max_frame_bytes {
            settings = settings
                .max_decoding_message_size(limit)
                .max_encoding_message_size(limit);
        }
        builder.add_service(settings);
    }
}
