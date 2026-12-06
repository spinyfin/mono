//! Bound undelivered probes independently of worker activity and turn length.

use super::*;

pub(super) const PROBE_DELIVERY_TIMEOUT: Duration = Duration::from_secs(5 * 60);

impl ServerState {
    pub(super) fn watch_probe_deadline(&self, run_id: &str, probe_id: &str, deadline: tokio::time::Instant) {
        let server = self._self_weak.clone();
        let run_id = run_id.to_owned();
        let probe_id = probe_id.to_owned();
        boss_task_scope::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            let Some(server) = server.upgrade() else { return };
            loop {
                if server.expire_probe_delivery(&run_id, &probe_id).await {
                    break;
                }
                if !server.probe_lifecycle_state(&probe_id).is_some_and(awaits_receipt) {
                    return;
                }
                // A bounded interrupt/write owns its claim until it settles.
                // Never release the slot while bytes are actively being sent.
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        });
    }

    pub(super) async fn expire_probe_delivery(&self, run_id: &str, probe_id: &str) -> bool {
        self.expire_probe_delivery_inner(run_id, probe_id, false).await
    }

    /// The transport future has been cancelled before releasing its claim.
    pub(super) async fn expire_probe_after_operation(&self, run_id: &str, probe_id: &str) -> ProbeDeliveryState {
        self.expire_probe_delivery_inner(run_id, probe_id, true).await;
        self.probe_lifecycle_state(probe_id)
            .unwrap_or(ProbeDeliveryState::Undeliverable)
    }

    async fn expire_probe_delivery_inner(&self, run_id: &str, probe_id: &str, operation_ended: bool) -> bool {
        let detail = format!(
            "delivery deadline exceeded after {}s without confirmed model receipt; released the delivery slot. \
             Text already written may remain in the CLI input queue and arrive later; inspect the transcript \
             before reissuing to avoid a duplicate instruction",
            PROBE_DELIVERY_TIMEOUT.as_secs(),
        );
        let mut deferred_completion = false;
        {
            // Match the dispatch lock order. Expiry and confirmation cannot
            // both win, and a queued probe cannot be claimed after expiry.
            let mut claims = self.in_flight_probes.lock().expect("in_flight_probes mutex poisoned");
            let mut pending = self.pending_probes.lock().expect("pending_probes mutex poisoned");
            let mut records = self.probe_lifecycle.lock().expect("probe_lifecycle mutex poisoned");
            let Some(record) = records.get_mut(probe_id).filter(|record| record.run_id == run_id) else {
                return false;
            };
            if !awaits_receipt(record.state) || record.resumed == Some(ProbeResumeEvidence::Confirmed) {
                return false;
            }
            if !operation_ended
                && let Some(claim) = claims.get(run_id).filter(|claim| claim.probe_id == probe_id)
                && (claim.writing_after_interrupt
                    || record.state == ProbeDeliveryState::Queued
                    || (record.state == ProbeDeliveryState::Injected && record.submitted != Some(true)))
            {
                return false;
            }
            record.state = ProbeDeliveryState::Undeliverable;
            record.detail = Some(detail.clone());
            if let Some(queue) = pending.get_mut(run_id) {
                queue.retain(|probe| probe.probe_id != probe_id);
                if queue.is_empty() {
                    pending.remove(run_id);
                }
            }
            if claims.get(run_id).is_some_and(|claim| claim.probe_id == probe_id) {
                let previous = claims.remove(run_id).and_then(|claim| {
                    deferred_completion = claim.deferred_completion;
                    claim.previous_reply
                });
                if let Some(previous) = previous {
                    claims.insert(run_id.to_owned(), *previous);
                }
            }
        }
        self.probe_worker_signal_resolution
            .lock()
            .expect("probe_worker_signal_resolution mutex poisoned")
            .remove(probe_id);
        self.surface_undelivered_probe(run_id, probe_id, ProbeDeliveryState::Undeliverable, &detail)
            .await;
        if let Some(server) = self._self_weak.upgrade() {
            boss_task_scope::spawn(resume_probe_queue(server, run_id.to_owned(), deferred_completion));
        }
        true
    }
}

/// The retry can start another deadline, so make the async cycle explicit.
fn resume_probe_queue(
    server: Arc<ServerState>,
    run: String,
    deferred_completion: bool,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    Box::pin(async move {
        super::worker_events::dispatch_probe_now(&server, &run).await;
        if deferred_completion && !server.has_in_flight_probe(&run) && server.pending_probe_count(&run) == 0 {
            server.completion_handler.on_stop(&run).await;
        }
    })
}

fn awaits_receipt(state: ProbeDeliveryState) -> bool {
    state.is_in_progress() || state == ProbeDeliveryState::Unconfirmed
}
