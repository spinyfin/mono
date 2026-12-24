//! Consolidated `FrontendRequest::CoordinatorThreads` handler backing
//! `boss coordinator thread` (`list`, `show`, `tag`, `untag`, `rename`,
//! `close`, `reopen`).
//!
//! Enforces:
//! - Interactive `PeerClass::Coordinator` and human terminal (`PeerClass::Other`)
//!   callers only; `Worker`, `Progression`, and `BackgroundCoordinator` are
//!   refused with `FrontendEvent::WorkerTierDenied`.
//! - Kill-switch feature flag `coordinator_threads` (disables mutations and
//!   returns empty `list` with `threads_enabled: false` while leaving durable
//!   `show` reads inspectable).
//! - Fail-closed redaction via `server_state.conversation_redactor()` and
//!   `CredentialRedactor` on every cross-session `show` excerpt read from
//!   perpetual `WorkDb` history.

use boss_coordinator_threads_cli::{LiveTurn, execute_operation};
use boss_engine_coordinator_chat::TurnKind;
use boss_protocol::{CoordinatorThreadsOperation, CoordinatorThreadsOutcome};

use super::*;

pub(super) async fn handle_coordinator_threads(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let FrontendRequest::CoordinatorThreads { operation } = req else {
        unreachable!()
    };

    // Defense-in-depth peer confinement alongside `worker_tier_denial` and
    // `background_confinement::coordinator_denial`.
    let peer = server_state.classify_peer(peer_pid);
    let unverified_bg =
        matches!(peer, PeerClass::Other) && peer_pid.is_none() && server_state.current_bg_coordinator_pid().is_some();
    if unverified_bg || matches!(peer, PeerClass::BackgroundCoordinator) {
        send_response(
            &sink,
            &request_id,
            FrontendEvent::WorkerTierDenied {
                denial: WorkerTierDenial {
                    verb: "CoordinatorThreads".to_owned(),
                    reason: WorkerTierDenialReason::HumanOnly,
                    message: "This action requires the human or interactive coordinator; the background coordinator cannot access coordinator threads.".to_owned(),
                    use_instead: None,
                },
            },
        );
        return;
    }
    if peer.is_agent() {
        let denial = if peer.is_progression() {
            WorkerTierDenial::progression(
                "CoordinatorThreads",
                WorkerTierDenialReason::ProgressionScope,
                "progression sessions are limited to reads and enabled proposal kinds.",
                None,
            )
        } else {
            WorkerTierDenial::closed("CoordinatorThreads", WorkerTierDenialReason::CoordinatorOnly)
        };
        send_response(&sink, &request_id, FrontendEvent::WorkerTierDenied { denial });
        return;
    }

    let threads_enabled = coordinator_threads::enabled(&server_state);
    if !threads_enabled {
        match &operation {
            CoordinatorThreadsOperation::List { .. } => {
                send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::CoordinatorThreadsResult {
                        outcome: CoordinatorThreadsOutcome::List {
                            threads: Vec::new(),
                            threads_enabled: false,
                        },
                    },
                );
                return;
            }
            CoordinatorThreadsOperation::Show { .. } => {
                // Durable history reads remain available when the switch is off;
                // proceed below and report `threads_enabled: false`.
            }
            CoordinatorThreadsOperation::Tag { .. }
            | CoordinatorThreadsOperation::Untag { .. }
            | CoordinatorThreadsOperation::Rename { .. }
            | CoordinatorThreadsOperation::Close { .. }
            | CoordinatorThreadsOperation::Reopen { .. } => {
                send_work_error(&sink, &request_id, "coordinator threads are disabled");
                return;
            }
        }
    }

    let selected_product = server_state
        .selected_product_state()
        .await
        .product_id()
        .map(str::to_owned);
    let live_turn = match &operation {
        CoordinatorThreadsOperation::Tag { turn: Some(t), .. }
        | CoordinatorThreadsOperation::Untag { turn: Some(t), .. }
            if t.trim().eq_ignore_ascii_case("current") =>
        {
            resolve_live_turn(&server_state).await
        }
        _ => LiveTurn::Unavailable,
    };

    let redactor = server_state.conversation_redactor();
    let db = work_db.clone();
    let is_mutation = !matches!(
        operation,
        CoordinatorThreadsOperation::List { .. } | CoordinatorThreadsOperation::Show { .. }
    );
    let now_ms = coordinator_threads::now_ms();
    let result = tokio::task::spawn_blocking(move || {
        let original = match &operation {
            CoordinatorThreadsOperation::Tag {
                thread_id: Some(id), ..
            } => Some(db.resolve_coordinator_thread(id)?.id),
            _ => None,
        };
        let (outcome, payload) = execute_operation(
            &db,
            redactor.as_ref(),
            operation,
            selected_product.as_deref(),
            live_turn,
            threads_enabled,
            now_ms,
        )?;
        let removed = match (&outcome, original) {
            (CoordinatorThreadsOutcome::Updated { thread, .. }, Some(id)) if thread.id != id => vec![id],
            _ => Vec::new(),
        };
        Ok::<_, anyhow::Error>((outcome, payload, removed))
    })
    .await;

    match result {
        Ok(Ok((outcome, publish_payload, removed))) => {
            if is_mutation && let Some((threads, item_threads)) = publish_payload {
                coordinator_threads::publish_changes(
                    &server_state,
                    boss_coordinator_thread_reconciler::Changes {
                        threads,
                        tags: item_threads,
                        removed,
                    },
                )
                .await;
            }
            send_response(&sink, &request_id, FrontendEvent::CoordinatorThreadsResult { outcome });
        }
        Ok(Err(err)) => send_work_error(&sink, &request_id, format!("{err:#}")),
        Err(err) => send_work_error(&sink, &request_id, format!("coordinator threads task failed: {err}")),
    }
}

async fn resolve_live_turn(server_state: &ServerState) -> LiveTurn {
    let Some(service) = server_state.live_coordinator_chat_service() else {
        return LiveTurn::Unavailable;
    };
    let snapshot = match service.attribution_snapshot().await {
        Ok(snapshot) => snapshot,
        Err(err) => {
            tracing::warn!(?err, "could not read the live coordinator chat snapshot");
            return LiveTurn::Unavailable;
        }
    };
    let Some(turn) = snapshot.turns.iter().rev().find(|turn| turn.kind != TurnKind::Notice) else {
        return LiveTurn::Snapshot { item_uids: Vec::new() };
    };
    LiveTurn::Snapshot {
        item_uids: turn
            .item_ids
            .iter()
            .map(|id| format!("gen:{}:{id}", service.generation_id()))
            .collect(),
    }
}
