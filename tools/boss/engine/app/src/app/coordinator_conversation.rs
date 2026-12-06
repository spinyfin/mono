//! Read-only RPC handler for `FrontendRequest::GetCoordinatorConversation`
//! (`boss coordinator conversation`).
//!
//! Confined strictly to the authenticated unattended background coordinator
//! (`PeerClass::BackgroundCoordinator` with kernel `peer_pid`), gated behind
//! the `bg_coordinator_conversation_read` kill-switch feature flag, and
//! fail-closed on redaction errors.

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use boss_engine_coordinator_chat::conversation::{
    ConversationQuery, ConversationRedactor, DEFAULT_WINDOW_SECS, EngineConversationRedactor, GenerationItems,
    query_conversation,
};
use boss_engine_coordinator_chat::{
    CredentialRedactor, DEFAULT_TOOL_TEXT_LIMIT, GenerationStore, UnsentDispatchPolicy, recover_from_files,
};
use boss_engine_runtime::coordinator_tmux::chat_backend::chat_generation_store_root;
use boss_protocol::{CoordinatorChatOperation, CoordinatorChatOutcome};

use super::*;

pub(super) async fn handle_get_coordinator_conversation(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        work_db,
        server_state,
        sink,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let FrontendRequest::GetCoordinatorConversation(wire_query) = req else {
        unreachable!()
    };
    let boss_protocol::CoordinatorConversationQuery {
        since_epoch_s,
        until_epoch_s,
        before,
        limit,
        max_bytes,
        grep,
    } = wire_query;

    // Defense-in-depth confinement: only the authenticated background
    // coordinator (verified via kernel peer pid) may read interactive
    // coordinator conversation.
    let peer = server_state.classify_peer(peer_pid);
    if peer != PeerClass::BackgroundCoordinator || peer_pid.is_none() {
        send_response(
            &sink,
            &request_id,
            FrontendEvent::WorkerTierDenied {
                denial: WorkerTierDenial {
                    verb: "GetCoordinatorConversation".to_owned(),
                    reason: WorkerTierDenialReason::CoordinatorOnly,
                    message: "Only the engine's background coordinator may read interactive coordinator conversation."
                        .to_owned(),
                    use_instead: None,
                },
            },
        );
        return;
    }

    if !server_state
        .feature_flags
        .is_enabled(boss_feature_flags::BG_COORDINATOR_CONVERSATION_READ_FLAG)
    {
        send_work_error(
            &sink,
            &request_id,
            format!(
                "coordinator conversation read is disabled by feature flag `{}`",
                boss_feature_flags::BG_COORDINATOR_CONVERSATION_READ_FLAG
            ),
        );
        return;
    }

    // Fail closed if we cannot load the active handoff credential for redaction.
    let active_handoff_auth = match work_db.coordinator_handoff_authorization() {
        Ok(secret) => secret,
        Err(err) => {
            tracing::error!(%err, "failed to load handoff authorization for conversation redaction");
            send_work_error(
                &sink,
                &request_id,
                "coordinator conversation unavailable: failed to load redaction secrets".to_owned(),
            );
            return;
        }
    };

    let redactor: Arc<dyn ConversationRedactor> = {
        #[cfg(test)]
        let test_override = server_state.test_conversation_redactor();
        #[cfg(not(test))]
        let test_override: Option<Arc<dyn ConversationRedactor>> = None;

        match test_override {
            Some(override_redactor) => override_redactor,
            None => match EngineConversationRedactor::new(active_handoff_auth.clone()) {
                Ok(engine_redactor) => Arc::new(engine_redactor),
                Err(err) => {
                    tracing::error!(%err, "failed to initialize coordinator conversation redactor");
                    send_work_error(
                        &sink,
                        &request_id,
                        format!("coordinator conversation redaction unavailable: {err}"),
                    );
                    return;
                }
            },
        }
    };

    let now_epoch_s = boss_engine_utils::epoch_time::now_epoch_secs();
    let effective_until = until_epoch_s.unwrap_or(now_epoch_s);
    let effective_since = since_epoch_s.unwrap_or_else(|| effective_until.saturating_sub(DEFAULT_WINDOW_SECS));

    let mut sources: Vec<GenerationItems> = Vec::new();
    let mut live_generation: Option<String> = None;

    if let Some(backend) = server_state.coordinator_chat() {
        match backend.handle(CoordinatorChatOperation::Fetch { after_seq: 0 }).await {
            Ok(CoordinatorChatOutcome::Fetch(outcome)) => {
                live_generation = Some(outcome.generation.clone());
                sources.push(GenerationItems {
                    generation: outcome.generation,
                    items: outcome.items,
                });
            }
            Ok(CoordinatorChatOutcome::BackendNotRunning { .. }) => {}
            Ok(other) => {
                tracing::warn!(?other, "unexpected CoordinatorChat Fetch outcome");
            }
            Err(err) => {
                tracing::warn!(%err, "live coordinator chat fetch failed; falling back to generation store");
            }
        }
    }

    let store_root = resolve_store_root(&server_state);
    if let Some(root) = store_root {
        let skip_gen = live_generation.clone();
        let secrets = active_handoff_auth.clone();
        let since_time = UNIX_EPOCH + Duration::from_secs(u64::try_from(effective_since.max(0)).unwrap_or(0));
        match tokio::task::spawn_blocking(move || load_disk_generations(root, since_time, skip_gen, secrets)).await {
            Ok(Ok(disk_sources)) => sources.extend(disk_sources),
            Ok(Err(err)) => {
                tracing::warn!(%err, "failed to read archived coordinator chat generations");
            }
            Err(err) => {
                tracing::warn!(%err, "archived coordinator chat reader task failed");
            }
        }
    }

    let query = ConversationQuery::builder()
        .now_epoch_s(now_epoch_s)
        .maybe_since_epoch_s(since_epoch_s)
        .maybe_until_epoch_s(until_epoch_s)
        .maybe_before(before)
        .maybe_limit(limit)
        .maybe_max_bytes(max_bytes)
        .maybe_grep(grep)
        .build();

    match query_conversation(&sources, &query, redactor.as_ref()) {
        Ok(page) => send_response(&sink, &request_id, FrontendEvent::CoordinatorConversation { page }),
        Err(err) => send_work_error(&sink, &request_id, format!("coordinator conversation failed: {err}")),
    }
}

fn resolve_store_root(server_state: &ServerState) -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(override_root) = server_state.test_generation_store_root_override() {
        return Some(override_root);
    }
    chat_generation_store_root(&server_state.tmux_socket_path).ok()
}

fn load_disk_generations(
    root: PathBuf,
    since_time: SystemTime,
    skip_generation: Option<String>,
    active_handoff_auth: Option<String>,
) -> std::io::Result<Vec<GenerationItems>> {
    let store = GenerationStore::new(root);
    let generations = store.list_generations_since(since_time)?;
    let mut out = Vec::new();
    for generation in generations {
        if skip_generation.as_deref() == Some(generation.id()) {
            continue;
        }
        let redactor = CredentialRedactor::from_secrets(active_handoff_auth.clone());
        match recover_from_files(
            &generation.wire_path(),
            Some(&generation.intent_path()),
            Some(&generation.snapshot_path()),
            redactor,
            DEFAULT_TOOL_TEXT_LIMIT,
            UnsentDispatchPolicy::ReconcileNow,
        ) {
            Ok(recovered) => out.push(GenerationItems {
                generation: generation.id().to_owned(),
                items: recovered.reducer.items().to_vec(),
            }),
            Err(err) => {
                tracing::warn!(
                    generation = generation.id(),
                    %err,
                    "skipping unreadable coordinator chat generation during conversation query"
                );
            }
        }
    }
    Ok(out)
}
