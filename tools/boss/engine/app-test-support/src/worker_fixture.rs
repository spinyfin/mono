//! Shared worker fixture handles; implementations preserve each server's identity.
use boss_engine_live_worker_state::LiveWorkerStateRegistry;
use boss_engine_runtime::worker_registry::WorkerRegistry;
use boss_protocol::EngineToAppResponse;
use boss_work_db::WorkDb;
use std::sync::Arc;

#[async_trait::async_trait]
pub trait WorkerFixture: Send + Sync {
    fn work_db(&self) -> &Arc<WorkDb>;
    fn worker_registry(&self) -> &WorkerRegistry;
    fn live_worker_states(&self) -> &Arc<LiveWorkerStateRegistry>;
    fn set_tmux_override_for_test(&self, tmux: boss_tmux::Tmux);
    fn set_delivery_tmux(&self, tmux: boss_tmux::Tmux);
    async fn deliver_app_response(&self, session: &str, request: &str, response: EngineToAppResponse);
}

#[async_trait::async_trait]
impl<T: WorkerFixture + ?Sized> WorkerFixture for Arc<T> {
    fn work_db(&self) -> &Arc<WorkDb> {
        self.as_ref().work_db()
    }
    fn worker_registry(&self) -> &WorkerRegistry {
        self.as_ref().worker_registry()
    }
    fn live_worker_states(&self) -> &Arc<LiveWorkerStateRegistry> {
        self.as_ref().live_worker_states()
    }
    fn set_tmux_override_for_test(&self, tmux: boss_tmux::Tmux) {
        self.as_ref().set_tmux_override_for_test(tmux);
    }
    fn set_delivery_tmux(&self, tmux: boss_tmux::Tmux) {
        self.as_ref().set_delivery_tmux(tmux);
    }
    async fn deliver_app_response(&self, session: &str, request: &str, response: EngineToAppResponse) {
        self.as_ref().deliver_app_response(session, request, response).await;
    }
}

/// Probe-delivery observations shared by fixtures without importing the app.
#[async_trait::async_trait]
pub trait ProbeFixture: WorkerFixture {
    fn clone_probe_fixture(&self) -> Arc<dyn ProbeFixture>;
    async fn dispatch_live_worker_state(&self, incoming: &boss_engine_runtime::events_socket::IncomingHookEvent);
    fn probe_lifecycle_state(&self, probe_id: &str) -> Option<boss_protocol::ProbeDeliveryState>;
    fn probe_record_debug(&self, probe_id: &str) -> String;
}

#[async_trait::async_trait]
impl<T: ProbeFixture + 'static> ProbeFixture for Arc<T> {
    fn clone_probe_fixture(&self) -> Arc<dyn ProbeFixture> {
        self.clone()
    }
    async fn dispatch_live_worker_state(&self, incoming: &boss_engine_runtime::events_socket::IncomingHookEvent) {
        self.as_ref().dispatch_live_worker_state(incoming).await;
    }
    fn probe_lifecycle_state(&self, probe_id: &str) -> Option<boss_protocol::ProbeDeliveryState> {
        self.as_ref().probe_lifecycle_state(probe_id)
    }
    fn probe_record_debug(&self, probe_id: &str) -> String {
        self.as_ref().probe_record_debug(probe_id)
    }
}
