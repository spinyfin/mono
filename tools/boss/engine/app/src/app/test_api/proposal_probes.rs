//! Opaque probe handles for proposal delivery regressions.
use super::TestServer;
use crate::app::probes::PendingProbe;
use boss_protocol::ProbeDeliveryState;
use std::sync::Arc;

pub struct TestProbe {
    pub probe_id: String,
    pub text: String,
    inner: PendingProbe,
}
impl From<PendingProbe> for TestProbe {
    fn from(inner: PendingProbe) -> Self {
        Self {
            probe_id: inner.probe_id.clone(),
            text: inner.text.clone(),
            inner,
        }
    }
}

pub struct TestProbeRecord {
    pub state: ProbeDeliveryState,
    pub detail: Option<String>,
    pub settled_by_pane_release: bool,
}

impl TestServer {
    pub fn queue_probe(&self, run: String, text: String, urgent: bool) -> String {
        self.inner.queue_probe(run, text, urgent)
    }
    pub fn queue_project_plan_review_probe(&self, run: String, text: String) -> String {
        self.inner.queue_project_plan_review_probe(run, text)
    }
    pub fn pending_probe_count(&self, run: &str) -> usize {
        self.inner.pending_probe_count(run)
    }
    pub fn pop_pending_probe(&self, run: &str) -> Option<TestProbe> {
        self.inner.pop_pending_probe(run).map(Into::into)
    }
    pub fn requeue_probe_front(&self, run: String, probe: TestProbe) {
        self.inner.requeue_probe_front(run, probe.inner);
    }
    pub fn probe_lifecycle_state(&self, id: &str) -> Option<ProbeDeliveryState> {
        self.inner.probe_lifecycle_state(id)
    }
    pub fn set_probe_lifecycle(&self, id: &str, state: ProbeDeliveryState) {
        self.inner.set_probe_lifecycle(id, state);
    }
    pub fn try_reserve_probe_for_delivery(&self, run: &str, path: Option<String>, offset: u64) -> Option<TestProbe> {
        self.inner
            .try_reserve_probe_for_delivery(run, path, offset)
            .map(Into::into)
    }
    pub fn try_reserve_specific_probe_for_delivery(
        &self,
        run: &str,
        id: &str,
        path: Option<String>,
        offset: u64,
    ) -> Option<TestProbe> {
        self.inner
            .try_reserve_specific_probe_for_delivery(run, id, path, offset)
            .map(Into::into)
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
