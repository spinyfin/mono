//! Live ACP worker sessions owned by this engine process.
//!
//! A driver opts a run into ACP control by returning
//! [`boss_engine_driver::AcpWorkerLaunch`] from
//! [`boss_engine_driver::AgentDriver::acp_worker_launch`]. The engine then
//! attaches one [`AcpWorkerController`] per run here, and every probe,
//! interrupt, stop, and restart-takeover path resolves the controller through
//! this registry rather than through a terminal.
//!
//! The registry is deliberately transport-only: it knows nothing about a
//! concrete agent runtime. Session configuration, journal/usage locations, and
//! runtime-specific assertions all come from the driver's launch descriptor.

use std::collections::{HashMap, HashSet};
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use boss_engine_acp_worker::{AcpControllerTuning, AcpStopReason, AcpTurnOutcome, AcpWorkerController};
use boss_engine_driver::{AcpWorkerLaunch, StopDelivery};
use boss_protocol::{ProbeDeliveryState, ProbeResumeEvidence};
use serde::{Deserialize, Serialize};

use super::probes::{ProbeDispatchOutcome, ProbeRequeueOutcome};
use super::worker_events::MAX_CONSECUTIVE_MAX_TOKENS_CONTINUATIONS;

/// Unique `(session_id, message_id, part_id)` key for one step-finish record in
/// an ACP runtime's `usage.jsonl` sidecar.
type UsageRecordKey = (String, String, String);

#[derive(Debug, Deserialize, bon::Builder)]
#[builder(on(String, into))]
struct UsageJsonlRecord {
    session_id: String,
    message_id: String,
    part_id: String,
    #[serde(default)]
    finish_reason: Option<String>,
    #[serde(default)]
    #[builder(default)]
    is_subagent: bool,
    #[serde(default)]
    #[builder(default)]
    is_compaction: bool,
}

/// Read all existing root-session, non-subagent, non-compaction usage keys so
/// restart takeover does not misattribute pre-restart truncations to a later
/// post-restart turn.
fn seed_usage_keys(path: &Path, root_session_id: &str) -> HashSet<UsageRecordKey> {
    let mut seen = HashSet::new();
    let Ok(file) = std::fs::File::open(path) else {
        return seen;
    };
    for line in std::io::BufReader::new(file).lines().map_while(Result::ok) {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<UsageJsonlRecord>(&line) else {
            continue;
        };
        if record.session_id == root_session_id && !record.is_subagent && !record.is_compaction {
            seen.insert((record.session_id, record.message_id, record.part_id));
        }
    }
    seen
}

/// Persisted per-run ACP turn correlation state stored beside the host journal
/// so restart takeover preserves the consecutive-truncation budget and the
/// exact set of `usage.jsonl` keys already consumed by completed turns without
/// discarding an adopted in-flight turn's usage evidence.
#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedAcpTurnState {
    session_id: String,
    consecutive_max_tokens: u8,
    last_handled_seq: u64,
    seen_usage_keys: Vec<UsageRecordKey>,
}

fn acp_turn_state_path(launch: &AcpWorkerLaunch) -> PathBuf {
    let base = launch.journal_path.as_deref().unwrap_or(&launch.socket_path);
    let mut name = base
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| std::ffi::OsString::from("acp"));
    name.push(".turn-state.json");
    base.with_file_name(name)
}

fn load_persisted_turn_state(launch: &AcpWorkerLaunch, root_session_id: &str) -> Option<PersistedAcpTurnState> {
    let path = acp_turn_state_path(launch);
    let bytes = std::fs::read(&path).ok()?;
    let state: PersistedAcpTurnState = serde_json::from_slice(&bytes).ok()?;
    (state.session_id == root_session_id).then_some(state)
}

fn save_persisted_turn_state(launch: &AcpWorkerLaunch, state: &PersistedAcpTurnState) {
    let path = acp_turn_state_path(launch);
    let Ok(bytes) = serde_json::to_vec(state) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn reconstruct_consecutive_from_replay(turns: &[AcpTurnOutcome]) -> u8 {
    let mut consecutive: u8 = 0;
    for turn in turns.iter().rev() {
        if turn.stop_reason.is_max_tokens() {
            consecutive = consecutive.saturating_add(1);
        } else {
            break;
        }
    }
    consecutive
}

fn peek_usage_truncation(path: &Path, root_session_id: &str, seen: &HashSet<UsageRecordKey>) -> bool {
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut last_new_finish_reason: Option<String> = None;
    for line in std::io::BufReader::new(file).lines().map_while(Result::ok) {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<UsageJsonlRecord>(&line) else {
            continue;
        };
        if record.session_id != root_session_id || record.is_subagent || record.is_compaction {
            continue;
        }
        let key = (record.session_id, record.message_id, record.part_id);
        if !seen.contains(&key) {
            last_new_finish_reason = record.finish_reason;
        }
    }
    last_new_finish_reason.as_deref() == Some("length")
}

/// Outcome of recording one completed ACP turn against the run's truncation
/// budget and `usage.jsonl` sidecar.
pub(crate) struct AcpTurnTruncationDecision {
    pub(crate) truncated: bool,
    pub(crate) truncation_source: &'static str,
    pub(crate) consecutive: u8,
}

/// One live ACP worker session plus the bounded-continuation and usage-key
/// correlation state the event pump mutates as turns complete.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct AcpWorkerEntry {
    pub(crate) controller: AcpWorkerController,
    pub(crate) launch: AcpWorkerLaunch,
    /// Stop transport recorded when the session attached. Used as fallback if
    /// the execution's driver is not registered in the default global registry.
    stop_delivery: StopDelivery,
    /// Consecutive truncated turns in the current turn sequence. Reset by any
    /// non-truncated completion.
    #[builder(default)]
    consecutive_max_tokens: u8,
    /// Highest `boss-agent-host` journal seq already processed by
    /// `record_turn_completed`.
    #[builder(default)]
    last_handled_seq: u64,
    /// Root-session `usage.jsonl` keys already consumed by completed turns so a
    /// later normal turn never inherits a previous turn's `finish_reason`.
    #[builder(default)]
    seen_usage_keys: HashSet<UsageRecordKey>,
    /// Highest journal/ingress seq observed on `WorkerEvent::Stop` for this run.
    #[builder(default)]
    last_stop_boundary_seq: u64,
    /// Set while a bounded `max_tokens` continuation owns the next turn so
    /// the truncated turn's journal `Stop` defers unfinished-run handling.
    continuation_owning_turn_seq: Option<u64>,
    /// Set when `handle_acp_turn_completed` flushed a queued probe over the
    /// socket before the prior turn's journal `Stop` arrived.
    socket_probe_pending_boundary_seq: Option<u64>,
    /// Dropping this sender signals the ACP event pump task to exit cleanly.
    pump_shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

impl AcpWorkerEntry {
    fn persist_snapshot(&self, root_session_id: &str) -> (AcpWorkerLaunch, PersistedAcpTurnState) {
        let mut keys: Vec<UsageRecordKey> = self.seen_usage_keys.iter().cloned().collect();
        keys.sort();
        (
            self.launch.clone(),
            PersistedAcpTurnState {
                session_id: root_session_id.to_owned(),
                consecutive_max_tokens: self.consecutive_max_tokens,
                last_handled_seq: self.last_handled_seq,
                seen_usage_keys: keys,
            },
        )
    }
}

/// Process-wide map of execution id to live ACP worker controller.
#[derive(Default)]
pub(crate) struct AcpWorkerRegistry {
    entries: Mutex<HashMap<String, AcpWorkerEntry>>,
}

impl AcpWorkerRegistry {
    /// Install a freshly connected/taken-over controller. Returns `false`
    /// without replacing anything when the run already has a controller, so
    /// concurrent spawn/readoption paths cannot stomp a live session.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn insert(
        &self,
        run_id: &str,
        launch: AcpWorkerLaunch,
        controller: AcpWorkerController,
        stop_delivery: StopDelivery,
        consecutive_max_tokens: u8,
        last_handled_seq: u64,
        seen_usage_keys: HashSet<UsageRecordKey>,
        pump_shutdown: tokio::sync::oneshot::Sender<()>,
    ) -> bool {
        let snapshot = {
            let mut entries = self.entries.lock().expect("acp worker registry mutex poisoned");
            if entries.contains_key(run_id) {
                return false;
            }
            let root_session_id = controller.session_info().session_id.clone();
            let entry = AcpWorkerEntry::builder()
                .controller(controller)
                .launch(launch)
                .stop_delivery(stop_delivery)
                .consecutive_max_tokens(consecutive_max_tokens)
                .last_handled_seq(last_handled_seq)
                .seen_usage_keys(seen_usage_keys)
                .pump_shutdown(pump_shutdown)
                .build();
            let snapshot = entry.persist_snapshot(&root_session_id);
            entries.insert(run_id.to_owned(), entry);
            snapshot
        };
        save_persisted_turn_state(&snapshot.0, &snapshot.1);
        true
    }

    pub(crate) fn controller(&self, run_id: &str) -> Option<AcpWorkerController> {
        self.entries
            .lock()
            .expect("acp worker registry mutex poisoned")
            .get(run_id)
            .map(|entry| entry.controller.clone())
    }

    /// `(run id, throttle sidecar path)` for every live worker whose runtime
    /// records HTTP `429` retry telemetry.
    pub(crate) fn throttle_sources(&self) -> Vec<(String, PathBuf)> {
        self.entries
            .lock()
            .expect("acp worker registry mutex poisoned")
            .iter()
            .filter_map(|(run_id, entry)| Some((run_id.clone(), entry.launch.throttle_events_path()?)))
            .collect()
    }

    /// Run ids of throttle-telemetry workers with a prompt turn in flight. A
    /// controller that lost its host keeps its unanswered prompt, so only a
    /// connected one counts.
    pub(crate) fn throttle_executing(&self) -> Vec<String> {
        self.entries
            .lock()
            .expect("acp worker registry mutex poisoned")
            .iter()
            .filter(|(_, entry)| {
                let status = entry.controller.status();
                entry.launch.throttle_events_path().is_some() && status.connected && status.busy
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub(crate) fn contains(&self, run_id: &str) -> bool {
        self.entries
            .lock()
            .expect("acp worker registry mutex poisoned")
            .contains_key(run_id)
    }

    pub(crate) fn remove(&self, run_id: &str) -> Option<(AcpWorkerController, AcpWorkerLaunch, StopDelivery)> {
        self.entries
            .lock()
            .expect("acp worker registry mutex poisoned")
            .remove(run_id)
            .map(|entry| {
                drop(entry.pump_shutdown);
                (entry.controller, entry.launch, entry.stop_delivery)
            })
    }

    /// Consume any new root-session, non-subagent, non-compaction records in
    /// `usage.jsonl`, update `consecutive_max_tokens` and `last_handled_seq`,
    /// persist the turn state, and return the truncation decision.
    ///
    /// Returns `None` if the run is not registered or if `outcome_seq` was
    /// already processed.
    pub(crate) fn record_turn_completed(
        &self,
        run_id: &str,
        root_session_id: &str,
        outcome_seq: u64,
        stop_reason: &AcpStopReason,
    ) -> Option<AcpTurnTruncationDecision> {
        let (decision, snapshot) = {
            let mut entries = self.entries.lock().expect("acp worker registry mutex poisoned");
            let entry = entries.get_mut(run_id)?;
            if outcome_seq != 0 && outcome_seq <= entry.last_handled_seq {
                return None;
            }
            let usage_truncated = if let Some(path) = entry.launch.usage_jsonl_path.as_deref()
                && let Ok(file) = std::fs::File::open(path)
            {
                let mut last_new_finish_reason: Option<String> = None;
                for line in std::io::BufReader::new(file).lines().map_while(Result::ok) {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let Ok(record) = serde_json::from_str::<UsageJsonlRecord>(&line) else {
                        continue;
                    };
                    if record.session_id != root_session_id || record.is_subagent || record.is_compaction {
                        continue;
                    }
                    let key = (record.session_id, record.message_id, record.part_id);
                    if entry.seen_usage_keys.insert(key) {
                        last_new_finish_reason = record.finish_reason;
                    }
                }
                last_new_finish_reason.as_deref() == Some("length")
            } else {
                false
            };
            let (truncated, truncation_source) = if stop_reason.is_max_tokens() {
                (true, "acp_stop_reason")
            } else if *stop_reason == AcpStopReason::EndTurn && usage_truncated {
                (true, "usage_finish_reason")
            } else {
                (false, "none")
            };
            entry.consecutive_max_tokens = if truncated {
                entry.consecutive_max_tokens.saturating_add(1)
            } else {
                0
            };
            entry.last_handled_seq = entry.last_handled_seq.max(outcome_seq);
            if !truncated {
                entry.continuation_owning_turn_seq = None;
            }
            let decision = AcpTurnTruncationDecision {
                truncated,
                truncation_source,
                consecutive: entry.consecutive_max_tokens,
            };
            let snapshot = entry.persist_snapshot(root_session_id);
            (decision, snapshot)
        };
        save_persisted_turn_state(&snapshot.0, &snapshot.1);
        Some(decision)
    }

    pub(crate) fn claim_continuation_turn(&self, run_id: &str, turn_seq: u64) {
        let mut entries = self.entries.lock().expect("acp worker registry mutex poisoned");
        if let Some(entry) = entries.get_mut(run_id) {
            if turn_seq != 0 && entry.last_stop_boundary_seq >= turn_seq {
                entry.continuation_owning_turn_seq = None;
            } else {
                entry.continuation_owning_turn_seq = Some(turn_seq);
            }
        }
    }

    pub(crate) fn clear_continuation_turn(&self, run_id: &str) {
        let mut entries = self.entries.lock().expect("acp worker registry mutex poisoned");
        if let Some(entry) = entries.get_mut(run_id) {
            entry.continuation_owning_turn_seq = None;
        }
    }

    /// True when the arriving `WorkerEvent::Stop` belongs to a truncated ACP
    /// turn whose bounded continuation owns the next turn, so ordinary
    /// unfinished-run handling (finalization / `PROBE_NO_PR` auto-nudge) must
    /// be deferred.
    pub(crate) fn consume_continuation_boundary(
        &self,
        run_id: &str,
        boundary_seq: Option<u64>,
        stop_reason: Option<boss_protocol::StopReason>,
        can_auto_continue: bool,
    ) -> bool {
        let mut entries = self.entries.lock().expect("acp worker registry mutex poisoned");
        let Some(entry) = entries.get_mut(run_id) else {
            return false;
        };
        if let Some(turn_seq) = entry.continuation_owning_turn_seq {
            if boundary_seq.is_some_and(|seq| turn_seq != 0 && seq > turn_seq) {
                entry.continuation_owning_turn_seq = None;
            } else {
                entry.continuation_owning_turn_seq = None;
                return true;
            }
        }
        if can_auto_continue && entry.consecutive_max_tokens < MAX_CONSECUTIVE_MAX_TOKENS_CONTINUATIONS {
            let truncated = stop_reason.is_none_or(|reason| reason == boss_protocol::StopReason::Completed)
                && entry.launch.usage_jsonl_path.as_deref().is_some_and(|path| {
                    peek_usage_truncation(
                        path,
                        &entry.controller.session_info().session_id,
                        &entry.seen_usage_keys,
                    )
                });
            if truncated {
                return true;
            }
        }
        false
    }

    pub(crate) fn arm_socket_probe_boundary(&self, run_id: &str, prior_turn_seq: u64) {
        let mut entries = self.entries.lock().expect("acp worker registry mutex poisoned");
        if let Some(entry) = entries.get_mut(run_id)
            && (prior_turn_seq == 0 || entry.last_stop_boundary_seq < prior_turn_seq)
        {
            entry.socket_probe_pending_boundary_seq = Some(prior_turn_seq);
        }
    }

    pub(crate) fn clear_socket_probe_boundary(&self, run_id: &str) {
        let mut entries = self.entries.lock().expect("acp worker registry mutex poisoned");
        if let Some(entry) = entries.get_mut(run_id) {
            entry.socket_probe_pending_boundary_seq = None;
        }
    }

    /// True when the arriving `WorkerEvent::Stop` is the lagging journal
    /// boundary of a turn whose socket completion already flushed the next
    /// queued probe, so this `Stop` must neither consume the new probe's claim
    /// nor finalize the run.
    pub(crate) fn consume_socket_probe_boundary(&self, run_id: &str, boundary_seq: Option<u64>) -> bool {
        let mut entries = self.entries.lock().expect("acp worker registry mutex poisoned");
        let Some(entry) = entries.get_mut(run_id) else {
            return false;
        };
        let Some(prior_turn_seq) = entry.socket_probe_pending_boundary_seq else {
            return false;
        };
        if boundary_seq.is_some_and(|seq| prior_turn_seq != 0 && seq > prior_turn_seq) {
            entry.socket_probe_pending_boundary_seq = None;
            return false;
        }
        entry.socket_probe_pending_boundary_seq = None;
        true
    }

    pub(crate) fn note_stop_boundary_observed(&self, run_id: &str, boundary_seq: Option<u64>) {
        let Some(seq) = boundary_seq else {
            return;
        };
        let mut entries = self.entries.lock().expect("acp worker registry mutex poisoned");
        if let Some(entry) = entries.get_mut(run_id) {
            entry.last_stop_boundary_seq = entry.last_stop_boundary_seq.max(seq);
        }
    }
}

impl super::ServerState {
    fn resolved_acp_stop_delivery(&self, run_id: &str, fallback: StopDelivery) -> StopDelivery {
        self.work_db
            .get_execution_driver_slug(run_id)
            .ok()
            .flatten()
            .and_then(|slug| {
                boss_engine_driver::DriverRegistry::shared()
                    .get_for_guard(&slug)
                    .cloned()
            })
            .map(|driver| driver.stop())
            .unwrap_or(fallback)
    }

    /// Connect to a freshly spawned `boss-agent-host`, establish the ACP
    /// session, subscribe to its event stream, and deliver the initial brief
    /// deterministically (waiting for the host journal to accept it).
    pub(crate) async fn start_acp_worker_session(
        &self,
        run_id: &str,
        launch: AcpWorkerLaunch,
        initial_prompt: String,
    ) -> Result<(), String> {
        if self.acp_workers.contains(run_id) {
            return Ok(());
        }
        let Some(peer_pid) = launch.peer_pid else {
            return Err(format!("ACP worker launch for run {run_id} has no boss-agent-host pid"));
        };
        let endpoint = launch.endpoint(peer_pid);
        let controller = AcpWorkerController::connect_and_initialize(
            &endpoint,
            &launch.session_config,
            AcpControllerTuning::default(),
        )
        .await
        .map_err(|error| format!("connecting ACP worker session for {run_id}: {error}"))?;

        let stop_delivery = self.resolved_acp_stop_delivery(run_id, StopDelivery::AcpClose);
        let seen_usage_keys = launch
            .usage_jsonl_path
            .as_deref()
            .map(|path| seed_usage_keys(path, &controller.session_info().session_id))
            .unwrap_or_default();
        let last_handled_seq = controller.last_seq();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();

        if !self.acp_workers.insert(
            run_id,
            launch,
            controller.clone(),
            stop_delivery,
            0,
            last_handled_seq,
            seen_usage_keys,
            shutdown_tx,
        ) {
            controller.disconnect().await;
            return Ok(());
        }
        self.start_acp_event_pump(run_id, controller.clone(), shutdown_rx);

        let dispatch_result = match controller.send_brief(initial_prompt).await {
            Ok(mut prompt) => prompt
                .wait_dispatched()
                .await
                .map(|_| ())
                .map_err(|error| format!("initial brief for ACP worker {run_id} was not dispatched: {error}")),
            Err(error) => Err(format!("sending initial brief to ACP worker {run_id}: {error}")),
        };
        if let Err(error) = dispatch_result {
            self.acp_workers.remove(run_id);
            controller.disconnect().await;
            return Err(error);
        }
        tracing::info!(run_id, "ACP worker session initialized and initial brief dispatched");
        Ok(())
    }

    /// Re-attach to a surviving `boss-agent-host` after an engine restart.
    ///
    /// No prompt is sent: takeover replays the host journal, reconstructs any
    /// in-flight `session/prompt`, and resumes single-flight control without
    /// interrupting the worker. Replayed completed turns and pre-restart
    /// `usage.jsonl` entries are deliberately seeded as already seen so they
    /// are not fed to the max-token continuation path.
    pub(crate) async fn readopt_acp_worker_session(
        &self,
        run_id: &str,
        launch: AcpWorkerLaunch,
        fallback_peer_pid: Option<libc::pid_t>,
    ) -> Result<(), String> {
        if self.acp_workers.contains(run_id) {
            return Ok(());
        }
        let peer_pid = launch
            .peer_pid
            .or(fallback_peer_pid)
            .ok_or_else(|| format!("ACP readoption for run {run_id} has no live boss-agent-host pid"))?;
        let plan = boss_engine_runtime::worker_readoption::acp_worker_takeover(&launch, peer_pid);
        let controller = AcpWorkerController::takeover(&plan.endpoint, &plan.takeover, AcpControllerTuning::default())
            .await
            .map_err(|error| format!("taking over ACP worker session for {run_id}: {error}"))?;

        let stop_delivery = self.resolved_acp_stop_delivery(run_id, StopDelivery::AcpClose);
        let root_session_id = controller.session_info().session_id.clone();
        let (consecutive_max_tokens, last_handled_seq, seen_usage_keys, unhandled_replayed_turns) =
            if let Some(persisted) = load_persisted_turn_state(&launch, &root_session_id) {
                let unhandled = controller
                    .replay_completed_turns()
                    .iter()
                    .filter(|turn| turn.seq > persisted.last_handled_seq)
                    .cloned()
                    .collect::<Vec<_>>();
                (
                    persisted.consecutive_max_tokens,
                    persisted.last_handled_seq,
                    persisted.seen_usage_keys.into_iter().collect(),
                    unhandled,
                )
            } else {
                let consecutive = reconstruct_consecutive_from_replay(controller.replay_completed_turns());
                let last_seq = controller
                    .replay_completed_turns()
                    .last()
                    .map(|turn| turn.seq)
                    .unwrap_or(0);
                // Without a persisted usage boundary, never mark usage keys as
                // consumed while an adopted turn is still in flight — its
                // `finish_reason == "length"` record may already be on disk.
                let seen = if controller.is_busy() {
                    HashSet::new()
                } else {
                    launch
                        .usage_jsonl_path
                        .as_deref()
                        .map(|path| seed_usage_keys(path, &root_session_id))
                        .unwrap_or_default()
                };
                (consecutive, last_seq, seen, Vec::new())
            };
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();

        if !self.acp_workers.insert(
            run_id,
            launch,
            controller.clone(),
            stop_delivery,
            consecutive_max_tokens,
            last_handled_seq,
            seen_usage_keys,
            shutdown_tx,
        ) {
            controller.disconnect().await;
            return Ok(());
        }
        self.start_acp_event_pump(run_id, controller.clone(), shutdown_rx);
        for turn in unhandled_replayed_turns {
            self.handle_acp_turn_completed(run_id, &controller, turn).await;
        }
        tracing::info!(run_id, "ACP worker session taken over after engine restart");
        Ok(())
    }

    /// Graceful ACP stop: `session/close` before the process-group reap for a
    /// driver declaring [`StopDelivery::AcpClose`]. Controllers belonging to
    /// any other driver are simply disconnected so teardown leaves no client
    /// socket behind.
    pub(crate) async fn close_acp_worker_session(&self, run_id: &str) {
        let Some((controller, _launch, fallback_stop)) = self.acp_workers.remove(run_id) else {
            return;
        };
        let stop = self.resolved_acp_stop_delivery(run_id, fallback_stop);
        if stop == StopDelivery::AcpClose {
            match controller.close().await {
                Ok(outcome) => {
                    tracing::info!(run_id, ?outcome, "ACP worker session closed before process reap");
                }
                Err(error) => {
                    tracing::warn!(run_id, %error, "ACP session/close failed; proceeding to process reap");
                }
            }
        } else {
            controller.disconnect().await;
        }
    }

    /// True when the run uses ACP probe delivery — either because an ACP
    /// controller is currently attached or because the run's driver declares
    /// [`boss_engine_driver::ProbeDelivery::AcpPrompt`]. Callers fail closed
    /// (leave the probe queued) when this is true but the controller is missing
    /// rather than falling back to terminal keystrokes.
    pub(crate) fn acp_probe_declared(&self, run_id: &str) -> bool {
        self.acp_workers.contains(run_id)
            || boss_engine_completion::driver_transcript::driver_for_spawned_execution(&self.work_db, run_id)
                .is_some_and(|driver| driver.probe() == boss_engine_driver::ProbeDelivery::AcpPrompt)
    }

    /// True when the run uses ACP interruption — either because an ACP
    /// controller is currently attached or because the run's driver declares
    /// [`boss_engine_driver::InterruptDelivery::AcpCancel`].
    pub(crate) fn acp_interrupt_declared(&self, run_id: &str) -> bool {
        self.acp_workers.contains(run_id)
            || boss_engine_completion::driver_transcript::driver_for_spawned_execution(&self.work_db, run_id)
                .is_some_and(|driver| driver.interrupt() == boss_engine_driver::InterruptDelivery::AcpCancel)
    }

    /// Deliver the next queued non-interrupting probe through the run's ACP
    /// controller.
    ///
    /// Single-flight discipline: when an ACP turn is currently active, the
    /// probe stays queued in Boss's pending queue until the turn finishes (and
    /// the ACP event pump flushes it at that turn boundary). That avoids
    /// misattributing the in-flight turn's completion as the probe's reply and
    /// preserves deadline/withdrawal/interrupt preemption while waiting.
    ///
    /// When the session is idle, the prompt is sent via `session/prompt` and
    /// awaited until `boss-agent-host` durably journals it (`wait_dispatched`),
    /// confirming deterministic delivery with zero terminal keystrokes.
    pub(super) async fn deliver_queued_probe_via_acp(
        &self,
        run_id: &str,
        success_message: &'static str,
    ) -> ProbeDispatchOutcome {
        let Some(controller) = self.acp_workers.controller(run_id) else {
            tracing::warn!(
                run_id,
                "ACP probe delivery refused: driver declares ACP prompts but no controller is attached; \
                 leaving the probe queued",
            );
            return ProbeDispatchOutcome::PostureRefused;
        };
        if controller.is_busy() {
            tracing::debug!(
                run_id,
                "ACP probe deferred: a turn is already in flight; leaving probe queued for the turn boundary",
            );
            return ProbeDispatchOutcome::PostureRefused;
        }
        let (transcript_path, offset_bytes) = super::worker_events::transcript_offset_for_run(self, run_id).await;
        let Some(probe) = self.try_reserve_probe_for_delivery(run_id, transcript_path, offset_bytes) else {
            return ProbeDispatchOutcome::RacedToEmpty;
        };
        let probe_id = probe.probe_id.clone();
        let deadline = probe.deadline;
        if let Err(error) = self.prepare_wait_resume_write(run_id, &probe_id) {
            tracing::info!(run_id, %probe_id, %error, "wait fallback no longer eligible before ACP delivery");
            self.release_wait_resume_preflight(run_id, probe, &format!("{error:#}"));
            return ProbeDispatchOutcome::NotADeliveryBoundary;
        }
        self.set_probe_lifecycle(&probe_id, ProbeDeliveryState::Injected);
        self.mark_probe_written_in_memory(&probe_id);
        let dispatch_result = match controller
            .enqueue_prompt(probe.text.clone(), boss_engine_acp_worker::PromptPriority::Normal)
            .await
        {
            Ok(mut handle) => {
                let acp_prompt_id = handle.prompt_id();
                match tokio::time::timeout_at(deadline, handle.wait_dispatched()).await {
                    Ok(Ok(_)) => Ok(acp_prompt_id),
                    Ok(Err(error)) => Err(format!("ACP session/prompt dispatch failed: {error}")),
                    Err(_) => match controller.withdraw_prompt(acp_prompt_id).await {
                        Ok(true) => {
                            self.record_wait_resume_probe(&probe_id, "queued", "ACP prompt withdrawn before dispatch");
                            Err(
                                "ACP session/prompt dispatch exceeded probe deadline (withdrawn before dispatch)"
                                    .to_owned(),
                            )
                        }
                        // Already popped and dispatched onto the wire before
                        // withdrawal could remove it: treat as delivered so we
                        // never requeue a duplicate.
                        Ok(false) => Ok(acp_prompt_id),
                        Err(error) => Err(format!(
                            "ACP session/prompt dispatch exceeded probe deadline and withdraw failed: {error}"
                        )),
                    },
                }
            }
            Err(error) => Err(format!("ACP probe enqueue failed: {error}")),
        };
        match dispatch_result {
            Ok(acp_prompt_id) => {
                self.record_wait_resume_probe(
                    &probe_id,
                    "written",
                    "ACP prompt dispatched; awaiting observed turn resumption",
                );
                self.set_probe_submission(&probe_id, true, Some(ProbeResumeEvidence::Confirmed));
                self.set_probe_lifecycle(&probe_id, ProbeDeliveryState::Consumed);
                tracing::info!(
                    run_id,
                    probe_id = %probe_id,
                    acp_prompt_id,
                    "{success_message}",
                );
                ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Consumed)
            }
            Err(error) => {
                if self.wait_resume_write_uncertain(&probe_id) {
                    self.settle_uncertain_wait_resume_probe(run_id, &probe_id, error);
                    return ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Unconfirmed);
                }
                tracing::warn!(run_id, probe_id = %probe_id, %error, "ACP probe delivery failed; requeueing");
                self.set_probe_lifecycle(&probe_id, ProbeDeliveryState::Queued);
                match self.release_probe_reservation(run_id, probe).outcome {
                    ProbeRequeueOutcome::Requeued => ProbeDispatchOutcome::RequeuedAfterFailure,
                    ProbeRequeueOutcome::Withdrawn => ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Dropped),
                    ProbeRequeueOutcome::Abandoned => {
                        self.surface_undelivered_probe(
                            run_id,
                            &probe_id,
                            ProbeDeliveryState::Abandoned,
                            "the ACP worker session closed before the probe could be delivered",
                        )
                        .await;
                        ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Abandoned)
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;

    use boss_engine_acp_worker::AcpSessionConfig;
    use boss_engine_driver::AcpWorkerLaunch;
    use boss_protocol::{ProbeDeliveryState, ProbeInterruptOutcome, ProbeResumeEvidence};
    use boss_tmux::{CommandOutput, CommandRunner, Tmux};
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;
    use tokio::sync::{Notify, mpsc};

    use super::*;
    use crate::app::ServerState;
    use crate::app::probe_interrupt::{INTERRUPT_NOTICE, NUDGE_NOTICE, deliver_probe_interrupting};
    use crate::app::probes::ProbeDispatchOutcome;
    use crate::app::tests::{register_working_worker, test_server_state};
    use crate::app::worker_events::{
        ACP_MAX_TOKENS_CONTINUATION_PROMPT, MAX_CONSECUTIVE_MAX_TOKENS_CONTINUATIONS, dispatch_probe_now,
    };

    mod bedrock_step_up;

    #[derive(Default)]
    struct RecordingTmuxRunner {
        calls: StdMutex<Vec<Vec<String>>>,
    }

    impl RecordingTmuxRunner {
        fn calls(&self) -> Vec<Vec<String>> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl CommandRunner for RecordingTmuxRunner {
        async fn run(
            &self,
            _program: &Path,
            args: &[std::ffi::OsString],
            _cwd: Option<&Path>,
        ) -> std::io::Result<CommandOutput> {
            self.calls
                .lock()
                .unwrap()
                .push(args.iter().map(|a| a.to_string_lossy().into_owned()).collect());
            Ok(CommandOutput {
                success: true,
                code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    const TEST_SESSION_ID: &str = "sess-root-1";
    const STEP_TIMEOUT: Duration = Duration::from_secs(5);

    fn current_pid() -> libc::pid_t {
        libc::pid_t::try_from(std::process::id()).expect("current pid fits in pid_t")
    }

    #[derive(Clone)]
    struct ScriptedTurn {
        stop_reason: &'static str,
        hold: bool,
        ignore_cancel: bool,
        usage_records: Vec<Value>,
    }

    impl ScriptedTurn {
        fn immediate(stop_reason: &'static str) -> Self {
            Self {
                stop_reason,
                hold: false,
                ignore_cancel: false,
                usage_records: Vec::new(),
            }
        }

        fn held(stop_reason: &'static str) -> Self {
            Self {
                stop_reason,
                hold: true,
                ignore_cancel: false,
                usage_records: Vec::new(),
            }
        }

        fn with_usage(mut self, records: Vec<Value>) -> Self {
            self.usage_records = records;
            self
        }

        fn ignoring_cancel(mut self) -> Self {
            self.ignore_cancel = true;
            self
        }
    }

    struct HostState {
        seq: u64,
        journal: Vec<String>,
        active_client: Option<mpsc::UnboundedSender<String>>,
        prompts: Vec<String>,
        cancel_count: usize,
        close_count: usize,
        script: VecDeque<ScriptedTurn>,
    }

    struct FakeAcpHost {
        _dir: tempfile::TempDir,
        socket_path: PathBuf,
        journal_path: PathBuf,
        usage_jsonl_path: PathBuf,
        state: Arc<StdMutex<HostState>>,
        prompt_arrived: Arc<Notify>,
        cancel_arrived: Arc<Notify>,
        release_turn: Arc<Notify>,
        server_task: tokio::task::JoinHandle<()>,
    }

    impl FakeAcpHost {
        async fn start(script: Vec<ScriptedTurn>) -> Self {
            let dir = tempfile::tempdir().expect("create tempdir");
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).expect("chmod 0700");
            let socket_path = dir.path().join("acp.sock");
            let journal_path = dir.path().join("acp-journal.jsonl");
            let usage_jsonl_path = dir.path().join("usage.jsonl");
            Self::start_at(dir, socket_path, journal_path, usage_jsonl_path, "1.0.0", script).await
        }

        async fn start_at(
            dir: tempfile::TempDir,
            socket_path: PathBuf,
            journal_path: PathBuf,
            usage_jsonl_path: PathBuf,
            agent_version: &'static str,
            script: Vec<ScriptedTurn>,
        ) -> Self {
            let listener = UnixListener::bind(&socket_path).expect("bind fake host socket");
            let state = Arc::new(StdMutex::new(HostState {
                seq: 0,
                journal: Vec::new(),
                active_client: None,
                prompts: Vec::new(),
                cancel_count: 0,
                close_count: 0,
                script: script.into(),
            }));
            let prompt_arrived = Arc::new(Notify::new());
            let cancel_arrived = Arc::new(Notify::new());
            let release_turn = Arc::new(Notify::new());

            let server_state = state.clone();
            let server_prompt_arrived = prompt_arrived.clone();
            let server_cancel_arrived = cancel_arrived.clone();
            let server_release_turn = release_turn.clone();
            let server_journal_path = journal_path.clone();
            let server_usage_path = usage_jsonl_path.clone();

            let server_task = tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut lines = BufReader::new(read_half).lines();
                    let Ok(Some(handshake_line)) = lines.next_line().await else {
                        continue;
                    };
                    let replay_from = serde_json::from_str::<Value>(&handshake_line)
                        .ok()
                        .and_then(|value| value.get("replay_from").and_then(Value::as_u64))
                        .unwrap_or(1);

                    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
                    let replay: Vec<String> = {
                        let mut guard = server_state.lock().unwrap();
                        guard.active_client = Some(tx.clone());
                        guard
                            .journal
                            .iter()
                            .enumerate()
                            .filter(|(idx, _)| (*idx as u64 + 1) >= replay_from)
                            .map(|(_, line)| line.clone())
                            .collect()
                    };
                    for record in replay {
                        let _ = tx.send(record);
                    }
                    let _ = tx.send(r#"{"takeover_boundary":true}"#.to_owned());

                    tokio::spawn(async move {
                        while let Some(line) = rx.recv().await {
                            if write_half.write_all(format!("{line}\n").as_bytes()).await.is_err() {
                                break;
                            }
                            if write_half.flush().await.is_err() {
                                break;
                            }
                        }
                    });

                    let conn_state = server_state.clone();
                    let conn_prompt_arrived = server_prompt_arrived.clone();
                    let conn_cancel_arrived = server_cancel_arrived.clone();
                    let conn_release_turn = server_release_turn.clone();
                    let conn_journal = server_journal_path.clone();
                    let conn_usage = server_usage_path.clone();

                    tokio::spawn(async move {
                        while let Ok(Some(line)) = lines.next_line().await {
                            if line.trim().is_empty() {
                                continue;
                            }
                            emit_wire_record(&conn_state, &conn_journal, "to_agent", &line);
                            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                                continue;
                            };
                            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                            let id = msg.get("id").cloned();
                            match method {
                                "initialize" => {
                                    let reply = json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "protocolVersion": 1,
                                            "agentInfo": { "name": "fake-acp", "version": agent_version },
                                            "agentCapabilities": {
                                                "sessionCapabilities": { "close": {} }
                                            }
                                        }
                                    });
                                    emit_wire_record(&conn_state, &conn_journal, "from_agent", &reply.to_string());
                                }
                                "session/new" => {
                                    let reply = json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": { "sessionId": TEST_SESSION_ID }
                                    });
                                    emit_wire_record(&conn_state, &conn_journal, "from_agent", &reply.to_string());
                                }
                                "session/close" => {
                                    conn_state.lock().unwrap().close_count += 1;
                                    let reply = json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {}
                                    });
                                    emit_wire_record(&conn_state, &conn_journal, "from_agent", &reply.to_string());
                                }
                                "session/cancel" => {
                                    conn_state.lock().unwrap().cancel_count += 1;
                                    conn_cancel_arrived.notify_waiters();
                                }
                                "session/prompt" => {
                                    let text = msg
                                        .pointer("/params/prompt/0/text")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_owned();
                                    let scripted = {
                                        let mut guard = conn_state.lock().unwrap();
                                        guard.prompts.push(text);
                                        guard
                                            .script
                                            .pop_front()
                                            .unwrap_or_else(|| ScriptedTurn::immediate("end_turn"))
                                    };
                                    conn_prompt_arrived.notify_waiters();

                                    let turn_state = conn_state.clone();
                                    let turn_journal = conn_journal.clone();
                                    let turn_usage = conn_usage.clone();
                                    let turn_cancel = conn_cancel_arrived.clone();
                                    let turn_release = conn_release_turn.clone();
                                    tokio::spawn(async move {
                                        let stop_reason = if scripted.hold {
                                            if scripted.ignore_cancel {
                                                turn_release.notified().await;
                                                scripted.stop_reason
                                            } else {
                                                tokio::select! {
                                                    () = turn_cancel.notified() => "cancelled",
                                                    () = turn_release.notified() => scripted.stop_reason,
                                                }
                                            }
                                        } else {
                                            scripted.stop_reason
                                        };
                                        if !scripted.usage_records.is_empty() {
                                            let mut file = std::fs::OpenOptions::new()
                                                .create(true)
                                                .append(true)
                                                .open(&turn_usage)
                                                .expect("open usage.jsonl");
                                            for record in &scripted.usage_records {
                                                writeln!(file, "{record}").expect("write usage record");
                                            }
                                            file.flush().expect("flush usage.jsonl");
                                        }
                                        let reply = json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": { "stopReason": stop_reason }
                                        });
                                        emit_wire_record(&turn_state, &turn_journal, "from_agent", &reply.to_string());
                                    });
                                }
                                _ => {}
                            }
                        }
                    });
                }
            });

            Self {
                _dir: dir,
                socket_path,
                journal_path,
                usage_jsonl_path,
                state,
                prompt_arrived,
                cancel_arrived,
                release_turn,
                server_task,
            }
        }

        fn launch(&self, with_usage: bool) -> AcpWorkerLaunch {
            self.launch_with_throttle(with_usage, with_usage)
        }

        fn launch_with_throttle(&self, with_usage: bool, with_throttle: bool) -> AcpWorkerLaunch {
            AcpWorkerLaunch {
                socket_path: self.socket_path.clone(),
                session_config: AcpSessionConfig::builder()
                    .cwd(self._dir.path().to_path_buf())
                    .session_title("acp-test-run")
                    .expected_agent_version("1.0.0")
                    .build(),
                journal_path: Some(self.journal_path.clone()),
                usage_jsonl_path: with_usage.then(|| self.usage_jsonl_path.clone()),
                throttle_sidecar_file: with_throttle.then_some(boss_engine_driver::THROTTLE_EVENTS_FILE),
                peer_pid: Some(current_pid()),
            }
        }

        fn prompts(&self) -> Vec<String> {
            self.state.lock().unwrap().prompts.clone()
        }

        fn cancel_count(&self) -> usize {
            self.state.lock().unwrap().cancel_count
        }

        fn close_count(&self) -> usize {
            self.state.lock().unwrap().close_count
        }

        fn release_held_turn(&self) {
            self.release_turn.notify_waiters();
        }

        async fn wait_for_prompt_count(&self, expected: usize) {
            tokio::time::timeout(STEP_TIMEOUT, async {
                loop {
                    if self.prompts().len() >= expected {
                        return;
                    }
                    self.prompt_arrived.notified().await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {expected} prompts; saw {:?}", self.prompts()));
        }
    }

    impl Drop for FakeAcpHost {
        fn drop(&mut self) {
            self.server_task.abort();
        }
    }

    fn emit_wire_record(state: &Arc<StdMutex<HostState>>, journal_path: &Path, dir: &str, line: &str) {
        let mut guard = state.lock().unwrap();
        guard.seq += 1;
        let record = json!({
            "seq": guard.seq,
            "ts_ms": 1_795_000_000_000_u64 + guard.seq,
            "dir": dir,
            "line": line,
        })
        .to_string();
        guard.journal.push(record.clone());
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(journal_path)
            .expect("open journal");
        let _ = writeln!(file, "{record}");
        if let Some(tx) = &guard.active_client {
            let _ = tx.send(record);
        }
    }

    fn attach_recording_tmux(server: &Arc<ServerState>, run_id: &str, slot_id: u8) -> Arc<RecordingTmuxRunner> {
        let runner = Arc::new(RecordingTmuxRunner::default());
        register_working_worker(server, run_id, slot_id);
        let tmux = Tmux::with_runner_and_socket("/fake/tmux", runner.clone(), boss_tmux::TEST_SOCKET_PATH)
            .expect("create test tmux");
        *server.pane.delivery_tmux_override.write().unwrap() = Some(tmux);
        runner
    }

    fn usage_entry(
        session_id: &str,
        message_id: &str,
        part_id: &str,
        finish_reason: &str,
        is_subagent: bool,
        is_compaction: bool,
    ) -> Value {
        json!({
            "session_id": session_id,
            "message_id": message_id,
            "part_id": part_id,
            "model": "global.amazon.ergo-1.0",
            "finish_reason": finish_reason,
            "is_subagent": is_subagent,
            "is_compaction": is_compaction,
            "input_tokens": 100,
            "output_tokens": 50,
            "cache_read_tokens": 0,
            "cache_write_tokens": 0,
        })
    }

    async fn wait_until_idle(controller: &AcpWorkerController) {
        tokio::time::timeout(STEP_TIMEOUT, controller.wait_idle())
            .await
            .expect("wait_idle timed out")
            .expect("controller remained connected");
    }

    #[tokio::test]
    async fn throttle_sources_list_only_live_workers_that_record_usage() {
        let host = FakeAcpHost::start(vec![ScriptedTurn::immediate("end_turn")]).await;
        let (server, _dir) = test_server_state();
        let run_id = "run-acp-throttle";
        let tmux = attach_recording_tmux(&server, run_id, 2);

        assert!(host.launch(false).throttle_events_path().is_none());
        let expected = host
            .launch(true)
            .usage_jsonl_path
            .unwrap()
            .with_file_name("throttle-events.jsonl");
        assert_eq!(host.launch(true).throttle_events_path(), Some(expected.clone()));

        server
            .start_acp_worker_session(run_id, host.launch(true), "brief".to_owned())
            .await
            .expect("ACP session should start");
        assert_eq!(
            server.acp_workers.throttle_sources(),
            vec![(run_id.to_owned(), expected)]
        );
        drop(tmux);
    }

    #[tokio::test]
    async fn throttle_monitor_excludes_live_busy_workers_without_declared_sidecar() {
        let other_host = FakeAcpHost::start(vec![ScriptedTurn::held("end_turn")]).await;
        let bedrock_host = FakeAcpHost::start(vec![ScriptedTurn::held("end_turn")]).await;
        let (server, _dir) = test_server_state();
        let other_run = "run-acp-no-throttle";
        let bedrock_run = "run-acp-with-throttle";
        let _other_tmux = attach_recording_tmux(&server, other_run, 2);
        let _bedrock_tmux = attach_recording_tmux(&server, bedrock_run, 3);

        let other_launch = other_host.launch_with_throttle(true, false);
        assert!(other_launch.usage_jsonl_path.is_some());
        assert!(other_launch.throttle_events_path().is_none());

        let bedrock_launch = bedrock_host.launch_with_throttle(true, true);
        let expected_sidecar = bedrock_launch.throttle_events_path().unwrap();

        server
            .start_acp_worker_session(other_run, other_launch, "brief".to_owned())
            .await
            .expect("non-throttle ACP session should start");
        other_host.wait_for_prompt_count(1).await;

        assert!(server.acp_workers.throttle_sources().is_empty());
        assert!(server.acp_workers.throttle_executing().is_empty());

        server
            .start_acp_worker_session(bedrock_run, bedrock_launch, "brief".to_owned())
            .await
            .expect("bedrock ACP session should start");
        bedrock_host.wait_for_prompt_count(1).await;

        assert_eq!(
            server.acp_workers.throttle_sources(),
            vec![(bedrock_run.to_owned(), expected_sidecar)]
        );
        assert_eq!(server.acp_workers.throttle_executing(), vec![bedrock_run.to_owned()]);
    }

    #[tokio::test]
    async fn bedrock_throttle_sweep_drives_the_banner_and_storm_from_a_sidecar() {
        let host = FakeAcpHost::start(vec![ScriptedTurn::held("end_turn")]).await;
        let (server, _dir) = test_server_state();
        let run_id = "run-acp-sweep";
        let _tmux = attach_recording_tmux(&server, run_id, 2);
        let launch = host.launch(true);
        let sidecar = launch.throttle_events_path().unwrap();
        server
            .start_acp_worker_session(run_id, launch.clone(), "brief".to_owned())
            .await
            .expect("ACP session should start");
        host.wait_for_prompt_count(1).await;
        assert_eq!(server.acp_workers.throttle_executing().len(), 1);

        let banner = || {
            let states = server.live_worker_states.snapshot();
            let state = states.into_iter().find(|state| state.run_id == run_id);
            state.expect("live worker").recovery_status
        };
        let append = |streak: u32| {
            let ts_ms = boss_engine_utils::epoch_time::now_epoch_secs() * 1000;
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&sidecar)
                .unwrap();
            writeln!(
                file,
                r#"{{"ts_ms":{ts_ms},"call_id":"c","status":429,"streak":{streak},"backoff_ms":20000}}"#
            )
            .unwrap();
        };
        let mut storming = false;

        append(2);
        server.sweep_bedrock_throttle(&mut storming).await;
        assert_eq!(
            banner().as_deref(),
            Some("Retrying Bedrock 429 (attempt 2, backoff 20.0s)")
        );
        assert!(!storming);

        append(5);
        server.sweep_bedrock_throttle(&mut storming).await;
        assert!(storming);

        server
            .feature_flags
            .set(boss_feature_flags::BEDROCK_THROTTLE_TELEMETRY_FLAG, false)
            .unwrap();
        server.sweep_bedrock_throttle(&mut storming).await;
        assert!(!storming);
        assert_eq!(banner(), None);

        // A worker that leaves the registry loses its retry text too.
        server
            .feature_flags
            .set(boss_feature_flags::BEDROCK_THROTTLE_TELEMETRY_FLAG, true)
            .unwrap();
        server.sweep_bedrock_throttle(&mut storming).await;
        assert!(banner().is_some());
        assert!(server.acp_workers.remove(run_id).is_some());
        server.sweep_bedrock_throttle(&mut storming).await;
        assert_eq!(banner(), None);
    }

    #[tokio::test]
    async fn bedrock_throttle_sweep_steps_down_adaptive_cap_on_storm_and_honors_kill_switch() {
        let host = FakeAcpHost::start(vec![ScriptedTurn::held("end_turn")]).await;
        let (server, _dir) = test_server_state();
        server
            .work_db
            .set_bedrock_concurrency_config(boss_work_db::BedrockConcurrencyConfig {
                initial_limit: 2,
                max_limit: 3,
                ..boss_work_db::BedrockConcurrencyConfig::default()
            })
            .unwrap();
        assert_eq!(server.work_db.bedrock_concurrency_status().unwrap().limit, 2);

        let run_id = "run-acp-sweep-cap";
        let _tmux = attach_recording_tmux(&server, run_id, 2);
        let launch = host.launch(true);
        let sidecar = launch.throttle_events_path().unwrap();
        server
            .start_acp_worker_session(run_id, launch, "brief".to_owned())
            .await
            .expect("ACP session should start");
        host.wait_for_prompt_count(1).await;
        assert_eq!(server.acp_workers.throttle_executing().len(), 1);

        let append = |streak: u32| {
            let ts_ms = boss_engine_utils::epoch_time::now_epoch_secs() * 1000;
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&sidecar)
                .unwrap();
            writeln!(
                file,
                r#"{{"ts_ms":{ts_ms},"call_id":"c","status":429,"streak":{streak},"backoff_ms":20000,"x-amzn-requestid":"req-cap"}}"#
            )
            .unwrap();
        };

        // Disable adaptive concurrency first while the stored adaptive cap is 2:
        // effective cap falls back to static 1, telemetry storms still fire, and
        // the storm sweep does not mutate the stored adaptive limit.
        server
            .feature_flags
            .set(boss_feature_flags::BEDROCK_ADAPTIVE_CONCURRENCY_FLAG, false)
            .unwrap();
        server.work_db.set_bedrock_adaptive_concurrency(false).unwrap();
        let mut storming = false;
        append(5);
        server.sweep_bedrock_throttle(&mut storming).await;
        assert!(storming);
        let disabled = server.work_db.bedrock_concurrency_status().unwrap();
        assert!(!disabled.adaptive_enabled);
        assert_eq!(disabled.limit, 1);

        // Re-enabling adaptive concurrency restores the untouched cap of 2; the
        // ongoing storm then steps it down to 1 and records the storm evidence.
        server
            .feature_flags
            .set(boss_feature_flags::BEDROCK_ADAPTIVE_CONCURRENCY_FLAG, true)
            .unwrap();
        server.work_db.set_bedrock_adaptive_concurrency(true).unwrap();
        let reenabled = server.work_db.bedrock_concurrency_status().unwrap();
        assert!(reenabled.adaptive_enabled);
        assert_eq!(
            reenabled.limit, 2,
            "stored adaptive limit must remain untouched while kill switch was off"
        );

        // The same storm is still open: its signal was not consumed while the
        // switch was off, so the next sweep applies it without a monitor reset.
        server.sweep_bedrock_throttle(&mut storming).await;
        assert!(storming);
        let status = server.work_db.bedrock_concurrency_status().unwrap();
        assert_eq!(status.limit, 1);
        assert!(
            status
                .last_signal
                .as_deref()
                .is_some_and(|signal| signal.contains("5 consecutive HTTP 429s")),
            "expected storm evidence in last_signal, got {:?}",
            status.last_signal
        );
    }

    #[tokio::test]
    async fn acp_brief_delivery_single_flight_probe_and_graceful_close_use_zero_tmux_keystrokes() {
        let host = FakeAcpHost::start(vec![
            ScriptedTurn::held("end_turn"),
            ScriptedTurn::immediate("end_turn"),
        ])
        .await;
        let (server, _dir) = test_server_state();
        let run_id = "run-acp-probe";
        let tmux = attach_recording_tmux(&server, run_id, 2);

        server
            .start_acp_worker_session(run_id, host.launch(false), "initial brief text".to_owned())
            .await
            .expect("ACP session should start and dispatch initial brief");
        host.wait_for_prompt_count(1).await;
        assert_eq!(host.prompts(), vec!["initial brief text"]);

        // Queue a non-interrupting probe while Turn 1 is still active: it must
        // stay queued without touching tmux until Turn 1 completes.
        let probe_id = server.queue_probe(run_id.to_owned(), "status check?".to_owned(), false);
        assert_eq!(
            dispatch_probe_now(&server, run_id).await,
            ProbeDispatchOutcome::PostureRefused,
            "busy ACP turn must defer non-interrupting probes to the turn boundary",
        );
        assert_eq!(
            server.probe_lifecycle_state(&probe_id),
            Some(ProbeDeliveryState::Queued)
        );
        assert_eq!(host.prompts().len(), 1);

        // Release Turn 1: the ACP event pump automatically flushes the queued
        // probe via `session/prompt` once Turn 1 completes.
        host.release_held_turn();
        host.wait_for_prompt_count(2).await;
        assert_eq!(host.prompts(), vec!["initial brief text", "status check?"]);

        let controller = server.acp_workers.controller(run_id).expect("controller attached");
        wait_until_idle(&controller).await;
        let record = server.probe_record(&probe_id).expect("probe record present");
        assert_eq!(record.state, ProbeDeliveryState::Consumed);
        assert_eq!(record.resumed, Some(ProbeResumeEvidence::Confirmed));

        // Direct `send_input_to_worker` on an idle ACP worker also uses ACP.
        let slot = server
            .send_input_to_worker(run_id, "follow-up input".to_owned())
            .await
            .expect("send_input_to_worker over ACP should succeed");
        assert_eq!(slot, 2);
        host.wait_for_prompt_count(3).await;
        assert_eq!(host.prompts()[2], "follow-up input");
        wait_until_idle(&controller).await;

        // Graceful stop sends ACP `session/close` before process-group reap.
        server.close_acp_worker_session(run_id).await;
        assert_eq!(host.close_count(), 1);
        assert!(!server.acp_workers.contains(run_id));
        assert!(
            tmux.calls().is_empty(),
            "ACP worker lifecycle must never invoke tmux send-keys: {:?}",
            tmux.calls()
        );
    }

    #[tokio::test]
    async fn acp_interrupting_probe_cancels_active_turn_then_delivers_marked_prompt() {
        let host = FakeAcpHost::start(vec![
            ScriptedTurn::held("end_turn"),
            ScriptedTurn::immediate("end_turn"),
            ScriptedTurn::immediate("end_turn"),
        ])
        .await;
        let (server, _dir) = test_server_state();
        let run_id = "run-acp-interrupt";
        let tmux = attach_recording_tmux(&server, run_id, 3);

        server
            .start_acp_worker_session(run_id, host.launch(false), "initial brief".to_owned())
            .await
            .expect("ACP start");
        host.wait_for_prompt_count(1).await;

        let probe_id = server.queue_probe(run_id.to_owned(), "change direction now".to_owned(), true);
        let delivery = deliver_probe_interrupting(&server, run_id, &probe_id).await;
        assert_eq!(delivery.interrupt, ProbeInterruptOutcome::Interrupted);
        assert_eq!(delivery.attempts, 1);
        assert_eq!(delivery.state, ProbeDeliveryState::Consumed);
        assert_eq!(host.cancel_count(), 1);
        host.wait_for_prompt_count(2).await;
        assert!(
            host.prompts()[1].starts_with(INTERRUPT_NOTICE),
            "interrupted ACP probe must carry INTERRUPT_NOTICE: {:?}",
            host.prompts()[1]
        );
        assert!(host.prompts()[1].contains("change direction now"));
        let record = server.probe_record(&probe_id).expect("probe record");
        assert_eq!(record.resumed, Some(ProbeResumeEvidence::Confirmed));

        // Once idle, a second interrupting probe skips `session/cancel` and
        // delivers directly with `NUDGE_NOTICE`.
        let controller = server.acp_workers.controller(run_id).expect("controller");
        wait_until_idle(&controller).await;
        server.take_in_flight_probe(run_id);

        let idle_probe_id = server.queue_probe(run_id.to_owned(), "idle question".to_owned(), true);
        let idle_delivery = deliver_probe_interrupting(&server, run_id, &idle_probe_id).await;
        assert_eq!(idle_delivery.interrupt, ProbeInterruptOutcome::NotNeeded);
        assert_eq!(idle_delivery.attempts, 0);
        assert_eq!(idle_delivery.state, ProbeDeliveryState::Consumed);
        assert_eq!(
            host.cancel_count(),
            1,
            "idle ACP worker must not be sent session/cancel"
        );
        host.wait_for_prompt_count(3).await;
        assert!(host.prompts()[2].starts_with(NUDGE_NOTICE));

        // Direct `interrupt_worker_pane` also uses ACP `session/cancel`.
        let slot = server
            .interrupt_worker_pane(run_id)
            .await
            .expect("interrupt_worker_pane should succeed");
        assert_eq!(slot, 3);
        assert!(
            tmux.calls().is_empty(),
            "ACP interrupt paths must never invoke tmux: {:?}",
            tmux.calls()
        );
    }

    #[tokio::test]
    async fn acp_restart_takeover_adopts_in_flight_turn_without_duplicate_brief() {
        let host = FakeAcpHost::start(vec![
            ScriptedTurn::held("end_turn"),
            ScriptedTurn::immediate("end_turn"),
        ])
        .await;
        // Pre-seed a pre-restart `usage.jsonl` truncation entry to verify
        // restart takeover marks it seen and does not spuriously continue.
        {
            let mut file = std::fs::File::create(&host.usage_jsonl_path).expect("create usage.jsonl");
            writeln!(
                file,
                "{}",
                usage_entry(TEST_SESSION_ID, "msg-old", "part-old", "length", false, false)
            )
            .expect("write pre-restart usage");
        }

        let (first_engine, _dir1) = test_server_state();
        let run_id = "run-acp-takeover";
        attach_recording_tmux(&first_engine, run_id, 4);
        first_engine
            .start_acp_worker_session(run_id, host.launch(true), "original brief".to_owned())
            .await
            .expect("first engine start");
        host.wait_for_prompt_count(1).await;

        // Simulate engine restart: drop first engine's controller without
        // sending `session/close` so `boss-agent-host` stays alive mid-turn.
        drop(first_engine);

        let (second_engine, _dir2) = test_server_state();
        let tmux = attach_recording_tmux(&second_engine, run_id, 4);
        second_engine
            .readopt_acp_worker_session(run_id, host.launch(true), Some(current_pid()))
            .await
            .expect("second engine takeover should succeed");

        let controller = second_engine
            .acp_workers
            .controller(run_id)
            .expect("controller registered after takeover");
        assert!(
            controller.is_busy(),
            "takeover must reconstruct the in-flight turn as busy"
        );
        assert_eq!(host.prompts(), vec!["original brief"], "takeover must not resend brief");

        // Complete the adopted in-flight turn: pre-restart usage.jsonl entry
        // must NOT trigger a continuation, and the taken-over controller can
        // immediately deliver a post-restart probe.
        host.release_held_turn();
        wait_until_idle(&controller).await;
        assert_eq!(
            host.prompts().len(),
            1,
            "pre-restart usage entry must not trigger continuation"
        );

        let probe_id = second_engine.queue_probe(run_id.to_owned(), "post-restart probe".to_owned(), false);
        assert_eq!(
            dispatch_probe_now(&second_engine, run_id).await,
            ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Consumed),
        );
        host.wait_for_prompt_count(2).await;
        assert_eq!(host.prompts()[1], "post-restart probe");
        assert_eq!(
            second_engine.probe_lifecycle_state(&probe_id),
            Some(ProbeDeliveryState::Consumed)
        );
        assert!(tmux.calls().is_empty());
    }

    #[tokio::test]
    async fn acp_max_tokens_continuation_is_capped_at_three_and_resets_after_normal_turn() {
        // Turn 1..4 all end with `max_tokens`: engine queues continuations #1, #2, #3
        // and fails closed on Turn 4 (no 4th continuation).
        let host = FakeAcpHost::start(vec![
            ScriptedTurn::immediate("max_tokens"),
            ScriptedTurn::immediate("max_tokens"),
            ScriptedTurn::immediate("max_tokens"),
            ScriptedTurn::immediate("max_tokens"),
            ScriptedTurn::immediate("end_turn"),
            ScriptedTurn::immediate("max_tokens"),
            ScriptedTurn::immediate("end_turn"),
        ])
        .await;
        let (server, _dir) = test_server_state();
        let run_id = "run-acp-max-tokens";
        attach_recording_tmux(&server, run_id, 5);

        server
            .start_acp_worker_session(run_id, host.launch(false), "start work".to_owned())
            .await
            .expect("start ACP session");

        // 1 initial brief + 3 bounded continuations = 4 prompts total.
        let expected_before_reset = 1 + usize::from(MAX_CONSECUTIVE_MAX_TOKENS_CONTINUATIONS);
        host.wait_for_prompt_count(expected_before_reset).await;
        let controller = server.acp_workers.controller(run_id).expect("controller");
        wait_until_idle(&controller).await;
        // Brief settle to ensure no 4th continuation is queued asynchronously.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let prompts = host.prompts();
        assert_eq!(
            prompts.len(),
            expected_before_reset,
            "cap must stop at 3 continuations: {prompts:?}"
        );
        assert_eq!(prompts[0], "start work");
        for cont in &prompts[1..] {
            assert_eq!(cont, ACP_MAX_TOKENS_CONTINUATION_PROMPT);
        }

        // Send a normal non-truncated turn -> resets the consecutive counter.
        server
            .send_input_to_worker(run_id, "resume normally".to_owned())
            .await
            .expect("normal turn send");
        host.wait_for_prompt_count(expected_before_reset + 1).await;
        wait_until_idle(&controller).await;

        // Next `max_tokens` turn should now auto-continue again (counter was reset).
        server
            .send_input_to_worker(run_id, "trigger another truncation".to_owned())
            .await
            .expect("second sequence send");
        host.wait_for_prompt_count(expected_before_reset + 3).await;
        wait_until_idle(&controller).await;
        assert_eq!(
            host.prompts().last().map(String::as_str),
            Some(ACP_MAX_TOKENS_CONTINUATION_PROMPT),
            "non-max_tokens turn must reset the consecutive continuation cap",
        );
    }

    #[tokio::test]
    async fn acp_opencode_usage_jsonl_truncation_correlates_root_turns_only_and_never_leaks() {
        // Turn 1: ACP reports `end_turn`, but root usage.jsonl has `finish_reason: "length"` -> continue #1.
        // Turn 2 (cont #1): subagent & compaction & foreign session report `length`, root reports `stop` -> NOT truncated!
        // Turn 3 (manual): no new usage.jsonl entry, ACP `end_turn` -> must NOT inherit Turn 1's `length`!
        let host = FakeAcpHost::start(vec![
            ScriptedTurn::immediate("end_turn").with_usage(vec![
                usage_entry(TEST_SESSION_ID, "m1", "p1", "tool-calls", false, false),
                usage_entry(TEST_SESSION_ID, "m1", "p2", "length", false, false),
            ]),
            ScriptedTurn::immediate("end_turn").with_usage(vec![
                usage_entry(TEST_SESSION_ID, "m2", "p1", "length", true, false),
                usage_entry(TEST_SESSION_ID, "m2", "p2", "length", false, true),
                usage_entry("other-session", "m2", "p3", "length", false, false),
                usage_entry(TEST_SESSION_ID, "m2", "p4", "stop", false, false),
            ]),
            ScriptedTurn::immediate("end_turn"),
        ])
        .await;
        let (server, _dir) = test_server_state();
        let run_id = "run-acp-usage-trunc";
        attach_recording_tmux(&server, run_id, 6);

        server
            .start_acp_worker_session(run_id, host.launch(true), "opencode brief".to_owned())
            .await
            .expect("start ACP session");

        // Turn 1 triggers 1 continuation -> 2 prompts total; Turn 2 finishes
        // cleanly (ignoring subagent/compaction/foreign `length`) -> stays at 2.
        host.wait_for_prompt_count(2).await;
        let controller = server.acp_workers.controller(run_id).expect("controller");
        wait_until_idle(&controller).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            host.prompts(),
            vec!["opencode brief", ACP_MAX_TOKENS_CONTINUATION_PROMPT]
        );

        // Turn 3 has no new usage.jsonl lines -> must NOT inherit Turn 1's `length`.
        server
            .send_input_to_worker(run_id, "clean follow-up".to_owned())
            .await
            .expect("send clean follow-up");
        host.wait_for_prompt_count(3).await;
        wait_until_idle(&controller).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            host.prompts().len(),
            3,
            "a normal turn must not inherit prior truncation"
        );
    }

    #[tokio::test]
    async fn acp_interrupting_probe_fails_closed_when_cancel_does_not_settle() {
        let host = FakeAcpHost::start(vec![ScriptedTurn::held("end_turn").ignoring_cancel()]).await;
        let (server, _dir) = test_server_state();
        let run_id = "run-acp-cancel-timeout";
        let tmux = attach_recording_tmux(&server, run_id, 7);

        server
            .start_acp_worker_session(run_id, host.launch(false), "stuck brief".to_owned())
            .await
            .expect("start ACP session");
        host.wait_for_prompt_count(1).await;

        // Disconnect the host once `session/cancel` arrives on an unresponsive
        // turn so the interrupting probe settles as `WorkerGone` without
        // delivering the prompt.
        let probe_id = server.queue_probe(run_id.to_owned(), "should not land".to_owned(), true);
        let cancel_watcher = tokio::spawn({
            let cancel_arrived = host.cancel_arrived.clone();
            let state = host.state.clone();
            async move {
                cancel_arrived.notified().await;
                // Drop active client writer to simulate host disconnect while stuck.
                state.lock().unwrap().active_client = None;
            }
        });

        let delivery = deliver_probe_interrupting(&server, run_id, &probe_id).await;
        cancel_watcher.await.expect("cancel watcher finished");
        assert_eq!(host.cancel_count(), 1);
        assert_eq!(delivery.interrupt, ProbeInterruptOutcome::WorkerGone);
        assert_eq!(
            server.probe_lifecycle_state(&probe_id),
            Some(ProbeDeliveryState::Abandoned)
        );
        assert_eq!(
            host.prompts(),
            vec!["stuck brief"],
            "failed ACP interrupt must never deliver the probe prompt",
        );
        assert!(tmux.calls().is_empty());
    }

    fn acp_stop_hook(
        run_id: &str,
        stop_reason: boss_protocol::StopReason,
        ingress_seq: Option<u64>,
    ) -> boss_engine_runtime::events_socket::IncomingHookEvent {
        let mut incoming = boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
            boss_protocol::WorkerEvent::Stop {
                session_id: TEST_SESSION_ID.to_owned(),
                stop_hook_active: false,
                stop_reason,
            },
            Some(run_id.to_owned()),
            None,
        );
        incoming.connection.ingress_seq = ingress_seq;
        incoming
    }

    #[tokio::test]
    async fn acp_max_tokens_continuation_coordinates_with_stop_fanout_and_respects_probe_slot() {
        let host = FakeAcpHost::start(vec![
            ScriptedTurn::held("max_tokens"),
            ScriptedTurn::held("max_tokens"),
            ScriptedTurn::held("max_tokens"),
            ScriptedTurn::held("max_tokens"),
        ])
        .await;
        let (server, _dir) = test_server_state();
        let run_id = "run-acp-stop-fanout-cap";
        attach_recording_tmux(&server, run_id, 8);

        server
            .start_acp_worker_session(run_id, host.launch(false), "initial brief".to_owned())
            .await
            .expect("start ACP session");
        host.wait_for_prompt_count(1).await;

        // Turns 1..=3 are within the 3-continuation cap: each truncated turn
        // queues a continuation and its journal Stop must defer unfinished-run
        // handling rather than queueing a competing nudge or finalizing.
        for turn in 1..=MAX_CONSECUTIVE_MAX_TOKENS_CONTINUATIONS as usize {
            host.release_held_turn();
            host.wait_for_prompt_count(turn + 1).await;
            let stop = acp_stop_hook(run_id, boss_protocol::StopReason::Completed, None);
            crate::app::worker_events::dispatch_worker_event_fanout(&server, &stop).await;
            assert_eq!(
                server.pending_probe_count(run_id),
                0,
                "truncated turn {turn} under cap must not queue a competing nudge"
            );
            assert!(
                server.in_flight_probe_id(run_id).is_none(),
                "truncated turn {turn} under cap must not claim a competing probe"
            );
            assert!(
                server.acp_workers.contains(run_id),
                "worker must not be torn down mid-continuation on turn {turn}"
            );
        }

        // Turn 4 exceeds the 3-continuation cap: no 4th continuation is queued
        // and the Stop boundary is NOT deferred.
        host.release_held_turn();
        let controller = server.acp_workers.controller(run_id).expect("controller");
        wait_until_idle(&controller).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            host.prompts().len(),
            1 + usize::from(MAX_CONSECUTIVE_MAX_TOKENS_CONTINUATIONS),
            "turn 4 must not queue a 4th continuation"
        );
        assert!(
            !server.acp_workers.consume_continuation_boundary(
                run_id,
                None,
                Some(boss_protocol::StopReason::Completed),
                true,
            ),
            "cap exhaustion must release continuation deferral so normal Stop handling runs"
        );
        let final_stop = acp_stop_hook(run_id, boss_protocol::StopReason::Completed, None);
        crate::app::worker_events::dispatch_worker_event_fanout(&server, &final_stop).await;

        // Separately, verify auto-continuation is skipped while a probe holds
        // the run's delivery slot.
        let host2 = FakeAcpHost::start(vec![ScriptedTurn::held("max_tokens")]).await;
        let run_id_2 = "run-acp-probe-slot-blocks-cont";
        attach_recording_tmux(&server, run_id_2, 9);
        server
            .start_acp_worker_session(run_id_2, host2.launch(false), "brief 2".to_owned())
            .await
            .expect("start second ACP session");
        host2.wait_for_prompt_count(1).await;
        let _probe_id = server.queue_probe(run_id_2.to_owned(), "interrupting probe".to_owned(), true);
        let _claimed = server
            .try_reserve_probe_for_delivery(run_id_2, None, 0)
            .expect("reserve probe slot");
        host2.release_held_turn();
        let controller2 = server.acp_workers.controller(run_id_2).expect("controller2");
        wait_until_idle(&controller2).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            host2.prompts().len(),
            1,
            "auto-continuation must be skipped while a probe holds the delivery slot"
        );
    }

    #[tokio::test]
    async fn acp_lagging_journal_stop_after_socket_probe_delivery_preserves_probe_claim() {
        // Part A: Non-interrupting probe flushed over the socket on Turn 1's
        // completion before Turn 1's lagging journal Stop arrives.
        let host = FakeAcpHost::start(vec![ScriptedTurn::held("end_turn"), ScriptedTurn::held("end_turn")]).await;
        let (server, _dir) = test_server_state();
        let run_id = "run-acp-lagging-stop-queued";
        attach_recording_tmux(&server, run_id, 10);

        server
            .start_acp_worker_session(run_id, host.launch(false), "turn 1".to_owned())
            .await
            .expect("start ACP session");
        host.wait_for_prompt_count(1).await;

        let probe_id = server.queue_probe(run_id.to_owned(), "queued turn 2 probe".to_owned(), false);
        host.release_held_turn();
        host.wait_for_prompt_count(2).await;
        assert_eq!(server.in_flight_probe_id(run_id), Some(probe_id.clone()));

        // Turn 1's lagging journal Stop arrives while Turn 2 (the probe turn)
        // is active: it must NOT consume Turn 2's in-flight probe claim.
        let lagging_stop = acp_stop_hook(run_id, boss_protocol::StopReason::Completed, None);
        crate::app::worker_events::dispatch_worker_event_fanout(&server, &lagging_stop).await;
        assert_eq!(
            server.in_flight_probe_id(run_id),
            Some(probe_id.clone()),
            "lagging Stop from Turn 1 must not consume Turn 2's probe claim"
        );

        // Once Turn 2 finishes and its own Stop arrives, the claim IS consumed.
        host.release_held_turn();
        let controller = server.acp_workers.controller(run_id).expect("controller");
        wait_until_idle(&controller).await;
        let probe_turn_stop = acp_stop_hook(run_id, boss_protocol::StopReason::Completed, None);
        crate::app::worker_events::dispatch_worker_event_fanout(&server, &probe_turn_stop).await;
        assert!(
            server.in_flight_probe_id(run_id).is_none(),
            "Turn 2's own Stop must consume the probe claim"
        );

        // Part B: Interrupting probe delivered over the socket before the
        // cancelled turn's lagging journal Stop arrives.
        let host_int = FakeAcpHost::start(vec![ScriptedTurn::held("end_turn"), ScriptedTurn::held("end_turn")]).await;
        let run_id_int = "run-acp-lagging-stop-interrupt";
        attach_recording_tmux(&server, run_id_int, 11);

        server
            .start_acp_worker_session(run_id_int, host_int.launch(false), "turn 1".to_owned())
            .await
            .expect("start interrupting ACP session");
        host_int.wait_for_prompt_count(1).await;

        let int_probe_id = server.queue_probe(run_id_int.to_owned(), "urgent interrupt".to_owned(), true);
        let delivery = deliver_probe_interrupting(&server, run_id_int, &int_probe_id).await;
        assert_eq!(delivery.interrupt, ProbeInterruptOutcome::Interrupted);
        assert_eq!(delivery.state, ProbeDeliveryState::Consumed);
        host_int.wait_for_prompt_count(2).await;
        assert_eq!(server.in_flight_probe_id(run_id_int), Some(int_probe_id.clone()));

        // Cancelled Turn 1's lagging Stop must NOT consume the new probe's claim.
        let cancelled_stop = acp_stop_hook(run_id_int, boss_protocol::StopReason::Interrupted, None);
        crate::app::worker_events::dispatch_worker_event_fanout(&server, &cancelled_stop).await;
        assert_eq!(
            server.in_flight_probe_id(run_id_int),
            Some(int_probe_id.clone()),
            "cancelled turn's lagging Stop must not consume the interrupting probe's claim"
        );

        // Probe's own Stop consumes the claim.
        host_int.release_held_turn();
        let controller_int = server.acp_workers.controller(run_id_int).expect("controller_int");
        wait_until_idle(&controller_int).await;
        let reply_stop = acp_stop_hook(run_id_int, boss_protocol::StopReason::Completed, None);
        crate::app::worker_events::dispatch_worker_event_fanout(&server, &reply_stop).await;
        assert!(
            server.in_flight_probe_id(run_id_int).is_none(),
            "probe's own Stop must consume the interrupting probe claim"
        );
    }

    #[tokio::test]
    async fn acp_interrupting_probe_waits_for_settle_when_cancel_already_requested() {
        let host = FakeAcpHost::start(vec![
            ScriptedTurn::held("end_turn").ignoring_cancel(),
            ScriptedTurn::immediate("end_turn"),
        ])
        .await;
        let (server, _dir) = test_server_state();
        let run_id = "run-acp-already-cancelling";
        attach_recording_tmux(&server, run_id, 12);

        server
            .start_acp_worker_session(run_id, host.launch(false), "busy brief".to_owned())
            .await
            .expect("start ACP session");
        host.wait_for_prompt_count(1).await;

        let controller = server.acp_workers.controller(run_id).expect("controller");
        assert!(
            controller.cancel_active_turn().await.expect("first cancel"),
            "first cancel sets cancel_requested while turn stays busy"
        );
        assert!(controller.is_busy());

        // Second interrupting delivery sees `cancel_active_turn() == Ok(false)`
        // while `controller.is_busy()` is still true: it must wait for settle
        // and deliver with INTERRUPT_NOTICE instead of NUDGE_NOTICE.
        let probe_id = server.queue_probe(run_id.to_owned(), "after pre-existing cancel".to_owned(), true);
        let server_clone = server.clone();
        let probe_id_clone = probe_id.clone();
        let delivery_task =
            tokio::spawn(async move { deliver_probe_interrupting(&server_clone, run_id, &probe_id_clone).await });

        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(
            !delivery_task.is_finished(),
            "interrupting delivery must wait for the already-cancelling busy turn to settle"
        );
        assert_eq!(host.prompts().len(), 1);

        host.release_held_turn();
        let delivery = tokio::time::timeout(STEP_TIMEOUT, delivery_task)
            .await
            .expect("delivery finished")
            .expect("delivery task ok");
        assert_eq!(delivery.interrupt, ProbeInterruptOutcome::Interrupted);
        assert_eq!(delivery.state, ProbeDeliveryState::Consumed);
        host.wait_for_prompt_count(2).await;
        assert!(
            host.prompts()[1].starts_with(INTERRUPT_NOTICE),
            "expected INTERRUPT_NOTICE, got {:?}",
            host.prompts()[1]
        );
    }

    #[tokio::test]
    async fn acp_probe_delivery_expectation_reflects_controller_busy_state() {
        let host = FakeAcpHost::start(vec![ScriptedTurn::held("end_turn")]).await;
        let (server, _dir) = test_server_state();
        let run_id = "run-acp-expectation";
        attach_recording_tmux(&server, run_id, 13);

        server
            .start_acp_worker_session(run_id, host.launch(false), "busy brief".to_owned())
            .await
            .expect("start ACP session");
        host.wait_for_prompt_count(1).await;

        assert_eq!(
            crate::app::executions::probe_delivery_expectation(&server, run_id).expect("expectation while busy"),
            boss_protocol::ProbeDeliveryExpectation::NextTurnBoundary,
        );

        host.release_held_turn();
        let controller = server.acp_workers.controller(run_id).expect("controller");
        wait_until_idle(&controller).await;
        assert_eq!(
            crate::app::executions::probe_delivery_expectation(&server, run_id).expect("expectation while idle"),
            boss_protocol::ProbeDeliveryExpectation::Immediate,
        );
    }

    #[tokio::test]
    async fn acp_event_pump_holds_weak_server_ref_and_exits_on_disconnect() {
        let host = FakeAcpHost::start(vec![ScriptedTurn::held("end_turn")]).await;
        let (server, _dir) = test_server_state();
        let run_id = "run-acp-pump-lifecycle";
        attach_recording_tmux(&server, run_id, 14);

        server
            .start_acp_worker_session(run_id, host.launch(false), "brief".to_owned())
            .await
            .expect("start ACP session");
        host.wait_for_prompt_count(1).await;

        assert_eq!(
            Arc::strong_count(&server),
            1,
            "ACP event pump must hold Weak<ServerState>, not a strong Arc"
        );
        let weak_before = Arc::weak_count(&server);

        // Simulate host disconnect: pump must remove the entry and exit.
        host.state.lock().unwrap().active_client = None;
        tokio::time::timeout(STEP_TIMEOUT, async {
            loop {
                if !server.acp_workers.contains(run_id) && Arc::weak_count(&server) < weak_before {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("ACP event pump should exit and drop its Weak<ServerState> on disconnect");
    }

    #[tokio::test]
    async fn acp_restart_takeover_preserves_continuation_budget_at_final_permitted_turn() {
        // Turns 1..=3 truncate immediately -> 3 continuations queued.
        // Turn 4 (the 3rd/final permitted continuation) is held across restart.
        let host = FakeAcpHost::start(vec![
            ScriptedTurn::immediate("max_tokens"),
            ScriptedTurn::immediate("max_tokens"),
            ScriptedTurn::immediate("max_tokens"),
            ScriptedTurn::held("max_tokens"),
        ])
        .await;
        let run_id = "run-acp-takeover-cap";
        let (first_engine, _dir1) = test_server_state();
        attach_recording_tmux(&first_engine, run_id, 15);
        first_engine
            .start_acp_worker_session(run_id, host.launch(false), "initial brief".to_owned())
            .await
            .expect("first engine start");
        // Wait until the 3rd continuation (4th prompt) is in flight.
        host.wait_for_prompt_count(4).await;

        // Simulate engine restart while Turn 4 is in flight.
        drop(first_engine);

        let (second_engine, _dir2) = test_server_state();
        attach_recording_tmux(&second_engine, run_id, 15);
        second_engine
            .readopt_acp_worker_session(run_id, host.launch(false), Some(current_pid()))
            .await
            .expect("second engine takeover");

        let controller = second_engine.acp_workers.controller(run_id).expect("controller");
        assert!(controller.is_busy());

        // Release Turn 4 (also max_tokens): the preserved count is 3 -> 4 > cap,
        // so the second engine must fail closed and NOT queue a 4th continuation.
        host.release_held_turn();
        wait_until_idle(&controller).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            host.prompts().len(),
            4,
            "takeover must preserve the 3-turn continuation budget across restart"
        );
    }

    #[tokio::test]
    async fn acp_restart_takeover_preserves_active_turn_usage_truncation_live_and_buffered() {
        // Case A: Active turn writes root `finish_reason: "length"` to usage.jsonl
        // before its `end_turn` response arrives live after takeover.
        let host_live = FakeAcpHost::start(vec![
            ScriptedTurn::held("end_turn"),
            ScriptedTurn::immediate("end_turn"),
        ])
        .await;
        let run_id_live = "run-acp-takeover-usage-live";
        let (first_engine, _dir1) = test_server_state();
        attach_recording_tmux(&first_engine, run_id_live, 16);
        first_engine
            .start_acp_worker_session(run_id_live, host_live.launch(true), "opencode brief".to_owned())
            .await
            .expect("first engine start");
        host_live.wait_for_prompt_count(1).await;

        // Active root turn writes its `length` record while still in flight.
        {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&host_live.usage_jsonl_path)
                .expect("open usage.jsonl");
            writeln!(
                file,
                "{}",
                usage_entry(TEST_SESSION_ID, "msg-active", "part-active", "length", false, false)
            )
            .expect("write active turn usage");
        }

        drop(first_engine);

        let (second_engine, _dir2) = test_server_state();
        attach_recording_tmux(&second_engine, run_id_live, 16);
        second_engine
            .readopt_acp_worker_session(run_id_live, host_live.launch(true), Some(current_pid()))
            .await
            .expect("second engine takeover");

        host_live.release_held_turn();
        host_live.wait_for_prompt_count(2).await;
        assert_eq!(
            host_live.prompts(),
            vec!["opencode brief", ACP_MAX_TOKENS_CONTINUATION_PROMPT],
            "active turn's on-disk length usage record must survive takeover and trigger continuation"
        );

        // Case B: Active turn's `length` usage record AND `end_turn` response
        // both land while the engine is down (buffered in the journal during
        // takeover replay).
        let host_buf = FakeAcpHost::start(vec![
            ScriptedTurn::held("end_turn"),
            ScriptedTurn::immediate("end_turn"),
        ])
        .await;
        let run_id_buf = "run-acp-takeover-usage-buffered";
        let (first_buf, _dir3) = test_server_state();
        attach_recording_tmux(&first_buf, run_id_buf, 17);
        first_buf
            .start_acp_worker_session(run_id_buf, host_buf.launch(true), "opencode buffered brief".to_owned())
            .await
            .expect("first buf start");
        host_buf.wait_for_prompt_count(1).await;
        drop(first_buf);

        // Write active turn usage AND release the held turn while no engine is attached.
        {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&host_buf.usage_jsonl_path)
                .expect("open usage.jsonl");
            writeln!(
                file,
                "{}",
                usage_entry(TEST_SESSION_ID, "msg-buf", "part-buf", "length", false, false)
            )
            .expect("write buffered turn usage");
        }
        host_buf.release_held_turn();
        tokio::time::sleep(Duration::from_millis(50)).await;

        let (second_buf, _dir4) = test_server_state();
        attach_recording_tmux(&second_buf, run_id_buf, 17);
        second_buf
            .readopt_acp_worker_session(run_id_buf, host_buf.launch(true), Some(current_pid()))
            .await
            .expect("second buf takeover");

        host_buf.wait_for_prompt_count(2).await;
        assert_eq!(
            host_buf.prompts(),
            vec!["opencode buffered brief", ACP_MAX_TOKENS_CONTINUATION_PROMPT],
            "response buffered during takeover must preserve usage truncation evidence and continue"
        );
    }

    #[tokio::test]
    async fn acp_wait_resume_records_written_only_after_confirmed_dispatch_and_preserves_writing_on_failure() {
        use crate::app::tests::{register_idle_worker_with_driver, test_server_state_with_fakes};
        use boss_engine_completion::wait_registry::DeclareWaitInput;
        use boss_protocol::{StopReason, WorkerEvent};

        let now = boss_engine_utils::epoch_time::now_epoch_secs();

        // 1. Confirmed ACP dispatch records `written` with transport-accurate detail.
        let host_ok = FakeAcpHost::start(vec![ScriptedTurn::held("end_turn"), ScriptedTurn::held("end_turn")]).await;
        let (server_ok, _dir_ok) = test_server_state_with_fakes();
        let run_ok = register_idle_worker_with_driver(&server_ok, 18, Some("opencode"));
        server_ok
            .work_db
            .start_execution_run(&run_ok, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
            .unwrap();
        // Hold completion with an unexpired wait while Turn 1 finishes so Turn 1's
        // Stop does not enqueue an unrelated completion nudge.
        server_ok
            .wait_registry
            .declare_with(
                DeclareWaitInput::builder()
                    .execution_id(&run_ok)
                    .reason("setup hold")
                    .duration_secs(600)
                    .now_epoch_secs(now)
                    .proposal_id("acp-ok-hold")
                    .build(),
            )
            .unwrap();
        server_ok
            .start_acp_worker_session(&run_ok, host_ok.launch(false), "initial brief".to_owned())
            .await
            .expect("ACP start");
        host_ok.wait_for_prompt_count(1).await;
        host_ok.release_held_turn();
        let controller_ok = server_ok.acp_workers.controller(&run_ok).expect("controller");
        wait_until_idle(&controller_ok).await;
        server_ok.live_worker_states.apply_event(
            18,
            &WorkerEvent::Stop {
                session_id: TEST_SESSION_ID.into(),
                stop_hook_active: false,
                stop_reason: StopReason::Completed,
            },
        );
        let wait_ok = server_ok
            .wait_registry
            .declare_with(
                DeclareWaitInput::builder()
                    .execution_id(&run_ok)
                    .reason("CI running")
                    .duration_secs(60)
                    .now_epoch_secs(now - 120)
                    .proposal_id("acp-ok")
                    .build(),
            )
            .unwrap()
            .wait_id
            .unwrap();
        assert_eq!(
            server_ok.completion_handler.wait_resume_suppression(&run_ok).unwrap(),
            None,
            "suppression"
        );
        assert!(
            server_ok.live_worker_states.wait_resume_token(&run_ok).is_some(),
            "wait_resume_token"
        );
        assert!(!server_ok.has_pending_probe(&run_ok), "pending_probe");
        assert!(!server_ok.has_in_flight_probe(&run_ok), "in_flight_probe");
        let outcome = server_ok.resume_expired_wait(&run_ok, now).await;
        assert_eq!(
            outcome,
            Some(ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Consumed))
        );
        let record_ok = server_ok
            .work_db
            .wait_resume_record(&wait_ok)
            .unwrap()
            .expect("wait resume record");
        assert_eq!(record_ok.state, "written");
        assert!(
            record_ok.detail.contains("ACP prompt dispatched"),
            "expected ACP-accurate detail, got: {}",
            record_ok.detail
        );
        host_ok.release_held_turn();

        // 2. Enqueue failure keeps durable state at `writing` (not `written`),
        // marks lifecycle Unconfirmed, and releases the in-flight claim.
        let host_err = FakeAcpHost::start(vec![ScriptedTurn::held("end_turn")]).await;
        let (server_err, _dir_err) = test_server_state_with_fakes();
        let run_err = register_idle_worker_with_driver(&server_err, 19, Some("opencode"));
        server_err
            .work_db
            .start_execution_run(&run_err, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
            .unwrap();
        server_err
            .wait_registry
            .declare_with(
                DeclareWaitInput::builder()
                    .execution_id(&run_err)
                    .reason("setup hold")
                    .duration_secs(600)
                    .now_epoch_secs(now)
                    .proposal_id("acp-err-hold")
                    .build(),
            )
            .unwrap();
        server_err
            .start_acp_worker_session(&run_err, host_err.launch(false), "initial brief".to_owned())
            .await
            .expect("ACP start");
        host_err.wait_for_prompt_count(1).await;
        host_err.release_held_turn();
        let controller_err = server_err.acp_workers.controller(&run_err).expect("controller");
        wait_until_idle(&controller_err).await;
        // Close the controller directly while keeping it registered so enqueue_prompt fails
        // inside `deliver_queued_probe_via_acp` rather than falling back to tmux.
        let _ = controller_err.close().await;
        if !server_err.acp_workers.contains(&run_err) {
            let (shutdown_tx, _shutdown_rx) = tokio::sync::oneshot::channel();
            assert!(server_err.acp_workers.insert(
                &run_err,
                host_err.launch(false),
                controller_err.clone(),
                StopDelivery::AcpClose,
                0,
                0,
                std::collections::HashSet::new(),
                shutdown_tx,
            ));
        }
        server_err.live_worker_states.apply_event(
            19,
            &WorkerEvent::Stop {
                session_id: TEST_SESSION_ID.into(),
                stop_hook_active: false,
                stop_reason: StopReason::Completed,
            },
        );
        let wait_err = server_err
            .wait_registry
            .declare_with(
                DeclareWaitInput::builder()
                    .execution_id(&run_err)
                    .reason("CI running")
                    .duration_secs(60)
                    .now_epoch_secs(now - 120)
                    .proposal_id("acp-enqueue-err")
                    .build(),
            )
            .unwrap()
            .wait_id
            .unwrap();
        let outcome = server_err.resume_expired_wait(&run_err, now).await;
        assert_eq!(
            outcome,
            Some(ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Unconfirmed))
        );
        let record_err = server_err
            .work_db
            .wait_resume_record(&wait_err)
            .unwrap()
            .expect("wait resume record");
        assert_eq!(
            record_err.state, "writing",
            "enqueue failure must not persist false `written` evidence"
        );
        assert!(
            !server_err.has_in_flight_probe(&run_err),
            "uncertain ACP failure must release the in-flight delivery claim"
        );

        // 3. Dispatch failure (session drops while queued) also preserves `writing`
        // and releases the in-flight claim without persisting `written`.
        let host_disp = FakeAcpHost::start(vec![ScriptedTurn::held("end_turn")]).await;
        let (server_disp, _dir_disp) = test_server_state_with_fakes();
        let run_disp = register_idle_worker_with_driver(&server_disp, 20, Some("opencode"));
        server_disp
            .work_db
            .start_execution_run(&run_disp, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
            .unwrap();
        server_disp
            .wait_registry
            .declare_with(
                DeclareWaitInput::builder()
                    .execution_id(&run_disp)
                    .reason("setup hold")
                    .duration_secs(600)
                    .now_epoch_secs(now)
                    .proposal_id("acp-disp-hold")
                    .build(),
            )
            .unwrap();
        server_disp
            .start_acp_worker_session(&run_disp, host_disp.launch(false), "initial brief".to_owned())
            .await
            .expect("ACP start");
        host_disp.wait_for_prompt_count(1).await;
        host_disp.release_held_turn();
        let controller_disp = server_disp.acp_workers.controller(&run_disp).expect("controller");
        wait_until_idle(&controller_disp).await;
        let launch_disp = host_disp.launch(false);
        drop(host_disp);
        if !server_disp.acp_workers.contains(&run_disp) {
            let (shutdown_tx, _shutdown_rx) = tokio::sync::oneshot::channel();
            assert!(server_disp.acp_workers.insert(
                &run_disp,
                launch_disp,
                controller_disp.clone(),
                StopDelivery::AcpClose,
                0,
                0,
                std::collections::HashSet::new(),
                shutdown_tx,
            ));
        }
        server_disp.live_worker_states.apply_event(
            20,
            &WorkerEvent::Stop {
                session_id: TEST_SESSION_ID.into(),
                stop_hook_active: false,
                stop_reason: StopReason::Completed,
            },
        );
        let wait_disp = server_disp
            .wait_registry
            .declare_with(
                DeclareWaitInput::builder()
                    .execution_id(&run_disp)
                    .reason("CI running")
                    .duration_secs(60)
                    .now_epoch_secs(now - 120)
                    .proposal_id("acp-dispatch-err")
                    .build(),
            )
            .unwrap()
            .wait_id
            .unwrap();
        let outcome = server_disp.resume_expired_wait(&run_disp, now).await;
        assert_eq!(
            outcome,
            Some(ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Unconfirmed))
        );
        let record_disp = server_disp
            .work_db
            .wait_resume_record(&wait_disp)
            .unwrap()
            .expect("wait resume record");
        assert_eq!(
            record_disp.state, "writing",
            "dispatch failure must not persist false `written` evidence"
        );
        assert!(!server_disp.has_in_flight_probe(&run_disp));
    }

    #[tokio::test]
    async fn acp_wait_resume_dispatched_on_stop_fanout_survives_triggering_stop_without_spurious_reply() {
        use crate::app::tests::{register_idle_worker_with_driver, test_server_state_with_fakes};
        use crate::app::worker_events;
        use boss_engine_completion::wait_registry::DeclareWaitInput;
        use boss_engine_runtime::events_socket::IncomingHookEvent;
        use boss_protocol::{StopReason, WorkerEvent};

        let host = FakeAcpHost::start(vec![ScriptedTurn::held("end_turn"), ScriptedTurn::held("end_turn")]).await;
        let (server, _dir) = test_server_state_with_fakes();
        let run_id = register_idle_worker_with_driver(&server, 21, Some("opencode"));
        server
            .work_db
            .start_execution_run(&run_id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
            .unwrap();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        server
            .wait_registry
            .declare_with(
                DeclareWaitInput::builder()
                    .execution_id(&run_id)
                    .reason("setup hold")
                    .duration_secs(600)
                    .now_epoch_secs(now)
                    .proposal_id("acp-fanout-hold")
                    .build(),
            )
            .unwrap();
        server
            .start_acp_worker_session(&run_id, host.launch(false), "initial brief".to_owned())
            .await
            .expect("ACP start");
        host.wait_for_prompt_count(1).await;
        host.release_held_turn();
        let controller = server.acp_workers.controller(&run_id).expect("controller");
        wait_until_idle(&controller).await;

        server.live_worker_states.apply_event(
            21,
            &WorkerEvent::UserPromptSubmit {
                session_id: TEST_SESSION_ID.into(),
                prompt: "work".into(),
            },
        );
        let wait_id = server
            .wait_registry
            .declare_with(
                DeclareWaitInput::builder()
                    .execution_id(&run_id)
                    .reason("CI running")
                    .duration_secs(60)
                    .now_epoch_secs(now - 120)
                    .proposal_id("acp-stop-fanout")
                    .build(),
            )
            .unwrap()
            .wait_id
            .unwrap();

        let stop_event = IncomingHookEvent::for_test(
            WorkerEvent::Stop {
                session_id: TEST_SESSION_ID.into(),
                stop_hook_active: false,
                stop_reason: StopReason::Completed,
            },
            Some(run_id.clone()),
            None,
        );
        worker_events::dispatch_worker_event_fanout(&server, &stop_event).await;

        let record = server
            .work_db
            .wait_resume_record(&wait_id)
            .unwrap()
            .expect("wait resume record");
        assert_eq!(record.state, "written");
        let probe_id = record.probe_id.expect("probe id");
        assert!(
            server.has_in_flight_probe(&run_id),
            "triggering Stop must not immediately remove the newly dispatched ACP WaitResume claim as a reply"
        );
        assert_eq!(
            server.probe_lifecycle_state(&probe_id),
            Some(ProbeDeliveryState::Consumed)
        );
        host.release_held_turn();
    }
}
