//! Thin startup adapter from engine state to the independent client router.

use super::*;
use crate::app::review_guide::{ReviewGuideOpenObservation, record_review_guide_opened};
use boss_client_grpc::auth_interceptor::LocalPeerClass;
use boss_client_grpc::{
    BoardChange, BoardRuntime, BoardWriteCaller, ClientAnswerOwnerQuestionRequest, ClientAnswerOwnerQuestionResponse,
    ClientMergeWhenReadyRequest, ClientMergeWhenReadyResponse, ClientServer, ClientServerStart, EngineHealth,
    EngineStatus, NavigatorProductSnapshot, ProductSummary, RunningServer, board_service, document as client_document,
    review_guide as client_review_guide,
};
use boss_feature_flags::{
    CLIENT_ANSWER_OWNER_QUESTIONS_FLAG, CLIENT_MERGE_WHEN_READY_FLAG, CLIENT_OWNER_QUESTIONS_FLAG,
    CLIENT_REVIEW_GUIDE_FLAG, CLIENT_WORK_ITEM_DOCUMENT_FLAG, CLIENT_WORK_ITEM_SCREENSHOTS_FLAG,
};
use boss_work_db::{MAIN_COORDINATOR_INSTANCE_ID, WorkItemDocumentSource};

const BOARD_CHANGE_CHANNEL_CAPACITY: usize = 1024;

mod screenshots;

#[derive(Clone)]
struct AppBoardRuntime {
    state: Arc<ServerState>,
    auth: boss_client_auth::ClientAuthStore,
    merge_idempotency: Arc<crate::app::review::PhoneMergeIdempotencyStore>,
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

impl AppBoardRuntime {
    /// Name the item's document, and why it has no review guide. Both are
    /// facts about the chain root, so a revision shows its root's.
    fn attach_document(&self, item: &mut boss_client_grpc::ClientWorkItem, task: &boss_protocol::Task) {
        let root = if item.root_id == task.id {
            Ok(boss_protocol::WorkItem::Task(task.clone()))
        } else {
            self.state.work_db.get_work_item(&item.root_id)
        };
        let loaded = root.and_then(|root| {
            let source = self.state.work_db.work_item_document_source(&item.root_id)?;
            Ok((root, source))
        });
        match loaded {
            Ok((boss_protocol::WorkItem::Task(root) | boss_protocol::WorkItem::Chore(root), source)) => {
                client_document::attach_work_item_document(item, source.as_ref(), &root);
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(
                root_task_id = %item.root_id,
                work_item_id = %item.work_item_id,
                %error,
                "work item document unavailable for phone client"
            ),
        }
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
            let merge_facts = if runtime.state.feature_flags.is_enabled(CLIENT_MERGE_WHEN_READY_FLAG) {
                let root_ids: Vec<String> = tree
                    .tasks
                    .iter()
                    .chain(&tree.chores)
                    .filter(|task| task.navigator.as_deref().and_then(|nav| nav.root.as_ref()).is_some())
                    .map(|task| task.id.clone())
                    .collect();
                Some(
                    runtime
                        .state
                        .work_db
                        .load_board_merge_facts(&product_id, &root_ids)
                        .map_err(|error| {
                            tracing::error!(%error, product_id, "board merge facts load failed for client gRPC");
                            Box::new(boss_client_grpc::Status::internal("board projection is unavailable"))
                        })?,
                )
            } else {
                None
            };
            let owner_questions_by_root = if runtime.state.feature_flags.is_enabled(CLIENT_OWNER_QUESTIONS_FLAG) {
                boss_client_grpc::owner_questions::group_by_root(tree.tasks.iter().chain(&tree.chores))
            } else {
                std::collections::HashMap::new()
            };
            let cards = tree
                .tasks
                .iter()
                .chain(&tree.chores)
                .filter_map(|task| {
                    let summaries = owner_questions_by_root
                        .get(task.id.as_str())
                        .map(|family| family.summaries.as_slice())
                        .unwrap_or(&[]);
                    board_service::navigator_card_from_task_with_facts(task, true, merge_facts.as_ref(), summaries)
                })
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
            let owner_questions_enabled = runtime.state.feature_flags.is_enabled(CLIENT_OWNER_QUESTIONS_FLAG);
            let mut full_owner_questions = Vec::new();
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
                let summaries = if owner_questions_enabled {
                    let mut grouped =
                        boss_client_grpc::owner_questions::group_by_root(tree.tasks.iter().chain(&tree.chores));
                    let family_questions = grouped.remove(root_id).unwrap_or_default();
                    full_owner_questions = family_questions.full;
                    family_questions.summaries
                } else {
                    Vec::new()
                };
                let merge_facts = if runtime.state.feature_flags.is_enabled(CLIENT_MERGE_WHEN_READY_FLAG) {
                    runtime
                        .state
                        .work_db
                        .load_board_merge_facts(&task.product_id, &[root_id.to_owned()])
                        .ok()
                } else {
                    None
                };
                tree.tasks
                    .iter()
                    .chain(&tree.chores)
                    .find(|candidate| candidate.id == root_id)
                    .and_then(|root| {
                        board_service::navigator_card_from_task_with_facts(
                            root,
                            false,
                            merge_facts.as_ref(),
                            &summaries,
                        )
                    })
            });
            let mut item = board_service::work_item_from_task(&task, root_card);
            item.screenshots_available = runtime.screenshots_available(&task.id);
            if runtime
                .state
                .feature_flags
                .is_enabled(CLIENT_ANSWER_OWNER_QUESTIONS_FLAG)
            {
                for question in &mut full_owner_questions {
                    crate::app::review::overlay_answer_confirmations(&runtime.state.work_db, question);
                }
            } else {
                for question in &mut full_owner_questions {
                    question.answer_choices.clear();
                }
            }
            item.owner_questions = full_owner_questions;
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
            if runtime.state.feature_flags.is_enabled(CLIENT_WORK_ITEM_DOCUMENT_FLAG) {
                runtime.attach_document(&mut item, &task);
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

    async fn list_work_item_screenshots(
        &self,
        work_item_id: &str,
    ) -> Result<board_service::WorkItemScreenshotsList, Box<boss_client_grpc::Status>> {
        self.list_screenshots(work_item_id).await
    }

    async fn get_work_item_screenshot(
        &self,
        work_item_id: &str,
        screenshot_id: &str,
    ) -> Result<board_service::ScreenshotContent, Box<boss_client_grpc::Status>> {
        self.get_screenshot(work_item_id, screenshot_id).await
    }

    async fn get_work_item_document(&self, work_item_id: &str) -> Result<String, Box<boss_client_grpc::Status>> {
        if !self.state.feature_flags.is_enabled(CLIENT_WORK_ITEM_DOCUMENT_FLAG) {
            return Err(Box::new(boss_client_grpc::Status::unimplemented(
                "work-item-document/1 is not available",
            )));
        }
        let state = self.state.clone();
        let id = work_item_id.to_owned();
        let source = tokio::task::spawn_blocking(move || state.work_db.work_item_document_source(&id))
            .await
            .map_err(|error| Box::new(boss_client_grpc::Status::internal(error.to_string())))?
            .map_err(|error| {
                tracing::error!(%error, work_item_id, "failed to resolve work item document");
                Box::new(boss_client_grpc::Status::internal("work item storage is unavailable"))
            })?;
        match source {
            None => Err(client_document::no_document(work_item_id)),
            Some(WorkItemDocumentSource::Broken { reason }) => {
                tracing::warn!(work_item_id, %reason, "work item document link is broken");
                Err(client_document::unreadable(
                    "This item has a document, but no repository is set to read it from.",
                ))
            }
            Some(WorkItemDocumentSource::Resolved {
                repo_remote_url,
                path,
                git_ref,
            }) => self
                .state
                .design_docs
                .read_markdown_doc_uncached(&repo_remote_url, &path, &git_ref)
                .await
                .map_err(client_document::unreadable),
        }
    }

    async fn merge_when_ready(
        &self,
        caller: BoardWriteCaller,
        request: ClientMergeWhenReadyRequest,
    ) -> Result<ClientMergeWhenReadyResponse, Box<boss_client_grpc::Status>> {
        if !self.state.feature_flags.is_enabled(CLIENT_MERGE_WHEN_READY_FLAG) {
            return Err(Box::new(boss_client_grpc::Status::unimplemented(
                "merge-when-ready/1 is not available",
            )));
        }
        let caller_scope = match &caller {
            BoardWriteCaller::PairedDevice { device_id } => format!("device:{device_id}"),
            BoardWriteCaller::LocalOperator { .. } => "local_operator".to_owned(),
        };
        let state = self.state.clone();
        let auth = self.auth.clone();
        let request_for_run = request.clone();
        self.merge_idempotency
            .execute(caller_scope, &request, move || async move {
                crate::app::review::execute_phone_merge_when_ready(&state, &auth, caller, request_for_run).await
            })
            .await
    }

    async fn answer_owner_question(
        &self,
        caller: BoardWriteCaller,
        request: ClientAnswerOwnerQuestionRequest,
    ) -> Result<ClientAnswerOwnerQuestionResponse, Box<boss_client_grpc::Status>> {
        if !self.state.feature_flags.is_enabled(CLIENT_ANSWER_OWNER_QUESTIONS_FLAG) {
            return Err(Box::new(boss_client_grpc::Status::unimplemented(
                "answer-owner-questions/1 is not available",
            )));
        }
        crate::app::review::execute_phone_answer_owner_question(&self.state, caller, request).await
    }

    async fn list_attachments(
        &self,
        work_item_id: Option<&str>,
    ) -> Result<boss_client_grpc::ClientAttachments, Box<boss_client_grpc::Status>> {
        let runtime = self.clone();
        let work_item_id = work_item_id.map(str::to_owned);
        tokio::task::spawn_blocking(move || {
            let db = runtime.state.work_db.query_connection().map_err(|error| {
                tracing::error!(%error, "failed to open read connection for list_attachments");
                Box::new(boss_client_grpc::Status::internal("work database is unavailable"))
            })?;
            let attachments = match work_item_id {
                Some(ref_id) => {
                    let resolved_id = boss_client_operator::resolve_work_item_strict(&db, &ref_id)?;
                    db.list_work_attachments_for_work_item(&resolved_id).map_err(|error| {
                        tracing::error!(%error, work_item_id = %resolved_id, "failed to list attachments");
                        Box::new(boss_client_grpc::Status::internal("listing attachments failed"))
                    })?
                }
                None => db.list_all_work_attachments().map_err(|error| {
                    tracing::error!(%error, "failed to list all attachments");
                    Box::new(boss_client_grpc::Status::internal("listing attachments failed"))
                })?,
            };
            Ok(boss_client_grpc::ClientAttachments {
                attachments: attachments.iter().map(board_service::attachment_to_proto).collect(),
                next_offset: None,
            })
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
        auth: auth.clone(),
        merge_idempotency: Arc::new(crate::app::review::PhoneMergeIdempotencyStore::default()),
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
            auth: boss_client_auth::ClientAuthStore::open((*state.work_db).clone()).unwrap(),
            merge_idempotency: Arc::new(crate::app::review::PhoneMergeIdempotencyStore::default()),
            changes_tx: changes_tx.clone(),
            watch_tx,
        });
        (runtime, changes_tx, watch_rx)
    }

    fn store_screenshot(
        state: &Arc<ServerState>,
        work_item_id: &str,
        caption: &str,
        bytes: &[u8],
        write_blob: bool,
    ) -> boss_protocol::WorkAttachment {
        use boss_engine_attachments::IngestedImage;
        use boss_protocol::AttachmentMediaType;
        let content_digest = boss_engine_attachments::store::digest_hex(bytes);
        if write_blob {
            state
                .attachment_store
                .write_blob(&content_digest, AttachmentMediaType::Png, bytes)
                .unwrap();
        }
        let image = IngestedImage {
            content_digest,
            media_type: AttachmentMediaType::Png,
            pixel_width: 900,
            pixel_height: 1600,
            size_bytes: bytes.len() as u64,
            source_name: "evidence.png".to_owned(),
        };
        state
            .work_db
            .submit_work_attachment(boss_work_db::SubmitAttachmentInput {
                execution_id: "exec-screenshot-test",
                work_item_id,
                image: &image,
                caption,
            })
            .unwrap()
            .unwrap()
            .attachment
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
    async fn list_attachments_returns_all_scoped_by_short_id_and_rejects_unknown_ref() {
        let (state, _dir) = test_server_state();
        let product_id = boss_work_db::test_support::create_product(&state.work_db);
        let task_a = state
            .work_db
            .fixture_task(
                boss_work_db::CreateTaskInput::builder()
                    .product_id(product_id.clone())
                    .name("Task A")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let task_b = state
            .work_db
            .fixture_task(
                boss_work_db::CreateTaskInput::builder()
                    .product_id(product_id)
                    .name("Task B")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let exec_a = state
            .work_db
            .create_execution(
                boss_work_db::CreateExecutionInput::builder()
                    .work_item_id(task_a.id.clone())
                    .kind(boss_protocol::ExecutionKind::TaskImplementation)
                    .status(boss_protocol::ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        let exec_b = state
            .work_db
            .create_execution(
                boss_work_db::CreateExecutionInput::builder()
                    .work_item_id(task_b.id.clone())
                    .kind(boss_protocol::ExecutionKind::TaskImplementation)
                    .status(boss_protocol::ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        let conn = state.work_db.connect().unwrap();
        for (id, exec_id, task_id, created_at) in [
            ("atc_app_1", &exec_a.id, &task_a.id, "1700000001"),
            ("atc_app_2", &exec_b.id, &task_b.id, "1700000002"),
        ] {
            conn.execute(
                "INSERT INTO work_attachments (
                     id, execution_id, work_item_id, caption, content_digest,
                     media_type, pixel_width, pixel_height, size_bytes, source_name,
                     created_at, reclaimed_at
                 ) VALUES (?1, ?2, ?3, 'shot', 'digest', 'png', 640, 480, 1024, 'shot.png', ?4, NULL)",
                rusqlite::params![id, exec_id, task_id, created_at],
            )
            .unwrap();
        }
        drop(conn);

        let (runtime, _changes_tx, _watch_rx) = test_runtime(&state);
        let all = runtime.list_attachments(None).await.unwrap();
        assert_eq!(all.attachments.len(), 2);

        let short_id = format!("T{}", task_a.short_id);
        let scoped = runtime.list_attachments(Some(&short_id)).await.unwrap();
        assert_eq!(scoped.attachments.len(), 1);
        assert_eq!(scoped.attachments[0].id, "atc_app_1");
        assert_eq!(scoped.attachments[0].work_item_id, task_a.id);

        let err = runtime.list_attachments(Some("task_does_not_exist")).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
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
    async fn phone_document_is_named_on_the_item_and_fetched_fresh_on_each_read() {
        use boss_work_db::test_support::{create_active_chore, create_product};
        let source = boss_rpc_work_catalog::design_docs::test_source::FakeSource::new();
        let (state, _dir) = crate::app::tests::test_server_state_with_overrides(
            ServerStateOverrides::builder()
                .design_docs(Arc::new(boss_engine_design_docs::DesignDocsService::with_source(
                    source.clone(),
                )))
                .build(),
        );
        let (runtime, _changes_tx, _watch_rx) = test_runtime(&state);
        let product_id = create_product(&state.work_db);
        let plain = create_active_chore(&state.work_db, &product_id, "no document");
        let chore = create_active_chore(&state.work_db, &product_id, "writes a document");
        state
            .work_db
            .set_task_doc_pointer(&chore, None, Some("boss/exec_x"), Some("docs/a.md"))
            .unwrap();

        let item = runtime.get_work_item(&chore).await.unwrap();
        assert_eq!(item.document.expect("document").path, "docs/a.md");
        assert_eq!(runtime.get_work_item_document(&chore).await.unwrap(), "# doc");
        assert_eq!(runtime.get_work_item_document(&chore).await.unwrap(), "# doc");
        assert_eq!(source.blob_calls.load(std::sync::atomic::Ordering::SeqCst), 2);

        assert_eq!(runtime.get_work_item(&plain).await.unwrap().document, None);
        for id in [plain.as_str(), product_id.as_str(), "task_missing"] {
            let status = runtime.get_work_item_document(id).await.unwrap_err();
            assert_eq!(status.code(), tonic::Code::NotFound, "{id}");
        }

        state.feature_flags.set(CLIENT_WORK_ITEM_DOCUMENT_FLAG, false).unwrap();
        assert_eq!(runtime.get_work_item(&chore).await.unwrap().document, None);
        let status = runtime.get_work_item_document(&chore).await.unwrap_err();
        assert_eq!(status.code(), tonic::Code::Unimplemented);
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
    #[tokio::test]
    async fn screenshot_list_and_fetch_cover_revision_family_and_refuse_outside_images() {
        use std::io::Read;

        use boss_work_db::{CreateRevisionInput, FakePrStateChecker, PrOpenState, WorkItemPatch};

        let (state, _dir) = test_server_state();
        let (runtime, _changes_tx, _watch_rx) = test_runtime(&state);
        let product_id = boss_work_db::test_support::create_product(&state.work_db);
        let root = boss_work_db::test_support::create_active_chore(&state.work_db, &product_id, "root");
        state
            .work_db
            .update_work_item(
                &root,
                WorkItemPatch {
                    status: Some("in_review".into()),
                    pr_url: Some("https://github.com/spinyfin/mono/pull/4999".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let revision = state
            .work_db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&root)
                    .description("screenshot revision")
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
        let other = boss_work_db::test_support::create_active_chore(&state.work_db, &product_id, "other");
        let empty = boss_work_db::test_support::create_active_chore(&state.work_db, &product_id, "empty");

        let empty_list = runtime.list_work_item_screenshots(&empty).await.unwrap();
        assert_eq!(empty_list.root_id, empty);
        assert_eq!(empty_list.current_revision_seq, Some(0));
        assert!(empty_list.screenshots.is_empty());
        assert!(!runtime.get_work_item(&empty).await.unwrap().screenshots_available);

        let root_bytes = b"root screenshot bytes";
        let revision_bytes = b"revision screenshot bytes";
        let root_attachment = store_screenshot(&state, &root, "Before", root_bytes, true);
        let revision_attachment = store_screenshot(&state, &revision.id, "After", revision_bytes, true);
        let other_attachment = store_screenshot(&state, &other, "Other task", b"other", true);
        let missing_attachment = store_screenshot(&state, &root, "Missing", b"missing", false);

        let list = runtime.list_work_item_screenshots(&root).await.unwrap();
        assert_eq!(list.root_id, root);
        // Revision has not run yet (todo), so current revision is still the root (0).
        assert_eq!(list.current_revision_seq, Some(0));
        let screenshots = list.screenshots;
        let listed: std::collections::HashMap<_, _> = screenshots
            .iter()
            .map(|shot| (shot.screenshot_id.as_str(), shot))
            .collect();
        assert_eq!(listed.len(), 3);
        assert_eq!(listed[root_attachment.id.as_str()].work_item_id, root);
        assert_eq!(listed[revision_attachment.id.as_str()].work_item_id, revision.id);
        assert_eq!(listed[revision_attachment.id.as_str()].revision_seq, Some(1));

        // A revision id resolves the same family and order.
        let from_revision_list = runtime.list_work_item_screenshots(&revision.id).await.unwrap();
        assert_eq!(from_revision_list.root_id, root);
        assert_eq!(from_revision_list.current_revision_seq, Some(0));
        let from_revision = from_revision_list.screenshots;
        assert_eq!(
            from_revision
                .iter()
                .map(|shot| shot.screenshot_id.as_str())
                .collect::<Vec<_>>(),
            screenshots
                .iter()
                .map(|shot| shot.screenshot_id.as_str())
                .collect::<Vec<_>>()
        );

        // The root may fetch a revision's bytes, but not another task's row.
        let content = runtime
            .get_work_item_screenshot(&root, &revision_attachment.id)
            .await
            .unwrap();
        assert_eq!(content.screenshot.work_item_id, revision.id);
        let mut bytes = Vec::new();
        content.reader.take(u64::MAX).read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, revision_bytes);

        let wrong_family = runtime
            .get_work_item_screenshot(&root, &other_attachment.id)
            .await
            .unwrap_err();
        assert_eq!(wrong_family.code(), tonic::Code::NotFound);
        let unknown = runtime
            .get_work_item_screenshot(&root, "atc_unknown")
            .await
            .unwrap_err();
        assert_eq!(unknown.code(), tonic::Code::NotFound);
        let missing = runtime
            .get_work_item_screenshot(&root, &missing_attachment.id)
            .await
            .unwrap_err();
        assert_eq!(missing.code(), tonic::Code::NotFound);

        // Retention tombstones stay listable and carry their actual date.
        state
            .work_db
            .mark_attachments_reclaimed(std::slice::from_ref(&revision_attachment.id))
            .unwrap();
        let after_reclaim = runtime.list_work_item_screenshots(&root).await.unwrap().screenshots;
        let reclaimed = after_reclaim
            .iter()
            .find(|shot| shot.screenshot_id == revision_attachment.id)
            .unwrap();
        assert!(reclaimed.reclaimed_at.is_some());
        let removed = runtime
            .get_work_item_screenshot(&root, &revision_attachment.id)
            .await
            .unwrap_err();
        assert_eq!(removed.code(), tonic::Code::FailedPrecondition);

        let item = runtime.get_work_item(&root).await.unwrap();
        assert!(item.screenshots_available);
    }

    #[tokio::test]
    async fn screenshots_are_hidden_and_refused_when_the_flag_is_off() {
        let (state, _dir) = test_server_state();
        let (runtime, _changes_tx, _watch_rx) = test_runtime(&state);
        let product_id = boss_work_db::test_support::create_product(&state.work_db);
        let root = boss_work_db::test_support::create_active_chore(&state.work_db, &product_id, "root");
        let attachment = store_screenshot(&state, &root, "Before", b"bytes", true);
        state
            .feature_flags
            .set(boss_feature_flags::CLIENT_WORK_ITEM_SCREENSHOTS_FLAG, false)
            .unwrap();

        let item = runtime.get_work_item(&root).await.unwrap();
        assert!(!item.screenshots_available);
        assert_eq!(
            runtime.list_work_item_screenshots(&root).await.unwrap_err().code(),
            tonic::Code::Unimplemented
        );
        assert_eq!(
            runtime
                .get_work_item_screenshot(&root, &attachment.id)
                .await
                .unwrap_err()
                .code(),
            tonic::Code::Unimplemented
        );
    }
}

#[cfg(test)]
mod phone_merge_tests {
    use super::*;
    use crate::app::tests::{make_session_sink, test_server_state_with_overrides};
    use crate::app::{Dispatch, FrontendEvent, FrontendRequest, ServerStateOverrides};
    use boss_client_auth::RedeemInviteInput;
    use boss_client_grpc::{ClientMergeOutcome, ClientMergeRefusalReason};
    use boss_engine_runtime::merge_when_ready::{DirectMergeExecutor, DirectMergeSuccess, MergeFailure};
    use boss_engine_runtime::test_support::{create_test_chore_manual, create_test_product_with_repo};
    use boss_work_db::{
        CreateRevisionInput, FakePrStateChecker, PrOpenState, PrPollStateInput, TrunkMergeIntentInsertInput,
        WorkDbTestCreators, WorkItemPatch,
    };
    use std::collections::BTreeSet;
    use std::sync::Mutex as StdMutex;

    enum ScriptedDirectReply {
        Success(String),
        Failure(MergeFailure),
    }

    #[derive(Default)]
    struct ScriptedDirectMergeExecutor {
        calls: StdMutex<Vec<(String, Option<String>)>>,
        next_reply: StdMutex<Option<ScriptedDirectReply>>,
        hold_gate: Option<Arc<tokio::sync::Notify>>,
        entered: Option<Arc<tokio::sync::Notify>>,
    }

    impl ScriptedDirectMergeExecutor {
        fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        fn set_next_success(&self, head: &str) {
            *self.next_reply.lock().unwrap() = Some(ScriptedDirectReply::Success(head.to_owned()));
        }

        fn set_next_failure(&self, failure: MergeFailure) {
            *self.next_reply.lock().unwrap() = Some(ScriptedDirectReply::Failure(failure));
        }

        fn call_count(&self) -> usize {
            self.calls.lock().unwrap().len()
        }

        fn take_calls(&self) -> Vec<(String, Option<String>)> {
            std::mem::take(&mut *self.calls.lock().unwrap())
        }
    }

    #[async_trait::async_trait]
    impl DirectMergeExecutor for ScriptedDirectMergeExecutor {
        async fn execute(&self, pr_url: &str) -> anyhow::Result<DirectMergeSuccess> {
            self.execute_matching_head(pr_url, None).await
        }

        async fn execute_matching_head(
            &self,
            pr_url: &str,
            expected_head_sha: Option<&str>,
        ) -> anyhow::Result<DirectMergeSuccess> {
            self.calls
                .lock()
                .unwrap()
                .push((pr_url.to_owned(), expected_head_sha.map(str::to_owned)));
            if let Some(entered) = &self.entered {
                entered.notify_one();
            }
            if let Some(gate) = &self.hold_gate {
                gate.notified().await;
            }
            let scripted = self.next_reply.lock().unwrap().take();
            match scripted {
                Some(ScriptedDirectReply::Success(head_sha)) => Ok(DirectMergeSuccess { head_sha }),
                Some(ScriptedDirectReply::Failure(failure)) => Err(failure.into()),
                None => Ok(DirectMergeSuccess {
                    head_sha: expected_head_sha.unwrap_or("sha-default").to_owned(),
                }),
            }
        }

        async fn disarm(&self, _pr_url: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn setup_runtime_with_executor(
        executor: Arc<ScriptedDirectMergeExecutor>,
    ) -> (Arc<ServerState>, Arc<AppBoardRuntime>, tempfile::TempDir) {
        let (state, dir) = test_server_state_with_overrides(ServerStateOverrides {
            direct_merge_executor: Some(executor),
            merge_probe: Some(Arc::new(PhoneHeadProbe {
                head: Some("sha-repair"),
            })),
            ..Default::default()
        });
        let (changes_tx, _) = tokio::sync::broadcast::channel(BOARD_CHANGE_CHANNEL_CAPACITY);
        let (watch_tx, _watch_rx) = tokio::sync::mpsc::unbounded_channel();
        let runtime = Arc::new(AppBoardRuntime {
            state: state.clone(),
            auth: boss_client_auth::ClientAuthStore::open((*state.work_db).clone()).unwrap(),
            merge_idempotency: Arc::new(crate::app::review::PhoneMergeIdempotencyStore::default()),
            changes_tx,
            watch_tx,
        });
        (state, runtime, dir)
    }

    fn pair_ios_caller(runtime: &AppBoardRuntime) -> BoardWriteCaller {
        let invite = runtime.auth.create_invite("Test iPhone", 1_700_000_000).unwrap();
        let redeemed = runtime
            .auth
            .redeem_invite(
                &RedeemInviteInput::builder()
                    .invite_secret(invite.secret)
                    .device_name("Test iPhone")
                    .platform("ios")
                    .client_version("1.0.0")
                    .build(),
                1_700_000_001,
            )
            .unwrap();
        let boss_client_auth::RedeemInviteResult::Redeemed { device, .. } = redeemed else {
            panic!("expected redeemed device");
        };
        BoardWriteCaller::PairedDevice {
            device_id: device.device_id,
        }
    }

    fn seed_ready_chore(db: &boss_work_db::WorkDb, product_id: &str, pr_num: u32, head_sha: Option<&str>) -> String {
        let pr_url = format!("https://github.com/spinyfin/mono/pull/{pr_num}");
        let chore = create_test_chore_manual(db, product_id.to_owned(), format!("Ready chore {pr_num}"));
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(pr_url),
                ..Default::default()
            },
        )
        .unwrap();
        if let Some(sha) = head_sha {
            db.update_task_pr_poll_state(
                &chore.id,
                PrPollStateInput {
                    caller: "phone_merge_test",
                    ci_required_state: "success",
                    review_required_state: "approved",
                    pr_mergeable_state: "mergeable",
                    pr_head_sha: Some(sha),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        chore.id
    }

    async fn mac_merge(state: &Arc<ServerState>, work_item_id: &str) -> FrontendEvent {
        let sink = make_session_sink();
        let ctx = Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .session_id("mac-session")
            .request_id("mac-req-1")
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build();
        crate::app::review::handle_merge_when_ready(
            ctx,
            FrontendRequest::MergeWhenReady {
                work_item_id: work_item_id.to_owned(),
                confirmed_revisions: Vec::new(),
                design_plan_consent: None,
            },
        )
        .await;
        sink.next().await.expect("Mac merge handler must reply").payload
    }

    /// Compile-time exhaustive classifier ensuring every non-Unspecified
    /// `ClientMergeRefusalReason` variant is named and verified.
    fn refusal_bucket(reason: ClientMergeRefusalReason) -> Option<&'static str> {
        match reason {
            ClientMergeRefusalReason::Unspecified => None,
            ClientMergeRefusalReason::HeadChanged => Some("head_changed"),
            ClientMergeRefusalReason::HeadUnknown => Some("head_unknown"),
            ClientMergeRefusalReason::NoPullRequest => Some("no_pull_request"),
            ClientMergeRefusalReason::NotInReview => Some("not_in_review"),
            ClientMergeRefusalReason::Parked => Some("parked"),
            ClientMergeRefusalReason::ChangesRequested => Some("changes_requested"),
            ClientMergeRefusalReason::ReviewFindings => Some("review_findings"),
            ClientMergeRefusalReason::OpenQuestion => Some("open_question"),
            ClientMergeRefusalReason::DeletionSignoff => Some("deletion_signoff"),
            ClientMergeRefusalReason::PrerequisitePending => Some("prerequisite_pending"),
            ClientMergeRefusalReason::ChecksFailing => Some("checks_failing"),
            ClientMergeRefusalReason::OpenRevisions => Some("open_revisions"),
            ClientMergeRefusalReason::PlanApprovalRequired => Some("plan_approval_required"),
            ClientMergeRefusalReason::ConflictMaintenanceDisabled => Some("conflict_maintenance_disabled"),
            ClientMergeRefusalReason::PrClosed => Some("pr_closed"),
            ClientMergeRefusalReason::QueueWithdrawalPending => Some("queue_withdrawal_pending"),
            ClientMergeRefusalReason::MergeMechanismUnavailable => Some("merge_mechanism_unavailable"),
            ClientMergeRefusalReason::GithubRefused => Some("github_refused"),
            ClientMergeRefusalReason::RepairInProgress => Some("repair_in_progress"),
        }
    }

    struct PhoneHeadProbe {
        head: Option<&'static str>,
    }

    #[async_trait::async_trait]
    impl boss_engine_merge_poller::MergeProbe for PhoneHeadProbe {
        async fn probe(&self, pr_url: &str) -> anyhow::Result<boss_engine_merge_poller::PrLifecycleProbe> {
            use boss_engine_merge_poller::{PrLifecycleProbe, PrLifecycleState};
            let head = self.head.ok_or_else(|| anyhow::anyhow!("probe unavailable"))?;
            Ok(PrLifecycleProbe::builder()
                .url(pr_url)
                .state(PrLifecycleState::Open(boss_engine_merge_poller::OpenPrStatus::clean()))
                .head_ref_oid(head)
                .review(boss_engine_merge_poller::PrReviewState::Approved { reviewers: Vec::new() })
                .labels(Vec::new())
                .build())
        }
        async fn is_pr_behind_base(
            &self,
            _pr_url: &str,
            _probe: &boss_engine_merge_poller::PrLifecycleProbe,
        ) -> anyhow::Result<bool> {
            Ok(true)
        }
    }

    #[tokio::test]
    async fn phone_merge_trunk_checks_live_head_before_recording_even_with_standing_intent() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        for known_conflict in [false, true] {
            for (cached, live, standing, expected_reason) in [
                (
                    "old-head",
                    Some("new-head"),
                    false,
                    ClientMergeRefusalReason::HeadChanged,
                ),
                (
                    "new-head",
                    Some("new-head"),
                    true,
                    ClientMergeRefusalReason::HeadChanged,
                ),
                (
                    "old-head",
                    Some("new-head"),
                    true,
                    ClientMergeRefusalReason::HeadChanged,
                ),
                ("old-head", None, false, ClientMergeRefusalReason::HeadUnknown),
            ] {
                let queue = MockServer::start().await;
                Mock::given(method("POST"))
                    .respond_with(ResponseTemplate::new(200))
                    .expect(0)
                    .mount(&queue)
                    .await;
                let trunk_client = boss_trunk_client::TrunkClient::new(
                    Arc::new(boss_trunk_client::StaticTokenProvider::new("fake-token")),
                    boss_trunk_client::CallConfig::new(std::time::Duration::from_secs(5)).with_base_url(queue.uri()),
                );
                let (state, _dir) = test_server_state_with_overrides(ServerStateOverrides {
                    trunk_client: Some(trunk_client),
                    merge_probe: Some(Arc::new(PhoneHeadProbe { head: live })),
                    ..Default::default()
                });
                let (changes_tx, _) = tokio::sync::broadcast::channel(BOARD_CHANGE_CHANNEL_CAPACITY);
                let (watch_tx, _) = tokio::sync::mpsc::unbounded_channel();
                let runtime = AppBoardRuntime {
                    auth: boss_client_auth::ClientAuthStore::open((*state.work_db).clone()).unwrap(),
                    state: state.clone(),
                    merge_idempotency: Arc::default(),
                    changes_tx,
                    watch_tx,
                };
                let product = create_test_product_with_repo(
                    &state.work_db,
                    "trunk-head",
                    Some("git@github.com:spinyfin/mono.git"),
                );
                state
                    .work_db
                    .set_product_merge_mechanism(&product.id, Some("trunk_queue"))
                    .unwrap();
                let root = seed_ready_chore(&state.work_db, &product.id, 450, Some(cached));
                if known_conflict {
                    state
                        .work_db
                        .update_task_pr_poll_state(
                            &root,
                            PrPollStateInput {
                                caller: "phone_merge_test",
                                ci_required_state: "success",
                                review_required_state: "approved",
                                pr_mergeable_state: "conflicting",
                                pr_head_sha: Some(cached),
                                ..Default::default()
                            },
                        )
                        .unwrap();
                }
                let pr = "https://github.com/spinyfin/mono/pull/450";
                state
                    .work_db
                    .record_draft_pr_intent_for_execution(&root, false, None, Some("feature"))
                    .unwrap();
                if standing {
                    state.work_db.record_merge_intent(&root, pr, Some("old-head")).unwrap();
                }
                let response = runtime
                    .merge_when_ready(
                        pair_ios_caller(&runtime),
                        ClientMergeWhenReadyRequest {
                            work_item_id: root.clone(),
                            client_request_id: "trunk-head".into(),
                            expected_head_sha: "old-head".into(),
                        },
                    )
                    .await
                    .unwrap();
                assert_eq!(response.outcome, i32::from(ClientMergeOutcome::Refused));
                assert_eq!(response.refusal_reason, i32::from(expected_reason));
                assert!(state.work_db.get_active_trunk_merge_intent(&root).unwrap().is_none());
                queue.verify().await;
            }
        }
    }

    #[tokio::test]
    async fn phone_merge_continuation_adopted_head_is_still_the_same_request() {
        let executor = ScriptedDirectMergeExecutor::new();
        let (state, runtime, _dir) = setup_runtime_with_executor(executor.clone());
        let product =
            create_test_product_with_repo(&state.work_db, "adopted-head", Some("git@github.com:spinyfin/mono.git"));
        let root = seed_ready_chore(&state.work_db, &product.id, 453, Some("adopted-head"));
        let intent = state
            .work_db
            .record_merge_intent(
                &root,
                "https://github.com/spinyfin/mono/pull/453",
                Some("approved-head"),
            )
            .unwrap();
        state
            .work_db
            .record_merge_intent_rearm(&intent.id, "adopted-head")
            .unwrap();
        let response = runtime
            .merge_when_ready(
                pair_ios_caller(&runtime),
                ClientMergeWhenReadyRequest {
                    work_item_id: root,
                    client_request_id: "adopted".into(),
                    expected_head_sha: "adopted-head".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(response.outcome, i32::from(ClientMergeOutcome::AlreadyRequested));
        assert_eq!(executor.call_count(), 0);
    }

    #[tokio::test]
    async fn phone_merge_mac_repeats_rearm_and_stale_phone_intents_refuse() {
        let executor = ScriptedDirectMergeExecutor::new();
        let (state, runtime, _dir) = setup_runtime_with_executor(executor.clone());
        let product =
            create_test_product_with_repo(&state.work_db, "repeat-head", Some("git@github.com:spinyfin/mono.git"));
        let root = seed_ready_chore(&state.work_db, &product.id, 451, Some("old-head"));
        for _ in 0..2 {
            assert!(matches!(
                mac_merge(&state, &root).await,
                FrontendEvent::MergeWhenReadyAccepted { .. }
            ));
        }
        assert_eq!(executor.call_count(), 2);
        seed_ready_head(&state, &root, "new-head");
        let response = runtime
            .merge_when_ready(
                pair_ios_caller(&runtime),
                ClientMergeWhenReadyRequest {
                    work_item_id: root.clone(),
                    client_request_id: "stale-head".into(),
                    expected_head_sha: "old-head".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            response.refusal_reason,
            i32::from(ClientMergeRefusalReason::HeadChanged)
        );
        assert_eq!(response.outcome, i32::from(ClientMergeOutcome::Refused));
        assert_eq!(executor.call_count(), 2);
        executor.set_next_failure(MergeFailure::HeadChanged);
        let new_head_request = runtime
            .merge_when_ready(
                pair_ios_caller(&runtime),
                ClientMergeWhenReadyRequest {
                    work_item_id: root,
                    client_request_id: "new-head".into(),
                    expected_head_sha: "new-head".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(new_head_request.outcome, i32::from(ClientMergeOutcome::Refused));
        assert_eq!(
            new_head_request.refusal_reason,
            i32::from(ClientMergeRefusalReason::HeadChanged)
        );
        assert_eq!(executor.call_count(), 3);
    }

    fn seed_ready_head(state: &ServerState, root: &str, head: &str) {
        state
            .work_db
            .update_task_pr_poll_state(
                root,
                PrPollStateInput {
                    caller: "phone_merge_test",
                    ci_required_state: "success",
                    review_required_state: "approved",
                    pr_mergeable_state: "mergeable",
                    pr_head_sha: Some(head),
                    ..Default::default()
                },
            )
            .unwrap();
    }

    #[tokio::test]
    async fn phone_merge_cancelled_rpc_retries_without_a_second_direct_execution() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let entered = Arc::new(tokio::sync::Notify::new());
        let executor = Arc::new(ScriptedDirectMergeExecutor {
            entered: Some(entered.clone()),
            hold_gate: Some(gate.clone()),
            ..Default::default()
        });
        let (state, runtime, _dir) = setup_runtime_with_executor(executor.clone());
        let product = create_test_product_with_repo(
            &state.work_db,
            "cancelled-rpc",
            Some("git@github.com:spinyfin/mono.git"),
        );
        let root = seed_ready_chore(&state.work_db, &product.id, 452, Some("head"));
        let caller = pair_ios_caller(&runtime);
        let request = ClientMergeWhenReadyRequest {
            work_item_id: root,
            client_request_id: "cancelled".into(),
            expected_head_sha: "head".into(),
        };
        let first = {
            let runtime = runtime.clone();
            let caller = caller.clone();
            let request = request.clone();
            tokio::spawn(async move { runtime.merge_when_ready(caller, request).await })
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        gate.notify_one();
        let retried = runtime.merge_when_ready(caller.clone(), request.clone()).await.unwrap();
        let replayed = runtime.merge_when_ready(caller, request).await.unwrap();
        assert_eq!(retried, replayed);
        assert_eq!(retried.outcome, i32::from(ClientMergeOutcome::Accepted));
        assert_eq!(executor.call_count(), 1);
    }

    #[tokio::test]
    async fn phone_merge_unknown_and_non_task_items_return_not_found() {
        let executor = ScriptedDirectMergeExecutor::new();
        let (state, runtime, _dir) = setup_runtime_with_executor(executor.clone());
        let caller = pair_ios_caller(&runtime);
        let product = create_test_product_with_repo(
            &state.work_db,
            "not-found-prod",
            Some("git@github.com:spinyfin/mono.git"),
        );

        for (idx, bad_id) in ["nope", "task_missing", product.id.as_str(), "cmt_missing"]
            .into_iter()
            .enumerate()
        {
            let err = runtime
                .merge_when_ready(
                    caller.clone(),
                    ClientMergeWhenReadyRequest {
                        work_item_id: bad_id.into(),
                        client_request_id: format!("nf-{idx}"),
                        expected_head_sha: "sha-1".into(),
                    },
                )
                .await
                .unwrap_err();
            assert_eq!(err.code(), tonic::Code::NotFound, "expected NOT_FOUND for {bad_id}");
        }
        assert_eq!(executor.call_count(), 0);
    }

    #[tokio::test]
    async fn phone_merge_kill_switch_off_returns_unimplemented_and_leaves_mac_unaffected() {
        let executor = ScriptedDirectMergeExecutor::new();
        let (state, runtime, _dir) = setup_runtime_with_executor(executor.clone());
        let caller = pair_ios_caller(&runtime);
        let product = create_test_product_with_repo(
            &state.work_db,
            "flag-off-prod",
            Some("git@github.com:spinyfin/mono.git"),
        );
        let task_id = seed_ready_chore(&state.work_db, &product.id, 101, Some("sha-flag"));

        state.feature_flags.set(CLIENT_MERGE_WHEN_READY_FLAG, false).unwrap();

        let err = runtime
            .merge_when_ready(
                caller,
                ClientMergeWhenReadyRequest {
                    work_item_id: task_id.clone(),
                    client_request_id: "req-flag-off".into(),
                    expected_head_sha: "sha-flag".into(),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unimplemented);
        assert_eq!(executor.call_count(), 0);

        let snap = runtime.load_navigator_snapshot(&product.id).await.unwrap();
        assert!(snap.cards.iter().all(|c| c.merge.is_none()));
        let item = runtime.get_work_item(&task_id).await.unwrap();
        assert!(item.card.unwrap().merge.is_none());

        // Mac path remains completely unaffected by the phone kill switch.
        let mac_reply = mac_merge(&state, &task_id).await;
        assert!(matches!(mac_reply, FrontendEvent::MergeWhenReadyAccepted { .. }));
        assert_eq!(executor.call_count(), 1);
    }

    #[tokio::test]
    async fn phone_merge_covers_every_typed_refusal_reason_and_merges_nothing() {
        let executor = ScriptedDirectMergeExecutor::new();
        let (state, runtime, _dir) = setup_runtime_with_executor(executor.clone());
        let caller = pair_ios_caller(&runtime);
        let product = create_test_product_with_repo(
            &state.work_db,
            "refusals-prod",
            Some("git@github.com:spinyfin/mono.git"),
        );
        let mut observed_reasons = BTreeSet::<&'static str>::new();
        let mut req_seq = 0u64;

        let mut expect_refused = async |task_id: String, head: &str, expected: ClientMergeRefusalReason| {
            req_seq += 1;
            let resp = runtime
                .merge_when_ready(
                    caller.clone(),
                    ClientMergeWhenReadyRequest {
                        work_item_id: task_id.clone(),
                        client_request_id: format!("refuse-{req_seq}"),
                        expected_head_sha: head.into(),
                    },
                )
                .await
                .unwrap();
            assert_eq!(
                resp.outcome,
                i32::from(ClientMergeOutcome::Refused),
                "expected Refused({expected:?}) for {task_id}, got {resp:?}"
            );
            let actual = ClientMergeRefusalReason::try_from(resp.refusal_reason).unwrap();
            assert_eq!(actual, expected, "detail: {}", resp.detail);
            assert!(!resp.detail.trim().is_empty());
            observed_reasons.insert(refusal_bucket(actual).expect("non-unspecified refusal reason"));
        };

        // 1. HeadUnknown
        let head_unknown = seed_ready_chore(&state.work_db, &product.id, 201, None);
        expect_refused(head_unknown, "sha-any", ClientMergeRefusalReason::HeadUnknown).await;

        // 2. HeadChanged (pre-flight mismatch — must not invoke DirectMergeExecutor)
        let head_changed = seed_ready_chore(&state.work_db, &product.id, 202, Some("sha-new"));
        expect_refused(head_changed.clone(), "sha-old", ClientMergeRefusalReason::HeadChanged).await;
        assert_eq!(executor.call_count(), 0, "pre-flight head mismatch must merge nothing");

        // 2b. HeadChanged (live executor reports moved head — must disarm and leave no active intent)
        executor.set_next_success("sha-moved-live");
        expect_refused(head_changed.clone(), "sha-new", ClientMergeRefusalReason::HeadChanged).await;
        assert_eq!(executor.take_calls().len(), 1);
        assert!(
            state
                .work_db
                .get_active_github_merge_intent(&head_changed, "https://github.com/spinyfin/mono/pull/202")
                .unwrap()
                .is_none()
        );

        // 3. NoPullRequest
        let no_pr = create_test_chore_manual(&state.work_db, product.id.clone(), "No PR");
        state
            .work_db
            .update_work_item(
                &no_pr.id,
                WorkItemPatch {
                    status: Some("in_review".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        expect_refused(no_pr.id, "sha-1", ClientMergeRefusalReason::NoPullRequest).await;

        // 4. NotInReview
        let active_task = create_test_chore_manual(&state.work_db, product.id.clone(), "Still coding");
        state
            .work_db
            .update_work_item(
                &active_task.id,
                WorkItemPatch {
                    status: Some("active".into()),
                    pr_url: Some("https://github.com/spinyfin/mono/pull/204".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        expect_refused(active_task.id, "sha-1", ClientMergeRefusalReason::NotInReview).await;

        // 5. Parked
        let parked = seed_ready_chore(&state.work_db, &product.id, 205, Some("sha-205"));
        state
            .work_db
            .connect()
            .unwrap()
            .execute("UPDATE tasks SET parked_at = '1700000000' WHERE id = ?1", [&parked])
            .unwrap();
        expect_refused(parked, "sha-205", ClientMergeRefusalReason::Parked).await;

        // 6. ChangesRequested
        let changes_req = seed_ready_chore(&state.work_db, &product.id, 206, Some("sha-206"));
        state
            .work_db
            .update_task_pr_poll_state(
                &changes_req,
                PrPollStateInput {
                    caller: "phone_merge_test",
                    ci_required_state: "success",
                    review_required_state: "changes_requested",
                    pr_mergeable_state: "mergeable",
                    pr_head_sha: Some("sha-206"),
                    ..Default::default()
                },
            )
            .unwrap();
        expect_refused(changes_req, "sha-206", ClientMergeRefusalReason::ChangesRequested).await;

        // 7-10. Blocked reasons: ReviewFindings, OpenQuestion, DeletionSignoff, PrerequisitePending
        for (idx, (blocked_reason, expected)) in [
            ("review_feedback", ClientMergeRefusalReason::ReviewFindings),
            ("awaiting_operator_answer", ClientMergeRefusalReason::OpenQuestion),
            ("deletion_signoff", ClientMergeRefusalReason::DeletionSignoff),
            ("dependency", ClientMergeRefusalReason::PrerequisitePending),
        ]
        .into_iter()
        .enumerate()
        {
            let id = seed_ready_chore(&state.work_db, &product.id, 210 + idx as u32, Some("sha-blk"));
            state
                .work_db
                .connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET status = 'blocked', blocked_reason = ?2 WHERE id = ?1",
                    rusqlite::params![id, blocked_reason],
                )
                .unwrap();
            expect_refused(id, "sha-blk", expected).await;
        }

        // 11. ChecksFailing
        let checks_failing = seed_ready_chore(&state.work_db, &product.id, 220, Some("sha-220"));
        executor.set_next_failure(MergeFailure::FailedChecks);
        expect_refused(checks_failing, "sha-220", ClientMergeRefusalReason::ChecksFailing).await;
        let _ = executor.take_calls();

        // 12. OpenRevisions
        let with_rev = seed_ready_chore(&state.work_db, &product.id, 221, Some("sha-221"));
        let _rev = state
            .work_db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&with_rev)
                    .description("open revision")
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
        expect_refused(with_rev, "sha-221", ClientMergeRefusalReason::OpenRevisions).await;

        // 13. PlanApprovalRequired
        state.feature_flags.set("background_coordinator", true).unwrap();
        let design_project = state
            .work_db
            .create_project(boss_protocol::CreateProjectInput {
                product_id: product.id.clone(),
                name: "Design with unapproved plan".to_owned(),
                description: None,
                goal: None,
                autostart: false,
                no_design_task: false,
                design_reasoning_effort_xhigh: false,
            })
            .unwrap();
        let design_task = state
            .work_db
            .list_tasks(&product.id, Some(&design_project.id), None, false)
            .unwrap()
            .into_iter()
            .find(|t| t.kind == boss_protocol::TaskKind::Design)
            .expect("project design task")
            .id;
        let design_exec = state
            .work_db
            .create_execution(
                boss_work_db::CreateExecutionInput::builder()
                    .work_item_id(design_task.clone())
                    .kind(boss_protocol::ExecutionKind::ProjectDesign)
                    .status(boss_protocol::ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        let design_pr_url = "https://github.com/spinyfin/mono/pull/222";
        state
            .work_db
            .update_work_item(
                &design_task,
                WorkItemPatch::builder()
                    .pr_url(design_pr_url)
                    .status(boss_protocol::TaskStatus::InReview.as_str())
                    .build(),
            )
            .unwrap();
        state
            .work_db
            .update_task_pr_poll_state(
                &design_task,
                PrPollStateInput {
                    caller: "phone_merge_test",
                    ci_required_state: "success",
                    review_required_state: "approved",
                    pr_mergeable_state: "mergeable",
                    pr_head_sha: Some("sha-222"),
                    ..Default::default()
                },
            )
            .unwrap();
        let plan_payload = boss_protocol::ProjectPlanProposalPayload {
            design_task_id: design_task.clone(),
            submitted_execution_id: design_exec.id.clone(),
            pr_url: Some(design_pr_url.to_owned()),
            pr_head_sha: Some("sha-222".to_owned()),
            plan: boss_protocol::ProjectPlan {
                entries: vec![boss_protocol::ProjectPlanEntry {
                    target_repo_remote_url: None,
                    handle: None,
                    title: "Ship phone merge".to_owned(),
                    kind: boss_protocol::TaskKind::ProjectTask,
                    deliverables: vec!["Merge When Ready RPC".to_owned()],
                    likely_changed_files: vec!["src/lib.rs".to_owned()],
                    estimated_changed_files: 1,
                    estimated_changed_lines: 50,
                    generated_deletions: None,
                    effort: boss_protocol::EffortLevel::Small,
                    reasoning: "Focused unit.".to_owned(),
                    description: "Implement it.".to_owned(),
                    ordinal: None,
                    deferred: false,
                }],
                edges: vec![],
                merge_order_hints: vec![],
                confidence: boss_protocol::Confidence::High,
                notes: "Bounded plan.".to_owned(),
            },
        };
        state
            .work_db
            .submit_worker_proposal(boss_work_db::SubmitWorkerProposalInput {
                execution_id: &design_exec.id,
                work_item_id: &design_task,
                kind: boss_protocol::ProposalKind::ProjectPlan,
                payload_json: &serde_json::to_string(&plan_payload).unwrap(),
                idempotency_key: "plan-222",
            })
            .unwrap()
            .unwrap();
        state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE project_plan_proposals SET review_status = 'changes_requested' WHERE design_task_id = ?1",
                [&design_task],
            )
            .unwrap();
        expect_refused(design_task, "sha-222", ClientMergeRefusalReason::PlanApprovalRequired).await;

        // 14. ConflictMaintenanceDisabled
        let maint_prod = create_test_product_with_repo(
            &state.work_db,
            "maint-off-prod",
            Some("git@github.com:spinyfin/mono.git"),
        );
        state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE products SET auto_pr_maintenance_enabled = 0 WHERE id = ?1",
                [&maint_prod.id],
            )
            .unwrap();
        let conflicting = seed_ready_chore(&state.work_db, &maint_prod.id, 223, Some("sha-223"));
        state
            .work_db
            .update_task_pr_poll_state(
                &conflicting,
                PrPollStateInput {
                    caller: "phone_merge_test",
                    ci_required_state: "success",
                    review_required_state: "approved",
                    pr_mergeable_state: "conflicting",
                    pr_head_sha: Some("sha-223"),
                    ..Default::default()
                },
            )
            .unwrap();
        expect_refused(
            conflicting,
            "sha-223",
            ClientMergeRefusalReason::ConflictMaintenanceDisabled,
        )
        .await;

        // 15. PrClosed
        let closed_pr = seed_ready_chore(&state.work_db, &product.id, 224, Some("sha-224"));
        executor.set_next_failure(MergeFailure::Closed);
        expect_refused(closed_pr, "sha-224", ClientMergeRefusalReason::PrClosed).await;
        let _ = executor.take_calls();

        // 16. QueueWithdrawalPending
        let trunk_prod = create_test_product_with_repo(
            &state.work_db,
            "trunk-withdraw-prod",
            Some("git@github.com:spinyfin/mono.git"),
        );
        state
            .work_db
            .set_product_merge_mechanism(&trunk_prod.id, Some("trunk_queue"))
            .unwrap();
        let withdrawing = seed_ready_chore(&state.work_db, &trunk_prod.id, 225, Some("sha-225"));
        let trunk_intent = state
            .work_db
            .insert_trunk_merge_intent(
                TrunkMergeIntentInsertInput::builder()
                    .work_item_id(withdrawing.clone())
                    .pr_url("https://github.com/spinyfin/mono/pull/225")
                    .pr_number(225)
                    .repo("spinyfin/mono")
                    .target_branch("main")
                    .initial_trunk_state(boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_WITHDRAW)
                    .build(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            trunk_intent.last_trunk_state.as_deref(),
            Some(boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_WITHDRAW)
        );
        expect_refused(withdrawing, "sha-225", ClientMergeRefusalReason::QueueWithdrawalPending).await;

        // 17. MergeMechanismUnavailable
        let bad_mech_prod = create_test_product_with_repo(
            &state.work_db,
            "bad-mech-prod",
            Some("git@github.com:spinyfin/mono.git"),
        );
        state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE products SET merge_mechanism = 'invalid_mechanism' WHERE id = ?1",
                [&bad_mech_prod.id],
            )
            .unwrap();
        let bad_mech_task = seed_ready_chore(&state.work_db, &bad_mech_prod.id, 226, Some("sha-226"));
        expect_refused(
            bad_mech_task,
            "sha-226",
            ClientMergeRefusalReason::MergeMechanismUnavailable,
        )
        .await;

        // 18. GithubRefused
        let gh_refused = seed_ready_chore(&state.work_db, &product.id, 227, Some("sha-227"));
        executor.set_next_failure(MergeFailure::BranchRules);
        expect_refused(gh_refused, "sha-227", ClientMergeRefusalReason::GithubRefused).await;

        // A separate running repair is different from disabled maintenance.
        state.work_db.set_merge_conflict_engine_owned(false).unwrap();
        let repairing = seed_ready_chore(&state.work_db, &product.id, 228, Some("sha-repair"));
        state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'blocked', blocked_reason = 'ci_failure' WHERE id = ?1",
                [&repairing],
            )
            .unwrap();
        state
            .work_db
            .insert_conflict_resolution(boss_work_db::ConflictResolutionInsertInput {
                product_id: product.id.clone(),
                work_item_id: repairing.clone(),
                pr_url: "https://github.com/spinyfin/mono/pull/228".into(),
                pr_number: 228,
                head_branch: "feature".into(),
                base_branch: "main".into(),
                base_sha_at_trigger: Some("base".into()),
                head_sha_before: Some("sha-repair".into()),
            })
            .unwrap()
            .unwrap();
        expect_refused(repairing, "sha-repair", ClientMergeRefusalReason::RepairInProgress).await;

        // Verify every defined non-Unspecified enum number was exercised.
        let mut num = 1i32;
        while let Ok(variant) = ClientMergeRefusalReason::try_from(num) {
            let bucket = refusal_bucket(variant).expect("non-zero variant must have a bucket");
            assert!(
                observed_reasons.contains(bucket),
                "missing test coverage for refusal reason {variant:?}"
            );
            num += 1;
        }
    }

    #[tokio::test]
    async fn phone_merge_resolves_revision_records_device_audit_and_handles_repeats_and_already_merged() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let entered = Arc::new(tokio::sync::Notify::new());
        let executor = Arc::new(ScriptedDirectMergeExecutor {
            hold_gate: Some(gate.clone()),
            entered: Some(entered.clone()),
            ..Default::default()
        });
        let (state, runtime, _dir) = setup_runtime_with_executor(executor.clone());
        let caller = pair_ios_caller(&runtime);
        let BoardWriteCaller::PairedDevice { ref device_id } = caller else {
            unreachable!()
        };
        let product =
            create_test_product_with_repo(&state.work_db, "repeat-prod", Some("git@github.com:spinyfin/mono.git"));
        let root_id = seed_ready_chore(&state.work_db, &product.id, 301, Some("sha-301"));
        let revision = state
            .work_db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&root_id)
                    .description("completed revision")
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
        state
            .work_db
            .connect()
            .unwrap()
            .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&revision.id])
            .unwrap();

        // Concurrent double-tap with the same client_request_id passing the revision id.
        let req = ClientMergeWhenReadyRequest {
            work_item_id: revision.id.clone(),
            client_request_id: "ios-tap-1".into(),
            expected_head_sha: "sha-301".into(),
        };
        let first_fut = runtime.merge_when_ready(caller.clone(), req.clone());
        let second_fut = runtime.merge_when_ready(caller.clone(), req.clone());
        let release = tokio::spawn(async move {
            entered.notified().await;
            gate.notify_one();
        });
        let (first, second) = tokio::join!(first_fut, second_fut);
        release.await.unwrap();
        let first = first.unwrap();
        let second = second.unwrap();
        assert_eq!(first, second);
        assert_eq!(first.root_id, root_id);
        assert_eq!(first.outcome, i32::from(ClientMergeOutcome::Accepted));
        assert_eq!(
            executor.take_calls(),
            vec![(
                "https://github.com/spinyfin/mono/pull/301".into(),
                Some("sha-301".into())
            )],
            "concurrent retry must execute the merge once against the resolved root"
        );

        // Audit ledger records the paired iOS device and client_request_id.
        let audit_rows = state.work_db.list_task_field_audit(&root_id).unwrap();
        let requested_row = audit_rows
            .iter()
            .find(|row| row.property == "merge_intent" && row.reason_code.as_deref() == Some("merge_when_ready"))
            .expect("merge_when_ready audit row");
        assert_eq!(requested_row.actor, "human");
        assert!(
            requested_row.basis.contains(device_id) && requested_row.basis.contains("ios-tap-1"),
            "audit basis must record device_id and client_request_id: {}",
            requested_row.basis
        );
        let payload: serde_json::Value =
            serde_json::from_str(requested_row.new_value.as_deref().unwrap()).expect("audit json");
        assert_eq!(payload["surface"], "ios_app");

        // Reusing client_request_id with different parameters returns ALREADY_EXISTS.
        let conflict_key = runtime
            .merge_when_ready(
                caller.clone(),
                ClientMergeWhenReadyRequest {
                    work_item_id: revision.id.clone(),
                    client_request_id: "ios-tap-1".into(),
                    expected_head_sha: "sha-different".into(),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(conflict_key.code(), tonic::Code::AlreadyExists);

        // Retry with the same client_request_id after lost reply replays ACCEPTED.
        let replayed = runtime.merge_when_ready(caller.clone(), req).await.unwrap();
        assert_eq!(replayed.outcome, i32::from(ClientMergeOutcome::Accepted));
        assert_eq!(executor.call_count(), 0);

        // Second tap with a new client_request_id while merge is active returns ALREADY_REQUESTED.
        let unheld_executor = ScriptedDirectMergeExecutor::new();
        let (state2, runtime2, _dir2) = setup_runtime_with_executor(unheld_executor.clone());
        let caller2 = pair_ios_caller(&runtime2);
        let prod2 = create_test_product_with_repo(
            &state2.work_db,
            "repeat-prod-2",
            Some("git@github.com:spinyfin/mono.git"),
        );
        let root2 = seed_ready_chore(&state2.work_db, &prod2.id, 302, Some("sha-302"));
        let initial = runtime2
            .merge_when_ready(
                caller2.clone(),
                ClientMergeWhenReadyRequest {
                    work_item_id: root2.clone(),
                    client_request_id: "tap-a".into(),
                    expected_head_sha: "sha-302".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(initial.outcome, i32::from(ClientMergeOutcome::Accepted));
        assert_eq!(unheld_executor.take_calls().len(), 1);

        let second_tap = runtime2
            .merge_when_ready(
                caller2.clone(),
                ClientMergeWhenReadyRequest {
                    work_item_id: root2.clone(),
                    client_request_id: "tap-b".into(),
                    expected_head_sha: "sha-302".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(second_tap.outcome, i32::from(ClientMergeOutcome::AlreadyRequested));
        assert_eq!(unheld_executor.call_count(), 0);

        // Once the PR merges, a subsequent request returns ALREADY_MERGED on both Phone and Mac.
        state2
            .work_db
            .mark_chore_pr_merged(&root2, "https://github.com/spinyfin/mono/pull/302")
            .unwrap();
        let already_merged = runtime2
            .merge_when_ready(
                caller2,
                ClientMergeWhenReadyRequest {
                    work_item_id: root2.clone(),
                    client_request_id: "tap-c".into(),
                    expected_head_sha: "sha-302".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(already_merged.outcome, i32::from(ClientMergeOutcome::AlreadyMerged));
        assert!(matches!(
            mac_merge(&state2, &root2).await,
            FrontendEvent::MergeWhenReadyAccepted { ref action, .. } if action == "already_merged"
        ));
        assert_eq!(unheld_executor.call_count(), 0);
    }

    #[tokio::test]
    async fn phone_and_mac_requests_produce_identical_intent_and_visible_board_progress() {
        let executor = ScriptedDirectMergeExecutor::new();
        let (state, runtime, _dir) = setup_runtime_with_executor(executor.clone());
        let caller = pair_ios_caller(&runtime);
        let product =
            create_test_product_with_repo(&state.work_db, "parity-prod", Some("git@github.com:spinyfin/mono.git"));
        let mac_id = seed_ready_chore(&state.work_db, &product.id, 401, Some("sha-parity"));
        let phone_id = seed_ready_chore(&state.work_db, &product.id, 402, Some("sha-parity"));

        executor.set_next_success("sha-parity");
        let mac_event = mac_merge(&state, &mac_id).await;
        assert!(matches!(
            mac_event,
            FrontendEvent::MergeWhenReadyAccepted { ref action, .. } if action == "merge_requested"
        ));

        let phone_resp = runtime
            .merge_when_ready(
                caller,
                ClientMergeWhenReadyRequest {
                    work_item_id: phone_id.clone(),
                    client_request_id: "parity-req".into(),
                    expected_head_sha: "sha-parity".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(phone_resp.outcome, i32::from(ClientMergeOutcome::Accepted));
        assert_eq!(executor.call_count(), 2);

        // Both items record active github_merge_intents and standing merge_intents,
        // and both remain visible on the phone Ready board stream with identical merge state.
        let mac_gh = state
            .work_db
            .get_active_github_merge_intent(&mac_id, "https://github.com/spinyfin/mono/pull/401")
            .unwrap()
            .expect("Mac github_merge_intent");
        let phone_gh = state
            .work_db
            .get_active_github_merge_intent(&phone_id, "https://github.com/spinyfin/mono/pull/402")
            .unwrap()
            .expect("Phone github_merge_intent");
        assert_eq!(mac_gh.head_sha, phone_gh.head_sha);

        let mac_standing = state
            .work_db
            .active_merge_intent(&mac_id, "https://github.com/spinyfin/mono/pull/401")
            .unwrap()
            .expect("Mac standing merge_intent");
        let phone_standing = state
            .work_db
            .active_merge_intent(&phone_id, "https://github.com/spinyfin/mono/pull/402")
            .unwrap()
            .expect("Phone standing merge_intent");
        assert_eq!(mac_standing.status, phone_standing.status);
        assert_eq!(mac_standing.approved_head_sha, phone_standing.approved_head_sha);

        let snapshot = runtime.load_navigator_snapshot(&product.id).await.unwrap();
        let mac_card = snapshot
            .cards
            .iter()
            .find(|c| c.root_id == mac_id)
            .expect("Mac card on phone stream");
        let phone_card = snapshot
            .cards
            .iter()
            .find(|c| c.root_id == phone_id)
            .expect("Phone card on phone stream");
        let mac_merge_state = mac_card.merge.as_ref().expect("Mac card merge state");
        let phone_merge_state = phone_card.merge.as_ref().expect("Phone card merge state");
        assert_eq!(mac_merge_state.state, phone_merge_state.state);
        assert_eq!(mac_merge_state.can_merge, phone_merge_state.can_merge);
        assert!(!mac_merge_state.can_merge);
    }
}

#[cfg(test)]
mod phone_answer_tests;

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
