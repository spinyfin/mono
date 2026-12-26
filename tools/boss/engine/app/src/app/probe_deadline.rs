//! Bound undelivered probes independently of worker activity and turn length.

use super::*;

pub(super) const PROBE_DELIVERY_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Queue wait budget for non-interrupting probes (task-update notices,
/// `--no-interrupt` sends, and boundary-only nudges) so a long autonomous turn
/// does not expire them before their first turn boundary while still keeping a
/// bounded terminal state.
pub(super) const NON_INTERRUPTING_QUEUE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Hard upper bound on a probe's lifetime from acceptance, even when queued
/// behind earlier stuck deliveries.
pub(super) const PROBE_MAX_DELIVERY_LIFETIME: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExpireStep {
    Expired,
    Done,
    WaitUntil(tokio::time::Instant),
    RetryLater,
}

impl ServerState {
    pub(super) fn watch_probe_deadline(&self, run_id: &str, probe_id: &str, mut deadline: tokio::time::Instant) {
        let server = self._self_weak.clone();
        let run_id = run_id.to_owned();
        let probe_id = probe_id.to_owned();
        boss_task_scope::spawn(async move {
            loop {
                tokio::time::sleep_until(deadline).await;
                let Some(server) = server.upgrade() else { return };
                match server.expire_probe_delivery_inner(&run_id, &probe_id, false).await {
                    ExpireStep::Expired | ExpireStep::Done => return,
                    ExpireStep::WaitUntil(next) => deadline = next,
                    ExpireStep::RetryLater => {
                        // A bounded interrupt/write owns its claim until it settles.
                        // Never release the slot while bytes are actively being sent.
                        deadline = tokio::time::Instant::now() + Duration::from_millis(150);
                    }
                }
            }
        });
    }

    pub(super) fn extend_probe_deadline(&self, probe_id: &str, deadline: tokio::time::Instant) {
        if let Some(record) = self
            .pane
            .probe_lifecycle
            .lock()
            .expect("probe_lifecycle mutex poisoned")
            .get_mut(probe_id)
            && record.deadline.is_none_or(|current| deadline > current)
        {
            record.deadline = Some(deadline);
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) async fn expire_probe_delivery(&self, run_id: &str, probe_id: &str) -> bool {
        matches!(
            self.expire_probe_delivery_inner(run_id, probe_id, false).await,
            ExpireStep::Expired
        )
    }

    /// The transport future has been cancelled before releasing its claim.
    pub(super) async fn expire_probe_after_operation(&self, run_id: &str, probe_id: &str) -> ProbeDeliveryState {
        self.expire_probe_delivery_inner(run_id, probe_id, true).await;
        self.probe_lifecycle_state(probe_id)
            .unwrap_or(ProbeDeliveryState::Undeliverable)
    }

    /// Restart the idle delivery budget for still-queued project-plan review
    /// probes on `run_id`. Called at a turn boundary so a decision that sat
    /// through a long Working turn is not expired the moment the worker goes
    /// idle, while a genuine failure to deliver to an idle worker still hits
    /// [`NON_INTERRUPTING_QUEUE_TIMEOUT`].
    pub(super) fn restart_queued_project_plan_review_probe_deadlines(&self, run_id: &str) {
        if !self
            .feature_flags
            .is_enabled(boss_feature_flags::DEFER_PROJECT_PLAN_REVIEW_PROBE_EXPIRY_FLAG)
        {
            return;
        }
        let now = tokio::time::Instant::now();
        let budget = NON_INTERRUPTING_QUEUE_TIMEOUT;
        let deadline = now + budget;
        let max_deadline = now + PROBE_MAX_DELIVERY_LIFETIME;
        let mut ids = Vec::new();
        {
            let mut pending = self.pane.pending_probes.lock().expect("pending_probes mutex poisoned");
            let mut records = self
                .pane
                .probe_lifecycle
                .lock()
                .expect("probe_lifecycle mutex poisoned");
            let Some(queue) = pending.get_mut(run_id) else {
                return;
            };
            for probe in queue.iter_mut() {
                if !matches!(probe.origin, super::probes::ProbeOrigin::ProjectPlanReview) {
                    continue;
                }
                let Some(record) = records.get_mut(&probe.probe_id) else {
                    continue;
                };
                if record.state != ProbeDeliveryState::Queued {
                    continue;
                }
                probe.deadline = deadline;
                record.deadline = Some(deadline);
                record.max_deadline = Some(max_deadline);
                record.deadline_budget = Some(budget);
                ids.push(probe.probe_id.clone());
            }
        }
        for id in ids {
            self.watch_probe_deadline(run_id, &id, deadline);
        }
    }

    fn should_defer_project_plan_review_expiry(&self, run_id: &str, probe_id: &str) -> bool {
        if !self
            .feature_flags
            .is_enabled(boss_feature_flags::DEFER_PROJECT_PLAN_REVIEW_PROBE_EXPIRY_FLAG)
        {
            return false;
        }
        let is_queued_plan_review = {
            let records = self
                .pane
                .probe_lifecycle
                .lock()
                .expect("probe_lifecycle mutex poisoned");
            records.get(probe_id).is_some_and(|record| {
                record.run_id == run_id
                    && record.state == ProbeDeliveryState::Queued
                    && matches!(record.origin, super::probes::ProbeOrigin::ProjectPlanReview)
            })
        };
        is_queued_plan_review
            && self.live_worker_states.activity_for_run(run_id) == Some(boss_protocol::WorkerActivity::Working)
    }

    async fn expire_probe_delivery_inner(&self, run_id: &str, probe_id: &str, operation_ended: bool) -> ExpireStep {
        if !operation_ended && self.should_defer_project_plan_review_expiry(run_id, probe_id) {
            return ExpireStep::WaitUntil(tokio::time::Instant::now() + Duration::from_secs(1));
        }
        let detail;
        let mut deferred_completion = false;
        {
            // Match the dispatch lock order. Expiry and confirmation cannot
            // both win, and a queued probe cannot be claimed after expiry.
            let mut claims = self
                .pane
                .in_flight_probes
                .lock()
                .expect("in_flight_probes mutex poisoned");
            let mut pending = self.pane.pending_probes.lock().expect("pending_probes mutex poisoned");
            let mut records = self
                .pane
                .probe_lifecycle
                .lock()
                .expect("probe_lifecycle mutex poisoned");
            let Some(record) = records.get_mut(probe_id).filter(|record| record.run_id == run_id) else {
                return ExpireStep::Done;
            };
            if !awaits_receipt(record) || record.resumed == Some(ProbeResumeEvidence::Confirmed) {
                return ExpireStep::Done;
            }
            if !operation_ended {
                let now = tokio::time::Instant::now();
                if let Some(deadline) = record.deadline
                    && now < deadline
                {
                    return ExpireStep::WaitUntil(deadline);
                }
                if record.state == ProbeDeliveryState::Queued
                    && claims.get(run_id).is_some_and(|claim| claim.probe_id != probe_id)
                    && let Some(max_deadline) = record.max_deadline
                    && now < max_deadline
                {
                    return ExpireStep::WaitUntil((now + Duration::from_secs(1)).min(max_deadline));
                }
                if let Some(claim) = claims.get(run_id).filter(|claim| claim.probe_id == probe_id)
                    && (claim.writing_after_interrupt
                        || record.state == ProbeDeliveryState::Queued
                        || (record.state == ProbeDeliveryState::Injected && record.submitted != Some(true)))
                {
                    return ExpireStep::RetryLater;
                }
            }
            let timeout_secs = record.deadline_budget.unwrap_or(PROBE_DELIVERY_TIMEOUT).as_secs();
            detail = format!(
                "delivery deadline exceeded after {timeout_secs}s without confirmed model receipt; released the delivery slot. \
                 Text already written may remain in the CLI input queue and arrive later; inspect the transcript \
                 before reissuing to avoid a duplicate instruction",
            );
            record.state = ProbeDeliveryState::Undeliverable;
            record.detail = Some(detail.clone());
            if let Some(queue) = pending.get_mut(run_id) {
                queue.retain(|probe| probe.probe_id != probe_id);
                if queue.is_empty() {
                    pending.remove(run_id);
                }
            }
            if let Some(taken) = super::probes::unlink_probe_from_claim_chain(&mut claims, &records, run_id, probe_id) {
                deferred_completion = taken.deferred_completion && !claims.contains_key(run_id);
            }
        }
        self.pane
            .probe_worker_signal_resolution
            .lock()
            .expect("probe_worker_signal_resolution mutex poisoned")
            .remove(probe_id);
        self.after_probe_lifecycle_change(probe_id, ProbeDeliveryState::Undeliverable);
        self.surface_undelivered_probe(run_id, probe_id, ProbeDeliveryState::Undeliverable, &detail)
            .await;
        if let Some(server) = self._self_weak.upgrade() {
            boss_task_scope::spawn(resume_probe_queue(server, run_id.to_owned(), deferred_completion));
        }
        ExpireStep::Expired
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

/// Expiring a probe that was already settled would overwrite its explanation
/// and surface it a second time.
fn awaits_receipt(record: &super::probes::ProbeRecord) -> bool {
    record.state.is_in_progress() || (record.state == ProbeDeliveryState::Unconfirmed && !record.settled_unconfirmed)
}
