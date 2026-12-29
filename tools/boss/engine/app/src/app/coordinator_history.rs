//! Perpetual coordinator chat history archival, durable prompt media storage,
//! `FetchHistory` RPC serving, and idempotent startup transcript import.
//!
//! Bridges `boss-engine-coordinator-chat` (SQLite-free parsing, turn
//! segmentation, and fail-closed redaction) with `WorkDb` (`state.db`):
//! - Live `ChatService` items are archived atomically with session provenance
//!   (`spawn_token`, `CoordinatorStartReason`, `handoff_write_id`), compaction
//!   boundaries, per-product attribution (`selected_product_state` captured at
//!   `Send` time plus explicit work-item/product mentions), and content-addressed
//!   media under `<state_root>/coordinator-chat-media/<sha256>.<ext>`.
//! - `coordinator.handoff` stays strictly the proactive model-facing rolling
//!   brief; only its `write_id` is stamped onto `coordinator_history_sessions`.
//! - Startup background import backfills surviving `coordinator-chat/<gen>/`
//!   directories plus existing Claude (`~/.claude/projects/<encoded-cwd>/*.jsonl`)
//!   and Codex (`rollout-*.jsonl`) transcripts idempotently behind
//!   `coordinator_persistent_history`.

mod markers;

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Component, Path, PathBuf};

use boss_coordinator_thread_reconciler::Changes;
use boss_engine_coordinator_chat::{
    ConversationRedactor, CredentialRedactor, HistoryInventory, ImportedHistorySession, ImportedHistoryTurn,
    TranscriptSource, claude_projects_dir, import_chat_generation, import_claude_transcript, import_codex_transcript,
};
use boss_engine_storage_values::HandoffState;
use boss_engine_utils::atomic_blob::write_blob_atomic_with_mode;
use boss_protocol::{
    CoordinatorChatItem, CoordinatorChatItemKind, CoordinatorChatMessageImage, CoordinatorChatOutcome, Product,
    Project, SelectedProductState,
};
use boss_work_db::{
    COORDINATOR_HISTORY_SOURCE_CHAT_GENERATION, CoordinatorHistoryCursor, CoordinatorHistoryItemInput,
    CoordinatorHistorySessionInput, CoordinatorHistoryTurnInput, PRODUCT_SOURCE_EXPLICIT,
    PRODUCT_SOURCE_SELECTED_PRODUCT, PRODUCT_SOURCE_UNSCOPED, PRODUCT_SOURCE_WORK_ITEM, WorkDb,
};
use sha2::{Digest, Sha256};

use super::*;
use markers::{ImportMarkers, WorkLookups};

/// Durable content-addressed media directory name under `<state_root>`.
pub const COORDINATOR_CHAT_MEDIA_DIR_NAME: &str = "coordinator-chat-media";

/// Bound the send-time attribution caches independently of the durable intent log.
const MAX_TRACKED_SEND_ATTRIBUTIONS: usize = 512;

/// Bounded send-time attribution cache keyed by client message id.
/// Used for selected products; never an acceptance ledger.
#[derive(Default)]
pub(crate) struct SendAttributionTracker {
    by_client_msg: HashMap<String, String>,
    order: VecDeque<String>,
}

impl SendAttributionTracker {
    pub(super) fn record(&mut self, client_message_id: String, attribution: String) {
        if client_message_id.is_empty() || attribution.is_empty() {
            return;
        }
        if self
            .by_client_msg
            .insert(client_message_id.clone(), attribution)
            .is_none()
        {
            self.order.push_back(client_message_id);
            while self.order.len() > MAX_TRACKED_SEND_ATTRIBUTIONS {
                if let Some(oldest) = self.order.pop_front() {
                    self.by_client_msg.remove(&oldest);
                }
            }
        }
    }

    pub(super) fn snapshot(&self) -> HashMap<String, String> {
        self.by_client_msg.clone()
    }
}

/// Optional explicit transcript source overrides used by tests so tests never
/// read from the host user's `$HOME/.claude` or `$HOME/.codex`.
#[derive(Clone, Default)]
#[cfg(any(test, feature = "test-support"))]
pub struct HistoryImportSourceOverrides {
    pub claude_projects_dir: Option<PathBuf>,
    pub codex_homes: Vec<(PathBuf, Option<PathBuf>)>,
}

/// Summary of one startup history-import pass.
#[derive(Debug, Default, Clone, PartialEq, Eq, bon::Builder)]
pub struct HistoryImportReport {
    /// Sources whose contents were read this pass.
    #[builder(default)]
    pub sources_read: usize,
    /// Sources skipped because they are unchanged since they were stored.
    #[builder(default)]
    pub sources_unchanged: usize,
    #[builder(default)]
    pub sessions_imported: usize,
    #[builder(default)]
    pub turns_upserted: usize,
    #[builder(default)]
    pub items_written: usize,
    #[builder(default)]
    pub skipped_errors: usize,
}

/// Drop turns retention already deleted, before their images are written again.
fn drop_purged_turns(work_db: &WorkDb, turns: &mut Vec<ImportedHistoryTurn>) -> Result<()> {
    let cutoff = u64::try_from(work_db.coordinator_history_purged_before()?).unwrap_or(0);
    turns.retain(|turn| turn.started_at_ms.max(turn.ended_at_ms) >= cutoff);
    Ok(())
}

/// Derive `<state_root>/coordinator-chat-media` beside `coordinator-chat`
/// (with isolated sibling naming for non-production fixture engines).
pub(super) fn coordinator_chat_media_root(server_state: &ServerState) -> Option<PathBuf> {
    if let Some(store_root) = server_state.coordinator_chat_store_root()
        && let Some(parent) = store_root.parent().filter(|p| !p.as_os_str().is_empty())
        && let Some(filename) = store_root.file_name().and_then(OsStr::to_str)
    {
        if filename == "coordinator-chat" {
            return Some(parent.join(COORDINATOR_CHAT_MEDIA_DIR_NAME));
        }
        if let Some(prefix) = filename.strip_suffix(".coordinator-chat") {
            return Some(parent.join(format!("{prefix}.{COORDINATOR_CHAT_MEDIA_DIR_NAME}")));
        }
        return Some(parent.join(format!("{filename}-media")));
    }
    server_state
        .work_db
        .path()
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|parent| parent.join(COORDINATOR_CHAT_MEDIA_DIR_NAME))
}

/// Snapshot current session provenance (`driver`, `spawn_token`,
/// `CoordinatorStartReason`, `handoff_write_id`, `started_at_ms`) when a live
/// `ChatService` is installed or adopted.
#[cfg(any(test, feature = "test-support"))]
pub(super) fn live_session_metadata(server_state: &ServerState, generation_id: &str) -> CoordinatorHistorySessionInput {
    live_session_metadata_for_instance(server_state, boss_work_db::MAIN_COORDINATOR_INSTANCE_ID, generation_id)
}

pub(super) fn live_session_metadata_for_instance(
    server_state: &ServerState,
    instance_id: &str,
    generation_id: &str,
) -> CoordinatorHistorySessionInput {
    let now_ms = now_epoch_ms();
    let record = server_state
        .work_db
        .coordinator_tmux_record_for_instance(instance_id)
        .ok()
        .flatten()
        .filter(|r| r.chat_generation_id.as_deref() == Some(generation_id));
    let handoff_write_id = match server_state.work_db.coordinator_handoff_state() {
        HandoffState::Present(handoff) if !handoff.write_id.is_empty() => Some(handoff.write_id),
        _ => None,
    };
    let driver = record
        .as_ref()
        .map(|r| r.driver.as_str().to_owned())
        .unwrap_or_else(|| "unknown".to_owned());
    let started_at_ms = record
        .as_ref()
        .and_then(|r| r.spawned_at)
        .filter(|&secs| secs > 0)
        .map(|secs| secs.saturating_mul(1000))
        .unwrap_or(now_ms);
    let session_id = format!("gen:{generation_id}");
    CoordinatorHistorySessionInput::builder()
        .session_id(session_id.clone())
        .instance_id(instance_id)
        .source_kind(COORDINATOR_HISTORY_SOURCE_CHAT_GENERATION)
        .generation_id(generation_id)
        .driver(driver)
        .maybe_spawn_token(record.as_ref().map(|r| r.spawn_token.clone()))
        .maybe_start_reason(record.and_then(|r| r.pending_start_reason))
        .maybe_handoff_write_id(handoff_write_id)
        .source_key(session_id)
        .started_at_ms(started_at_ms)
        .build()
}

/// Record the app's currently selected product for `client_message_id` at
/// `CoordinatorChatOperation::Send` time.
pub(super) async fn capture_send_selected_product(server_state: &ServerState, client_message_id: &str) {
    if !server_state
        .feature_flags
        .is_enabled(boss_feature_flags::COORDINATOR_PERSISTENT_HISTORY_FLAG)
    {
        return;
    }
    if let SelectedProductState::Selected { product_id, .. } = server_state.selected_product_state().await {
        server_state
            .coordinator
            .chat
            .lock()
            .expect("coordinator_chat lock")
            .main_mut()
            .send_products
            .record(client_message_id.to_owned(), product_id);
    }
}

/// Serve `CoordinatorChatOperation::FetchHistory { before_cursor, product_id, limit }`.
///
/// Always reads from `WorkDb` (does not require a live `ChatService`). When
/// `coordinator_persistent_history` is disabled, returns an empty page cleanly
/// so the app falls back to single-generation `Fetch`.
pub(super) async fn handle_fetch_history(
    server_state: &ServerState,
    work_db: Arc<WorkDb>,
    before_cursor: Option<String>,
    product_id: Option<String>,
    thread_id: Option<String>,
    limit: u32,
) -> FrontendEvent {
    if !server_state
        .feature_flags
        .is_enabled(boss_feature_flags::COORDINATOR_PERSISTENT_HISTORY_FLAG)
    {
        return FrontendEvent::CoordinatorChatResult {
            outcome: CoordinatorChatOutcome::History(Box::default()),
        };
    }

    let threads_enabled = super::coordinator_threads::enabled(server_state);
    if thread_id.is_some() && !threads_enabled {
        return FrontendEvent::CoordinatorChatResult {
            outcome: CoordinatorChatOutcome::History(Box::default()),
        };
    }
    let parsed_cursor = match before_cursor.as_deref() {
        Some(raw) if !raw.trim().is_empty() => match CoordinatorHistoryCursor::parse(raw) {
            Ok(cursor) => Some(cursor),
            Err(err) => {
                return FrontendEvent::Error {
                    message: format!("coordinator_chat: invalid before_cursor: {err}"),
                };
            }
        },
        _ => None,
    };

    let clear = super::coordinator_chat::clear::view(server_state, boss_work_db::MAIN_COORDINATOR_INSTANCE_ID).point;
    match tokio::task::spawn_blocking(move || {
        let mut page = work_db.fetch_coordinator_history_page_since(
            parsed_cursor.as_ref(),
            product_id.as_deref(),
            thread_id.as_deref(),
            None,
            clear.as_ref(),
            limit,
        )?;
        if !threads_enabled {
            page.item_threads.clear();
        }
        Ok::<_, anyhow::Error>(page)
    })
    .await
    {
        Ok(Ok(page)) => FrontendEvent::CoordinatorChatResult {
            outcome: CoordinatorChatOutcome::History(Box::new(page)),
        },
        Ok(Err(err)) => FrontendEvent::Error {
            message: format!("coordinator_chat: failed to read coordinator history: {err}"),
        },
        Err(err) => FrontendEvent::Error {
            message: format!("coordinator_chat: history query task failed: {err}"),
        },
    }
}

/// Tracks one live `ChatService` generation's items and archives redacted turns
/// incrementally into `WorkDb`.
#[derive(Clone)]
struct ArchiveSnapshot {
    session: CoordinatorHistorySessionInput,
    generation_dir: Option<PathBuf>,
    items: Vec<CoordinatorChatItem>,
    /// Prompt item id to thread filter, as recovered by the chat service.
    thread_bindings: BTreeMap<String, String>,
    attribution: boss_engine_coordinator_chat::AttributionSnapshot,
}

/// The forwarder only updates memory and a coalescing watch channel. The worker
/// owns database/media work and drains the final snapshot when its sender drops.
pub struct LiveHistoryArchiver {
    snapshot: ArchiveSnapshot,
    sender: tokio::sync::watch::Sender<Option<ArchiveSnapshot>>,
    completion_enabled: bool,
}

impl LiveHistoryArchiver {
    pub(super) fn new_for_instance(
        server_state: Arc<ServerState>,
        instance_id: &str,
        generation_id: &str,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let snapshot = ArchiveSnapshot {
            session: live_session_metadata_for_instance(&server_state, instance_id, generation_id),
            generation_dir: server_state
                .coordinator_chat_store_root_for_instance(instance_id)
                .map(|root| root.join(generation_id)),
            items: Vec::new(),
            thread_bindings: BTreeMap::new(),
            attribution: Default::default(),
        };
        let (sender, mut receiver) = tokio::sync::watch::channel::<Option<ArchiveSnapshot>>(None);
        let completion_enabled = server_state
            .feature_flags
            .is_enabled(boss_feature_flags::COORDINATOR_THREAD_COMPLETION_FLAG);
        let generation_id = generation_id.to_owned();
        let worker = boss_task_scope::spawn(async move {
            // Adoption and topic forwarding can proceed during startup import,
            // but old imported snapshots must be persisted before fresh live ones.
            // The watch channel keeps the latest snapshot while this worker waits.
            drop(server_state.coordinator.history_import_lock.lock().await);
            let mut progress = ArchiveProgress::default();
            loop {
                let changed = receiver.changed().await;
                let snapshot = receiver.borrow_and_update().clone();
                if let Some(snapshot) = snapshot {
                    let state = server_state.clone();
                    let (next_progress, changes) = tokio::task::spawn_blocking(move || {
                        let mut tags = Vec::new();
                        let mut threads = Vec::new();
                        let mut removed = Vec::new();
                        if state
                            .feature_flags
                            .is_enabled(boss_feature_flags::COORDINATOR_PERSISTENT_HISTORY_FLAG)
                        {
                            let archived = match snapshot.archive(&state, &mut progress) {
                                Ok(changed) => {
                                    tags = changed;
                                    true
                                }
                                Err(err) => {
                                    tracing::error!(?err, "coordinator history archival failed");
                                    false
                                }
                            };
                            let archived_ids = progress
                                .turns
                                .iter()
                                .flat_map(|turn| turn.items.iter().map(|item| item.item_uid.clone()))
                                .collect::<Vec<_>>();
                            let completion_enabled = state
                                .feature_flags
                                .is_enabled(boss_feature_flags::COORDINATOR_THREAD_COMPLETION_FLAG);
                            let provenance_notices =
                                state.feature_flags.is_enabled("coordinator_work_notice_provenance");
                            if archived
                                && super::coordinator_threads::enabled(&state)
                                && (progress.reconciled_attribution.as_ref() != Some(&snapshot.attribution)
                                    || progress.reconciled_items != archived_ids
                                    || progress.completion_enabled != completion_enabled)
                            {
                                progress
                                    .reconciler
                                    .set_topic_grouping(super::coordinator_threads::topic_grouping_enabled(&state));
                                let per_request = super::coordinator_threads::filing_resolution_enabled(&state);
                                progress.reconciler.set_resolve_on_filing(per_request);
                                match progress
                                    .reconciler
                                    .reconcile(
                                        &state.work_db,
                                        snapshot.session.generation_id.as_deref().unwrap_or_default(),
                                        &snapshot.attribution,
                                        &progress.turns,
                                        super::coordinator_threads::now_ms(),
                                        provenance_notices,
                                    )
                                    .and_then(|mut changes| {
                                        if completion_enabled {
                                            let completed =
                                                boss_coordinator_thread_reconciler::reconcile_completed_agents(
                                                    &state.work_db,
                                                    snapshot.session.generation_id.as_deref(),
                                                )?;
                                            changes
                                                .threads
                                                .retain(|thread| !completed.iter().any(|done| done.id == thread.id));
                                            changes.threads.extend(completed);
                                        }
                                        // A reported result can be the last thing
                                        // a filed request was waiting for.
                                        if per_request {
                                            let settled = state
                                                .work_db
                                                .settle_coordinator_threads(super::coordinator_threads::now_ms())?;
                                            changes
                                                .threads
                                                .retain(|thread| !settled.iter().any(|done| done.id == thread.id));
                                            changes.threads.extend(settled);
                                        }
                                        Ok(changes)
                                    }) {
                                    Ok(changes) => {
                                        removed = changes.removed;
                                        progress.pending_followups = progress.followups.collect(
                                            &state,
                                            &snapshot.attribution,
                                            &progress.turns,
                                            super::coordinator_threads::now_ms(),
                                        );
                                        tags.extend(changes.tags);
                                        threads = changes.threads;
                                        progress.reconciled_attribution = Some(snapshot.attribution.clone());
                                        progress.reconciled_items = archived_ids;
                                        progress.completion_enabled = completion_enabled;
                                    }
                                    Err(err) => tracing::warn!(?err, "coordinator thread reconciliation failed"),
                                }
                            }
                        } else {
                            progress = ArchiveProgress::default();
                        }
                        let changes = Changes { threads, tags, removed };
                        (progress, changes)
                    })
                    .await
                    .unwrap_or_default();
                    progress = next_progress;
                    super::coordinator_threads::publish_changes(&server_state, changes).await;
                    // Naming is intentionally queued concurrently from the
                    // single publish chokepoint (`publish_changes` -> `push`),
                    // independent of turn classification, so `seed` threads
                    // settle promptly even when classification is off or slow.
                    // If classification later combines duplicates, the merge
                    // retires the duplicate as usual.
                    super::coordinator_thread_followup::spawn(
                        &server_state,
                        std::mem::take(&mut progress.pending_followups),
                    );
                    super::coordinator_thread_reconciliation::deliver_notices(&server_state).await;
                }
                if changed.is_err() {
                    break;
                }
            }
            if server_state
                .feature_flags
                .is_enabled(boss_feature_flags::COORDINATOR_PERSISTENT_HISTORY_FLAG)
            {
                let db = server_state.work_db.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    db.mark_coordinator_history_session_ended(&generation_id, now_epoch_ms())
                })
                .await;
            }
        });
        (
            Self {
                snapshot,
                sender,
                completion_enabled,
            },
            worker,
        )
    }

    /// Retry after a runtime switch change even when a duplicate terminal
    /// notification leaves both item content and attribution unchanged.
    pub(super) fn completion_gate(&mut self, enabled: bool) {
        if self.completion_enabled != enabled {
            self.completion_enabled = enabled;
            self.publish();
        }
    }

    pub fn attribution(&mut self, snapshot: boss_engine_coordinator_chat::AttributionSnapshot) {
        self.thread_bindings(snapshot.bindings.by_prompt_item.clone());
        if self.snapshot.attribution != snapshot {
            self.snapshot.attribution = snapshot;
            self.publish();
        }
    }

    pub fn provider_session_id(&mut self, id: Option<String>) {
        if self.snapshot.session.provider_session_id != id {
            self.snapshot.session.provider_session_id = id;
            self.publish();
        }
    }

    /// Takes effect with the next published snapshot, or at once when there
    /// are already items that the new bindings may apply to.
    pub fn thread_bindings(&mut self, bindings: BTreeMap<String, String>) {
        if self.snapshot.thread_bindings != bindings {
            self.snapshot.thread_bindings = bindings;
            if !self.snapshot.items.is_empty() {
                self.publish();
            }
        }
    }

    pub fn replace_items(&mut self, items: Vec<CoordinatorChatItem>) {
        self.snapshot.items = items;
        // Even an empty initial fetch must drain pending notices from an old
        // generation; there may be no item or provider-state event to wake us.
        self.publish();
    }

    pub fn upsert_item(&mut self, item: CoordinatorChatItem) {
        if let Some(existing) = self.snapshot.items.iter_mut().find(|i| i.id == item.id) {
            let mut comparable = item.clone();
            comparable.updated_seq = existing.updated_seq;
            if *existing == comparable {
                return;
            }
            *existing = item;
        } else {
            self.snapshot.items.push(item);
        }
        self.snapshot.items.sort_by_key(|item| {
            (
                item.seq,
                if item.id.starts_with("prompt-") {
                    0
                } else if item.id.starts_with("intent-notice-") {
                    2
                } else {
                    1
                },
            )
        });
        self.publish();
    }

    fn publish(&self) {
        self.sender.send_replace(Some(self.snapshot.clone()));
    }
}

type RedactedItemCache = HashMap<String, (CoordinatorChatItem, Option<CoordinatorChatItem>)>;

/// Redacted-item cache and the history authorization it was built under.
#[derive(Default)]
struct RedactionState {
    items: RedactedItemCache,
    authorization: Option<String>,
}

#[derive(Default, bon::Builder)]
#[builder(on(String, into))]
struct ArchiveProgress {
    #[builder(default)]
    completion_enabled: bool,
    reconciled_attribution: Option<boss_engine_coordinator_chat::AttributionSnapshot>,
    reconciled_items: Vec<String>,
    reconciler: boss_coordinator_thread_reconciler::Reconciler,
    /// Remembers which turns the follow-up classifier already saw.
    followups: super::coordinator_thread_followup::Tracker,
    /// Follow-up work from the latest reconciliation, taken by the worker.
    pending_followups: super::coordinator_thread_followup::Work,
    turns: Vec<ImportedHistoryTurn>,
    thread_bindings: BTreeMap<String, String>,
    redaction: RedactionState,
    session: Option<CoordinatorHistorySessionInput>,
    products: Option<(u64, ProductLookupIndex)>,
    /// Turn uids whose active-filter tagging failed; retried on the next pass.
    untagged: Vec<String>,
}

impl ArchiveSnapshot {
    fn archive(
        &self,
        server_state: &ServerState,
        progress: &mut ArchiveProgress,
    ) -> Result<Vec<boss_protocol::CoordinatorChatItemThreadTags>> {
        let work_db = &server_state.work_db;
        let redactor = server_state.conversation_redactor();
        let authorization = work_db
            .coordinator_handoff_authorization_for_instance(&self.session.instance_id)
            .context("fail-closed: loading history authorization")?;
        if authorization != progress.redaction.authorization {
            progress.redaction.items.clear();
            progress.redaction.authorization = authorization.clone();
        }
        let secrets = authorization
            .map(CredentialRedactor::new)
            .unwrap_or_else(CredentialRedactor::none);
        let cache = &mut progress.redaction.items;
        let previous = &progress.turns;
        let mut turns = boss_engine_coordinator_chat::history_import::build_archived_turns_with_redaction(
            &self.session.session_id,
            &self.items,
            |raw| {
                if let Some((old, value)) = cache.get(&raw.id)
                    && old == raw
                {
                    return Ok(value.clone());
                }
                let value =
                    boss_engine_coordinator_chat::redact_item_for_history(raw.clone(), redactor.as_ref(), &secrets)?;
                cache.insert(raw.id.clone(), (raw.clone(), value.clone()));
                Ok(value)
            },
        )?;
        drop_purged_turns(work_db, &mut turns)?;
        let old_turns: HashMap<_, _> = previous.iter().map(|turn| (&turn.turn_uid, turn)).collect();
        let old_items: HashMap<_, _> = previous
            .iter()
            .flat_map(|turn| {
                turn.items
                    .iter()
                    .map(move |item| (&item.item_uid, (&turn.turn_uid, item)))
            })
            .collect();
        let mut changed = turns
            .iter()
            .filter(|turn| old_turns.get(&turn.turn_uid).is_none_or(|old| *old != *turn))
            .cloned()
            .collect::<Vec<_>>();
        // A binding learned after its turn was persisted still has to be tagged,
        // as does a turn whose tagging failed on an earlier pass.
        let newly_bound = |turn: &ImportedHistoryTurn| {
            turn.items
                .iter()
                .any(|item| self.thread_bindings.get(&item.item_id) != progress.thread_bindings.get(&item.item_id))
        };
        let changed_turns = turns
            .iter()
            .filter(|turn| {
                progress.untagged.contains(&turn.turn_uid)
                    || newly_bound(turn)
                    || old_turns.get(&turn.turn_uid).is_none_or(|old| *old != *turn)
            })
            .cloned()
            .collect::<Vec<_>>();
        for turn in &mut changed {
            turn.items.retain(|item| {
                old_items
                    .get(&item.item_uid)
                    .is_none_or(|(old_turn, old)| **old_turn != turn.turn_uid || *old != item)
            });
        }
        let enabled = || {
            server_state
                .feature_flags
                .is_enabled(boss_feature_flags::COORDINATOR_PERSISTENT_HISTORY_FLAG)
        };
        if changed.is_empty() && progress.session.as_ref() == Some(&self.session) {
            if changed_turns.is_empty() || !enabled() {
                return Ok(Vec::new());
            }
            progress.thread_bindings = self.thread_bindings.clone();
            return Ok(self.tag_turns(server_state, progress, &changed_turns));
        }
        let revision = server_state.current_work_revision();
        if progress.products.as_ref().is_none_or(|(old, _)| *old != revision) {
            progress.products = Some((revision, ProductLookupIndex::load(work_db)?));
        }
        let index = &progress.products.as_ref().expect("product index populated").1;
        let products = server_state
            .coordinator
            .chat
            .lock()
            .expect("coordinator_chat lock")
            .slot(&self.session.instance_id)
            .map(|slot| slot.send_products.snapshot())
            .unwrap_or_default();
        let inputs = build_turn_inputs(
            &WorkLookups::new(work_db),
            index,
            changed,
            ImageDirs {
                generation: self.generation_dir.as_deref(),
                media: coordinator_chat_media_root(server_state).as_deref(),
            },
            Some(&products),
            &mut false,
            &enabled,
        )?;
        if enabled() {
            work_db.persist_coordinator_history_session(&self.session, &inputs)?;
            progress.turns = turns;
            progress.session = Some(self.session.clone());
            progress.thread_bindings = self.thread_bindings.clone();
            return Ok(self.tag_turns(server_state, progress, &changed_turns));
        }
        Ok(Vec::new())
    }

    /// Tags `turns`, remembering the ones that fail so the next pass retries them.
    fn tag_turns(
        &self,
        server_state: &ServerState,
        progress: &mut ArchiveProgress,
        turns: &[ImportedHistoryTurn],
    ) -> Vec<boss_protocol::CoordinatorChatItemThreadTags> {
        match super::coordinator_threads::tag_active_turns(server_state, turns, &self.thread_bindings) {
            Ok(tagging) => {
                progress.untagged = tagging.failed_turns;
                tagging.tags
            }
            Err(err) => {
                tracing::warn!(?err, "coordinator thread tagging failed after archival");
                progress.untagged = turns.iter().map(|turn| turn.turn_uid.clone()).collect();
                Vec::new()
            }
        }
    }
}

pub(super) fn mark_generation_ended_now(server_state: &ServerState, generation_id: String) {
    if !server_state
        .feature_flags
        .is_enabled(boss_feature_flags::COORDINATOR_PERSISTENT_HISTORY_FLAG)
    {
        return;
    }
    let work_db = server_state.work_db.clone();
    let ended_at_ms = now_epoch_ms();
    let threads_enabled = super::coordinator_threads::enabled(server_state);
    let weak = server_state._self_weak.clone();
    boss_task_scope::spawn(async move {
        let refreshed = tokio::task::spawn_blocking(move || {
            if let Err(err) = work_db.mark_coordinator_history_session_ended(&generation_id, ended_at_ms) {
                tracing::warn!(%generation_id, ?err, "failed to mark replaced coordinator history session ended");
            }
            if threads_enabled {
                work_db.clear_coordinator_thread_agent_activity_for_generation(&generation_id, ended_at_ms)
            } else {
                Ok(Vec::new())
            }
        })
        .await;
        match (weak.upgrade(), refreshed) {
            (Some(state), Ok(Ok(threads))) if !threads.is_empty() => {
                super::coordinator_threads::publish(&state, threads, Vec::new()).await;
            }
            (_, Ok(Err(err))) => {
                tracing::warn!(?err, "failed to clear ended-generation coordinator agent activity")
            }
            _ => {}
        }
    });
}

fn load_known_secrets_fail_closed(work_db: &WorkDb) -> Result<CredentialRedactor> {
    match work_db.coordinator_handoff_authorization() {
        Ok(Some(secret)) => Ok(CredentialRedactor::new(secret)),
        Ok(None) => Ok(CredentialRedactor::none()),
        Err(err) => anyhow::bail!("fail-closed redaction error: could not read session authorization: {err}"),
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn archive_live_items_blocking(
    work_db: &WorkDb,
    redactor: &dyn ConversationRedactor,
    session: &CoordinatorHistorySessionInput,
    generation_dir: Option<&Path>,
    media_root: Option<&Path>,
    items: &[CoordinatorChatItem],
    send_products: &HashMap<String, String>,
) -> Result<()> {
    let known_secrets = load_known_secrets_fail_closed(work_db)?;
    let turns = boss_engine_coordinator_chat::build_archived_turns_from_items(
        &session.session_id,
        items,
        redactor,
        &known_secrets,
    )
    .context("fail-closed redaction failed during live coordinator history archival")?;
    let index = ProductLookupIndex::load(work_db)?;
    let mut session_to_write = session.clone();
    if let Some(first_ts) = turns.first().map(|t| t.started_at_ms).filter(|&v| v > 0)
        && (session_to_write.started_at_ms <= 0 || (first_ts as i64) < session_to_write.started_at_ms)
    {
        session_to_write.started_at_ms = first_ts as i64;
    }
    let turn_inputs = build_turn_inputs(
        &WorkLookups::new(work_db),
        &index,
        turns,
        ImageDirs {
            generation: generation_dir,
            media: media_root,
        },
        Some(send_products),
        &mut false,
        &|| true,
    )?;
    if turn_inputs.is_empty() && !items.is_empty() {
        // Only skipped/control items so far — still ensure session provenance
        // row exists so subsequent turns attach cleanly.
    }
    work_db
        .persist_coordinator_history_session(&session_to_write, &turn_inputs)
        .context("persisting live coordinator history session")?;
    Ok(())
}

/// Pin journals before returning, then backfill in the background. Retention
/// waits for this barrier; generation creation waits only when
/// `coordinator_launch_ahead_of_history_import` is off, and adopting a live
/// coordinator must not wait for every historical transcript to be imported.
pub(super) async fn spawn_startup_history_import(
    server_state: Arc<ServerState>,
    is_test_fixture: bool,
) -> tokio::task::JoinHandle<()> {
    let legacy_lifecycle = if server_state
        .feature_flags
        .is_enabled(boss_feature_flags::COORDINATOR_ATTACH_DURING_HISTORY_IMPORT_FLAG)
    {
        None
    } else {
        Some(server_state.coordinator.tmux_lock.clone().lock_owned().await)
    };
    let history = server_state.coordinator.history_import_lock.clone().lock_owned().await;
    let mut timing = boss_engine_runtime::startup_timing::StartupTimeline::begin("coordinator_history_import");
    // Listed before returning: whatever the coordinator writes once it has
    // launched is left to the live archiver and the next start.
    let captured = capture_startup_history(&server_state, is_test_fixture).await;
    timing.mark("source_inventory");
    boss_task_scope::spawn(async move {
        let _legacy_lifecycle = legacy_lifecycle;
        let _history = history;
        let outcome = match captured {
            Ok(Some(captured)) => import_captured_history(&server_state, captured).await,
            Ok(None) => Ok(HistoryImportReport::default()),
            Err(err) => Err(err),
        };
        match outcome {
            Ok(report) => tracing::info!(?report, "coordinator history startup import complete"),
            Err(err) => tracing::error!(?err, "coordinator history startup import failed"),
        }
        timing.finish();
    })
}

/// Execute one idempotent import pass across surviving chat generations,
/// Claude Code transcripts, and Codex rollouts.
#[cfg(any(test, feature = "test-support"))]
pub(super) async fn run_startup_history_import(
    server_state: &ServerState,
    is_test_fixture: bool,
) -> Result<HistoryImportReport> {
    match capture_startup_history(server_state, is_test_fixture).await? {
        Some(captured) => import_captured_history(server_state, captured).await,
        None => Ok(HistoryImportReport::default()),
    }
}

/// The sources one startup import covers, as they were when it was requested.
struct CapturedHistory {
    inventory: HistoryInventory,
    live_generation_id: Option<String>,
}

/// List the history sources without reading them. `None` when persistent
/// history is off.
async fn capture_startup_history(server_state: &ServerState, is_test_fixture: bool) -> Result<Option<CapturedHistory>> {
    if !server_state
        .feature_flags
        .is_enabled(boss_feature_flags::COORDINATOR_PERSISTENT_HISTORY_FLAG)
    {
        return Ok(None);
    }

    let generation_store_root = server_state.coordinator_chat_store_root();
    let live_generation_id = server_state
        .live_coordinator_chat_service()
        .map(|svc| svc.generation_id().to_owned());

    #[cfg(any(test, feature = "test-support"))]
    let test_overrides = server_state
        .coordinator
        .chat
        .lock()
        .expect("coordinator_chat lock")
        .main()
        .and_then(|slot| slot.test_history_import_override.clone());
    #[cfg(not(any(test, feature = "test-support")))]
    let test_overrides: Option<()> = None;

    let (claude_dir, codex_homes) = {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(overrides) = test_overrides {
            (overrides.claude_projects_dir, overrides.codex_homes)
        } else {
            resolve_default_transcript_sources(server_state, is_test_fixture)
        }
        #[cfg(not(any(test, feature = "test-support")))]
        {
            let _ = test_overrides;
            resolve_default_transcript_sources(server_state, is_test_fixture)
        }
    };

    let threads_enabled = server_state
        .feature_flags
        .is_enabled(boss_feature_flags::COORDINATOR_THREADS_FLAG);
    let inventory = tokio::task::spawn_blocking(move || {
        capture_history_inventory(&HistoryImportSources {
            generation_store_root: generation_store_root.as_deref(),
            claude_dir: claude_dir.as_deref(),
            codex_homes: &codex_homes,
            threads_enabled: Some(&|| threads_enabled),
            ..HistoryImportSources::default()
        })
    })
    .await
    .context("joining coordinator history source listing task")?;
    Ok(Some(CapturedHistory {
        inventory,
        live_generation_id,
    }))
}

async fn import_captured_history(server_state: &ServerState, captured: CapturedHistory) -> Result<HistoryImportReport> {
    let CapturedHistory {
        inventory,
        live_generation_id,
    } = captured;
    let work_db = server_state.work_db.clone();
    let redactor = server_state.conversation_redactor();
    let media_root = coordinator_chat_media_root(server_state);
    let flags = server_state.feature_flags.clone();
    let (report, changes) = tokio::task::spawn_blocking(move || {
        let tag_threads = || flags.is_enabled(boss_feature_flags::COORDINATOR_THREADS_FLAG);
        let report = import_inventory_blocking(
            &work_db,
            redactor.as_ref(),
            inventory,
            HistoryImportSources {
                skip_live_generation_id: live_generation_id.as_deref(),
                threads_enabled: Some(&tag_threads),
                reimport_unchanged: !flags.is_enabled(boss_feature_flags::COORDINATOR_INCREMENTAL_HISTORY_IMPORT_FLAG),
                ..HistoryImportSources::default()
            },
            media_root.as_deref(),
            &|| flags.is_enabled(boss_feature_flags::COORDINATOR_PERSISTENT_HISTORY_FLAG),
        )?;
        let completed = if tag_threads()
            && flags.is_enabled(boss_feature_flags::COORDINATOR_PERSISTENT_HISTORY_FLAG)
            && flags.is_enabled(boss_feature_flags::COORDINATOR_THREAD_COMPLETION_FLAG)
        {
            boss_coordinator_thread_reconciler::reconcile_completed_agents(&work_db, None)?
        } else {
            Vec::new()
        };
        let mut changes = Changes {
            threads: completed,
            ..Changes::default()
        };
        if tag_threads()
            && flags.is_enabled(boss_feature_flags::COORDINATOR_PERSISTENT_HISTORY_FLAG)
            && flags.is_enabled(boss_feature_flags::COORDINATOR_THREAD_PER_REQUEST_FLAG)
        {
            let settled = work_db.settle_coordinator_threads(super::coordinator_threads::now_ms())?;
            changes
                .threads
                .retain(|thread| !settled.iter().any(|done| done.id == thread.id));
            changes.threads.extend(settled);
        }
        // Repairs duplicates that were already open before this start.
        if tag_threads()
            && flags.is_enabled(boss_feature_flags::COORDINATOR_PERSISTENT_HISTORY_FLAG)
            && flags.is_enabled(boss_feature_flags::COORDINATOR_THREAD_TOPIC_GROUPING_FLAG)
        {
            let combined = boss_coordinator_thread_reconciler::combine_duplicate_threads(
                &work_db,
                super::coordinator_threads::now_ms(),
            )?;
            changes.threads.retain(|thread| {
                !combined.removed.contains(&thread.id) && !combined.threads.iter().any(|t| t.id == thread.id)
            });
            changes.threads.extend(combined.threads);
            changes.tags =
                work_db.coordinator_chat_item_thread_tags(&combined.item_uids.into_iter().collect::<Vec<_>>())?;
            changes.removed = combined.removed;
        }
        // Sweep pre-existing `seed` rows so none stay hidden after upgrade or
        // restart: rows with no exchanges settle immediately to their fallback
        // name regardless of whether they were already added to `changes.threads`,
        // and rows with exchanges are published so `push` queues naming.
        if tag_threads() {
            let now = super::coordinator_threads::now_ms();
            for seed_id in work_db.coordinator_seed_thread_ids()? {
                let Some(thread) = work_db.get_coordinator_thread(&seed_id)? else {
                    continue;
                };
                if work_db.coordinator_thread_turn_excerpts(&seed_id, false, 1)?.is_empty() {
                    if let Some(settled) =
                        work_db.settle_coordinator_thread_seed_title(&seed_id, &thread.title, "work_item", now)?
                    {
                        if let Some(existing) = changes.threads.iter_mut().find(|t| t.id == seed_id) {
                            *existing = settled;
                        } else {
                            changes.threads.push(settled);
                        }
                    }
                } else if !changes.threads.iter().any(|t| t.id == seed_id) {
                    changes.threads.push(thread);
                }
            }
        }
        Ok::<_, anyhow::Error>((report, changes))
    })
    .await
    .context("joining coordinator history startup import task")??;
    super::coordinator_threads::publish_changes(server_state, changes).await;
    Ok(report)
}

fn resolve_default_transcript_sources(
    server_state: &ServerState,
    is_test_fixture: bool,
) -> (Option<PathBuf>, Vec<(PathBuf, Option<PathBuf>)>) {
    if is_test_fixture {
        // Test fixtures must never scan the host user's `$HOME/.claude` or
        // `$HOME/.codex` directories.
        return (None, Vec::new());
    }
    let session_dir = server_state.coordinator.resolved_session_directory().ok();
    let home = std::env::var_os("HOME").map(PathBuf::from);

    let claude_config = boss_engine_utils::claude_config_dir();
    let claude_dir = match (&claude_config, &session_dir) {
        (Some(config), Some(cwd)) => {
            let candidate = claude_projects_dir(config, cwd);
            candidate.is_dir().then_some(candidate)
        }
        _ => None,
    };

    let mut codex_homes = Vec::new();
    let default_codex_home = std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.map(|h| h.join(".codex")));
    if let (Some(codex_home), Some(cwd)) = (default_codex_home, session_dir)
        && codex_home.is_dir()
    {
        codex_homes.push((codex_home, Some(cwd)));
    }
    (claude_dir, codex_homes)
}

#[derive(Default, bon::Builder)]
pub struct HistoryImportSources<'a> {
    pub generation_store_root: Option<&'a Path>,
    pub skip_live_generation_id: Option<&'a str>,
    pub claude_dir: Option<&'a Path>,
    #[builder(default)]
    pub codex_homes: &'a [(PathBuf, Option<PathBuf>)],
    /// Restores active-filter tags for imported generations when it says so.
    pub threads_enabled: Option<&'a dyn Fn() -> bool>,
    /// Read every source, including those unchanged since they were stored.
    #[builder(default)]
    pub reimport_unchanged: bool,
}

/// List the sources an import would cover. Reads no file contents.
fn capture_history_inventory(sources: &HistoryImportSources<'_>) -> HistoryInventory {
    let threads = sources.threads_enabled.is_some_and(|enabled| enabled());
    HistoryInventory::capture(
        sources.generation_store_root,
        sources.claude_dir,
        sources.codex_homes,
        &format!("threads={threads}"),
    )
}

/// Capture and import in one step.
#[cfg(any(test, feature = "test-support"))]
pub fn import_sources_blocking(
    work_db: &WorkDb,
    redactor: &dyn ConversationRedactor,
    sources: HistoryImportSources<'_>,
    media_root: Option<&Path>,
    enabled: &dyn Fn() -> bool,
) -> Result<HistoryImportReport> {
    let inventory = capture_history_inventory(&sources);
    import_inventory_blocking(work_db, redactor, inventory, sources, media_root, enabled)
}

/// Store every listed source that changed since it was last stored. The roots
/// in `options` are not read again: `inventory` is what gets imported.
fn import_inventory_blocking(
    work_db: &WorkDb,
    redactor: &dyn ConversationRedactor,
    inventory: HistoryInventory,
    options: HistoryImportSources<'_>,
    media_root: Option<&Path>,
    enabled: &dyn Fn() -> bool,
) -> Result<HistoryImportReport> {
    let mut timing = boss_engine_runtime::startup_timing::StartupTimeline::begin("coordinator_history_sources");
    let HistoryImportSources {
        skip_live_generation_id,
        threads_enabled,
        reimport_unchanged,
        ..
    } = options;
    let known_secrets = load_known_secrets_fail_closed(work_db)?;
    let mut report = HistoryImportReport::default();
    let (index, index_failed) = match ProductLookupIndex::load(work_db) {
        Ok(index) => (index, false),
        Err(err) => {
            tracing::warn!(
                ?err,
                "failed loading product lookup index during coordinator history import"
            );
            (ProductLookupIndex::empty(), true)
        }
    };
    let lookups = WorkLookups::new(work_db);
    let markers = ImportMarkers::load(work_db, reimport_unchanged)?;
    for (path, err) in &inventory.errors {
        report.skipped_errors += 1;
        tracing::warn!(path = %path.display(), %err, "could not list a coordinator history source");
    }
    // Whether everything the session holds is now stored.
    let persist = |mut session: ImportedHistorySession, report: &mut HistoryImportReport| -> Result<bool> {
        if !enabled() {
            return Ok(false);
        }
        drop_purged_turns(work_db, &mut session.turns)?;
        let session_input = CoordinatorHistorySessionInput::builder()
            .session_id(session.session_id.clone())
            .source_kind(session.source_kind)
            .maybe_generation_id(session.generation_id.clone())
            .maybe_provider_session_id(session.provider_session_id.clone())
            .driver(session.driver.clone())
            .source_key(session.source_key.clone())
            .started_at_ms(i64::try_from(session.started_at_ms).unwrap_or(0))
            .maybe_ended_at_ms(session.ended_at_ms.map(|v| i64::try_from(v).unwrap_or(0)))
            .build();
        // Tagged even without prompt bindings: a manual turn tag also extends to
        // items this import appends to that turn.
        let turns_to_tag = session.turns.clone();
        let mut images_pending = false;
        lookups.clear_error();
        let turn_inputs = match build_turn_inputs(
            &lookups,
            &index,
            session.turns,
            ImageDirs {
                generation: session.generation_dir.as_deref(),
                media: media_root,
            },
            None,
            &mut images_pending,
            enabled,
        ) {
            Ok(inputs) => inputs,
            Err(err) => {
                report.skipped_errors += 1;
                tracing::warn!(source_key = %session.source_key, ?err, "failed preparing imported session for persistence");
                return Ok(false);
            }
        };
        let attribution_failed = index_failed || lookups.take_error();
        if !enabled() {
            return Ok(false);
        }
        match work_db.persist_coordinator_history_session(&session_input, &turn_inputs) {
            Ok(stats) => {
                if stats.session_inserted {
                    report.sessions_imported += 1;
                }
                report.turns_upserted += stats.turns_upserted;
                report.items_written += stats.items_written;
                if let Some(threads_enabled) = threads_enabled {
                    match super::coordinator_threads::tag_turns(
                        work_db,
                        threads_enabled,
                        &turns_to_tag,
                        &session.prompt_threads,
                    ) {
                        Ok(tagging) if tagging.failed_turns.is_empty() => {}
                        Ok(_) => return Ok(false),
                        Err(err) => {
                            tracing::warn!(source_key = %session.source_key, ?err, "coordinator thread tagging failed after import");
                            return Ok(false);
                        }
                    }
                }
                Ok(!images_pending && !attribution_failed)
            }
            Err(err) => {
                report.skipped_errors += 1;
                tracing::warn!(source_key = %session.source_key, ?err, "failed persisting imported coordinator history session");
                Ok(false)
            }
        }
    };
    let import_rollout = |rollout: &TranscriptSource, report: &mut HistoryImportReport| -> Result<()> {
        if markers.is_unchanged(rollout.marker.as_ref()) {
            report.sources_unchanged += 1;
            return Ok(());
        }
        report.sources_read += 1;
        match import_codex_transcript(&rollout.path, rollout.filter_cwd.as_deref(), redactor, &known_secrets) {
            Ok(Some(session)) => {
                if persist(session, report)? {
                    markers.record(rollout.marker.as_ref());
                }
            }
            Ok(None) => markers.record(rollout.marker.as_ref()),
            Err(err) => {
                report.skipped_errors += 1;
                tracing::warn!(path = %rollout.path.display(), %err, "skipped Codex rollout during coordinator history import");
            }
        }
        Ok(())
    };

    let mut provider_ids: BTreeSet<String> = work_db
        .coordinator_history_provider_session_ids()?
        .into_iter()
        .collect();

    let mut imported_generation_ids: BTreeSet<String> = BTreeSet::new();
    // A transcript is only dropped for good as a duplicate of a generation when
    // every generation read this pass was stored.
    let mut generations_stored = true;
    for source in &inventory.generations {
        if !enabled() {
            break;
        }
        let id = source.generation.id();
        let live = skip_live_generation_id == Some(id);
        // Only a generation that yielded a session is ever marked.
        if !live && markers.is_unchanged(source.marker.as_ref()) {
            report.sources_unchanged += 1;
            imported_generation_ids.insert(id.to_owned());
            continue;
        }
        if source.marker.is_some() {
            report.sources_read += 1;
        }
        match import_chat_generation(&source.generation, redactor, &known_secrets) {
            Ok(Some(mut session)) => {
                if let Some(id) = &session.provider_session_id {
                    provider_ids.insert(id.clone());
                }
                if live {
                    session.ended_at_ms = None;
                    session.turns.clear();
                }
                if let Some(gen_id) = session.generation_id.clone() {
                    imported_generation_ids.insert(gen_id);
                }
                let stored = persist(session, &mut report)?;
                generations_stored &= stored;
                if stored && !live {
                    markers.record(source.marker.as_ref());
                }
            }
            Ok(None) => {}
            Err(err) => {
                generations_stored = false;
                report.skipped_errors += 1;
                tracing::warn!(generation = %id, %err, "skipped chat generation during coordinator history import");
            }
        }
    }
    // Fallback: if a generation directory holds a dedicated `codex-home`
    // without a recovered ACP wire journal, import its rollouts directly.
    for source in &inventory.generations {
        let id = source.generation.id();
        if skip_live_generation_id == Some(id) || imported_generation_ids.contains(id) {
            continue;
        }
        for rollout in &source.rollouts {
            if !enabled() {
                break;
            }
            import_rollout(rollout, &mut report)?;
        }
    }

    timing.mark("chat_generations");
    for transcript in &inventory.claude {
        if !enabled() {
            break;
        }
        if markers.is_unchanged(transcript.marker.as_ref()) {
            report.sources_unchanged += 1;
            continue;
        }
        // A transcript named after a session a generation already covers
        // need not be read at all.
        let stem = transcript.path.file_stem().and_then(|s| s.to_str());
        if stem.is_some_and(|id| provider_ids.contains(id)) {
            if generations_stored {
                markers.record(transcript.marker.as_ref());
            }
            continue;
        }
        report.sources_read += 1;
        match import_claude_transcript(&transcript.path, redactor, &known_secrets) {
            Ok(Some(session)) => {
                if session
                    .provider_session_id
                    .as_ref()
                    .is_some_and(|id| provider_ids.contains(id))
                {
                    if generations_stored {
                        markers.record(transcript.marker.as_ref());
                    }
                } else if persist(session, &mut report)? {
                    markers.record(transcript.marker.as_ref());
                }
            }
            Ok(None) => markers.record(transcript.marker.as_ref()),
            Err(err) => {
                report.skipped_errors += 1;
                tracing::warn!(path = %transcript.path.display(), %err, "skipped Claude transcript during coordinator history import");
            }
        }
    }

    timing.mark("claude_transcripts");
    for rollout in &inventory.codex {
        if !enabled() {
            break;
        }
        import_rollout(rollout, &mut report)?;
    }

    timing.mark("codex_transcripts");
    timing.finish();
    Ok(report)
}

/// Cached snapshot of `WorkDb` products and projects used to attribute turns
/// without issuing redundant table scans per item.
#[derive(bon::Builder)]
struct ProductLookupIndex {
    products: Vec<Product>,
    product_id_by_slug: HashMap<String, String>,
    /// Lowercase `owner/repo` and repo tail extracted from `repo_remote_url`.
    repo_hints: Vec<(String, String)>,
    projects_by_short_id: HashMap<i64, Vec<Project>>,
    projects_by_product_and_short: HashMap<(String, i64), Project>,
    projects_by_design_doc: HashMap<String, Project>,
}

impl ProductLookupIndex {
    fn empty() -> Self {
        Self {
            products: Vec::new(),
            product_id_by_slug: HashMap::new(),
            repo_hints: Vec::new(),
            projects_by_short_id: HashMap::new(),
            projects_by_product_and_short: HashMap::new(),
            projects_by_design_doc: HashMap::new(),
        }
    }

    fn load(work_db: &WorkDb) -> Result<Self> {
        let products = work_db
            .list_products()
            .context("listing products for coordinator history attribution")?;
        let mut product_id_by_slug = HashMap::new();
        let mut repo_hints = Vec::new();
        let mut projects_by_short_id: HashMap<i64, Vec<Project>> = HashMap::new();
        let mut projects_by_product_and_short = HashMap::new();
        let mut projects_by_design_doc = HashMap::new();

        for product in &products {
            product_id_by_slug.insert(product.slug.to_ascii_lowercase(), product.id.clone());
            if let Some(remote) = product.repo_remote_url.as_deref()
                && let Some(owner_repo) = extract_owner_repo(remote)
            {
                repo_hints.push((owner_repo.to_ascii_lowercase(), product.id.clone()));
            }
            let projects = work_db
                .list_projects(&product.id, None)
                .with_context(|| format!("listing projects for product {}", product.id))?;
            for project in projects {
                if let Some(short_id) = project.short_id {
                    projects_by_short_id.entry(short_id).or_default().push(project.clone());
                    projects_by_product_and_short.insert((product.id.clone(), short_id), project.clone());
                }
                if let Some(doc_path) = project.design_doc_path.as_deref()
                    && !doc_path.is_empty()
                {
                    projects_by_design_doc.insert(doc_path.to_owned(), project);
                }
            }
        }

        Ok(Self {
            products,
            product_id_by_slug,
            repo_hints,
            projects_by_short_id,
            projects_by_product_and_short,
            projects_by_design_doc,
        })
    }
}

fn extract_owner_repo(remote: &str) -> Option<String> {
    let trimmed = remote.trim().trim_end_matches('/').trim_end_matches(".git");
    if let Some(rest) = trimmed.strip_prefix("git@") {
        let (_, path) = rest.split_once(':')?;
        let mut parts = path.split('/').filter(|p| !p.is_empty());
        let owner = parts.next()?;
        let repo = parts.next()?;
        return Some(format!("{owner}/{repo}"));
    }
    let after_scheme = trimmed.split_once("://").map(|(_, rest)| rest).unwrap_or(trimmed);
    let mut parts = after_scheme.split('/').filter(|p| !p.is_empty());
    let _host = parts.next()?;
    let owner = parts.next()?;
    let repo = parts.next()?;
    Some(format!("{owner}/{repo}"))
}

fn text_contains_slug_flag(lower_text: &str, slug_lower: &str) -> bool {
    for needle in [format!("--product {slug_lower}"), format!("--product={slug_lower}")] {
        if let Some(idx) = lower_text.find(&needle) {
            let after = &lower_text[idx + needle.len()..];
            let next_is_word = after
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            if !next_is_word {
                return true;
            }
        }
    }
    false
}

/// Where a turn's images are read from and where they are kept.
#[derive(Clone, Copy)]
struct ImageDirs<'a> {
    generation: Option<&'a Path>,
    media: Option<&'a Path>,
}

fn build_turn_inputs(
    lookups: &WorkLookups<'_>,
    index: &ProductLookupIndex,
    turns: Vec<ImportedHistoryTurn>,
    image_dirs: ImageDirs<'_>,
    send_products: Option<&HashMap<String, String>>,
    images_pending: &mut bool,
    enabled: &dyn Fn() -> bool,
) -> Result<Vec<CoordinatorHistoryTurnInput>> {
    let mut out = Vec::with_capacity(turns.len());
    for turn in turns {
        if !enabled() {
            return Ok(Vec::new());
        }
        let selected_product_id = turn
            .client_message_id
            .as_deref()
            .and_then(|cmid| send_products.and_then(|map| map.get(cmid)))
            .cloned();

        let mut explicit_products: Vec<String> = Vec::new();
        let mut work_item_products: Vec<String> = Vec::new();
        let mut referenced_entities: BTreeSet<String> = BTreeSet::new();

        // 1. Qualified short-id mentions (`slug/T<n>` or `slug/P<n>`).
        for (slug, prefix, num) in &turn.references.qualified_short_ids {
            if let Some(pid) = index.product_id_by_slug.get(slug) {
                if !explicit_products.contains(pid) {
                    explicit_products.push(pid.clone());
                }
                if *prefix == 'P' {
                    if let Some(proj) = index.projects_by_product_and_short.get(&(pid.clone(), *num)) {
                        referenced_entities.insert(format!("project:{}", proj.id));
                    }
                } else if let Some(item) = lookups.work_item_by_short_id(pid, *num) {
                    referenced_entities.extend(item.entities);
                }
            }
        }

        // 2. Explicit `--product <slug>` flags and repo `owner/repo` hints.
        if !turn.references.combined_text.is_empty() {
            let lower = turn.references.combined_text.to_ascii_lowercase();
            for product in &index.products {
                let slug_lower = product.slug.to_ascii_lowercase();
                if text_contains_slug_flag(&lower, &slug_lower) && !explicit_products.contains(&product.id) {
                    explicit_products.push(product.id.clone());
                }
            }
            for (owner_repo, pid) in &index.repo_hints {
                if lower.contains(owner_repo) && !explicit_products.contains(pid) {
                    explicit_products.push(pid.clone());
                }
            }
        }

        // 3. Canonical task / project ids.
        for task_id in &turn.references.canonical_task_ids {
            if let Some(item) = lookups.work_item(task_id) {
                if !work_item_products.contains(&item.product_id) {
                    work_item_products.push(item.product_id);
                }
                referenced_entities.extend(item.entities);
            }
        }
        for proj_id in &turn.references.canonical_project_ids {
            if let Some((id, product_id)) = lookups.project(proj_id) {
                if !work_item_products.contains(&product_id) {
                    work_item_products.push(product_id);
                }
                referenced_entities.insert(format!("project:{id}"));
            }
        }

        // 4. Unambiguous bare short-id mentions (`T<n>`, `P<n>`).
        for (prefix, num) in &turn.references.bare_short_ids {
            if *prefix == 'P' {
                if let Some(matches) = index.projects_by_short_id.get(num)
                    && matches.len() == 1
                {
                    let proj = &matches[0];
                    if !work_item_products.contains(&proj.product_id) {
                        work_item_products.push(proj.product_id.clone());
                    }
                    referenced_entities.insert(format!("project:{}", proj.id));
                }
            } else if let Some((product_id, item_id)) = lookups.unambiguous_short_id(*num) {
                if !work_item_products.contains(&product_id) {
                    work_item_products.push(product_id);
                }
                referenced_entities.insert(format!("task:{item_id}"));
            }
        }

        // 5. Design doc path matches.
        for doc_path in &turn.references.design_doc_paths {
            referenced_entities.insert(format!("doc:{doc_path}"));
            if let Some(proj) = index.projects_by_design_doc.get(doc_path).or_else(|| {
                index
                    .projects_by_design_doc
                    .iter()
                    .find(|(stored, _)| stored.ends_with(doc_path) || doc_path.ends_with(stored.as_str()))
                    .map(|(_, proj)| proj)
            }) {
                if !work_item_products.contains(&proj.product_id) {
                    work_item_products.push(proj.product_id.clone());
                }
                referenced_entities.insert(format!("project:{}", proj.id));
            }
        }

        // 6. PR numbers.
        for pr_num in &turn.references.pr_numbers {
            referenced_entities.insert(format!("pr:{pr_num}"));
        }

        // Combine products and choose primary_product_id + product_source.
        let mut all_products: BTreeSet<String> = BTreeSet::new();
        for pid in &explicit_products {
            all_products.insert(pid.clone());
        }
        for pid in &work_item_products {
            all_products.insert(pid.clone());
        }
        if let Some(ref pid) = selected_product_id {
            all_products.insert(pid.clone());
        }

        let (primary_product_id, product_source) = if let Some(pid) = explicit_products.first() {
            (Some(pid.clone()), PRODUCT_SOURCE_EXPLICIT)
        } else if let Some(pid) = work_item_products.first() {
            (Some(pid.clone()), PRODUCT_SOURCE_WORK_ITEM)
        } else if let Some(pid) = selected_product_id {
            (Some(pid), PRODUCT_SOURCE_SELECTED_PRODUCT)
        } else {
            (None, PRODUCT_SOURCE_UNSCOPED)
        };

        let mut item_inputs = Vec::with_capacity(turn.items.len());
        for mut imported_item in turn.items {
            if let (Some(gen_dir), Some(media_dir)) = (image_dirs.generation, image_dirs.media)
                && let CoordinatorChatItemKind::Message(ref mut msg) = imported_item.item.kind
            {
                for image in &mut msg.images {
                    if !enabled() {
                        return Ok(Vec::new());
                    }
                    *images_pending |= !archive_image_to_durable_media_if(gen_dir, media_dir, image, enabled);
                }
            }
            let item_json = serde_json::to_string(&imported_item.item)
                .with_context(|| format!("serializing coordinator history item {}", imported_item.item_uid))?;
            item_inputs.push(
                CoordinatorHistoryItemInput::builder()
                    .item_uid(imported_item.item_uid)
                    .item_id(imported_item.item_id)
                    .item_seq(i64::try_from(imported_item.item_seq).unwrap_or(0))
                    .created_at_ms(i64::try_from(imported_item.created_at_ms).unwrap_or(0))
                    .item_kind(imported_item.item_kind)
                    .item_json(item_json)
                    .searchable_text(imported_item.searchable_text)
                    .build(),
            );
        }

        out.push(
            CoordinatorHistoryTurnInput::builder()
                .turn_uid(turn.turn_uid)
                .turn_seq(i64::try_from(turn.turn_seq).unwrap_or(0))
                .maybe_primary_product_id(primary_product_id)
                .product_source(product_source)
                .product_ids(all_products.into_iter().collect())
                .compaction_before(turn.compaction_before)
                .referenced_entities(referenced_entities.into_iter().collect())
                .owner_excerpt(turn.owner_excerpt)
                .reply_excerpt(turn.reply_excerpt)
                .started_at_ms(i64::try_from(turn.started_at_ms).unwrap_or(0))
                .ended_at_ms(i64::try_from(turn.ended_at_ms).unwrap_or(0))
                .items(item_inputs)
                .build(),
        );
    }
    Ok(out)
}

fn extension_for_mime(mime: &str) -> &'static str {
    match mime.to_ascii_lowercase().as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "image",
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Content-address copy a generation-local prompt attachment image into
/// `<state_root>/coordinator-chat-media/<sha256>.<ext>` (`0700` dir, `0600`
/// file) and rewrite the archived item's `image.path` to the durable relative
/// path so images outlive `GenerationStore` pruning.
///
/// `false` when the image could still be archived by trying again.
fn archive_image_to_durable_media_if(
    generation_dir: &Path,
    media_root: &Path,
    image: &mut CoordinatorChatMessageImage,
    enabled: &dyn Fn() -> bool,
) -> bool {
    if image.path.starts_with(&format!("{COORDINATOR_CHAT_MEDIA_DIR_NAME}/")) {
        return true;
    }
    let rel = Path::new(&image.path);
    if !rel.starts_with("images") || rel.components().any(|c| !matches!(c, Component::Normal(_))) {
        return true;
    }
    let src = generation_dir.join(rel);
    let meta = match fs::symlink_metadata(&src) {
        Ok(meta) => meta,
        Err(err) => return err.kind() == std::io::ErrorKind::NotFound,
    };
    if !meta.is_file() {
        return true;
    }
    let Ok(bytes) = fs::read(&src) else {
        return false;
    };
    let digest = sha256_hex(&bytes);
    let ext = extension_for_mime(&image.mime_type);
    let filename = format!("{digest}.{ext}");
    if !enabled() {
        return false;
    }
    if !media_root.exists()
        && let Err(err) = fs::DirBuilder::new().recursive(true).mode(0o700).create(media_root)
    {
        tracing::warn!(dir = %media_root.display(), ?err, "failed to create coordinator-chat-media directory");
        return false;
    }
    let dest = media_root.join(&filename);
    if !enabled() {
        return false;
    }
    if !dest.exists()
        && let Err(err) = write_blob_atomic_with_mode(&dest, &bytes, 0o600)
    {
        tracing::warn!(dest = %dest.display(), ?err, "failed to write durable coordinator chat image");
        return false;
    }
    image.path = format!("{COORDINATOR_CHAT_MEDIA_DIR_NAME}/{filename}");
    true
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}
