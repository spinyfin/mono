//! A hung warning asks for an explicit wait without interrupting a live tool.

use super::probes::{ProbeOrigin, QueueOptions};
use super::*;
use boss_dispatch_events::{DispatchEvent, Outcome, Stage};
use boss_engine_runtime::stale_worker_sweep::{
    StaleWorkerReaper, WedgedWorkerRecoveryDeps, WedgedWorkerRecoveryReport, recover_wedged_worker,
};
use boss_engine_storage_values::attention_kinds::HUNG_WORKER_ATTENTION_KIND;

/// Wait before asking again after recovery was withheld from a worker with an
/// open tool call: its pane may only take input once that call ends.
const HUNG_PROBE_WITHHELD_RETRY_SECS: i64 = 60 * 60;

pub(super) const MAX_HUNG_PROBE_FAILURES: u32 = 3;
const HUNG_PROBE_RETRY_BASE_SECS: i64 = 30;

fn hung_probe_retry_backoff_secs(failed_attempts: u32) -> i64 {
    HUNG_PROBE_RETRY_BASE_SECS.saturating_mul(1_i64 << failed_attempts.saturating_sub(1).min(4))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ProbeAttempt {
    Idle,
    Starting,
    Active(String),
    Delivered(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum EscalationState {
    #[default]
    None,
    InFlight,
    Succeeded,
}

#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub(super) struct HungProbeEpisodeState {
    hung_since: String,
    #[builder(default = ProbeAttempt::Idle)]
    attempt: ProbeAttempt,
    #[builder(default)]
    failed_attempts: u32,
    #[builder(default)]
    failure_reasons: Vec<String>,
    next_retry_at_epoch: Option<i64>,
    #[builder(default)]
    escalation: EscalationState,
    logged_suppression_for_probe: Option<String>,
}

impl HungProbeEpisodeState {
    fn new(hung_since: String) -> Self {
        Self::builder().hung_since(hung_since).build()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct HungProbeEscalation {
    pub(super) run_id: String,
    pub(super) work_item_id: String,
    pub(super) episode_since: String,
    pub(super) failed_attempts: u32,
    pub(super) failure_reasons: Vec<String>,
}

pub(super) struct HungProbePlan {
    pub(super) to_probe: Vec<(String, String, String)>,
    pub(super) to_escalate: Vec<HungProbeEscalation>,
}

fn is_delivered_for_episode(record: &super::probes::ProbeRecord) -> bool {
    record.state.is_delivered()
        || record.state == ProbeDeliveryState::Unconfirmed
        || (record.state == ProbeDeliveryState::Orphaned && record.displaced_by_probe.is_some())
}

fn parse_lifecycle_state_from_reason(reason: &str) -> Option<(&str, Option<&str>)> {
    let rest = reason.strip_prefix("lifecycle: ")?;
    let (state, detail) = match rest.split_once("; ") {
        Some((state, detail)) => (state, Some(detail)),
        None => (rest, None),
    };
    Some((state, detail))
}

#[derive(Default)]
struct ReconstructedProbe {
    latest_state: Option<String>,
    displaced: bool,
    detail: Option<String>,
    suppressed: bool,
    last_ts_epoch: i64,
}

impl ServerState {
    fn lock_hung_probe_states(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, HungProbeEpisodeState>> {
        match self.hung_probe_states.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                tracing::warn!("hung probe state mutex was poisoned; resetting state");
                let mut guard = poisoned.into_inner();
                guard.clear();
                self.hung_probe_states.clear_poison();
                guard
            }
        }
    }

    fn reconstruct_hung_probe_episode_state(
        &self,
        run: &str,
        episode_since: &str,
        now_epoch_secs: i64,
        retry_escalate_enabled: bool,
    ) -> HungProbeEpisodeState {
        let mut state = HungProbeEpisodeState::new(episode_since.to_owned());
        let Ok(read) = boss_dispatch_reader::read_execution(&self.dispatch_event_root, run) else {
            return state;
        };

        let mut episode_probes: Vec<String> = Vec::new();
        let mut probe_info: std::collections::HashMap<String, ReconstructedProbe> = std::collections::HashMap::new();
        let mut escalated_for_episode = false;

        for event in &read.events {
            if event.stage != Stage::ExecutionLivenessReconcile.as_str()
                || event.details["action"].as_str() != Some("hung_wait_probe")
            {
                continue;
            }
            if event.details["escalated"].as_bool() == Some(true)
                && event.details["episode_since"].as_str() == Some(episode_since)
            {
                escalated_for_episode = true;
            }
            let reason = event.details["reason"].as_str().unwrap_or("");
            let probe_id = event.details["probe_id"].as_str();
            if reason.starts_with("queued:")
                && event.details["episode_since"].as_str() == Some(episode_since)
                && let Some(pid) = probe_id
                && !probe_info.contains_key(pid)
            {
                episode_probes.push(pid.to_owned());
                probe_info.insert(pid.to_owned(), ReconstructedProbe::default());
                continue;
            }
            if reason == "recovery withheld: a tool call is still open"
                && event.details["episode_since"].as_str() == Some(episode_since)
            {
                // Older failed probes were already handled by this decision.
                episode_probes.clear();
                probe_info.clear();
                state.next_retry_at_epoch = Some((event.ts_epoch_ms / 1000) as i64 + HUNG_PROBE_WITHHELD_RETRY_SECS);
                continue;
            }
            let Some(pid) = probe_id else {
                continue;
            };
            let Some(info) = probe_info.get_mut(pid) else {
                continue;
            };
            let parsed_state = event.details["probe_state"]
                .as_str()
                .map(|s| (s, event.details["detail"].as_str()))
                .or_else(|| parse_lifecycle_state_from_reason(reason));
            if let Some((probe_state, detail)) = parsed_state {
                info.latest_state = Some(probe_state.to_owned());
                info.displaced |= event.details["displaced"].as_bool().unwrap_or(false)
                    || reason.contains("reply turn interrupted by probe");
                if let Some(detail) = detail {
                    info.detail = Some(detail.to_owned());
                }
                info.suppressed =
                    probe_state == "dropped" && (event.outcome == "skipped" || reason.contains("suppressed"));
                info.last_ts_epoch = (event.ts_epoch_ms / 1000) as i64;
            }
        }

        if escalated_for_episode {
            state.escalation = EscalationState::Succeeded;
            return state;
        }

        let mut last_failure_epoch: Option<i64> = None;
        for pid in episode_probes {
            let info = &probe_info[&pid];
            match info.latest_state.as_deref() {
                Some("consumed" | "replied" | "unconfirmed") => {
                    state.attempt = ProbeAttempt::Delivered(pid);
                }
                Some("orphaned") if info.displaced => {
                    state.attempt = ProbeAttempt::Delivered(pid);
                }
                Some("dropped") if info.suppressed => {}
                Some(s @ ("dropped" | "abandoned" | "orphaned" | "interrupt_failed" | "undeliverable")) => {
                    state.failed_attempts += 1;
                    let detail = info.detail.as_deref().unwrap_or("delivery failed");
                    state.failure_reasons.push(format!("{s}: {detail}"));
                    last_failure_epoch = Some(info.last_ts_epoch);
                }
                Some("injected" | "buffered") => {
                    if self.probe_record(&pid).is_some_and(|r| r.state.is_in_progress()) {
                        state.attempt = ProbeAttempt::Active(pid);
                    } else {
                        // Bytes already reached the pane before restart; do not double-inject.
                        state.attempt = ProbeAttempt::Delivered(pid);
                    }
                }
                _ => {
                    if self.probe_record(&pid).is_some_and(|r| r.state.is_in_progress()) {
                        state.attempt = ProbeAttempt::Active(pid);
                    } else if !retry_escalate_enabled {
                        state.attempt = ProbeAttempt::Delivered(pid);
                    }
                }
            }
        }

        if state.attempt == ProbeAttempt::Idle
            && state.failed_attempts > 0
            && let Some(fail_ts) = last_failure_epoch
        {
            let backoff = hung_probe_retry_backoff_secs(state.failed_attempts);
            state.next_retry_at_epoch = Some(fail_ts.min(now_epoch_secs) + backoff);
        }

        state
    }

    fn release_in_flight_escalation(&self, run: &str, episode_since: &str, now_epoch_secs: i64) {
        let mut states = self.lock_hung_probe_states();
        if let Some(entry) = states.get_mut(run)
            && entry.hung_since == episode_since
            && entry.escalation == EscalationState::InFlight
        {
            entry.escalation = EscalationState::None;
            let backoff = hung_probe_retry_backoff_secs(entry.failed_attempts);
            entry.next_retry_at_epoch = Some(now_epoch_secs + backoff);
        }
    }

    /// Whether the run's last news from its provider was a rate-limit refusal.
    /// A hang prompt would only start another turn for the provider to refuse.
    fn waiting_on_provider_limit(&self, run: &str) -> bool {
        if !self
            .feature_flags
            .is_enabled(&boss_provider_stall::flags::PROVIDER_STALL_MOVE)
        {
            return false;
        }
        let Ok(Some(stall)) = self.work_db.provider_stall(run) else {
            return false;
        };
        self.live_worker_states_snapshot()
            .iter()
            .filter(|state| state.run_id == run)
            .any(|state| stall.holds_hang_prompt(state.current_tool.is_some(), state.last_tool_ended_at.as_deref()))
    }

    pub(super) fn plan_hung_wait_probes(
        &self,
        snapshot: &broadcasts::HungWorkerSnapshot,
        now_epoch_secs: i64,
    ) -> HungProbePlan {
        let retry_escalate_enabled = self.feature_flags.is_enabled("hung_wait_probe_retry_escalate");
        let held_for_provider: std::collections::HashSet<&String> = snapshot
            .iter()
            .filter(|(run, (_, since))| since.is_some() && self.waiting_on_provider_limit(run))
            .map(|(run, _)| run)
            .collect();
        let mut states = self.lock_hung_probe_states();
        states.retain(|run, _| snapshot.get(run).is_some_and(|(_, since)| since.is_some()));

        let mut to_probe = Vec::new();
        let mut to_escalate = Vec::new();

        for (run, (item, since)) in snapshot {
            let Some(since) = since else {
                continue;
            };
            let entry = states.entry(run.clone()).or_insert_with(|| {
                self.reconstruct_hung_probe_episode_state(run, since, now_epoch_secs, retry_escalate_enabled)
            });
            if entry.hung_since != *since {
                *entry = self.reconstruct_hung_probe_episode_state(run, since, now_epoch_secs, retry_escalate_enabled);
            }
            if entry.escalation != EscalationState::None {
                continue;
            }
            if held_for_provider.contains(run) {
                const MARKER: &str = "provider-limit";
                if entry.logged_suppression_for_probe.as_deref() != Some(MARKER) {
                    entry.logged_suppression_for_probe = Some(MARKER.to_owned());
                    self.emit_hung_probe_skipped_sync(
                        run,
                        item,
                        None,
                        "suppressed: the run is waiting on a provider rate limit",
                    );
                }
                continue;
            }

            if let ProbeAttempt::Delivered(probe_id) = entry.attempt.clone() {
                if entry.logged_suppression_for_probe.as_deref() != Some(&probe_id) {
                    entry.logged_suppression_for_probe = Some(probe_id.clone());
                    self.emit_hung_probe_skipped_sync(
                        run,
                        item,
                        Some(&probe_id),
                        "suppressed: hung-wait probe already delivered for this episode",
                    );
                }
                continue;
            }

            if let ProbeAttempt::Active(probe_id) = entry.attempt.clone() {
                match self.probe_record(&probe_id) {
                    Some(record) if record.state.is_in_progress() => {
                        if entry.logged_suppression_for_probe.as_deref() != Some(&probe_id) {
                            entry.logged_suppression_for_probe = Some(probe_id.clone());
                            self.emit_hung_probe_skipped_sync(
                                run,
                                item,
                                Some(&probe_id),
                                "suppressed: hung-wait probe is in flight",
                            );
                        }
                        continue;
                    }
                    Some(record) if is_delivered_for_episode(&record) => {
                        entry.attempt = ProbeAttempt::Delivered(probe_id.clone());
                        if entry.logged_suppression_for_probe.as_deref() != Some(&probe_id) {
                            entry.logged_suppression_for_probe = Some(probe_id.clone());
                            self.emit_hung_probe_skipped_sync(
                                run,
                                item,
                                Some(&probe_id),
                                "suppressed: hung-wait probe already delivered for this episode",
                            );
                        }
                        continue;
                    }
                    Some(record) if record.state.is_undeliverable() => {
                        let detail = record.detail.as_deref().unwrap_or("delivery failed");
                        entry.failed_attempts += 1;
                        entry
                            .failure_reasons
                            .push(format!("{}: {detail}", record.state.as_str()));
                        entry.attempt = ProbeAttempt::Idle;
                        entry.logged_suppression_for_probe = None;

                        if !retry_escalate_enabled {
                            continue;
                        }
                        if entry.failed_attempts >= MAX_HUNG_PROBE_FAILURES {
                            if !self.hold_registry.is_held(run) {
                                entry.escalation = EscalationState::InFlight;
                                to_escalate.push(HungProbeEscalation {
                                    run_id: run.clone(),
                                    work_item_id: item.clone(),
                                    episode_since: since.clone(),
                                    failed_attempts: entry.failed_attempts,
                                    failure_reasons: entry.failure_reasons.clone(),
                                });
                            }
                            continue;
                        }
                        let backoff = hung_probe_retry_backoff_secs(entry.failed_attempts);
                        entry.next_retry_at_epoch = Some(now_epoch_secs + backoff);
                        continue;
                    }
                    Some(_) | None => {
                        entry.attempt = ProbeAttempt::Idle;
                        entry.logged_suppression_for_probe = None;
                    }
                }
            }

            if entry.attempt != ProbeAttempt::Idle || entry.escalation != EscalationState::None {
                continue;
            }
            if entry.failed_attempts > 0 && !retry_escalate_enabled {
                continue;
            }
            if entry
                .next_retry_at_epoch
                .is_some_and(|retry_at| now_epoch_secs < retry_at)
            {
                continue;
            }
            if entry.failed_attempts >= MAX_HUNG_PROBE_FAILURES {
                if !self.hold_registry.is_held(run) {
                    entry.escalation = EscalationState::InFlight;
                    to_escalate.push(HungProbeEscalation {
                        run_id: run.clone(),
                        work_item_id: item.clone(),
                        episode_since: since.clone(),
                        failed_attempts: entry.failed_attempts,
                        failure_reasons: entry.failure_reasons.clone(),
                    });
                }
                continue;
            }
            entry.attempt = ProbeAttempt::Starting;
            to_probe.push((run.clone(), item.clone(), since.clone()));
        }

        HungProbePlan { to_probe, to_escalate }
    }

    pub(super) async fn probe_hung_worker(self: &Arc<Self>, run: &str, item: &str, episode_since: &str) {
        // Progress can arrive after the blocking warning reconciliation. Keep
        // that race visible without injecting a stale question into the turn.
        if !self
            .live_worker_states_snapshot()
            .iter()
            .any(|state| state.run_id == run && state.hung_since.is_some())
        {
            {
                let mut states = self.lock_hung_probe_states();
                if let Some(entry) = states.get_mut(run)
                    && entry.hung_since == episode_since
                    && entry.attempt == ProbeAttempt::Starting
                {
                    entry.attempt = ProbeAttempt::Idle;
                }
            }
            self.record_hung_probe(
                run,
                item,
                None,
                Some(episode_since),
                Outcome::Skipped,
                "suppressed: no current hung verdict; this does not confirm worker resumption",
            )
            .await;
            return;
        }
        let text = format!(
            "Boss has observed no recent progress and flagged a suspected hang. If you are deliberately waiting, declare that wait so Boss can distinguish it from a stuck driver.{}",
            boss_engine_completion::WORKER_WAIT_NUDGE_DIRECTIVE,
        );
        // Buffers drivers take a non-interrupting write at the next tool
        // boundary. Rejects drivers (Grok) drop mid-turn pane input, so the
        // only in-turn delivery path is the driver's interrupt plan.
        // An interrupt would kill an open call, which may be a real build.
        let interrupt = self.feature_flags.is_enabled("hung_wait_probe_interrupt")
            && self.run_mid_turn_pane_input(run) == boss_engine_driver::MidTurnPaneInput::Rejects
            && !self.has_open_tool_call(run);
        let probe_id = self.queue_probe_inner(
            run.to_owned(),
            text,
            false,
            false,
            QueueOptions {
                origin: ProbeOrigin::HungWait,
                interrupt,
                requires_turn_boundary: false,
            },
        );
        {
            let mut states = self.lock_hung_probe_states();
            if let Some(entry) = states.get_mut(run)
                && entry.hung_since == episode_since
            {
                entry.attempt = ProbeAttempt::Active(probe_id.clone());
            }
        }
        self.record_hung_probe(
            run,
            item,
            Some(&probe_id),
            Some(episode_since),
            Outcome::Ok,
            if interrupt {
                "queued: interrupting wait declaration probe"
            } else {
                "queued: non-interrupting wait declaration probe"
            },
        )
        .await;
        let state = Arc::clone(self);
        let run = run.to_owned();
        let item = item.to_owned();
        tokio::spawn(async move {
            state.dispatch_hung_probe(&run, &item, &probe_id).await;
        });
    }

    pub(super) async fn escalate_hung_probe_failures(
        self: &Arc<Self>,
        escalation: &HungProbeEscalation,
        now_epoch_secs: i64,
    ) -> bool {
        let run = escalation.run_id.as_str();
        let item = escalation.work_item_id.as_str();
        let episode_since = escalation.episode_since.as_str();
        let failed_attempts = escalation.failed_attempts;
        let failure_reasons = escalation.failure_reasons.as_slice();

        if self.hold_registry.is_held(run) {
            self.release_in_flight_escalation(run, episode_since, now_epoch_secs);
            return false;
        }
        let Ok(execution) = self.work_db.get_execution(run) else {
            self.release_in_flight_escalation(run, episode_since, now_epoch_secs);
            return false;
        };
        if execution.status.is_terminal() {
            self.release_in_flight_escalation(run, episode_since, now_epoch_secs);
            return false;
        }
        let Some(state) = self
            .live_worker_states_snapshot()
            .into_iter()
            .find(|state| state.run_id == run && state.hung_since.as_deref() == Some(episode_since))
        else {
            self.release_in_flight_escalation(run, episode_since, now_epoch_secs);
            return false;
        };
        let joined_reasons = failure_reasons.join("; ");
        if self.has_open_tool_call(run) {
            self.withhold_hung_probe_escalation(escalation, now_epoch_secs).await;
            return false;
        }
        tracing::warn!(
            run_id = run,
            work_item_id = item,
            failed_attempts,
            failure_reasons = %joined_reasons,
            "hung-wait probe: escalating unrecoverable worker after repeated probe delivery failures",
        );
        let reason = format!(
            "stale-worker-reconcile: hung-wait probe failed {failed_attempts} times ({joined_reasons}); \
             worker stopped and queued for redispatch"
        );
        let audit_message = format!(
            "hung worker (exec {run}) escalated after {failed_attempts} failed wait-probe deliveries \
             ({joined_reasons}); chore reset to todo for redispatch"
        );
        let recovered = recover_wedged_worker(
            WedgedWorkerRecoveryDeps::builder()
                .work_db(&self.work_db)
                .live_states(&self.live_worker_states)
                .coordinator(Arc::clone(&self.execution_coordinator))
                .reaper(self.as_ref() as &dyn StaleWorkerReaper)
                .cube_client(self.cube_client.as_ref())
                .build(),
            &state,
            &execution,
            now_epoch_secs,
            WedgedWorkerRecoveryReport {
                reason: &reason,
                audit_message: &audit_message,
                lease_release_reason: "hung-wait probe escalation: repeated probe delivery failures",
                reap_guardrail: None,
                cleanup_path: boss_engine_runtime::work::StaleReapPath::TmuxAutoReap,
            },
        )
        .await;
        if !recovered {
            self.release_in_flight_escalation(run, episode_since, now_epoch_secs);
            return false;
        }
        {
            let mut states = self.lock_hung_probe_states();
            if let Some(entry) = states.get_mut(run)
                && entry.hung_since == episode_since
            {
                entry.escalation = EscalationState::Succeeded;
                entry.next_retry_at_epoch = None;
            }
        }
        let owner = self.work_db.owning_work_item_id(item);
        let has_hung_sibling = self.live_worker_states_snapshot().iter().any(|live| {
            live.run_id != run
                && live.hung_since.is_some()
                && live
                    .work_item_id
                    .as_deref()
                    .is_some_and(|work_item| self.work_db.owning_work_item_id(work_item) == owner)
        });
        if !has_hung_sibling {
            let _ = self
                .work_db
                .resolve_external_tracker_attention(&owner, HUNG_WORKER_ATTENTION_KIND);
        }
        self.dispatch_events
            .emit(
                DispatchEvent::new(Stage::ExecutionLivenessReconcile, Outcome::Ok, run)
                    .with_work_item(item)
                    .with_details(serde_json::json!({
                        "action": "hung_wait_probe",
                        "episode_since": episode_since,
                        "escalated": true,
                        "failed_attempts": failed_attempts,
                        "failure_reasons": failure_reasons,
                        "reason": reason,
                    })),
            )
            .await;
        true
    }

    /// Whether `run` has a call open that recovery or an interrupt could
    /// destroy. With `bounded_tool_hang_probe` off, only a call moved to the
    /// background (converted or restored) is protected.
    fn has_open_tool_call(&self, run: &str) -> bool {
        use boss_engine_live_worker_state::semantic_progress::SemanticToolCondition;

        let bounded = self.feature_flags.is_enabled("bounded_tool_hang_probe");
        self.live_worker_states_snapshot()
            .iter()
            .find(|state| state.run_id == run)
            .is_some_and(|state| {
                if !bounded {
                    return self.live_worker_states.has_backgrounded_call(state.slot_id);
                }
                self.live_worker_states
                    .semantic_progress_for_slot(state.slot_id)
                    .is_some_and(|progress| {
                        matches!(
                            progress.tool_condition,
                            SemanticToolCondition::InFlight | SemanticToolCondition::Yielded
                        )
                    })
            })
    }

    /// Leave a worker with an open call running after repeated delivery
    /// failures. The hung attention stays up and the question is retried later.
    async fn withhold_hung_probe_escalation(&self, escalation: &HungProbeEscalation, now_epoch_secs: i64) {
        let run = escalation.run_id.as_str();
        {
            let mut states = self.lock_hung_probe_states();
            if let Some(entry) = states.get_mut(run)
                && entry.hung_since == escalation.episode_since
                && entry.escalation == EscalationState::InFlight
            {
                entry.escalation = EscalationState::None;
                entry.failed_attempts = 0;
                entry.failure_reasons.clear();
                entry.next_retry_at_epoch = Some(now_epoch_secs + HUNG_PROBE_WITHHELD_RETRY_SECS);
            }
        }
        tracing::warn!(
            run_id = run,
            work_item_id = %escalation.work_item_id,
            failed_attempts = escalation.failed_attempts,
            failure_reasons = %escalation.failure_reasons.join("; "),
            "hung-wait probe: not recovering a worker with an open tool call",
        );
        self.dispatch_events
            .emit(
                DispatchEvent::new(Stage::ExecutionLivenessReconcile, Outcome::Skipped, run)
                    .with_work_item(&escalation.work_item_id)
                    .with_details(serde_json::json!({
                        "action": "hung_wait_probe",
                        "episode_since": escalation.episode_since,
                        "escalated": false,
                        "failed_attempts": escalation.failed_attempts,
                        "failure_reasons": escalation.failure_reasons,
                        "reason": "recovery withheld: a tool call is still open",
                    })),
            )
            .await;
    }

    fn emit_hung_probe_skipped_sync(&self, run: &str, item: &str, probe_id: Option<&str>, reason: &str) {
        self.dispatch_events.emit_sync(
            DispatchEvent::new(Stage::ExecutionLivenessReconcile, Outcome::Skipped, run)
                .with_work_item(item)
                .with_details(serde_json::json!({
                    "action": "hung_wait_probe",
                    "probe_id": probe_id,
                    "reason": reason,
                })),
        );
    }

    async fn dispatch_hung_probe(self: &Arc<Self>, run: &str, item: &str, probe_id: &str) {
        let outcome = dispatch_probe_now(self, run).await;
        // Another queued probe can win this dispatch. Report this probe's own
        // receipt record, never attribute the other message's write to it.
        let record = self
            .probe_record(probe_id)
            .expect("queued probe has a lifecycle record");
        if record.state == ProbeDeliveryState::Queued
            && self.in_flight_probe_id(run).as_deref() == Some(probe_id)
            && self.probe_claimed_ahead_of_its_write(run)
        {
            self.record_hung_probe(
                run,
                item,
                Some(probe_id),
                None,
                Outcome::Ok,
                "interrupt in progress; text has not been written",
            )
            .await;
            return;
        }
        let status = if record.state.is_undeliverable() || outcome == ProbeDispatchOutcome::RequeuedAfterFailure {
            Outcome::Error
        } else if record.state == ProbeDeliveryState::Queued {
            Outcome::Skipped
        } else {
            Outcome::Ok
        };
        let reason = format!(
            "dispatch outcome: {outcome:?}; probe state: {}; {}",
            record.state.as_str(),
            record
                .detail
                .as_deref()
                .unwrap_or("queued input is not confirmed receipt; see probe-status for delivery evidence"),
        );
        self.record_hung_probe(run, item, Some(probe_id), None, status, &reason)
            .await;
    }

    async fn record_hung_probe(
        &self,
        run: &str,
        item: &str,
        probe_id: Option<&str>,
        episode_since: Option<&str>,
        outcome: Outcome,
        reason: &str,
    ) {
        let mut details = serde_json::json!({
            "action": "hung_wait_probe", "probe_id": probe_id, "reason": reason,
        });
        if let Some(episode_since) = episode_since {
            details["episode_since"] = serde_json::json!(episode_since);
        }
        self.dispatch_events
            .emit(
                DispatchEvent::new(Stage::ExecutionLivenessReconcile, outcome, run)
                    .with_work_item(item)
                    .with_details(details),
            )
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use crate::app::tests::test_server_state;
    use boss_engine_live_worker_state::semantic_progress::{
        SemanticProgressCheckpoint, SemanticToolCondition, SemanticTurnCondition,
    };
    use boss_engine_runtime::test_support::{create_active_chore, create_product};

    #[tokio::test]
    async fn denied_batch_then_silence_can_be_hung() {
        let (state, _dir) = test_server_state();
        state.live_worker_states.register_spawn(1, "run", "claude", 0, None);
        state
            .live_worker_states
            .set_progress_fidelity(1, boss_engine_driver::ProgressFidelity::Rich);
        for (name, id) in [
            ("PreToolUse", Some("denied")),
            ("PreToolUse", Some("allowed")),
            ("PostToolUse", Some("allowed")),
            ("PostToolBatch", None),
        ] {
            let event = boss_protocol::normalize_hook_event(&serde_json::json!({
                "session_id": "session", "hook_event_name": name,
                "tool_name": "Bash", "tool_input": {}
            }))
            .unwrap();
            state.live_worker_states.apply_tool_hook_event(
                1,
                boss_engine_live_worker_state::HookOrigin::default(),
                &event,
                id,
                None,
            );
        }
        let snapshot = state.live_worker_states.get(1).unwrap();
        let future = boss_engine_utils::epoch_time::now_epoch_secs() + 3600;
        assert!(state.worker_hung_since(&snapshot, false, future).is_some());
    }

    #[tokio::test]
    async fn recovered_worker_withdraws_only_queued_hang_questions() {
        let (state, _dir) = test_server_state();
        let product = create_product(&state.work_db);
        let item = create_active_chore(&state.work_db, &product, "resumed worker");
        state.live_worker_states.register_spawn(
            1,
            "run",
            "grok",
            0,
            Some(boss_protocol::WorkItemBinding {
                work_item_id: item,
                work_item_name: "resumed worker".into(),
                execution_id: "run".into(),
            }),
        );
        let hung = state.queue_engine_probe("run".into(), "suspected hang".into(), ProbeOrigin::HungWait);
        let requested = state.queue_probe("run".into(), "requested question".into(), false);
        state.refresh_worker_liveness().await.unwrap();
        assert_eq!(state.probe_record(&hung).unwrap().state, ProbeDeliveryState::Dropped);
        assert!(
            state
                .probe_record(&hung)
                .unwrap()
                .detail
                .unwrap()
                .contains("suppressed")
        );
        assert_eq!(
            state.probe_record(&requested).unwrap().state,
            ProbeDeliveryState::Queued
        );
        assert_eq!(state.pending_probe_count("run"), 1);
    }

    #[tokio::test]
    async fn hung_verdict_records_one_non_interrupting_probe_and_its_suppression_reason() {
        let (state, _dir) = test_server_state();
        let product = create_product(&state.work_db);
        let item = create_active_chore(&state.work_db, &product, "silent driver");
        state.live_worker_states.register_spawn(
            1,
            "run",
            "grok",
            0,
            Some(boss_protocol::WorkItemBinding {
                work_item_id: item.clone(),
                work_item_name: "silent driver".into(),
                execution_id: "run".into(),
            }),
        );
        state.live_worker_states.seed_semantic_progress(
            1,
            &SemanticProgressCheckpoint {
                progress_at: "2000-01-01T00:00:00Z".into(),
                tool_condition: SemanticToolCondition::Idle,
                turn_condition: SemanticTurnCondition::InTurn,
            },
        );
        state
            .live_worker_states
            .set_progress_fidelity(1, boss_engine_driver::ProgressFidelity::Rich);
        state.refresh_worker_liveness().await.unwrap();
        assert_eq!(state.pending_probe_count("run"), 1);
        state.refresh_worker_liveness().await.unwrap();
        assert_eq!(
            state.pending_probe_count("run"),
            1,
            "a continuous hung episode probes only once"
        );
        // Restart loses the in-memory snapshots but retains the warning in the DB
        // and the persisted dispatch events.
        state.hung_workers.lock().unwrap().clear();
        state.hung_probe_states.lock().unwrap().clear();
        state.refresh_worker_liveness().await.unwrap();
        assert_eq!(state.pending_probe_count("run"), 1);
        // The spawned dispatch task must run while the probe is still queued;
        // popping first makes it find nothing to deliver.
        // Sync file reads in this loop block the current-thread test runtime.
        // Sleep rather than yield_now so the writer that records the probe
        // event can run; the sibling interrupt test uses the same wait.
        let dispatched_probe_id = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let events = boss_dispatch_reader::read_current(&state.dispatch_event_root)
                    .unwrap()
                    .events;
                if let Some(event) = events.iter().find(|event| {
                    event.details["action"] == "hung_wait_probe"
                        && event.details["reason"].as_str().unwrap().contains("NoSlotMapping")
                }) {
                    break event.details["probe_id"].clone();
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let probe = state.pop_pending_probe("run").unwrap();
        assert_eq!(dispatched_probe_id, probe.probe_id.as_str());
        assert!(probe.text.contains("propose wait"));
        assert!(
            probe.interrupt,
            "Grok rejects mid-turn pane input, so a hung-wait probe must interrupt"
        );
        assert_eq!(
            state.probe_record(&probe.probe_id).unwrap().state,
            ProbeDeliveryState::Queued
        );
    }

    #[tokio::test]
    async fn hung_wait_probe_interrupts_a_working_grok_worker() {
        let (state, _dir) = test_server_state();
        let run_id = crate::app::tests::register_working_worker_with_driver(&state, 1, Some("grok"));
        let runner = crate::app::tests::install_live_tmux_delivery(&state, &run_id, 1, "boss-hung-wait");
        assert_eq!(
            state.run_mid_turn_pane_input(&run_id),
            boss_engine_driver::MidTurnPaneInput::Rejects
        );
        let probe_id = state.queue_probe_inner(
            run_id.clone(),
            "declare that wait".into(),
            false,
            false,
            QueueOptions {
                origin: ProbeOrigin::HungWait,
                interrupt: true,
                requires_turn_boundary: false,
            },
        );
        assert!(state.next_probe_interrupts(&run_id));
        let outcome = dispatch_probe_now(&state, &run_id).await;
        assert_eq!(
            outcome,
            ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Injected),
            "a Rejects driver must take a hung-wait probe mid-turn via interrupt"
        );
        assert_eq!(state.probe_record(&probe_id).unwrap().state, ProbeDeliveryState::Queued);
        assert!(state.probe_claimed_ahead_of_its_write(&run_id));
        assert!(!runner.wrote_text());
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if runner.escape_presses() > 0 {
                    state.live_worker_states.apply_event(
                        1,
                        &boss_protocol::WorkerEvent::Stop {
                            session_id: "test-sess".into(),
                            stop_hook_active: false,
                            stop_reason: boss_protocol::StopReason::Completed,
                        },
                    );
                }
                if runner.return_presses() > 0 {
                    super::super::worker_events::dispatch_live_worker_state(
                        &state,
                        &boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
                            boss_protocol::WorkerEvent::UserPromptSubmit {
                                session_id: "test-sess".into(),
                                prompt: runner.last_paste(),
                            },
                            Some(run_id.clone()),
                            None,
                        ),
                    )
                    .await;
                }
                if state.probe_record(&probe_id).unwrap().state == ProbeDeliveryState::Consumed {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            runner
                .text_writes()
                .iter()
                .any(|text| text.contains("declare that wait"))
        );
        let events = boss_dispatch_reader::read_current(&state.dispatch_event_root)
            .unwrap()
            .events;
        assert!(
            events.iter().any(|event| {
                event.details["action"] == "hung_wait_probe"
                    && event.details["probe_id"] == probe_id
                    && event.details["reason"].as_str().unwrap().contains("lifecycle")
            }),
            "hung-wait probe delivery must be recorded: {events:?}"
        );
    }

    #[tokio::test]
    async fn expired_and_displaced_hung_probes_record_their_outcomes() {
        let (state, _dir) = test_server_state();
        let run = crate::app::tests::register_working_worker_with_driver(&state, 1, Some("grok"));
        let expired = state.queue_engine_probe(run.clone(), "expire".into(), ProbeOrigin::HungWait);
        state
            .pane
            .probe_lifecycle
            .lock()
            .unwrap()
            .get_mut(&expired)
            .unwrap()
            .deadline = Some(tokio::time::Instant::now());
        assert!(state.expire_probe_delivery(&run, &expired).await);
        for initial in [ProbeDeliveryState::Consumed, ProbeDeliveryState::Buffered] {
            let first = state.queue_engine_probe(run.clone(), "displace".into(), ProbeOrigin::HungWait);
            state.try_reserve_probe_for_delivery(&run, None, 0).unwrap();
            state.set_probe_lifecycle(&first, initial);
            let second = state.queue_probe_resolving_worker_signal(run.clone(), "replacement".into(), false, true);
            state
                .try_reserve_specific_probe_for_delivery(&run, &second, None, 0)
                .unwrap();
            assert_eq!(state.settle_interrupted_probe_reply(&run, &second), vec![first.clone()]);
            let expected = if initial == ProbeDeliveryState::Buffered {
                "unconfirmed"
            } else {
                "orphaned"
            };
            assert_lifecycle_event(&state, &first, expected);
            state.take_in_flight_probe(&run);
        }
        assert_lifecycle_event(&state, &expired, "undeliverable");
    }

    fn assert_lifecycle_event(state: &ServerState, probe: &str, expected: &str) {
        let events = boss_dispatch_reader::read_current(&state.dispatch_event_root)
            .unwrap()
            .events;
        assert!(
            events.iter().any(|event| event.details["probe_id"] == probe
                && event.details["reason"]
                    .as_str()
                    .is_some_and(|reason| reason.contains(expected))
                && event.work_item_id.is_some()),
            "{events:?}"
        );
    }

    #[test]
    fn remote_batches_close_only_their_agents_calls() {
        use boss_protocol::WorkerEvent;
        use boss_protocol_spoke::{
            v1,
            worker_event::{from_wire, to_wire},
        };
        use prost::Message;
        let live = boss_engine_live_worker_state::LiveWorkerStateRegistry::new();
        live.register_spawn(1, "run", "claude", 0, None);
        for child_first in [false, true] {
            for (name, agent, id) in [
                ("PreToolUse", None, Some("main-call")),
                ("PreToolUse", Some("child"), Some("child-call")),
                ("PostToolBatch", if child_first { Some("child") } else { None }, None),
            ] {
                let event = boss_protocol::normalize_hook_event(&serde_json::json!({
                    "session_id": "session", "hook_event_name": name, "agent_id": agent,
                    "tool_name": "Bash", "tool_input": {},
                }))
                .unwrap();
                let mut wire = to_wire(&event);
                wire.agent_id = agent.map(str::to_owned);
                wire.tool_call_id = id.map(str::to_owned);
                wire.from_subagent = agent.is_some();
                let decoded = from_wire(v1::WorkerEvent::decode(wire.encode_to_vec().as_slice()).unwrap()).unwrap();
                live.apply_tool_hook_event(
                    1,
                    boss_engine_live_worker_state::HookOrigin {
                        from_subagent: decoded.from_subagent,
                        ..Default::default()
                    },
                    &decoded.event,
                    decoded.tool_call_id.as_deref(),
                    decoded.agent_id.as_deref(),
                );
            }
            assert_eq!(
                live.semantic_progress_for_slot(1).unwrap().tool_condition,
                SemanticToolCondition::InFlight
            );
            live.apply_tool_hook_event(
                1,
                Default::default(),
                &WorkerEvent::PostToolBatch {
                    session_id: "session".into(),
                    agent_id: if child_first { None } else { Some("child".into()) },
                },
                None,
                None,
            );
            assert_eq!(
                live.semantic_progress_for_slot(1).unwrap().tool_condition,
                SemanticToolCondition::Idle
            );
        }
    }

    fn seed_hung_worker(state: &ServerState, driver: &str) -> (String, String) {
        seed_hung_worker_with_routing(state, driver, boss_engine_live_worker_state::LiveSpawnRouting::none())
    }

    fn seed_hung_worker_with_routing(
        state: &ServerState,
        driver: &str,
        routing: boss_engine_live_worker_state::LiveSpawnRouting,
    ) -> (String, String) {
        let run_id = crate::app::tests::execution_id_with_driver(state, Some(driver));
        let item = state.work_db.get_execution(&run_id).unwrap().work_item_id;
        state.live_worker_states.register_spawn_with_capabilities(
            1,
            run_id.clone(),
            driver,
            0,
            Some(boss_protocol::WorkItemBinding {
                work_item_id: item.clone(),
                work_item_name: "hung worker".into(),
                execution_id: run_id.clone(),
            }),
            true,
            routing,
        );
        state
            .live_worker_states
            .set_activity_for_test(1, boss_protocol::WorkerActivity::Working);
        state.live_worker_states.seed_semantic_progress(
            1,
            &SemanticProgressCheckpoint {
                progress_at: "2000-01-01T00:00:00Z".into(),
                tool_condition: SemanticToolCondition::Idle,
                turn_condition: SemanticTurnCondition::InTurn,
            },
        );
        state
            .live_worker_states
            .set_progress_fidelity(1, boss_engine_driver::ProgressFidelity::Rich);
        (run_id, item)
    }

    #[tokio::test]
    async fn failed_probe_delivery_retries_after_backoff_while_attention_stays_open() {
        let (state, _dir) = test_server_state();
        let (run_id, item) = seed_hung_worker(&state, "grok");

        state.refresh_worker_liveness_at(1_000).await.unwrap();
        let probe1 = state.pop_pending_probe(&run_id).expect("first probe queued");
        assert!(
            !state
                .work_db
                .list_open_attention_items_of_kind(HUNG_WORKER_ATTENTION_KIND)
                .unwrap()
                .is_empty(),
            "hung_worker attention must remain open"
        );

        state.set_probe_lifecycle_detail(
            &probe1.probe_id,
            ProbeDeliveryState::InterruptFailed,
            Some("pane refused interrupt".into()),
        );

        // First pass after failure records it and starts the 30s backoff (1010 + 30 = 1040).
        state.refresh_worker_liveness_at(1_010).await.unwrap();
        assert_eq!(state.pending_probe_count(&run_id), 0);

        // Before the 30s backoff expires, no retry is queued.
        state.refresh_worker_liveness_at(1_030).await.unwrap();
        assert_eq!(state.pending_probe_count(&run_id), 0);

        // Once backoff elapses, a retry is queued even though the attention is still open.
        state.refresh_worker_liveness_at(1_040).await.unwrap();
        let probe2 = state.pop_pending_probe(&run_id).expect("retry probe queued");
        assert_ne!(probe1.probe_id, probe2.probe_id);
        assert!(
            state
                .work_db
                .list_open_attention_items_of_kind(HUNG_WORKER_ATTENTION_KIND)
                .unwrap()
                .iter()
                .any(|a| a.work_item_id.as_deref() == Some(item.as_str())),
            "hung_worker attention must remain open across probe retries"
        );
    }

    #[tokio::test]
    async fn repeated_probe_failures_escalate_and_record_reasons() {
        let (state, _dir) = test_server_state();
        let (run_id, item) = seed_hung_worker(&state, "grok");
        super::super::tests::tmux_stub::install_teardown(state.as_ref(), &run_id, 4_194_303);
        state
            .execution_coordinator
            .worker_pool()
            .claim_worker(&run_id, None)
            .await;

        let mut now = 1_000_i64;
        for attempt in 1..=MAX_HUNG_PROBE_FAILURES {
            state.refresh_worker_liveness_at(now).await.unwrap();
            let probe = state
                .pop_pending_probe(&run_id)
                .unwrap_or_else(|| panic!("attempt {attempt} must queue a probe"));
            state.set_probe_lifecycle_detail(
                &probe.probe_id,
                ProbeDeliveryState::InterruptFailed,
                Some(format!("interrupt attempt {attempt} failed")),
            );
            // Observe the failure on the next tick, then advance past backoff.
            now += 10;
            state.refresh_worker_liveness_at(now).await.unwrap();
            now += 120;
        }

        // After the Nth failure was observed above, the run is already escalated.
        state.refresh_worker_liveness_at(now).await.unwrap();
        assert_eq!(state.pending_probe_count(&run_id), 0);

        let exec = state.work_db.get_execution(&run_id).unwrap();
        assert_eq!(exec.status, boss_protocol::ExecutionStatus::Orphaned);
        let last_error = exec.last_error.as_deref().unwrap_or("");
        assert!(
            last_error.contains("hung-wait probe failed 3 times"),
            "got: {last_error}"
        );
        for attempt in 1..=MAX_HUNG_PROBE_FAILURES {
            assert!(
                last_error.contains(&format!("interrupt attempt {attempt} failed")),
                "missing failure reason {attempt} in {last_error}"
            );
        }

        assert!(
            state.live_worker_states_snapshot().is_empty(),
            "live worker slot must be released on escalation"
        );
        assert!(
            !state
                .execution_coordinator
                .worker_pool()
                .claimed_execution_ids()
                .await
                .contains(&run_id),
            "pool claim must be released on escalation"
        );
        assert!(
            state
                .work_db
                .list_open_attention_items_of_kind(HUNG_WORKER_ATTENTION_KIND)
                .unwrap()
                .is_empty(),
            "hung_worker attention must resolve once escalated"
        );

        let events = boss_dispatch_reader::read_current(&state.dispatch_event_root)
            .unwrap()
            .events;
        assert!(
            events.iter().any(|event| {
                event.details["action"] == "hung_wait_probe"
                    && event.details["escalated"] == true
                    && event.details["failed_attempts"] == MAX_HUNG_PROBE_FAILURES
                    && event.work_item_id.as_deref() == Some(item.as_str())
            }),
            "escalation event must be emitted: {events:?}"
        );
    }

    #[tokio::test]
    async fn delivered_probe_stays_deduped_for_episode() {
        let (state, _dir) = test_server_state();
        let (run_id, _item) = seed_hung_worker(&state, "grok");

        state.refresh_worker_liveness_at(1_000).await.unwrap();
        let probe1 = state.pop_pending_probe(&run_id).expect("first probe queued");
        state.set_probe_lifecycle(&probe1.probe_id, ProbeDeliveryState::Consumed);

        state.refresh_worker_liveness_at(2_000).await.unwrap();
        state.refresh_worker_liveness_at(3_000).await.unwrap();
        assert_eq!(
            state.pending_probe_count(&run_id),
            0,
            "delivered probe must suppress repeat probes for the rest of the episode"
        );

        let events = boss_dispatch_reader::read_current(&state.dispatch_event_root)
            .unwrap()
            .events;
        assert!(
            events.iter().any(|event| {
                event.details["action"] == "hung_wait_probe"
                    && event.details["probe_id"] == probe1.probe_id
                    && event.outcome == "skipped"
                    && event.details["reason"]
                        .as_str()
                        .is_some_and(|r| r.contains("already delivered"))
            }),
            "delivered probe suppression must be recorded: {events:?}"
        );
    }

    #[tokio::test]
    async fn failed_delivery_never_recovers_a_worker_with_an_open_call() {
        use boss_protocol::WorkerEvent;
        // (restored checkpoint, moved to the background after restore)
        for (restored, converted) in [
            (SemanticToolCondition::InFlight, false),
            (SemanticToolCondition::InFlight, true),
            (SemanticToolCondition::Yielded, false),
        ] {
            let backgrounded = converted || restored == SemanticToolCondition::Yielded;
            let (state, _dir) = test_server_state();
            let routing = boss_engine_live_worker_state::LiveSpawnRouting::none()
                .with_backgrounded_yield_restore(restored == SemanticToolCondition::Yielded);
            let (run_id, _item) = seed_hung_worker_with_routing(&state, "agy", routing);
            state.live_worker_states.seed_semantic_progress(
                1,
                &SemanticProgressCheckpoint {
                    progress_at: "2000-01-01T00:00:00Z".into(),
                    tool_condition: restored,
                    turn_condition: SemanticTurnCondition::InTurn,
                },
            );
            if converted {
                state
                    .live_worker_states
                    .mark_tools_backgrounded(&run_id, &[("build".into(), 946684800, false)]);
            }
            for event in [
                WorkerEvent::PreToolUse {
                    session_id: "s".into(),
                    tool_name: "Read".into(),
                    tool_input: serde_json::Value::Null,
                },
                WorkerEvent::PostToolUse {
                    session_id: "s".into(),
                    tool_name: "Read".into(),
                    tool_input: serde_json::Value::Null,
                    tool_response: serde_json::Value::Null,
                },
            ] {
                state.live_worker_states.apply_hook_event(
                    1,
                    boss_engine_live_worker_state::HookOrigin {
                        observed_at_ms: Some(946684800000),
                        ..Default::default()
                    },
                    &event,
                );
            }
            assert_eq!(
                state
                    .live_worker_states
                    .semantic_progress_for_slot(1)
                    .unwrap()
                    .tool_condition,
                if backgrounded {
                    SemanticToolCondition::Yielded
                } else {
                    SemanticToolCondition::InFlight
                }
            );
            let now = fail_n_minus_one_probes_and_fail_last_without_observing(&state, &run_id, 1_000).await;
            // Even a switch flipped between a failed delivery and recovery
            // cannot remove a backgrounded call's destructive-action protection.
            if backgrounded {
                state.feature_flags.set("bounded_tool_hang_probe", false).unwrap();
            }
            assert!(state.has_open_tool_call(&run_id));
            state.refresh_worker_liveness_at(now).await.unwrap();
            assert!(!state.work_db.get_execution(&run_id).unwrap().status.is_terminal());
            assert_eq!(state.live_worker_states_snapshot().len(), 1);
            let events = boss_dispatch_reader::read_current(&state.dispatch_event_root)
                .unwrap()
                .events;
            let withheld = events
                .iter()
                .find(|event| event.details["reason"] == "recovery withheld: a tool call is still open")
                .expect("withheld recovery recorded");
            let episode = withheld.details["episode_since"].as_str().unwrap();
            let reconstructed = state.reconstruct_hung_probe_episode_state(&run_id, episode, now, true);
            assert_eq!(reconstructed.failed_attempts, 0);
            assert!(reconstructed.failure_reasons.is_empty());
            assert_eq!(
                reconstructed.next_retry_at_epoch,
                Some((withheld.ts_epoch_ms / 1000) as i64 + HUNG_PROBE_WITHHELD_RETRY_SECS)
            );
            // Simulate restart by dropping only the ephemeral episode cache.
            state.lock_hung_probe_states().clear();
            let retry = reconstructed.next_retry_at_epoch.unwrap();
            state.refresh_worker_liveness_at(retry - 1).await.unwrap();
            assert!(state.pop_pending_probe(&run_id).is_none());
            state.refresh_worker_liveness_at(retry).await.unwrap();
            assert!(!state.next_probe_interrupts(&run_id));
            assert!(state.pop_pending_probe(&run_id).is_some());
        }
    }

    #[tokio::test]
    async fn with_the_switch_off_a_yielded_call_that_was_not_backgrounded_is_recovered() {
        use boss_protocol::WorkerEvent;
        let (state, _dir) = test_server_state();
        let (run_id, _item) = seed_hung_worker(&state, "codex");
        super::super::tests::tmux_stub::install_teardown(state.as_ref(), &run_id, 4_194_303);
        for event in [
            WorkerEvent::PreToolUse {
                session_id: "s".into(),
                tool_name: "exec_command".into(),
                tool_input: serde_json::Value::Null,
            },
            WorkerEvent::ToolPoll {
                session_id: "s".into(),
                awaiting_model: true,
            },
        ] {
            state.live_worker_states.apply_hook_event(
                1,
                boss_engine_live_worker_state::HookOrigin {
                    observed_at_ms: Some(946684800000),
                    ..Default::default()
                },
                &event,
            );
        }
        assert_eq!(
            state
                .live_worker_states
                .semantic_progress_for_slot(1)
                .unwrap()
                .tool_condition,
            SemanticToolCondition::Yielded
        );
        state.feature_flags.set("bounded_tool_hang_probe", false).unwrap();
        let now = fail_n_minus_one_probes_and_fail_last_without_observing(&state, &run_id, 1_000).await;
        state.refresh_worker_liveness_at(now).await.unwrap();
        assert_eq!(
            state.work_db.get_execution(&run_id).unwrap().status,
            boss_protocol::ExecutionStatus::Orphaned
        );
        assert!(state.live_worker_states_snapshot().is_empty());
    }

    fn seed_hung_worker_for_item(state: &ServerState, slot_id: u8, item: &str, driver: &str) -> String {
        let execution = state
            .work_db
            .create_execution(
                boss_protocol::CreateExecutionInput::builder()
                    .work_item_id(item)
                    .kind(boss_protocol::ExecutionKind::TaskImplementation)
                    .build(),
            )
            .unwrap();
        let run_id = execution.id;
        state
            .work_db
            .record_execution_launch_config(&run_id, driver, "test-model", None)
            .unwrap();
        state.live_worker_states.register_spawn(
            slot_id,
            run_id.clone(),
            driver,
            0,
            Some(boss_protocol::WorkItemBinding {
                work_item_id: item.to_owned(),
                work_item_name: "hung worker".into(),
                execution_id: run_id.clone(),
            }),
        );
        state
            .live_worker_states
            .set_activity_for_test(slot_id, boss_protocol::WorkerActivity::Working);
        state.live_worker_states.seed_semantic_progress(
            slot_id,
            &SemanticProgressCheckpoint {
                progress_at: "2000-01-01T00:00:00Z".into(),
                tool_condition: SemanticToolCondition::Idle,
                turn_condition: SemanticTurnCondition::InTurn,
            },
        );
        state
            .live_worker_states
            .set_progress_fidelity(slot_id, boss_engine_driver::ProgressFidelity::Rich);
        run_id
    }

    async fn fail_n_minus_one_probes_and_fail_last_without_observing(
        state: &Arc<ServerState>,
        run_id: &str,
        start_now: i64,
    ) -> i64 {
        let mut now = start_now;
        for attempt in 1..MAX_HUNG_PROBE_FAILURES {
            state.refresh_worker_liveness_at(now).await.unwrap();
            let probe = state
                .pop_pending_probe(run_id)
                .unwrap_or_else(|| panic!("attempt {attempt} must queue a probe"));
            state.set_probe_lifecycle_detail(
                &probe.probe_id,
                ProbeDeliveryState::InterruptFailed,
                Some(format!("interrupt attempt {attempt} failed")),
            );
            now += 10;
            state.refresh_worker_liveness_at(now).await.unwrap();
            now += 120;
        }
        state.refresh_worker_liveness_at(now).await.unwrap();
        let last_probe = state.pop_pending_probe(run_id).expect("final probe queued");
        state.set_probe_lifecycle_detail(
            &last_probe.probe_id,
            ProbeDeliveryState::InterruptFailed,
            Some(format!("interrupt attempt {MAX_HUNG_PROBE_FAILURES} failed")),
        );
        now + 10
    }

    #[tokio::test]
    async fn escalation_aborts_if_worker_resumes_before_recovery() {
        let (state, _dir) = test_server_state();
        let (run_id, item) = seed_hung_worker(&state, "grok");
        let now = fail_n_minus_one_probes_and_fail_last_without_observing(&state, &run_id, 1_000).await;

        let mut snapshot = broadcasts::HungWorkerSnapshot::new();
        snapshot.insert(run_id.clone(), (item.clone(), Some("2000-01-01T00:00:00Z".into())));
        let plan = state.plan_hung_wait_probes(&snapshot, now);
        assert_eq!(plan.to_escalate.len(), 1);
        assert_eq!(plan.to_escalate[0].episode_since, "2000-01-01T00:00:00Z");

        // Worker emits fresh progress before escalation executes.
        state.live_worker_states.apply_event(
            1,
            &boss_protocol::WorkerEvent::PostToolUse {
                session_id: "sess".into(),
                tool_name: "Bash".into(),
                tool_input: serde_json::Value::Null,
                tool_response: serde_json::Value::Null,
            },
        );

        assert!(
            !state.escalate_hung_probe_failures(&plan.to_escalate[0], now).await,
            "escalation must abort when the worker is no longer hung for that episode"
        );
        assert!(
            !state.work_db.get_execution(&run_id).unwrap().status.is_terminal(),
            "execution must remain non-terminal after aborted escalation"
        );
        assert!(
            state
                .live_worker_states_snapshot()
                .iter()
                .any(|live| live.run_id == run_id),
            "live worker must remain attached after aborted escalation"
        );
    }

    #[tokio::test]
    async fn aborted_escalation_retries_after_backoff_without_extra_probe() {
        let (state, _dir) = test_server_state();
        let (run_id, item) = seed_hung_worker(&state, "grok");
        let now = fail_n_minus_one_probes_and_fail_last_without_observing(&state, &run_id, 1_000).await;

        let mut snapshot = broadcasts::HungWorkerSnapshot::new();
        snapshot.insert(run_id.clone(), (item.clone(), Some("2000-01-01T00:00:00Z".into())));
        let plan = state.plan_hung_wait_probes(&snapshot, now);
        assert_eq!(plan.to_escalate.len(), 1);

        // Abort the first escalation attempt via a transient hold.
        state.hold_registry.hold(&run_id, Some("transient".into()), now);
        assert!(!state.escalate_hung_probe_failures(&plan.to_escalate[0], now).await);
        state.hold_registry.release(&run_id);

        // Before backoff elapses, neither probe nor escalation fires.
        state.refresh_worker_liveness_at(now + 10).await.unwrap();
        assert_eq!(state.pending_probe_count(&run_id), 0);
        assert!(
            !state.work_db.get_execution(&run_id).unwrap().status.is_terminal(),
            "execution must remain non-terminal after aborted escalation"
        );

        // Once backoff elapses, escalation retries directly without queuing a 4th probe.
        state.refresh_worker_liveness_at(now + 200).await.unwrap();
        assert_eq!(state.pending_probe_count(&run_id), 0);
        let exec = state.work_db.get_execution(&run_id).unwrap();
        assert_eq!(exec.status, boss_protocol::ExecutionStatus::Orphaned);
        let last_error = exec.last_error.as_deref().unwrap_or("");
        assert!(
            last_error.contains("hung-wait probe failed 3 times"),
            "preserved failure count must appear in escalation reason: {last_error}"
        );
    }

    #[tokio::test]
    async fn delivered_probe_dedup_and_failure_counts_survive_restart() {
        let (state, _dir) = test_server_state();
        let (delivered_run, _item1) = seed_hung_worker(&state, "grok");
        let now = boss_engine_utils::epoch_time::now_epoch_secs();

        // Deliver a probe, then wipe all in-memory hung/probe state to simulate a restart.
        state.refresh_worker_liveness_at(now).await.unwrap();
        let probe1 = state.pop_pending_probe(&delivered_run).expect("probe queued");
        state.set_probe_lifecycle(&probe1.probe_id, ProbeDeliveryState::Consumed);

        state.hung_workers.lock().unwrap().clear();
        state.hung_probe_states.lock().unwrap().clear();
        state.pane.probe_lifecycle.lock().unwrap().clear();

        state.refresh_worker_liveness_at(now + 60).await.unwrap();
        assert_eq!(
            state.pending_probe_count(&delivered_run),
            0,
            "delivered probe must stay deduped across engine restart"
        );

        // Same check with kill switch turned off.
        state
            .feature_flags
            .set("hung_wait_probe_retry_escalate", false)
            .unwrap();
        state.hung_workers.lock().unwrap().clear();
        state.hung_probe_states.lock().unwrap().clear();
        state.refresh_worker_liveness_at(now + 120).await.unwrap();
        assert_eq!(
            state.pending_probe_count(&delivered_run),
            0,
            "delivered probe must stay deduped across restart with kill switch off"
        );

        // Re-enable kill switch and verify failed deliveries stay retryable and keep their count.
        state.feature_flags.set("hung_wait_probe_retry_escalate", true).unwrap();
        let product = create_product(&state.work_db);
        let item2 = create_active_chore(&state.work_db, &product, "restarted failed probe");
        let failed_run = seed_hung_worker_for_item(&state, 2, &item2, "grok");

        state.refresh_worker_liveness_at(now).await.unwrap();
        let fail1 = state.pop_pending_probe(&failed_run).expect("first probe queued");
        state.set_probe_lifecycle_detail(
            &fail1.probe_id,
            ProbeDeliveryState::InterruptFailed,
            Some("first failure before restart".into()),
        );

        // Simulate restart right after failure.
        state.hung_workers.lock().unwrap().clear();
        state.hung_probe_states.lock().unwrap().clear();
        state.pane.probe_lifecycle.lock().unwrap().clear();

        // Still within 30s backoff immediately after failure.
        state.refresh_worker_liveness_at(now + 10).await.unwrap();
        assert_eq!(state.pending_probe_count(&failed_run), 0);

        // Past backoff, retry #2 is queued and failure #1 was preserved.
        state.refresh_worker_liveness_at(now + 40).await.unwrap();
        let fail2 = state
            .pop_pending_probe(&failed_run)
            .expect("retry queued after restart");
        state.set_probe_lifecycle_detail(
            &fail2.probe_id,
            ProbeDeliveryState::InterruptFailed,
            Some("second failure".into()),
        );
        state.refresh_worker_liveness_at(now + 50).await.unwrap();

        // Retry #3 triggers escalation because failure #1 survived the restart.
        state.refresh_worker_liveness_at(now + 200).await.unwrap();
        let fail3 = state.pop_pending_probe(&failed_run).expect("third probe queued");
        state.set_probe_lifecycle_detail(
            &fail3.probe_id,
            ProbeDeliveryState::InterruptFailed,
            Some("third failure".into()),
        );
        state.refresh_worker_liveness_at(now + 210).await.unwrap();

        let exec = state.work_db.get_execution(&failed_run).unwrap();
        assert_eq!(exec.status, boss_protocol::ExecutionStatus::Orphaned);
        let last_error = exec.last_error.as_deref().unwrap_or("");
        assert!(
            last_error.contains("first failure before restart"),
            "pre-restart failure reason must be preserved: {last_error}"
        );
    }

    #[tokio::test]
    async fn displaced_consumed_probe_is_not_counted_as_delivery_failure() {
        let (state, _dir) = test_server_state();
        let (run_id, _item) = seed_hung_worker(&state, "grok");

        state.refresh_worker_liveness_at(1_000).await.unwrap();
        // Reserve and mark Consumed, then displace with a later interrupting probe.
        let reserved = state.try_reserve_probe_for_delivery(&run_id, None, 0).unwrap();
        let hung_probe_id = reserved.probe_id.clone();
        state.set_probe_lifecycle(&hung_probe_id, ProbeDeliveryState::Consumed);
        let replacement =
            state.queue_probe_resolving_worker_signal(run_id.clone(), "operator probe".into(), false, true);
        state
            .try_reserve_specific_probe_for_delivery(&run_id, &replacement, None, 0)
            .unwrap();
        assert_eq!(
            state.settle_interrupted_probe_reply(&run_id, &replacement),
            vec![hung_probe_id.clone()]
        );
        let record = state.probe_record(&hung_probe_id).unwrap();
        assert_eq!(record.state, ProbeDeliveryState::Orphaned);
        assert!(record.displaced_by_probe.is_some());

        // Subsequent passes must treat the displaced probe as delivered, never retrying or escalating.
        for now in [1_010, 1_100, 1_500] {
            state.refresh_worker_liveness_at(now).await.unwrap();
        }
        assert_eq!(state.pending_probe_count(&run_id), 0);
        assert!(
            !state.work_db.get_execution(&run_id).unwrap().status.is_terminal(),
            "execution must remain non-terminal after aborted escalation"
        );
    }

    #[tokio::test]
    async fn escalating_one_run_keeps_hung_attention_open_for_hung_sibling() {
        let (state, _dir) = test_server_state();
        let product = create_product(&state.work_db);
        let item = create_active_chore(&state.work_db, &product, "shared owner");
        let run1 = seed_hung_worker_for_item(&state, 1, &item, "grok");
        let run2 = seed_hung_worker_for_item(&state, 2, &item, "grok");

        let mut now = 1_000_i64;
        state.refresh_worker_liveness_at(now).await.unwrap();
        let r2_probe = state.pop_pending_probe(&run2).expect("sibling probe queued");
        state.set_probe_lifecycle(&r2_probe.probe_id, ProbeDeliveryState::Consumed);

        let r1_probe1 = state.pop_pending_probe(&run1).expect("run1 probe 1 queued");
        state.set_probe_lifecycle_detail(
            &r1_probe1.probe_id,
            ProbeDeliveryState::InterruptFailed,
            Some("fail 1".into()),
        );
        now += 10;
        state.refresh_worker_liveness_at(now).await.unwrap();
        now += 120;

        for attempt in 2..=MAX_HUNG_PROBE_FAILURES {
            state.refresh_worker_liveness_at(now).await.unwrap();
            let probe = state.pop_pending_probe(&run1).expect("run1 retry queued");
            state.set_probe_lifecycle_detail(
                &probe.probe_id,
                ProbeDeliveryState::InterruptFailed,
                Some(format!("fail {attempt}")),
            );
            now += 10;
            state.refresh_worker_liveness_at(now).await.unwrap();
            now += 120;
        }

        assert_eq!(
            state.work_db.get_execution(&run1).unwrap().status,
            boss_protocol::ExecutionStatus::Orphaned
        );
        assert!(
            !state.work_db.get_execution(&run2).unwrap().status.is_terminal(),
            "sibling execution must remain non-terminal"
        );
        assert!(
            state
                .work_db
                .list_open_attention_items_of_kind(HUNG_WORKER_ATTENTION_KIND)
                .unwrap()
                .iter()
                .any(|a| a.work_item_id.as_deref() == Some(item.as_str())),
            "hung_worker attention must remain open while a sibling run is still hung"
        );
    }

    #[tokio::test]
    async fn kill_switch_off_disables_retry_and_escalation() {
        let (state, _dir) = test_server_state();
        state
            .feature_flags
            .set("hung_wait_probe_retry_escalate", false)
            .unwrap();
        let (run_id, _item) = seed_hung_worker(&state, "grok");

        state.refresh_worker_liveness_at(1_000).await.unwrap();
        let probe1 = state.pop_pending_probe(&run_id).expect("initial probe queued");
        state.set_probe_lifecycle_detail(
            &probe1.probe_id,
            ProbeDeliveryState::InterruptFailed,
            Some("delivery failed".into()),
        );

        for now in [1_010, 1_100, 1_500, 2_000] {
            state.refresh_worker_liveness_at(now).await.unwrap();
            assert_eq!(
                state.pending_probe_count(&run_id),
                0,
                "kill switch off must suppress retries"
            );
        }
        assert!(
            !state.work_db.get_execution(&run_id).unwrap().status.is_terminal(),
            "execution must remain non-terminal after aborted escalation"
        );
    }

    #[tokio::test]
    async fn a_run_waiting_on_a_provider_limit_gets_no_hang_prompt_until_the_provider_answers() {
        let (state, _dir) = test_server_state();
        let (run_id, _item) = seed_hung_worker(&state, "grok");
        let refusal = boss_provider_stall::Refusal {
            driver: "grok",
            tool_ended_at: None,
            retry_after_secs: None,
            now: 1_000,
        };
        state.work_db.observe_provider_refusal(&run_id, refusal).unwrap();

        state.refresh_worker_liveness_at(1_000).await.unwrap();
        assert_eq!(state.pending_probe_count(&run_id), 0);

        state.work_db.settle_provider_stall(&run_id, None, true).unwrap();
        state.refresh_worker_liveness_at(1_010).await.unwrap();
        assert_eq!(state.pending_probe_count(&run_id), 1);
    }

    #[tokio::test]
    async fn held_run_is_not_escalated_at_failure_cap() {
        let (state, _dir) = test_server_state();
        let (run_id, item) = seed_hung_worker(&state, "grok");
        let now = fail_n_minus_one_probes_and_fail_last_without_observing(&state, &run_id, 1_000).await;

        state.hold_registry.hold(&run_id, Some("inspecting".into()), now);
        let mut snapshot = broadcasts::HungWorkerSnapshot::new();
        snapshot.insert(run_id.clone(), (item.clone(), Some("2000-01-01T00:00:00Z".into())));

        let plan1 = state.plan_hung_wait_probes(&snapshot, now);
        assert!(plan1.to_escalate.is_empty(), "held run must not escalate at cap");
        assert!(
            plan1.to_probe.is_empty(),
            "held run must not queue an extra probe at cap"
        );

        // Subsequent pass while still held also stays idle without queuing another probe.
        let plan2 = state.plan_hung_wait_probes(&snapshot, now + 300);
        assert!(plan2.to_escalate.is_empty());
        assert!(plan2.to_probe.is_empty());
        assert!(
            !state.work_db.get_execution(&run_id).unwrap().status.is_terminal(),
            "execution must remain non-terminal after aborted escalation"
        );
    }
}
