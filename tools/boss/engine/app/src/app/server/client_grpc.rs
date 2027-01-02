//! Thin startup adapter from engine state to the independent client router.

use super::*;
use crate::app::review_guide::{ReviewGuideOpenObservation, record_review_guide_opened};
use boss_client_grpc::auth_interceptor::LocalPeerClass;
use boss_client_grpc::{
    BoardChange, BoardRuntime, BoardWriteCaller, ClientAnswerOwnerQuestionRequest, ClientAnswerOwnerQuestionResponse,
    ClientMergeWhenReadyRequest, ClientMergeWhenReadyResponse, ClientServer, ClientServerStart,
    ClientSetDescriptionChecklistItemRequest, EngineHealth, EngineStatus, NavigatorProductSnapshot, ProductSummary,
    RunningServer, board_service, document as client_document, review_guide as client_review_guide,
};
use boss_feature_flags::{
    CLIENT_ANSWER_OWNER_QUESTIONS_FLAG, CLIENT_MERGE_WHEN_READY_FLAG, CLIENT_OWNER_QUESTIONS_FLAG,
    CLIENT_REVIEW_GUIDE_FLAG, CLIENT_WORK_ITEM_DOCUMENT_FLAG, CLIENT_WORK_ITEM_SCREENSHOTS_FLAG,
};
use boss_work_db::{MAIN_COORDINATOR_INSTANCE_ID, WorkItemDocumentSource};

const BOARD_CHANGE_CHANNEL_CAPACITY: usize = 1024;

mod attachments;
mod screenshots;

#[derive(Clone)]
struct AppBoardRuntime {
    state: Arc<ServerState>,
    auth: boss_client_auth::ClientAuthStore,
    merge_idempotency: Arc<crate::app::review::PhoneMergeIdempotencyStore>,
    changes_tx: tokio::sync::broadcast::Sender<BoardChange>,
    watch_tx: tokio::sync::mpsc::UnboundedSender<(String, bool)>,
}

/// Reached only through `test_api`, which is compiled into the production library.
pub(in crate::app) fn test_board_runtime(
    state: Arc<ServerState>,
) -> (Arc<dyn BoardRuntime>, boss_client_auth::ClientAuthStore) {
    let auth = boss_client_auth::ClientAuthStore::open((*state.work_db).clone()).unwrap();
    let (changes_tx, _) = tokio::sync::broadcast::channel(BOARD_CHANGE_CHANNEL_CAPACITY);
    let (watch_tx, _) = tokio::sync::mpsc::unbounded_channel();
    let runtime = AppBoardRuntime {
        state,
        auth: auth.clone(),
        merge_idempotency: Arc::default(),
        changes_tx,
        watch_tx,
    };
    (Arc::new(runtime), auth)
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
                runtime
                    .state
                    .work_db
                    .load_board_merge_facts(&product_id, &root_ids)
                    .map_err(|error| {
                        tracing::warn!(%error, product_id, "board merge facts unavailable; projecting cards without merge controls");
                    })
                    .ok()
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

    async fn set_description_checklist_item(
        &self,
        caller: BoardWriteCaller,
        request: ClientSetDescriptionChecklistItemRequest,
    ) -> Result<boss_client_grpc::ClientWorkItem, Box<boss_client_grpc::Status>> {
        let session_id = match &caller {
            BoardWriteCaller::PairedDevice { device_id } => format!("device:{device_id}"),
            BoardWriteCaller::LocalOperator { .. } => "local_operator".to_owned(),
        };
        let (_, item) = crate::app::description_checklist::set_item(
            &self.state,
            &self.state.work_db,
            &session_id,
            "client_grpc",
            boss_protocol::rpc::SetDescriptionChecklistItem {
                id: request.work_item_id,
                line: request.line,
                checked: request.checked,
                seen_description: request.seen_description,
            },
        )
        .await
        .map_err(|error| match error {
            crate::app::description_checklist::SetChecklistError::Disabled => Box::new(
                boss_client_grpc::Status::unimplemented("Ticking checklist items is turned off."),
            ),
            crate::app::description_checklist::SetChecklistError::Failed(err) => {
                Box::new(boss_client_grpc::Status::failed_precondition(format!("{err:#}")))
            }
        })?;
        self.get_work_item(&crate::app::work_item_id(&item)).await
    }

    async fn list_attachments(
        &self,
        work_item_id: Option<&str>,
    ) -> Result<boss_client_grpc::ClientAttachments, Box<boss_client_grpc::Status>> {
        self.load_attachments(work_item_id).await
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

#[derive(Clone)]
enum ForwarderAction {
    RefreshStatus,
}

fn spawn_client_event_forwarder(forwarder: ClientEventForwarder) -> tokio::task::JoinHandle<()> {
    use boss_engine_callback_loops as callbacks;
    let ClientEventForwarder {
        state,
        session,
        shutdown,
        status: StatusChannels {
            watchers,
            tx: status_tx,
        },
        board: BoardChannels {
            changes_tx: board_changes_tx,
            watch_rx: board_watch_rx,
        },
    } = forwarder;
    let topics = [TOPIC_ENGINE_HEALTH.to_owned(), TOPIC_WORK_PRODUCTS.to_owned()];
    let handler_state = state.clone();
    let handler_tx = status_tx.clone();
    let mut loop_state = Some((
        state,
        session,
        shutdown,
        watchers,
        board_changes_tx,
        board_watch_rx,
        topics,
    ));
    callbacks::spawn_custom(
        callbacks::TaskScope,
        callbacks::RegistrationSpec::new(
            "client_event_forwarder",
            callbacks::CallbackKind::EventSubscriber,
            callbacks::Schedule::EventDriven {
                initial_delay: Duration::ZERO,
            },
        ),
        ForwarderAction::RefreshStatus,
        move |action| {
            let state = handler_state.clone();
            let status_tx = handler_tx.clone();
            async move {
                match action {
                    ForwarderAction::RefreshStatus => publish_snapshot(&state, &status_tx).await,
                }
            }
        },
        move |callback| {
            let (state, mut session, mut shutdown, mut watchers, board_changes_tx, mut board_watch_rx, topics) =
                loop_state.take().expect("client event forwarder runs once");
            async move {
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
                        callback.invoke(ForwarderAction::RefreshStatus).await;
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
                                        callback.invoke(ForwarderAction::RefreshStatus).await;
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
                                        callback.invoke(ForwarderAction::RefreshStatus).await;
                                    }
                                }
                                _ => {
                                    if *watchers.borrow() > 0 {
                                        callback.invoke(ForwarderAction::RefreshStatus).await;
                                    }
                                }
                            }
                        }
                    }
                }
                state.topic_broker.remove_session(&session.id).await;
            }
        },
    )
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

/// Serve the client API beside a test frontend socket so `bossctl` can
/// reach SettingsService and MergeReviewService the same way a running
/// engine does.
#[cfg(test)]
pub(in crate::app) async fn start_for_test(state: Arc<ServerState>, socket: &std::path::Path) -> RunningServer {
    let isolation = IsolationPaths::derive(&socket.to_string_lossy());
    start(state, socket, &isolation)
        .await
        .expect("test client API should bind beside the frontend socket")
}

pub(in crate::app) async fn start(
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

impl AppSecondaryIdleRuntime {
    /// Off, the reaper judges only root turns and the prompt queue.
    fn waits_for_subagents(&self) -> bool {
        self.state
            .feature_flags
            .is_enabled(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG)
    }

    fn quiescent_for_idle_reap(&self, snapshot: &boss_engine_coordinator_chat::ChatActivitySnapshot) -> bool {
        let now_ms = u64::try_from(boss_engine_utils::epoch_time::now_epoch_ms()).unwrap_or(u64::MAX);
        snapshot.is_quiescent_for_idle_reap(self.waits_for_subagents(), now_ms)
    }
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
                quiescent: self.quiescent_for_idle_reap(&snapshot),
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
            quiescent: self.quiescent_for_idle_reap(&snapshot),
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
        if !self.quiescent_for_idle_reap(&snapshot) {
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
        match current.freeze_for_idle_reap(self.waits_for_subagents()).await {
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
        boss_engine_callback_loops::spawn_fixed(
            boss_engine_callback_loops::Supervised("secondary_coordinator_idle_reaper"),
            boss_engine_callback_loops::Callback::named("secondary_coordinator_idle_reaper"),
            boss_engine_callback_loops::FixedTimer::ticks(SECONDARY_IDLE_SWEEP_INTERVAL)
                .missed_tick_behavior(tokio::time::MissedTickBehavior::Skip)
                .stop_when({
                    let weak_state = weak_state.clone();
                    move || weak_state.upgrade().is_none()
                }),
            move || {
                let weak_state = weak_state.clone();
                async move {
                    if let Some(state) = weak_state.upgrade() {
                        let _ = state.sweep_secondary_coordinator_idle(Instant::now()).await;
                    }
                    boss_engine_callback_loops::CallbackOutcome::completed()
                }
            },
        )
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
    let products = match boss_engine_callback_loops::spawn_blocking(move || work_db.list_products()).await {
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
mod board_runtime_tests;

#[cfg(test)]
mod phone_answer_tests;

/// The reaper's own rules are tested in `coordinator-instances`; this covers
/// the app adapter those rules run against: the real chat service, handoff
/// request and teardown.
#[cfg(test)]
mod secondary_idle_adapter_tests;
