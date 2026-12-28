//! "Clear chat": each conversation's "show from here" point.
//!
//! Clearing changes only what apps are shown. The running session, its journal
//! and saved history are untouched, and nothing is deleted.

use std::collections::HashMap;
use std::sync::Mutex as StdMutex;

use boss_engine_utils::epoch_time::now_epoch_ms;
use boss_protocol::{
    CoordinatorChatClearPoint, CoordinatorChatFetchOutcome, CoordinatorChatOutcome, CoordinatorChatTopicUpdate,
    CoordinatorChatView, TopicEventPayload,
};
use boss_work_db::MAIN_COORDINATOR_INSTANCE_ID;
use tokio::sync::watch;

use super::*;

/// Stored views, cached because every pushed item is checked against one.
#[derive(Default)]
pub(crate) struct ChatViews {
    cache: StdMutex<HashMap<String, CoordinatorChatView>>,
    changes: watch::Sender<u64>,
}

impl ChatViews {
    /// Ticks whenever any conversation's view changes.
    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }
}

pub(crate) fn enabled(state: &ServerState) -> bool {
    state
        .feature_flags
        .is_enabled(boss_feature_flags::COORDINATOR_CHAT_CLEAR_FLAG)
}

/// What `instance_id`'s chat shows: everything while the kill switch is off.
pub(crate) fn view(state: &ServerState, instance_id: &str) -> CoordinatorChatView {
    if !enabled(state) {
        return CoordinatorChatView::default();
    }
    let mut cache = state.coordinator.chat_views.cache.lock().expect("chat views lock");
    if let Some(view) = cache.get(instance_id) {
        return view.clone();
    }
    match state.work_db.coordinator_chat_view(instance_id) {
        Ok(view) => {
            cache.insert(instance_id.to_owned(), view.clone());
            view
        }
        Err(err) => {
            tracing::warn!(?err, instance_id, "could not read the coordinator chat clear point");
            CoordinatorChatView::default()
        }
    }
}

/// Clear (`cleared`) or restore `instance_id`'s chat and tell connected apps.
pub(crate) async fn set_cleared(
    state: &Arc<ServerState>,
    instance_id: &str,
    cleared: bool,
) -> Result<CoordinatorChatView, String> {
    if !enabled(state) {
        return Err("clearing the chat is turned off".to_owned());
    }
    let service = state.live_coordinator_chat_service_for_instance(instance_id);
    let point = match cleared {
        false => None,
        true => {
            let now = u64::try_from(now_epoch_ms()).unwrap_or(u64::MAX);
            let nothing_live = CoordinatorChatClearPoint {
                cleared_before_ms: now,
                kept: Vec::new(),
            };
            Some(match &service {
                Some(service) => service.clear_point(now).await.unwrap_or(nothing_live),
                None => nothing_live,
            })
        }
    };
    let view = {
        let mut cache = state.coordinator.chat_views.cache.lock().expect("chat views lock");
        let view = state
            .work_db
            .set_coordinator_chat_clear_point(instance_id, point.as_ref())
            .map_err(|err| {
                tracing::error!(?err, instance_id, "could not store the coordinator chat clear point");
                "the chat could not be cleared".to_owned()
            })?;
        cache.insert(instance_id.to_owned(), view.clone());
        view
    };
    state.coordinator.chat_views.changes.send_modify(|ticks| *ticks += 1);
    // The app topic carries only `main`; other instances are watched over gRPC.
    if instance_id == MAIN_COORDINATOR_INSTANCE_ID {
        let generation = service.map(|service| service.generation_id().to_owned());
        state
            .publish_coordinator_chat_payload(TopicEventPayload::CoordinatorChat {
                generation: generation.unwrap_or_default(),
                update: CoordinatorChatTopicUpdate::ClearState { clear: view.state() },
            })
            .await;
    }
    Ok(view)
}

/// `CoordinatorChatOperation::SetCleared` from the app, which shows `main`.
pub(crate) async fn handle(state: &Arc<ServerState>, cleared: bool) -> FrontendEvent {
    match set_cleared(state, MAIN_COORDINATOR_INSTANCE_ID, cleared).await {
        Ok(view) => FrontendEvent::CoordinatorChatResult {
            outcome: CoordinatorChatOutcome::ClearState(view.state()),
        },
        Err(message) => FrontendEvent::Error {
            message: format!("coordinator_chat: {message}"),
        },
    }
}

/// Drop what was cleared from a fetch answer. An absent `clear` tells the app
/// not to offer the action.
pub(crate) fn filter_fetch(state: &ServerState, instance_id: &str, fetch: &mut CoordinatorChatFetchOutcome) {
    if !enabled(state) {
        return;
    }
    let view = view(state, instance_id);
    view.retain(&mut fetch.items);
    fetch.clear = Some(view.state());
}

/// Whether a push re-sends an item that was cleared.
pub(crate) fn hides(state: &ServerState, instance_id: &str, update: &CoordinatorChatTopicUpdate) -> bool {
    matches!(update, CoordinatorChatTopicUpdate::Item { item }
        if !view(state, instance_id).shows(&item.id, item.ts_ms))
}
