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
use std::path::Path;
use std::sync::Mutex;

use boss_engine_acp_worker::{AcpControllerTuning, AcpWorkerController};
use boss_engine_driver::{AcpWorkerLaunch, StopDelivery};
use boss_protocol::{ProbeDeliveryState, ProbeResumeEvidence};
use serde::Deserialize;

use super::probes::{ProbeDispatchOutcome, ProbeRequeueOutcome};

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

/// One live ACP worker session plus the bounded-continuation and usage-key
/// correlation state the event pump mutates as turns complete.
pub(crate) struct AcpWorkerEntry {
    pub(crate) controller: AcpWorkerController,
    pub(crate) launch: AcpWorkerLaunch,
    /// Stop transport recorded when the session attached. Used as fallback if
    /// the execution's driver is not registered in the default global registry.
    stop_delivery: StopDelivery,
    /// Consecutive truncated turns in the current turn sequence. Reset by any
    /// non-truncated completion.
    consecutive_max_tokens: u8,
    /// Root-session `usage.jsonl` keys already consumed by completed turns so a
    /// later normal turn never inherits a previous turn's `finish_reason`.
    seen_usage_keys: HashSet<UsageRecordKey>,
}

impl AcpWorkerEntry {
    fn new(
        controller: AcpWorkerController,
        launch: AcpWorkerLaunch,
        stop_delivery: StopDelivery,
        seen_usage_keys: HashSet<UsageRecordKey>,
    ) -> Self {
        Self {
            controller,
            launch,
            stop_delivery,
            consecutive_max_tokens: 0,
            seen_usage_keys,
        }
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
    pub(crate) fn insert(
        &self,
        run_id: &str,
        launch: AcpWorkerLaunch,
        controller: AcpWorkerController,
        stop_delivery: StopDelivery,
        seen_usage_keys: HashSet<UsageRecordKey>,
    ) -> bool {
        let mut entries = self.entries.lock().expect("acp worker registry mutex poisoned");
        if entries.contains_key(run_id) {
            return false;
        }
        entries.insert(
            run_id.to_owned(),
            AcpWorkerEntry::new(controller, launch, stop_delivery, seen_usage_keys),
        );
        true
    }

    pub(crate) fn controller(&self, run_id: &str) -> Option<AcpWorkerController> {
        self.entries
            .lock()
            .expect("acp worker registry mutex poisoned")
            .get(run_id)
            .map(|entry| entry.controller.clone())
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
            .map(|entry| (entry.controller, entry.launch, entry.stop_delivery))
    }

    /// Scan any new root-session, non-subagent, non-compaction records in the
    /// run's `usage.jsonl` sidecar, mark them consumed, and report whether the
    /// final new root step ended with `finish_reason == "length"`.
    ///
    /// Returns `false` when no `usage_jsonl_path` is configured or when no new
    /// root-session record carries `finish_reason == "length"`.
    pub(crate) fn consume_usage_truncation(&self, run_id: &str, root_session_id: &str) -> bool {
        let mut entries = self.entries.lock().expect("acp worker registry mutex poisoned");
        let Some(entry) = entries.get_mut(run_id) else {
            return false;
        };
        let Some(path) = entry.launch.usage_jsonl_path.as_deref() else {
            return false;
        };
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
            if entry.seen_usage_keys.insert(key) {
                last_new_finish_reason = record.finish_reason;
            }
        }
        last_new_finish_reason.as_deref() == Some("length")
    }

    /// Record one completed turn's truncation state and return the resulting
    /// consecutive-truncation count. A non-truncated turn resets the sequence
    /// to zero.
    pub(crate) fn note_turn_stop_reason(&self, run_id: &str, truncated: bool) -> Option<u8> {
        let mut entries = self.entries.lock().expect("acp worker registry mutex poisoned");
        let entry = entries.get_mut(run_id)?;
        entry.consecutive_max_tokens = if truncated {
            entry.consecutive_max_tokens.saturating_add(1)
        } else {
            0
        };
        Some(entry.consecutive_max_tokens)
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

        if !self
            .acp_workers
            .insert(run_id, launch, controller.clone(), stop_delivery, seen_usage_keys)
        {
            controller.disconnect().await;
            return Ok(());
        }
        self.start_acp_event_pump(run_id, controller.clone());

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
        let seen_usage_keys = launch
            .usage_jsonl_path
            .as_deref()
            .map(|path| seed_usage_keys(path, &controller.session_info().session_id))
            .unwrap_or_default();

        if !self
            .acp_workers
            .insert(run_id, launch, controller.clone(), stop_delivery, seen_usage_keys)
        {
            controller.disconnect().await;
            return Ok(());
        }
        self.start_acp_event_pump(run_id, controller);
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
        self.set_probe_lifecycle(&probe_id, ProbeDeliveryState::Injected);
        self.mark_probe_written(&probe_id);
        let dispatch_result = match controller
            .enqueue_prompt(probe.text.clone(), boss_engine_acp_worker::PromptPriority::Normal)
            .await
        {
            Ok(mut handle) => {
                let acp_prompt_id = handle.prompt_id();
                match tokio::time::timeout_at(deadline, handle.wait_dispatched()).await {
                    Ok(Ok(_)) => Ok(acp_prompt_id),
                    Ok(Err(error)) => Err(format!("ACP session/prompt dispatch failed: {error}")),
                    Err(_) => Err("ACP session/prompt dispatch exceeded probe deadline".to_owned()),
                }
            }
            Err(error) => Err(format!("ACP probe enqueue failed: {error}")),
        };
        match dispatch_result {
            Ok(acp_prompt_id) => {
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
                                            "agentInfo": { "name": "fake-acp", "version": "1.0.0" },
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
            AcpWorkerLaunch {
                socket_path: self.socket_path.clone(),
                session_config: AcpSessionConfig::builder()
                    .cwd(self._dir.path().to_path_buf())
                    .session_title("acp-test-run")
                    .expected_agent_version("1.0.0")
                    .build(),
                journal_path: Some(self.journal_path.clone()),
                usage_jsonl_path: with_usage.then(|| self.usage_jsonl_path.clone()),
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

        // Force a short confirm window by cancelling against an unresponsive turn
        // whose confirm deadline expires quickly (wait: default confirm_window
        // is 10s when no driver plan is registered, so disconnect the host after
        // observing `session/cancel` to verify `WorkerGone` fails closed without
        // sending the probe prompt!).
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
}
