//! Runtime adapters for the independently compiled RPC owners.

use super::*;
use boss_protocol::{AdmissionLane, request_contract};
use boss_rpc_handler_context::{RequestContext, WorkInvalidation, WorkItemResolver, WorkPublisher};
use std::time::Instant;
use tokio::sync::oneshot;

/// Register an RPC handler with the engine's callback catalog.
///
/// A handler registered here must be dispatched through
/// [`boss_engine_callback_registry::RpcHandlerAdapter::dispatch`] so
/// production and fixture invocations share one registration.
pub fn register_rpc_handler_adapter<Req, F, Fut>(
    registry: &boss_engine_callback_registry::CallbackRegistry,
    name: impl Into<String>,
    fixture_request: Option<Req>,
    handler: F,
) -> boss_engine_callback_registry::RpcHandlerAdapter<Req>
where
    Req: Clone + Send + Sync + 'static,
    F: Fn(Req) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    boss_engine_callback_registry::register_rpc_handler(registry, name, fixture_request, handler)
}

/// Register every typed frontend route from the production request vocabulary.
///
/// Names come from [`boss_protocol::rpc::REQUEST_NAMES`], the same list the
/// dispatch table is generated from. Live local-only reads that deserialize
/// from a type-only JSON object get a fixture request; every other route is
/// still registered so the catalog is complete, and the adapter skips it
/// when the fixture driver has no request.
pub(in crate::app) fn register_production_rpc_routes(
    registry: &boss_engine_callback_registry::CallbackRegistry,
    server_state: &Arc<ServerState>,
) {
    for pascal_name in boss_protocol::rpc::REQUEST_NAMES {
        let name = rpc_callback_name(pascal_name);
        let fixture_request = fixture_request_for(pascal_name);
        let state = Arc::clone(server_state);
        let _adapter = register_rpc_handler_adapter(registry, name, fixture_request, move |request| {
            let state = Arc::clone(&state);
            async move {
                let (ctx, bulk_read) = super::dispatch::take_rpc_dispatch().unwrap_or_else(|| fixture_dispatch(&state));
                super::dispatch::dispatch_attributed_for_callback(ctx, request, bulk_read).await;
            }
        });
    }
}

pub(in crate::app) fn rpc_callback_name(pascal_name: &str) -> String {
    format!("rpc_{}", pascal_to_snake(pascal_name))
}

fn pascal_to_snake(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    for (index, ch) in name.chars().enumerate() {
        if ch.is_uppercase() {
            if index > 0 {
                out.push('_');
            }
            out.extend(ch.to_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

fn fixture_request_for(pascal_name: &str) -> Option<FrontendRequest> {
    let value = serde_json::json!({ "type": pascal_to_snake(pascal_name) });
    let request: FrontendRequest = serde_json::from_value(value).ok()?;
    (request_contract(&request).admission == AdmissionLane::Live).then_some(request)
}

fn fixture_dispatch(server_state: &Arc<ServerState>) -> (Dispatch, bool) {
    let (shutdown_tx, _shutdown_rx) = oneshot::channel();
    let sink = Arc::new(SessionSink::new(shutdown_tx, server_state.metrics.clone()));
    let ctx = Dispatch::builder()
        .server_state(Arc::clone(server_state))
        .work_db(server_state.work_db.clone())
        .sink(sink)
        .session_id("fixture")
        .request_id("fixture")
        .recv_instant(Instant::now())
        .decode_ms(0.0)
        .build();
    (ctx, false)
}

impl Dispatch {
    pub(super) fn into_reporting(self) -> boss_rpc_reporting::Dispatch {
        RequestContext {
            services: self.server_state,
            work_db: self.work_db,
            sink: self.sink,
            session_id: self.session_id,
            request_id: self.request_id,
            peer_pid: self.peer_pid,
        }
    }

    pub fn into_catalog(self) -> boss_rpc_work_catalog::Dispatch {
        RequestContext {
            services: self.server_state,
            work_db: self.work_db,
            sink: self.sink,
            session_id: self.session_id,
            request_id: self.request_id,
            peer_pid: self.peer_pid,
        }
    }
}

#[async_trait]
impl WorkItemResolver for ServerState {
    async fn resolve_work_item_id(&self, id: &str) -> Result<String> {
        ServerState::resolve_work_item_id(self, id).await
    }

    async fn resolve_work_item_id_including_deleted(&self, id: &str) -> Result<String> {
        ServerState::resolve_work_item_id_including_deleted(self, id).await
    }
}

#[async_trait]
impl WorkPublisher for ServerState {
    fn current_work_revision(&self) -> u64 {
        ServerState::current_work_revision(self)
    }

    async fn publish_work_invalidation(&self, invalidation: WorkInvalidation) -> u64 {
        publish_work_invalidation(
            self,
            &invalidation.session_id,
            &invalidation.request_id,
            invalidation.topics,
            &invalidation.reason,
            invalidation.product_id,
            invalidation.item_ids,
        )
        .await
    }

    fn resolve_status_actor(&self, peer_pid: Option<i32>) -> &'static str {
        resolve_status_actor(self, peer_pid)
    }

    async fn resolve_write_basis(
        self: Arc<Self>,
        peer_pid: Option<i32>,
        session_id: &str,
        request_id: &str,
        source: &str,
    ) -> String {
        resolve_write_basis(&self, peer_pid, session_id, request_id, source).await
    }

    async fn observe_rpc(&self, peer_pid: Option<i32>, item: &WorkItem, operation: &str, started: bool) {
        super::coordinator_thread_reconciliation::observe_rpc(self, peer_pid, item, operation, started).await;
    }
}

impl boss_rpc_reporting::ReportingServices for ServerState {
    fn feature_flags(&self) -> &boss_feature_flags::FeatureFlagsStore {
        &self.feature_flags
    }
    fn usage_page_cache(&self) -> &boss_usage_report::UsagePageCache {
        &self.usage_page_cache
    }
    fn spawn_coordinator_usage_refresh(self: Arc<Self>) {
        ServerState::spawn_coordinator_usage_refresh(&self);
    }
    fn probe_recorded_pid(&self, pid: Option<i64>) -> bool {
        boss_engine_runtime::durable_liveness::probe_recorded_pid(pid).is_alive()
    }
    fn quota_calibration(&self) -> Option<boss_protocol::QuotaCalibrationReport> {
        quota_calibration::load_stored(&self.work_db)
    }
    fn kiro_allowance(&self) -> boss_protocol::KiroAllowance {
        quota_calibration::kiro_allowance(self, &self.work_db)
    }
}

#[async_trait]
impl boss_rpc_work_catalog::CatalogServices for ServerState {
    fn design_doc_review_revision_enabled(&self) -> bool {
        self.feature_flags
            .is_enabled(boss_feature_flags::DESIGN_DOC_REVIEW_REVISION_FLAG)
    }
    async fn transport_default_created_via(&self, session_id: &str) -> String {
        transport_default_created_via(self, session_id).await
    }
    fn design_docs(&self) -> &Arc<boss_engine_design_docs::DesignDocsService> {
        &self.design_docs
    }
    fn design_doc_revalidation(&self) -> &Arc<design_docs::RevalidationRegistry> {
        &self.design_doc_revalidation
    }
    fn release_execution(&self, execution_id: String, active_runs: Vec<String>) {
        let handler = self.completion_handler.clone();
        boss_task_scope::spawn(async move {
            for run_id in active_runs {
                handler.force_release(&run_id).await;
            }
            handler.force_release(&execution_id).await;
        });
    }
}
