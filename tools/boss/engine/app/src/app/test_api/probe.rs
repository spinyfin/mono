//! Test-only forwarding to the production server.

use super::TestServer;
use crate::app::probes::{InFlightProbe, PendingProbe, ProbeRecord, ProbeRequeueOutcome};
use crate::app::*;

impl TestServer {
    pub fn start_native_control_watch(&self, run_id: &str) {
        self.inner.start_native_control_watch(run_id)
    }

    pub fn defer_native_boundary(&self, incoming: &boss_engine_runtime::events_socket::IncomingHookEvent) -> bool {
        self.inner.defer_native_boundary(incoming)
    }

    pub async fn retry_native_boundary(&self, run: &str) {
        self.inner.retry_native_boundary(run).await
    }

    pub async fn expire_probe_delivery(&self, run_id: &str, probe_id: &str) -> bool {
        self.inner.expire_probe_delivery(run_id, probe_id).await
    }

    pub async fn pane_text_shows_turn_ended(&self, run_id: &str) -> bool {
        self.inner.pane_text_shows_turn_ended(run_id).await
    }

    pub fn set_probe_lifecycle_detail(&self, probe_id: &str, state: ProbeDeliveryState, detail: Option<String>) {
        self.inner.set_probe_lifecycle_detail(probe_id, state, detail)
    }

    pub fn mark_probe_for_worker_signal_resolution(&self, probe_id: &str, run_id: &str) {
        self.inner.mark_probe_for_worker_signal_resolution(probe_id, run_id)
    }

    pub fn worker_probe_record(&self, probe_id: &str) -> Option<ProbeRecord> {
        self.inner.probe_record(probe_id)
    }

    pub fn has_pending_turn_boundary_probe(&self, run_id: &str) -> bool {
        self.inner.has_pending_turn_boundary_probe(run_id)
    }

    pub fn mark_in_flight_probe_awaiting_turn_start(&self, run_id: &str, probe_id: &str, text: &str) {
        self.inner
            .mark_in_flight_probe_awaiting_turn_start(run_id, probe_id, text)
    }

    pub fn settle_awaiting_probe(&self, run_id: &str, probe_id: &str, confirmed: bool, detail: String) -> bool {
        self.inner.settle_awaiting_probe(run_id, probe_id, confirmed, detail)
    }

    pub fn probe_awaiting_turn_start(&self, run_id: &str, probe_id: &str) -> bool {
        self.inner.probe_awaiting_turn_start(run_id, probe_id)
    }

    pub fn mark_in_flight_probe_interrupting(&self, run_id: &str, probe_id: &str) {
        self.inner.mark_in_flight_probe_interrupting(run_id, probe_id)
    }

    pub fn queue_interrupting_hung_wait_probe(&self, run_id: &str, text: &str) -> String {
        self.inner.queue_probe_inner(
            run_id.to_owned(),
            text.to_owned(),
            false,
            false,
            crate::app::probes::QueueOptions {
                origin: crate::app::probes::ProbeOrigin::HungWait,
                interrupt: true,
                requires_turn_boundary: false,
            },
        )
    }

    pub fn clear_interrupt_boundary_on_prompt_submit(&self, run_id: &str, ingress_seq: Option<u64>) {
        self.inner
            .clear_interrupt_boundary_on_prompt_submit(run_id, ingress_seq)
    }

    pub fn begin_post_interrupt_probe_write(&self, run_id: &str, probe_id: &str) {
        self.inner.begin_post_interrupt_probe_write(run_id, probe_id)
    }

    pub fn finish_post_interrupt_probe_write(
        &self,
        run_id: &str,
        probe_id: &str,
        clear_boundary_pending: bool,
    ) -> bool {
        self.inner
            .finish_post_interrupt_probe_write(run_id, probe_id, clear_boundary_pending)
    }

    pub fn consume_pre_probe_interrupt_boundary(
        &self,
        run_id: &str,
        fanout_seq: u64,
        stale_boundary: bool,
        boundary_ingress_seq: Option<u64>,
    ) -> bool {
        self.inner
            .consume_pre_probe_interrupt_boundary(run_id, fanout_seq, stale_boundary, boundary_ingress_seq)
    }

    pub fn worker_requeue_probe_front(&self, run_id: String, probe: PendingProbe) -> ProbeRequeueOutcome {
        self.inner.requeue_probe_front(run_id, probe)
    }

    pub fn worker_pop_pending_probe(&self, run_id: &str) -> Option<PendingProbe> {
        self.inner.pop_pending_probe(run_id)
    }

    pub fn worker_try_reserve_probe_for_delivery(
        &self,
        run_id: &str,
        transcript_path: Option<String>,
        offset_bytes: u64,
    ) -> Option<PendingProbe> {
        self.inner
            .try_reserve_probe_for_delivery(run_id, transcript_path, offset_bytes)
    }

    pub fn worker_try_reserve_specific_probe_for_delivery(
        &self,
        run_id: &str,
        probe_id: &str,
        transcript_path: Option<String>,
        offset_bytes: u64,
    ) -> Option<PendingProbe> {
        self.inner
            .try_reserve_specific_probe_for_delivery(run_id, probe_id, transcript_path, offset_bytes)
    }

    pub fn update_in_flight_probe_snapshot(
        &self,
        run_id: &str,
        probe_id: &str,
        transcript_path: Option<String>,
        offset_bytes: u64,
    ) {
        self.inner
            .update_in_flight_probe_snapshot(run_id, probe_id, transcript_path, offset_bytes)
    }

    pub fn has_pending_probe(&self, run_id: &str) -> bool {
        self.inner.has_pending_probe(run_id)
    }

    pub fn drain_pending_probes(&self, run_id: &str, state: ProbeDeliveryState, detail: &str) -> Vec<String> {
        self.inner.drain_pending_probes(run_id, state, detail)
    }

    pub fn orphan_in_flight_probe_for_terminated_run(&self, run_id: &str, cause: &str) -> Vec<String> {
        self.inner.orphan_in_flight_probe_for_terminated_run(run_id, cause)
    }

    pub fn take_in_flight_probe(&self, run_id: &str) -> Option<InFlightProbe> {
        self.inner.take_in_flight_probe(run_id)
    }

    pub fn take_in_flight_probe_if(
        &self,
        run_id: &str,
        probe_id: &str,
        eligible: impl FnOnce(ProbeDeliveryState) -> bool,
    ) -> Option<InFlightProbe> {
        self.inner.take_in_flight_probe_if(run_id, probe_id, eligible)
    }

    pub fn take_previous_probe_reply(&self, run_id: &str) -> Option<InFlightProbe> {
        self.inner.take_previous_probe_reply(run_id)
    }

    pub fn commit_previous_probe_reply(&self, run_id: &str, probe_id: &str) -> bool {
        self.inner.commit_previous_probe_reply(run_id, probe_id)
    }

    pub fn finish_previous_probe_reply(&self, run_id: &str, probe_id: &str, replied: bool) {
        self.inner.finish_previous_probe_reply(run_id, probe_id, replied)
    }
}
