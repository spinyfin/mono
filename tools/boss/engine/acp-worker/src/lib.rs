//! Runtime-agnostic ACP v1 worker session controller over `boss-agent-host`
//! Unix domain sockets.
//!
//! This crate owns the wire-level lifecycle of one ACP v1 worker session:
//! - Connecting to a `boss-agent-host` Unix socket with opt-in takeover fencing
//!   (`Handshake::takeover`).
//! - Running caller-parameterized ACP v1 setup (`initialize` asserting
//!   `protocolVersion == 1` and optional `expected_agent_version`,
//!   `session/new` with caller-supplied `session_title`, and optional
//!   `expected_model_option` verification via `session/set_config_option`).
//! - Delivering the initial worker brief and subsequent follow-up prompts
//!   strictly single-flight (`WorkerPromptQueue`), with `Urgent` prompts
//!   cancelling any active turn via `session/cancel`.
//! - Orderly `session/close` (when advertised by
//!   `agentCapabilities.sessionCapabilities.close`).
//! - Client-restart takeover replay from `boss-agent-host` wire journals,
//!   reconstructing session metadata and registering still-unanswered
//!   `session/prompt` request ids on `boss_acp_client::connection::PreparedConnection`
//!   before reading live frames.
//!
//! The crate embeds no runtime names, version pins, provider prefixes, or
//! engine-core dependencies.

pub mod queue;
pub mod session;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use boss_acp_client::connection::{Connection, Incoming, PendingResponse};
use boss_acp_client::request_ids_equal;
use boss_acp_client::schema::{
    CancelNotification, ContentBlock, PromptRequest, PromptResponse, RequestId, TextContent,
};
use serde_json::Value;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;

pub use crate::queue::{EnqueueOutcome, InFlightPrompt, PromptPriority, QueuedPrompt, WorkerPromptQueue};
pub use crate::session::{
    AcpControllerTuning, AcpHostEndpoint, AcpSessionConfig, AcpSessionInfo, AcpStopReason, AcpTakeoverConfig,
    AcpTurnOutcome, AcpWorkerError, CloseOutcome, DEFAULT_CLIENT_NAME, DEFAULT_CLOSE_TIMEOUT, DEFAULT_CONNECT_TIMEOUT,
    DEFAULT_REQUEST_TIMEOUT, DEFAULT_TAKEOVER_TIMEOUT, DEFAULT_WRITE_TIMEOUT, JournalReplayState,
    build_initialize_request, build_new_session_request, merge_records_by_seq, read_journal_prefix,
    replay_journal_records,
};
use crate::session::{
    HostSocket, LiveBridge, WireEcho, answer_unattended_agent_request, close_session, initialize_session,
};

const COMMAND_CHANNEL_CAPACITY: usize = 64;
const EVENT_CHANNEL_CAPACITY: usize = 256;

/// Live status snapshot published by [`AcpWorkerController`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcpControllerStatus {
    pub connected: bool,
    pub busy: bool,
    pub queued_len: usize,
    pub cancel_requested: bool,
    pub closed: bool,
}

/// Ordered lifecycle and streaming events emitted by [`AcpWorkerController`].
#[derive(Debug, Clone)]
pub enum AcpWorkerEvent {
    PromptDispatched {
        prompt_id: Option<u64>,
        request_id: RequestId,
        wire_seq: Option<u64>,
    },
    SessionUpdate {
        params: Value,
        seq: u64,
    },
    TurnCompleted(AcpTurnOutcome),
    TurnFailed {
        request_id: RequestId,
        prompt_id: Option<u64>,
        error: String,
        seq: u64,
    },
    CancelSent {
        session_id: String,
    },
    SessionClosed(CloseOutcome),
    Disconnected {
        reason: String,
    },
}

/// Confirmation that a `session/prompt` request was durably journalled by
/// `boss-agent-host` and forwarded to the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchedPrompt {
    pub request_id: RequestId,
    /// Host journal sequence number of the `to_agent` `session/prompt` record,
    /// when observed before turn completion.
    pub wire_seq: Option<u64>,
}

/// Tracking handle returned when a brief or follow-up prompt is accepted by
/// [`AcpWorkerController`].
pub struct PromptHandle {
    prompt_id: u64,
    dispatched: Option<oneshot::Receiver<Result<DispatchedPrompt, AcpWorkerError>>>,
    completed: oneshot::Receiver<Result<AcpTurnOutcome, AcpWorkerError>>,
}

impl PromptHandle {
    /// Controller-local identifier for this queued prompt (used with
    /// [`AcpWorkerController::withdraw_prompt`]).
    pub fn prompt_id(&self) -> u64 {
        self.prompt_id
    }

    /// Waits until `boss-agent-host` has journalled the `session/prompt`
    /// request and echoed it on the wire (deterministic delivery confirmation).
    pub async fn wait_dispatched(&mut self) -> Result<DispatchedPrompt, AcpWorkerError> {
        let Some(rx) = self.dispatched.take() else {
            return Err(AcpWorkerError::Closed);
        };
        rx.await.map_err(|_| AcpWorkerError::Closed)?
    }

    /// Waits for the agent's JSON-RPC response to this prompt turn.
    pub async fn wait_completed(self) -> Result<AcpTurnOutcome, AcpWorkerError> {
        self.completed.await.map_err(|_| AcpWorkerError::Closed)?
    }
}

/// Cloneable handle controlling one live ACP v1 worker session over a
/// `boss-agent-host` Unix socket.
#[derive(Clone)]
pub struct AcpWorkerController {
    inner: Arc<ControllerInner>,
}

#[derive(bon::Builder)]
struct ControllerInner {
    session: AcpSessionInfo,
    commands: mpsc::Sender<Command>,
    events: broadcast::Sender<AcpWorkerEvent>,
    /// Pre-subscribed receiver created before spawning the actor so events
    /// emitted immediately after takeover (e.g. a coalesced post-boundary
    /// `TurnCompleted`) are buffered until the first [`AcpWorkerController::subscribe`]
    /// call rather than dropped.
    initial_events: Mutex<Option<broadcast::Receiver<AcpWorkerEvent>>>,
    status: watch::Receiver<AcpControllerStatus>,
    last_seq: watch::Receiver<u64>,
    replay_completed_turns: Vec<AcpTurnOutcome>,
    _actor_task: Arc<AbortOnDrop>,
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl AcpWorkerController {
    /// Connects to a fresh `boss-agent-host` socket with takeover fencing,
    /// executes ACP v1 session setup parameterized by `session_config`, and
    /// starts the controller loop.
    pub async fn connect_and_initialize(
        endpoint: &AcpHostEndpoint,
        session_config: &AcpSessionConfig,
        tuning: AcpControllerTuning,
    ) -> Result<Self, AcpWorkerError> {
        let mut host = HostSocket::connect(endpoint, 1, tuning.connect_timeout, tuning.write_timeout).await?;
        let replayed = host.drain_until_takeover(tuning.takeover_timeout).await?;
        let initial_seq = replayed.iter().map(|record| record.seq).max().unwrap_or(0);
        let (last_seq_tx, last_seq_rx) = watch::channel(initial_seq);

        let (prepared, bridge_starter) = host.into_bridge(1, last_seq_tx);
        let (connection, mut incoming) = prepared.start();
        let mut live_bridge = bridge_starter.spawn();

        let session = match initialize_session(
            &connection,
            &mut incoming,
            &mut live_bridge.from_agent_seq_rx,
            session_config,
            tuning.request_timeout,
        )
        .await
        {
            Ok(session) => session,
            Err(error) => {
                live_bridge.abort();
                return Err(error);
            }
        };

        Ok(Self::spawn_actor(
            ActorStart::builder()
                .session(session)
                .connection(connection)
                .incoming(incoming)
                .live_bridge(live_bridge)
                .last_seq_rx(last_seq_rx)
                .tuning(tuning)
                .build(),
        ))
    }

    /// Takes over an existing `boss-agent-host` session after a client
    /// disconnect or engine restart.
    ///
    /// Drains journal records up to `boss-agent-host`'s takeover boundary,
    /// reconstructs session metadata and any unanswered `session/prompt`
    /// requests (requiring an on-disk `journal_path` whenever
    /// `replay_from > 1` so earlier in-flight prompts and request-id
    /// high-water marks are never lost), registers those in-flight request ids
    /// via `PreparedConnection::expect_response` before reading live frames,
    /// and resumes single-flight control without interrupting the worker.
    pub async fn takeover(
        endpoint: &AcpHostEndpoint,
        takeover: &AcpTakeoverConfig,
        tuning: AcpControllerTuning,
    ) -> Result<Self, AcpWorkerError> {
        let prefix = if takeover.replay_from > 1 {
            let Some(path) = &takeover.journal_path else {
                return Err(AcpWorkerError::JournalRequiredForIncrementalTakeover {
                    replay_from: takeover.replay_from,
                });
            };
            read_journal_prefix(path, Some(takeover.replay_from))?
        } else {
            Vec::new()
        };

        let mut host = HostSocket::connect(
            endpoint,
            takeover.replay_from,
            tuning.connect_timeout,
            tuning.write_timeout,
        )
        .await?;
        let socket_replayed = host.drain_until_takeover(tuning.takeover_timeout).await?;

        let merged = merge_records_by_seq(prefix, socket_replayed);
        let replay = replay_journal_records(&merged);
        let session = replay.into_session_info(takeover.known_session.as_ref())?;

        let (last_seq_tx, last_seq_rx) = watch::channel(replay.last_seq);
        let (prepared, bridge_starter) = host.into_bridge(replay.next_request_id(), last_seq_tx);

        let mut pending_prompts = Vec::new();
        let mut queue = WorkerPromptQueue::new();
        for open in &replay.in_flight_prompts {
            let pending = prepared
                .expect_response::<PromptResponse>(open.id.clone(), &open.method)
                .map_err(|err| AcpWorkerError::Connection(err.to_string()))?;
            pending_prompts.push(PendingPrompt {
                request_id: open.id.clone(),
                prompt_id: None,
                pending,
            });
        }
        if let Some(latest) = replay.in_flight_prompts.last() {
            queue.track_external_in_flight(latest.id.clone(), Some(latest.seq), replay.cancel_sent_for_active_turn);
        }

        let (connection, incoming) = prepared.start();
        let live_bridge = bridge_starter.spawn();

        for open_agent_req in &replay.unanswered_agent_requests {
            answer_unattended_agent_request(&connection, open_agent_req.id.clone(), &open_agent_req.method).await;
        }

        Ok(Self::spawn_actor(
            ActorStart::builder()
                .session(session)
                .connection(connection)
                .incoming(incoming)
                .live_bridge(live_bridge)
                .last_seq_rx(last_seq_rx)
                .tuning(tuning)
                .queue(queue)
                .pending_prompts(pending_prompts)
                .replay_completed_turns(replay.completed_turns)
                .build(),
        ))
    }

    fn spawn_actor(start: ActorStart) -> Self {
        let initial_status = AcpControllerStatus {
            connected: true,
            busy: start.queue.is_busy(),
            queued_len: start.queue.queued_len(),
            cancel_requested: start.queue.cancel_requested(),
            closed: false,
        };
        let (commands_tx, commands_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
        let (events_tx, initial_events_rx) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let (status_tx, status_rx) = watch::channel(initial_status);

        let session = start.session.clone();
        let replay_completed_turns = start.replay_completed_turns;
        let actor = ControllerActor {
            session: start.session,
            connection: start.connection,
            incoming: start.incoming,
            live_bridge: start.live_bridge,
            queue: start.queue,
            pending_prompts: start.pending_prompts,
            watchers: HashMap::new(),
            commands: commands_rx,
            events: events_tx.clone(),
            status: status_tx,
            tuning: start.tuning,
        };
        let task = tokio::spawn(actor.run());

        Self {
            inner: Arc::new(ControllerInner {
                session,
                commands: commands_tx,
                events: events_tx,
                initial_events: Mutex::new(Some(initial_events_rx)),
                status: status_rx,
                last_seq: start.last_seq_rx,
                replay_completed_turns,
                _actor_task: Arc::new(AbortOnDrop(task)),
            }),
        }
    }

    /// Established ACP session metadata.
    pub fn session_info(&self) -> &AcpSessionInfo {
        &self.inner.session
    }

    /// Turns whose `session/prompt` response already appeared during takeover
    /// journal replay before the live boundary.
    pub fn replay_completed_turns(&self) -> &[AcpTurnOutcome] {
        &self.inner.replay_completed_turns
    }

    /// Highest `boss-agent-host` journal sequence number observed so far.
    pub fn last_seq(&self) -> u64 {
        *self.inner.last_seq.borrow()
    }

    /// Current live controller status snapshot.
    pub fn status(&self) -> AcpControllerStatus {
        *self.inner.status.borrow()
    }

    /// True while a `session/prompt` turn is currently in flight.
    pub fn is_busy(&self) -> bool {
        self.status().busy
    }

    /// Number of follow-up prompts waiting in the single-flight queue.
    pub fn queued_len(&self) -> usize {
        self.status().queued_len
    }

    /// Subscribes to lifecycle and streaming events emitted by this session.
    ///
    /// The first subscriber receives a channel pre-subscribed before the actor
    /// task was spawned so immediate post-takeover events (such as a coalesced
    /// `TurnCompleted`) are never dropped.
    pub fn subscribe(&self) -> broadcast::Receiver<AcpWorkerEvent> {
        if let Ok(mut guard) = self.inner.initial_events.lock()
            && let Some(rx) = guard.take()
        {
            return rx;
        }
        self.inner.events.subscribe()
    }

    /// Delivers the initial worker brief via `session/prompt` (at
    /// [`PromptPriority::Normal`]).
    pub async fn send_brief(&self, brief: impl Into<String>) -> Result<PromptHandle, AcpWorkerError> {
        self.enqueue_prompt(brief, PromptPriority::Normal).await
    }

    /// Enqueues a prompt for single-flight `session/prompt` delivery.
    ///
    /// When the session is idle, the prompt is dispatched immediately. When a
    /// turn is already in flight, `Normal` prompts wait in FIFO order while
    /// `Urgent` prompts sit ahead of queued `Normal` prompts and trigger
    /// `session/cancel` for the active turn.
    pub async fn enqueue_prompt(
        &self,
        text: impl Into<String>,
        priority: PromptPriority,
    ) -> Result<PromptHandle, AcpWorkerError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.inner
            .commands
            .send(Command::EnqueuePrompt {
                text: text.into(),
                priority,
                reply: reply_tx,
            })
            .await
            .map_err(|_| AcpWorkerError::Closed)?;
        reply_rx.await.map_err(|_| AcpWorkerError::Closed)?
    }

    /// Withdraws a still-queued prompt before it is dispatched. Returns `true`
    /// if the prompt was removed, or `false` if it was already dispatched,
    /// completed, or unknown.
    pub async fn withdraw_prompt(&self, prompt_id: u64) -> Result<bool, AcpWorkerError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.inner
            .commands
            .send(Command::WithdrawPrompt {
                prompt_id,
                reply: reply_tx,
            })
            .await
            .map_err(|_| AcpWorkerError::Closed)?;
        reply_rx.await.map_err(|_| AcpWorkerError::Closed)
    }

    /// Sends ACP `session/cancel` for the active turn, if a turn is in flight
    /// and cancel has not yet been requested for it.
    pub async fn cancel_active_turn(&self) -> Result<bool, AcpWorkerError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.inner
            .commands
            .send(Command::CancelActiveTurn { reply: reply_tx })
            .await
            .map_err(|_| AcpWorkerError::Closed)?;
        reply_rx.await.map_err(|_| AcpWorkerError::Closed)?
    }

    /// Waits until no turn is in flight and no follow-up prompts remain queued.
    pub async fn wait_idle(&self) -> Result<(), AcpWorkerError> {
        let mut rx = self.inner.status.clone();
        loop {
            let status = *rx.borrow_and_update();
            if !status.busy && status.queued_len == 0 {
                return Ok(());
            }
            if !status.connected {
                return Err(AcpWorkerError::HostClosed);
            }
            if rx.changed().await.is_err() {
                return Err(AcpWorkerError::Closed);
            }
        }
    }

    /// Orderly session shutdown: sends `session/close` when advertised by
    /// `agentCapabilities.sessionCapabilities.close`, then closes the socket
    /// writer and stops the controller task.
    pub async fn close(&self) -> Result<CloseOutcome, AcpWorkerError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.inner
            .commands
            .send(Command::Close { reply: reply_tx })
            .await
            .map_err(|_| AcpWorkerError::Closed)?;
        reply_rx.await.map_err(|_| AcpWorkerError::Closed)?
    }

    /// Disconnects the client socket without sending `session/close` or
    /// `session/cancel`, leaving `boss-agent-host` and the agent running for a
    /// subsequent [`Self::takeover`].
    pub async fn disconnect(&self) {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .inner
            .commands
            .send(Command::Disconnect { reply: reply_tx })
            .await
            .is_ok()
        {
            let _ = reply_rx.await;
        }
    }
}

enum Command {
    EnqueuePrompt {
        text: String,
        priority: PromptPriority,
        reply: oneshot::Sender<Result<PromptHandle, AcpWorkerError>>,
    },
    WithdrawPrompt {
        prompt_id: u64,
        reply: oneshot::Sender<bool>,
    },
    CancelActiveTurn {
        reply: oneshot::Sender<Result<bool, AcpWorkerError>>,
    },
    Close {
        reply: oneshot::Sender<Result<CloseOutcome, AcpWorkerError>>,
    },
    Disconnect {
        reply: oneshot::Sender<()>,
    },
}

struct PendingPrompt {
    request_id: RequestId,
    prompt_id: Option<u64>,
    pending: PendingResponse<PromptResponse>,
}

struct PromptWatcher {
    dispatched: Option<oneshot::Sender<Result<DispatchedPrompt, AcpWorkerError>>>,
    completed: Option<oneshot::Sender<Result<AcpTurnOutcome, AcpWorkerError>>>,
}

#[derive(bon::Builder)]
struct ActorStart {
    session: AcpSessionInfo,
    connection: Connection,
    incoming: mpsc::UnboundedReceiver<Incoming>,
    live_bridge: LiveBridge,
    last_seq_rx: watch::Receiver<u64>,
    tuning: AcpControllerTuning,
    #[builder(default)]
    queue: WorkerPromptQueue,
    #[builder(default)]
    pending_prompts: Vec<PendingPrompt>,
    #[builder(default)]
    replay_completed_turns: Vec<AcpTurnOutcome>,
}

#[derive(bon::Builder)]
struct ControllerActor {
    session: AcpSessionInfo,
    connection: Connection,
    incoming: mpsc::UnboundedReceiver<Incoming>,
    live_bridge: LiveBridge,
    queue: WorkerPromptQueue,
    pending_prompts: Vec<PendingPrompt>,
    watchers: HashMap<u64, PromptWatcher>,
    commands: mpsc::Receiver<Command>,
    events: broadcast::Sender<AcpWorkerEvent>,
    status: watch::Sender<AcpControllerStatus>,
    tuning: AcpControllerTuning,
}

impl ControllerActor {
    async fn run(mut self) {
        let mut echo_open = true;
        loop {
            tokio::select! {
                biased;
                echo = self.live_bridge.to_agent_echo_rx.recv(), if echo_open => {
                    match echo {
                        Some(echo) => self.handle_wire_echo(echo),
                        None => echo_open = false,
                    }
                }
                event = self.incoming.recv() => {
                    match event {
                        Some(incoming) => {
                            if !self.handle_incoming(incoming).await {
                                break;
                            }
                        }
                        None => {
                            self.handle_disconnected("agent stream ended".to_owned());
                            break;
                        }
                    }
                }
                command = self.commands.recv() => {
                    let Some(command) = command else {
                        break;
                    };
                    if !self.handle_command(command).await {
                        break;
                    }
                }
            }
        }
        self.live_bridge.abort();
    }

    fn publish_status(&self, connected: bool, closed: bool) {
        let next = AcpControllerStatus {
            connected,
            busy: self.queue.is_busy(),
            queued_len: self.queue.queued_len(),
            cancel_requested: self.queue.cancel_requested(),
            closed,
        };
        let _ = self.status.send_if_modified(|current| {
            if *current != next {
                *current = next;
                true
            } else {
                false
            }
        });
    }

    fn handle_wire_echo(&mut self, echo: WireEcho) {
        let Ok(Value::Object(message)) = serde_json::from_str::<Value>(&echo.line) else {
            return;
        };
        let method = message.get("method").and_then(Value::as_str);
        if method == Some("session/prompt")
            && let Some(id) = message
                .get("id")
                .and_then(|val| serde_json::from_value::<RequestId>(val.clone()).ok())
        {
            self.queue.note_wire_prompt_seq(&id, echo.seq);
            let prompt_id = self
                .queue
                .in_flight()
                .filter(|active| request_ids_equal(&active.request_id, &id))
                .and_then(|active| active.prompt_id);
            if let Some(pid) = prompt_id
                && let Some(watcher) = self.watchers.get_mut(&pid)
                && let Some(tx) = watcher.dispatched.take()
            {
                let _ = tx.send(Ok(DispatchedPrompt {
                    request_id: id.clone(),
                    wire_seq: Some(echo.seq),
                }));
            }
            let _ = self.events.send(AcpWorkerEvent::PromptDispatched {
                prompt_id,
                request_id: id,
                wire_seq: Some(echo.seq),
            });
        } else if method == Some("session/cancel") {
            self.queue.note_wire_cancel_sent();
            self.publish_status(true, false);
        }
    }

    async fn handle_command(&mut self, command: Command) -> bool {
        match command {
            Command::EnqueuePrompt { text, priority, reply } => {
                let outcome = self.queue.enqueue(text, priority);
                let (dispatched_tx, dispatched_rx) = oneshot::channel();
                let (completed_tx, completed_rx) = oneshot::channel();
                self.watchers.insert(
                    outcome.prompt_id,
                    PromptWatcher {
                        dispatched: Some(dispatched_tx),
                        completed: Some(completed_tx),
                    },
                );
                let handle = PromptHandle {
                    prompt_id: outcome.prompt_id,
                    dispatched: Some(dispatched_rx),
                    completed: completed_rx,
                };
                if outcome.should_cancel_active_turn
                    && let Err(error) = self.send_cancel_notification().await
                {
                    self.queue.clear_cancel_requested();
                    self.queue.withdraw(outcome.prompt_id);
                    self.watchers.remove(&outcome.prompt_id);
                    self.publish_status(true, false);
                    let _ = reply.send(Err(error));
                    return true;
                }
                let _ = reply.send(Ok(handle));
                self.try_dispatch_next().await;
                self.publish_status(true, false);
                true
            }
            Command::WithdrawPrompt { prompt_id, reply } => {
                let removed = self.queue.withdraw(prompt_id).is_some();
                if removed && let Some(mut watcher) = self.watchers.remove(&prompt_id) {
                    if let Some(tx) = watcher.dispatched.take() {
                        let _ = tx.send(Err(AcpWorkerError::PromptWithdrawn));
                    }
                    if let Some(tx) = watcher.completed.take() {
                        let _ = tx.send(Err(AcpWorkerError::PromptWithdrawn));
                    }
                }
                self.publish_status(true, false);
                let _ = reply.send(removed);
                true
            }
            Command::CancelActiveTurn { reply } => {
                if !self.queue.request_cancel() {
                    let _ = reply.send(Ok(false));
                    return true;
                }
                let result = match self.send_cancel_notification().await {
                    Ok(()) => Ok(true),
                    Err(error) => {
                        self.queue.clear_cancel_requested();
                        Err(error)
                    }
                };
                self.publish_status(true, false);
                let _ = reply.send(result);
                true
            }
            Command::Close { reply } => {
                for queued in self.queue.drain_queued() {
                    if let Some(mut watcher) = self.watchers.remove(&queued.prompt_id) {
                        if let Some(tx) = watcher.dispatched.take() {
                            let _ = tx.send(Err(AcpWorkerError::Closed));
                        }
                        if let Some(tx) = watcher.completed.take() {
                            let _ = tx.send(Err(AcpWorkerError::Closed));
                        }
                    }
                }
                let result = close_session(&self.connection, &self.session, self.tuning.close_timeout).await;
                for (_, mut watcher) in self.watchers.drain() {
                    if let Some(tx) = watcher.dispatched.take() {
                        let _ = tx.send(Err(AcpWorkerError::Closed));
                    }
                    if let Some(tx) = watcher.completed.take() {
                        let _ = tx.send(Err(AcpWorkerError::Closed));
                    }
                }
                if let Ok(outcome) = result {
                    let _ = self.events.send(AcpWorkerEvent::SessionClosed(outcome));
                }
                self.publish_status(false, true);
                let _ = reply.send(result);
                false
            }
            Command::Disconnect { reply } => {
                self.fail_all_watchers(|| AcpWorkerError::Closed);
                self.publish_status(false, false);
                let _ = reply.send(());
                false
            }
        }
    }

    async fn send_cancel_notification(&self) -> Result<(), AcpWorkerError> {
        let notification = CancelNotification::new(self.session.session_id.clone());
        self.connection
            .send_notification(&notification)
            .await
            .map_err(|err| AcpWorkerError::Connection(err.to_string()))?;
        let _ = self.events.send(AcpWorkerEvent::CancelSent {
            session_id: self.session.session_id.clone(),
        });
        Ok(())
    }

    async fn try_dispatch_next(&mut self) {
        while let Some(next) = self.queue.pop_next_for_dispatch() {
            let prompt_id = next.prompt_id;
            let request = PromptRequest::new(
                self.session.session_id.clone(),
                vec![ContentBlock::Text(TextContent::new(&next.text))],
            );
            match self.connection.send_request(&request).await {
                Ok(pending) => {
                    let request_id = pending.id().clone();
                    self.queue.mark_in_flight(next, request_id.clone());
                    self.pending_prompts.push(PendingPrompt {
                        request_id,
                        prompt_id: Some(prompt_id),
                        pending,
                    });
                    return;
                }
                Err(error) => {
                    let reason = error.to_string();
                    if let Some(mut watcher) = self.watchers.remove(&prompt_id) {
                        if let Some(tx) = watcher.dispatched.take() {
                            let _ = tx.send(Err(AcpWorkerError::Connection(reason.clone())));
                        }
                        if let Some(tx) = watcher.completed.take() {
                            let _ = tx.send(Err(AcpWorkerError::Connection(reason)));
                        }
                    }
                }
            }
        }
    }

    async fn handle_incoming(&mut self, incoming: Incoming) -> bool {
        match incoming {
            Incoming::ResponseArrived { id, .. } => {
                let seq = self.live_bridge.from_agent_seq_rx.try_recv().unwrap_or(0);
                let Some(pos) = self
                    .pending_prompts
                    .iter()
                    .position(|entry| request_ids_equal(&entry.request_id, &id))
                else {
                    return true;
                };
                let entry = self.pending_prompts.remove(pos);
                let finished_meta = self.queue.note_prompt_finished(&entry.request_id);
                let prompt_id = entry
                    .prompt_id
                    .or_else(|| finished_meta.as_ref().and_then(|meta| meta.prompt_id));
                let wire_seq = finished_meta.as_ref().and_then(|meta| meta.wire_seq);

                match entry.pending.response().await {
                    Ok(response) => {
                        let outcome = AcpTurnOutcome {
                            request_id: entry.request_id.clone(),
                            prompt_id,
                            stop_reason: AcpStopReason::from(response.stop_reason),
                            seq,
                        };
                        if let Some(pid) = prompt_id
                            && let Some(mut watcher) = self.watchers.remove(&pid)
                        {
                            if let Some(tx) = watcher.dispatched.take() {
                                let _ = tx.send(Ok(DispatchedPrompt {
                                    request_id: entry.request_id,
                                    wire_seq,
                                }));
                            }
                            if let Some(tx) = watcher.completed.take() {
                                let _ = tx.send(Ok(outcome.clone()));
                            }
                        }
                        let _ = self.events.send(AcpWorkerEvent::TurnCompleted(outcome));
                    }
                    Err(error) => {
                        let worker_error = AcpWorkerError::from(error);
                        let error_text = worker_error.to_string();
                        if let Some(pid) = prompt_id
                            && let Some(mut watcher) = self.watchers.remove(&pid)
                        {
                            if let Some(tx) = watcher.dispatched.take() {
                                let _ = tx.send(Ok(DispatchedPrompt {
                                    request_id: entry.request_id.clone(),
                                    wire_seq,
                                }));
                            }
                            if let Some(tx) = watcher.completed.take() {
                                let _ = tx.send(Err(worker_error));
                            }
                        }
                        let _ = self.events.send(AcpWorkerEvent::TurnFailed {
                            request_id: entry.request_id,
                            prompt_id,
                            error: error_text,
                            seq,
                        });
                    }
                }
                self.try_dispatch_next().await;
                self.publish_status(true, false);
                true
            }
            Incoming::Notification { method, params, .. } => {
                let seq = self.live_bridge.from_agent_seq_rx.try_recv().unwrap_or(0);
                if method == "session/update" {
                    let _ = self.events.send(AcpWorkerEvent::SessionUpdate { params, seq });
                }
                true
            }
            Incoming::Request { id, method, .. } => {
                let _ = self.live_bridge.from_agent_seq_rx.try_recv();
                answer_unattended_agent_request(&self.connection, id, &method).await;
                true
            }
            Incoming::UnmatchedResponse { .. } | Incoming::Malformed { .. } => {
                let _ = self.live_bridge.from_agent_seq_rx.try_recv();
                true
            }
            Incoming::Closed(reason) => {
                self.handle_disconnected(reason.to_string());
                false
            }
        }
    }

    fn handle_disconnected(&mut self, reason: String) {
        self.pending_prompts.clear();
        self.queue.drain_queued();
        self.fail_all_watchers(|| AcpWorkerError::HostClosed);
        self.publish_status(false, false);
        let _ = self.events.send(AcpWorkerEvent::Disconnected { reason });
    }

    fn fail_all_watchers(&mut self, make_error: impl Fn() -> AcpWorkerError) {
        for (_, mut watcher) in self.watchers.drain() {
            if let Some(tx) = watcher.dispatched.take() {
                let _ = tx.send(Err(make_error()));
            }
            if let Some(tx) = watcher.completed.take() {
                let _ = tx.send(Err(make_error()));
            }
        }
    }
}
