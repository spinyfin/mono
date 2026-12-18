//! Probe lifecycle state transitions and post-transition side effects.

use super::*;

impl ServerState {
    /// Record `probe_id`'s current delivery stage. Call sites drive
    /// every transition explicitly (see [`ProbeDeliveryState`]) —
    /// there's no automatic advancement based on other bookkeeping,
    /// so a probe id with no entry has never been queued in this
    /// process (or the engine restarted).
    ///
    /// A transition for an id that was never queued is dropped rather than
    /// inventing a record: `run_id`/`urgent` are only knowable at queue time,
    /// and a status answer that guessed them would be worse than "unknown
    /// probe id".
    pub(in crate::app) fn set_probe_lifecycle(&self, probe_id: &str, state: ProbeDeliveryState) {
        self.set_probe_lifecycle_detail(probe_id, state, None);
    }

    /// [`Self::set_probe_lifecycle`] plus an operator-facing note explaining
    /// how the probe reached `state` — surfaced verbatim by
    /// `bossctl probe-status`. Passing `None` clears any previous note, so a
    /// probe that recovers from `Unconfirmed` doesn't keep a stale
    /// explanation.
    pub(in crate::app) fn set_probe_lifecycle_detail(
        &self,
        probe_id: &str,
        state: ProbeDeliveryState,
        detail: Option<String>,
    ) {
        let mut guard = self
            .pane
            .probe_lifecycle
            .lock()
            .expect("probe_lifecycle mutex poisoned");
        match guard.get_mut(probe_id) {
            Some(record) => {
                if record.state == ProbeDeliveryState::Undeliverable {
                    return;
                }
                record.state = state;
                record.detail = detail;
            }
            None => tracing::warn!(
                probe_id,
                state = state.as_str(),
                "probe lifecycle transition for an id that was never queued; dropping",
            ),
        }
        drop(guard);
        self.after_probe_lifecycle_change(probe_id, state);
    }

    /// What a probe reaching `state` settles beyond its own record.
    pub(in crate::app) fn after_probe_lifecycle_change(&self, probe_id: &str, state: ProbeDeliveryState) {
        if state.is_delivered() {
            self.resolve_worker_signal_attentions_if_pending(probe_id);
        } else if state.is_undeliverable() {
            // This probe will never reach `is_delivered()` now, so its
            // worker-signal tag (if any) would otherwise sit in
            // `probe_worker_signal_resolution` for the life of the engine
            // process — never resolving an attention (correctly, since the
            // probe never landed) but never freed either. Drop the tag
            // without touching any attention item.
            self.pane
                .probe_worker_signal_resolution
                .lock()
                .expect("probe_worker_signal_resolution mutex poisoned")
                .remove(probe_id);
        }
        if let Some(record) = self.probe_record(probe_id) {
            if matches!(record.origin, ProbeOrigin::WaitResume(_)) && state.is_undeliverable() {
                self.settle_unwritten_wait_resume(
                    probe_id,
                    record
                        .detail
                        .as_deref()
                        .unwrap_or("unwritten wake could not be delivered"),
                );
            }
            if matches!(record.origin, ProbeOrigin::HungWait) && state != ProbeDeliveryState::Queued {
                self.emit_hung_wait_probe_lifecycle(probe_id, &record);
            }
            if matches!(record.origin, ProbeOrigin::ProjectPlanReview)
                && record.is_project_plan_delivery_failure()
                && self
                    .feature_flags
                    .is_enabled(boss_feature_flags::PROJECT_PLAN_REVIEW_DELIVERY_FLAG)
                && let Some(server) = self._self_weak.upgrade()
            {
                let run_id = record.run_id.clone();
                let failed_probe_id = probe_id.to_owned();
                let detail = record.detail.clone();
                boss_task_scope::spawn(async move {
                    crate::app::gatekeeper::handle_undelivered_project_plan_review_probe(
                        server,
                        run_id,
                        failed_probe_id,
                        state,
                        detail,
                    )
                    .await;
                });
            }
        }
    }

    fn emit_hung_wait_probe_lifecycle(&self, probe_id: &str, record: &ProbeRecord) {
        use boss_dispatch_events::{DispatchEvent, Outcome, Stage};
        let displaced = record.displaced_by_probe.is_some();
        let outcome = if record.state.is_delivered()
            || record.state.is_in_progress()
            || (record.state == ProbeDeliveryState::Orphaned && displaced)
        {
            Outcome::Ok
        } else if record
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("suppressed"))
        {
            Outcome::Skipped
        } else {
            Outcome::Error
        };
        let reason = format!(
            "lifecycle: {}; {}",
            record.state.as_str(),
            record.detail.as_deref().unwrap_or("hung-wait probe transition"),
        );
        let mut event = DispatchEvent::new(Stage::ExecutionLivenessReconcile, outcome, &record.run_id);
        if let Ok(execution) = self.work_db.get_execution(&record.run_id) {
            event = event.with_work_item(&execution.work_item_id);
        }
        self.dispatch_events.emit_sync(event.with_details(serde_json::json!({
            "action": "hung_wait_probe",
            "probe_id": probe_id,
            "probe_state": record.state.as_str(),
            "displaced": displaced,
            "detail": record.detail,
            "reason": reason,
        })));
    }

    /// Tag `probe_id` (targeting `run_id`) so that once its lifecycle first
    /// reaches [`ProbeDeliveryState::is_delivered`], the run's open
    /// `worker_signal` attention items are resolved.
    ///
    /// Called from [`Self::queue_probe_resolving_worker_signal`] — the entry
    /// point `handle_probe_run` uses for every human/coordinator-issued
    /// probe — under the same critical section that queues the probe, so
    /// the tag exists before the probe is visible to any dispatcher.
    /// Acceptance alone is not the ack gesture, delivery is — see the field
    /// doc on [`ServerState::probe_worker_signal_resolution`] for the
    /// asymmetry this closes.
    pub(in crate::app) fn mark_probe_for_worker_signal_resolution(&self, probe_id: &str, run_id: &str) {
        self.pane
            .probe_worker_signal_resolution
            .lock()
            .expect("probe_worker_signal_resolution mutex poisoned")
            .insert(probe_id.to_owned(), run_id.to_owned());
    }

    /// Resolve the run's open `worker_signal` attention items if `probe_id`
    /// was tagged by [`Self::mark_probe_for_worker_signal_resolution`] and
    /// has not already resolved them. Idempotent: the tag is removed on the
    /// first delivered transition, so a later `Replied` (or a duplicate
    /// `Consumed`/`Buffered` write) is a no-op here.
    fn resolve_worker_signal_attentions_if_pending(&self, probe_id: &str) {
        let run_id = self
            .pane
            .probe_worker_signal_resolution
            .lock()
            .expect("probe_worker_signal_resolution mutex poisoned")
            .remove(probe_id);
        let Some(run_id) = run_id else {
            return;
        };
        match self.work_db.resolve_worker_signal_attentions_for_execution(&run_id) {
            Ok(0) => {}
            Ok(resolved) => {
                tracing::info!(
                    run_id,
                    probe_id,
                    resolved,
                    "probe delivered: resolved unresolved worker-escalation/blocker attention \
                     item(s) now that the acknowledgement actually reached the worker",
                );
            }
            Err(err) => {
                tracing::warn!(
                    run_id,
                    probe_id,
                    ?err,
                    "probe delivered: failed to resolve worker-escalation attention items",
                );
            }
        }
    }

    /// Full record for `probe_id`, if this engine process queued it.
    /// Answers `FrontendRequest::ProbeStatus`.
    pub(in crate::app) fn probe_record(&self, probe_id: &str) -> Option<ProbeRecord> {
        self.pane
            .probe_lifecycle
            .lock()
            .expect("probe_lifecycle mutex poisoned")
            .get(probe_id)
            .cloned()
    }

    /// Query the current lifecycle stage for `probe_id`, if any is
    /// tracked. Used by `dispatch_probe_reply_on_stop` to skip reply
    /// extraction for a probe the engine never actually dispatched,
    /// and by tests to assert the corrected no-auto-redelivery
    /// behavior without depending on internal queue contents.
    pub(in crate::app) fn probe_lifecycle_state(&self, probe_id: &str) -> Option<ProbeDeliveryState> {
        self.pane
            .probe_lifecycle
            .lock()
            .expect("probe_lifecycle mutex poisoned")
            .get(probe_id)
            .map(|record| record.state)
    }
}

impl ProbeRecord {
    pub(in crate::app) fn is_project_plan_delivery_failure(&self) -> bool {
        !self.settled_by_pane_release
            && self.displaced_by_probe.is_none()
            && self.resumed != Some(ProbeResumeEvidence::Confirmed)
            && (matches!(
                self.state,
                ProbeDeliveryState::Undeliverable | ProbeDeliveryState::Abandoned
            ) || (self.state == ProbeDeliveryState::Unconfirmed && self.settled_unconfirmed))
    }
}
