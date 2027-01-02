//! Read-only `boss.client.v1.BoardService` backed by a bounded per-product
//! Navigator delta ring (`N_ring`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use boss_board_projection::{CatchUpPlan, NavigatorDeltaEntry, NavigatorDeltaRing, NavigatorResetReason, Recovery};
use boss_protocol_client::v1::*;
use futures::StreamExt;
use futures::stream::BoxStream;
use tokio::sync::{Mutex, broadcast, watch};
use tonic::{Request, Response, Status};

use crate::auth_interceptor::{CallerIdentity, ClientAuthInterceptor, LocalPeerClass};
use crate::card_ci_status::card_ci_status;
use crate::coordinator_service::buffered_stream_with_shutdown;
use crate::document::chunks_from_markdown;
use crate::limits::ClientApiLimits;
use crate::method_policy::{AuthMode, LocalAccess, MethodPolicy};
use crate::owner_questions;
use crate::review_guide::{chunks_from_response, refuse_unary_oversize};
use crate::stream_gate::{RemoteStreamGate, gated_replay};
use boss_feature_flags::{
    CLIENT_ANSWER_OWNER_QUESTIONS_FLAG, CLIENT_MERGE_WHEN_READY_FLAG, CLIENT_OWNER_QUESTIONS_FLAG,
    CLIENT_REVIEW_GUIDE_FLAG, CLIENT_WORK_ITEM_DOCUMENT_FLAG, CLIENT_WORK_ITEM_SCREENSHOTS_FLAG,
};
use boss_protocol::CoordinatorAccess;
use boss_protocol_client::Validate;

/// Per-operation caller policies for `BoardService`.
pub(crate) const POLICIES: &[MethodPolicy] = &[
    MethodPolicy::operator_device_rpc("/boss.client.v1.BoardService/ListPendingWork"),
    MethodPolicy::operator_device_rpc("/boss.client.v1.BoardService/StartWorkItem"),
    MethodPolicy::operator_device_rpc("/boss.client.v1.BoardService/WatchNavigator"),
    MethodPolicy::operator_device_rpc("/boss.client.v1.BoardService/GetWorkItem"),
    MethodPolicy::operator_device_rpc("/boss.client.v1.BoardService/GetReviewGuide"),
    MethodPolicy::operator_device_rpc("/boss.client.v1.BoardService/GetReviewGuideStream"),
    MethodPolicy::operator_device_rpc("/boss.client.v1.BoardService/MergeWhenReady"),
    MethodPolicy::operator_device_rpc("/boss.client.v1.BoardService/AnswerOwnerQuestion"),
    MethodPolicy {
        path: "/boss.client.v1.BoardService/ListWorkItemScreenshots",
        auth_mode: crate::method_policy::AuthMode::Standard,
        device_allowed: true,
        local_access: crate::method_policy::LocalAccess::OperatorOnly("operator access required"),
        kill_switch: Some(CLIENT_WORK_ITEM_SCREENSHOTS_FLAG),
    },
    MethodPolicy {
        path: "/boss.client.v1.BoardService/GetWorkItemScreenshot",
        auth_mode: crate::method_policy::AuthMode::Standard,
        device_allowed: true,
        local_access: crate::method_policy::LocalAccess::OperatorOnly("operator access required"),
        kill_switch: Some(CLIENT_WORK_ITEM_SCREENSHOTS_FLAG),
    },
    MethodPolicy::operator_device_rpc("/boss.client.v1.BoardService/GetWorkItemDocumentStream"),
    MethodPolicy::operator_device_rpc("/boss.client.v1.BoardService/SetDescriptionChecklistItem"),
    MethodPolicy {
        path: "/boss.client.v1.BoardService/ListAttachments",
        auth_mode: AuthMode::Standard,
        device_allowed: false,
        local_access: LocalAccess::CoordinatorPolicy {
            access: CoordinatorAccess::Allow,
            is_read: true,
        },
        kill_switch: None,
    },
];

/// One screenshot row, projected from `work_attachments` by the engine
/// runtime. Never carries a filesystem path or digest-based location.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct ScreenshotMetadata {
    pub screenshot_id: String,
    pub execution_id: String,
    pub work_item_id: String,
    pub caption: String,
    pub media_type: String,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub byte_len: u64,
    pub source_name: String,
    pub created_at: String,
    pub reclaimed_at: Option<String>,
    pub revision_seq: Option<u64>,
}

/// Result of listing a task family's screenshot evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkItemScreenshotsList {
    pub root_id: String,
    pub current_revision_seq: Option<u64>,
    pub screenshots: Vec<ScreenshotMetadata>,
}

/// Metadata plus a reader over the stored bytes. The reader is consumed by
/// the gRPC handler one chunk at a time so a slow phone never pins a whole
/// image in memory.
pub struct ScreenshotContent {
    pub screenshot: ScreenshotMetadata,
    pub reader: Box<dyn Read + Send>,
}

impl std::fmt::Debug for ScreenshotContent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScreenshotContent")
            .field("screenshot", &self.screenshot)
            .finish_non_exhaustive()
    }
}

const SCREENSHOT_CHUNK: usize = 64 * 1024;

/// Outbound broadcast capacity for per-product board updates inside the gRPC
/// hub: one message per applied ring revision, none of them coalesced. (The
/// change listener coalesces the invalidations that feed it.) A lagged receiver recovers cleanly from the ring (or via
/// `SNAPSHOT` with `CURSOR_EXPIRED` if older than `N_ring`).
const PRODUCT_UPDATE_CHANNEL_CAPACITY: usize = 1024;

/// A board invalidation signal for one product emitted by the engine runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardChange {
    pub product_id: String,
    pub revision: u64,
}

/// Authoritative v1 Navigator state (`Ready` and `Working` cards) for a
/// product at a single engine revision.
#[derive(Debug, Clone)]
pub struct NavigatorProductSnapshot {
    pub revision: u64,
    pub cards: Vec<NavigatorCard>,
}

/// Authenticated caller attribution passed from the gRPC boundary to the
/// engine runtime for consequential board writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoardWriteCaller {
    LocalOperator { pid: Option<i32> },
    PairedDevice { device_id: String },
}

/// Process-local board state provider implemented by the engine app (and by
/// in-process test doubles). `client-grpc` does not depend on `engine/app`.
#[async_trait::async_trait]
pub trait BoardRuntime: Send + Sync {
    async fn list_pending_work(&self, product_id: &str) -> Result<ListPendingWorkResponse, Box<Status>> {
        let _ = product_id;
        Err(Status::unimplemented("pending-work/1 is not available").into())
    }

    async fn start_work_item(
        &self,
        caller: BoardWriteCaller,
        work_item_id: &str,
    ) -> Result<StartWorkItemResponse, Box<Status>> {
        let _ = (caller, work_item_id);
        Err(Status::unimplemented("pending-work/1 is not available").into())
    }

    /// Load the authoritative v1 Navigator snapshot (`Ready` and `Working`
    /// sections only) for `product_id`.
    async fn load_navigator_snapshot(&self, product_id: &str) -> Result<NavigatorProductSnapshot, Box<Status>>;

    /// Load a single work item and its optional owning root's `NavigatorCard`.
    async fn get_work_item(&self, work_item_id: &str) -> Result<WorkItem, Box<Status>>;

    /// Load typed review-guide state. Must not start generation.
    /// `on_open` is true when a person first opens the guide.
    async fn get_review_guide(&self, work_item_id: &str, on_open: bool) -> Result<GetReviewGuideResponse, Box<Status>> {
        let _ = (work_item_id, on_open);
        Err(Status::unimplemented("review-guide/1 is not available").into())
    }

    /// Read the markdown of a work item's document. The engine chooses the
    /// file; the caller names only the item.
    async fn get_work_item_document(&self, work_item_id: &str) -> Result<String, Box<Status>> {
        let _ = work_item_id;
        Err(Status::unimplemented("work-item-document/1 is not available").into())
    }

    /// Execute `MergeWhenReady` through the shared engine merge path.
    async fn merge_when_ready(
        &self,
        caller: BoardWriteCaller,
        request: MergeWhenReadyRequest,
    ) -> Result<MergeWhenReadyResponse, Box<Status>> {
        let _ = (caller, request);
        Err(Status::unimplemented("merge-when-ready/1 is not available").into())
    }

    /// Execute `AnswerOwnerQuestion` through the shared engine answer path.
    async fn answer_owner_question(
        &self,
        caller: BoardWriteCaller,
        request: AnswerOwnerQuestionRequest,
    ) -> Result<AnswerOwnerQuestionResponse, Box<Status>> {
        let _ = (caller, request);
        Err(Status::unimplemented("answer-owner-questions/1 is not available").into())
    }

    /// Tick or untick one task-list item through the shared engine checklist path.
    async fn set_description_checklist_item(
        &self,
        caller: BoardWriteCaller,
        request: SetDescriptionChecklistItemRequest,
    ) -> Result<WorkItem, Box<Status>> {
        let _ = (caller, request);
        Err(Status::unimplemented("set_description_checklist_item is not available").into())
    }

    /// List every screenshot for `work_item_id`'s revision family, newest
    /// first, returning the family root, current revision seq, and rows in
    /// engine order.
    async fn list_work_item_screenshots(&self, work_item_id: &str) -> Result<WorkItemScreenshotsList, Box<Status>> {
        let _ = work_item_id;
        Err(Status::unimplemented("work-item-screenshots/1 is not available").into())
    }

    /// Open one screenshot's bytes after checking it belongs to
    /// `work_item_id`'s revision family.
    async fn get_work_item_screenshot(
        &self,
        work_item_id: &str,
        screenshot_id: &str,
    ) -> Result<ScreenshotContent, Box<Status>> {
        let _ = (work_item_id, screenshot_id);
        Err(Status::unimplemented("work-item-screenshots/1 is not available").into())
    }

    /// List stored screenshot evidence across all work items, or scoped to one
    /// work item (canonical or friendly reference), newest first.
    async fn list_attachments(&self, work_item_id: Option<&str>) -> Result<ListAttachmentsResponse, Box<Status>> {
        let _ = work_item_id;
        Err(Status::unimplemented("list_attachments is not available").into())
    }
    /// Subscribe to board invalidation events emitted as products change.
    fn subscribe_board_changes(&self) -> broadcast::Receiver<BoardChange>;

    /// Notify the runtime when a product transitions between zero and one+
    /// active `WatchNavigator` streams so broker subscriptions stay scoped.
    fn set_product_watched(&self, _product_id: &str, _active: bool) {}
}

/// Deduplicated section filter derived from `WatchNavigatorRequest.sections`.
/// Empty request sections select both v1 sections (`Ready` and `Working`) so
/// older clients never receive `NAVIGATOR_SECTION_NEEDS_ATTENTION`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SectionFilter {
    ready: bool,
    working: bool,
    needs_attention: bool,
}

impl SectionFilter {
    pub fn from_proto(sections: &[i32]) -> Self {
        if sections.is_empty() {
            return Self {
                ready: true,
                working: true,
                needs_attention: false,
            };
        }
        let mut ready = false;
        let mut working = false;
        let mut needs_attention = false;
        for section in sections {
            match NavigatorSection::try_from(*section) {
                Ok(NavigatorSection::Ready) => ready = true,
                Ok(NavigatorSection::Working) => working = true,
                Ok(NavigatorSection::NeedsAttention) => needs_attention = true,
                Ok(NavigatorSection::Unspecified) | Err(_) => {}
            }
        }
        Self {
            ready,
            working,
            needs_attention,
        }
    }

    pub fn matches(self, section: i32) -> bool {
        match NavigatorSection::try_from(section) {
            Ok(NavigatorSection::Ready) => self.ready,
            Ok(NavigatorSection::Working) => self.working,
            Ok(NavigatorSection::NeedsAttention) => self.needs_attention,
            Ok(NavigatorSection::Unspecified) | Err(_) => false,
        }
    }
}

#[derive(Debug, Clone)]
enum ProductUpdate {
    Delta {
        epoch_id: String,
        entry: NavigatorDeltaEntry<NavigatorCard>,
    },
    Reset {
        epoch_id: String,
        revision: u64,
        cards: Vec<NavigatorCard>,
        reason: ResetReason,
    },
}

struct ProductRingState {
    ring: NavigatorDeltaRing<NavigatorCard>,
    engine_revision: u64,
}

struct ProductState {
    ring: Mutex<Option<ProductRingState>>,
    refresh_lock: Mutex<()>,
    tx: broadcast::Sender<ProductUpdate>,
    watchers: std::sync::Mutex<usize>,
}

impl ProductState {
    fn new() -> Self {
        let (tx, _) = broadcast::channel(PRODUCT_UPDATE_CHANNEL_CAPACITY);
        Self {
            ring: Mutex::new(None),
            refresh_lock: Mutex::new(()),
            tx,
            watchers: std::sync::Mutex::new(0),
        }
    }
}

struct ProductWatcherGuard {
    runtime: Arc<dyn BoardRuntime>,
    product_id: String,
    state: Arc<ProductState>,
}

impl ProductWatcherGuard {
    fn enter(runtime: Arc<dyn BoardRuntime>, product_id: String, state: Arc<ProductState>) -> Self {
        {
            let mut count = state.watchers.lock().expect("product watchers lock");
            if *count == 0 {
                runtime.set_product_watched(&product_id, true);
            }
            *count += 1;
        }
        Self {
            runtime,
            product_id,
            state,
        }
    }
}

impl Drop for ProductWatcherGuard {
    fn drop(&mut self) {
        let mut count = self.state.watchers.lock().expect("product watchers lock");
        *count = count.saturating_sub(1);
        if *count == 0 {
            self.runtime.set_product_watched(&self.product_id, false);
        }
    }
}

/// Shared per-process Navigator delta-ring hub backing `BoardService`.
pub struct NavigatorHub {
    runtime: Arc<dyn BoardRuntime>,
    ring_capacity: usize,
    products: Mutex<HashMap<String, Arc<ProductState>>>,
    epoch_counter: AtomicU64,
    process_nonce: String,
}

impl NavigatorHub {
    /// Construct a hub using the calibrated `N_ring` capacity
    /// (`ClientApiLimits::CALIBRATED.navigator_delta_ring_capacity`).
    pub fn new(runtime: Arc<dyn BoardRuntime>) -> Arc<Self> {
        Self::with_capacity(runtime, ClientApiLimits::CALIBRATED.navigator_delta_ring_capacity)
    }

    /// Construct a hub with an explicit ring capacity (used by boundary tests).
    pub fn with_capacity(runtime: Arc<dyn BoardRuntime>, ring_capacity: usize) -> Arc<Self> {
        let now_nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let process_nonce = format!("{}-{now_nanos}", std::process::id());
        Arc::new(Self {
            runtime,
            ring_capacity,
            products: Mutex::new(HashMap::new()),
            epoch_counter: AtomicU64::new(1),
            process_nonce,
        })
    }

    pub fn ring_capacity(&self) -> usize {
        self.ring_capacity
    }

    pub fn runtime(&self) -> &Arc<dyn BoardRuntime> {
        &self.runtime
    }

    /// Spawn the background listener that refreshes tracked products on
    /// `BoardChange` notifications from the runtime until `shutdown` flips true.
    pub fn spawn_change_listener(self: &Arc<Self>, mut shutdown: watch::Receiver<bool>) -> tokio::task::JoinHandle<()> {
        const INITIAL_RETRY_BACKOFF: Duration = Duration::from_millis(50);
        const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(2);

        let hub = Arc::clone(self);
        let mut changes = self.runtime.subscribe_board_changes();
        tokio::spawn(async move {
            let mut pending_retries = BTreeSet::<String>::new();
            let mut retry_backoff = INITIAL_RETRY_BACKOFF;
            let retry_sleep = tokio::time::sleep(INITIAL_RETRY_BACKOFF);
            tokio::pin!(retry_sleep);
            loop {
                if *shutdown.borrow() {
                    break;
                }
                let has_retries = !pending_retries.is_empty();
                tokio::select! {
                    biased;
                    _ = shutdown.changed() => break,
                    event = changes.recv() => {
                        let mut changed = BTreeSet::<String>::new();
                        let mut lagged = 0u64;
                        match event {
                            Ok(change) => {
                                changed.insert(change.product_id);
                            }
                            Err(broadcast::error::RecvError::Lagged(skipped)) => lagged += skipped,
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                        // One load reflects every change queued before it, so
                        // fold the backlog into one refresh per product. The
                        // drain is bounded so a busy producer cannot starve it.
                        for _ in 0..changes.len() {
                            match changes.try_recv() {
                                Ok(change) => {
                                    changed.insert(change.product_id);
                                }
                                Err(broadcast::error::TryRecvError::Lagged(skipped)) => lagged += skipped,
                                Err(_) => break,
                            }
                        }
                        let targets: Vec<(String, Arc<ProductState>)> = {
                            let products = hub.products.lock().await;
                            if lagged > 0 {
                                tracing::warn!(skipped = lagged, "board change notifications lagged; refreshing tracked products");
                                products.iter().map(|(id, state)| (id.clone(), Arc::clone(state))).collect()
                            } else {
                                changed
                                    .into_iter()
                                    .filter_map(|id| products.get(&id).map(Arc::clone).map(|state| (id, state)))
                                    .collect()
                            }
                        };
                        let was_empty = pending_retries.is_empty();
                        for (product_id, result) in hub.refresh_products(targets).await {
                            match result {
                                Ok(()) => {
                                    pending_retries.remove(&product_id);
                                }
                                Err(error) => {
                                    tracing::warn!(
                                        %product_id,
                                        error = %error.message(),
                                        "failed to refresh navigator projection after board change; scheduling retry"
                                    );
                                    pending_retries.insert(product_id);
                                }
                            }
                        }
                        if pending_retries.is_empty() {
                            retry_backoff = INITIAL_RETRY_BACKOFF;
                        } else if was_empty {
                            retry_sleep.as_mut().reset(tokio::time::Instant::now() + retry_backoff);
                        }
                    }
                    _ = &mut retry_sleep, if has_retries => {
                        let targets: Vec<(String, Arc<ProductState>)> = {
                            let products = hub.products.lock().await;
                            pending_retries
                                .iter()
                                .filter_map(|id| products.get(id).map(|state| (id.clone(), Arc::clone(state))))
                                .filter(|(_, state)| *state.watchers.lock().expect("product watchers lock") > 0)
                                .collect()
                        };
                        let mut still_failing = BTreeSet::new();
                        for (product_id, result) in hub.refresh_products(targets).await {
                            if let Err(error) = result {
                                tracing::warn!(
                                    %product_id,
                                    error = %error.message(),
                                    retry_in_ms = retry_backoff.as_millis() as u64,
                                    "retry refreshing navigator projection failed"
                                );
                                still_failing.insert(product_id);
                            }
                        }
                        pending_retries = still_failing;
                        if pending_retries.is_empty() {
                            retry_backoff = INITIAL_RETRY_BACKOFF;
                        } else {
                            retry_backoff = (retry_backoff * 2).min(MAX_RETRY_BACKOFF);
                            retry_sleep.as_mut().reset(tokio::time::Instant::now() + retry_backoff);
                        }
                    }
                }
            }
        })
    }

    /// Refresh each product once, concurrently so one slow load does not hold
    /// up the rest of the batch.
    async fn refresh_products(
        &self,
        targets: Vec<(String, Arc<ProductState>)>,
    ) -> Vec<(String, Result<(), Box<Status>>)> {
        futures::future::join_all(targets.into_iter().map(|(product_id, state)| async move {
            let result = self.refresh_locked(&product_id, &state).await;
            (product_id, result)
        }))
        .await
    }

    fn next_epoch_id(&self) -> String {
        let seq = self.epoch_counter.fetch_add(1, Ordering::Relaxed);
        format!("nav-{}-{seq}", self.process_nonce)
    }

    async fn product_state(&self, product_id: &str) -> Arc<ProductState> {
        let mut products = self.products.lock().await;
        products
            .entry(product_id.to_owned())
            .or_insert_with(|| Arc::new(ProductState::new()))
            .clone()
    }

    async fn remove_if_uninitialized(&self, product_id: &str, state: &Arc<ProductState>) {
        let mut products = self.products.lock().await;
        if let Some(entry) = products.get(product_id)
            && Arc::ptr_eq(entry, state)
            && *entry.watchers.lock().expect("product watchers lock") == 0
            && entry.refresh_lock.try_lock().is_ok()
            && entry.ring.try_lock().is_ok_and(|ring| ring.is_none())
        {
            products.remove(product_id);
        }
    }

    async fn refresh_locked(&self, product_id: &str, state: &Arc<ProductState>) -> Result<(), Box<Status>> {
        let _refresh_guard = state.refresh_lock.lock().await;
        self.load_and_apply(product_id, state).await
    }

    /// Must be called while holding `state.refresh_lock`.
    async fn load_and_apply(&self, product_id: &str, state: &Arc<ProductState>) -> Result<(), Box<Status>> {
        let snapshot = self.runtime.load_navigator_snapshot(product_id).await?;
        let next_cards = filtered_card_map(snapshot.cards);
        let mut ring_guard = state.ring.lock().await;
        match ring_guard.as_mut() {
            None => {
                let epoch_id = self.next_epoch_id();
                let seq = 1u64;
                let ring = NavigatorDeltaRing::new(epoch_id.clone(), self.ring_capacity, seq, next_cards);
                let cards = ring.cards_vec();
                *ring_guard = Some(ProductRingState {
                    ring,
                    engine_revision: snapshot.revision,
                });
                let _ = state.tx.send(ProductUpdate::Reset {
                    epoch_id,
                    revision: seq,
                    cards,
                    reason: ResetReason::Unspecified,
                });
            }
            Some(current) => {
                if snapshot.revision < current.engine_revision {
                    let epoch_id = self.next_epoch_id();
                    let seq = 1u64;
                    current.ring.reset(epoch_id.clone(), seq, next_cards);
                    current.engine_revision = snapshot.revision;
                    let cards = current.ring.cards_vec();
                    tracing::info!(
                        product_id,
                        revision = snapshot.revision,
                        new_epoch = %epoch_id,
                        "navigator delta ring reset to new epoch after engine revision regression"
                    );
                    let _ = state.tx.send(ProductUpdate::Reset {
                        epoch_id,
                        revision: seq,
                        cards,
                        reason: ResetReason::EpochChanged,
                    });
                } else {
                    let next_seq = current.ring.revision().saturating_add(1);
                    match current.ring.apply_revision(next_seq, next_cards.clone()) {
                        Ok(Some(entry)) => {
                            current.engine_revision = snapshot.revision;
                            let epoch_id = current.ring.epoch_id().to_owned();
                            let _ = state.tx.send(ProductUpdate::Delta { epoch_id, entry });
                        }
                        Ok(None) => {
                            current.engine_revision = current.engine_revision.max(snapshot.revision);
                        }
                        Err(Recovery::RevisionGap | Recovery::TooManyAffected) => {
                            let epoch_id = self.next_epoch_id();
                            let seq = 1u64;
                            current.ring.reset(epoch_id.clone(), seq, next_cards);
                            current.engine_revision = snapshot.revision;
                            let cards = current.ring.cards_vec();
                            tracing::info!(
                                product_id,
                                revision = snapshot.revision,
                                new_epoch = %epoch_id,
                                "navigator delta ring reset to new epoch after revision gap"
                            );
                            let _ = state.tx.send(ProductUpdate::Reset {
                                epoch_id,
                                revision: seq,
                                cards,
                                reason: ResetReason::EpochChanged,
                            });
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Subscribe to live updates, ensure the product ring is current, and build
    /// the ordered catch-up frames for `resume_cursor`.
    async fn subscribe_and_catch_up(
        &self,
        product_id: &str,
        filter: SectionFilter,
        resume_cursor: Option<Cursor>,
    ) -> Result<
        (
            ProductWatcherGuard,
            Vec<NavigatorFrame>,
            broadcast::Receiver<ProductUpdate>,
        ),
        Box<Status>,
    > {
        let state = self.product_state(product_id).await;
        let guard = ProductWatcherGuard::enter(Arc::clone(&self.runtime), product_id.to_owned(), Arc::clone(&state));
        let refresh_guard = state.refresh_lock.lock().await;
        // Subscribe BEFORE loading/reading the ring so no update published after
        // catch-up can slip between catch-up and live streaming.
        let rx = state.tx.subscribe();
        if let Err(error) = self.load_and_apply(product_id, &state).await {
            drop(refresh_guard);
            drop(guard);
            self.remove_if_uninitialized(product_id, &state).await;
            return Err(error);
        }
        let ring_guard = state.ring.lock().await;
        let current = ring_guard
            .as_ref()
            .expect("load_and_apply must initialize the product delta ring");
        let frames = catch_up_frames_from_ring(&current.ring, filter, resume_cursor.as_ref());
        Ok((guard, frames, rx))
    }

    /// Build catch-up frames directly from the current ring (used on lag/gap).
    async fn catch_up_from_ring(
        &self,
        product_id: &str,
        filter: SectionFilter,
        resume_cursor: Option<Cursor>,
    ) -> Result<Vec<NavigatorFrame>, Box<Status>> {
        let state = self.product_state(product_id).await;
        let refresh_guard = state.refresh_lock.lock().await;
        if state.ring.lock().await.is_none()
            && let Err(error) = self.load_and_apply(product_id, &state).await
        {
            drop(refresh_guard);
            self.remove_if_uninitialized(product_id, &state).await;
            return Err(error);
        }
        let ring_guard = state.ring.lock().await;
        let current = ring_guard.as_ref().expect("product delta ring must be initialized");
        Ok(catch_up_frames_from_ring(&current.ring, filter, resume_cursor.as_ref()))
    }
}

#[derive(Clone)]
pub(crate) struct Boards {
    pub pending_clients: crate::pending_work::PendingWorkClients,
    pub auth: ClientAuthInterceptor,
    pub hub: Option<Arc<NavigatorHub>>,
    pub shutdown: watch::Receiver<bool>,
}

enum WatchEvent {
    Shutdown,
    Interrupt,
    Update(Result<ProductUpdate, broadcast::error::RecvError>),
}

impl Boards {
    fn hub(&self) -> Result<&Arc<NavigatorHub>, Box<Status>> {
        self.hub
            .as_ref()
            .ok_or_else(|| Status::failed_precondition("board runtime is not configured").into())
    }

    async fn load_review_guide(
        &self,
        mut request: Request<GetReviewGuideRequest>,
    ) -> Result<GetReviewGuideResponse, Box<Status>> {
        let _caller = self.auth.authorize_operator(&mut request)?;
        request
            .get_ref()
            .validate()
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        if !self.auth.flags.is_enabled(CLIENT_REVIEW_GUIDE_FLAG) {
            return Err(Status::unimplemented("review-guide/1 is not available").into());
        }
        let input = request.into_inner();
        self.hub()?
            .runtime()
            .get_review_guide(&input.work_item_id, input.on_open)
            .await
    }

    async fn load_work_item_document(
        &self,
        mut request: Request<GetWorkItemDocumentRequest>,
    ) -> Result<String, Box<Status>> {
        let _caller = self.auth.authorize_operator(&mut request)?;
        request
            .get_ref()
            .validate()
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        if !self.auth.flags.is_enabled(CLIENT_WORK_ITEM_DOCUMENT_FLAG) {
            return Err(Status::unimplemented("work-item-document/1 is not available").into());
        }
        let input = request.into_inner();
        self.hub()?.runtime().get_work_item_document(&input.work_item_id).await
    }
}

#[tonic::async_trait]
impl board_service_server::BoardService for Boards {
    async fn list_pending_work(
        &self,
        mut request: Request<ListPendingWorkRequest>,
    ) -> Result<Response<ListPendingWorkResponse>, Status> {
        self.pending_clients
            .authorize(&self.auth, &mut request)
            .await
            .map_err(|e| *e)?;
        request
            .get_ref()
            .validate()
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let response = self
            .hub()
            .map_err(|e| *e)?
            .runtime()
            .list_pending_work(&request.into_inner().product_id)
            .await
            .map_err(|e| *e)?;
        if prost::Message::encoded_len(&response) > 3 * 1024 * 1024 {
            return Err(Status::resource_exhausted(
                "Pending work exceeds the phone reply limit.",
            ));
        }
        Ok(Response::new(response))
    }

    async fn start_work_item(
        &self,
        mut request: Request<StartWorkItemRequest>,
    ) -> Result<Response<StartWorkItemResponse>, Status> {
        let caller = self
            .pending_clients
            .authorize(&self.auth, &mut request)
            .await
            .map_err(|e| *e)?;
        request
            .get_ref()
            .validate()
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let response = self
            .hub()
            .map_err(|e| *e)?
            .runtime()
            .start_work_item(caller, &request.into_inner().work_item_id)
            .await
            .map_err(|e| *e)?;
        Ok(Response::new(response))
    }

    type WatchNavigatorStream = BoxStream<'static, Result<NavigatorFrame, Status>>;

    async fn watch_navigator(
        &self,
        mut request: Request<WatchNavigatorRequest>,
    ) -> Result<Response<Self::WatchNavigatorStream>, Status> {
        let caller = self.auth.authorize_operator(&mut request).map_err(|error| *error)?;
        let mut gate = RemoteStreamGate::open(&self.auth, caller).map_err(|error| *error)?;
        let input = request.into_inner();
        let filter = SectionFilter::from_proto(&input.sections);
        let hub = Arc::clone(self.hub().map_err(|error| *error)?);
        let product_id = input.product_id;
        let (watcher_guard, mut catch_up, mut updates) = hub
            .subscribe_and_catch_up(&product_id, filter, input.resume_cursor)
            .await
            .map_err(|error| *error)?;
        let flags = self.auth.flags.clone();
        let questions_enabled = flags.is_enabled(CLIENT_OWNER_QUESTIONS_FLAG);
        for frame in &mut catch_up {
            if !flags.is_enabled(CLIENT_MERGE_WHEN_READY_FLAG) {
                strip_merge_from_frame(frame);
            }
            owner_questions::strip_owner_questions_from_frame(frame, filter.needs_attention, questions_enabled);
        }
        let mut cursor_state = StreamCursor::default();
        for frame in &catch_up {
            cursor_state.observe_frame(frame);
        }
        let mut shutdown = self.shutdown.clone();
        let buffer_shutdown = shutdown.clone();
        let stream_flags = flags.clone();
        let catch_up_stream = gated_replay(catch_up, gate.clone(), shutdown.clone());
        let live_stream = async_stream::try_stream! {
            let _watcher_guard = watcher_guard;
            loop {
                if *shutdown.borrow() {
                    break;
                }
                gate.check().map_err(|error| *error)?;
                let event = tokio::select! {
                    biased;
                    _ = shutdown.changed() => WatchEvent::Shutdown,
                    _ = gate.interrupted() => WatchEvent::Interrupt,
                    update = updates.recv() => WatchEvent::Update(update),
                };
                match event {
                    WatchEvent::Shutdown => break,
                    WatchEvent::Interrupt => {}
                    WatchEvent::Update(Ok(ProductUpdate::Delta { epoch_id, entry })) => {
                        if epoch_id != cursor_state.epoch_id {
                            continue;
                        }
                        if entry.revision <= cursor_state.revision {
                            continue;
                        }
                        if entry.base_revision != cursor_state.revision {
                            let resume = cursor_state.as_cursor();
                            let frames = hub
                                .catch_up_from_ring(&product_id, filter, resume)
                                .await
                                .map_err(|error| *error)?;
                            for mut frame in frames {
                                if !stream_flags.is_enabled(CLIENT_MERGE_WHEN_READY_FLAG) {
                                    strip_merge_from_frame(&mut frame);
                                }
                                owner_questions::strip_owner_questions_from_frame(
                                    &mut frame,
                                    filter.needs_attention,
                                    stream_flags.is_enabled(CLIENT_OWNER_QUESTIONS_FLAG),
                                );
                                cursor_state.observe_frame(&frame);
                                gate.check().map_err(|error| *error)?;
                                yield frame;
                            }
                            continue;
                        }
                        let mut frame = delta_frame(&epoch_id, &entry, filter);
                        if !stream_flags.is_enabled(CLIENT_MERGE_WHEN_READY_FLAG) {
                            strip_merge_from_frame(&mut frame);
                        }
                        owner_questions::strip_owner_questions_from_frame(
                            &mut frame,
                            filter.needs_attention,
                                    stream_flags.is_enabled(CLIENT_OWNER_QUESTIONS_FLAG),
                        );
                        cursor_state.observe_frame(&frame);
                        yield frame;
                    }
                    WatchEvent::Update(Ok(ProductUpdate::Reset { epoch_id, revision, cards, reason })) => {
                        if epoch_id == cursor_state.epoch_id && revision == cursor_state.revision {
                            continue;
                        }
                        let frames = snapshot_frames(&epoch_id, revision, &cards, reason, filter);
                        for mut frame in frames {
                            if !stream_flags.is_enabled(CLIENT_MERGE_WHEN_READY_FLAG) {
                                strip_merge_from_frame(&mut frame);
                            }
                            owner_questions::strip_owner_questions_from_frame(
                                &mut frame,
                                filter.needs_attention,
                                    stream_flags.is_enabled(CLIENT_OWNER_QUESTIONS_FLAG),
                            );
                            cursor_state.observe_frame(&frame);
                            gate.check().map_err(|error| *error)?;
                            yield frame;
                        }
                    }
                    WatchEvent::Update(Err(broadcast::error::RecvError::Lagged(_))) => {
                        let resume = cursor_state.as_cursor();
                        let frames = hub
                            .catch_up_from_ring(&product_id, filter, resume)
                            .await
                            .map_err(|error| *error)?;
                        for mut frame in frames {
                            if !stream_flags.is_enabled(CLIENT_MERGE_WHEN_READY_FLAG) {
                                strip_merge_from_frame(&mut frame);
                            }
                            owner_questions::strip_owner_questions_from_frame(
                                &mut frame,
                                filter.needs_attention,
                                    stream_flags.is_enabled(CLIENT_OWNER_QUESTIONS_FLAG),
                            );
                            cursor_state.observe_frame(&frame);
                            gate.check().map_err(|error| *error)?;
                            yield frame;
                        }
                    }
                    WatchEvent::Update(Err(broadcast::error::RecvError::Closed)) => {
                        Err(Status::unavailable("the board stream is no longer running"))?;
                    }
                }
            }
        };
        let buffered_live: BoxStream<'static, Result<NavigatorFrame, Status>> =
            if let Some(limits) = ClientApiLimits::for_flags(&flags) {
                buffered_stream_with_shutdown(
                    Box::pin(live_stream),
                    limits.stream_buffer_capacity,
                    flags,
                    buffer_shutdown,
                )
            } else {
                Box::pin(live_stream)
            };
        let boxed: BoxStream<'static, Result<NavigatorFrame, Status>> = catch_up_stream.chain(buffered_live).boxed();
        Ok(Response::new(boxed))
    }

    async fn get_work_item(&self, mut request: Request<GetWorkItemRequest>) -> Result<Response<WorkItem>, Status> {
        let _caller = self.auth.authorize_operator(&mut request).map_err(|error| *error)?;
        let work_item_id = request.into_inner().work_item_id;
        let mut item = self
            .hub()
            .map_err(|error| *error)?
            .runtime()
            .get_work_item(&work_item_id)
            .await
            .map_err(|error| *error)?;
        if !self.auth.flags.is_enabled(CLIENT_REVIEW_GUIDE_FLAG) {
            item.review_guide = None;
        }
        if !self.auth.flags.is_enabled(CLIENT_WORK_ITEM_DOCUMENT_FLAG) {
            item.document = None;
            item.review_guide_absence_reason = None;
        }
        if !self.auth.flags.is_enabled(CLIENT_MERGE_WHEN_READY_FLAG)
            && let Some(card) = item.card.as_mut()
        {
            card.merge = None;
        }
        if !self.auth.flags.is_enabled(CLIENT_WORK_ITEM_SCREENSHOTS_FLAG) {
            item.screenshots_available = false;
        }
        if !self.auth.flags.is_enabled(CLIENT_OWNER_QUESTIONS_FLAG) {
            owner_questions::strip_owner_questions_from_work_item(&mut item);
        }
        Ok(Response::new(item))
    }

    async fn get_review_guide(
        &self,
        request: Request<GetReviewGuideRequest>,
    ) -> Result<Response<GetReviewGuideResponse>, Status> {
        let guide = self.load_review_guide(request).await.map_err(|error| *error)?;
        refuse_unary_oversize(&guide).map_err(|error| *error)?;
        Ok(Response::new(guide))
    }

    type GetReviewGuideStreamStream = BoxStream<'static, Result<ReviewGuideChunk, Status>>;

    async fn get_review_guide_stream(
        &self,
        request: Request<GetReviewGuideRequest>,
    ) -> Result<Response<Self::GetReviewGuideStreamStream>, Status> {
        let guide = self.load_review_guide(request).await.map_err(|error| *error)?;
        let chunks = chunks_from_response(guide);
        let stream = async_stream::try_stream! {
            for chunk in chunks {
                yield chunk;
            }
        };
        Ok(Response::new(Box::pin(stream)))
    }

    async fn list_work_item_screenshots(
        &self,
        mut request: Request<ListWorkItemScreenshotsRequest>,
    ) -> Result<Response<ListWorkItemScreenshotsResponse>, Status> {
        let _caller = self.auth.authorize_operator(&mut request).map_err(|error| *error)?;
        if !self.auth.flags.is_enabled(CLIENT_WORK_ITEM_SCREENSHOTS_FLAG) {
            return Err(Status::unimplemented("work-item-screenshots/1 is not available"));
        }
        request
            .get_ref()
            .validate()
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        let work_item_id = request.into_inner().work_item_id;
        let list = self
            .hub()
            .map_err(|error| *error)?
            .runtime()
            .list_work_item_screenshots(&work_item_id)
            .await
            .map_err(|error| *error)?;
        Ok(Response::new(ListWorkItemScreenshotsResponse {
            root_id: list.root_id,
            screenshots: list.screenshots.iter().map(screenshot_to_proto).collect(),
            current_revision_seq: list.current_revision_seq,
        }))
    }

    type GetWorkItemScreenshotStream = BoxStream<'static, Result<WorkItemScreenshotChunk, Status>>;

    async fn get_work_item_screenshot(
        &self,
        mut request: Request<GetWorkItemScreenshotRequest>,
    ) -> Result<Response<Self::GetWorkItemScreenshotStream>, Status> {
        let _caller = self.auth.authorize_operator(&mut request).map_err(|error| *error)?;
        if !self.auth.flags.is_enabled(CLIENT_WORK_ITEM_SCREENSHOTS_FLAG) {
            return Err(Status::unimplemented("work-item-screenshots/1 is not available"));
        }
        request
            .get_ref()
            .validate()
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        let input = request.into_inner();
        let content = self
            .hub()
            .map_err(|error| *error)?
            .runtime()
            .get_work_item_screenshot(&input.work_item_id, &input.screenshot_id)
            .await
            .map_err(|error| *error)?;
        let metadata = screenshot_to_proto(&content.screenshot);
        let total = content.screenshot.byte_len;
        let reader = Arc::new(std::sync::Mutex::new(content.reader));
        let stream = async_stream::try_stream! {
            if total == 0 {
                yield WorkItemScreenshotChunk {
                    screenshot: Some(metadata),
                    offset: 0,
                    data: Vec::new(),
                    eof: true,
                };
            } else {
                let mut offset = 0u64;
                while offset < total {
                    let reader = Arc::clone(&reader);
                    let (data, read) = tokio::task::spawn_blocking(move || {
                        let mut reader = reader
                            .lock()
                            .map_err(|_| Box::new(Status::internal("screenshot reader is unavailable")))?;
                        let mut buffer = vec![0u8; SCREENSHOT_CHUNK];
                        let read = reader
                            .read(&mut buffer)
                            .map_err(|error| Box::new(Status::internal(format!("failed to read screenshot: {error}"))))?;
                        buffer.truncate(read);
                        Ok::<_, Box<Status>>((buffer, read))
                    })
                    .await
                    .map_err(|error| Status::internal(format!("screenshot read task failed: {error}")))?
                    .map_err(|error| *error)?;
                    if read == 0 {
                        Err(Status::data_loss("screenshot ended before its declared size"))?;
                    }
                    let mut data = data;
                    let remaining = (total - offset) as usize;
                    if data.len() > remaining {
                        data.truncate(remaining);
                    }
                    let starts_at = offset;
                    offset += data.len() as u64;
                    let eof = offset >= total;
                    yield WorkItemScreenshotChunk {
                        screenshot: if starts_at == 0 { Some(metadata.clone()) } else { None },
                        offset: starts_at,
                        data,
                        eof,
                    };
                    if eof {
                        break;
                    }
                }
            }
        };
        Ok(Response::new(Box::pin(stream)))
    }

    type GetWorkItemDocumentStreamStream = BoxStream<'static, Result<WorkItemDocumentChunk, Status>>;

    async fn get_work_item_document_stream(
        &self,
        request: Request<GetWorkItemDocumentRequest>,
    ) -> Result<Response<Self::GetWorkItemDocumentStreamStream>, Status> {
        let markdown = self.load_work_item_document(request).await.map_err(|error| *error)?;
        let chunks = chunks_from_markdown(markdown);
        let stream = async_stream::try_stream! {
            for chunk in chunks {
                yield chunk;
            }
        };
        Ok(Response::new(Box::pin(stream)))
    }

    async fn merge_when_ready(
        &self,
        mut request: Request<MergeWhenReadyRequest>,
    ) -> Result<Response<MergeWhenReadyResponse>, Status> {
        let caller = self.auth.authorize_operator(&mut request).map_err(|error| *error)?;
        request
            .get_ref()
            .validate()
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        if !self.auth.flags.is_enabled(CLIENT_MERGE_WHEN_READY_FLAG) {
            return Err(Status::unimplemented("merge-when-ready/1 is not available"));
        }
        crate::session_service::touch_caller(&self.auth.store, &caller, None)
            .await
            .map_err(|error| *error)?;
        let write_caller = match caller {
            CallerIdentity::RemotePairedDevice(device) => BoardWriteCaller::PairedDevice {
                device_id: device.device_id,
            },
            CallerIdentity::LocalUnix {
                credentials,
                peer_class: LocalPeerClass::Operator,
            } => BoardWriteCaller::LocalOperator { pid: credentials.pid },
            _ => return Err(Status::permission_denied("operator access required")),
        };
        let response = self
            .hub()
            .map_err(|error| *error)?
            .runtime()
            .merge_when_ready(write_caller, request.into_inner())
            .await
            .map_err(|error| *error)?;
        Ok(Response::new(response))
    }

    async fn answer_owner_question(
        &self,
        mut request: Request<AnswerOwnerQuestionRequest>,
    ) -> Result<Response<AnswerOwnerQuestionResponse>, Status> {
        let caller = self.auth.authorize_operator(&mut request).map_err(|error| *error)?;
        request
            .get_ref()
            .validate()
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        if !self.auth.flags.is_enabled(CLIENT_ANSWER_OWNER_QUESTIONS_FLAG) {
            return Err(Status::unimplemented("answer-owner-questions/1 is not available"));
        }
        crate::session_service::touch_caller(&self.auth.store, &caller, None)
            .await
            .map_err(|error| *error)?;
        let write_caller = match caller {
            CallerIdentity::RemotePairedDevice(device) => BoardWriteCaller::PairedDevice {
                device_id: device.device_id,
            },
            CallerIdentity::LocalUnix {
                credentials,
                peer_class: LocalPeerClass::Operator,
            } => BoardWriteCaller::LocalOperator { pid: credentials.pid },
            _ => return Err(Status::permission_denied("operator access required")),
        };
        let response = self
            .hub()
            .map_err(|error| *error)?
            .runtime()
            .answer_owner_question(write_caller, request.into_inner())
            .await
            .map_err(|error| *error)?;
        Ok(Response::new(response))
    }

    async fn set_description_checklist_item(
        &self,
        mut request: Request<SetDescriptionChecklistItemRequest>,
    ) -> Result<Response<WorkItem>, Status> {
        let caller = self.auth.authorize_operator(&mut request).map_err(|error| *error)?;
        request
            .get_ref()
            .validate()
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        crate::session_service::touch_caller(&self.auth.store, &caller, None)
            .await
            .map_err(|error| *error)?;
        let write_caller = match caller {
            CallerIdentity::RemotePairedDevice(device) => BoardWriteCaller::PairedDevice {
                device_id: device.device_id,
            },
            CallerIdentity::LocalUnix {
                credentials,
                peer_class: LocalPeerClass::Operator,
            } => BoardWriteCaller::LocalOperator { pid: credentials.pid },
            _ => return Err(Status::permission_denied("operator access required")),
        };
        let item = self
            .hub()
            .map_err(|error| *error)?
            .runtime()
            .set_description_checklist_item(write_caller, request.into_inner())
            .await
            .map_err(|error| *error)?;
        Ok(Response::new(item))
    }

    async fn list_attachments(
        &self,
        request: Request<ListAttachmentsRequest>,
    ) -> Result<Response<ListAttachmentsResponse>, Status> {
        request
            .get_ref()
            .validate()
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        let req = request.into_inner();
        let offset = usize::try_from(req.offset).map_err(|_| Status::invalid_argument("offset out of range"))?;
        let response = self
            .hub()
            .map_err(|error| *error)?
            .runtime()
            .list_attachments(req.work_item_id.as_deref())
            .await
            .map_err(|error| *error)?;
        let (attachments, next_offset) =
            crate::paginate_by_bytes(response.attachments, offset, boss_protocol_client::DEFAULT_PAGE_BYTES);
        Ok(Response::new(ListAttachmentsResponse {
            attachments,
            next_offset,
        }))
    }
}

fn strip_merge_from_frame(frame: &mut NavigatorFrame) {
    match frame.body.as_mut() {
        Some(navigator_frame::Body::Snapshot(snapshot)) => {
            for card in &mut snapshot.cards {
                card.merge = None;
            }
        }
        Some(navigator_frame::Body::Delta(delta)) => {
            for card in &mut delta.upserted_cards {
                card.merge = None;
            }
        }
        Some(navigator_frame::Body::CaughtUp(_)) | None => {}
    }
}

#[derive(Default)]
struct StreamCursor {
    epoch_id: String,
    revision: u64,
}

impl StreamCursor {
    fn observe_frame(&mut self, frame: &NavigatorFrame) {
        if let Some(cursor) = &frame.cursor {
            self.epoch_id = cursor.epoch_id.clone();
            self.revision = cursor.seq;
        }
    }

    fn as_cursor(&self) -> Option<Cursor> {
        if self.epoch_id.is_empty() {
            None
        } else {
            Some(Cursor {
                epoch_id: self.epoch_id.clone(),
                seq: self.revision,
            })
        }
    }
}

fn filtered_card_map(cards: Vec<NavigatorCard>) -> BTreeMap<String, NavigatorCard> {
    cards
        .into_iter()
        .filter(|card| {
            matches!(
                NavigatorSection::try_from(card.section),
                Ok(NavigatorSection::Ready | NavigatorSection::Working | NavigatorSection::NeedsAttention)
            )
        })
        .map(|card| (card.root_id.clone(), card))
        .collect()
}

fn catch_up_frames_from_ring(
    ring: &NavigatorDeltaRing<NavigatorCard>,
    filter: SectionFilter,
    resume_cursor: Option<&Cursor>,
) -> Vec<NavigatorFrame> {
    let resume = resume_cursor.map(|cursor| (cursor.epoch_id.as_str(), cursor.seq));
    match ring.catch_up(resume) {
        CatchUpPlan::Snapshot {
            epoch_id,
            revision,
            cards,
            reason,
        } => snapshot_frames(&epoch_id, revision, &cards, proto_reset_reason(reason), filter),
        CatchUpPlan::Deltas {
            epoch_id,
            revision,
            deltas,
        } => {
            let mut frames = Vec::with_capacity(deltas.len() + 1);
            for entry in deltas {
                frames.push(delta_frame(&epoch_id, &entry, filter));
            }
            frames.push(nav_frame(
                &epoch_id,
                revision,
                navigator_frame::Body::CaughtUp(CaughtUp {}),
            ));
            frames
        }
    }
}

fn proto_reset_reason(reason: NavigatorResetReason) -> ResetReason {
    match reason {
        NavigatorResetReason::Unspecified => ResetReason::Unspecified,
        NavigatorResetReason::EpochChanged => ResetReason::EpochChanged,
        NavigatorResetReason::CursorExpired => ResetReason::CursorExpired,
    }
}

fn snapshot_frames(
    epoch_id: &str,
    revision: u64,
    all_cards: &[NavigatorCard],
    reset_reason: ResetReason,
    filter: SectionFilter,
) -> Vec<NavigatorFrame> {
    let mut cards: Vec<NavigatorCard> = all_cards
        .iter()
        .filter(|card| filter.matches(card.section))
        .cloned()
        .collect();
    sort_navigator_cards(&mut cards);
    vec![
        nav_frame(
            epoch_id,
            revision,
            navigator_frame::Body::Snapshot(NavigatorSnapshot {
                cards,
                reset_reason: reset_reason as i32,
            }),
        ),
        nav_frame(epoch_id, revision, navigator_frame::Body::CaughtUp(CaughtUp {})),
    ]
}

fn delta_frame(epoch_id: &str, entry: &NavigatorDeltaEntry<NavigatorCard>, filter: SectionFilter) -> NavigatorFrame {
    let mut upserted_cards = Vec::new();
    let mut removed: BTreeSet<String> = entry.removed_root_ids.iter().cloned().collect();
    for card in &entry.upserted {
        if filter.matches(card.section) {
            upserted_cards.push(card.clone());
        } else {
            removed.insert(card.root_id.clone());
        }
    }
    sort_navigator_cards(&mut upserted_cards);
    nav_frame(
        epoch_id,
        entry.revision,
        navigator_frame::Body::Delta(NavigatorDelta {
            base_seq: entry.base_revision,
            upserted_cards,
            removed_root_ids: removed.into_iter().collect(),
        }),
    )
}

fn nav_frame(epoch_id: &str, seq: u64, body: navigator_frame::Body) -> NavigatorFrame {
    NavigatorFrame {
        cursor: Some(Cursor {
            epoch_id: epoch_id.to_owned(),
            seq,
        }),
        body: Some(body),
    }
}

/// Match `NavigatorStreamStore.swift`: section raw value ascending, then
/// `sort_key` UTF-8 bytes ascending, then `root_id` ascending.
pub fn sort_navigator_cards(cards: &mut [NavigatorCard]) {
    cards.sort_by(|left, right| {
        left.section
            .cmp(&right.section)
            .then_with(|| left.sort_key.as_bytes().cmp(right.sort_key.as_bytes()))
            .then_with(|| left.root_id.cmp(&right.root_id))
    });
}

/// Map a domain [`boss_protocol::NavigatorSection`] to the v1 gRPC enum.
/// Sections outside v1 (`NeedsAttention`, `Backlog`, `Landed`, `Unknown`) map
/// to [`NavigatorSection::Unspecified`].
pub fn proto_navigator_section(section: boss_protocol::NavigatorSection) -> NavigatorSection {
    match section {
        boss_protocol::NavigatorSection::Ready => NavigatorSection::Ready,
        boss_protocol::NavigatorSection::Working => NavigatorSection::Working,
        boss_protocol::NavigatorSection::NeedsAttention
        | boss_protocol::NavigatorSection::Backlog
        | boss_protocol::NavigatorSection::Landed
        | boss_protocol::NavigatorSection::Unknown => NavigatorSection::Unspecified,
    }
}

/// Build a v1 [`NavigatorCard`] from an authoritative [`boss_protocol::Task`]
/// carrying a root [`boss_protocol::NavigatorProjection`].
///
/// Returns `None` when the task has no projection or is folded into another
/// root (`root: None`). When `only_v1_sections` is true, cards outside `Ready`
/// and `Working` also return `None`.
pub fn navigator_card_from_task(task: &boss_protocol::Task, only_v1_sections: bool) -> Option<NavigatorCard> {
    navigator_card_from_task_with_merge(task, only_v1_sections, None)
}

/// Like [`navigator_card_from_task`], attaching `NavigatorCard.merge` when
/// `merge_facts` is `Some` and retaining active/dropped-out merge items in
/// `NavigatorSection::Ready` when `only_v1_sections` is true.
pub fn navigator_card_from_task_with_merge(
    task: &boss_protocol::Task,
    only_v1_sections: bool,
    merge_facts: Option<&boss_work_db::BoardMergeFacts>,
) -> Option<NavigatorCard> {
    navigator_card_from_task_with_facts(task, only_v1_sections, merge_facts, &[])
}

/// Like [`navigator_card_from_task_with_merge`], also attaching family open
/// owner-question summaries. Open owner questions take precedence over active
/// merges, Working, and Ready placement, setting `section` to
/// `NAVIGATOR_SECTION_NEEDS_ATTENTION` and `sort_key` to oldest question first.
pub fn navigator_card_from_task_with_facts(
    task: &boss_protocol::Task,
    only_v1_sections: bool,
    merge_facts: Option<&boss_work_db::BoardMergeFacts>,
    owner_questions: &[OwnerQuestionSummary],
) -> Option<NavigatorCard> {
    let projection = task.navigator.as_deref()?;
    let root = projection.root.as_ref()?;
    let has_open_questions = !owner_questions.is_empty();
    let is_human_task_attention = root.section == boss_protocol::NavigatorSection::NeedsAttention
        && root.actions.iter().any(|action| {
            matches!(
                action,
                boss_protocol::NavigatorAction::Attention {
                    kind: boss_protocol::NavigatorHumanAction::HumanTask,
                    ..
                }
            )
        });
    let mut section = if has_open_questions || is_human_task_attention {
        NavigatorSection::NeedsAttention
    } else {
        proto_navigator_section(root.section)
    };
    if section == NavigatorSection::Unspecified
        && merge_facts.is_some_and(|facts| {
            crate::merge_status::retain_in_ready_section(task)
                || (!task.status.is_terminal() && facts.preparations.contains_key(&task.id))
        })
    {
        section = NavigatorSection::Ready;
    }
    if only_v1_sections && section == NavigatorSection::Unspecified {
        return None;
    }
    let activity_label = match &root.reason {
        boss_protocol::NavigatorReason::Active { activity } => activity.label().to_owned(),
        _ => root.reason_label.clone(),
    };
    let activities = root
        .activities
        .iter()
        .map(|activity| NavigatorActivity {
            execution_id: activity.execution_id.clone(),
            work_item_id: activity.task_id.clone(),
            run_id: activity.run_id.clone(),
            label: activity_label.clone(),
            started_at_ms: activity
                .started_at
                .filter(|&ts| ts > 0)
                .and_then(|ts| u64::try_from(ts).ok())
                .and_then(|secs| secs.checked_mul(1000)),
        })
        .collect();
    let ci_status = card_ci_status(task);
    let merge_readiness = task
        .merge_popover_status
        .as_ref()
        .map(|status| status.summary.clone())
        .or_else(|| task.pr_mergeable_state.clone())
        .unwrap_or_default();
    let merge_readiness_tone = task
        .merge_popover_status
        .as_ref()
        .map(|status| status.tone.clone())
        .unwrap_or_default();
    let merge = merge_facts.map(|facts| crate::merge_status::work_item_merge_from_task(task, facts));
    // Keep all open questions ("0|" and "1|") strictly ahead of human tasks.
    // Also carried on the card so that stripping questions can keep it.
    let human_task_sort_key = is_human_task_attention.then(|| format!("2|{}", root.sort_key));
    let sort_key = if has_open_questions {
        owner_questions::sort_key(owner_questions, &projection.root_task_id)
    } else if let Some(key) = &human_task_sort_key {
        key.clone()
    } else {
        merge
            .as_ref()
            .filter(|merge| {
                matches!(
                    merge.state(),
                    MergeState::Requested | MergeState::Waiting | MergeState::InQueue | MergeState::Merged
                )
            })
            .map(|_| crate::merge_status::merging_sort_key(task))
            .unwrap_or_else(|| root.sort_key.clone())
    };
    Some(NavigatorCard {
        root_id: projection.root_task_id.clone(),
        product_id: task.product_id.clone(),
        title: task.name.clone(),
        section: section as i32,
        sort_key,
        reason_label: root.reason_label.clone(),
        activities,
        pr_url: task.pr_url.clone(),
        ci_status,
        merge_readiness,
        merge_readiness_tone,
        short_id: task.short_id.and_then(|id| u64::try_from(id).ok()),
        merge,
        owner_questions: owner_questions.to_vec(),
        human_driven: task.human_driven,
        human_task_sort_key,
    })
}

/// Build a v1 [`WorkItem`] from a [`boss_protocol::Task`] and its optional
/// owning root [`NavigatorCard`].
pub fn work_item_from_task(task: &boss_protocol::Task, root_card: Option<NavigatorCard>) -> WorkItem {
    let root_id = root_card
        .as_ref()
        .map(|card| card.root_id.clone())
        .or_else(|| {
            task.navigator
                .as_deref()
                .map(|projection| projection.root_task_id.clone())
        })
        .unwrap_or_else(|| task.id.clone());
    WorkItem {
        work_item_id: task.id.clone(),
        root_id,
        product_id: task.product_id.clone(),
        title: task.name.clone(),
        description_markdown: task.description.clone(),
        status: task.status.as_str().to_owned(),
        card: root_card,
        short_id: task.short_id.and_then(|id| u64::try_from(id).ok()),
        review_guide: None,
        // Set by the phone GetWorkItem path after checking the revision
        // chain. The generic mapper has no attachment-store authority.
        screenshots_available: false,
        owner_questions: Vec::new(),
        document: None,
        review_guide_absence_reason: None,
    }
}

fn screenshot_to_proto(screenshot: &ScreenshotMetadata) -> WorkItemScreenshot {
    WorkItemScreenshot {
        screenshot_id: screenshot.screenshot_id.clone(),
        execution_id: screenshot.execution_id.clone(),
        work_item_id: screenshot.work_item_id.clone(),
        caption: screenshot.caption.clone(),
        media_type: screenshot.media_type.clone(),
        pixel_width: screenshot.pixel_width,
        pixel_height: screenshot.pixel_height,
        byte_len: screenshot.byte_len,
        source_name: screenshot.source_name.clone(),
        created_at: screenshot.created_at.clone(),
        reclaimed_at: screenshot.reclaimed_at.clone(),
        revision_seq: screenshot.revision_seq,
    }
}

pub use boss_protocol_client_convert::attachment_to_proto;

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::{
        NavigatorActivityRef, NavigatorReason, NavigatorRevisionSummary, NavigatorRoot, TaskCiOverallState,
        TaskCiState, TaskKind, TaskStatus,
    };

    fn card(root_id: &str, section: NavigatorSection, sort_key: &str) -> NavigatorCard {
        NavigatorCard {
            root_id: root_id.into(),
            product_id: "prod".into(),
            title: root_id.into(),
            section: section as i32,
            sort_key: sort_key.into(),
            reason_label: "reason".into(),
            activities: vec![],
            pr_url: None,
            ci_status: String::new(),
            merge_readiness: String::new(),
            merge_readiness_tone: String::new(),
            short_id: None,
            merge: None,
            owner_questions: vec![],
            human_driven: false,
            human_task_sort_key: None,
        }
    }

    #[test]
    fn delta_frame_moves_cards_leaving_requested_section_into_removed() {
        let entry = NavigatorDeltaEntry {
            base_revision: 1,
            revision: 2,
            upserted: vec![
                card("a", NavigatorSection::Ready, "0"),
                card("b", NavigatorSection::Working, "1"),
            ],
            removed_root_ids: vec!["c".into()],
        };
        let working_only = delta_frame(
            "e1",
            &entry,
            SectionFilter::from_proto(&[NavigatorSection::Working as i32]),
        );
        let Some(navigator_frame::Body::Delta(delta)) = working_only.body else {
            panic!("expected delta body");
        };
        assert_eq!(delta.base_seq, 1);
        assert_eq!(
            delta
                .upserted_cards
                .iter()
                .map(|c| c.root_id.as_str())
                .collect::<Vec<_>>(),
            ["b"]
        );
        assert_eq!(delta.removed_root_ids, ["a", "c"]);
    }

    #[test]
    fn navigator_card_from_task_maps_authoritative_fields_and_filters_sections() {
        let mut task = boss_protocol::Task::builder()
            .id("task-1")
            .product_id("prod-1")
            .name("Ship streaming")
            .description("Body markdown")
            .created_at("1")
            .updated_at("1")
            .kind(TaskKind::Task)
            .status(TaskStatus::Active)
            .short_id(42)
            .pr_url("https://github.com/spinyfin/mono/pull/99")
            .ci_state(TaskCiState::builder().state(TaskCiOverallState::Passing).build())
            .build();
        task.merge_popover_status = Some(
            boss_protocol::MergePopoverStatus::builder()
                .request_merge(false)
                .summary("Merge: GitHub unavailable")
                .detail("Boss will retry.")
                .tone("progress")
                .build(),
        );
        task.navigator = Some(Box::new(boss_protocol::NavigatorProjection {
            version: boss_protocol::NAVIGATOR_PROJECTION_VERSION,
            root_task_id: "task-1".into(),
            root: Some(
                NavigatorRoot::builder()
                    .activities(vec![
                        NavigatorActivityRef {
                            execution_id: "exec-1".into(),
                            task_id: "task-1".into(),
                            run_id: Some("run-1".into()),
                            started_at: Some(1_766_540_000),
                        },
                        NavigatorActivityRef {
                            execution_id: "exec-2".into(),
                            task_id: "task-1".into(),
                            run_id: None,
                            started_at: Some(0),
                        },
                    ])
                    .default_detail(boss_protocol::NavigatorDetail::Activity)
                    .reason(NavigatorReason::Active {
                        activity: boss_protocol::NavigatorActivityKind::Implementing,
                    })
                    .reason_label("Implementing")
                    .revisions(NavigatorRevisionSummary::default())
                    .section(boss_protocol::NavigatorSection::Working)
                    .sort_key("1-0001")
                    .build(),
            ),
        }));

        let card = navigator_card_from_task(&task, true).expect("working card");
        assert_eq!(card.root_id, "task-1");
        assert_eq!(card.section, NavigatorSection::Working as i32);
        assert_eq!(card.sort_key, "1-0001");
        assert_eq!(card.ci_status, "passing");
        assert_eq!(card.merge_readiness, "Merge: GitHub unavailable");
        assert_eq!(card.merge_readiness_tone, "progress");
        assert_eq!(card.short_id, Some(42));
        assert_eq!(card.activities.len(), 2);
        assert_eq!(card.activities[0].label, "Implementing");
        assert_eq!(card.activities[0].started_at_ms, Some(1_766_540_000_000));
        assert_eq!(card.activities[1].started_at_ms, None);

        let item = work_item_from_task(&task, Some(card.clone()));
        assert_eq!(item.work_item_id, "task-1");
        assert_eq!(item.root_id, "task-1");
        assert_eq!(item.description_markdown, "Body markdown");
        assert_eq!(item.card, Some(card));

        task.navigator.as_mut().unwrap().root.as_mut().unwrap().section = boss_protocol::NavigatorSection::Backlog;
        assert!(navigator_card_from_task(&task, true).is_none());
        let backlog_card = navigator_card_from_task(&task, false).expect("non-v1 card for detail sheet");
        assert_eq!(backlog_card.section, NavigatorSection::Unspecified as i32);
    }

    #[test]
    fn human_task_cards_surface_in_needs_attention_after_questions() {
        let make = |id: &str, action: boss_protocol::NavigatorHumanAction, sort_key: &str, label: &str| {
            let mut task = boss_protocol::Task::builder()
                .id(id)
                .product_id("prod-1")
                .kind(TaskKind::Chore)
                .name(id)
                .description("Instructions")
                .status(TaskStatus::Todo)
                .human_driven(true)
                .created_at("2026-12-20T00:00:00Z")
                .updated_at("2026-12-20T00:00:00Z")
                .build();
            task.navigator = Some(Box::new(boss_protocol::NavigatorProjection {
                version: boss_protocol::NAVIGATOR_PROJECTION_VERSION,
                root_task_id: id.into(),
                root: Some(
                    NavigatorRoot::builder()
                        .actions(vec![boss_protocol::NavigatorAction::Attention {
                            attention_id: format!("att:{id}"),
                            kind: action,
                            task_id: id.into(),
                        }])
                        .default_detail(boss_protocol::NavigatorDetail::Activity)
                        .reason(NavigatorReason::Human { action })
                        .reason_label(label)
                        .revisions(NavigatorRevisionSummary::default())
                        .section(boss_protocol::NavigatorSection::NeedsAttention)
                        .sort_key(sort_key)
                        .build(),
                ),
            }));
            task
        };

        let q = OwnerQuestionSummary {
            question_id: "q1".into(),
            work_item_id: "q-task".into(),
            text: "Ship?".into(),
            kind: boss_protocol_client::v1::OwnerQuestionKind::YesNo as i32,
            asked_at: "not-a-timestamp".into(),
            preparing: false,
            content_version: "1".into(),
        };
        let q_task = make(
            "q-task",
            boss_protocol::NavigatorHumanAction::Question,
            "2|000|1|1|q-task",
            "Ship?",
        );
        let ready = make(
            "h-ready",
            boss_protocol::NavigatorHumanAction::HumanTask,
            "2|002|1|1|h-ready",
            "Your task",
        );

        let q_card = navigator_card_from_task_with_facts(&q_task, true, None, &[q]).expect("question card");
        let ready_card = navigator_card_from_task_with_facts(&ready, true, None, &[]).expect("ready human card");

        assert_eq!(q_card.section, NavigatorSection::NeedsAttention as i32);
        assert_eq!(ready_card.section, NavigatorSection::NeedsAttention as i32);
        assert!(ready_card.human_driven);
        assert!(ready_card.owner_questions.is_empty());
        assert_eq!(ready_card.reason_label, "Your task");
        assert!(q_card.sort_key < ready_card.sort_key);
    }

    #[test]
    fn eligible_human_task_with_intervention_primary_reason_stays_in_needs_attention() {
        let mut task = boss_protocol::Task::builder()
            .id("h-intervention")
            .product_id("prod_1")
            .kind(boss_protocol::TaskKind::Task)
            .name("Check blocked human task")
            .description("Follow these steps.")
            .status(boss_protocol::TaskStatus::Blocked)
            .blocked_reason("ci_failure_exhausted")
            .human_driven(true)
            .created_at("2026-12-20T00:00:00Z")
            .updated_at("2026-12-20T00:00:00Z")
            .build();
        task.navigator = Some(Box::new(boss_protocol::NavigatorProjection {
            version: boss_protocol::NAVIGATOR_PROJECTION_VERSION,
            root_task_id: task.id.clone(),
            root: Some(
                NavigatorRoot::builder()
                    .actions(vec![
                        boss_protocol::NavigatorAction::Attention {
                            attention_id: "intervention:h-intervention:ci_failure_exhausted".into(),
                            kind: boss_protocol::NavigatorHumanAction::Intervention,
                            task_id: task.id.clone(),
                        },
                        boss_protocol::NavigatorAction::Attention {
                            attention_id: "human_task:h-intervention".into(),
                            kind: boss_protocol::NavigatorHumanAction::HumanTask,
                            task_id: task.id.clone(),
                        },
                    ])
                    .default_detail(boss_protocol::NavigatorDetail::Attention)
                    .reason(NavigatorReason::Human {
                        action: boss_protocol::NavigatorHumanAction::Intervention,
                    })
                    .reason_label("Intervention")
                    .revisions(NavigatorRevisionSummary::default())
                    .section(boss_protocol::NavigatorSection::NeedsAttention)
                    .sort_key("2|001|1|1|h-intervention")
                    .build(),
            ),
        }));

        let card = navigator_card_from_task_with_facts(&task, true, None, &[])
            .expect("eligible human task with intervention reason must not be dropped");
        assert_eq!(card.section, NavigatorSection::NeedsAttention as i32);
        assert!(card.human_driven);
        assert!(card.owner_questions.is_empty());
        assert_eq!(card.reason_label, "Intervention");
    }
}
