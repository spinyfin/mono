//! Shared worker fixture handles; implementations preserve each server's identity.
use boss_protocol::EngineToAppResponse;
use boss_work_db::WorkDb;
use std::sync::Arc;

/// An owned event operation for tasks that outlive a borrowed fixture.
pub type WorkerEventSender = Arc<dyn Fn(u8, boss_protocol::WorkerEvent) + Send + Sync>;

#[async_trait::async_trait]
pub trait WorkerFixture: Send + Sync {
    fn work_db(&self) -> &Arc<WorkDb>;
    fn register_worker(&self, pid: libc::pid_t, run: String);
    fn register_run_slot(&self, run: &str, slot: u8);
    fn register_tmux_run_slot(&self, run: &str, slot: u8, session: &str);
    fn register_spawn(&self, slot: u8, run: String, model: &str, pid: i32);
    fn set_worker_activity(&self, slot: u8, activity: boss_protocol::WorkerActivity);
    fn worker_activity(&self, slot: u8) -> Option<boss_protocol::WorkerActivity>;
    fn apply_worker_event(&self, slot: u8, event: &boss_protocol::WorkerEvent);
    fn worker_event_sender(&self) -> WorkerEventSender;
    fn preserve_workspace(&self, execution: &str);
    fn escalation_attention_kind(&self) -> &'static str;
    fn set_tmux_override_for_test(&self, tmux: boss_tmux::Tmux);
    fn set_delivery_tmux(&self, tmux: boss_tmux::Tmux);
    async fn deliver_app_response(&self, session: &str, request: &str, response: EngineToAppResponse);
}

#[async_trait::async_trait]
impl<T: WorkerFixture + ?Sized> WorkerFixture for Arc<T> {
    fn work_db(&self) -> &Arc<WorkDb> {
        self.as_ref().work_db()
    }
    fn register_worker(&self, pid: libc::pid_t, run: String) {
        self.as_ref().register_worker(pid, run)
    }
    fn register_run_slot(&self, run: &str, slot: u8) {
        self.as_ref().register_run_slot(run, slot)
    }
    fn register_tmux_run_slot(&self, run: &str, slot: u8, session: &str) {
        self.as_ref().register_tmux_run_slot(run, slot, session)
    }
    fn register_spawn(&self, slot: u8, run: String, model: &str, pid: i32) {
        self.as_ref().register_spawn(slot, run, model, pid)
    }
    fn set_worker_activity(&self, slot: u8, activity: boss_protocol::WorkerActivity) {
        self.as_ref().set_worker_activity(slot, activity)
    }
    fn worker_activity(&self, slot: u8) -> Option<boss_protocol::WorkerActivity> {
        self.as_ref().worker_activity(slot)
    }
    fn apply_worker_event(&self, slot: u8, event: &boss_protocol::WorkerEvent) {
        self.as_ref().apply_worker_event(slot, event)
    }
    fn worker_event_sender(&self) -> WorkerEventSender {
        self.as_ref().worker_event_sender()
    }
    fn escalation_attention_kind(&self) -> &'static str {
        self.as_ref().escalation_attention_kind()
    }
    fn preserve_workspace(&self, execution: &str) {
        self.as_ref().preserve_workspace(execution)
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
    async fn dispatch_live_worker_state(&self, event: boss_protocol::WorkerEvent, run: Option<String>);
    fn probe_lifecycle_state(&self, probe_id: &str) -> Option<boss_protocol::ProbeDeliveryState>;
    fn probe_record_debug(&self, probe_id: &str) -> String;
}

#[async_trait::async_trait]
impl<T: ProbeFixture + 'static> ProbeFixture for Arc<T> {
    fn clone_probe_fixture(&self) -> Arc<dyn ProbeFixture> {
        self.clone()
    }
    async fn dispatch_live_worker_state(&self, event: boss_protocol::WorkerEvent, run: Option<String>) {
        self.as_ref().dispatch_live_worker_state(event, run).await;
    }
    fn probe_lifecycle_state(&self, probe_id: &str) -> Option<boss_protocol::ProbeDeliveryState> {
        self.as_ref().probe_lifecycle_state(probe_id)
    }
    fn probe_record_debug(&self, probe_id: &str) -> String {
        self.as_ref().probe_record_debug(probe_id)
    }
}
