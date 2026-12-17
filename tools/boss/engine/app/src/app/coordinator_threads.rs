//! WorkDb-backed thread RPCs and active-filter attribution over the shared chat.
use super::*;
use boss_protocol::{
    CoordinatorChatFetchOutcome, CoordinatorChatItemThreadTags, CoordinatorChatOperation, CoordinatorChatOutcome,
    CoordinatorChatTopicUpdate, CoordinatorThreadSummary, TopicEventPayload,
};

pub(super) fn enabled(state: &ServerState) -> bool {
    state
        .feature_flags
        .is_enabled(boss_feature_flags::COORDINATOR_THREADS_FLAG)
}

pub(super) async fn publish(
    state: &ServerState,
    upserted: Vec<CoordinatorThreadSummary>,
    item_threads: Vec<CoordinatorChatItemThreadTags>,
) {
    let threads_enabled = enabled(state);
    let generation = state
        .coordinator
        .chat
        .lock()
        .expect("coordinator_chat lock")
        .live_service
        .as_ref()
        .map(|s| s.generation_id().to_owned())
        .unwrap_or_default();
    state
        .publish_coordinator_chat_payload(TopicEventPayload::CoordinatorChat {
            generation,
            update: CoordinatorChatTopicUpdate::Threads {
                upserted: if threads_enabled { upserted } else { Vec::new() },
                removed_ids: Vec::new(),
                item_threads: if threads_enabled { item_threads } else { Vec::new() },
                threads_enabled,
            },
        })
        .await;
}

fn list(
    db: &WorkDb,
    product: Option<&str>,
    include_closed: bool,
    search: Option<&str>,
) -> Result<Vec<CoordinatorThreadSummary>> {
    let Some(product) = product else {
        return Ok(Vec::new());
    };
    let mut threads = db.list_coordinator_threads(product, false, search, 500)?;
    if include_closed {
        threads.extend(db.list_coordinator_threads(product, true, search, 500)?);
        threads.sort_by(|a, b| (&b.last_activity_at, &b.id).cmp(&(&a.last_activity_at, &a.id)));
    }
    Ok(threads)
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
            list(&state.work_db, product.as_deref(), true, None)?,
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
/// later. Existing prompt badges preserve attribution after service recovery.
pub(super) fn tag_active_turns(
    state: &ServerState,
    turns: &[boss_engine_coordinator_chat::ImportedHistoryTurn],
) -> Result<ActiveTagging> {
    if !enabled(state) {
        return Ok(ActiveTagging::default());
    }
    let tracked = state
        .coordinator
        .chat
        .lock()
        .expect("coordinator_chat lock")
        .send_threads
        .snapshot();
    let mut recovered = state
        .work_db
        .coordinator_active_filter_threads_batch(&turns.iter().map(|turn| turn.turn_uid.clone()).collect::<Vec<_>>())?;
    let mut changed_items = Vec::new();
    let mut failed_turns = Vec::new();
    for turn in turns {
        let mut thread_ids = std::collections::BTreeSet::new();
        if let Some(thread_id) = turn.client_message_id.as_ref().and_then(|id| tracked.get(id)) {
            thread_ids.insert(thread_id.clone());
        }
        let item_ids = turn.items.iter().map(|item| item.item_uid.clone()).collect::<Vec<_>>();
        thread_ids.extend(recovered.remove(&turn.turn_uid).unwrap_or_default());
        let mut changed = false;
        for thread_id in thread_ids {
            if !enabled(state) {
                return Ok(ActiveTagging::default());
            }
            match state
                .work_db
                .tag_coordinator_thread_turn(&thread_id, &turn.turn_uid, "active_filter", now_ms())
            {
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
            changed_items.extend(item_ids);
        }
    }
    Ok(ActiveTagging {
        tags: state.work_db.coordinator_chat_item_thread_tags(&changed_items)?,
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

pub(super) struct ThreadSendBinding {
    client_message_id: String,
    pub(super) thread_id: String,
}

pub(super) async fn prepare_send(
    state: &Arc<ServerState>,
    operation: &mut CoordinatorChatOperation,
) -> Result<Option<ThreadSendBinding>> {
    let CoordinatorChatOperation::Send {
        client_message_id,
        active_thread_id,
        ..
    } = operation
    else {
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
    match tokio::task::spawn_blocking(move || db.get_coordinator_thread(&lookup)).await {
        Ok(Ok(Some(_))) => {}
        result => {
            tracing::warn!(?result, %thread_id, "sending without unavailable thread filter");
            *active_thread_id = None;
            return Ok(None);
        }
    }
    Ok(Some(ThreadSendBinding {
        client_message_id: client_message_id.clone(),
        thread_id,
    }))
}

/// Installed by the service only after a new intent is durable, before its
/// first item can reach the sole live history worker. Duplicate sends never
/// change recovered attribution, even after this cache has been evicted.
pub(super) fn acceptance_callback(
    state: Arc<ServerState>,
    binding: Option<ThreadSendBinding>,
    accepted: Arc<std::sync::atomic::AtomicBool>,
) -> Box<dyn FnOnce() + Send> {
    Box::new(move || {
        if let Some(binding) = binding {
            state
                .coordinator
                .chat
                .lock()
                .expect("coordinator_chat lock")
                .send_threads
                .record(binding.client_message_id, binding.thread_id);
        }
        accepted.store(true, std::sync::atomic::Ordering::Release);
    })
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
