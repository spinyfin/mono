//! App-only coordinator-chat RPC and `coordinator.chat` topic forwarding.
//!
//! The conversation operations are served by the live [`ChatService`] in
//! `boss_engine_coordinator_chat`; this module owns the `ServerState` slot
//! holding that service, forwards its [`ChatPush`] events and fatal status
//! transitions onto [`TOPIC_COORDINATOR_CHAT`], records startup/runtime failure
//! reasons, and maps service answers onto the app protocol.
//!
//! The session check below is the authoritative app-only gate. The request
//! contract only excludes worker and progression tiers (as for
//! `RecreateCoordinator`), and it applies only when worker RPC tiering is on,
//! so this check must not rely on it.

use super::*;
use boss_engine_coordinator_chat::{ChatBackend, ChatError, ChatService, ConnectionStatus};
use boss_engine_runtime::coordinator_tmux::chat_backend::{ChatLaunchContext, ChatReplacementCause};
use boss_protocol::{
    CoordinatorBackend, CoordinatorChatAuthState, CoordinatorChatConnectionPhase, CoordinatorChatConnectionState,
    CoordinatorChatOutcome, CoordinatorChatTopicUpdate, TOPIC_COORDINATOR_CHAT, TopicEventPayload,
};

/// Answer while there is no chat service and no recorded startup/runtime error.
const NOT_RUNNING: &str = "the chat backend is not running";

/// Live state for the engine's coordinator chat backend, kept inside
/// [`ServerState`].
#[derive(Default, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorChatSlot {
    /// Active RPC backend (`Arc<ChatService>` in production, or a test double).
    pub backend: Option<Arc<dyn ChatBackend>>,
    /// Concrete `ChatService` handle when owned by the coordinator lifecycle.
    pub live_service: Option<ChatService>,
    /// Background task forwarding `ChatService::subscribe()` and stop events
    /// onto `TOPIC_COORDINATOR_CHAT`.
    pub forwarder: Option<tokio::task::JoinHandle<()>>,
    pub history_worker: Option<tokio::task::JoinHandle<()>>,
    /// Latest startup, preflight, ACP initialization, login, or runtime failure
    /// reason. Surfaced on `BackendNotRunning { reason }` while no service is
    /// running and cleared when a healthy service is installed or switched back
    /// to the terminal backend.
    pub failure_reason: Option<String>,
    /// Test-only overrides merged into `coordinator_chat_launch_context`.
    #[cfg(any(test, feature = "test-support"))]
    pub test_launch_overrides: Option<ChatLaunchContext>,
    /// Product selected in the app at `CoordinatorChatOperation::Send` time,
    /// keyed by `client_message_id`, for live history attribution.
    #[builder(skip)]
    pub(crate) send_products: super::coordinator_history::SendAttributionTracker,
    /// Test-only transcript source overrides for startup history import tests.
    #[cfg(any(test, feature = "test-support"))]
    pub test_history_import_override: Option<super::coordinator_history::HistoryImportSourceOverrides>,
}

struct AppChatReplacementObserver(std::sync::Weak<ServerState>);

#[async_trait::async_trait]
impl boss_engine_runtime::coordinator_tmux::chat_backend::ChatReplacementObserver for AppChatReplacementObserver {
    async fn replacing(&self, cause: ChatReplacementCause) {
        if let Some(state) = self.0.upgrade() {
            match cause.published_failure() {
                Some((reason, auth_state)) => {
                    state.record_coordinator_chat_failure(reason, auth_state).await;
                }
                None => {
                    state.abort_coordinator_chat_replacement_without_failure().await;
                }
            }
        }
    }
}

impl ServerState {
    async fn drain_history_worker(&self) {
        let worker = self
            .coordinator
            .chat
            .lock()
            .expect("coordinator_chat lock")
            .history_worker
            .take();
        if let Some(worker) = worker {
            let _ = worker.await;
        }
    }

    /// The running coordinator chat service, if there is one.
    pub(super) fn coordinator_chat(&self) -> Option<Arc<dyn ChatBackend>> {
        self.coordinator
            .chat
            .lock()
            .expect("coordinator_chat lock")
            .backend
            .clone()
    }

    /// The generation store root for the interactive coordinator chat backend.
    pub(super) fn coordinator_chat_store_root(&self) -> Option<PathBuf> {
        #[cfg(any(test, feature = "test-support"))]
        {
            if let Some(root) = self
                .coordinator
                .chat
                .lock()
                .expect("coordinator_chat lock")
                .test_launch_overrides
                .as_ref()
                .and_then(|overrides| overrides.generation_store_root_override.clone())
            {
                return Some(root);
            }
        }
        boss_engine_runtime::coordinator_tmux::chat_backend::chat_generation_store_root(&self.tmux.socket_path).ok()
    }

    /// The currently attached live [`ChatService`], if the coordinator runs on
    /// the chat backend.
    pub(super) fn live_coordinator_chat_service(&self) -> Option<ChatService> {
        self.coordinator
            .chat
            .lock()
            .expect("coordinator_chat lock")
            .live_service
            .clone()
    }

    /// Makes `backend` the chat service the `CoordinatorChat` RPC talks to.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn set_coordinator_chat(&self, backend: Option<Arc<dyn ChatBackend>>) {
        let mut slot = self.coordinator.chat.lock().expect("coordinator_chat lock");
        slot.backend = backend;
        slot.live_service = None;
        slot.failure_reason = None;
        if let Some(handle) = slot.forwarder.take() {
            handle.abort();
        }
    }

    /// Installs a live [`ChatService`] directly for reset/handoff tests without
    /// spawning the topic forwarder.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn set_live_coordinator_chat_service(&self, service: Option<ChatService>) {
        let mut slot = self.coordinator.chat.lock().expect("coordinator_chat lock");
        slot.backend = service
            .as_ref()
            .map(|svc| Arc::new(svc.clone()) as Arc<dyn ChatBackend>);
        slot.live_service = service;
        slot.failure_reason = None;
    }

    /// Overrides chat launch settings (preflight, host socket, generation store)
    /// for in-process chat lifecycle tests.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn set_test_chat_launch_overrides(&self, overrides: Option<ChatLaunchContext>) {
        self.coordinator
            .chat
            .lock()
            .expect("coordinator_chat lock")
            .test_launch_overrides = overrides;
    }

    /// Backend selected for the next freshly created coordinator session.
    pub(super) fn coordinator_desired_backend(&self) -> CoordinatorBackend {
        if self
            .feature_flags
            .is_enabled(boss_feature_flags::COORDINATOR_NATIVE_CHAT_FLAG)
        {
            CoordinatorBackend::Chat
        } else {
            CoordinatorBackend::Terminal
        }
    }

    /// Build the [`ChatLaunchContext`] for the current coordinator lifecycle
    /// pass (adapter command from config + any currently attached live service).
    pub(super) fn coordinator_chat_launch_context(
        self: &Arc<Self>,
        _lifecycle_guard: &tokio::sync::MutexGuard<'_, ()>,
    ) -> ChatLaunchContext {
        let (live_service, test_overrides) = {
            let slot = self.coordinator.chat.lock().expect("coordinator_chat lock");
            #[cfg(any(test, feature = "test-support"))]
            let overrides = slot.test_launch_overrides.clone();
            #[cfg(not(any(test, feature = "test-support")))]
            let overrides: Option<ChatLaunchContext> = None;
            (slot.live_service.clone(), overrides)
        };
        let pending_auth = self.coordinator.authorization_delivery_pending.clone();
        let is_authorization_pending: boss_engine_runtime::coordinator_tmux::chat_delivery::AuthorizationPendingChecker =
            Arc::new(move |id, spawn_token| {
                super::coordinator_handoff::is_authorization_pending_for(&pending_auth, id, spawn_token)
            });
        let mut ctx = ChatLaunchContext::builder()
            .driver(self.effective_coordinator_driver())
            .codex_enabled(
                self.feature_flags
                    .is_enabled(boss_feature_flags::COORDINATOR_CODEX_FLAG),
            )
            .codex_inline_handoff_write(
                self.feature_flags
                    .is_enabled(boss_feature_flags::CODEX_COORDINATOR_INLINE_HANDOFF_WRITE_FLAG),
            )
            .codex_routine_access(
                self.feature_flags
                    .is_enabled(boss_feature_flags::COORDINATOR_CODEX_ROUTINE_ACCESS_FLAG),
            )
            .maybe_adapter_cmd(self.coordinator.acp_adapter_cmd.clone())
            .maybe_live_service(live_service)
            .history_import_barrier(self.coordinator.history_import_lock.clone())
            .replacement_observer(Arc::new(AppChatReplacementObserver(Arc::downgrade(self))))
            .is_authorization_pending(is_authorization_pending)
            .build();
        if let Some(overrides) = test_overrides {
            if overrides.driver != boss_work_db::CoordinatorDriver::Claude {
                ctx.driver = overrides.driver;
            }
            ctx.codex_runtime = overrides.codex_runtime;
            ctx.adapter_cmd = overrides.adapter_cmd.or(ctx.adapter_cmd);
            ctx.host_socket_path_override = overrides.host_socket_path_override;
            ctx.generation_store_root_override = overrides.generation_store_root_override;
            ctx.preflight_override = overrides.preflight_override;
            ctx.service_tuning = overrides.service_tuning;
            ctx.setup_timeout = overrides.setup_timeout;
            ctx.service_live_timeout = overrides.service_live_timeout;
        }
        let flags = self.feature_flags.clone();
        ctx.service_tuning.withdrawal_gate = boss_engine_coordinator_chat::turns::RuntimeGate::new(move || {
            flags.is_enabled(boss_feature_flags::COORDINATOR_MESSAGE_WITHDRAWAL_FLAG)
        });
        let flags = self.feature_flags.clone();
        ctx.service_tuning.steering_gate = boss_engine_coordinator_chat::turns::RuntimeGate::new(move || {
            flags.is_enabled(boss_feature_flags::COORDINATOR_CODEX_STEERING_FLAG)
        });
        let flags = self.feature_flags.clone();
        ctx.service_tuning.cancellation_gate = boss_engine_coordinator_chat::turns::RuntimeGate::new(move || {
            flags.is_enabled(boss_feature_flags::COORDINATOR_TURN_CANCELLATION_FLAG)
        });
        let flags = self.feature_flags.clone();
        ctx.service_tuning.thread_filter_gate = boss_engine_coordinator_chat::ThreadFilterGate::new(move || {
            flags.is_enabled(boss_feature_flags::COORDINATOR_THREADS_FLAG)
                && flags.is_enabled(boss_feature_flags::COORDINATOR_PERSISTENT_HISTORY_FLAG)
        });
        let flags = self.feature_flags.clone();
        ctx.service_tuning.codex_launch_mode_gate = boss_engine_coordinator_chat::CodexLaunchModeGate::new(move || {
            flags.is_enabled(boss_feature_flags::CODEX_CHILD_LAUNCH_MODE_FLAG)
        });
        ctx
    }

    /// Latest recorded chat backend failure reason, if any.
    pub(super) fn coordinator_chat_failure_reason(&self) -> Option<String> {
        self.coordinator
            .chat
            .lock()
            .expect("coordinator_chat lock")
            .failure_reason
            .clone()
    }

    /// Install a newly started or adopted [`ChatService`], wiring its live push
    /// stream and status watcher onto [`TOPIC_COORDINATOR_CHAT`].
    pub(super) async fn install_coordinator_chat_service(
        self: &Arc<Self>,
        service: ChatService,
        _lifecycle_guard: &tokio::sync::MutexGuard<'_, ()>,
    ) {
        let generation_id = service.generation_id().to_owned();
        let (previous_service, previous_forwarder) = {
            let mut slot = self.coordinator.chat.lock().expect("coordinator_chat lock");
            let same_generation = slot
                .live_service
                .as_ref()
                .is_some_and(|existing| existing.generation_id() == generation_id);
            if same_generation && slot.forwarder.as_ref().is_some_and(|handle| !handle.is_finished()) {
                slot.failure_reason = None;
                return;
            }
            let prev_service = slot
                .live_service
                .take()
                .filter(|existing| existing.generation_id() != generation_id);
            let prev_forwarder = slot.forwarder.take();
            slot.backend = Some(Arc::new(service.clone()));
            slot.live_service = Some(service.clone());
            slot.failure_reason = None;
            (prev_service, prev_forwarder)
        };
        if let Some(handle) = previous_forwarder {
            handle.abort();
            let _ = handle.await;
        }
        self.drain_history_worker().await;
        if let Some(prev) = previous_service {
            super::coordinator_history::mark_generation_ended_now(self, prev.generation_id().to_owned());
            prev.shutdown().await;
        }

        let (history_archiver, worker) =
            super::coordinator_history::LiveHistoryArchiver::new(self.clone(), &generation_id);
        self.coordinator
            .chat
            .lock()
            .expect("coordinator_chat lock")
            .history_worker = Some(worker);
        let state = Arc::clone(self);
        let forward_service = service.clone();
        let pushes = service.subscribe();
        let handle = boss_task_scope::spawn(async move {
            forward_chat_service_events(state, forward_service, pushes, history_archiver).await;
        });
        let mut slot = self.coordinator.chat.lock().expect("coordinator_chat lock");
        if slot
            .live_service
            .as_ref()
            .is_some_and(|current| current.generation_id() == generation_id)
        {
            slot.forwarder = Some(handle);
        } else {
            handle.abort();
        }
    }

    /// Abort the topic forwarder and clear the slot without publishing Failed.
    /// Used on operator-confirmed replacement so a reset does not surface as a
    /// chat failure. The recreate path still shuts down the live service.
    pub(super) async fn abort_coordinator_chat_replacement_without_failure(&self) {
        let (previous_service, previous_forwarder) = {
            let mut slot = self.coordinator.chat.lock().expect("coordinator_chat lock");
            slot.backend = None;
            slot.failure_reason = None;
            (slot.live_service.take(), slot.forwarder.take())
        };
        if let Some(handle) = previous_forwarder {
            handle.abort();
            let _ = handle.await;
        }
        self.drain_history_worker().await;
        if let Some(service) = previous_service {
            super::coordinator_history::mark_generation_ended_now(self, service.generation_id().to_owned());
        }
    }

    /// Remove any active chat service and clear its failure state (used when
    /// running on or switching back to the terminal backend).
    pub(super) async fn clear_coordinator_chat_service(&self) {
        let (previous_service, previous_forwarder) = {
            let mut slot = self.coordinator.chat.lock().expect("coordinator_chat lock");
            slot.backend = None;
            slot.failure_reason = None;
            (slot.live_service.take(), slot.forwarder.take())
        };
        if let Some(handle) = previous_forwarder {
            handle.abort();
            let _ = handle.await;
        }
        self.drain_history_worker().await;
        if let Some(prev) = previous_service {
            super::coordinator_history::mark_generation_ended_now(self, prev.generation_id().to_owned());
            prev.shutdown().await;
        }
    }

    /// Record a chat backend failure (preflight, ACP `initialize` /
    /// `session/new`, `login_required`, or runtime failure) and publish a
    /// [`CoordinatorChatConnectionPhase::Failed`] state update on
    /// [`TOPIC_COORDINATOR_CHAT`].
    pub(super) async fn record_coordinator_chat_failure(&self, reason: String, auth_state: CoordinatorChatAuthState) {
        let (generation, previous_service, previous_forwarder) = {
            let mut slot = self.coordinator.chat.lock().expect("coordinator_chat lock");
            let generation = slot
                .live_service
                .as_ref()
                .map(|s| s.generation_id().to_owned())
                .unwrap_or_default();
            slot.backend = None;
            slot.failure_reason = Some(reason.clone());
            (generation, slot.live_service.take(), slot.forwarder.take())
        };
        if let Some(handle) = previous_forwarder {
            handle.abort();
            let _ = handle.await;
        }
        self.drain_history_worker().await;
        if let Some(prev) = previous_service {
            super::coordinator_history::mark_generation_ended_now(self, prev.generation_id().to_owned());
            prev.shutdown().await;
        }
        self.publish_coordinator_chat_payload(TopicEventPayload::CoordinatorChat {
            generation,
            update: CoordinatorChatTopicUpdate::State {
                state: failed_connection_state(reason, auth_state),
            },
        })
        .await;
    }

    /// Flush the active [`ChatService`]'s final reducer snapshot on graceful
    /// engine shutdown while leaving the tmux pane and `boss-agent-host`
    /// running for the next engine to adopt.
    pub(super) async fn shutdown_coordinator_chat(&self) {
        let (service, forwarder) = {
            let mut slot = self.coordinator.chat.lock().expect("coordinator_chat lock");
            slot.backend = None;
            (slot.live_service.take(), slot.forwarder.take())
        };
        if let Some(handle) = forwarder {
            handle.abort();
            let _ = handle.await;
        }
        self.drain_history_worker().await;
        if let Some(service) = service {
            service.shutdown().await;
        }
    }

    pub(super) async fn publish_coordinator_chat_payload(&self, payload: TopicEventPayload) {
        let event = FrontendEvent::TopicEvent {
            topic: TOPIC_COORDINATOR_CHAT.to_owned(),
            revision: self.current_work_revision(),
            origin_session_id: String::new(),
            origin_request_id: None,
            event: payload,
        };
        self.topic_broker
            .publish(TOPIC_COORDINATOR_CHAT, FrontendEventEnvelope::push(event))
            .await;
    }
}

pub(super) async fn forward_chat_service_events(
    server_state: Arc<ServerState>,
    service: ChatService,
    mut pushes: tokio::sync::broadcast::Receiver<boss_engine_coordinator_chat::ChatPush>,
    mut history_archiver: super::coordinator_history::LiveHistoryArchiver,
) {
    let generation_id = service.generation_id().to_owned();
    let mut status_rx = service.status();

    // Publish the current connection state once so any already-subscribed app
    // sees the newly attached generation without waiting for the next record,
    // and seed perpetual history with any recovered items from this generation.
    if let Ok(snapshot) = service.fetch(0).await {
        history_archiver.provider_session_id(snapshot.state.session_id.clone());
        server_state
            .publish_coordinator_chat_payload(TopicEventPayload::CoordinatorChat {
                generation: generation_id.clone(),
                update: CoordinatorChatTopicUpdate::State { state: snapshot.state },
            })
            .await;
        record_thread_bindings(&server_state, &service, &mut history_archiver).await;
        history_archiver.replace_items(snapshot.items);
    }

    // Set while pushed items are waiting for a fresh attribution snapshot.
    let mut attribution_stale = false;
    let mut last_phase = None;
    loop {
        tokio::select! {
            received = pushes.recv() => {
                match received {
                    Ok(push) => {
                        if let CoordinatorChatTopicUpdate::State { state } = &push.update {
                            history_archiver.provider_session_id(state.session_id.clone());
                            if last_phase.as_ref() != Some(&state.phase) {
                                last_phase = Some(state.phase.clone());
                                attribution_stale |= super::coordinator_threads::enabled(&server_state);
                            }
                        }
                        let archived_item = match &push.update {
                            CoordinatorChatTopicUpdate::Item { item } => Some(item.clone()),
                            _ => None,
                        };
                        server_state.publish_coordinator_chat_payload(push.into()).await;
                        if let Some(item) = archived_item {
                            // Learn a new prompt's binding before it can be archived.
                            if matches!(&item.kind, boss_protocol::CoordinatorChatItemKind::Message(message)
                                if message.role == boss_protocol::CoordinatorChatMessageRole::Operator)
                            {
                                record_prompt_bindings(&service, &mut history_archiver).await;
                            }
                            attribution_stale |=
                                super::coordinator_threads::enabled(&server_state) && is_attribution_boundary(&item);
                            history_archiver.upsert_item(item);
                        }
                        // One snapshot per burst, not per pushed item.
                        if attribution_stale && pushes.is_empty() {
                            record_thread_bindings(&server_state, &service, &mut history_archiver).await;
                            attribution_stale = false;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                        tracing::warn!(
                            generation = %generation_id,
                            missed,
                            "coordinator chat topic forwarder lagged behind service pushes; app will recover via fetch"
                        );
                        if let Ok(snapshot) = service.fetch(0).await {
                            history_archiver.provider_session_id(snapshot.state.session_id);
                            record_thread_bindings(&server_state, &service, &mut history_archiver).await;
                            history_archiver.replace_items(snapshot.items);
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            changed = status_rx.changed() => {
                match changed {
                    Ok(()) => {
                        let status = status_rx.borrow().clone();
                        if let ConnectionStatus::Stopped { reason } = status {
                            let still_current = {
                                let mut slot = server_state.coordinator.chat.lock().expect("coordinator_chat lock");
                                let current = slot
                                    .live_service
                                    .as_ref()
                                    .is_some_and(|svc| svc.generation_id() == generation_id);
                                if current {
                                    slot.failure_reason = Some(reason.clone());
                                }
                                current
                            };
                            if still_current {
                                server_state
                                    .publish_coordinator_chat_payload(TopicEventPayload::CoordinatorChat {
                                        generation: generation_id.clone(),
                                        update: CoordinatorChatTopicUpdate::State {
                                            state: failed_connection_state(reason, CoordinatorChatAuthState::Unknown),
                                        },
                                    })
                                    .await;
                            }
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    }

    drop(history_archiver);
    super::coordinator_history::mark_generation_ended_now(&server_state, generation_id);
}

/// Whether `item` starts or ends a turn, a tool call or an agent. Streamed reply
/// and thought text changes no attribution, so it does not pay for a snapshot.
fn is_attribution_boundary(item: &boss_protocol::CoordinatorChatItem) -> bool {
    use boss_protocol::{CoordinatorChatItemKind as Kind, CoordinatorChatMessageRole as Role};
    match &item.kind {
        Kind::Message(message) => message.role != Role::Coordinator,
        Kind::ToolCall(_) | Kind::Agent(_) | Kind::TurnBoundary(_) | Kind::Notice(_) => true,
        _ => false,
    }
}

/// The full attribution projection when coordinator threads are on, otherwise
/// only the prompt bindings.
async fn record_thread_bindings(
    server_state: &ServerState,
    service: &ChatService,
    archiver: &mut super::coordinator_history::LiveHistoryArchiver,
) {
    if !super::coordinator_threads::enabled(server_state) {
        return record_prompt_bindings(service, archiver).await;
    }
    archiver.completion_gate(
        server_state
            .feature_flags
            .is_enabled(boss_feature_flags::COORDINATOR_THREAD_COMPLETION_FLAG),
    );
    match service.attribution_snapshot().await {
        Ok(snapshot) => archiver.attribution(*snapshot),
        Err(err) => tracing::warn!(?err, "could not read coordinator thread attribution"),
    }
}

async fn record_prompt_bindings(service: &ChatService, archiver: &mut super::coordinator_history::LiveHistoryArchiver) {
    match service.thread_bindings().await {
        Ok(bindings) => archiver.thread_bindings(bindings.by_prompt_item),
        Err(err) => tracing::warn!(?err, "could not read coordinator thread bindings"),
    }
}

fn failed_connection_state(reason: String, auth_state: CoordinatorChatAuthState) -> CoordinatorChatConnectionState {
    CoordinatorChatConnectionState::builder()
        .phase(CoordinatorChatConnectionPhase::Failed { reason })
        .auth_state(auth_state)
        .build()
}

/// True when `session_id` is the registered app session. False when no app
/// session is registered.
pub(super) async fn is_app_session(server_state: &ServerState, session_id: &str) -> bool {
    server_state
        .app_session
        .lock()
        .await
        .as_ref()
        .is_some_and(|handle| handle.session_id == session_id)
}

pub(super) async fn handle_coordinator_chat(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        session_id,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::CoordinatorChat { mut operation } = req else {
        unreachable!()
    };
    if !is_app_session(&server_state, &session_id).await {
        send_response(
            &sink,
            &request_id,
            FrontendEvent::Error {
                message: "coordinator_chat: only the app session may use coordinator chat".to_owned(),
            },
        );
        return;
    }
    if let boss_protocol::CoordinatorChatOperation::FetchHistory {
        before_cursor,
        product_id,
        thread_id,
        limit,
    } = operation
    {
        let event = super::coordinator_history::handle_fetch_history(
            &server_state,
            work_db,
            before_cursor,
            product_id,
            thread_id,
            limit,
        )
        .await;
        send_response(&sink, &request_id, event);
        return;
    }
    if let Some(event) = super::coordinator_threads::handle(&server_state, &operation).await {
        send_response(&sink, &request_id, event);
        return;
    }
    if let boss_protocol::CoordinatorChatOperation::Send {
        ref client_message_id, ..
    } = operation
    {
        super::coordinator_history::capture_send_selected_product(&server_state, client_message_id).await;
    }
    let event = match server_state.coordinator_chat() {
        None => not_running(
            server_state
                .coordinator_chat_failure_reason()
                .unwrap_or_else(|| NOT_RUNNING.to_owned()),
        ),
        Some(backend) => {
            let filter = match super::coordinator_threads::prepare_send(&server_state, &mut operation).await {
                Ok(filter) => filter,
                Err(err) => {
                    send_response(&sink, &request_id, super::coordinator_threads::error(err));
                    return;
                }
            };
            let thread_id = filter.as_ref().map(|filter| filter.thread_id.clone());
            let newly_accepted = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let callback = super::coordinator_threads::acceptance_callback(newly_accepted.clone());
            let result = backend.handle_with_acceptance(operation, filter, callback).await;
            if let Err(err) = super::coordinator_threads::finish_send(
                &server_state,
                thread_id,
                newly_accepted.load(std::sync::atomic::Ordering::Acquire),
            )
            .await
            {
                tracing::warn!(?err, "active-filter thread reopen failed");
            }
            match result {
                Ok(CoordinatorChatOutcome::Fetch(fetch)) => {
                    match super::coordinator_threads::hydrate(&server_state, fetch).await {
                        Ok(fetch) => FrontendEvent::CoordinatorChatResult {
                            outcome: CoordinatorChatOutcome::Fetch(fetch),
                        },
                        Err(err) => super::coordinator_threads::error(err),
                    }
                }
                Ok(outcome) => FrontendEvent::CoordinatorChatResult { outcome },
                Err(ChatError::NotRunning(reason)) => not_running(reason),
                // The intent log could not be written; the service has stopped.
                Err(ChatError::Storage(reason)) => not_running(reason),
                // A request that could not be honoured: the app shows it inline.
                Err(error) => FrontendEvent::Error {
                    message: format!("coordinator_chat: {error}"),
                },
            }
        }
    };
    send_response(&sink, &request_id, event);
}

fn not_running(reason: String) -> FrontendEvent {
    FrontendEvent::CoordinatorChatResult {
        outcome: CoordinatorChatOutcome::BackendNotRunning { reason },
    }
}

#[cfg(test)]
mod failure_publication_tests {
    use super::super::subscriptions::handle_subscribe;
    use super::super::tests::{make_session_sink, test_server_state};
    use super::*;
    use boss_protocol::CoordinatorChatOperation;
    use std::time::Duration;

    #[tokio::test]
    async fn concurrent_attach_and_supervisor_share_one_installed_generation() {
        use boss_engine_coordinator_chat::{
            CredentialRedactor, GenerationStore, HostEndpoint, ServiceConfig, ServiceTuning,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (state, dir) = test_server_state();
        let generation = GenerationStore::new(dir.path().join("chat")).create().unwrap();
        let starts = Arc::new(AtomicUsize::new(0));
        let (snapshot_taken, snapshot_received) = tokio::sync::oneshot::channel();
        let (finish_start, finish_received) = tokio::sync::oneshot::channel();
        let attach = {
            let state = state.clone();
            let starts = starts.clone();
            let generation = generation.clone();
            tokio::spawn(async move {
                let guard = state.coordinator.tmux_lock.lock().await;
                assert!(state.coordinator_chat_launch_context(&guard).live_service.is_none());
                snapshot_taken.send(()).unwrap();
                finish_received.await.unwrap();
                starts.fetch_add(1, Ordering::SeqCst);
                let service = ChatService::start(ServiceConfig {
                    endpoint: HostEndpoint {
                        socket_path: generation.dir().join("absent.sock"),
                        peer_pid: std::process::id() as i32,
                    },
                    generation,
                    redactor: CredentialRedactor::none(),
                    tuning: ServiceTuning::default(),
                })
                .await
                .unwrap();
                state.install_coordinator_chat_service(service, &guard).await;
            })
        };
        snapshot_received.await.unwrap();
        // The supervisor is deterministically queued while attach owns a
        // snapshot with no service; it cannot take that same stale snapshot.
        assert!(state.coordinator.tmux_lock.try_lock().is_err());
        let supervisor = {
            let state = state.clone();
            let expected = generation.id().to_owned();
            tokio::spawn(async move {
                let guard = state.coordinator.tmux_lock.lock().await;
                let context = state.coordinator_chat_launch_context(&guard);
                assert_eq!(context.live_service.unwrap().generation_id(), expected);
            })
        };
        finish_start.send(()).unwrap();
        attach.await.unwrap();
        supervisor.await.unwrap();
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        let guard = state.coordinator.tmux_lock.lock().await;
        let context = state.coordinator_chat_launch_context(&guard);
        context
            .replacement_observer
            .unwrap()
            .replacing(ChatReplacementCause::Unhealthy {
                reason: "Claude child exited unexpectedly".to_owned(),
                auth_state: CoordinatorChatAuthState::Unknown,
            })
            .await;
        tokio::task::yield_now().await;
        assert_eq!(
            state.coordinator_chat_failure_reason().as_deref(),
            Some("Claude child exited unexpectedly")
        );
        assert!(state.coordinator_chat_launch_context(&guard).live_service.is_none());
        state.clear_coordinator_chat_service().await;
    }

    fn dispatch(state: &Arc<ServerState>, sink: &Arc<SessionSink>, session_id: &str) -> Dispatch {
        Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .session_id(session_id)
            .request_id("req-1")
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build()
    }

    #[tokio::test]
    async fn recorded_chat_failure_publishes_failed_state_on_topic_and_surfaces_in_not_running() {
        let (server_state, _dir) = test_server_state();
        let app_sink = make_session_sink();
        server_state
            .register_app_session("session-app".into(), app_sink.clone())
            .await;
        server_state
            .topic_broker
            .register_session("session-app", app_sink.clone())
            .await;

        handle_subscribe(
            dispatch(&server_state, &app_sink, "session-app"),
            FrontendRequest::Subscribe {
                topics: vec![TOPIC_COORDINATOR_CHAT.to_owned()],
            },
        )
        .await;
        let sub_ack = app_sink.next().await.expect("subscribe ack").payload;
        assert!(matches!(sub_ack, FrontendEvent::Subscribed { .. }), "{sub_ack:?}");

        server_state
            .record_coordinator_chat_failure(
                "Claude login required: run claude login".to_owned(),
                CoordinatorChatAuthState::Unauthenticated,
            )
            .await;

        let pushed = app_sink.next().await.expect("topic failure push").payload;
        match pushed {
            FrontendEvent::TopicEvent {
                topic,
                event:
                    TopicEventPayload::CoordinatorChat {
                        update: CoordinatorChatTopicUpdate::State { state },
                        ..
                    },
                ..
            } => {
                assert_eq!(topic, TOPIC_COORDINATOR_CHAT);
                assert_eq!(
                    state.phase,
                    CoordinatorChatConnectionPhase::Failed {
                        reason: "Claude login required: run claude login".to_owned(),
                    }
                );
                assert_eq!(state.auth_state, CoordinatorChatAuthState::Unauthenticated);
            }
            other => panic!("expected Failed CoordinatorChat topic state push, got {other:?}"),
        }

        let rpc_sink = make_session_sink();
        handle_coordinator_chat(
            dispatch(&server_state, &rpc_sink, "session-app"),
            FrontendRequest::CoordinatorChat {
                operation: CoordinatorChatOperation::Fetch { after_seq: 0 },
            },
        )
        .await;
        rpc_sink.close();
        match rpc_sink.next().await.expect("rpc response").payload {
            FrontendEvent::CoordinatorChatResult {
                outcome: CoordinatorChatOutcome::BackendNotRunning { reason },
            } => {
                assert_eq!(reason, "Claude login required: run claude login");
            }
            other => panic!("expected BackendNotRunning with failure reason, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn operator_confirmed_replacement_does_not_publish_failed() {
        let (server_state, dir) = test_server_state();
        let app_sink = make_session_sink();
        server_state
            .register_app_session("session-app".into(), app_sink.clone())
            .await;
        server_state
            .topic_broker
            .register_session("session-app", app_sink.clone())
            .await;
        handle_subscribe(
            dispatch(&server_state, &app_sink, "session-app"),
            FrontendRequest::Subscribe {
                topics: vec![TOPIC_COORDINATOR_CHAT.to_owned()],
            },
        )
        .await;
        let sub_ack = app_sink.next().await.expect("subscribe ack").payload;
        assert!(matches!(sub_ack, FrontendEvent::Subscribed { .. }), "{sub_ack:?}");

        let generation = boss_engine_coordinator_chat::GenerationStore::new(dir.path().join("chat"))
            .create()
            .unwrap();
        let metadata = super::super::coordinator_history::live_session_metadata(&server_state, generation.id());
        let item = boss_protocol::CoordinatorChatItem {
            id: "reply".into(),
            seq: 1,
            updated_seq: 1,
            ts_ms: 1000,
            kind: boss_protocol::CoordinatorChatItemKind::Message(
                boss_protocol::CoordinatorChatMessageItem::builder()
                    .role(boss_protocol::CoordinatorChatMessageRole::Coordinator)
                    .text("Before replacement")
                    .build(),
            ),
        };
        super::super::coordinator_history::archive_live_items_blocking(
            &server_state.work_db,
            server_state.conversation_redactor().as_ref(),
            &metadata,
            None,
            None,
            &[item],
            &std::collections::HashMap::new(),
        )
        .unwrap();
        assert!(
            server_state
                .work_db
                .fetch_coordinator_history_page(None, None, 50)
                .unwrap()
                .session_dividers[0]
                .ended_at_ms
                .is_none()
        );
        let service = ChatService::start(boss_engine_coordinator_chat::ServiceConfig {
            endpoint: boss_engine_coordinator_chat::HostEndpoint {
                socket_path: generation.dir().join("absent.sock"),
                peer_pid: std::process::id() as i32,
            },
            generation,
            redactor: boss_engine_coordinator_chat::CredentialRedactor::none(),
            tuning: boss_engine_coordinator_chat::ServiceTuning::default(),
        })
        .await
        .unwrap();
        {
            let guard = server_state.coordinator.tmux_lock.lock().await;
            server_state.install_coordinator_chat_service(service, &guard).await;
        }
        let guard = server_state.coordinator.tmux_lock.lock().await;
        server_state
            .coordinator_chat_launch_context(&guard)
            .replacement_observer
            .unwrap()
            .replacing(ChatReplacementCause::OperatorConfirmed)
            .await;
        tokio::task::yield_now().await;
        assert!(
            server_state
                .work_db
                .fetch_coordinator_history_page(None, None, 50)
                .unwrap()
                .session_dividers[0]
                .ended_at_ms
                .is_some()
        );

        assert!(
            server_state.coordinator_chat_failure_reason().is_none(),
            "operator reset must not record a Failed reason"
        );
        assert!(
            server_state
                .coordinator_chat_launch_context(&guard)
                .live_service
                .is_none()
        );
        if let Ok(Some(event)) = tokio::time::timeout(Duration::from_millis(50), app_sink.next()).await {
            panic!("operator reset must not publish a chat topic event, got {event:?}");
        }

        let rpc_sink = make_session_sink();
        handle_coordinator_chat(
            dispatch(&server_state, &rpc_sink, "session-app"),
            FrontendRequest::CoordinatorChat {
                operation: CoordinatorChatOperation::Fetch { after_seq: 0 },
            },
        )
        .await;
        rpc_sink.close();
        match rpc_sink.next().await.expect("rpc response").payload {
            FrontendEvent::CoordinatorChatResult {
                outcome: CoordinatorChatOutcome::BackendNotRunning { reason },
            } => {
                assert_eq!(reason, NOT_RUNNING);
            }
            other => panic!("expected BackendNotRunning without a reset token, got {other:?}"),
        }
        server_state.clear_coordinator_chat_service().await;
    }

    #[tokio::test]
    async fn login_required_replacement_keeps_unauthenticated_auth_state() {
        let (server_state, _dir) = test_server_state();
        let app_sink = make_session_sink();
        server_state
            .register_app_session("session-app".into(), app_sink.clone())
            .await;
        server_state
            .topic_broker
            .register_session("session-app", app_sink.clone())
            .await;
        handle_subscribe(
            dispatch(&server_state, &app_sink, "session-app"),
            FrontendRequest::Subscribe {
                topics: vec![TOPIC_COORDINATOR_CHAT.to_owned()],
            },
        )
        .await;
        let sub_ack = app_sink.next().await.expect("subscribe ack").payload;
        assert!(matches!(sub_ack, FrontendEvent::Subscribed { .. }), "{sub_ack:?}");

        let guard = server_state.coordinator.tmux_lock.lock().await;
        server_state
            .coordinator_chat_launch_context(&guard)
            .replacement_observer
            .unwrap()
            .replacing(ChatReplacementCause::Unhealthy {
                reason: "Claude login required".to_owned(),
                auth_state: CoordinatorChatAuthState::Unauthenticated,
            })
            .await;

        let pushed = app_sink.next().await.expect("topic failure push").payload;
        match pushed {
            FrontendEvent::TopicEvent {
                topic,
                event:
                    TopicEventPayload::CoordinatorChat {
                        update: CoordinatorChatTopicUpdate::State { state },
                        ..
                    },
                ..
            } => {
                assert_eq!(topic, TOPIC_COORDINATOR_CHAT);
                assert_eq!(
                    state.phase,
                    CoordinatorChatConnectionPhase::Failed {
                        reason: "Claude login required".to_owned(),
                    }
                );
                assert_eq!(state.auth_state, CoordinatorChatAuthState::Unauthenticated);
            }
            other => panic!("expected Failed CoordinatorChat topic state push, got {other:?}"),
        }
    }
}
