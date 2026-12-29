//! Thin startup adapter from engine state to the independent client router.

use super::*;
use crate::app::review_guide::{ReviewGuideOpenObservation, record_review_guide_opened};
use boss_client_grpc::auth_interceptor::LocalPeerClass;
use boss_client_grpc::{
    BoardChange, BoardRuntime, ClientServer, ClientServerStart, EngineHealth, EngineStatus, NavigatorProductSnapshot,
    ProductSummary, RunningServer, board_service, review_guide as client_review_guide,
};
use boss_feature_flags::CLIENT_REVIEW_GUIDE_FLAG;
use boss_work_db::MAIN_COORDINATOR_INSTANCE_ID;

const BOARD_CHANGE_CHANNEL_CAPACITY: usize = 1024;

#[derive(Clone)]
struct AppBoardRuntime {
    state: Arc<ServerState>,
    changes_tx: tokio::sync::broadcast::Sender<BoardChange>,
    watch_tx: tokio::sync::mpsc::UnboundedSender<(String, bool)>,
}

impl AppBoardRuntime {
    fn load_tree(
        &self,
        product_id: &str,
    ) -> Result<Arc<boss_single_flight::Loaded<(u64, boss_protocol::WorkTree)>>, Box<boss_client_grpc::Status>> {
        if self
            .state
            .work_db
            .get_product(product_id)
            .map_err(|error| {
                tracing::error!(%error, product_id, "failed to verify product existence for client gRPC");
                Box::new(boss_client_grpc::Status::internal("board storage is unavailable"))
            })?
            .is_none()
        {
            return Err(Box::new(boss_client_grpc::Status::not_found(format!(
                "unknown product: {product_id}"
            ))));
        }
        let reader = self.state.work_db.reader().map_err(|error| {
            tracing::error!(%error, product_id, "failed to open board reader for client gRPC");
            Box::new(boss_client_grpc::Status::internal("board storage is unavailable"))
        })?;
        let mut trace = boss_metrics::population_timing::PopulationTrace::disabled();
        self.state
            .work_tree_loads
            .load(
                &reader,
                &self.state.work_revision,
                &self.state.metrics,
                product_id,
                None,
                &mut trace,
            )
            .map_err(|error| {
                tracing::error!(%error, product_id, "failed to load board projection for client gRPC");
                Box::new(boss_client_grpc::Status::internal("board projection is unavailable"))
            })
    }
}

#[async_trait::async_trait]
impl BoardRuntime for AppBoardRuntime {
    async fn load_navigator_snapshot(
        &self,
        product_id: &str,
    ) -> Result<NavigatorProductSnapshot, Box<boss_client_grpc::Status>> {
        let runtime = self.clone();
        let product_id = product_id.to_owned();
        tokio::task::spawn_blocking(move || {
            let loaded = runtime.load_tree(&product_id)?;
            let (revision, tree) = loaded.value.as_ref().map_err(|error| {
                tracing::error!(%error, product_id, "board projection load failed for client gRPC");
                Box::new(boss_client_grpc::Status::internal("board projection is unavailable"))
            })?;
            let cards = tree
                .tasks
                .iter()
                .chain(&tree.chores)
                .filter_map(|task| board_service::navigator_card_from_task(task, true))
                .collect();
            Ok(NavigatorProductSnapshot {
                revision: *revision,
                cards,
            })
        })
        .await
        .map_err(|error| Box::new(boss_client_grpc::Status::internal(error.to_string())))?
    }

    async fn get_work_item(
        &self,
        work_item_id: &str,
    ) -> Result<boss_client_grpc::ClientWorkItem, Box<boss_client_grpc::Status>> {
        let runtime = self.clone();
        let work_item_id = work_item_id.to_owned();
        tokio::task::spawn_blocking(move || {
            let kind = boss_work_db::classify_id(&work_item_id).map_err(|_| {
                Box::new(boss_client_grpc::Status::not_found(format!(
                    "work item {work_item_id} not found"
                )))
            })?;
            if !matches!(kind, boss_work_db::ItemKind::Task) {
                return Err(Box::new(boss_client_grpc::Status::not_found(format!(
                    "work item {work_item_id} is not a task or chore"
                ))));
            }
            let item = runtime.state.work_db.get_work_item(&work_item_id).map_err(|error| {
                if matches!(runtime.state.work_db.work_item_row_missing(&work_item_id), Ok(true)) {
                    Box::new(boss_client_grpc::Status::not_found(format!(
                        "work item {work_item_id} not found"
                    )))
                } else {
                    tracing::error!(%error, work_item_id, "failed to load work item for client gRPC");
                    Box::new(boss_client_grpc::Status::internal("work item storage is unavailable"))
                }
            })?;
            let task = match item {
                boss_protocol::WorkItem::Task(task) | boss_protocol::WorkItem::Chore(task) => task,
                boss_protocol::WorkItem::Product(_) | boss_protocol::WorkItem::Project(_) => {
                    return Err(Box::new(boss_client_grpc::Status::not_found(format!(
                        "work item {work_item_id} is not a task or chore"
                    ))));
                }
            };
            let root_card = runtime.load_tree(&task.product_id).ok().and_then(|loaded| {
                let (_, tree) = loaded.value.as_ref().ok()?;
                let root_id = tree
                    .tasks
                    .iter()
                    .chain(&tree.chores)
                    .find(|candidate| candidate.id == task.id)
                    .and_then(|candidate| candidate.navigator.as_deref())
                    .map(|projection| projection.root_task_id.as_str())
                    .unwrap_or(task.id.as_str());
                tree.tasks
                    .iter()
                    .chain(&tree.chores)
                    .find(|candidate| candidate.id == root_id)
                    .and_then(|root| board_service::navigator_card_from_task(root, false))
            });
            let mut item = board_service::work_item_from_task(&task, root_card);
            if runtime.state.feature_flags.is_enabled(CLIENT_REVIEW_GUIDE_FLAG) {
                let root_id = item.root_id.clone();
                match runtime.state.work_db.lookup_review_guide_summary(&root_id, None) {
                    Ok(snapshot) => client_review_guide::attach_review_guide_summary(&mut item, &snapshot),
                    Err(error) => {
                        tracing::warn!(
                            root_task_id = %root_id,
                            work_item_id = %item.work_item_id,
                            error = %error,
                            "review guide summary unavailable for phone client"
                        );
                    }
                }
            }
            Ok(item)
        })
        .await
        .map_err(|error| Box::new(boss_client_grpc::Status::internal(error.to_string())))?
    }

    async fn get_review_guide(
        &self,
        work_item_id: &str,
        on_open: bool,
    ) -> Result<boss_client_grpc::ClientReviewGuide, Box<boss_client_grpc::Status>> {
        if !self.state.feature_flags.is_enabled(CLIENT_REVIEW_GUIDE_FLAG) {
            return Err(Box::new(boss_client_grpc::Status::unimplemented(
                "review-guide/1 is not available",
            )));
        }
        let runtime = self.clone();
        let work_item_id = work_item_id.to_owned();
        tokio::task::spawn_blocking(move || {
            let snapshot = runtime
                .state
                .work_db
                .lookup_review_guide(&work_item_id, None)
                .map_err(|error| client_review_guide::status_from_lookup(&work_item_id, error))?;
            let response = client_review_guide::response_from_snapshot(&snapshot);
            if on_open && let Some(version) = snapshot.version.as_ref() {
                record_review_guide_opened(
                    &runtime.state,
                    &ReviewGuideOpenObservation::for_version(
                        &runtime.state.work_db,
                        snapshot.root_task_id.clone(),
                        version,
                        snapshot.current,
                        snapshot
                            .summary
                            .as_ref()
                            .map(|summary| summary.canonical_pr_url.clone()),
                    ),
                );
            }
            Ok(response)
        })
        .await
        .map_err(|error| Box::new(boss_client_grpc::Status::internal(error.to_string())))?
    }

    fn subscribe_board_changes(&self) -> tokio::sync::broadcast::Receiver<BoardChange> {
        self.changes_tx.subscribe()
    }

    fn set_product_watched(&self, product_id: &str, active: bool) {
        let _ = self.watch_tx.send((product_id.to_owned(), active));
    }
}

/// Pause before replacing a lost forwarder session, so a session that keeps
/// being closed cannot spin the loop.
const FORWARDER_REREGISTER_DELAY: Duration = Duration::from_millis(100);

/// The topic-broker session the forwarder reads engine events from.
struct ForwarderSession {
    id: String,
    sink: Arc<SessionSink>,
    closed_rx: tokio::sync::oneshot::Receiver<()>,
}

impl ForwarderSession {
    async fn register(state: &ServerState) -> Self {
        let id = state.allocate_session_id();
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
        let sink = Arc::new(SessionSink::new(closed_tx, state.metrics.clone()));
        state.topic_broker.register_session(&id, sink.clone()).await;
        Self { id, sink, closed_rx }
    }
}

/// Feeds `WatchEngineStatus`: how many streams are open, and where to publish.
struct StatusChannels {
    watchers: tokio::sync::watch::Receiver<usize>,
    tx: tokio::sync::watch::Sender<EngineStatus>,
}

/// Feeds `WatchNavigator`: which products are watched, and where to report changes.
struct BoardChannels {
    changes_tx: tokio::sync::broadcast::Sender<BoardChange>,
    watch_rx: tokio::sync::mpsc::UnboundedReceiver<(String, bool)>,
}

#[derive(bon::Builder)]
struct ClientEventForwarder {
    state: Arc<ServerState>,
    session: ForwarderSession,
    shutdown: tokio::sync::watch::Receiver<bool>,
    status: StatusChannels,
    board: BoardChannels,
}

fn spawn_client_event_forwarder(forwarder: ClientEventForwarder) -> tokio::task::JoinHandle<()> {
    let ClientEventForwarder {
        state,
        mut session,
        mut shutdown,
        status: StatusChannels {
            mut watchers,
            tx: status_tx,
        },
        board:
            BoardChannels {
                changes_tx: board_changes_tx,
                watch_rx: mut board_watch_rx,
            },
    } = forwarder;
    let topics = [TOPIC_ENGINE_HEALTH.to_owned(), TOPIC_WORK_PRODUCTS.to_owned()];
    boss_task_scope::spawn(async move {
        let mut subscribed_status = false;
        let mut watched_products = std::collections::BTreeSet::<String>::new();
        let mut session_lost = false;
        loop {
            if *shutdown.borrow() {
                break;
            }
            // The broker can close the session underneath us (for example as a
            // slow consumer). Open streams outlive it, so replace it.
            if session_lost {
                tracing::warn!(session_id = %session.id, "client event forwarder session closed; registering a new one");
                state.topic_broker.remove_session(&session.id).await;
                tokio::select! {
                    _ = shutdown.changed() => break,
                    _ = tokio::time::sleep(FORWARDER_REREGISTER_DELAY) => {}
                }
                session = ForwarderSession::register(&state).await;
                session_lost = false;
                // Resubscribed (and the status republished) just below.
                subscribed_status = false;
                for product_id in &watched_products {
                    subscribe_product(&state, &session.id, product_id, &board_changes_tx).await;
                }
            }
            let active_status = *watchers.borrow_and_update() > 0;
            if active_status && !subscribed_status {
                state.topic_broker.subscribe(&session.id, &topics).await;
                subscribed_status = true;
                publish_snapshot(&state, &status_tx).await;
            } else if !active_status && subscribed_status {
                state.topic_broker.unsubscribe(&session.id, &topics).await;
                subscribed_status = false;
            }
            let any_subscribed = subscribed_status || !watched_products.is_empty();
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = &mut session.closed_rx => session_lost = true,
                changed = watchers.changed() => {
                    if changed.is_err() { break; }
                }
                watch_update = board_watch_rx.recv() => {
                    let Some((product_id, active)) = watch_update else {
                        break;
                    };
                    if active {
                        if watched_products.insert(product_id.clone()) {
                            subscribe_product(&state, &session.id, &product_id, &board_changes_tx).await;
                        }
                    } else if watched_products.remove(&product_id) {
                        state.topic_broker.unsubscribe(&session.id, &[work_product_topic(&product_id)]).await;
                    }
                }
                next = session.sink.next_laned(), if any_subscribed => {
                    let Some((_, envelope)) = next else {
                        session_lost = true;
                        continue;
                    };
                    match envelope.payload {
                        FrontendEvent::TopicEvent {
                            topic,
                            revision,
                            event: TopicEventPayload::WorkInvalidated { product_id, .. },
                            ..
                        } => {
                            if let Some(pid) = product_id
                                .or_else(|| topic.strip_prefix("work.product.").map(str::to_owned))
                                && watched_products.contains(&pid)
                            {
                                let _ = board_changes_tx.send(BoardChange { product_id: pid, revision });
                            }
                            if topic == TOPIC_WORK_PRODUCTS && *watchers.borrow() > 0 {
                                publish_snapshot(&state, &status_tx).await;
                            }
                        }
                        FrontendEvent::TopicEvent {
                            revision,
                            event: TopicEventPayload::ResyncRequired,
                            ..
                        } => {
                            for pid in &watched_products {
                                let _ = board_changes_tx.send(BoardChange {
                                    product_id: pid.clone(),
                                    revision,
                                });
                            }
                            if *watchers.borrow() > 0 {
                                publish_snapshot(&state, &status_tx).await;
                            }
                        }
                        _ => {
                            if *watchers.borrow() > 0 {
                                publish_snapshot(&state, &status_tx).await;
                            }
                        }
                    }
                }
            }
        }
        state.topic_broker.remove_session(&session.id).await;
    })
}

/// Subscribe to a watched product, then report a change so writes landing
/// between the last snapshot load and the subscription are reloaded.
async fn subscribe_product(
    state: &ServerState,
    session_id: &str,
    product_id: &str,
    board_changes_tx: &tokio::sync::broadcast::Sender<BoardChange>,
) {
    state
        .topic_broker
        .subscribe(session_id, &[work_product_topic(product_id)])
        .await;
    let _ = board_changes_tx.send(BoardChange {
        product_id: product_id.to_owned(),
        revision: state.work_revision.load(Ordering::SeqCst),
    });
}

pub(super) async fn start(
    state: Arc<ServerState>,
    socket: &std::path::Path,
    isolation: &IsolationPaths,
) -> Result<RunningServer> {
    let root = state.settings.path().parent().context("settings path has no parent")?;
    let config = boss_client_auth::ClientApiConfig::load_from(
        state
            .settings
            .get_string(boss_engine_runtime::settings::CLIENT_API_LISTEN_SETTING)
            .as_deref(),
        root,
        |key| std::env::var_os(key),
    )?
    .isolate_for_fixture(isolation.is_test_fixture, isolation.scoped_path("client-api-tls"));
    let path = isolation
        .scoped_path("grpc.sock")
        .unwrap_or_else(|| socket.with_file_name("engine.grpc.sock"));
    let auth = boss_client_auth::ClientAuthStore::open((*state.work_db).clone())?;
    let classifier = state.clone();
    let classify = Arc::new(move |pid| match classifier.classify_peer(Some(pid)) {
        PeerClass::Worker { .. } | PeerClass::Progression { .. } => LocalPeerClass::Worker,
        PeerClass::Coordinator | PeerClass::BackgroundCoordinator => LocalPeerClass::Coordinator,
        PeerClass::Other => LocalPeerClass::Operator,
    });
    let initial = snapshot(&state).await;
    let (status_tx, status_rx) = tokio::sync::watch::channel(initial);
    let (board_changes_tx, _) = tokio::sync::broadcast::channel(BOARD_CHANGE_CHANNEL_CAPACITY);
    let (board_watch_tx, board_watch_rx) = tokio::sync::mpsc::unbounded_channel::<(String, bool)>();
    let board_runtime = Arc::new(AppBoardRuntime {
        state: state.clone(),
        changes_tx: board_changes_tx.clone(),
        watch_tx: board_watch_tx,
    });
    let operator_runtime = Arc::new(super::super::operator_runtime::AppOperatorRuntime { state: state.clone() });
    let operator_services: Arc<dyn boss_client_grpc::ExtraServices> =
        Arc::new(boss_client_operator::OperatorServices::new(operator_runtime.clone()));
    let server = ClientServer::start_with_coordinator(
        ClientServerStart::builder()
            .path(path)
            .config(config)
            .fixture(isolation.is_test_fixture)
            .auth(auth)
            .flags(state.feature_flags.clone())
            .classify(classify)
            .status(status_rx)
            .coordinator(Arc::new(super::super::coordinator_chat::AppCoordinatorRuntime {
                state: state.clone(),
            }))
            .board(board_runtime)
            .local_admission(operator_runtime)
            .extra_services(vec![operator_services])
            .build(),
    )
    .await?;
    let forwarder = ClientEventForwarder::builder()
        .session(ForwarderSession::register(&state).await)
        .shutdown(server.subscribe_shutdown())
        .status(StatusChannels {
            watchers: server.subscribe_status_watchers(),
            tx: status_tx,
        })
        .board(BoardChannels {
            changes_tx: board_changes_tx,
            watch_rx: board_watch_rx,
        })
        .state(state)
        .build();
    drop(spawn_client_event_forwarder(forwarder));
    Ok(server)
}

const SECONDARY_IDLE_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

struct AppSecondaryIdleRuntime {
    state: Arc<ServerState>,
}

#[async_trait::async_trait]
impl boss_engine_runtime::coordinator_tmux::SecondaryIdleRuntime for AppSecondaryIdleRuntime {
    fn idle_timeout(&self) -> Option<Duration> {
        boss_client_grpc::limits::ClientApiLimits::for_flags(&self.state.feature_flags)
            .map(|limits| limits.secondary_coordinator_idle_timeout)
    }

    async fn list_live_secondaries(&self) -> Vec<boss_engine_runtime::coordinator_tmux::SecondaryIdleActivity> {
        let mut live = Vec::new();
        for summary in self.state.list_coordinator_instances() {
            if summary.instance_id == MAIN_COORDINATOR_INSTANCE_ID || !summary.has_live_chat {
                continue;
            }
            let Some(service) = self
                .state
                .live_coordinator_chat_service_for_instance(&summary.instance_id)
            else {
                continue;
            };
            let Ok(snapshot) = service.activity_snapshot().await else {
                continue;
            };
            live.push(boss_engine_runtime::coordinator_tmux::SecondaryIdleActivity {
                instance_id: summary.instance_id,
                generation_id: service.generation_id().to_owned(),
                quiescent: snapshot.is_quiescent(),
                last_wire_seq: snapshot.last_wire_seq,
                last_intent_seq: snapshot.last_intent_seq,
                last_operator_seq: snapshot.last_operator_seq,
                active_watchers: service.active_watchers(),
            });
        }
        live
    }

    fn instance_lock(&self, instance_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.state.coordinator_instance_lock(instance_id)
    }

    async fn live_activity(
        &self,
        instance_id: &str,
    ) -> Result<Option<boss_engine_runtime::coordinator_tmux::SecondaryIdleActivity>, String> {
        let Some(service) = self.state.live_coordinator_chat_service_for_instance(instance_id) else {
            return Ok(None);
        };
        let snapshot = service
            .activity_snapshot()
            .await
            .map_err(|error| format!("reading live secondary coordinator activity: {error}"))?;
        Ok(Some(boss_engine_runtime::coordinator_tmux::SecondaryIdleActivity {
            instance_id: instance_id.to_owned(),
            generation_id: service.generation_id().to_owned(),
            quiescent: snapshot.is_quiescent(),
            last_wire_seq: snapshot.last_wire_seq,
            last_intent_seq: snapshot.last_intent_seq,
            last_operator_seq: snapshot.last_operator_seq,
            active_watchers: service.active_watchers(),
        }))
    }

    async fn preflight_reap(&self, instance_id: &str) -> Result<(), String> {
        self.state
            .work_db
            .coordinator_tmux_record_for_instance(instance_id)
            .map_err(|error| format!("looking up idle secondary coordinator record: {error:#}"))?
            .ok_or_else(|| "idle secondary coordinator has no tmux record".to_owned())?;
        self.state
            .preflight_tmux()
            .map(|_| ())
            .map_err(|error| format!("tmux unavailable while reaping idle secondary coordinator: {error:#}"))
    }

    async fn request_idle_handoff(
        &self,
        instance_id: &str,
    ) -> Result<boss_engine_runtime::coordinator_tmux::IdleHandoffResult, String> {
        use boss_engine_runtime::coordinator_tmux::IdleHandoffResult;
        use boss_engine_runtime::coordinator_tmux::reset_handoff::HandoffWaitOutcome;

        let record = self
            .state
            .work_db
            .coordinator_tmux_record_for_instance(instance_id)
            .map_err(|error| format!("looking up idle secondary coordinator handoff record: {error:#}"))?
            .ok_or_else(|| "idle secondary coordinator has no tmux record".to_owned())?;
        let tmux = self
            .state
            .preflight_tmux()
            .map_err(|error| format!("tmux unavailable for idle handoff: {error:#}"))?;
        let delivery = super::super::coordinator_handoff::ServerHandoffDelivery::for_instance(
            self.state.clone(),
            instance_id.to_owned(),
        );
        let lock = self.state.coordinator_instance_lock(instance_id);
        let outcome = boss_engine_runtime::coordinator_tmux::reset_handoff::request_and_wait(
            boss_engine_runtime::coordinator_tmux::reset_handoff::HandoffRequest::builder()
                .work_db(self.state.work_db.as_ref())
                .tmux(&tmux)
                .lifecycle_lock(&lock)
                .written(&self.state.coordinator.handoff_written)
                .expected_token(&record.spawn_token)
                .force(false)
                .timeout(self.state.coordinator.handoff_timeout)
                .delivery(&delivery)
                .reason(boss_protocol::CoordinatorRecreateReason::AutoUpgrade)
                .require_fresh(true)
                .idle_reap(true)
                .instance_id(instance_id)
                .codex_inline_handoff_write(
                    self.state
                        .feature_flags
                        .is_enabled(boss_feature_flags::CODEX_COORDINATOR_INLINE_HANDOFF_WRITE_FLAG),
                )
                .structured_handoff_enabled(
                    self.state
                        .feature_flags
                        .is_enabled(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG),
                )
                .build(),
        )
        .await
        .map_err(|error| format!("{error:#}"))?;
        Ok(match outcome {
            HandoffWaitOutcome::Written => IdleHandoffResult::Written,
            HandoffWaitOutcome::NoSession => IdleHandoffResult::NoSession,
            HandoffWaitOutcome::NoWrite | HandoffWaitOutcome::TurnStillActive => IdleHandoffResult::Failed,
        })
    }

    async fn prepare_reap(
        &self,
        instance_id: &str,
        generation_id: &str,
    ) -> Result<boss_engine_runtime::coordinator_tmux::ReapPreparation, String> {
        use boss_engine_runtime::coordinator_tmux::ReapPreparation;

        if boss_client_grpc::limits::ClientApiLimits::for_flags(&self.state.feature_flags).is_none() {
            return Ok(ReapPreparation::Disabled);
        }
        let Some(current) = self.state.live_coordinator_chat_service_for_instance(instance_id) else {
            return Ok(ReapPreparation::Busy);
        };
        if current.generation_id() != generation_id {
            return Ok(ReapPreparation::Busy);
        }
        let snapshot = current
            .activity_snapshot()
            .await
            .map_err(|error| format!("reading idle secondary coordinator activity: {error}"))?;
        if !snapshot.is_quiescent() {
            return Ok(ReapPreparation::Busy);
        }
        self.state
            .work_db
            .coordinator_tmux_record_for_instance(instance_id)
            .map_err(|error| format!("looking up idle secondary coordinator record: {error:#}"))?
            .ok_or_else(|| "idle secondary coordinator has no tmux record".to_owned())?;
        self.state
            .preflight_tmux()
            .map_err(|error| format!("tmux unavailable while reaping idle secondary coordinator: {error:#}"))?;
        match current.freeze_if_quiescent().await {
            Ok(Ok(())) => Ok(ReapPreparation::Ready),
            Ok(Err(_)) => Ok(ReapPreparation::Busy),
            Err(error) => Err(format!("freezing idle secondary coordinator: {error}")),
        }
    }

    async fn stop_instance(&self, instance_id: &str) -> Result<(), String> {
        let parsed = boss_engine_runtime::coordinator_tmux::CoordinatorInstanceId::parse(instance_id)
            .map_err(|error| format!("invalid secondary coordinator instance id: {error:#}"))?;
        self.state
            .reap_coordinator_instance_locked(&parsed, instance_id)
            .await
            .map_err(|error| format!("{error:#}"))
    }
}

impl ServerState {
    /// One pass of the secondary `device:<id>` coordinator idle reaper.
    /// Does nothing and clears tracked windows whenever `client_api_limits` is
    /// disabled. Never touches `main`.
    pub(super) async fn sweep_secondary_coordinator_idle(self: &Arc<Self>, now: Instant) -> usize {
        let runtime = AppSecondaryIdleRuntime { state: self.clone() };
        self.coordinator.secondary_idle_reaper.sweep(&runtime, now).await
    }

    pub(super) fn spawn_secondary_coordinator_idle_reaper(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let weak_state = Arc::downgrade(self);
        boss_event_bus::spawn_supervised("secondary_coordinator_idle_reaper", move || {
            let weak_state = weak_state.clone();
            async move {
                let mut interval = tokio::time::interval(SECONDARY_IDLE_SWEEP_INTERVAL);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    interval.tick().await;
                    let Some(state) = weak_state.upgrade() else {
                        return;
                    };
                    let _ = state.sweep_secondary_coordinator_idle(Instant::now()).await;
                }
            }
        })
    }
}

async fn publish_snapshot(state: &Arc<ServerState>, status_tx: &tokio::sync::watch::Sender<EngineStatus>) {
    let next = snapshot(state).await;
    status_tx.send_if_modified(|current| {
        if *current == next {
            return false;
        }
        *current = next;
        true
    });
}

async fn snapshot(state: &Arc<ServerState>) -> EngineStatus {
    let (post_start, health_unavailable) = match state.read_post_start_streaks().await {
        Ok(snapshot) => (snapshot, false),
        Err(error) => {
            tracing::warn!(%error, "client status health details unavailable");
            (Vec::new(), true)
        }
    };
    let report = build_engine_health_report_with_post_start(state, &post_start);
    let mut messages: Vec<_> = report.issues.iter().map(|issue| issue.title.clone()).collect();
    if health_unavailable {
        messages.push("Engine health details unavailable".to_owned());
    }
    let work_db = state.work_db.clone();
    let products = match tokio::task::spawn_blocking(move || work_db.list_products()).await {
        Ok(Ok(products)) => products
            .into_iter()
            .map(|product| ProductSummary {
                product_id: product.id,
                name: product.name,
            })
            .collect(),
        Ok(Err(error)) => {
            tracing::warn!(%error, "client status product list unavailable");
            messages.push("Product list unavailable".to_owned());
            Vec::new()
        }
        Err(error) => {
            tracing::warn!(%error, "client status product list task failed");
            messages.push("Product list unavailable".to_owned());
            Vec::new()
        }
    };
    EngineStatus {
        health: if messages.is_empty() {
            EngineHealth::Healthy
        } else {
            EngineHealth::Degraded
        } as i32,
        health_message: messages.join("; "),
        dispatch_paused: report.dispatch_paused,
        products,
        engine_version: report.engine_version,
    }
}

#[cfg(test)]
mod board_runtime_tests {
    use super::*;
    use crate::app::tests::test_server_state;
    use boss_work_db::WorkDbTestCreators;

    fn test_runtime(
        state: &Arc<ServerState>,
    ) -> (
        Arc<AppBoardRuntime>,
        tokio::sync::broadcast::Sender<BoardChange>,
        tokio::sync::mpsc::UnboundedReceiver<(String, bool)>,
    ) {
        let (changes_tx, _) = tokio::sync::broadcast::channel(BOARD_CHANGE_CHANNEL_CAPACITY);
        let (watch_tx, watch_rx) = tokio::sync::mpsc::unbounded_channel();
        let runtime = Arc::new(AppBoardRuntime {
            state: state.clone(),
            changes_tx: changes_tx.clone(),
            watch_tx,
        });
        (runtime, changes_tx, watch_rx)
    }

    async fn publish_product_invalidation(state: &Arc<ServerState>, product_id: &str, revision: u64) {
        let topic = work_product_topic(product_id);
        let event = FrontendEvent::TopicEvent {
            topic: topic.clone(),
            revision,
            origin_session_id: "test-session".to_owned(),
            origin_request_id: None,
            event: TopicEventPayload::WorkInvalidated {
                reason: "test".to_owned(),
                product_id: Some(product_id.to_owned()),
                item_ids: Vec::new(),
                class: boss_protocol::InvalidationClass::Structural,
            },
        };
        state
            .topic_broker
            .publish(&topic, FrontendEventEnvelope::push_with_revision(revision, event))
            .await;
    }

    #[tokio::test]
    async fn unknown_product_and_invalid_work_item_ids_return_not_found() {
        let (state, _dir) = test_server_state();
        let (runtime, _changes_tx, _watch_rx) = test_runtime(&state);

        let err = runtime
            .load_navigator_snapshot("prod_does_not_exist")
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);

        for bad_id in ["nope", "prod_does_not_exist", "cmt_missing", "task_missing"] {
            let err = runtime.get_work_item(bad_id).await.unwrap_err();
            assert_eq!(err.code(), tonic::Code::NotFound, "expected NOT_FOUND for {bad_id}");
        }
    }

    #[tokio::test]
    async fn forwarder_subscribes_emits_catch_up_forwards_updates_unwatches_and_rewatches() {
        let (state, _dir) = test_server_state();
        let product_id = boss_work_db::test_support::create_product(&state.work_db);
        let (runtime, changes_tx, watch_rx) = test_runtime(&state);
        let mut rx = runtime.subscribe_board_changes();

        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let (_watchers_tx, watchers_rx) = tokio::sync::watch::channel(0usize);
        let (status_tx, _status_rx) = tokio::sync::watch::channel(snapshot(&state).await);
        let session = ForwarderSession::register(&state).await;
        let sink = session.sink.clone();
        let handle = spawn_client_event_forwarder(
            ClientEventForwarder::builder()
                .state(state.clone())
                .session(session)
                .shutdown(shutdown_rx)
                .status(StatusChannels {
                    watchers: watchers_rx,
                    tx: status_tx,
                })
                .board(BoardChannels { changes_tx, watch_rx })
                .build(),
        );

        // Initial snapshot succeeds for the real product.
        let initial = runtime.load_navigator_snapshot(&product_id).await.unwrap();
        assert!(initial.cards.is_empty());

        // Watching a product emits an immediate catch-up BoardChange after
        // subscribing to its broker topic (closing the subscribe/load race).
        runtime.set_product_watched(&product_id, true);
        let catch_up = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("expected catch-up BoardChange after watch")
            .unwrap();
        assert_eq!(catch_up.product_id, product_id);

        // Publishing on the broker topic delivers a BoardChange while watched.
        publish_product_invalidation(&state, &product_id, 42).await;
        let live = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("expected live BoardChange while watched")
            .unwrap();
        assert_eq!(live.product_id, product_id);
        assert_eq!(live.revision, 42);

        // Unwatching stops forwarding.
        runtime.set_product_watched(&product_id, false);
        tokio::time::sleep(Duration::from_millis(50)).await;
        publish_product_invalidation(&state, &product_id, 43).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(100), rx.recv())
                .await
                .is_err(),
            "unwatched product must not forward BoardChange"
        );

        // Rewatching emits another catch-up change and resumes forwarding.
        runtime.set_product_watched(&product_id, true);
        let rewatch_catch_up = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("expected catch-up BoardChange after rewatch")
            .unwrap();
        assert_eq!(rewatch_catch_up.product_id, product_id);
        publish_product_invalidation(&state, &product_id, 44).await;
        let rewatch_live = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("expected live BoardChange after rewatch")
            .unwrap();
        assert_eq!(rewatch_live.revision, 44);

        // Losing the session registers a new one, resubscribes the watched
        // product and emits a catch-up change, after which forwarding resumes.
        sink.shutdown_with_reason(boss_rpc_session_queue::session_end::SessionEndReason::SlowConsumer);
        let recovered = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("expected catch-up BoardChange after the session was lost")
            .unwrap();
        assert_eq!(recovered.product_id, product_id);
        publish_product_invalidation(&state, &product_id, 45).await;
        let recovered_live = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("expected live BoardChange on the new session")
            .unwrap();
        assert_eq!(recovered_live.revision, 45);

        let _ = shutdown_tx.send(true);
        let _ = handle.await;
    }

    #[tokio::test]
    async fn phone_open_counts_once_and_does_not_start_generation() {
        let (state, _dir) = test_server_state();
        let (root, series) = boss_work_db::test_support::seed_published_guide(&state.work_db, 21);
        let (runtime, _changes_tx, _watch_rx) = test_runtime(&state);
        let attempts_before: i64 = state
            .work_db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM pr_review_guide_attempts WHERE series_id = ?1",
                [&series],
                |row| row.get(0),
            )
            .unwrap();

        let first = runtime.get_review_guide(&root, true).await.unwrap();
        let first_guide = first.guide.as_ref().expect("readable guide");
        assert!(first_guide.markdown.contains("Original quote"));
        let retry = runtime.get_review_guide(&root, false).await.unwrap();
        assert_eq!(
            retry.guide.as_ref().map(|guide| guide.version_id.as_str()),
            Some(first_guide.version_id.as_str())
        );

        assert_eq!(
            state
                .metrics
                .counter_value(crate::app::review_guide::REVIEW_GUIDE_OPENS_METRIC),
            Some(1)
        );
        let viewed: i64 = state
            .work_db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM task_status_audit WHERE work_item_id = ?1 AND property = ?2",
                rusqlite::params![root, "review_guide_viewed"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(viewed, 1);
        let attempts_after: i64 = state
            .work_db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM pr_review_guide_attempts WHERE series_id = ?1",
                [&series],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(attempts_after, attempts_before);
    }

    #[tokio::test]
    async fn phone_get_work_item_carries_review_guide_summary() {
        let (state, _dir) = test_server_state();
        let (root, _) = boss_work_db::test_support::seed_published_guide(&state.work_db, 22);
        let (runtime, _changes_tx, _watch_rx) = test_runtime(&state);
        let item = runtime.get_work_item(&root).await.unwrap();
        let summary = item.review_guide.expect("summary");
        assert_eq!(
            summary.state,
            i32::from(client_review_guide::review_guide_state("ready"))
        );
        assert!(summary.current);
        assert!(summary.readable_version_id.is_some());
    }

    #[tokio::test]
    async fn phone_none_generating_and_failed_are_typed_success() {
        use boss_work_db::WorkItemPatch;
        let (state, _dir) = test_server_state();
        let (runtime, _changes_tx, _watch_rx) = test_runtime(&state);

        let none = boss_work_db::test_support::create_active_chore(
            &state.work_db,
            &boss_work_db::test_support::create_product(&state.work_db),
            "none",
        );
        let none_reply = runtime.get_review_guide(&none, false).await.unwrap();
        assert_eq!(none_reply.state, i32::from(client_review_guide::review_guide_state("")));
        assert!(none_reply.guide.is_none());

        let generating_root = boss_work_db::test_support::create_active_chore(
            &state.work_db,
            &boss_work_db::test_support::create_product(&state.work_db),
            "generating",
        );
        state
            .work_db
            .update_work_item(
                &generating_root,
                WorkItemPatch {
                    pr_url: Some("https://github.com/acme/widget/pull/41".into()),
                    ..WorkItemPatch::default()
                },
            )
            .unwrap();
        let (series, comparison) = boss_work_db::test_support::seed_review_guide_series_for_pr(
            &state.work_db,
            &generating_root,
            "https://github.com/acme/widget/pull/41",
            "base",
            "head",
        );
        let attempt = state
            .work_db
            .create_pr_review_guide_attempt(&series, &comparison, "review-guide-v1")
            .unwrap();
        let execution = state
            .work_db
            .create_pr_review_guide_execution(&comparison, "acme/widget")
            .unwrap();
        state
            .work_db
            .bind_pr_review_guide_attempt_execution(&attempt.id, &execution.id)
            .unwrap();
        let generating = runtime.get_review_guide(&generating_root, false).await.unwrap();
        assert_eq!(
            generating.state,
            i32::from(client_review_guide::review_guide_state("generating"))
        );
        assert!(generating.guide.is_none());

        let failed_root = boss_work_db::test_support::create_active_chore(
            &state.work_db,
            &boss_work_db::test_support::create_product(&state.work_db),
            "failed",
        );
        state
            .work_db
            .update_work_item(
                &failed_root,
                WorkItemPatch {
                    pr_url: Some("https://github.com/acme/widget/pull/42".into()),
                    ..WorkItemPatch::default()
                },
            )
            .unwrap();
        let (series, comparison) = boss_work_db::test_support::seed_review_guide_series_for_pr(
            &state.work_db,
            &failed_root,
            "https://github.com/acme/widget/pull/42",
            "base",
            "head",
        );
        let attempt = state
            .work_db
            .create_pr_review_guide_attempt(&series, &comparison, "review-guide-v1")
            .unwrap();
        state
            .work_db
            .fail_pr_review_guide_attempt(&attempt.id, "model refused")
            .unwrap();
        let failed = runtime.get_review_guide(&failed_root, false).await.unwrap();
        assert_eq!(
            failed.state,
            i32::from(client_review_guide::review_guide_state("failed"))
        );
        assert!(failed.guide.is_none());
        assert_eq!(failed.error.as_deref(), Some("model refused"));

        let missing = runtime.get_review_guide("task_missing", false).await.unwrap_err();
        assert_eq!(missing.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn phone_guide_at_and_above_the_markdown_bound() {
        let (state, _dir) = test_server_state();
        let (root, _) = boss_work_db::test_support::seed_published_guide(&state.work_db, 23);
        let (runtime, _changes_tx, _watch_rx) = test_runtime(&state);
        let version_id = state
            .work_db
            .lookup_review_guide(&root, None)
            .unwrap()
            .version
            .unwrap()
            .id;
        let at_bound = "b".repeat(boss_client_grpc::review_guide::MAX_REVIEW_GUIDE_MARKDOWN_BYTES);
        state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE pr_review_guide_versions SET markdown = ?1 WHERE id = ?2",
                rusqlite::params![at_bound, version_id],
            )
            .unwrap();
        let at = runtime.get_review_guide(&root, false).await.unwrap();
        assert_eq!(at.guide.as_ref().unwrap().markdown, at_bound);

        let above = "c".repeat(boss_client_grpc::review_guide::MAX_REVIEW_GUIDE_MARKDOWN_BYTES + 1);
        state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE pr_review_guide_versions SET markdown = ?1 WHERE id = ?2",
                rusqlite::params![above, version_id],
            )
            .unwrap();
        let oversize = runtime.get_review_guide(&root, false).await.unwrap();
        assert_eq!(oversize.guide.as_ref().unwrap().markdown, above);
        boss_client_grpc::review_guide::refuse_unary_oversize(&oversize).unwrap_err();
    }

    /// The Mac viewer's two handlers, driven through their real dispatch path.
    async fn mac_guide(
        state: &Arc<ServerState>,
        root: &str,
    ) -> (boss_protocol::ReviewGuideSummary, boss_protocol::ReviewGuideVersion) {
        use crate::app::review_guide::{handle_get_review_guide_content, handle_get_review_guide_summary};
        use crate::app::tests::make_session_sink;
        use crate::app::{Dispatch, FrontendEvent, FrontendRequest};

        async fn sole_response(sink: &crate::app::SessionSink) -> FrontendEvent {
            sink.close();
            let response = sink.next().await.expect("handler must send a response").payload;
            assert!(sink.next().await.is_none(), "handler must send exactly one response");
            response
        }
        let dispatch = |sink: &Arc<crate::app::SessionSink>| {
            Dispatch::builder()
                .server_state(state.clone())
                .work_db(state.work_db.clone())
                .sink(sink.clone())
                .session_id("session-test")
                .request_id("req-1")
                .recv_instant(std::time::Instant::now())
                .decode_ms(0.0)
                .build()
        };

        let sink = make_session_sink();
        handle_get_review_guide_summary(
            dispatch(&sink),
            FrontendRequest::GetReviewGuideSummary {
                root_task_id: root.to_owned(),
                series_id: None,
            },
        )
        .await;
        let FrontendEvent::ReviewGuideSummary { summary } = sole_response(&sink).await else {
            panic!("expected ReviewGuideSummary");
        };
        let summary = summary.expect("Mac summary");
        let version_id = summary.readable_version_id.clone().expect("readable version");

        let sink = make_session_sink();
        handle_get_review_guide_content(
            dispatch(&sink),
            FrontendRequest::GetReviewGuideContent {
                version_id,
                on_open: false,
            },
        )
        .await;
        let FrontendEvent::ReviewGuideContent { content, .. } = sole_response(&sink).await else {
            panic!("expected ReviewGuideContent");
        };
        (summary, content.expect("Mac content"))
    }

    #[tokio::test]
    async fn phone_and_mac_return_the_same_guide_by_root_and_revision() {
        use boss_work_db::{CreateRevisionInput, FakePrStateChecker, PrOpenState};
        let (state, _dir) = test_server_state();
        let (root, _) = boss_work_db::test_support::seed_published_guide(&state.work_db, 24);
        let revision = state
            .work_db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&root)
                    .description("phone parity revision")
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
        let (runtime, _changes_tx, _watch_rx) = test_runtime(&state);
        let (mac_summary, mac_content) = mac_guide(&state, &root).await;

        for id in [&root, &revision.id] {
            let phone = runtime.get_review_guide(id, false).await.unwrap();
            let phone_guide = phone.guide.as_ref().expect("phone guide");
            assert_eq!(
                Some(phone_guide.version_id.as_str()),
                mac_summary.readable_version_id.as_deref()
            );
            assert_eq!(phone_guide.version_id, mac_content.id);
            assert_eq!(phone_guide.markdown, mac_content.markdown);
            assert!(phone_guide.current, "the seeded guide is current");
            assert_eq!(
                phone
                    .findings
                    .as_ref()
                    .map(|findings| (findings.status_text.as_str(), findings.addendum_markdown.as_str())),
                mac_summary
                    .findings
                    .as_ref()
                    .map(|findings| (findings.status_text.as_str(), findings.addendum_markdown.as_str()))
            );
            let item = runtime.get_work_item(id).await.unwrap();
            assert!(item.review_guide.expect("WorkItem summary").current);
        }
    }

    #[tokio::test]
    async fn phone_serves_an_outdated_guide_marked_not_current() {
        let (state, _dir) = test_server_state();
        let (root, _) = boss_work_db::test_support::seed_published_guide(&state.work_db, 25);
        // A later capture moves the series to a newer comparison while the
        // published version stays readable.
        let mut packet = boss_work_db::test_support::review_guide_source_packet("base2", "head2");
        packet.canonical_pr_url = "https://github.com/acme/widget/pull/25".to_owned();
        packet.pr_number = 25;
        state
            .work_db
            .persist_pr_review_guide_source_capture(&root, 2, boss_work_db::PrSourceCaptureTrigger::Poller, &packet)
            .unwrap();
        let (runtime, _changes_tx, _watch_rx) = test_runtime(&state);
        let (mac_summary, mac_content) = mac_guide(&state, &root).await;

        let phone = runtime.get_review_guide(&root, false).await.unwrap();
        let guide = phone.guide.as_ref().expect("an outdated guide is still readable");
        assert!(!guide.current);
        assert_eq!(guide.markdown, mac_content.markdown);
        assert_eq!(
            Some(guide.version_id.as_str()),
            mac_summary.readable_version_id.as_deref()
        );

        let item = runtime.get_work_item(&root).await.unwrap();
        let summary = item.review_guide.expect("WorkItem summary");
        assert!(!summary.current);
        assert_eq!(Some(guide.version_id.as_str()), summary.readable_version_id.as_deref());
    }
}

/// The reaper's own rules are tested in `coordinator-instances`; this covers
/// the app adapter those rules run against: the real chat service, handoff
/// request and teardown.
#[cfg(test)]
mod secondary_idle_adapter_tests {
    use super::*;
    use crate::app::tests::test_server_state;
    use boss_engine_coordinator_chat::{
        ChatService, CredentialRedactor, GenerationStore, HostEndpoint, ServiceConfig, ServiceTuning,
    };
    use boss_engine_coordinator_chat_mock_host::{MockHost, session_established_records};
    use boss_work_db::{CoordinatorDriver, CoordinatorSpawnTarget};
    use std::os::unix::fs::PermissionsExt;

    const INSTANCE_ID: &str = "device:idle-adapter";
    const SPAWN_TOKEN: &str = "idle-adapter-token";

    /// A tmux that reports the recorded session as live until it is killed.
    fn install_fake_tmux(state: &ServerState, dir: &std::path::Path, session_name: &str) {
        let script = dir.join("fake-tmux");
        let killed = dir.join("killed");
        let body = format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
             *kill-session*) : > \"{killed}\" ;;\n\
             *list-sessions*) [ -f \"{killed}\" ] || printf '{session_name}\\t{SPAWN_TOKEN}\\n' ;;\n\
             *show-environment*) echo BOSS_SPAWN_TOKEN={SPAWN_TOKEN} ;;\n\
             *display-message*) echo 0 ;;\n\
             esac\n",
            killed = killed.display(),
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        *state.tmux.preflight.write().unwrap() =
            boss_engine_runtime::tmux_preflight::TmuxPreflight::ReadyUnknown { program: script };
    }

    async fn install_secondary(state: &Arc<ServerState>, dir: &std::path::Path) -> (ChatService, MockHost) {
        let session_name = boss_engine_runtime::coordinator_tmux::CoordinatorInstanceId::parse(INSTANCE_ID)
            .unwrap()
            .session_name();
        install_fake_tmux(state, dir, &session_name);
        let generation = GenerationStore::new(dir.join("chat")).create().unwrap();
        let host = MockHost::start(
            generation.dir(),
            generation.wire_path(),
            session_established_records("sess-idle"),
            false,
        );
        let service = ChatService::start(ServiceConfig {
            endpoint: HostEndpoint {
                socket_path: host.socket_path.clone(),
                peer_pid: std::process::id() as i32,
            },
            generation,
            redactor: CredentialRedactor::none(),
            tuning: ServiceTuning::default(),
        })
        .await
        .unwrap();
        wait_until_quiescent(&service).await;
        state
            .work_db
            .record_coordinator_tmux_spawn_intent_with_driver_for_instance(
                CoordinatorSpawnTarget {
                    instance_id: INSTANCE_ID,
                    session_name: &session_name,
                    spawn_token: SPAWN_TOKEN,
                },
                ("claude-sonnet-4", None),
                (CoordinatorDriver::Claude, None),
                boss_protocol::CoordinatorBackend::Chat,
                (Some(service.generation_id()), None, None),
            )
            .unwrap();
        state.set_live_coordinator_chat_service_for_instance(INSTANCE_ID, Some(service.clone()));
        (service, host)
    }

    async fn wait_until_quiescent(service: &ChatService) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !service.activity_snapshot().await.unwrap().is_quiescent() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("chat service must become quiescent");
    }

    fn write_handoff(state: &ServerState, body: &str) {
        state
            .work_db
            .set_coordinator_idle_reap_handoff(
                body,
                SPAWN_TOKEN,
                INSTANCE_ID,
                boss_engine_utils::epoch_time::now_epoch_secs(),
            )
            .unwrap();
        state.coordinator.handoff_written.notify_waiters();
    }

    #[tokio::test]
    async fn operator_message_during_the_handoff_keeps_the_secondary_running() {
        let (state, dir) = test_server_state();
        let (service, host) = install_secondary(&state, dir.path()).await;
        let timeout = boss_client_grpc::limits::ClientApiLimits::CALIBRATED.secondary_coordinator_idle_timeout;
        let due_after = timeout + Duration::from_secs(1);
        let spawn_sweep = |at: Instant| {
            let state = state.clone();
            tokio::spawn(async move { state.sweep_secondary_coordinator_idle(at).await })
        };

        let start = Instant::now();
        assert_eq!(state.sweep_secondary_coordinator_idle(start).await, 0);
        let sweep = spawn_sweep(start + due_after);
        let handoff_turn = host.wait_for_prompt_count(1).await[0].0;
        {
            // Holding the instance lock keeps the sweep from rechecking until
            // the handoff turn and the operator's turn have both finished.
            let lock = state.coordinator_instance_lock(INSTANCE_ID);
            let _guard = lock.lock().await;
            service
                .send_operator_message("one more thing".into(), "client-1".into())
                .await
                .unwrap();
            write_handoff(&state, "before the operator message");
            host.finish_prompt(handoff_turn);
            let operator_turn = host.wait_for_prompt_count(2).await[1].0;
            host.finish_prompt(operator_turn);
            wait_until_quiescent(&service).await;
        }
        assert_eq!(sweep.await.unwrap(), 0);
        assert!(state.live_coordinator_chat_service_for_instance(INSTANCE_ID).is_some());

        // With no further messages the next full window reaps it.
        let sweep = spawn_sweep(start + due_after + due_after);
        let handoff_turn = host.wait_for_prompt_count(3).await[2].0;
        write_handoff(&state, "after the operator message");
        host.finish_prompt(handoff_turn);
        assert_eq!(sweep.await.unwrap(), 1);
        assert!(state.live_coordinator_chat_service_for_instance(INSTANCE_ID).is_none());
    }
}
