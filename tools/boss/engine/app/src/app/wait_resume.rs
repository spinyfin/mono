//! Adapt durable wait expiry to the existing ordered, non-interrupting probe transport.
use super::probes::{ProbeOrigin, QueueOptions};
use super::*;
use boss_engine_live_worker_state::WaitResumeToken;
use boss_work_db::DurableWaitState;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WaitResumeRequest {
    pub wait_id: String,
    pub probe_id: String,
    pub idle: WaitResumeToken,
}

#[derive(Debug, thiserror::Error)]
#[error("wait fallback preflight refused before any write")]
pub(super) struct WaitResumePreflight;

struct PreparedWaitResume {
    wait_id: String,
    probe_id: String,
    is_retry: bool,
}

struct WaitResumeDispatchGuard {
    server: Arc<ServerState>,
    run_id: String,
}

impl Drop for WaitResumeDispatchGuard {
    fn drop(&mut self) {
        self.server
            .background
            .wait_resume_dispatching
            .lock()
            .expect("wait_resume_dispatching mutex poisoned")
            .remove(&self.run_id);
    }
}

impl ServerState {
    fn allocate_wait_resume_probe_id(&self) -> String {
        format!(
            "probe-{}-{}",
            self.boot_id,
            self.background.next_probe_id.fetch_add(1, Ordering::Relaxed)
        )
    }

    fn try_claim_wait_resume_dispatch(self: &Arc<Self>, run_id: &str) -> Option<WaitResumeDispatchGuard> {
        let mut guard = self
            .background
            .wait_resume_dispatching
            .lock()
            .expect("wait_resume_dispatching mutex poisoned");
        if !guard.insert(run_id.to_owned()) {
            return None;
        }
        Some(WaitResumeDispatchGuard {
            server: Arc::clone(self),
            run_id: run_id.to_owned(),
        })
    }

    /// Acquire eligibility and durable ownership for expired waits on the
    /// shared liveness sweep, scheduling transport delivery asynchronously per
    /// run so one stalled transport never blocks later workers or sweeps.
    pub(super) async fn resume_expired_waits(self: &Arc<Self>, now: i64) {
        for state in self.live_worker_states.snapshot() {
            let run_id = state.run_id;
            match self.prepare_expired_wait_resume(&run_id, now).await {
                Ok(Some(prepared)) => {
                    let Some(dispatch_guard) = self.try_claim_wait_resume_dispatch(&run_id) else {
                        tracing::debug!(
                            run_id,
                            wait_id = %prepared.wait_id,
                            probe_id = %prepared.probe_id,
                            "declared wait resume: async delivery already scheduled for run"
                        );
                        continue;
                    };
                    let server = Arc::clone(self);
                    boss_task_scope::spawn(async move {
                        let _dispatch_guard = dispatch_guard;
                        let outcome = super::worker_events::dispatch_probe_now(&server, &run_id).await;
                        tracing::info!(
                            run_id,
                            wait_id = %prepared.wait_id,
                            probe_id = %prepared.probe_id,
                            is_retry = prepared.is_retry,
                            ?outcome,
                            "declared wait resume: async delivery attempt"
                        );
                    });
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(run_id, %error, "declared wait resume: recheck failed; retry on next observation");
                }
            }
        }
    }

    pub(super) async fn resume_expired_wait(
        self: &Arc<Self>,
        run_id: &str,
        now: i64,
    ) -> Option<super::probes::ProbeDispatchOutcome> {
        match self.prepare_expired_wait_resume(run_id, now).await {
            Ok(Some(prepared)) => {
                let outcome = super::worker_events::dispatch_probe_now(self, run_id).await;
                tracing::info!(
                    run_id,
                    wait_id = %prepared.wait_id,
                    probe_id = %prepared.probe_id,
                    is_retry = prepared.is_retry,
                    ?outcome,
                    "declared wait resume: delivery attempt"
                );
                Some(outcome)
            }
            Ok(None) => None,
            Err(error) => {
                tracing::warn!(run_id, %error, "declared wait resume: recheck failed; retry on next observation");
                None
            }
        }
    }

    async fn prepare_expired_wait_resume(
        self: &Arc<Self>,
        run_id: &str,
        now: i64,
    ) -> anyhow::Result<Option<PreparedWaitResume>> {
        let lock = self.wait_registry.submit_lock(run_id);
        let _guard = lock.lock().await;
        let Some(wait) = self.work_db.latest_declared_wait(run_id)? else {
            return Ok(None);
        };
        if !self.feature_flags.is_enabled("declared_wait_resume") {
            self.drain_pending_probes_matching(
                run_id,
                ProbeDeliveryState::Dropped,
                "wait resume kill switch disabled",
                |p| matches!(p.origin, ProbeOrigin::WaitResume(_)),
            );
            return Ok(None);
        }
        if wait.proposal_id.is_none() {
            return Ok(None);
        }
        if self
            .work_db
            .wait_resume_record(&wait.id)?
            .is_some_and(|record| record.state == "resumed")
        {
            self.drain_pending_probes_matching(
                run_id,
                ProbeDeliveryState::Dropped,
                "worker already resumed after expiry",
                |p| matches!(p.origin, ProbeOrigin::WaitResume(_)),
            );
            return Ok(None);
        }
        self.wait_registry.restore_if_missing(&wait)?;
        let idle = self.live_worker_states.wait_resume_token(run_id);
        self.drain_pending_probes_matching(run_id, ProbeDeliveryState::Dropped, "wait renewed or worker activity changed before delivery", |p| {
            matches!(&p.origin, ProbeOrigin::WaitResume(request) if request.wait_id != wait.id || idle.as_ref() != Some(&request.idle))
        });
        if !matches!(wait.state, DurableWaitState::Active | DurableWaitState::Expired) || wait.expires_at > now {
            return Ok(None);
        }
        self.work_db.record_wait_expired_by_id(&wait.id, now)?;
        if let Some(reason) = self.completion_handler.wait_resume_suppression(run_id)? {
            tracing::info!(run_id, wait_id = %wait.id, %reason, "declared wait resume: skipped");
            return Ok(None);
        }
        let Some(idle) = idle else {
            let observations: Vec<_> = self
                .live_worker_states
                .snapshot()
                .into_iter()
                .filter(|state| state.run_id == run_id)
                .map(|state| {
                    (
                        state.slot_id,
                        state.activity,
                        state.held,
                        self.live_worker_states.semantic_progress_for_slot(state.slot_id),
                    )
                })
                .collect();
            tracing::info!(run_id, wait_id = %wait.id, ?observations,
                "declared wait resume: skipped; no eligible idle boundary");
            return Ok(None);
        };
        if let Some(record) = self.work_db.wait_resume_record(&wait.id)? {
            if record.state == "resumed" {
                return Ok(None);
            }
            if let Some(probe_id) = record.probe_id.as_deref()
                && let Some(probe) = self.probe_record(probe_id)
                && probe.state == ProbeDeliveryState::Queued
                && probe.run_id == run_id
                && matches!(
                    &probe.origin,
                    ProbeOrigin::WaitResume(request)
                        if request.wait_id == wait.id && request.probe_id == probe_id
                )
            {
                return Ok(Some(PreparedWaitResume {
                    wait_id: wait.id,
                    probe_id: probe_id.to_owned(),
                    is_retry: true,
                }));
            }
            if !matches!(record.state.as_str(), "queued" | "failed") {
                tracing::debug!(run_id, wait_id = %wait.id, probe_id = ?record.probe_id, state = %record.state, detail = %record.detail,
                    "declared wait resume: awaiting observed resumption; no duplicate delivery");
                return Ok(None);
            }
        }
        if self.has_pending_probe(run_id) || self.has_in_flight_probe(run_id) {
            tracing::info!(run_id, wait_id = %wait.id, "declared wait resume: skipped; another probe owns delivery");
            return Ok(None);
        }
        let probe_id = self.allocate_wait_resume_probe_id();
        if !self.work_db.queue_wait_resume(&wait.id, &probe_id, now)? {
            return Ok(None);
        }
        let text = format!(
            "This worker is idle and its declared wait has expired: {}. Check the pending command or CI result with your driver's native tools, observe the actual result, and continue the task.",
            wait.reason
        );
        self.queue_probe_inner(
            run_id.to_owned(),
            text,
            false,
            false,
            QueueOptions {
                origin: ProbeOrigin::WaitResume(WaitResumeRequest {
                    wait_id: wait.id.clone(),
                    probe_id: probe_id.clone(),
                    idle,
                }),
                interrupt: false,
                requires_turn_boundary: true,
            },
        );
        tracing::info!(run_id, wait_id = %wait.id, generation = wait.generation, expires_at = wait.expires_at, observed_at = now, %probe_id,
            "declared wait resume: queued at eligible idle observation");
        Ok(Some(PreparedWaitResume {
            wait_id: wait.id,
            probe_id,
            is_retry: false,
        }))
    }

    /// Used at reservation and again after async transport preparation, just
    /// before writing. A human prompt can change the token during preparation.
    pub(super) fn wait_resume_deliverable(&self, run_id: &str, request: &WaitResumeRequest, now: i64) -> bool {
        let eligible = || -> anyhow::Result<bool> {
            if self.completion_handler.wait_resume_suppression(run_id)?.is_some()
                || self.live_worker_states.wait_resume_token(run_id).as_ref() != Some(&request.idle)
            {
                return Ok(false);
            }
            let Some(wait) = self.work_db.latest_declared_wait(run_id)? else {
                return Ok(false);
            };
            Ok(wait.id == request.wait_id
                && wait.expires_at <= now
                && matches!(wait.state, DurableWaitState::Active | DurableWaitState::Expired)
                && self
                    .work_db
                    .wait_resume_record(&wait.id)?
                    .is_some_and(|r| r.probe_id.as_deref() == Some(&request.probe_id) && r.state == "queued"))
        };
        match eligible() {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!(run_id, wait_id = %request.wait_id, %error, "declared wait resume: delivery eligibility read failed");
                false
            }
        }
    }

    pub(super) fn wait_resume_origin_deliverable(&self, run_id: &str, origin: &ProbeOrigin) -> bool {
        match origin {
            ProbeOrigin::WaitResume(request) => {
                self.wait_resume_deliverable(run_id, request, boss_engine_utils::epoch_time::now_epoch_secs())
            }
            _ => true,
        }
    }

    /// The transport invokes this after all async preparation. Persist before
    /// the write; a crash in this window is ambiguous and must not resend text.
    pub(super) fn prepare_wait_resume_write(&self, run_id: &str, probe_id: &str) -> anyhow::Result<()> {
        let Some(record) = self.probe_record(probe_id) else {
            return Ok(());
        };
        if let ProbeOrigin::WaitResume(request) = record.origin {
            let now = boss_engine_utils::epoch_time::now_epoch_secs();
            anyhow::ensure!(
                self.wait_resume_deliverable(run_id, &request, now),
                "wait resume no longer eligible; no pane text written"
            );
            anyhow::ensure!(
                self.work_db.record_wait_resume_delivery(
                    &request.wait_id,
                    &request.probe_id,
                    "writing",
                    now,
                    "pane write starting; awaiting submission and turn evidence"
                )?,
                "wait resume lost delivery ownership"
            );
        }
        Ok(())
    }

    pub(super) fn release_wait_resume_preflight(&self, run_id: &str, probe: super::probes::PendingProbe, detail: &str) {
        let probe_id = probe.probe_id.clone();
        self.set_probe_lifecycle_detail(&probe_id, ProbeDeliveryState::Queued, Some(detail.to_owned()));
        self.release_probe_reservation(run_id, probe);
        self.drop_pending_probe(run_id, &probe_id, detail);
    }

    pub(super) fn record_wait_resume_probe(&self, probe_id: &str, state: &str, detail: &str) {
        if let Some(record) = self.probe_record(probe_id)
            && let ProbeOrigin::WaitResume(request) = record.origin
        {
            let result = self.work_db.record_wait_resume_delivery(
                &request.wait_id,
                probe_id,
                state,
                boss_engine_utils::epoch_time::now_epoch_secs(),
                detail,
            );
            tracing::info!(run_id = %record.run_id, wait_id = %request.wait_id, probe_id, state, detail, ?result, "declared wait resume: delivery evidence");
        }
    }

    /// A failed preflight proves no bytes were sent. A transport failure after
    /// starting a write is ambiguous; preserve that evidence rather than resend.
    pub(super) fn wait_resume_write_uncertain(&self, probe_id: &str) -> bool {
        let Some(record) = self.probe_record(probe_id) else {
            return false;
        };
        let ProbeOrigin::WaitResume(request) = record.origin else {
            return false;
        };
        !self
            .work_db
            .wait_resume_record(&request.wait_id)
            .is_ok_and(|record| record.is_some_and(|record| record.state == "queued"))
    }

    pub(super) fn settle_uncertain_wait_resume_probe(&self, run_id: &str, probe_id: &str, detail: String) {
        self.take_in_flight_probe_if(run_id, probe_id, |_| true);
        self.set_probe_lifecycle_detail(probe_id, ProbeDeliveryState::Unconfirmed, Some(detail));
    }

    pub(super) fn settle_unwritten_wait_resume(&self, probe_id: &str, detail: &str) {
        if !self.wait_resume_write_uncertain(probe_id) {
            self.record_wait_resume_probe(probe_id, "failed", detail);
        }
    }
}
