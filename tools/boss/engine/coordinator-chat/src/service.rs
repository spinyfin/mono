//! The engine's chat service for one coordinator generation.
//!
//! The service attaches to the agent host's socket, verifies who is listening,
//! and runs the conversation reducer live over the host's journal records. It
//! drives the turn queue (one `session/prompt` at a time, engine prompts ahead
//! of the operator's), writes the intent log before it tells the app a message
//! was accepted, publishes completed items and offset-carrying streaming
//! deltas, and answers fetches from the reducer. After an engine restart it
//! recovers from the generation's files (snapshot, wire journal, intent log)
//! and reconnects, replaying only what it has not seen.
//!
//! What it does not do: start or restart the coordinator, set up the ACP
//! session (`initialize`, `session/new`, model and mode), or deliver the
//! handoff. A service over a host whose session is not yet established accepts
//! and queues messages and sends none until the reducer sees a session. The
//! runtime coordinator lifecycle (`coordinator_tmux::chat_backend`) creates
//! and adopts services after completing ACP setup.
//!
//! # Wire contract with the app
//!
//! [`ChatService::subscribe`] yields what to publish on the
//! `coordinator.chat` topic ([`ChatPush`] becomes a
//! [`boss_protocol::TopicEventPayload::CoordinatorChat`]). Publishing is
//! lossy by design: the channel is bounded, and a subscriber that falls behind
//! is told how many it missed. The app recovers with [`ChatService::fetch`],
//! which is why deltas carry their offset. A push is never the only way to
//! learn something.

mod actor;
mod cancellation;
mod launch_mode;
mod lines;
pub use launch_mode::CodexLaunchModeGate;
mod push;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use boss_protocol::{CoordinatorChatFetchOutcome, CoordinatorChatOperation, CoordinatorChatOutcome};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use self::actor::{Actor, ActorInit, Command, OperatorSend};
pub use self::push::{ChatPush, DELTA_PUBLISH_INTERVAL};

use crate::intent::{IntentRecordKind, WithdrawReason, read_intent_file_if_exists};
use crate::queue::{PromptOrigin, QueuedPrompt};
use crate::redact::CredentialRedactor;
use crate::reducer::DEFAULT_TOOL_TEXT_LIMIT;
use crate::retention::Generation;
use crate::snapshot::{
    DEFAULT_SNAPSHOT_INTERVAL_RECORDS, SnapshotLoadStatus, UnsentDispatchPolicy, recover_from_files,
};
use crate::turns::{ActiveThreadFilter, AttributionSnapshot, ThreadBindings, ThreadFilterGate};
pub use boss_engine_agent_host_client::{ConnectError, HostConnection, HostEndpoint, HostFrame, LinkError, WriteHook};

/// Lightweight lifecycle snapshot of one native agent item, used to compute
/// running-agent counts across the whole live conversation without cloning
/// messages or tool outputs.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentLifecycleEntry {
    pub item_id: String,
    pub seq: u64,
    pub updated_seq: u64,
    pub ts_ms: u64,
    pub agent: boss_protocol::CoordinatorChatAgentItem,
}

/// How many pushes a subscriber may fall behind by before it is told it missed
/// some. At the publish interval and a busy stream this is minutes of slack;
/// a subscriber that is further behind fetches instead.
const PUSH_CHANNEL_CAPACITY: usize = 1024;

/// Commands waiting for the task that owns the generation.
const COMMAND_CHANNEL_CAPACITY: usize = 64;

/// Inactivity bound while waiting for the host's takeover boundary after
/// connecting. Not a measured limit: each host frame received before the
/// boundary extends the wait by this duration, so a slow replay that is
/// still sending records is not cut off. An older host that never sends a
/// boundary still stops the service instead of waiting forever in
/// `CatchingUp`.
pub const DEFAULT_TAKEOVER_TIMEOUT: Duration = Duration::from_secs(10);

/// Bound on one socket write to the agent host.
pub const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Timings the service runs on. The defaults are what the engine uses; tests
/// shorten them.
#[derive(Debug, Clone, bon::Builder)]
pub struct ServiceTuning {
    /// Runtime emergency off switch for individual operator withdrawal.
    #[builder(default)]
    pub withdrawal_gate: crate::turns::RuntimeGate,
    /// Show supported native Codex child launch modes; evaluated at publication time.
    #[builder(default)]
    pub codex_launch_mode_gate: CodexLaunchModeGate,
    /// Default-on runtime gate for acknowledged input into an active Codex turn.
    #[builder(default)]
    pub steering_gate: crate::turns::RuntimeGate,
    /// Scope replayed Stop to its original turn and emit content-free provenance.
    #[builder(default)]
    pub cancellation_gate: crate::turns::RuntimeGate,
    /// Wait for the host's takeover boundary on shutdown while this
    /// connection's takeover handshake is still unacknowledged. Default on;
    /// disable to restore immediate shutdown when the host is unresponsive.
    #[builder(default)]
    pub shutdown_takeover_drain_gate: crate::turns::RuntimeGate,
    /// Optional test hook invoked when shutdown starts waiting for the host's
    /// takeover boundary; `None` in production.
    pub takeover_drain_hook: Option<TakeoverDrainHook>,
    /// Whether queued thread filters are shown to the agent at dispatch.
    #[builder(default)]
    pub thread_filter_gate: ThreadFilterGate,
    /// Refuse a reused `client_message_id` when the retry payload differs.
    /// Default on; disable to restore accept-duplicate behaviour.
    #[builder(default)]
    pub strict_send_idempotency: crate::turns::RuntimeGate,
    /// Cap and compact persisted send receipts when a generation is loaded.
    /// Default on; disable to keep every receipt and never rewrite the file.
    #[builder(default)]
    pub accepted_send_receipt_cap: crate::turns::RuntimeGate,
    /// Unattended sessions cannot wait for or accept human permission grants.
    #[builder(default)]
    pub deny_permissions: bool,
    /// How long streamed text is held and merged before it is published.
    #[builder(default = DELTA_PUBLISH_INTERVAL)]
    pub delta_publish_interval: Duration,
    /// Wire records between reducer snapshots.
    #[builder(default = DEFAULT_SNAPSHOT_INTERVAL_RECORDS)]
    pub snapshot_interval_records: u64,
    /// First delay before reconnecting to a host that went away, doubling to
    /// [`Self::reconnect_max_delay`]. The engine's shared backoff; not a
    /// measured limit.
    #[builder(default = Duration::from_millis(100))]
    pub reconnect_initial_delay: Duration,
    #[builder(default = Duration::from_secs(2))]
    pub reconnect_max_delay: Duration,
    /// Inactivity bound while waiting for the host's takeover boundary after
    /// connecting. Not a measured limit: each host frame received before the
    /// boundary extends it by this duration, so a slow replay that is still
    /// sending records is not cut off. An older host that never sends a
    /// boundary still stops the service with a clear reason instead of
    /// waiting forever in `CatchingUp`.
    #[builder(default = DEFAULT_TAKEOVER_TIMEOUT)]
    pub takeover_timeout: Duration,
    /// Bound on a single socket write to the host. A host that stops reading
    /// would otherwise block the service's command loop indefinitely; on expiry
    /// the link is dropped and re-established. Must stay well below the engine's
    /// prompt delivery deadline so withdrawals are processed in time.
    #[builder(default = DEFAULT_WRITE_TIMEOUT)]
    pub write_timeout: Duration,
    /// Optional test hook invoked before each socket write; `None` in production.
    pub write_hook: Option<WriteHook>,
    /// Optional predicate evaluated after catch-up (before dispatching queued
    /// prompts) to withdraw stale queued engine prompts whose in-memory
    /// correlation ids this engine no longer holds (e.g. after an engine
    /// restart). Matching prompts are withdrawn with
    /// [`WithdrawReason::StaleOnRestart`].
    pub stale_prompt_filter: Option<StalePromptFilter>,
    /// Optional source consulted immediately before dispatching a real operator
    /// prompt on the wire so pending sibling handoff deltas ride along without
    /// starting a turn or appearing in the chat timeline.
    pub handoff_delta_source: Option<HandoffDeltaSource>,
}

/// Cursor confirmation metadata for a structured shared-facts / carry-over delta.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct PendingStructuredDelta {
    pub spawn_token: String,
    pub baseline_seq: i64,
    pub new_seq: i64,
    pub baseline_carryover_write_id: String,
    pub new_carryover_write_id: String,
    pub delivered_at: i64,
}

/// A pending sibling handoff delta prepared to ride along with the next real
/// operator prompt on the wire.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct PendingHandoffDelta {
    /// The `coordinator.handoff` write id represented by this delta.
    pub write_id: String,
    /// Baseline CAS cursor observed at preparation; confirmation must not overwrite a newer cursor.
    pub baseline_write_id: Option<String>,
    /// Baseline notified write id observed at preparation; confirmation must not overwrite a newer notice.
    pub baseline_notified_write_id: Option<String>,
    /// Full resulting body only when the notice carries all changes and the CAS cursor is current.
    pub body: Option<String>,
    /// Full resulting body recorded as the next notification diff baseline even for summaries.
    pub notified_body: String,
    /// Formatted notice text prepended to the outbound wire prompt only.
    pub text: String,
    /// Present when this delta advances `coordinator_fact_cursors` rather than
    /// the legacy v1 `handoff_last_delivered` cursor.
    pub structured: Option<PendingStructuredDelta>,
    /// Revoked-phone working notes carried by `text`, as `(instance_id,
    /// write_id)`, to retire once the wire echoes it.
    #[builder(default)]
    pub orphaned_notes: Vec<(String, String)>,
}

type PrepareHandoffDeltaFn = Arc<dyn Fn(&str) -> Option<PendingHandoffDelta> + Send + Sync>;
type MarkHandoffDeltaDeliveredFn = Arc<dyn Fn(&str, &PendingHandoffDelta) + Send + Sync>;

/// Callback consulted before dispatching an operator prompt and acknowledged
/// once the host echoes or injects that prompt.
#[derive(Clone)]
pub struct HandoffDeltaSource {
    prepare: PrepareHandoffDeltaFn,
    mark_delivered: MarkHandoffDeltaDeliveredFn,
}

impl HandoffDeltaSource {
    pub fn new(
        prepare: impl Fn(&str) -> Option<PendingHandoffDelta> + Send + Sync + 'static,
        mark_delivered: impl Fn(&str, &PendingHandoffDelta) + Send + Sync + 'static,
    ) -> Self {
        Self {
            prepare: Arc::new(prepare),
            mark_delivered: Arc::new(mark_delivered),
        }
    }

    pub fn prepare(&self, generation_id: &str) -> Option<PendingHandoffDelta> {
        (self.prepare)(generation_id)
    }

    pub fn mark_delivered(&self, generation_id: &str, pending: &PendingHandoffDelta) {
        (self.mark_delivered)(generation_id, pending);
    }
}

impl fmt::Debug for HandoffDeltaSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HandoffDeltaSource(..)")
    }
}

/// Test hook invoked when shutdown starts waiting for the host's takeover
/// boundary. Used to order the shutdown regression test without elapsed-time
/// checks; `None` in production.
#[derive(Clone)]
pub struct TakeoverDrainHook(Arc<dyn Fn() + Send + Sync>);

impl TakeoverDrainHook {
    pub fn new(hook: impl Fn() + Send + Sync + 'static) -> Self {
        Self(Arc::new(hook))
    }

    pub(crate) fn fire(&self) {
        (self.0)();
    }
}

impl fmt::Debug for TakeoverDrainHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TakeoverDrainHook(..)")
    }
}

/// Predicate identifying queued engine prompts that should be withdrawn with
/// [`WithdrawReason::StaleOnRestart`] when catch-up finishes.
#[derive(Clone)]
pub struct StalePromptFilter(Arc<dyn Fn(&QueuedPrompt) -> bool + Send + Sync>);

impl StalePromptFilter {
    pub fn new(predicate: impl Fn(&QueuedPrompt) -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(predicate))
    }

    pub fn is_stale(&self, prompt: &QueuedPrompt) -> bool {
        (self.0)(prompt)
    }
}

impl fmt::Debug for StalePromptFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("StalePromptFilter(..)")
    }
}

/// Outcome of [`ChatService::withdraw_engine_prompt`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineWithdrawal {
    /// The prompt was still queued and will never be sent.
    Withdrawn,
    /// The prompt was already written to the host socket and awaits only its
    /// wire echo, so the adapter will run it. A `Withdrawn` intent record is
    /// appended so crash recovery does not re-send it, but this call cannot
    /// stop the turn.
    AlreadyDispatched,
    /// The prompt is not pending: already echoed on the wire, finished,
    /// previously withdrawn, or unknown.
    NotPending,
}

/// Tracks one engine prompt from durable intent-log acceptance through wire
/// dispatch (`session/prompt` observed in the host journal) to turn completion
/// (the JSON-RPC response to that `session/prompt`).
pub struct EnginePromptDelivery {
    intent_id: u64,
    sent: oneshot::Receiver<Result<(), ChatError>>,
    finished: oneshot::Receiver<()>,
}

/// Resolves once the ACP adapter returns the JSON-RPC response to a sent
/// engine prompt.
pub struct EnginePromptTurnEnd {
    finished: oneshot::Receiver<()>,
}

impl EnginePromptDelivery {
    pub(super) fn new(
        intent_id: u64,
        sent: oneshot::Receiver<Result<(), ChatError>>,
        finished: oneshot::Receiver<()>,
    ) -> Self {
        Self {
            intent_id,
            sent,
            finished,
        }
    }

    pub fn intent_id(&self) -> u64 {
        self.intent_id
    }

    /// Wait until `session/prompt` for this intent is echoed in the host wire
    /// journal, or fail if the chat service stops or the session enters
    /// `Failed` beforehand.
    pub async fn wait_sent(&mut self) -> Result<(), ChatError> {
        match (&mut self.sent).await {
            Ok(result) => result,
            Err(_) => Err(ChatError::NotRunning(
                "the chat service stopped before the engine prompt was sent".to_owned(),
            )),
        }
    }

    /// Consume this handle once sent and return the turn-completion waiter.
    pub fn into_turn_end(self) -> EnginePromptTurnEnd {
        EnginePromptTurnEnd {
            finished: self.finished,
        }
    }
}

impl EnginePromptTurnEnd {
    /// Wait until the adapter answers the `session/prompt` request that started
    /// this turn. If the service stops before a response is observed, stay
    /// pending so the caller's grace timeout bounds the wait.
    pub async fn wait(self) {
        if self.finished.await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Factual reason a queued engine prompt has not yet been confirmed sent on
/// the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnginePromptWaitReason {
    /// The coordinator is currently running a turn (an in-flight prompt or
    /// open agent-started turn) ahead of this entry.
    CoordinatorMidTurn,
    /// Another engine prompt is queued ahead of this entry with no active turn.
    QueuedBehindEnginePrompt,
    /// The `session/prompt` line was written to the agent host socket, awaiting
    /// the host's wire-journal echo.
    AwaitingHostEcho,
    /// The service is connecting, catching up, or reconnecting to `boss-agent-host`.
    HostNotLive { status: String },
    /// The ACP session is not yet established (`session_id` is `None`).
    SessionNotReady,
    /// The ACP session entered `Failed`.
    SessionFailed { reason: String },
    /// The prompt is no longer waiting (already sent, finished, or withdrawn).
    NotWaiting,
}

impl Default for ServiceTuning {
    fn default() -> Self {
        Self::builder().build()
    }
}

/// Longest a running subagent delays an idle reap.
pub const IDLE_REAP_SUBAGENT_WAIT_MS: u64 = 60 * 60 * 1000;

/// Point-in-time snapshot of coordinator chat activity for idle detection and
/// upgrade checks.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct ChatActivitySnapshot {
    /// True when the service is connected to `boss-agent-host` and caught up
    /// (`ConnectionStatus::Live`).
    pub is_live: bool,
    /// Current reduced ACP connection phase.
    pub phase: boss_protocol::CoordinatorChatConnectionPhase,
    /// True when an ACP `session_id` has been established.
    pub has_session: bool,
    /// True when a coordinator turn is currently in flight.
    pub has_active_turn: bool,
    /// Number of prompts currently waiting in the turn queue (queued or
    /// dispatched awaiting wire echo).
    pub queued_prompts: usize,
    /// Number of running coordinator subagents (native `Agent` items with
    /// `Running` status plus legacy `pending_background_launches`).
    pub running_subagents: usize,
    /// Launch time (wall-clock milliseconds) of the newest running subagent.
    pub latest_running_subagent_started_ms: Option<u64>,
    /// Version reported by the ACP adapter in `initialize.agentInfo.version`.
    pub agent_version: Option<String>,
    /// Monotonic wire-journal sequence number last applied by the reducer.
    /// Advances on every ACP frame (prompt, update, tool call, response), so
    /// polling idle trackers detect short turns that start and finish between
    /// samples.
    #[builder(default)]
    pub last_wire_seq: u64,
    /// Monotonic intent-log sequence number last applied by the reducer.
    #[builder(default)]
    pub last_intent_seq: u64,
    /// Sequence of the newest operator message. Engine control turns (handoff
    /// requests, reset prompts) do not advance this, so an idle-reap sweep can
    /// tell user activity apart from its own handoff turn.
    #[builder(default)]
    pub last_operator_seq: u64,
}

impl ChatActivitySnapshot {
    /// Returns `None` when the chat service is live, idle, has an established
    /// session, and has no active turn, queued prompts, or running subagents;
    /// otherwise returns a short static reason label for diagnostics and audit.
    pub fn busy_reason(&self) -> Option<&'static str> {
        if !self.is_live {
            Some("chat_not_live")
        } else if !self.has_session {
            Some("no_chat_session")
        } else if self.has_active_turn {
            Some("active_turn")
        } else if self.queued_prompts > 0 {
            Some("queued_prompts")
        } else if self.running_subagents > 0 {
            Some("running_subagents")
        } else if self.phase != boss_protocol::CoordinatorChatConnectionPhase::Idle {
            Some("chat_not_idle")
        } else {
            None
        }
    }

    /// True when the chat service is live, idle, has an established session,
    /// and has no active turn, queued prompts, or running subagents.
    pub fn is_quiescent(&self) -> bool {
        self.busy_reason().is_none()
    }

    /// Quiescence as the secondary idle reaper judges it. With
    /// `wait_for_subagents`, running subagents keep the session busy until the
    /// newest was launched [`IDLE_REAP_SUBAGENT_WAIT_MS`] ago, so a wedged
    /// entry cannot pin it forever; without, only root turns and the queue
    /// count.
    pub fn is_quiescent_for_idle_reap(&self, wait_for_subagents: bool, now_ms: u64) -> bool {
        let waiting = wait_for_subagents
            && self.running_subagents > 0
            && self
                .latest_running_subagent_started_ms
                .is_some_and(|started| now_ms.saturating_sub(started) < IDLE_REAP_SUBAGENT_WAIT_MS);
        !waiting
            && Self {
                running_subagents: 0,
                ..self.clone()
            }
            .is_quiescent()
    }
}

/// What a service needs to start.
pub struct ServiceConfig {
    /// The generation's directory, created by
    /// [`crate::retention::GenerationStore::create`]. The agent host writes
    /// its journal at [`Generation::wire_path`].
    pub generation: Generation,
    /// Where the host listens and which process must be listening.
    pub endpoint: HostEndpoint,
    /// The generation's write credential. Removed from everything the service
    /// publishes, returns or says in an error.
    pub redactor: CredentialRedactor,
    pub tuning: ServiceTuning,
}

/// Where the service's connection to the agent host stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionStatus {
    /// Not yet attached to the host.
    Connecting,
    /// Attached and replaying the records it has not seen. Messages are
    /// accepted; none are sent until it has caught up.
    CatchingUp,
    /// Attached and current.
    Live,
    /// The connection to the host was lost; retrying. Messages are still
    /// accepted into the intent log.
    Reconnecting { reason: String },
    /// The service is finished and will not recover: it was shut down, the
    /// thing at the host's socket was refused, or the intent log could not be
    /// written. Every operation answers [`ChatError::NotRunning`].
    Stopped { reason: String },
}

/// Why an operation failed.
#[derive(Debug, thiserror::Error)]
pub enum ChatError {
    /// The service has stopped. The app shows the reason and offers the
    /// terminal coordinator.
    #[error("the chat backend is not running: {0}")]
    NotRunning(String),
    /// The request cannot be honoured as it stands (an empty message, an
    /// attachment, a permission request that is not waiting).
    #[error("{0}")]
    Rejected(String),
    /// The same idempotency key was already consumed with a different payload,
    /// or a permission request was already answered.
    #[error("{0}")]
    AlreadyExists(String),
    /// The call is well-formed but cannot run in the current generation state
    /// (stale generation, cancelled permission, CancelTurn would withdraw a queue).
    #[error("{0}")]
    FailedPrecondition(String),
    /// The agent host is not connected right now. Nothing was changed; the
    /// operation can be tried again.
    #[error("the agent host is not connected right now")]
    Disconnected,
    /// Rejections indexed by zero-based position in the submitted attachment list.
    #[error("one or more image attachments were rejected")]
    AttachmentsRejected(Vec<boss_protocol::CoordinatorChatAttachmentRejection>),
    /// The intent log could not be written. The service has stopped.
    #[error("{0}")]
    Storage(String),
}

/// What Stop did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelOutcome {
    /// A turn was running and `session/cancel` was sent for it.
    pub cancelled_turn: bool,
    /// Operator messages that were still queued and were not sent.
    pub returned_to_composer: Vec<boss_protocol::CoordinatorChatReturnedDraft>,
}

/// Snapshot captured right before tearing down a retiring chat generation for
/// an explicit replacement or driver switch.
#[derive(Debug, Clone)]
pub struct ReplacementPreparation {
    /// Generation identifier of the retiring chat session.
    pub generation_id: String,
    /// Current reduced chat items for fail-closed recovery excerpt extraction.
    pub items: Vec<boss_protocol::CoordinatorChatItem>,
    /// Queued-but-unsent operator messages withdrawn so they are not silently
    /// sent into the retiring generation.
    pub returned_to_composer: Vec<boss_protocol::CoordinatorChatReturnedDraft>,
    /// True when a turn was in flight or dispatched awaiting host echo at the
    /// moment the generation was frozen for replacement.
    pub interrupted_turn: bool,
    /// Coordinator subagents that were still running when the generation was
    /// frozen for replacement.
    pub interrupted_agents: Vec<crate::conversation::InterruptedSubagent>,
}

/// What the RPC handler talks to: the chat operations of the app protocol.
#[async_trait]
pub trait ChatBackend: Send + Sync {
    /// Runs one operation for the app. A [`ChatError::NotRunning`] is the
    /// "chat backend is not running" outcome; any other error is a request
    /// that failed.
    async fn handle(&self, operation: CoordinatorChatOperation) -> Result<CoordinatorChatOutcome, ChatError>;
    /// Runs a callback only for a newly durable send, before publishing its items.
    /// Recovered and repeated client ids never invoke it.
    async fn handle_with_acceptance(
        &self,
        operation: CoordinatorChatOperation,
        _thread_filter: Option<ActiveThreadFilter>,
        _on_accept: Box<dyn FnOnce() + Send>,
    ) -> Result<CoordinatorChatOutcome, ChatError> {
        self.handle(operation).await
    }
}

/// A handle to the task that serves one generation. Cheap to clone; the task
/// stops when the last handle is dropped or [`ChatService::shutdown`] is called.
#[derive(Clone, bon::Builder)]
#[builder(on(String, into), builder_type(vis = "pub(self)"), start_fn(vis = "pub(self)"))]
pub struct ChatService {
    generation_id: std::sync::Arc<str>,
    generation: Generation,
    commands: mpsc::Sender<Command>,
    pushes: broadcast::Sender<ChatPush>,
    status: watch::Receiver<ConnectionStatus>,
    active_watchers: Arc<AtomicUsize>,
}

/// Keeps one `WatchConversation` subscriber counted as attached for as long
/// as the gRPC stream is alive. The idle reaper uses this to avoid reaping a
/// conversation the user is actively viewing.
#[derive(Debug)]
pub struct ChatWatcher {
    active_watchers: Arc<AtomicUsize>,
}

impl Drop for ChatWatcher {
    fn drop(&mut self) {
        self.active_watchers.fetch_sub(1, Ordering::AcqRel);
    }
}

impl ChatService {
    /// Recovers the generation from its files and starts attaching to the host.
    ///
    /// Returns once the state on disk is loaded; attaching and catching up
    /// happen on the service's task (watch [`Self::status`]). The generation's
    /// intent log is opened for appending, so only one service may run per
    /// generation.
    pub async fn start(config: ServiceConfig) -> io::Result<Self> {
        let ServiceConfig {
            generation,
            endpoint,
            redactor,
            tuning,
        } = config;

        let load = {
            let generation = generation.clone();
            let redactor = redactor.clone();
            let bounded = tuning.accepted_send_receipt_cap.enabled();
            tokio::task::spawn_blocking(move || load_generation(&generation, redactor, bounded))
        };
        let Loaded {
            reducer,
            intent,
            client_message_ids,
            cancelled_client_message_ids,
            accepted_sends,
        } = load.await.map_err(io::Error::other)??;

        let (commands_tx, commands_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
        let (pushes, _) = broadcast::channel(PUSH_CHANNEL_CAPACITY);
        let (status_tx, status_rx) = watch::channel(ConnectionStatus::Connecting);
        let generation_id: std::sync::Arc<str> = generation.id().into();
        let generation_for_handle = generation.clone();
        let actor = Actor::new(
            ActorInit::builder()
                .generation(generation)
                .endpoint(endpoint)
                .redactor(redactor)
                .tuning(tuning)
                .reducer(reducer)
                .intent(intent)
                .client_message_ids(client_message_ids)
                .cancelled_client_message_ids(cancelled_client_message_ids)
                .accepted_sends(accepted_sends)
                .commands(commands_rx)
                .pushes(pushes.clone())
                .status(status_tx)
                .build(),
        );
        tokio::spawn(actor.run());
        Ok(Self {
            generation_id,
            generation: generation_for_handle,
            commands: commands_tx,
            pushes,
            status: status_rx,
            active_watchers: Arc::new(AtomicUsize::new(0)),
        })
    }

    /// The generation this service serves.
    pub fn generation_id(&self) -> &str {
        &self.generation_id
    }

    /// Directory and files for this generation. Remote image fetch reads here.
    pub fn generation(&self) -> &Generation {
        &self.generation
    }

    /// Where the connection to the host stands.
    pub fn status(&self) -> watch::Receiver<ConnectionStatus> {
        self.status.clone()
    }

    /// What to publish on the `coordinator.chat` topic, from now on. A
    /// receiver that falls more than the channel's capacity behind gets
    /// [`broadcast::error::RecvError::Lagged`]; the app's recovery is a fetch.
    pub fn subscribe(&self) -> broadcast::Receiver<ChatPush> {
        self.pushes.subscribe()
    }

    /// Register one open `WatchConversation` stream. Hold the returned guard
    /// for the stream's entire lifetime; dropping it marks the conversation
    /// as no longer being watched.
    pub fn watch(&self) -> ChatWatcher {
        self.active_watchers.fetch_add(1, Ordering::AcqRel);
        ChatWatcher {
            active_watchers: self.active_watchers.clone(),
        }
    }

    /// Number of currently open `WatchConversation` streams for this service.
    pub fn active_watchers(&self) -> usize {
        self.active_watchers.load(Ordering::Acquire)
    }

    /// Accepts an operator message. It is in the intent log, and so survives a
    /// restart, before this returns. Sending the same `client_message_id`
    /// again is answered without queueing a second copy.
    pub async fn send_operator_message(&self, text: String, client_message_id: String) -> Result<(), ChatError> {
        self.send_operator_message_with_attachments(text, client_message_id, Vec::new())
            .await
    }

    /// Accepts text and local images as one send. Image validation failures
    /// reject the entire send without adding an intent-log entry.
    pub async fn send_operator_message_with_attachments(
        &self,
        text: String,
        client_message_id: String,
        attachments: Vec<boss_protocol::CoordinatorChatSendAttachment>,
    ) -> Result<(), ChatError> {
        self.send_operator_message_with_image_sources(
            text,
            client_message_id,
            attachments.into_iter().map(crate::ImageSource::from).collect(),
        )
        .await
    }

    /// Accepts text and path, byte, or already-stored images as one send.
    pub async fn send_operator_message_with_image_sources(
        &self,
        text: String,
        client_message_id: String,
        sources: Vec<crate::ImageSource>,
    ) -> Result<(), ChatError> {
        self.send_operator_accepted(text, client_message_id, sources, String::new())
            .await
            .map(|_| ())
    }

    /// Accepts a send scoped to `device_id` and returns its original message and generation ids.
    pub async fn send_operator_accepted(
        &self,
        text: String,
        client_message_id: String,
        sources: Vec<crate::ImageSource>,
        device_id: String,
    ) -> Result<crate::accepted_sends::AcceptedSend, ChatError> {
        self.send_with_acceptance(
            OperatorSend {
                text,
                client_message_id,
                device_id,
                attachments: sources,
            },
            None,
            false,
            Box::new(|| {}),
        )
        .await
    }

    /// Store one image scoped to the authenticated device.
    pub async fn upload_chat_image_for_device(
        &self,
        device_id: String,
        client_upload_id: String,
        data: Vec<u8>,
        filename: Option<String>,
    ) -> Result<crate::PromptImageRef, ChatError> {
        let generation = self.generation.clone();
        tokio::task::spawn_blocking(move || {
            crate::images::store_upload_for_device(&generation, &device_id, &client_upload_id, data, filename)
        })
        .await
        .map_err(|error| ChatError::Storage(error.to_string()))?
        .map_err(|error| match error {
            crate::StoreUploadError::ContentConflict => {
                ChatError::AlreadyExists("uploaded image id already used with different content".to_owned())
            }
            crate::StoreUploadError::Rejected(reason) => {
                ChatError::AttachmentsRejected(vec![boss_protocol::CoordinatorChatAttachmentRejection {
                    attachment_index: 0,
                    reason,
                }])
            }
        })
    }

    async fn send_with_acceptance(
        &self,
        send: OperatorSend,
        thread_filter: Option<ActiveThreadFilter>,
        queue_only: bool,
        on_accept: Box<dyn FnOnce() + Send>,
    ) -> Result<crate::accepted_sends::AcceptedSend, ChatError> {
        self.ask(|reply| Command::SendOperator {
            queue_only,
            thread_filter,
            on_accept,
            attachments: send.attachments,
            text: send.text,
            client_message_id: send.client_message_id,
            device_id: send.device_id,
            reply,
        })
        .await?
    }

    /// Queues a prompt from the engine (the brief, a reset request, an
    /// authorization). Engine prompts go ahead of queued operator messages and
    /// never interrupt a turn. Returns the prompt's intent id.
    pub async fn queue_engine_prompt(&self, text: String) -> Result<u64, ChatError> {
        self.ask(|reply| Command::QueueEngine { text, reply }).await?
    }

    /// Like [`Self::queue_engine_prompt`], returning a delivery handle that
    /// resolves once `session/prompt` is echoed in the wire journal and once
    /// the adapter returns the response for that turn. Fails immediately if
    /// the session is already in `Failed`.
    pub async fn queue_engine_prompt_tracked(&self, text: String) -> Result<EnginePromptDelivery, ChatError> {
        self.ask(|reply| Command::QueueEngineTracked {
            origin: PromptOrigin::Engine,
            text,
            reply,
        })
        .await?
    }

    /// Like [`Self::queue_engine_prompt_tracked`] for engine control messages
    /// (reset request, handoff authorization). Delivery is identical; the
    /// prompt is recorded with [`PromptOrigin::EngineControl`] so the app does
    /// not render it in the chat.
    pub async fn queue_engine_control_prompt_tracked(&self, text: String) -> Result<EnginePromptDelivery, ChatError> {
        self.ask(|reply| Command::QueueEngineTracked {
            origin: PromptOrigin::EngineControl,
            text,
            reply,
        })
        .await?
    }

    /// Withdraws a still-queued engine prompt so it cannot be sent late. See
    /// [`EngineWithdrawal`] for the outcomes: a prompt already written to the
    /// host socket cannot be recalled and is reported as
    /// [`EngineWithdrawal::AlreadyDispatched`], not as withdrawn.
    pub async fn withdraw_engine_prompt(
        &self,
        intent_id: u64,
        reason: WithdrawReason,
    ) -> Result<EngineWithdrawal, ChatError> {
        self.ask(|reply| Command::WithdrawEngine {
            intent_id,
            reason,
            reply,
        })
        .await?
    }

    /// Inspects why a queued engine prompt has not yet been confirmed sent.
    pub async fn queue_wait_reason(&self, intent_id: u64) -> Result<EnginePromptWaitReason, ChatError> {
        self.ask(|reply| Command::QueueWaitReason { intent_id, reply }).await
    }

    /// Atomically withdraw a queued operator message, serialized with dispatch.
    pub async fn withdraw_message(
        &self,
        generation: String,
        client_message_id: String,
    ) -> Result<boss_protocol::CoordinatorChatWithdrawalStatus, ChatError> {
        self.ask(|reply| Command::WithdrawMessage {
            generation,
            client_message_id,
            reply,
        })
        .await?
    }

    /// Stop: see [`CancelOutcome`].
    pub async fn cancel(&self) -> Result<CancelOutcome, ChatError> {
        self.ask(|reply| Command::Cancel { reply }).await?
    }

    /// Cancel the running turn only when Stop would withdraw no queued operator
    /// message. Otherwise fails [`ChatError::FailedPrecondition`] and changes nothing.
    pub async fn cancel_turn(&self) -> Result<CancelOutcome, ChatError> {
        self.ask(|reply| Command::CancelTurn { reply }).await?
    }

    /// Idle includes queued intents and writes awaiting their journal echo.
    pub async fn is_idle(&self) -> Result<bool, ChatError> {
        self.ask(|reply| Command::IsIdle { reply }).await
    }

    /// Highest context-token usage reported by ACP `usage_update` frames in this generation.
    pub async fn peak_context_tokens(&self) -> Result<u64, ChatError> {
        self.ask(|reply| Command::PeakContextTokens { reply }).await
    }

    /// Withdraw/cancel only this intent, never a later turn in the same session.
    pub async fn cancel_engine_prompt(&self, intent_id: u64) -> Result<bool, ChatError> {
        self.ask(|reply| Command::CancelEngine { intent_id, reply }).await?
    }

    /// Answers one of the agent's permission requests by the id the request
    /// item carries and one of the options it offered.
    pub async fn answer_permission(&self, request_id: &str, option_id: &str) -> Result<(), ChatError> {
        self.ask(|reply| Command::AnswerPermission {
            request_id: request_id.to_owned(),
            option_id: option_id.to_owned(),
            reply,
        })
        .await?
    }

    /// The conversation after journal record `after_seq`: every item created
    /// or changed since, the connection state, and the message being
    /// streamed. Always answers, even while the host is away.
    pub async fn fetch(&self, after_seq: u64) -> Result<Box<CoordinatorChatFetchOutcome>, ChatError> {
        self.ask(|reply| Command::Fetch { after_seq, reply }).await
    }

    /// Where the chat would start showing from if it were cleared at `now_ms`,
    /// keeping what is still live. Changes nothing in the session.
    pub async fn clear_point(&self, now_ms: u64) -> Result<boss_protocol::CoordinatorChatClearPoint, ChatError> {
        self.ask(|reply| Command::ClearPoint { now_ms, reply }).await
    }

    /// Thread filters recovered from the intent log and journal.
    pub async fn thread_bindings(&self) -> Result<ThreadBindings, ChatError> {
        self.ask(|reply| Command::ThreadBindings { reply }).await
    }

    /// Turn spans, subagent launches and foreground execution evidence.
    pub async fn attribution_snapshot(&self) -> Result<Box<AttributionSnapshot>, ChatError> {
        self.ask(|reply| Command::Attribution { reply }).await
    }

    /// Snapshot of current connection liveness, phase, session presence, active
    /// turn, queued prompts, running coordinator subagents, and ACP adapter
    /// version.
    pub async fn activity_snapshot(&self) -> Result<ChatActivitySnapshot, ChatError> {
        self.ask(|reply| Command::ActivitySnapshot { reply }).await
    }

    /// Lightweight lifecycle snapshot of every native agent item in the live
    /// conversation, respecting `codex_launch_mode_gate`.
    pub async fn agent_lifecycle(&self) -> Result<Vec<AgentLifecycleEntry>, ChatError> {
        self.ask(|reply| Command::AgentLifecycle { reply }).await
    }

    /// Atomically checks that the chat actor is quiescent and, if so, freezes
    /// new prompt acceptance/dispatch so an imminent idle upgrade teardown
    /// cannot race an operator or engine send. Returns `Ok(Ok(()))` when frozen
    /// or `Ok(Err(snapshot))` when busy (leaving the actor running normally).
    /// Refuses to freeze while any `WatchConversation` subscriber is attached,
    /// including one that arrived between the caller's last watcher count and
    /// this freeze.
    pub async fn freeze_if_quiescent(&self) -> Result<Result<(), ChatActivitySnapshot>, ChatError> {
        self.freeze(None).await
    }

    /// [`Self::freeze_if_quiescent`] judged by
    /// [`ChatActivitySnapshot::is_quiescent_for_idle_reap`].
    pub async fn freeze_for_idle_reap(
        &self,
        wait_for_subagents: bool,
    ) -> Result<Result<(), ChatActivitySnapshot>, ChatError> {
        self.freeze(Some(wait_for_subagents)).await
    }

    async fn freeze(
        &self,
        idle_reap_wait_for_subagents: Option<bool>,
    ) -> Result<Result<(), ChatActivitySnapshot>, ChatError> {
        if self.active_watchers() > 0 {
            return Ok(Err(self.activity_snapshot().await?));
        }
        let result = self
            .ask(|reply| Command::FreezeIfQuiescent {
                idle_reap_wait_for_subagents,
                reply,
            })
            .await?;
        if result.is_ok() && self.active_watchers() > 0 {
            self.unfreeze().await;
            return Ok(Err(self.activity_snapshot().await?));
        }
        Ok(result)
    }

    /// Reverses [`Self::freeze_if_quiescent`] if an upgrade aborts before
    /// tearing down this service. Safe no-op if the service has already stopped.
    pub async fn unfreeze(&self) {
        let (reply, done) = oneshot::channel();
        if self.commands.send(Command::Unfreeze { reply }).await.is_ok() {
            let _ = done.await;
        }
    }

    /// Freezes the retiring chat generation immediately before recovery
    /// preparation: stops accepting or dispatching prompts/permissions and
    /// snapshots reduced items plus interrupted turn/subagent state. Queued
    /// prompts are not withdrawn until [`Self::withdraw_for_replacement`], so
    /// an abort during recovery persistence leaves them deliverable.
    pub async fn prepare_for_replacement(&self) -> Result<ReplacementPreparation, ChatError> {
        self.ask(|reply| Command::PrepareForReplacement { reply }).await?
    }

    /// Withdraws queued unsent prompts after recovery persistence succeeds.
    /// Operator prompts are returned for app-side composer reconciliation;
    /// engine prompts are failed rather than sent into the retiring session.
    pub async fn withdraw_for_replacement(
        &self,
    ) -> Result<Vec<boss_protocol::CoordinatorChatReturnedDraft>, ChatError> {
        self.ask(|reply| Command::WithdrawForReplacement { reply }).await?
    }

    /// Appends a durable system notice to `intent.jsonl`, projects it into the
    /// conversation, and publishes it to subscribers.
    pub async fn append_notice(
        &self,
        notice_kind: boss_protocol::CoordinatorChatNoticeKind,
        text: impl Into<String>,
    ) -> Result<boss_protocol::CoordinatorChatItem, ChatError> {
        self.ask(|reply| Command::AppendNotice {
            key: None,
            notice_kind,
            text: text.into(),
            reply,
        })
        .await?
    }

    /// Append a notice once per durable outbox key, including after replay.
    pub async fn append_notice_once(
        &self,
        key: String,
        notice_kind: boss_protocol::CoordinatorChatNoticeKind,
        text: String,
    ) -> Result<boss_protocol::CoordinatorChatItem, ChatError> {
        self.ask(|reply| Command::AppendNotice {
            key: Some(key),
            notice_kind,
            text,
            reply,
        })
        .await?
    }

    /// Publishes what is waiting, writes a last snapshot and stops. Returns
    /// once that is done.
    pub async fn shutdown(&self) {
        let (reply, done) = oneshot::channel();
        if self.commands.send(Command::Shutdown { reply }).await.is_ok() {
            let _ = done.await;
        }
    }

    async fn ask<T>(&self, command: impl FnOnce(oneshot::Sender<T>) -> Command) -> Result<T, ChatError> {
        let (reply, answer) = oneshot::channel();
        if self.commands.send(command(reply)).await.is_err() {
            return Err(self.not_running());
        }
        answer.await.map_err(|_| self.not_running())
    }

    fn not_running(&self) -> ChatError {
        let reason = match &*self.status.borrow() {
            ConnectionStatus::Stopped { reason } => reason.clone(),
            _ => "the chat service is no longer running".to_owned(),
        };
        ChatError::NotRunning(reason)
    }
}

#[async_trait]
impl ChatBackend for ChatService {
    async fn handle_with_acceptance(
        &self,
        operation: CoordinatorChatOperation,
        thread_filter: Option<ActiveThreadFilter>,
        on_accept: Box<dyn FnOnce() + Send>,
    ) -> Result<CoordinatorChatOutcome, ChatError> {
        let CoordinatorChatOperation::Send {
            text,
            client_message_id,
            attachments,
            queue_only,
            ..
        } = operation
        else {
            return self.handle(operation).await;
        };
        match self
            .send_with_acceptance(
                OperatorSend {
                    text,
                    client_message_id: client_message_id.clone(),
                    device_id: String::new(),
                    attachments: attachments.into_iter().map(crate::ImageSource::from).collect(),
                },
                thread_filter,
                queue_only,
                on_accept,
            )
            .await
        {
            Ok(_) => Ok(CoordinatorChatOutcome::Sent { client_message_id }),
            Err(ChatError::AttachmentsRejected(rejections)) => Ok(CoordinatorChatOutcome::AttachmentsRejected {
                client_message_id,
                rejections,
            }),
            Err(err) => Err(err),
        }
    }

    async fn handle(&self, operation: CoordinatorChatOperation) -> Result<CoordinatorChatOutcome, ChatError> {
        match operation {
            CoordinatorChatOperation::Send { .. } => {
                self.handle_with_acceptance(operation, None, Box::new(|| {})).await
            }
            CoordinatorChatOperation::WithdrawMessage {
                generation,
                client_message_id,
            } => {
                let status = self
                    .withdraw_message(generation.clone(), client_message_id.clone())
                    .await?;
                Ok(CoordinatorChatOutcome::MessageWithdrawal {
                    generation,
                    client_message_id,
                    status,
                })
            }
            CoordinatorChatOperation::Cancel => {
                let outcome = self.cancel().await?;
                Ok(CoordinatorChatOutcome::Cancelled {
                    returned_to_composer: outcome.returned_to_composer,
                })
            }
            CoordinatorChatOperation::AnswerPermission { request_id, option_id } => {
                self.answer_permission(&request_id, &option_id).await?;
                Ok(CoordinatorChatOutcome::PermissionAnswered { request_id })
            }
            CoordinatorChatOperation::Fetch { after_seq } => {
                Ok(CoordinatorChatOutcome::Fetch(self.fetch(after_seq).await?))
            }
            CoordinatorChatOperation::FetchHistory { .. }
            | CoordinatorChatOperation::ListThreads { .. }
            | CoordinatorChatOperation::CloseThread { .. }
            | CoordinatorChatOperation::ReopenThread { .. }
            | CoordinatorChatOperation::SetCleared { .. }
            | CoordinatorChatOperation::MarkThreadSeen { .. } => Err(ChatError::Rejected(
                "this operation is served by the engine's WorkDb stores, not a live generation".to_owned(),
            )),
        }
    }
}

/// A generation's state as it is on disk.
struct Loaded {
    reducer: crate::reducer::ConversationReducer,
    intent: crate::intent::IntentLog,
    client_message_ids: HashSet<String>,
    cancelled_client_message_ids: HashSet<String>,
    accepted_sends: HashMap<(String, String), crate::accepted_sends::AcceptedSend>,
}

fn load_generation(
    generation: &Generation,
    redactor: CredentialRedactor,
    bounded_receipts: bool,
) -> io::Result<Loaded> {
    // Opening the intent log first truncates a record cut off by a crash, so
    // what recovery reads is what appends continue from.
    let intent = crate::intent::IntentLog::open(&generation.intent_path())?;
    let recovery = recover_from_files(
        &generation.wire_path(),
        Some(&generation.intent_path()),
        Some(&generation.snapshot_path()),
        redactor,
        DEFAULT_TOOL_TEXT_LIMIT,
        // The host may still be appending: a prompt the log calls sent and the
        // journal has not shown yet may only be in flight.
        UnsentDispatchPolicy::DeferUntilLiveBoundary,
    )?;
    match &recovery.snapshot_status {
        SnapshotLoadStatus::Hit { .. } | SnapshotLoadStatus::Missing | SnapshotLoadStatus::NotConfigured => {}
        problem => tracing::warn!(
            generation = generation.id(),
            ?problem,
            "the reducer snapshot was not used; replayed the generation from its start"
        ),
    }
    tracing::info!(
        generation = generation.id(),
        wire_records = recovery.wire_records_replayed,
        intent_records = recovery.intent_records_replayed,
        "recovered the coordinator chat generation"
    );
    let QueuedClientIds {
        accepted: mut client_message_ids,
        cancelled: cancelled_client_message_ids,
        message_ids,
    } = queued_client_ids(&generation.intent_path())?;
    client_message_ids.extend(recovery.reducer.queue().steering_client_ids().cloned());
    client_message_ids.extend(recovery.reducer.items().iter().filter_map(|item| match &item.kind {
        boss_protocol::CoordinatorChatItemKind::Message(message) => message.client_message_id.clone(),
        _ => None,
    }));
    let mut accepted_sends = crate::accepted_sends::load_for_generation(generation, bounded_receipts)?;
    for client_message_id in &client_message_ids {
        accepted_sends
            .entry((String::new(), client_message_id.clone()))
            .or_insert_with(|| crate::accepted_sends::AcceptedSend {
                device_id: String::new(),
                generation_id: generation.id().to_owned(),
                client_message_id: client_message_id.clone(),
                digest: String::new(),
                // The queued prompt's own id, so withdrawing it releases this
                // receipt too.
                message_id: message_ids
                    .get(client_message_id)
                    .cloned()
                    .unwrap_or_else(|| format!("queued:{client_message_id}")),
            });
    }
    Ok(Loaded {
        reducer: recovery.reducer,
        intent,
        client_message_ids,
        cancelled_client_message_ids,
        accepted_sends,
    })
}

struct QueuedClientIds {
    accepted: HashSet<String>,
    cancelled: HashSet<String>,
    /// Message id of the latest queued prompt for each client id.
    message_ids: HashMap<String, String>,
}

/// Accepted ids and cancellation tombstones. Stop still releases returned ids;
/// individual cancellation consumes its id permanently within the generation.
fn queued_client_ids(intent_path: &std::path::Path) -> io::Result<QueuedClientIds> {
    let mut cancelled = HashSet::new();
    let mut by_intent: HashMap<u64, String> = HashMap::new();
    let mut message_ids = HashMap::new();
    for record in read_intent_file_if_exists(intent_path)? {
        match record.kind {
            IntentRecordKind::Queued {
                intent_id,
                client_message_id: Some(client_message_id),
                message_id,
                ..
            } => {
                if let Some(message_id) = message_id {
                    message_ids.insert(client_message_id.clone(), message_id);
                }
                by_intent.insert(intent_id, client_message_id);
            }
            IntentRecordKind::Withdrawn { intent_id, reason } => {
                if reason == WithdrawReason::OperatorCancelled {
                    if let Some(id) = by_intent.get(&intent_id) {
                        cancelled.insert(id.clone());
                    }
                } else {
                    by_intent.remove(&intent_id);
                }
            }
            _ => {}
        }
    }
    Ok(QueuedClientIds {
        accepted: by_intent.into_values().collect(),
        cancelled,
        message_ids,
    })
}
