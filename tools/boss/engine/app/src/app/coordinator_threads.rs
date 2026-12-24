//! WorkDb-backed thread RPCs and active-filter attribution over the shared chat.
use super::*;
use boss_coordinator_thread_reconciler::Changes;
use boss_engine_coordinator_chat::{ActiveThreadFilter, ImportedHistoryTurn};
use std::collections::{BTreeMap, BTreeSet};

use boss_protocol::{
    CoordinatorChatFetchOutcome, CoordinatorChatItemThreadTags, CoordinatorChatOperation, CoordinatorChatOutcome,
    CoordinatorChatTopicUpdate, CoordinatorThreadSummary, TopicEventPayload,
};

pub(super) fn enabled(state: &ServerState) -> bool {
    state
        .feature_flags
        .is_enabled(boss_feature_flags::COORDINATOR_THREADS_FLAG)
}

/// Whether duplicate threads of one topic are combined.
pub(super) fn topic_grouping_enabled(state: &ServerState) -> bool {
    enabled(state)
        && state
            .feature_flags
            .is_enabled(boss_feature_flags::COORDINATOR_THREAD_TOPIC_GROUPING_FLAG)
}

/// Whether each request's thread resolves once its work is filed.
pub(super) fn filing_resolution_enabled(state: &ServerState) -> bool {
    enabled(state)
        && state
            .feature_flags
            .is_enabled(boss_feature_flags::COORDINATOR_THREAD_PER_REQUEST_FLAG)
}

/// Whether unsettled `seed` threads are withheld from clients until naming
/// settles them as `utility_refined` or `work_item`.
pub(super) fn hide_until_named_enabled(state: &ServerState) -> bool {
    enabled(state)
        && state
            .feature_flags
            .is_enabled(boss_feature_flags::COORDINATOR_THREAD_HIDE_UNTIL_NAMED_FLAG)
}

/// Clear finished and inactive threads, and trim history, once a minute.
pub(super) fn spawn_lifecycle_sweep(state: &Arc<ServerState>) -> tokio::task::JoinHandle<()> {
    use boss_engine_runtime::thread_lifecycle_sweep::{DEFAULT_INTERVAL, ThreadLifecycleSweep, spawn_loop};

    let sweep = ThreadLifecycleSweep {
        work_db: state.work_db.clone(),
        settings: state.settings.clone(),
        feature_flags: state.feature_flags.clone(),
        media_root: super::coordinator_history::coordinator_chat_media_root(state),
    };
    let state = Arc::downgrade(state);
    spawn_loop(sweep, DEFAULT_INTERVAL, move |threads| {
        let state = state.upgrade();
        async move {
            if let Some(state) = state {
                publish(&state, threads, Vec::new()).await;
            }
        }
    })
}

pub(super) async fn publish(
    state: &ServerState,
    threads: Vec<CoordinatorThreadSummary>,
    tags: Vec<CoordinatorChatItemThreadTags>,
) {
    let removed = Vec::new();
    push(state, Changes { threads, tags, removed }).await;
}

/// Publish the result of a pass, which often changes nothing.
pub(super) async fn publish_changes(state: &ServerState, changes: Changes) {
    if !changes.threads.is_empty() || !changes.tags.is_empty() || !changes.removed.is_empty() {
        push(state, changes).await;
    }
}

/// Republish all current `seed` rows so toggling
/// `coordinator_thread_hide_until_named` off immediately reveals previously
/// hidden threads in connected apps.
pub(super) async fn publish_seed_threads(state: &ServerState) {
    if !enabled(state) {
        return;
    }
    let db = state.work_db.clone();
    let threads = tokio::task::spawn_blocking(move || -> Result<Vec<CoordinatorThreadSummary>> {
        let mut rows = Vec::new();
        for id in db.coordinator_seed_thread_ids()? {
            if let Some(thread) = db.get_coordinator_thread(&id)? {
                rows.push(thread);
            }
        }
        Ok(rows)
    })
    .await;
    match threads {
        Ok(Ok(rows)) => {
            if !rows.is_empty() {
                publish(state, rows, Vec::new()).await;
            }
        }
        result => tracing::warn!(?result, "could not load seed coordinator threads to republish"),
    }
}

/// An empty push still tells clients whether threads are enabled. Any `seed`
/// thread reaching this chokepoint is queued for detached naming; while
/// `coordinator_thread_hide_until_named` is enabled, `seed` threads are withheld
/// from the pushed list until naming settles them so clients never display a
/// placeholder name and archival never waits on a model call.
async fn push(state: &ServerState, mut changes: Changes) {
    let threads_enabled = enabled(state);
    if threads_enabled {
        let seed_ids = changes
            .threads
            .iter()
            .filter(|thread| thread.title_source == "seed")
            .map(|thread| thread.id.clone())
            .collect::<Vec<_>>();
        if !seed_ids.is_empty() {
            super::coordinator_thread_followup::queue_seed_titles(state, seed_ids);
        }
        if hide_until_named_enabled(state) {
            changes.threads.retain(|thread| thread.title_source != "seed");
        }
    }
    let generation = state
        .coordinator
        .chat
        .lock()
        .expect("coordinator_chat lock")
        .main()
        .and_then(|slot| slot.live_service.as_ref())
        .map(|s| s.generation_id().to_owned())
        .unwrap_or_default();
    // Lets a client that is viewing a retired thread follow it to the survivor.
    // On failure it only loses that: `removed_ids` still retires the thread.
    let merged_ids = state
        .work_db
        .coordinator_thread_survivors(&changes.removed)
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "failed to resolve merged coordinator threads");
            Default::default()
        });
    state
        .publish_coordinator_chat_payload(TopicEventPayload::CoordinatorChat {
            generation,
            update: CoordinatorChatTopicUpdate::Threads {
                upserted: if threads_enabled { changes.threads } else { Vec::new() },
                removed_ids: if threads_enabled { changes.removed } else { Vec::new() },
                merged_ids: if threads_enabled {
                    merged_ids
                } else {
                    Default::default()
                },
                item_threads: if threads_enabled { changes.tags } else { Vec::new() },
                threads_enabled,
            },
        })
        .await;
}

pub(super) fn list(
    db: &WorkDb,
    product: Option<&str>,
    include_closed: bool,
    search: Option<&str>,
    hide_until_named: bool,
) -> Result<Vec<CoordinatorThreadSummary>> {
    let Some(product) = product else {
        return Ok(Vec::new());
    };
    Ok(db
        .list_coordinator_threads(Some(product), include_closed, search, 500)?
        .into_iter()
        .filter(|thread| !hide_until_named || thread.title_source != "seed")
        .collect())
}

pub(super) async fn handle(state: &Arc<ServerState>, operation: &CoordinatorChatOperation) -> Option<FrontendEvent> {
    use CoordinatorChatOperation as Op;
    if !matches!(
        operation,
        Op::ListThreads { .. } | Op::CloseThread { .. } | Op::ReopenThread { .. } | Op::MarkThreadSeen { .. }
    ) {
        return None;
    }
    let threads_enabled = enabled(state);
    if !threads_enabled {
        return Some(match operation {
            Op::ListThreads { .. } => FrontendEvent::CoordinatorChatResult {
                outcome: CoordinatorChatOutcome::Threads {
                    threads: Vec::new(),
                    threads_enabled,
                },
            },
            _ => error("coordinator threads are disabled"),
        });
    }
    let selected = state.selected_product_state().await.product_id().map(str::to_owned);
    let operation = operation.clone();
    let mutation = !matches!(operation, Op::ListThreads { .. });
    let state_for_db = state.clone();
    let result = tokio::task::spawn_blocking(move || {
        anyhow::ensure!(enabled(&state_for_db), "coordinator threads are disabled");
        let db = &state_for_db.work_db;
        match operation {
            Op::ListThreads {
                product_id,
                include_closed,
                search,
            } => list(
                db,
                product_id.as_deref().or(selected.as_deref()),
                include_closed,
                search.as_deref(),
                hide_until_named_enabled(&state_for_db),
            ),
            Op::CloseThread { thread_id } => Ok(vec![db.set_coordinator_thread_closed(&thread_id, true, now_ms())?]),
            Op::ReopenThread { thread_id } => {
                Ok(vec![db.set_coordinator_thread_closed(&thread_id, false, now_ms())?])
            }
            Op::MarkThreadSeen { thread_id, seen_ts_ms } => db.mark_coordinator_threads_seen(
                thread_id.as_deref(),
                selected.as_deref(),
                i64::try_from(seen_ts_ms)?.min(now_ms()),
            ),
            _ => unreachable!(),
        }
    })
    .await;
    Some(match result {
        Ok(Ok(threads)) => {
            if mutation {
                publish(state, threads.clone(), Vec::new()).await;
            }
            FrontendEvent::CoordinatorChatResult {
                outcome: CoordinatorChatOutcome::Threads {
                    threads,
                    threads_enabled: enabled(state),
                },
            }
        }
        Ok(Err(err)) => error(err),
        Err(err) => error(err),
    })
}

pub(super) async fn hydrate(
    state: &Arc<ServerState>,
    mut fetch: Box<CoordinatorChatFetchOutcome>,
) -> Result<Box<CoordinatorChatFetchOutcome>> {
    fetch.threads.clear();
    fetch.item_threads.clear();
    if !enabled(state) {
        return Ok(fetch);
    }
    let product = state.selected_product_state().await.product_id().map(str::to_owned);
    let state = state.clone();
    let ids = fetch
        .items
        .iter()
        .map(|item| format!("gen:{}:{}", fetch.generation, item.id))
        .collect::<Vec<_>>();
    let overlay = tokio::task::spawn_blocking(move || {
        if !enabled(&state) {
            return Ok((Vec::new(), Vec::new()));
        }
        Ok::<_, anyhow::Error>((
            list(
                &state.work_db,
                product.as_deref(),
                true,
                None,
                hide_until_named_enabled(&state),
            )?,
            state.work_db.coordinator_chat_item_thread_tags(&ids)?,
        ))
    })
    .await;
    match overlay {
        Ok(Ok((threads, item_threads))) => {
            fetch.threads = threads;
            fetch.item_threads = item_threads;
        }
        result => tracing::warn!(?result, "coordinator thread overlay unavailable"),
    }
    Ok(fetch)
}

pub(super) fn error(err: impl std::fmt::Display) -> FrontendEvent {
    FrontendEvent::Error {
        message: format!("coordinator_chat: {err}"),
    }
}

pub(super) fn now_ms() -> i64 {
    i64::try_from(boss_engine_utils::epoch_time::now_epoch_ms()).unwrap_or(0)
}

/// Attach every archived item in a filtered turn, including replies that arrive
/// later. `bindings` maps prompt item ids to threads as recovered by the chat
/// service; tags already stored for a turn are carried over to its new items.
pub(super) fn tag_active_turns(
    state: &ServerState,
    turns: &[ImportedHistoryTurn],
    bindings: &BTreeMap<String, String>,
) -> Result<ActiveTagging> {
    tag_turns(&state.work_db, &|| enabled(state), turns, bindings)
}

pub(super) fn tag_turns(
    db: &WorkDb,
    enabled: &dyn Fn() -> bool,
    turns: &[ImportedHistoryTurn],
    bindings: &BTreeMap<String, String>,
) -> Result<ActiveTagging> {
    if !enabled() {
        return Ok(ActiveTagging::default());
    }
    let mut recovered =
        db.coordinator_turn_tag_threads_batch(&turns.iter().map(|turn| turn.turn_uid.clone()).collect::<Vec<_>>())?;
    let mut changed_items = Vec::new();
    let mut failed_turns = Vec::new();
    for turn in turns {
        let mut thread_ids = turn
            .items
            .iter()
            .filter_map(|item| bindings.get(&item.item_id).cloned())
            .collect::<BTreeSet<_>>();
        thread_ids.extend(recovered.remove(&turn.turn_uid).unwrap_or_default());
        let mut changed = false;
        for thread_id in thread_ids {
            if !enabled() {
                return Ok(ActiveTagging::default());
            }
            match db.tag_coordinator_thread_turn(&thread_id, &turn.turn_uid, "active_filter", now_ms()) {
                Ok(count) => changed |= count > 0,
                Err(err) => {
                    tracing::warn!(?err, %thread_id, turn = %turn.turn_uid, "skipping unavailable thread tag");
                    if !failed_turns.contains(&turn.turn_uid) {
                        failed_turns.push(turn.turn_uid.clone());
                    }
                }
            }
        }
        if changed {
            changed_items.extend(turn.items.iter().map(|item| item.item_uid.clone()));
        }
    }
    Ok(ActiveTagging {
        tags: db.coordinator_chat_item_thread_tags(&changed_items)?,
        failed_turns,
    })
}

/// Result of one active-filter tagging pass.
#[derive(Default)]
pub(super) struct ActiveTagging {
    pub(super) tags: Vec<CoordinatorChatItemThreadTags>,
    /// Turns whose tagging failed and must be retried on a later pass.
    pub(super) failed_turns: Vec<String>,
}

/// Validate a send's active thread filter and resolve the context that is
/// persisted with its intent. An unavailable filter never blocks the send.
pub(super) async fn prepare_send(
    state: &Arc<ServerState>,
    operation: &mut CoordinatorChatOperation,
) -> Result<Option<ActiveThreadFilter>> {
    let CoordinatorChatOperation::Send { active_thread_id, .. } = operation else {
        return Ok(None);
    };
    if !enabled(state)
        || !state
            .feature_flags
            .is_enabled(boss_feature_flags::COORDINATOR_PERSISTENT_HISTORY_FLAG)
    {
        if active_thread_id.is_some() {
            tracing::warn!("sending without thread attribution because thread history is disabled");
        }
        *active_thread_id = None;
        return Ok(None);
    }
    let Some(thread_id) = active_thread_id.clone() else {
        return Ok(None);
    };
    let db = state.work_db.clone();
    let lookup = thread_id.clone();
    let thread = match tokio::task::spawn_blocking(move || db.get_coordinator_thread(&lookup)).await {
        Ok(Ok(Some(thread))) => thread,
        result => {
            tracing::warn!(?result, %thread_id, "sending without unavailable thread filter");
            *active_thread_id = None;
            return Ok(None);
        }
    };
    Ok(Some(ActiveThreadFilter {
        thread_id,
        title: thread.title,
        linked: thread
            .links
            .iter()
            .map(|link| format!("{} {}", link.target_kind.as_str(), link.target_id))
            .collect(),
    }))
}

/// Run by the service only after a new intent is durable. Duplicate sends never
/// run it, so they can neither change attribution nor reopen a thread.
pub(super) fn acceptance_callback(accepted: Arc<std::sync::atomic::AtomicBool>) -> Box<dyn FnOnce() + Send> {
    Box::new(move || accepted.store(true, std::sync::atomic::Ordering::Release))
}

pub(super) async fn finish_send(
    state: &Arc<ServerState>,
    thread_id: Option<String>,
    newly_accepted: bool,
) -> Result<()> {
    if !newly_accepted || !enabled(state) {
        return Ok(());
    }
    let Some(thread_id) = thread_id else {
        return Ok(());
    };
    let state_for_db = state.clone();
    let thread = tokio::task::spawn_blocking(move || {
        if !enabled(&state_for_db) {
            return Ok(None);
        }
        state_for_db
            .work_db
            .set_coordinator_thread_closed(&thread_id, false, now_ms())
            .map(Some)
    })
    .await??;
    if let Some(thread) = thread {
        publish(state, vec![thread], Vec::new()).await;
    }
    Ok(())
}
