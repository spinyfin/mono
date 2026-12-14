//! A hung warning asks for an explicit wait without interrupting a live tool.

use super::probes::{ProbeOrigin, QueueOptions};
use super::*;
use boss_dispatch_events::{DispatchEvent, Outcome, Stage};
use boss_engine_runtime::stale_worker_sweep::{
    StaleWorkerReaper, WedgedWorkerRecoveryDeps, WedgedWorkerRecoveryReport, recover_wedged_worker,
};
use boss_engine_storage_values::attention_kinds::HUNG_WORKER_ATTENTION_KIND;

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
    escalated: bool,
    logged_suppression_for_probe: Option<String>,
}

impl HungProbeEpisodeState {
    fn new(hung_since: String) -> Self {
        Self::builder().hung_since(hung_since).build()
    }
}

pub(super) struct HungProbePlan {
    pub(super) to_probe: Vec<(String, String, String)>,
    pub(super) to_escalate: Vec<(String, String, u32, Vec<String>)>,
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

    pub(super) fn plan_hung_wait_probes(
        &self,
        snapshot: &broadcasts::HungWorkerSnapshot,
        now_epoch_secs: i64,
    ) -> HungProbePlan {
        let retry_escalate_enabled = self.feature_flags.is_enabled("hung_wait_probe_retry_escalate");
        let mut states = self.lock_hung_probe_states();
        states.retain(|run, _| snapshot.get(run).is_some_and(|(_, since)| since.is_some()));

        let mut to_probe = Vec::new();
        let mut to_escalate = Vec::new();

        for (run, (item, since)) in snapshot {
            let Some(since) = since else {
                continue;
            };
            let entry = states
                .entry(run.clone())
                .or_insert_with(|| HungProbeEpisodeState::new(since.clone()));
            if entry.hung_since != *since {
                *entry = HungProbeEpisodeState::new(since.clone());
            }
            if entry.escalated {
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
                    Some(record) if record.state.is_delivered() || record.state == ProbeDeliveryState::Unconfirmed => {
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
                                entry.escalated = true;
                                to_escalate.push((
                                    run.clone(),
                                    item.clone(),
                                    entry.failed_attempts,
                                    entry.failure_reasons.clone(),
                                ));
                            }
                            continue;
                        }
                        let backoff = hung_probe_retry_backoff_secs(entry.failed_attempts);
                        entry.next_retry_at_epoch = Some(now_epoch_secs + backoff);
                    }
                    Some(_) | None => {
                        entry.attempt = ProbeAttempt::Idle;
                        entry.logged_suppression_for_probe = None;
                    }
                }
            }

            if entry.attempt != ProbeAttempt::Idle || entry.escalated {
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
                Outcome::Skipped,
                "suppressed: worker resumed or is covered by a wait/hold",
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
        let interrupt = self.feature_flags.is_enabled("hung_wait_probe_interrupt")
            && self.run_mid_turn_pane_input(run) == boss_engine_driver::MidTurnPaneInput::Rejects;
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
        run: &str,
        item: &str,
        failed_attempts: u32,
        failure_reasons: &[String],
        now_epoch_secs: i64,
    ) -> bool {
        if self.hold_registry.is_held(run) {
            return false;
        }
        let Ok(execution) = self.work_db.get_execution(run) else {
            return false;
        };
        if execution.status.is_terminal() {
            return false;
        }
        let Some(state) = self
            .live_worker_states_snapshot()
            .into_iter()
            .find(|state| state.run_id == run)
        else {
            return false;
        };
        let joined_reasons = failure_reasons.join("; ");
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
            return false;
        }
        let owner = self.work_db.owning_work_item_id(item);
        let _ = self
            .work_db
            .resolve_external_tracker_attention(&owner, HUNG_WORKER_ATTENTION_KIND);
        self.dispatch_events
            .emit(
                DispatchEvent::new(Stage::ExecutionLivenessReconcile, Outcome::Ok, run)
                    .with_work_item(item)
                    .with_details(serde_json::json!({
                        "action": "hung_wait_probe",
                        "escalated": true,
                        "failed_attempts": failed_attempts,
                        "failure_reasons": failure_reasons,
                        "reason": reason,
                    })),
            )
            .await;
        true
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
        self.record_hung_probe(run, item, Some(probe_id), status, &reason).await;
    }

    async fn record_hung_probe(&self, run: &str, item: &str, probe_id: Option<&str>, outcome: Outcome, reason: &str) {
        self.dispatch_events
            .emit(
                DispatchEvent::new(Stage::ExecutionLivenessReconcile, outcome, run)
                    .with_work_item(item)
                    .with_details(serde_json::json!({
                        "action": "hung_wait_probe", "probe_id": probe_id, "reason": reason,
                    })),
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
        // Restart loses the snapshot but retains the warning in the DB.
        state.hung_workers.lock().unwrap().clear();
        state.refresh_worker_liveness().await.unwrap();
        assert_eq!(state.pending_probe_count("run"), 1);
        let probe = state.pop_pending_probe("run").unwrap();
        assert!(probe.text.contains("propose wait"));
        assert!(
            probe.interrupt,
            "Grok rejects mid-turn pane input, so a hung-wait probe must interrupt"
        );
        assert_eq!(
            state.probe_record(&probe.probe_id).unwrap().state,
            ProbeDeliveryState::Queued
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let events = boss_dispatch_reader::read_current(&state.dispatch_event_root)
                    .unwrap()
                    .events;
                if events.iter().any(|event| {
                    event.details["action"] == "hung_wait_probe"
                        && event.details["probe_id"] == probe.probe_id
                        && event.details["reason"].as_str().unwrap().contains("NoSlotMapping")
                }) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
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
        let run_id = crate::app::tests::execution_id_with_driver(state, Some(driver));
        let item = state.work_db.get_execution(&run_id).unwrap().work_item_id;
        state.live_worker_states.register_spawn(
            1,
            run_id.clone(),
            driver,
            0,
            Some(boss_protocol::WorkItemBinding {
                work_item_id: item.clone(),
                work_item_name: "hung worker".into(),
                execution_id: run_id.clone(),
            }),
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
}
