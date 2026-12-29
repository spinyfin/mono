//! Test-only forwarding to the production server.

use super::TestServer;
use crate::app::probes::{InFlightProbe, PendingProbe, ProbeRecord, ProbeRequeueOutcome};
use crate::app::*;

impl TestServer {
    /// Fixture-only forwarder of the production `start_native_control_watch` operation. Shipped
    /// binaries must not call this.
    pub fn start_native_control_watch(&self, run_id: &str) {
        self.inner.start_native_control_watch(run_id)
    }

    /// Fixture-only forwarder of the production `defer_native_boundary` operation. Shipped binaries
    /// must not call this.
    pub fn defer_native_boundary(&self, incoming: &boss_engine_runtime::events_socket::IncomingHookEvent) -> bool {
        self.inner.defer_native_boundary(incoming)
    }

    /// Fixture-only forwarder of the production `retry_native_boundary` operation. Shipped binaries
    /// must not call this.
    pub async fn retry_native_boundary(&self, run: &str) {
        self.inner.retry_native_boundary(run).await
    }

    /// Fixture-only forwarder of the production `expire_probe_delivery` operation. Shipped binaries
    /// must not call this.
    pub async fn expire_probe_delivery(&self, run_id: &str, probe_id: &str) -> bool {
        self.inner.expire_probe_delivery(run_id, probe_id).await
    }

    /// Fixture-only forwarder of the production `pane_text_shows_turn_ended` operation. Shipped
    /// binaries must not call this.
    pub async fn pane_text_shows_turn_ended(&self, run_id: &str) -> bool {
        self.inner.pane_text_shows_turn_ended(run_id).await
    }

    /// Fixture-only forwarder of the production `set_probe_lifecycle_detail` operation. Shipped
    /// binaries must not call this.
    pub fn set_probe_lifecycle_detail(&self, probe_id: &str, state: ProbeDeliveryState, detail: Option<String>) {
        self.inner.set_probe_lifecycle_detail(probe_id, state, detail)
    }

    /// Fixture-only forwarder of the production `mark_probe_for_worker_signal_resolution`
    /// operation. Shipped binaries must not call this.
    pub fn mark_probe_for_worker_signal_resolution(&self, probe_id: &str, run_id: &str) {
        self.inner.mark_probe_for_worker_signal_resolution(probe_id, run_id)
    }

    /// Fixture-only forwarder of the production `worker_probe_record` operation. Shipped binaries
    /// must not call this.
    pub fn worker_probe_record(&self, probe_id: &str) -> Option<ProbeRecord> {
        self.inner.probe_record(probe_id)
    }

    /// Fixture-only forwarder of the production `has_pending_turn_boundary_probe` operation.
    /// Shipped binaries must not call this.
    pub fn has_pending_turn_boundary_probe(&self, run_id: &str) -> bool {
        self.inner.has_pending_turn_boundary_probe(run_id)
    }

    /// Fixture-only forwarder of the production `mark_in_flight_probe_awaiting_turn_start`
    /// operation. Shipped binaries must not call this.
    pub fn mark_in_flight_probe_awaiting_turn_start(&self, run_id: &str, probe_id: &str, text: &str) {
        self.inner
            .mark_in_flight_probe_awaiting_turn_start(run_id, probe_id, text)
    }

    /// Fixture-only forwarder of the production `settle_awaiting_probe` operation. Shipped binaries
    /// must not call this.
    pub fn settle_awaiting_probe(&self, run_id: &str, probe_id: &str, confirmed: bool, detail: String) -> bool {
        self.inner.settle_awaiting_probe(run_id, probe_id, confirmed, detail)
    }

    /// Fixture-only forwarder of the production `probe_awaiting_turn_start` operation. Shipped
    /// binaries must not call this.
    pub fn probe_awaiting_turn_start(&self, run_id: &str, probe_id: &str) -> bool {
        self.inner.probe_awaiting_turn_start(run_id, probe_id)
    }

    /// Fixture-only forwarder of the production `mark_in_flight_probe_interrupting` operation.
    /// Shipped binaries must not call this.
    pub fn mark_in_flight_probe_interrupting(&self, run_id: &str, probe_id: &str) {
        self.inner.mark_in_flight_probe_interrupting(run_id, probe_id)
    }

    /// Fixture-only forwarder of the production `queue_interrupting_hung_wait_probe` operation.
    /// Shipped binaries must not call this.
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

    /// Fixture-only forwarder of the production `clear_interrupt_boundary_on_prompt_submit`
    /// operation. Shipped binaries must not call this.
    pub fn clear_interrupt_boundary_on_prompt_submit(&self, run_id: &str, ingress_seq: Option<u64>) {
        self.inner
            .clear_interrupt_boundary_on_prompt_submit(run_id, ingress_seq)
    }

    /// Fixture-only forwarder of the production `begin_post_interrupt_probe_write` operation.
    /// Shipped binaries must not call this.
    pub fn begin_post_interrupt_probe_write(&self, run_id: &str, probe_id: &str) {
        self.inner.begin_post_interrupt_probe_write(run_id, probe_id)
    }

    /// Fixture-only forwarder of the production `finish_post_interrupt_probe_write` operation.
    /// Shipped binaries must not call this.
    pub fn finish_post_interrupt_probe_write(
        &self,
        run_id: &str,
        probe_id: &str,
        clear_boundary_pending: bool,
    ) -> bool {
        self.inner
            .finish_post_interrupt_probe_write(run_id, probe_id, clear_boundary_pending)
    }

    /// Fixture-only forwarder of the production `consume_pre_probe_interrupt_boundary` operation.
    /// Shipped binaries must not call this.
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

    /// Fixture-only forwarder of the production `worker_requeue_probe_front` operation. Shipped
    /// binaries must not call this.
    pub fn worker_requeue_probe_front(&self, run_id: String, probe: PendingProbe) -> ProbeRequeueOutcome {
        self.inner.requeue_probe_front(run_id, probe)
    }

    /// Fixture-only forwarder of the production `worker_pop_pending_probe` operation. Shipped
    /// binaries must not call this.
    pub fn worker_pop_pending_probe(&self, run_id: &str) -> Option<PendingProbe> {
        self.inner.pop_pending_probe(run_id)
    }

    /// Fixture-only forwarder of the production `worker_try_reserve_probe_for_delivery` operation.
    /// Shipped binaries must not call this.
    pub fn worker_try_reserve_probe_for_delivery(
        &self,
        run_id: &str,
        transcript_path: Option<String>,
        offset_bytes: u64,
    ) -> Option<PendingProbe> {
        self.inner
            .try_reserve_probe_for_delivery(run_id, transcript_path, offset_bytes)
    }

    /// Fixture-only forwarder of the production `worker_try_reserve_specific_probe_for_delivery`
    /// operation. Shipped binaries must not call this.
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

    /// Fixture-only forwarder of the production `update_in_flight_probe_snapshot` operation.
    /// Shipped binaries must not call this.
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

    /// Fixture-only forwarder of the production `has_pending_probe` operation. Shipped binaries
    /// must not call this.
    pub fn has_pending_probe(&self, run_id: &str) -> bool {
        self.inner.has_pending_probe(run_id)
    }

    /// Fixture-only forwarder of the production `drain_pending_probes` operation. Shipped binaries
    /// must not call this.
    pub fn drain_pending_probes(&self, run_id: &str, state: ProbeDeliveryState, detail: &str) -> Vec<String> {
        self.inner.drain_pending_probes(run_id, state, detail)
    }

    /// Fixture-only forwarder of the production `orphan_in_flight_probe_for_terminated_run`
    /// operation. Shipped binaries must not call this.
    pub fn orphan_in_flight_probe_for_terminated_run(&self, run_id: &str, cause: &str) -> Vec<String> {
        self.inner.orphan_in_flight_probe_for_terminated_run(run_id, cause)
    }

    /// Fixture-only forwarder of the production `take_in_flight_probe` operation. Shipped binaries
    /// must not call this.
    pub fn take_in_flight_probe(&self, run_id: &str) -> Option<InFlightProbe> {
        self.inner.take_in_flight_probe(run_id)
    }

    /// Fixture-only forwarder of the production `take_in_flight_probe_if` operation. Shipped
    /// binaries must not call this.
    pub fn take_in_flight_probe_if(
        &self,
        run_id: &str,
        probe_id: &str,
        eligible: impl FnOnce(ProbeDeliveryState) -> bool,
    ) -> Option<InFlightProbe> {
        self.inner.take_in_flight_probe_if(run_id, probe_id, eligible)
    }

    /// Fixture-only forwarder of the production `take_previous_probe_reply` operation. Shipped
    /// binaries must not call this.
    pub fn take_previous_probe_reply(&self, run_id: &str) -> Option<InFlightProbe> {
        self.inner.take_previous_probe_reply(run_id)
    }

    /// Fixture-only forwarder of the production `commit_previous_probe_reply` operation. Shipped
    /// binaries must not call this.
    pub fn commit_previous_probe_reply(&self, run_id: &str, probe_id: &str) -> bool {
        self.inner.commit_previous_probe_reply(run_id, probe_id)
    }

    /// Fixture-only forwarder of the production `finish_previous_probe_reply` operation. Shipped
    /// binaries must not call this.
    pub fn finish_previous_probe_reply(&self, run_id: &str, probe_id: &str, replied: bool) {
        self.inner.finish_previous_probe_reply(run_id, probe_id, replied)
    }
}
