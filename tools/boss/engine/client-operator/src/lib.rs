//! Operator-only `boss.client.v1` gRPC services mounted alongside the core
//! client router. Kept separate from `client-grpc` so operator handlers evolve
//! without recompiling transport, TLS, or mobile stream code.

pub mod attention_service;
pub mod host_lifecycle;
pub mod merge_review_service;
mod read;
pub mod settings_app_update;
pub mod settings_hosts;
pub mod settings_metrics;
pub mod settings_retention;
pub mod work_catalog_service;

use std::sync::Arc;
use std::time::Duration;

use boss_client_grpc::{ExtraServices, MethodPolicy};
use boss_protocol::{EngineToAppRequest, EngineToAppResponse, FrontendRequest, MetricLiveEntry, WrapperPushOutcome};
use boss_protocol_client_operator::v1::attention_service_server::AttentionServiceServer;
use boss_protocol_client_operator::v1::merge_review_service_server::MergeReviewServiceServer;
use boss_protocol_client_operator::v1::settings_service_server::SettingsServiceServer;
use boss_protocol_client_operator::v1::work_catalog_service_server::WorkCatalogServiceServer;
use boss_work_db::WorkDb;
use tonic::Status;

pub use attention_service::AttentionServiceImpl;
pub use merge_review_service::MergeReviewServiceImpl;

/// One of the five retention passes an operator can run on demand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetentionPassTarget {
    Executions,
    Attachments,
    CodexHomes,
    GrokHomes,
    AgyHomes,
}

/// The knobs shared by the retention passes. Values irrelevant to a target
/// are ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionPassPolicy {
    pub max_age_secs: i64,
    pub max_total_bytes: u64,
    pub keep_per_work_item: u32,
}

/// Superset of the per-target pass counts returned to the caller.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, bon::Builder)]
pub struct RetentionPassReport {
    pub scanned: u64,
    pub deleted: u64,
    pub deleted_bytes: u64,
    pub skipped_live: u64,
    pub kept_in_policy: u64,
    pub errors: u64,
    pub already_absent: u64,
    pub kept_for_transcripts: u64,
    pub kept_for_transcripts_bytes: u64,
    pub reclaimed_rows: u64,
    pub deleted_blobs: u64,
    pub reclaimed_bytes: u64,
    pub orphans_deleted: u64,
    pub driver_homes_reclaimed: u64,
}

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

    /// Live in-memory metric entries (metrics RPCs only).
    fn live_metrics(&self) -> Vec<MetricLiveEntry> {
        Vec::new()
    }

    /// Reset live in-memory metrics, returning `(counters, gauges)`.
    fn reset_live_metrics(&self, _name: Option<&str>) -> (u64, u64) {
        (0, 0)
    }

    /// Whether the `operator_retention_pass` switch is on.
    fn retention_pass_enabled(&self) -> bool {
        true
    }

    /// Run one retention pass in the engine, serialized with its hourly
    /// passes. `policy` absent means the engine's hourly policy.
    async fn run_retention_pass(
        &self,
        _target: RetentionPassTarget,
        _policy: Option<RetentionPassPolicy>,
        _dry_run: bool,
    ) -> Result<RetentionPassReport, Box<Status>> {
        Err(Box::new(Status::unimplemented(
            "retention passes are not supported by this runtime",
        )))
    }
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
        policies.extend_from_slice(attention_service::POLICIES);
        policies.extend_from_slice(merge_review_service::POLICIES);
        policies.extend_from_slice(work_catalog_service::POLICIES);
        policies.extend_from_slice(settings_hosts::POLICIES);
        policies.extend_from_slice(settings_app_update::POLICIES);
        policies.extend_from_slice(settings_metrics::POLICIES);
        policies.extend_from_slice(settings_retention::POLICIES);
        policies
    }
}

impl ExtraServices for OperatorServices {
    fn policies(&self) -> Vec<MethodPolicy> {
        Self::all_policies()
    }

    fn register(&self, builder: &mut tonic::service::RoutesBuilder, max_frame_bytes: Option<usize>) {
        macro_rules! add {
            ($server:expr) => {{
                let mut service = $server;
                if let Some(limit) = max_frame_bytes {
                    service = service
                        .max_decoding_message_size(limit)
                        .max_encoding_message_size(limit);
                }
                builder.add_service(service);
            }};
        }
        add!(AttentionServiceServer::new(AttentionServiceImpl::new(
            self.runtime.clone()
        )));
        add!(MergeReviewServiceServer::new(MergeReviewServiceImpl::new(
            self.runtime.clone()
        )));
        add!(WorkCatalogServiceServer::new(WorkCatalogServiceImpl::new(
            self.runtime.clone()
        )));
        add!(SettingsServiceServer::new(settings_hosts::SettingsServiceImpl::new(
            self.runtime.clone()
        )));
    }
}
