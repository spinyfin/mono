//! Probe helpers for proposal delivery regressions.
use super::TestServer;
use crate::app::probes::PendingProbe;
use boss_protocol::ProbeDeliveryState;
use std::sync::Arc;

pub struct TestProbeRecord {
    pub state: ProbeDeliveryState,
    pub detail: Option<String>,
    pub settled_by_pane_release: bool,
}

impl TestServer {
    pub fn queue_project_plan_review_probe(&self, run: String, text: String) -> String {
        self.inner.queue_project_plan_review_probe(run, text)
    }

    pub fn requeue_probe_front(&self, run: String, probe: PendingProbe) {
        self.inner.requeue_probe_front(run, probe);
    }

    pub fn probe_record(&self, id: &str) -> Option<TestProbeRecord> {
        self.inner.probe_record(id).map(|p| TestProbeRecord {
            state: p.state,
            detail: p.detail,
            settled_by_pane_release: p.settled_by_pane_release,
        })
    }
    pub async fn expire_probe_after_operation(&self, run: &str, id: &str) -> ProbeDeliveryState {
        self.inner.expire_probe_after_operation(run, id).await
    }
    pub async fn settle_probes_for_released_run(&self, run: &str) {
        self.inner.settle_probes_for_released_run(run).await;
    }
    pub fn abandon_pending_probes_for_terminated_run(&self, run: &str, cause: &str) -> Vec<String> {
        self.inner.abandon_pending_probes_for_terminated_run(run, cause)
    }
    pub fn settle_interrupted_probe_reply(&self, run: &str, id: &str) -> Vec<String> {
        self.inner.settle_interrupted_probe_reply(run, id)
    }
}

pub async fn handle_undelivered_project_plan_review_probe(
    server: Arc<TestServer>,
    run: String,
    id: String,
    state: ProbeDeliveryState,
    detail: Option<String>,
) {
    crate::app::gatekeeper::handle_undelivered_project_plan_review_probe(server.inner.clone(), run, id, state, detail)
        .await;
}

#[cfg(test)]
pub fn install_live_tmux_delivery(
    server: &TestServer,
    run_id: &str,
    slot_id: u8,
    session_name: &str,
) -> Arc<super::tmux_stub::RecordingPaneRunner> {
    super::fixtures::install_live_tmux_delivery(server, run_id, slot_id, session_name)
}
