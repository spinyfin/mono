//! The task that owns one generation's chat state.
//!
//! One task owns the reducer, the intent log and the connection to the agent
//! host, and everything else talks to it through messages. That gives the
//! orderings the design needs without a lock: a send is written to the intent
//! log before the caller is told it was accepted; a prompt is logged as sent
//! before its line is written; and the reducer sees the host's records, the
//! intent log's records and the service's own writes in the one order they
//! were applied.
//!
//! The reducer is fed only by the host's records. The service writes a line
//! for the agent, the host journals it and echoes it back, and the echo is
//! what moves the reducer. That is the same path replay takes, so a conversation
//! reduced live and the same conversation reduced after a restart are the same
//! conversation.

mod withdrawal;

use std::collections::{HashMap, HashSet};
use std::future::pending;
use std::time::Instant;

use boss_acp_client::schema::RequestId;
use boss_protocol::{
    CoordinatorChatConnectionPhase, CoordinatorChatConnectionState, CoordinatorChatFetchOutcome,
    CoordinatorChatItemKind, CoordinatorChatPermissionResolution, CoordinatorChatReturnedDraft,
    CoordinatorChatTopicUpdate,
};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant as TokioInstant, sleep_until};

use super::cancellation::{self, Initiator, PendingCancel as WireCancel, Target};
use super::lines::{self, PermissionAnswer};
use super::push::{ChatPush, PushQueue};
use super::{
    AgentLifecycleEntry, CancelOutcome, ChatActivitySnapshot, ChatError, ConnectionStatus, EnginePromptDelivery,
    EnginePromptWaitReason, EngineWithdrawal, PendingHandoffDelta, ReplacementPreparation, ServiceTuning,
};
use super::{ConnectError, HostConnection, HostEndpoint, HostFrame, LinkError};
use crate::intent::{IntentLog, WithdrawReason};
use crate::queue::PromptOrigin;
use crate::redact::CredentialRedactor;
use crate::reducer::ConversationReducer;
use crate::retention::Generation;
use crate::snapshot::save_snapshot;
use crate::turns::{ActiveThreadFilter, AttributionSnapshot, ThreadBindings};

/// Identity and payload for one operator send. Routing flags stay as
/// separate arguments so this stays under the giant-struct field limit.
pub(super) struct OperatorSend {
    pub text: String,
    pub client_message_id: String,
    pub device_id: String,
    pub attachments: Vec<crate::ImageSource>,
}

/// What a handle asks the task to do. Each carries the channel the answer
/// goes back on.
pub(super) enum Command {
    WithdrawMessage {
        generation: String,
        client_message_id: String,
        reply: oneshot::Sender<Result<boss_protocol::CoordinatorChatWithdrawalStatus, ChatError>>,
    },
    CancelEngine {
        intent_id: u64,
        reply: oneshot::Sender<Result<bool, ChatError>>,
    },
    IsIdle {
        reply: oneshot::Sender<bool>,
    },
    PeakContextTokens {
        reply: oneshot::Sender<u64>,
    },
    ThreadBindings {
        reply: oneshot::Sender<ThreadBindings>,
    },
    Attribution {
        reply: oneshot::Sender<Box<AttributionSnapshot>>,
    },
    SendOperator {
        queue_only: bool,
        thread_filter: Option<ActiveThreadFilter>,
        on_accept: Box<dyn FnOnce() + Send>,
        attachments: Vec<crate::ImageSource>,
        text: String,
        client_message_id: String,
        device_id: String,
        reply: oneshot::Sender<Result<crate::accepted_sends::AcceptedSend, ChatError>>,
    },
    QueueEngine {
        text: String,
        reply: oneshot::Sender<Result<u64, ChatError>>,
    },
    QueueEngineTracked {
        origin: PromptOrigin,
        text: String,
        reply: oneshot::Sender<Result<EnginePromptDelivery, ChatError>>,
    },
    WithdrawEngine {
        intent_id: u64,
        reason: WithdrawReason,
        reply: oneshot::Sender<Result<EngineWithdrawal, ChatError>>,
    },
    QueueWaitReason {
        intent_id: u64,
        reply: oneshot::Sender<EnginePromptWaitReason>,
    },
    Cancel {
        reply: oneshot::Sender<Result<CancelOutcome, ChatError>>,
    },
    CancelTurn {
        reply: oneshot::Sender<Result<CancelOutcome, ChatError>>,
    },
    AnswerPermission {
        request_id: String,
        option_id: String,
        reply: oneshot::Sender<Result<(), ChatError>>,
    },
    Fetch {
        after_seq: u64,
        reply: oneshot::Sender<Box<CoordinatorChatFetchOutcome>>,
    },
    ClearPoint {
        now_ms: u64,
        reply: oneshot::Sender<boss_protocol::CoordinatorChatClearPoint>,
    },
    ActivitySnapshot {
        reply: oneshot::Sender<ChatActivitySnapshot>,
    },
    AgentLifecycle {
        reply: oneshot::Sender<Vec<AgentLifecycleEntry>>,
    },
    FreezeIfQuiescent {
        /// Set for an idle reap, which judges running subagents differently.
        idle_reap_wait_for_subagents: Option<bool>,
        reply: oneshot::Sender<Result<(), ChatActivitySnapshot>>,
    },
    Unfreeze {
        reply: oneshot::Sender<()>,
    },
    PrepareForReplacement {
        reply: oneshot::Sender<Result<ReplacementPreparation, ChatError>>,
    },
    WithdrawForReplacement {
        reply: oneshot::Sender<Result<Vec<CoordinatorChatReturnedDraft>, ChatError>>,
    },
    AppendNotice {
        key: Option<String>,
        notice_kind: boss_protocol::CoordinatorChatNoticeKind,
        text: String,
        reply: oneshot::Sender<Result<boss_protocol::CoordinatorChatItem, ChatError>>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

enum Link {
    /// Not connected; try again at `retry_at`.
    Down {
        retry_at: Instant,
    },
    Up(HostConnection),
}

#[derive(PartialEq, Eq)]
enum Flow {
    Continue,
    Stop,
}

pub(super) struct Actor {
    wiring: Wiring,
    convo: Conversation,
    publish: Publishing,
    link_state: LinkState,
    upkeep: Upkeep,
}

/// What the task was started with and listens on.
struct Wiring {
    generation: Generation,
    endpoint: HostEndpoint,
    redactor: CredentialRedactor,
    tuning: ServiceTuning,
    commands: mpsc::Receiver<Command>,
}

/// Callers awaiting wire dispatch and turn completion for a tracked engine
/// prompt.
struct PromptWatcher {
    sent: Option<oneshot::Sender<Result<(), ChatError>>>,
    finished: Option<oneshot::Sender<()>>,
}

/// Permission answer written on this connection that the reducer has not yet echoed.
struct PermissionWrite {
    epoch: u64,
    selected: bool,
}

/// The conversation and what is needed to extend it.
#[derive(bon::Builder)]
struct Conversation {
    #[builder(default)]
    pending_cancels: Vec<PendingCancel>,
    reducer: ConversationReducer,
    intent: IntentLog,
    /// Every client message id the intent log holds for this generation, so a
    /// retried send is answered, not queued twice.
    client_message_ids: HashSet<String>,
    cancelled_client_message_ids: HashSet<String>,
    /// Device-scoped accepted sends, including receipts that survive recreation.
    #[builder(default)]
    accepted_sends: HashMap<(String, String), crate::accepted_sends::AcceptedSend>,
    /// Permission requests this service has already written an answer for
    /// whose echo has not yet cleared them from the reducer, tagged with the
    /// connection epoch that wrote the answer.
    #[builder(default)]
    answered_permissions: HashMap<String, PermissionWrite>,
    /// Tracked engine prompts awaiting wire dispatch and/or prompt response.
    #[builder(default)]
    prompt_watchers: HashMap<u64, PromptWatcher>,
    /// Pending sibling handoff deltas attached to outbound operator prompts,
    /// keyed by `intent_id` until the host echoes or injects that prompt.
    #[builder(default)]
    in_flight_handoff_deltas: HashMap<u64, PendingHandoffDelta>,
    /// Highest `usage_update.used` observed in this generation.
    #[builder(default)]
    peak_context_tokens: u64,
}

struct PendingCancel {
    reply: oneshot::Sender<Result<CancelOutcome, ChatError>>,
    outcome: CancelOutcome,
}

/// How the conversation reaches the app.
struct Publishing {
    pushes: broadcast::Sender<ChatPush>,
    status: watch::Sender<ConnectionStatus>,
    queue: PushQueue,
    /// The state last seen, to publish only changes to it.
    published_state: CoordinatorChatConnectionState,
}

/// Bookkeeping for snapshots, shutdown, and upgrade quiescence freeze.
struct Upkeep {
    records_since_snapshot: u64,
    /// The periodic snapshot being written, if one is. Logs its own failure.
    snapshot_task: Option<JoinHandle<()>>,
    /// Told once the task has published what it held and written its last
    /// snapshot.
    shutdown_reply: Option<oneshot::Sender<()>>,
    /// True once an idle auto-upgrade has verified quiescence and frozen new
    /// prompt acceptance/dispatch right before teardown.
    frozen_for_upgrade: bool,
}

/// Catch-up against the current host connection.
struct CatchUp {
    /// Whether every record the host held when this connection was made has
    /// been applied. Nothing is sent before that: the reducer does not yet
    /// know what the agent is doing.
    caught_up: bool,
    /// Whether any frame has arrived on this connection. A frame proves the
    /// host registered this client's handshake, so shutdown no longer needs
    /// to wait for the takeover boundary to keep that handshake from
    /// displacing a later client.
    saw_frame: bool,
    /// The host has sent this connection's takeover boundary record, which it
    /// writes only after fencing the previous client. Catch-up waits for this
    /// rather than sampling the journal file, so a prompt the old connection
    /// still had buffered is journalled before anything is resent.
    saw_takeover: bool,
    /// Inactivity deadline for the takeover boundary. `Some(_)` while
    /// connected and `!saw_takeover`; each host frame received before the
    /// boundary extends it by `takeover_timeout`. `None` once caught up or
    /// disconnected.
    deadline: Option<Instant>,
}

impl CatchUp {
    fn idle() -> Self {
        Self {
            caught_up: false,
            saw_frame: false,
            saw_takeover: false,
            deadline: None,
        }
    }

    fn waiting_for_boundary(deadline: Instant) -> Self {
        Self {
            caught_up: false,
            // Replaced for every connection, which is where this resets.
            saw_frame: false,
            saw_takeover: false,
            deadline: Some(deadline),
        }
    }
}

/// Where the connection stands. Constructed with struct literals so every
/// field is set at each transition.
struct LinkState {
    link: Link,
    /// Monotonic counter incremented on each new host connection so
    /// `finish_catch_up` drops only permission-answer markers from older
    /// connections.
    connection_epoch: u64,
    catch_up: CatchUp,
    failures: u32,
    /// A failed Stop write, retaining its original target through reconnect.
    cancel_pending: Option<WireCancel>,
}

/// Everything the task starts from.
#[derive(bon::Builder)]
pub(super) struct ActorInit {
    pub(super) generation: Generation,
    pub(super) endpoint: HostEndpoint,
    pub(super) redactor: CredentialRedactor,
    pub(super) tuning: ServiceTuning,
    pub(super) reducer: ConversationReducer,
    pub(super) intent: IntentLog,
    pub(super) client_message_ids: HashSet<String>,
    pub(super) cancelled_client_message_ids: HashSet<String>,
    pub(super) accepted_sends: HashMap<(String, String), crate::accepted_sends::AcceptedSend>,
    pub(super) commands: mpsc::Receiver<Command>,
    pub(super) pushes: broadcast::Sender<ChatPush>,
    pub(super) status: watch::Sender<ConnectionStatus>,
}

impl Actor {
    pub(super) fn new(init: ActorInit) -> Self {
        let published_state = init.reducer.state().clone();
        let queue = PushQueue::new(init.tuning.delta_publish_interval);
        Self {
            wiring: Wiring {
                generation: init.generation,
                endpoint: init.endpoint,
                redactor: init.redactor,
                tuning: init.tuning,
                commands: init.commands,
            },
            convo: Conversation::builder()
                .peak_context_tokens(init.reducer.state().usage.as_ref().map_or(0, |u| u.used))
                .reducer(init.reducer)
                .intent(init.intent)
                .client_message_ids(init.client_message_ids)
                .cancelled_client_message_ids(init.cancelled_client_message_ids)
                .accepted_sends(init.accepted_sends)
                .build(),
            publish: Publishing {
                pushes: init.pushes,
                status: init.status,
                queue,
                published_state,
            },
            link_state: LinkState {
                link: Link::Down {
                    retry_at: Instant::now(),
                },
                connection_epoch: 0,
                catch_up: CatchUp::idle(),
                failures: 0,
                cancel_pending: None,
            },
            upkeep: Upkeep {
                records_since_snapshot: 0,
                snapshot_task: None,
                shutdown_reply: None,
                frozen_for_upgrade: false,
            },
        }
    }

    pub(super) async fn run(mut self) {
        self.set_status(ConnectionStatus::Connecting);
        loop {
            let flush_due = self.publish.queue.due();
            let retry_at = match &self.link_state.link {
                Link::Down { retry_at } => Some(*retry_at),
                Link::Up(_) => None,
            };
            let takeover_deadline = self.link_state.catch_up.deadline;
            tokio::select! {
                command = self.wiring.commands.recv() => {
                    // Every handle was dropped.
                    let Some(command) = command else { break };
                    if self.handle(command).await == Flow::Stop {
                        break;
                    }
                }
                frames = read_link(&mut self.link_state.link) => match frames {
                    Ok(frames) => self.apply_frames(frames).await,
                    Err(LinkError::Protocol(reason)) => self.protocol_failed(&reason),
                    Err(error) => self.link_lost(&error),
                },
                () = until(retry_at) => self.connect().await,
                () = until(takeover_deadline) => self.takeover_timed_out(),
                () = until(flush_due) => {}
            }
            if self.stopped().is_some() {
                break;
            }
            if self.settle_pending_cancels() {
                self.dispatch().await;
            }
            self.flush_if_due();
        }
        // Reached with no reason on record only when every handle was dropped.
        self.trace_lifecycle("service_detached", None);
        self.set_status(ConnectionStatus::Stopped {
            reason: "the chat service was dropped".to_owned(),
        });
        self.finish().await;
        if let Some(reply) = self.upkeep.shutdown_reply.take() {
            let _ = reply.send(());
        }
    }

    fn stopped(&self) -> Option<String> {
        match &*self.publish.status.borrow() {
            ConnectionStatus::Stopped { reason } => Some(reason.clone()),
            _ => None,
        }
    }

    fn trace_lifecycle(&self, event: &'static str, initiator: Option<Initiator>) {
        if self.wiring.tuning.cancellation_gate.enabled() {
            Target::capture(&self.convo.reducer).log(
                self.wiring.generation.id(),
                &self.wiring.redactor,
                self.convo.reducer.last_wire_seq(),
                event,
                initiator,
            );
        }
    }

    // ---- commands ---------------------------------------------------------

    async fn handle(&mut self, command: Command) -> Flow {
        match command {
            Command::WithdrawMessage {
                generation,
                client_message_id,
                reply,
            } => {
                let _ = reply.send(self.withdraw_message(&generation, &client_message_id));
            }
            Command::CancelEngine { intent_id, reply } => {
                let queue = self.convo.reducer.queue();
                let active = queue.in_flight().is_some_and(|p| p.prompt.intent_id == intent_id)
                    || queue
                        .dispatched_awaiting_wire()
                        .iter()
                        .any(|p| p.prompt.intent_id == intent_id);
                let result = self.withdraw_engine(intent_id, WithdrawReason::Timeout);
                let result = if result.is_ok() && active {
                    self.cancel(Initiator::EnginePrompt).await.map(|_| true)
                } else {
                    result.map(|_| false)
                };
                let _ = reply.send(result);
            }
            Command::IsIdle { reply } => {
                let queue = self.convo.reducer.queue();
                let _ = reply.send(self.is_live_for_writes() && !queue.is_busy() && queue.queued_len() == 0);
            }
            Command::PeakContextTokens { reply } => {
                let _ = reply.send(self.convo.peak_context_tokens);
            }
            Command::ThreadBindings { reply } => {
                let _ = reply.send(self.convo.reducer.thread_bindings());
            }
            Command::Attribution { reply } => {
                let _ = reply.send(Box::new(self.convo.reducer.attribution_snapshot()));
            }
            Command::SendOperator {
                queue_only,
                thread_filter,
                on_accept,
                attachments,
                text,
                client_message_id,
                device_id,
                reply,
            } => {
                let _ = reply.send(
                    self.send_operator(
                        OperatorSend {
                            text,
                            client_message_id,
                            device_id,
                            attachments,
                        },
                        thread_filter,
                        queue_only,
                        on_accept,
                    )
                    .await,
                );
            }
            Command::QueueEngine { text, reply } => {
                let _ = reply.send(self.queue_engine(text).await);
            }
            Command::QueueEngineTracked { origin, text, reply } => {
                // Acceptance is the durable intent append. Reply before
                // dispatching so a host that stalls the socket write cannot
                // delay the caller's acceptance (and its lifecycle lock).
                match self.queue_engine_tracked(origin, text) {
                    Ok(delivery) => {
                        let _ = reply.send(Ok(delivery));
                        self.dispatch().await;
                    }
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                }
            }
            Command::WithdrawEngine {
                intent_id,
                reason,
                reply,
            } => {
                let _ = reply.send(self.withdraw_engine(intent_id, reason));
            }
            Command::QueueWaitReason { intent_id, reply } => {
                let _ = reply.send(self.queue_wait_reason(intent_id));
            }
            Command::Cancel { reply } => {
                let result = self.cancel(Initiator::ClientStop).await;
                match result {
                    Ok(outcome) if self.convo.reducer.queue().has_pending_steering() => {
                        self.convo.pending_cancels.push(PendingCancel { reply, outcome });
                    }
                    result => {
                        let _ = reply.send(result);
                    }
                }
            }
            Command::CancelTurn { reply } => {
                let _ = reply.send(self.cancel_turn().await);
            }
            Command::AnswerPermission {
                request_id,
                option_id,
                reply,
            } => {
                let _ = reply.send(self.answer_permission(&request_id, &option_id).await);
            }
            Command::Fetch { after_seq, reply } => {
                let _ = reply.send(Box::new(self.fetch(after_seq)));
            }
            Command::ClearPoint { now_ms, reply } => {
                let _ = reply.send(self.convo.reducer.clear_point(now_ms));
            }
            Command::ActivitySnapshot { reply } => {
                let _ = reply.send(self.activity_snapshot());
            }
            Command::AgentLifecycle { reply } => {
                let _ = reply.send(self.agent_lifecycle());
            }
            Command::FreezeIfQuiescent {
                idle_reap_wait_for_subagents,
                reply,
            } => {
                let snap = self.activity_snapshot();
                let quiescent = match idle_reap_wait_for_subagents {
                    Some(wait) => snap.is_quiescent_for_idle_reap(wait, now_unix_ms()),
                    None => snap.is_quiescent(),
                };
                if quiescent {
                    self.upkeep.frozen_for_upgrade = true;
                    let _ = reply.send(Ok(()));
                } else {
                    let _ = reply.send(Err(snap));
                }
            }
            Command::Unfreeze { reply } => {
                self.upkeep.frozen_for_upgrade = false;
                let _ = reply.send(());
            }
            Command::PrepareForReplacement { reply } => {
                let _ = reply.send(self.prepare_for_replacement());
            }
            Command::WithdrawForReplacement { reply } => {
                let _ = reply.send(self.withdraw_for_replacement());
            }
            Command::AppendNotice {
                key,
                notice_kind,
                text,
                reply,
            } => {
                let _ = reply.send(self.append_notice_once(key, notice_kind, text));
            }
            Command::Shutdown { reply } => {
                self.trace_lifecycle("service_shutdown_detach", None);
                self.set_status(ConnectionStatus::Stopped {
                    reason: "the chat service was shut down".to_owned(),
                });
                self.upkeep.shutdown_reply = Some(reply);
                return Flow::Stop;
            }
        }
        Flow::Continue
    }

    /// Accepts an operator message. The message is in the intent log, which
    /// is what survives a restart, before the caller hears it was accepted.
    async fn send_operator(
        &mut self,
        send: OperatorSend,
        thread_filter: Option<ActiveThreadFilter>,
        queue_only: bool,
        on_accept: Box<dyn FnOnce() + Send>,
    ) -> Result<crate::accepted_sends::AcceptedSend, ChatError> {
        let OperatorSend {
            text,
            client_message_id,
            device_id,
            attachments,
        } = send;
        if self.upkeep.frozen_for_upgrade {
            return Err(ChatError::Rejected(
                "the coordinator is upgrading; please retry in a moment".to_owned(),
            ));
        }
        if client_message_id.trim().is_empty() {
            return Err(ChatError::Rejected("a message needs a client message id".to_owned()));
        }
        if text.trim().is_empty() && attachments.is_empty() {
            return Err(ChatError::Rejected("the message is empty".to_owned()));
        }
        let key = (device_id.clone(), client_message_id.clone());
        let existing = self.convo.accepted_sends.get(&key).cloned();
        let strict = self.wiring.tuning.strict_send_idempotency.enabled();
        if let Some(existing) = &existing
            && (strict || existing.generation_id == self.wiring.generation.id())
            && !(strict && !existing.digest.is_empty())
        {
            return Ok(existing.clone());
        }
        let generation = self.wiring.generation.clone();
        let intent_id = self.convo.intent.next_intent_id();
        let image_text = text.clone();
        let stored = tokio::task::spawn_blocking(move || {
            crate::images::store_sources_with_digest(&generation, intent_id, &attachments, &image_text)
        })
        .await
        .map_err(|error| ChatError::Storage(error.to_string()))?;
        let (images, digest) = match stored {
            Ok(stored) => stored,
            Err(rejections) => {
                // Only a vanished source may fall back to the receipt. Any
                // other rejection means this retry carries a bad or changed
                // payload, which the caller has to hear about.
                let source_vanished = rejections.iter().all(|rejection| {
                    rejection.reason == boss_protocol::CoordinatorChatAttachmentRejectionReason::FileAccess
                });
                if let Some(existing) = existing
                    && source_vanished
                    && (strict || existing.generation_id == self.wiring.generation.id())
                {
                    return Ok(existing);
                }
                return Err(ChatError::AttachmentsRejected(rejections));
            }
        };
        if let Some(existing) = &existing
            && (strict || existing.generation_id == self.wiring.generation.id())
        {
            crate::images::remove_intent_images(&self.wiring.generation, intent_id);
            if strict && !existing.digest.is_empty() && existing.digest != digest {
                return Err(ChatError::AlreadyExists(
                    "client_message_id already used with different content".to_owned(),
                ));
            }
            return Ok(existing.clone());
        }
        let record = self
            .convo
            .intent
            .append_queued_operator(
                text,
                client_message_id.clone(),
                images.clone(),
                thread_filter,
                queue_only,
            )
            .map_err(|error| {
                crate::images::remove_intent_images(&self.wiring.generation, intent_id);
                self.storage_failed(&error)
            })?;
        let message_id = match &record.kind {
            crate::intent::IntentRecordKind::Queued {
                message_id: Some(id), ..
            } => id.clone(),
            _ => {
                return Err(ChatError::Storage(
                    "queued operator record missing message_id".to_owned(),
                ));
            }
        };
        let accepted = crate::accepted_sends::AcceptedSend {
            device_id,
            generation_id: self.wiring.generation.id().to_owned(),
            client_message_id: client_message_id.clone(),
            digest,
            message_id,
        };
        if let Some(path) = crate::accepted_sends::store_path(&self.wiring.generation)
            && let Err(error) = crate::accepted_sends::append(&path, &accepted)
        {
            tracing::warn!(%error, "could not persist accepted send receipt");
        }
        self.convo.accepted_sends.insert(key, accepted.clone());
        self.convo.client_message_ids.insert(client_message_id);
        on_accept();
        self.convo.reducer.apply_intent_record(&record);
        self.dispatch().await;
        Ok(accepted)
    }

    fn release_accepted_sends(&mut self, message_id: &str) {
        let keys: Vec<_> = self
            .convo
            .accepted_sends
            .iter()
            .filter(|(_, receipt)| receipt.message_id == message_id)
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            if let Some(mut existing) = self.convo.accepted_sends.remove(&key) {
                existing.message_id.clear();
                if let Some(path) = crate::accepted_sends::store_path(&self.wiring.generation) {
                    let _ = crate::accepted_sends::append(&path, &existing);
                }
            }
        }
    }

    async fn queue_engine(&mut self, text: String) -> Result<u64, ChatError> {
        if self.upkeep.frozen_for_upgrade {
            return Err(ChatError::Rejected(
                "the coordinator is upgrading; please retry in a moment".to_owned(),
            ));
        }
        let record = self
            .convo
            .intent
            .append_queued(PromptOrigin::Engine, text, None, Vec::new())
            .map_err(|error| self.storage_failed(&error))?;
        let intent_id = record.intent_id();
        self.convo.reducer.apply_intent_record(&record);
        self.dispatch().await;
        Ok(intent_id)
    }

    fn queue_engine_tracked(&mut self, origin: PromptOrigin, text: String) -> Result<EnginePromptDelivery, ChatError> {
        if self.upkeep.frozen_for_upgrade {
            return Err(ChatError::Rejected(
                "the coordinator is upgrading; please retry in a moment".to_owned(),
            ));
        }
        if let CoordinatorChatConnectionPhase::Failed { reason } = &self.convo.reducer.state().phase {
            return Err(ChatError::NotRunning(reason.clone()));
        }
        let record = self
            .convo
            .intent
            .append_queued(origin, text, None, Vec::new())
            .map_err(|error| self.storage_failed(&error))?;
        let intent_id = record.intent_id();
        self.convo.reducer.apply_intent_record(&record);
        let (sent_tx, sent_rx) = oneshot::channel();
        let (finished_tx, finished_rx) = oneshot::channel();
        self.convo.prompt_watchers.insert(
            intent_id,
            PromptWatcher {
                sent: Some(sent_tx),
                finished: Some(finished_tx),
            },
        );
        Ok(EnginePromptDelivery::new(intent_id, sent_rx, finished_rx))
    }

    fn withdraw_engine(&mut self, intent_id: u64, reason: WithdrawReason) -> Result<EngineWithdrawal, ChatError> {
        let queue = self.convo.reducer.queue();
        let in_queued = queue
            .queued()
            .iter()
            .any(|entry| entry.intent_id == intent_id && entry.origin.is_engine());
        let in_dispatched = queue
            .dispatched_awaiting_wire()
            .iter()
            .any(|entry| entry.prompt.intent_id == intent_id && entry.prompt.origin.is_engine() && !entry.withdrawn);
        if !in_queued && !in_dispatched {
            return Ok(EngineWithdrawal::NotPending);
        }
        let record = self
            .convo
            .intent
            .append_withdrawn(intent_id, reason)
            .map_err(|error| self.storage_failed(&error))?;
        self.convo.reducer.apply_intent_record(&record);
        if in_queued {
            self.fail_prompt_watcher(intent_id, ChatError::Rejected("engine prompt was withdrawn".to_owned()));
            Ok(EngineWithdrawal::Withdrawn)
        } else {
            // Already written to the host: the adapter will run it and its wire
            // echo still resolves the sent watcher.
            Ok(EngineWithdrawal::AlreadyDispatched)
        }
    }

    fn queue_wait_reason(&self, intent_id: u64) -> EnginePromptWaitReason {
        if let CoordinatorChatConnectionPhase::Failed { reason } = &self.convo.reducer.state().phase {
            return EnginePromptWaitReason::SessionFailed { reason: reason.clone() };
        }
        let queue = self.convo.reducer.queue();
        if queue
            .dispatched_awaiting_wire()
            .iter()
            .any(|entry| entry.prompt.intent_id == intent_id)
        {
            return EnginePromptWaitReason::AwaitingHostEcho;
        }
        if !queue.queued().iter().any(|entry| entry.intent_id == intent_id) {
            return EnginePromptWaitReason::NotWaiting;
        }
        if !self.is_live_for_writes() {
            let status = match &*self.publish.status.borrow() {
                ConnectionStatus::Connecting => "connecting".to_owned(),
                ConnectionStatus::CatchingUp => "catching up".to_owned(),
                ConnectionStatus::Reconnecting { reason } => format!("reconnecting ({reason})"),
                ConnectionStatus::Stopped { reason } => format!("stopped ({reason})"),
                ConnectionStatus::Live => "disconnected".to_owned(),
            };
            return EnginePromptWaitReason::HostNotLive { status };
        }
        if self.convo.reducer.state().session_id.is_none() {
            return EnginePromptWaitReason::SessionNotReady;
        }
        if queue.has_active_turn() {
            return EnginePromptWaitReason::CoordinatorMidTurn;
        }
        EnginePromptWaitReason::QueuedBehindEnginePrompt
    }

    fn fail_prompt_watcher(&mut self, intent_id: u64, error: ChatError) {
        if let Some(mut watcher) = self.convo.prompt_watchers.remove(&intent_id)
            && let Some(tx) = watcher.sent.take()
        {
            let _ = tx.send(Err(error));
        }
    }

    fn fail_unsent_watchers(&mut self, reason: &str) {
        let unsent: Vec<u64> = self
            .convo
            .prompt_watchers
            .iter()
            .filter_map(|(&id, watcher)| watcher.sent.is_some().then_some(id))
            .collect();
        for id in unsent {
            self.fail_prompt_watcher(id, ChatError::NotRunning(reason.to_owned()));
        }
    }

    /// True when the host connection is up and has finished catching up, so
    /// the reducer reflects current agent state and wire writes are safe.
    fn is_live_for_writes(&self) -> bool {
        matches!(self.link_state.link, Link::Up(_)) && self.link_state.catch_up.caught_up
    }

    /// Stop: returns queued operator messages to the composer, answers every
    /// pending permission request as cancelled (the protocol requires it
    /// before the cancel itself), then cancels the turn. Queued engine
    /// prompts stay queued and run when the turn ends.
    async fn cancel(&mut self, initiator: Initiator) -> Result<CancelOutcome, ChatError> {
        self.trace_lifecycle("cancel_requested", Some(initiator));
        let plan = self.convo.reducer.queue().plan_stop();
        if !self.is_live_for_writes() && (plan.send_cancel || matches!(self.link_state.link, Link::Up(_))) {
            // Nothing has been changed yet, so the caller can simply try again
            // once the connection is live and caught up.
            return Err(ChatError::Disconnected);
        }
        let returned = if self.convo.reducer.queue().has_pending_steering() {
            // Defer durable withdrawals until steering settles so a failed,
            // uncertain, or interrupted Stop never drops unsent drafts.
            Vec::new()
        } else {
            self.withdraw_operator_prompts_for_stop(&plan.returned_operator_prompts)?
        };
        if plan.send_cancel && self.convo.pending_cancels.is_empty() {
            let pending = WireCancel::new(&self.convo.reducer, initiator);
            if self.write_cancel_on_wire().await.is_err() {
                self.link_state.cancel_pending = Some(pending);
                self.trace_lifecycle("cancel_write_uncertain", Some(initiator));
            } else {
                self.trace_lifecycle("cancel_written", Some(initiator));
            }
        }
        Ok(CancelOutcome {
            cancelled_turn: plan.send_cancel,
            returned_to_composer: returned,
        })
    }

    async fn cancel_turn(&mut self) -> Result<CancelOutcome, ChatError> {
        let plan = self.convo.reducer.queue().plan_stop();
        if !plan.returned_operator_prompts.is_empty() {
            return Err(ChatError::FailedPrecondition(
                "queued operator messages would be withdrawn; call StopTurn".to_owned(),
            ));
        }
        self.cancel(Initiator::ClientStop).await
    }

    fn permission_was_answered(&self, request_id: &str) -> bool {
        self.convo.reducer.items().iter().rev().any(|item| {
            matches!(
                &item.kind,
                CoordinatorChatItemKind::PermissionRequest(request)
                    if request.request_id == request_id
                        && matches!(request.resolution, CoordinatorChatPermissionResolution::Selected { .. })
            )
        })
    }

    fn withdraw_operator_prompts_for_stop(
        &mut self,
        prompts: &[crate::queue::QueuedPrompt],
    ) -> Result<Vec<CoordinatorChatReturnedDraft>, ChatError> {
        let mut returned = Vec::with_capacity(prompts.len());
        for prompt in prompts {
            let record = self
                .convo
                .intent
                .append_withdrawn(prompt.intent_id, WithdrawReason::StopReturnedToComposer)
                .map_err(|error| self.storage_failed(&error))?;
            self.convo.reducer.apply_intent_record(&record);
            if let Some(id) = &prompt.client_message_id {
                // The composer may send the same draft again under its id.
                if !self
                    .convo
                    .reducer
                    .queue()
                    .steering_client_ids()
                    .any(|pending| pending == id)
                {
                    self.convo.client_message_ids.remove(id);
                    if let Some(message_id) = &prompt.message_id {
                        self.release_accepted_sends(message_id);
                    }
                }
            }
            returned.push(CoordinatorChatReturnedDraft {
                images: crate::images::project(prompt.images(), &self.wiring.redactor),
                client_message_id: prompt.client_message_id.clone(),
                text: self.wiring.redactor.redact_str(prompt.text()),
            });
        }
        Ok(returned)
    }

    /// Return only input whose insertion has been ruled out. A delivered or
    /// uncertain steer stays out of the composer even if Stop raced it.
    fn settle_pending_cancels(&mut self) -> bool {
        if self.convo.pending_cancels.is_empty() {
            return false;
        }
        if let CoordinatorChatConnectionPhase::Failed { reason } = &self.convo.reducer.state().phase {
            for pending in self.convo.pending_cancels.drain(..) {
                let _ = pending.reply.send(Err(ChatError::Rejected(reason.clone())));
            }
            return false;
        }
        if self.convo.reducer.queue().has_pending_steering() {
            return false;
        }
        let delivered: HashSet<_> = self
            .convo
            .reducer
            .items()
            .iter()
            .filter_map(|item| match &item.kind {
                boss_protocol::CoordinatorChatItemKind::Message(message) => message.client_message_id.as_ref(),
                _ => None,
            })
            .collect();
        let queued_operator: Vec<_> = self
            .convo
            .reducer
            .queue()
            .queued()
            .iter()
            .filter(|prompt| prompt.origin == PromptOrigin::Operator)
            .filter(|prompt| {
                !prompt
                    .client_message_id
                    .as_ref()
                    .is_some_and(|id| delivered.contains(id))
            })
            .cloned()
            .collect();
        let returned = match self.withdraw_operator_prompts_for_stop(&queued_operator) {
            Ok(returned) => returned,
            Err(error) => {
                for pending in self.convo.pending_cancels.drain(..) {
                    let message = error.to_string();
                    let _ = pending.reply.send(Err(ChatError::Storage(message)));
                }
                return false;
            }
        };
        let mut returned = Some(returned);
        for mut pending in self.convo.pending_cancels.drain(..) {
            if let Some(drafts) = returned.take() {
                pending.outcome.returned_to_composer = drafts;
            }
            let _ = pending.reply.send(Ok(pending.outcome));
        }
        true
    }

    /// Writes a permission response for `id` unless this service has already
    /// written one whose echo is still in flight. Returns `Ok(true)` when a
    /// response was written and `Ok(false)` when it was skipped.
    async fn write_permission_response_once(
        &mut self,
        id: &RequestId,
        answer: PermissionAnswer<'_>,
    ) -> Result<bool, ChatError> {
        let key = id.to_string();
        if self.convo.answered_permissions.contains_key(&key) {
            return Ok(false);
        }
        self.write(&lines::permission_response_line(id, answer)).await?;
        self.convo.answered_permissions.insert(
            key,
            PermissionWrite {
                epoch: self.link_state.connection_epoch,
                selected: matches!(answer, PermissionAnswer::Selected(_)),
            },
        );
        Ok(true)
    }

    /// Answers every pending permission request as cancelled (skipping any
    /// already answered whose echo is still in flight), then sends
    /// `session/cancel`. Records those ids so a later app answer or second
    /// Stop cannot send a second response to the same request.
    async fn write_cancel_on_wire(&mut self) -> Result<(), ChatError> {
        for id in self.convo.reducer.pending_permission_request_ids() {
            self.write_permission_response_once(&id, PermissionAnswer::Cancelled)
                .await?;
        }
        if let Some(session_id) = self.convo.reducer.state().session_id.clone() {
            self.write(&lines::cancel_line(&session_id)).await?;
        }
        Ok(())
    }

    /// Answers a permission request the agent is waiting on.
    ///
    /// `request_id` names the agent's request, and only the agent's: it is
    /// looked up among the requests the agent made, never among the ones this
    /// service sent. The agent numbers its requests from 0, so its request 1
    /// and the client's request 1 are unrelated, and a response is matched to
    /// its request by direction as well as by id.
    async fn answer_permission(&mut self, request_id: &str, option_id: &str) -> Result<(), ChatError> {
        if self.upkeep.frozen_for_upgrade {
            return Err(ChatError::Rejected(
                "the coordinator is being replaced; please retry in a moment".to_owned(),
            ));
        }
        if self.wiring.tuning.deny_permissions {
            return Err(ChatError::Rejected(
                "unattended sessions deny all permission requests".to_owned(),
            ));
        }
        if !self.is_live_for_writes() {
            return Err(ChatError::Disconnected);
        }
        let pending = self.convo.reducer.pending_permission_request_ids();
        // Anything no longer pending has been answered and echoed.
        self.convo
            .answered_permissions
            .retain(|answered, _| pending.iter().any(|id| id.to_string() == *answered));
        let Some(id) = pending.into_iter().find(|id| id.to_string() == request_id) else {
            if self.permission_was_answered(request_id) {
                return Err(ChatError::AlreadyExists(format!(
                    "permission request {} was already answered",
                    self.wiring.redactor.redact_str(request_id)
                )));
            }
            return Err(ChatError::FailedPrecondition(format!(
                "there is no permission request {} waiting for an answer; it may have been cancelled",
                self.wiring.redactor.redact_str(request_id)
            )));
        };
        if let Some(write) = self.convo.answered_permissions.get(request_id) {
            if write.selected {
                return Err(ChatError::AlreadyExists(format!(
                    "permission request {} was already answered",
                    self.wiring.redactor.redact_str(request_id)
                )));
            }
            return Err(ChatError::FailedPrecondition(format!(
                "there is no permission request {} waiting for an answer; it may have been cancelled",
                self.wiring.redactor.redact_str(request_id)
            )));
        }
        let offered = self
            .convo
            .reducer
            .items()
            .iter()
            .rev()
            .find_map(|item| match &item.kind {
                CoordinatorChatItemKind::PermissionRequest(request)
                    if request.request_id == request_id
                        && request.resolution == CoordinatorChatPermissionResolution::Pending =>
                {
                    Some(request.options.iter().any(|option| option.option_id == option_id))
                }
                _ => None,
            });
        if offered != Some(true) {
            return Err(ChatError::Rejected(format!(
                "{} is not one of the options the agent offered for permission request {}",
                self.wiring.redactor.redact_str(option_id),
                self.wiring.redactor.redact_str(request_id)
            )));
        }
        let _ = self
            .write_permission_response_once(&id, PermissionAnswer::Selected(option_id))
            .await?;
        Ok(())
    }

    /// The conversation after `after_seq`.
    ///
    /// Items are selected by the last record that changed them, not the one
    /// that created them: a tool call created at record 30 and finished at
    /// record 40 is news to a client that has seen only up to record 35, and
    /// a client that missed the push for the update needs it here. Local
    /// intent failure notices have no wire cursor, so always include them;
    /// clients deduplicate their stable item ids.
    fn fetch(&self, after_seq: u64) -> CoordinatorChatFetchOutcome {
        let suppress = self
            .wiring
            .tuning
            .codex_launch_mode_gate
            .suppress(self.convo.reducer.state().agent_name.as_deref());
        let mut state = self.convo.reducer.state().clone();
        if suppress {
            state.supports_native_subagent_launch_mode = false;
        }
        CoordinatorChatFetchOutcome {
            // The app filters what was cleared and fills this in.
            clear: None,
            message_queue: Some(boss_protocol::CoordinatorChatMessageQueue {
                withdrawal_enabled: self.wiring.tuning.withdrawal_gate.enabled(),
                queued_client_message_ids: self
                    .convo
                    .reducer
                    .queue()
                    .queued()
                    .iter()
                    .filter(|prompt| prompt.origin == PromptOrigin::Operator)
                    .filter(|prompt| !self.convo.reducer.queue().has_steering_attempt_for(prompt.intent_id))
                    .filter_map(|prompt| prompt.client_message_id.clone())
                    .collect(),
                withdrawn_client_message_ids: {
                    let mut ids: Vec<_> = self.convo.cancelled_client_message_ids.iter().cloned().collect();
                    ids.sort();
                    ids
                },
            }),
            threads: Vec::new(),
            item_threads: Vec::new(),
            generation: self.wiring.generation.id().to_owned(),
            items: self
                .convo
                .reducer
                .items()
                .iter()
                .filter(|item| {
                    item.updated_seq > after_seq
                        || item.id.starts_with("intent-image-error-")
                        || item.id.starts_with("intent-notice-")
                })
                .map(|item| super::launch_mode::project_item(item.clone(), suppress))
                .collect(),
            last_seq: self.convo.reducer.last_wire_seq(),
            state,
            in_progress: self.convo.reducer.in_progress_message(),
        }
    }

    fn activity_snapshot(&self) -> ChatActivitySnapshot {
        let state = self.convo.reducer.state();
        let queue = self.convo.reducer.queue();
        ChatActivitySnapshot::builder()
            .is_live(self.is_live_for_writes())
            .phase(state.phase.clone())
            .has_session(state.session_id.is_some())
            .has_active_turn(self.convo.reducer.has_active_turn_now() || queue.has_pending_steering())
            .queued_prompts(queue.queued().len() + queue.dispatched_awaiting_wire().len())
            .running_subagents(self.convo.reducer.running_subagent_count())
            .maybe_latest_running_subagent_started_ms(self.convo.reducer.latest_running_subagent_started_ms())
            .maybe_agent_version(state.agent_version.clone())
            .last_wire_seq(self.convo.reducer.last_wire_seq())
            .last_intent_seq(self.convo.reducer.last_intent_seq())
            .last_operator_seq(self.convo.reducer.last_operator_seq())
            .build()
    }

    fn agent_lifecycle(&self) -> Vec<AgentLifecycleEntry> {
        let suppress = self
            .wiring
            .tuning
            .codex_launch_mode_gate
            .suppress(self.convo.reducer.state().agent_name.as_deref());
        self.convo
            .reducer
            .items()
            .iter()
            .filter_map(|item| match &item.kind {
                CoordinatorChatItemKind::Agent(agent) => Some(AgentLifecycleEntry {
                    item_id: item.id.clone(),
                    seq: item.seq,
                    updated_seq: item.updated_seq,
                    ts_ms: item.ts_ms,
                    agent: {
                        let mut agent = agent.clone();
                        if suppress {
                            agent.launch_mode = boss_protocol::CoordinatorChatAgentLaunchMode::Unknown;
                        }
                        agent
                    },
                }),
                _ => None,
            })
            .collect()
    }

    /// Freezes the retiring generation and captures the recovery snapshot
    /// without mutating the queue. The caller persists any fallible recovery
    /// artifact first, then calls [`Self::withdraw_for_replacement`]; an abort
    /// before that point leaves queued prompts intact.
    fn prepare_for_replacement(&mut self) -> Result<ReplacementPreparation, ChatError> {
        self.upkeep.frozen_for_upgrade = true;
        let queue = self.convo.reducer.queue();
        let interrupted_turn = self.convo.reducer.has_active_turn_now()
            || !queue.dispatched_awaiting_wire().is_empty()
            || queue.has_pending_steering();
        let interrupted_agents = self.interrupted_agents_snapshot();
        if !interrupted_agents.is_empty() {
            let names: Vec<&str> = interrupted_agents.iter().map(|a| a.label.as_str()).collect();
            let notice = format!(
                "Coordinator session replaced while {} background subagent(s) were running; interrupted: {}",
                interrupted_agents.len(),
                names.join(", ")
            );
            let _ = self.append_notice(boss_protocol::CoordinatorChatNoticeKind::Info, notice);
        }
        Ok(ReplacementPreparation {
            generation_id: self.wiring.generation.id().to_owned(),
            items: self.convo.reducer.items().to_vec(),
            returned_to_composer: Vec::new(),
            interrupted_turn,
            interrupted_agents,
        })
    }

    /// Withdraws queued unsent prompts after all fallible recovery work has
    /// succeeded. The generation must already be frozen by
    /// [`Self::prepare_for_replacement`].
    fn withdraw_for_replacement(&mut self) -> Result<Vec<CoordinatorChatReturnedDraft>, ChatError> {
        let queued = self.convo.reducer.queue().queued().to_vec();
        let mut returned_to_composer = Vec::new();
        for prompt in queued {
            if self.convo.reducer.queue().has_steering_attempt_for(prompt.intent_id) {
                // Steering input may already have been received by Codex; do not
                // withdraw it or return it as an unsent composer draft.
                continue;
            }
            match prompt.origin {
                PromptOrigin::Operator => {
                    let record = self
                        .convo
                        .intent
                        .append_withdrawn(prompt.intent_id, WithdrawReason::StopReturnedToComposer)
                        .map_err(|error| self.storage_failed(&error))?;
                    self.convo.reducer.apply_intent_record(&record);
                    if let Some(id) = &prompt.client_message_id {
                        self.convo.client_message_ids.remove(id);
                        if let Some(message_id) = &prompt.message_id {
                            self.release_accepted_sends(message_id);
                        }
                    }
                    returned_to_composer.push(CoordinatorChatReturnedDraft {
                        images: crate::images::project(prompt.images(), &self.wiring.redactor),
                        client_message_id: prompt.client_message_id.clone(),
                        text: self.wiring.redactor.redact_str(prompt.text()),
                    });
                }
                PromptOrigin::Engine | PromptOrigin::EngineControl => {
                    let record = self
                        .convo
                        .intent
                        .append_withdrawn(prompt.intent_id, WithdrawReason::CallerWithdrawn)
                        .map_err(|error| self.storage_failed(&error))?;
                    self.convo.reducer.apply_intent_record(&record);
                    self.fail_prompt_watcher(
                        prompt.intent_id,
                        ChatError::Rejected("coordinator session is being replaced".to_owned()),
                    );
                }
            }
        }
        Ok(returned_to_composer)
    }

    fn interrupted_agents_snapshot(&self) -> Vec<crate::conversation::InterruptedSubagent> {
        self.convo
            .reducer
            .items()
            .iter()
            .filter_map(|item| match &item.kind {
                CoordinatorChatItemKind::Agent(agent)
                    if agent.status == boss_protocol::CoordinatorChatAgentStatus::Running =>
                {
                    let label = match agent
                        .latest_activity
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        Some(activity) => format!("{} ({activity})", agent.name),
                        None => agent.name.clone(),
                    };
                    Some(crate::conversation::InterruptedSubagent {
                        session_id: agent.session_id.clone(),
                        label,
                    })
                }
                _ => None,
            })
            .collect()
    }

    fn append_notice(
        &mut self,
        notice_kind: boss_protocol::CoordinatorChatNoticeKind,
        text: String,
    ) -> Result<boss_protocol::CoordinatorChatItem, ChatError> {
        self.append_notice_once(None, notice_kind, text)
    }

    fn append_notice_once(
        &mut self,
        key: Option<String>,
        notice_kind: boss_protocol::CoordinatorChatNoticeKind,
        text: String,
    ) -> Result<boss_protocol::CoordinatorChatItem, ChatError> {
        if let Some(key) = &key {
            let id = format!("intent-notice-key-{key}");
            if let Some(item) = self.convo.reducer.items().iter().find(|item| item.id == id) {
                return Ok(item.clone());
            }
        }
        let wire_seq = self.convo.reducer.last_wire_seq();
        let record = match key {
            Some(key) => self.convo.intent.append_keyed_notice(key, notice_kind, text, wire_seq),
            None => self.convo.intent.append_notice(notice_kind, text, wire_seq),
        }
        .map_err(|error| self.storage_failed(&error))?;
        let delta = self.convo.reducer.apply_intent_record(&record);
        let now = Instant::now();
        let mut inserted = None;
        for id in &delta.upserted_item_ids {
            if let Some(item) = self.convo.reducer.items().iter().rev().find(|item| item.id == *id) {
                self.publish.queue.push_item(item.clone(), now);
                inserted = Some(item.clone());
            }
        }
        self.flush();
        inserted.ok_or_else(|| ChatError::Storage("notice record did not produce a chat item".to_owned()))
    }

    // ---- the host's records -------------------------------------------------

    async fn apply_frames(&mut self, frames: Vec<HostFrame>) {
        if !frames.is_empty() {
            self.link_state.catch_up.saw_frame = true;
        }
        let now = Instant::now();
        for frame in frames {
            let record = match frame {
                HostFrame::TakeoverBoundary => {
                    self.link_state.catch_up.saw_takeover = true;
                    self.link_state.catch_up.deadline = None;
                    continue;
                }
                HostFrame::Record(record) => record,
            };
            // Inactivity, not total catch-up time: a slow host that is still
            // sending replay records must not be cut off.
            if self.link_state.catch_up.deadline.is_some() {
                self.link_state.catch_up.deadline = Some(now + self.wiring.tuning.takeover_timeout);
            }
            // The host replays from the sequence number asked for, so this is
            // only a guard against applying a record twice.
            if record.seq <= self.convo.reducer.last_wire_seq() {
                continue;
            }
            if self.wiring.tuning.cancellation_gate.enabled() {
                cancellation::observe_terminal(
                    &self.convo.reducer,
                    &record,
                    self.wiring.generation.id(),
                    &self.wiring.redactor,
                    !self.link_state.catch_up.caught_up && !self.link_state.catch_up.saw_takeover,
                );
            }
            if let Some(pending) = &mut self.link_state.cancel_pending {
                pending.observe(&record);
            }
            let delta = self.convo.reducer.apply_record(&record);
            if self.link_state.catch_up.caught_up
                && let Some(intent_id) = delta.rejected_steering_intent_id
            {
                self.convo.in_flight_handoff_deltas.remove(&intent_id);
                match self.convo.intent.append_requeued(intent_id) {
                    Ok(requeued) => {
                        self.convo.reducer.apply_intent_record(&requeued);
                    }
                    Err(error) => {
                        self.storage_failed(&error);
                        return;
                    }
                }
            }
            if let Some(intent_id) = delta.sent_intent_id.or(delta.inserted_steering_intent_id)
                && let Some(pending) = self.convo.in_flight_handoff_deltas.remove(&intent_id)
                && let Some(source) = &self.wiring.tuning.handoff_delta_source
            {
                source.mark_delivered(self.wiring.generation.id(), &pending);
            }
            if let Some(usage) = self.convo.reducer.state().usage.as_ref() {
                self.convo.peak_context_tokens = self.convo.peak_context_tokens.max(usage.used);
            }
            if self.link_state.catch_up.caught_up
                && let Some(tool_call_id) = self.convo.reducer.unresolved_legacy_agent_call(record.seq, &delta)
            {
                tracing::warn!(
                    tool_call_id,
                    seq = record.seq,
                    "coordinator agent launch has no native lifecycle; if using an older host, Reset Coordinator negotiates nativeSubagentSessions"
                );
            }
            if let Some(intent_id) = delta.sent_intent_id
                && let Some(watcher) = self.convo.prompt_watchers.get_mut(&intent_id)
                && let Some(tx) = watcher.sent.take()
            {
                let _ = tx.send(Ok(()));
            }
            if let Some(intent_id) = delta.finished_intent_id
                && let Some(mut watcher) = self.convo.prompt_watchers.remove(&intent_id)
            {
                if let Some(tx) = watcher.sent.take() {
                    let _ = tx.send(Ok(()));
                }
                if let Some(tx) = watcher.finished.take() {
                    let _ = tx.send(());
                }
            }
            if let CoordinatorChatConnectionPhase::Failed { reason } = self.convo.reducer.state().phase.clone() {
                self.fail_unsent_watchers(&reason);
            }
            for id in &delta.upserted_item_ids {
                if let Some(item) = self.convo.reducer.items().iter().rev().find(|item| item.id == *id) {
                    self.publish.queue.push_item(item.clone(), now);
                }
            }
            if let Some(message_delta) = delta.message_delta {
                self.publish.queue.push_delta(message_delta, now);
            }
            self.publish_state_if_changed(now);
            self.upkeep.records_since_snapshot += 1;
        }
        self.finish_catch_up().await;
        if self.link_state.catch_up.caught_up && !self.upkeep.frozen_for_upgrade {
            for (id, text) in self.convo.reducer.pending_codex_wakes() {
                match self
                    .convo
                    .intent
                    .append_queued(PromptOrigin::EngineControl, text, Some(id), Vec::new())
                {
                    Ok(record) => {
                        self.convo.reducer.apply_intent_record(&record);
                    }
                    Err(error) => {
                        self.storage_failed(&error);
                        return;
                    }
                }
            }
        }
        if self.wiring.tuning.deny_permissions && self.link_state.catch_up.caught_up {
            for id in self.convo.reducer.pending_permission_request_ids() {
                if let Err(error) = self
                    .write_permission_response_once(&id, PermissionAnswer::Cancelled)
                    .await
                {
                    tracing::warn!(?error, "background permission denial could not reach host");
                    break;
                }
                tracing::info!(request_id = %id, "bg_coordinator_permission_denied");
            }
        }
        self.maybe_snapshot();
        self.dispatch().await;
    }

    fn publish_state_if_changed(&mut self, now: Instant) {
        let state = self.convo.reducer.state();
        // Every record moves `last_seq`; that alone is not a change worth a push.
        let mut comparable = state.clone();
        comparable.last_seq = self.publish.published_state.last_seq;
        if comparable != self.publish.published_state {
            self.publish.queue.push_state(state.clone(), now);
        }
        self.publish.published_state = state.clone();
    }

    /// Once the host has fenced the previous connection and sent the
    /// takeover record, a prompt the intent log says was sent but that never
    /// reached the journal is sent again, under a new request id. Permission
    /// answers written on an earlier connection that never reached the
    /// journal are forgotten so they can be answered again.
    async fn finish_catch_up(&mut self) {
        if self.link_state.catch_up.caught_up || !self.link_state.catch_up.saw_takeover {
            return;
        }
        self.link_state.catch_up.caught_up = true;
        let current_epoch = self.link_state.connection_epoch;
        self.convo
            .answered_permissions
            .retain(|_, write| write.epoch >= current_epoch);
        if let Some(pending) = self.link_state.cancel_pending.take() {
            if self.wiring.tuning.cancellation_gate.enabled() && !pending.may_retry(&self.convo.reducer) {
                pending.target.log(
                    self.wiring.generation.id(),
                    &self.wiring.redactor,
                    pending.requested_after_seq,
                    "cancel_replay_retired",
                    Some(pending.initiator),
                );
            } else if self.write_cancel_on_wire().await.is_err() {
                self.link_state.cancel_pending = Some(pending);
            } else {
                self.trace_lifecycle("cancel_replayed", Some(pending.initiator));
            }
        }
        for prompt in self.convo.reducer.reconcile_unsent_dispatches() {
            self.convo.in_flight_handoff_deltas.remove(&prompt.intent_id);
            match self.convo.intent.append_requeued(prompt.intent_id) {
                Ok(record) => {
                    self.convo.reducer.apply_intent_record(&record);
                }
                Err(error) => {
                    self.storage_failed(&error);
                    return;
                }
            }
        }
        // Run the stale-prompt filter once on initial startup catch-up (after
        // engine restart recovery), never on later in-process host reconnects
        // where live delivery handles already own withdrawal.
        if let Some(filter) = self.wiring.tuning.stale_prompt_filter.take() {
            let stale_ids: Vec<u64> = self
                .convo
                .reducer
                .queue()
                .queued()
                .iter()
                .filter(|prompt| prompt.origin.is_engine() && filter.is_stale(prompt))
                .map(|prompt| prompt.intent_id)
                .collect();
            for intent_id in stale_ids {
                match self
                    .convo
                    .intent
                    .append_withdrawn(intent_id, WithdrawReason::StaleOnRestart)
                {
                    Ok(record) => {
                        self.convo.reducer.apply_intent_record(&record);
                        self.fail_prompt_watcher(
                            intent_id,
                            ChatError::Rejected("engine prompt was withdrawn as stale on restart".to_owned()),
                        );
                    }
                    Err(error) => {
                        self.storage_failed(&error);
                        return;
                    }
                }
            }
        }
        self.set_status(ConnectionStatus::Live);
    }

    /// Sends the next queued prompt when idle, or steers an active Codex turn
    /// when acknowledged input is supported.
    async fn dispatch(&mut self) {
        if self.upkeep.frozen_for_upgrade || !self.convo.pending_cancels.is_empty() {
            return;
        }
        let ready = matches!(self.link_state.link, Link::Up(_))
            && self.link_state.catch_up.caught_up
            && !matches!(
                self.convo.reducer.state().phase,
                CoordinatorChatConnectionPhase::Failed { .. }
            );
        let Some(session_id) = self.convo.reducer.state().session_id.clone() else {
            return;
        };
        if !ready {
            return;
        }
        loop {
            let steering = self
                .wiring
                .tuning
                .steering_gate
                .enabled()
                .then(|| self.convo.reducer.steering_candidate())
                .flatten();
            let turn_id = steering.map(|(_, turn_id)| turn_id.to_owned());
            let next = steering
                .map(|(prompt, _)| prompt)
                .or_else(|| self.convo.reducer.queue().peek_next_dispatchable())
                .cloned();
            let Some(next) = next else {
                return;
            };
            let id = self
                .convo
                .reducer
                .highest_numeric_client_request_id()
                .map_or(1, |highest| highest + 1);
            let generation = self.wiring.generation.clone();
            let images = next.images().to_vec();
            let blocks =
                match tokio::task::spawn_blocking(move || crate::images::content_blocks(&generation, &images)).await {
                    Ok(Ok(blocks)) => blocks,
                    _ => {
                        let record = match self
                            .convo
                            .intent
                            .append_withdrawn(next.intent_id, WithdrawReason::ImageUnavailable)
                        {
                            Ok(record) => record,
                            Err(error) => {
                                self.storage_failed(&error);
                                return;
                            }
                        };
                        let delta = self.convo.reducer.apply_intent_record(&record);
                        for id in delta.upserted_item_ids {
                            if let Some(item) = self.convo.reducer.items().iter().find(|item| item.id == id) {
                                self.publish.queue.push_item(item.clone(), Instant::now());
                            }
                        }
                        self.fail_prompt_watcher(
                            next.intent_id,
                            ChatError::Rejected("stored image is unavailable or invalid".to_owned()),
                        );
                        continue;
                    }
                };
            // Logged as sent before the line is written. A crash in between leaves
            // a prompt the log says was sent and the journal never saw, which
            // recovery sends again; the other order could send a prompt twice.
            let attempt = match &turn_id {
                Some(turn_id) => {
                    self.convo
                        .intent
                        .append_steering(next.intent_id, RequestId::Number(id), turn_id.clone())
                }
                None => self.convo.intent.append_sent(next.intent_id, RequestId::Number(id)),
            };
            let record = match attempt {
                Ok(record) => record,
                Err(error) => {
                    self.storage_failed(&error);
                    return;
                }
            };
            self.convo.reducer.apply_intent_record(&record);
            let mut wire_text = match &next.thread_filter {
                Some(filter) if self.wiring.tuning.thread_filter_gate.enabled() => {
                    format!("{}\n{}", filter.wire_header(), next.text())
                }
                _ => next.text().to_owned(),
            };
            if next.origin == PromptOrigin::Operator
                && !next.text().trim_start().starts_with('/')
                && let Some(source) = &self.wiring.tuning.handoff_delta_source
                && let Some(handoff_delta) = source.prepare(self.wiring.generation.id())
            {
                wire_text = format!("{}\n\n{}", handoff_delta.text.trim_end(), wire_text);
                self.convo
                    .in_flight_handoff_deltas
                    .insert(next.intent_id, handoff_delta);
            }
            let line = match turn_id {
                Some(turn_id) => lines::steering_line(id, &session_id, &turn_id, &wire_text, blocks),
                None => lines::prompt_line(id, &session_id, &wire_text, blocks),
            };
            let _ = self.write(&line).await;
            return;
        }
    }

    async fn write(&mut self, line: &str) -> Result<(), ChatError> {
        let Link::Up(connection) = &mut self.link_state.link else {
            return Err(ChatError::Disconnected);
        };
        if let Err(error) = connection.write_line(line).await {
            self.link_lost(&error);
            return Err(ChatError::Disconnected);
        }
        Ok(())
    }

    // ---- the connection -----------------------------------------------------

    async fn connect(&mut self) {
        let replay_from = self.convo.reducer.last_wire_seq() + 1;
        let write_hook = self.wiring.tuning.write_hook.clone();
        match HostConnection::connect(&self.wiring.endpoint, replay_from, write_hook).await {
            Ok(connection) => {
                let connection = connection.with_write_timeout(self.wiring.tuning.write_timeout);
                tracing::info!(
                    generation = self.wiring.generation.id(),
                    replay_from,
                    "attached to the agent host"
                );
                let cancel_pending = self.link_state.cancel_pending.take();
                let connection_epoch = self.link_state.connection_epoch.saturating_add(1);
                self.link_state = LinkState {
                    link: Link::Up(connection),
                    connection_epoch,
                    catch_up: CatchUp::waiting_for_boundary(Instant::now() + self.wiring.tuning.takeover_timeout),
                    failures: 0,
                    cancel_pending,
                };
                self.set_status(ConnectionStatus::CatchingUp);
            }
            Err(ConnectError::Refused(reason)) => {
                tracing::error!(generation = self.wiring.generation.id(), %reason, "refusing the agent host socket");
                self.set_status(ConnectionStatus::Stopped { reason });
            }
            Err(ConnectError::Io(error)) => self.connect_failed(error.to_string()),
        }
    }

    fn connect_failed(&mut self, reason: String) {
        self.go_down(&reason);
    }

    fn link_lost(&mut self, error: &LinkError) {
        self.trace_lifecycle("host_link_lost", None);
        tracing::warn!(generation = self.wiring.generation.id(), %error, "lost the agent host");
        self.go_down(&error.to_string());
    }

    fn takeover_timed_out(&mut self) {
        if self.link_state.catch_up.saw_takeover {
            self.link_state.catch_up.deadline = None;
            return;
        }
        let reason = format!(
            "the agent host did not confirm takeover within {:?}; it may be an older version that does not support takeover fencing",
            self.wiring.tuning.takeover_timeout,
        );
        tracing::error!(generation = self.wiring.generation.id(), %reason, "stopping the chat service");
        self.set_status(ConnectionStatus::Stopped { reason });
    }

    fn protocol_failed(&mut self, reason: &str) {
        let reason = self.wiring.redactor.redact_str(&format!(
            "the agent host sent a line that is not a journal record: {reason}"
        ));
        tracing::error!(generation = self.wiring.generation.id(), %reason, "stopping the chat service");
        self.set_status(ConnectionStatus::Stopped { reason });
    }

    fn go_down(&mut self, reason: &str) {
        let failures = self.link_state.failures;
        let cancel_pending = self.link_state.cancel_pending.take();
        // Capped doubling from the engine's shared backoff, with the usual
        // jitter. Not a measured limit: only a way not to spin on a host that
        // is not there.
        let delay = boss_backoff::equal_jitter(boss_backoff::exponential_delay(
            self.wiring.tuning.reconnect_initial_delay,
            self.wiring.tuning.reconnect_max_delay,
            failures,
        ));
        let connection_epoch = self.link_state.connection_epoch;
        self.link_state = LinkState {
            link: Link::Down {
                retry_at: Instant::now() + delay,
            },
            connection_epoch,
            catch_up: CatchUp::idle(),
            failures: failures.saturating_add(1),
            cancel_pending,
        };
        self.set_status(ConnectionStatus::Reconnecting {
            reason: self.wiring.redactor.redact_str(reason),
        });
    }

    fn set_status(&mut self, status: ConnectionStatus) {
        let stopped_reason = match &status {
            ConnectionStatus::Stopped { reason } => Some(reason.clone()),
            _ => None,
        };
        let modified = self.publish.status.send_if_modified(|current| {
            // Stopped is final.
            if matches!(current, ConnectionStatus::Stopped { .. }) || *current == status {
                return false;
            }
            *current = status;
            true
        });
        if modified && let Some(reason) = stopped_reason {
            self.fail_unsent_watchers(&reason);
        }
    }

    // ---- publishing and persistence -----------------------------------------

    fn flush_if_due(&mut self) {
        if self.publish.queue.due().is_some_and(|due| due <= Instant::now()) {
            self.flush();
        }
    }

    fn flush(&mut self) {
        let suppress = self
            .wiring
            .tuning
            .codex_launch_mode_gate
            .suppress(self.convo.reducer.state().agent_name.as_deref());
        for mut update in self.publish.queue.take() {
            match &mut update {
                CoordinatorChatTopicUpdate::Item { item } if suppress => {
                    if let CoordinatorChatItemKind::Agent(agent) = &mut item.kind {
                        agent.launch_mode = boss_protocol::CoordinatorChatAgentLaunchMode::Unknown;
                    }
                }
                CoordinatorChatTopicUpdate::State { state } if suppress => {
                    state.supports_native_subagent_launch_mode = false;
                }
                _ => {}
            }
            // Nobody subscribed is not an error: the app fetches when it attaches.
            let _ = self.publish.pushes.send(ChatPush {
                generation: self.wiring.generation.id().to_owned(),
                update,
            });
        }
    }

    fn maybe_snapshot(&mut self) {
        if self
            .upkeep
            .snapshot_task
            .as_ref()
            .is_some_and(|task| !task.is_finished())
        {
            return;
        }
        self.upkeep.snapshot_task = None;
        if self.upkeep.records_since_snapshot < self.wiring.tuning.snapshot_interval_records {
            return;
        }
        self.upkeep.records_since_snapshot = 0;
        let snapshot = self.convo.reducer.snapshot();
        let path = self.wiring.generation.snapshot_path();
        self.upkeep.snapshot_task = Some(tokio::task::spawn_blocking(move || {
            if let Err(error) = save_snapshot(&path, &snapshot) {
                tracing::warn!(%error, "could not write a reducer snapshot");
            }
        }));
    }

    /// Records the failure of a write to the intent log. A log that cannot be
    /// written means a message could be accepted and then lost, so the
    /// service stops accepting rather than carry on.
    fn storage_failed(&mut self, error: &std::io::Error) -> ChatError {
        let reason = self
            .wiring
            .redactor
            .redact_str(&format!("the intent log could not be written: {error}"));
        tracing::error!(generation = self.wiring.generation.id(), %reason, "stopping the chat service");
        self.set_status(ConnectionStatus::Stopped { reason: reason.clone() });
        ChatError::Storage(reason)
    }

    /// Publishes what is waiting and writes a last snapshot.
    async fn finish(&mut self) {
        for pending in self.convo.pending_cancels.drain(..) {
            let _ = pending.reply.send(Err(ChatError::Disconnected));
        }
        self.flush();
        // A clean shutdown must not close a socket carrying a takeover
        // handshake that the host has not yet acknowledged: the host may read
        // that buffered handshake after shutdown returns and displace a later
        // client. Wait for the host's takeover boundary (or the first frame,
        // EOF, or timeout) first. A frame already seen on this connection
        // proves the host registered the handshake, so no wait is needed.
        let generation = self.wiring.generation.id();
        if self.wiring.tuning.shutdown_takeover_drain_gate.enabled()
            && self.upkeep.shutdown_reply.is_some()
            && !self.link_state.catch_up.saw_frame
            && !self.link_state.catch_up.saw_takeover
            && let (Link::Up(connection), Some(deadline)) =
                (&mut self.link_state.link, self.link_state.catch_up.deadline)
        {
            let bound = deadline
                .saturating_duration_since(Instant::now())
                .min(self.wiring.tuning.takeover_timeout);
            if !bound.is_zero() {
                if let Some(hook) = &self.wiring.tuning.takeover_drain_hook {
                    hook.fire();
                }
                drain_unacknowledged_takeover(connection, bound, generation).await;
            }
            self.link_state.link = Link::Down {
                retry_at: Instant::now(),
            };
        }
        // An earlier snapshot still being written must not land after this one.
        if let Some(task) = self.upkeep.snapshot_task.take() {
            let _ = task.await;
        }
        let snapshot = self.convo.reducer.snapshot();
        let path = self.wiring.generation.snapshot_path();
        match tokio::task::spawn_blocking(move || save_snapshot(&path, &snapshot)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "could not write the final reducer snapshot"),
            Err(error) => tracing::warn!(%error, "the final reducer snapshot task failed"),
        }
        // Closing the connection and the command channel is the drop of `self`.
    }
}

async fn drain_unacknowledged_takeover(
    connection: &mut HostConnection,
    timeout: std::time::Duration,
    generation: &str,
) {
    if timeout.is_zero() {
        return;
    }
    // One successful read proves the host has registered this connection's
    // handshake, whether the frame is the boundary or the start of replay, so
    // there is nothing left to wait for.
    if tokio::time::timeout(timeout, connection.read_frames()).await.is_err() {
        tracing::warn!(
            generation,
            ?timeout,
            "timed out waiting for the agent host's takeover boundary during shutdown; no frame arrived"
        );
    }
}

async fn read_link(link: &mut Link) -> Result<Vec<HostFrame>, LinkError> {
    match link {
        Link::Up(connection) => connection.read_frames().await,
        Link::Down { .. } => pending().await,
    }
}

/// Resolves at `deadline`, or never.
async fn until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep_until(TokioInstant::from_std(deadline)).await,
        None => pending::<()>().await,
    }
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
}
