//! Thin runtime bridge to deterministic thread reconciliation.
use super::*;
use boss_work_db::CoordinatorThreadRpc;
use std::sync::atomic::Ordering;

pub(super) async fn observe_rpc(
    state: &ServerState,
    peer_pid: Option<libc::pid_t>,
    item: &WorkItem,
    operation: &str,
    started: bool,
) {
    observe_rpcs(state, peer_pid, [(item.primary_id(), started)], operation).await;
}

/// Correlate every item one request touched with the running root turn.
pub(super) async fn observe_rpcs<'a>(
    state: &ServerState,
    peer_pid: Option<libc::pid_t>,
    targets: impl IntoIterator<Item = (&'a str, bool)>,
    operation: &str,
) {
    if !coordinator_threads::enabled(state) || !matches!(state.classify_peer(peer_pid), PeerClass::Coordinator) {
        return;
    }
    let Some(service) = state.live_coordinator_chat_service() else {
        return;
    };
    let Ok(snapshot) = service.attribution_snapshot().await else {
        return;
    };
    let Some(turn) = snapshot.turns.iter().rev().find(|turn| !turn.completed) else {
        return;
    };
    let rpcs = targets
        .into_iter()
        .map(|(target_id, started)| CoordinatorThreadRpc {
            turn_id: turn.turn_id.clone(),
            target_id: target_id.to_owned(),
            operation: operation.to_owned(),
            started,
        })
        .collect::<Vec<_>>();
    if let Err(err) = state
        .work_db
        .record_coordinator_thread_rpcs(service.generation_id(), &rpcs)
    {
        tracing::warn!(?err, "could not persist coordinator work correlation");
    }
}

/// Chat housekeeping must not introduce a scheduling barrier in the mutation
/// publisher: merge and worker-notice flows own their own publication order.
pub(super) fn work_changed(state: &ServerState, ids: &[String]) {
    if !coordinator_threads::enabled(state) {
        return;
    }
    {
        let mut pending = state.coordinator.work_change_ids.lock().expect("work_change_ids");
        pending.extend(ids.iter().cloned());
        if pending.is_empty() {
            return;
        }
        if state.coordinator.work_change_scheduled.swap(true, Ordering::AcqRel) {
            return;
        }
    }
    let weak = state._self_weak.clone();
    boss_task_scope::spawn(async move {
        loop {
            let Some(state) = weak.upgrade() else {
                break;
            };
            let ids: Vec<String> = {
                let mut pending = state.coordinator.work_change_ids.lock().expect("work_change_ids");
                std::mem::take(&mut *pending).into_iter().collect()
            };
            if ids.is_empty() {
                state.coordinator.work_change_scheduled.store(false, Ordering::Release);
                let pending = state.coordinator.work_change_ids.lock().expect("work_change_ids");
                if pending.is_empty() {
                    break;
                }
                drop(pending);
                if state.coordinator.work_change_scheduled.swap(true, Ordering::AcqRel) {
                    break;
                }
                continue;
            }
            reconcile_work_change(&state, &ids).await;
        }
    });
}

async fn reconcile_work_change(state: &ServerState, ids: &[String]) {
    if !coordinator_threads::enabled(state)
        || !state
            .feature_flags
            .is_enabled(boss_feature_flags::COORDINATOR_PERSISTENT_HISTORY_FLAG)
    {
        return;
    }
    let db = state.work_db.clone();
    let flags = state.feature_flags.clone();
    let ids = ids.to_vec();
    match tokio::task::spawn_blocking(move || {
        if !flags.is_enabled(boss_feature_flags::COORDINATOR_THREADS_FLAG) {
            return Ok(None);
        }
        if !db.coordinator_work_reconciliation_needed(&ids)? {
            return Ok(None);
        }
        boss_coordinator_thread_reconciler::reconcile_work_with_notice_policy(
            &db,
            &ids,
            coordinator_threads::now_ms(),
            flags.is_enabled("coordinator_work_notice_provenance"),
            flags.is_enabled(boss_feature_flags::COORDINATOR_THREAD_PER_REQUEST_FLAG),
        )
        .map(Some)
    })
    .await
    {
        Ok(Ok(None)) => {}
        Ok(Ok(Some(changes))) => {
            if !changes.threads.is_empty() || !changes.tags.is_empty() {
                coordinator_threads::publish(state, changes.threads, changes.tags).await;
            }
            deliver_notices(state).await;
        }
        result => tracing::warn!(?result, "coordinator work reconciliation failed"),
    }
}

pub(super) async fn deliver_notices(state: &ServerState) {
    if !coordinator_threads::enabled(state)
        || !state
            .feature_flags
            .is_enabled(boss_feature_flags::COORDINATOR_PERSISTENT_HISTORY_FLAG)
    {
        return;
    }
    let Some(service) = state.live_coordinator_chat_service() else {
        return;
    };
    // An old generation may already contain the keyed notice. Let startup
    // import finish, then acknowledge that copy before delivering to a new one.
    drop(state.coordinator.history_import_lock.lock().await);
    let db = state.work_db.clone();
    let provenance_notices = state.feature_flags.is_enabled("coordinator_work_notice_provenance");
    let per_request = coordinator_threads::filing_resolution_enabled(state);
    let (changes, notices) = match tokio::task::spawn_blocking(move || {
        let tags = db.archive_coordinator_thread_notices()?;
        let mut ids = std::collections::BTreeSet::new();
        for tag in &tags {
            for id in &tag.thread_ids {
                if let Some(thread) = db.get_coordinator_thread(id)? {
                    ids.extend(
                        thread
                            .links
                            .into_iter()
                            .filter(|link| link.target_kind != boss_protocol::CoordinatorThreadLinkKind::Subagent)
                            .map(|link| link.target_id),
                    );
                }
            }
        }
        let mut changes = boss_coordinator_thread_reconciler::reconcile_work_with_notice_policy(
            &db,
            &ids.into_iter().collect::<Vec<_>>(),
            coordinator_threads::now_ms(),
            provenance_notices,
            per_request,
        )?;
        changes.tags.extend(tags);
        Ok::<_, anyhow::Error>((changes, db.pending_coordinator_thread_notices()?))
    })
    .await
    {
        Ok(Ok(result)) => result,
        result => {
            tracing::warn!(?result, "could not read coordinator notice outbox");
            return;
        }
    };
    if !changes.tags.is_empty() || !changes.threads.is_empty() {
        coordinator_threads::publish(state, changes.threads, changes.tags).await;
    }
    for notice in notices {
        if !coordinator_threads::enabled(state) {
            break;
        }
        if let Err(err) = service
            .append_notice_once(notice.id, boss_protocol::CoordinatorChatNoticeKind::Info, notice.text)
            .await
        {
            tracing::warn!(?err, "coordinator notice delivery pending retry");
            break;
        }
    }
}
