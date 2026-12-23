//! Read-only RPC serving recent interactive coordinator conversation to the
//! unattended background coordinator (`GetCoordinatorConversation`).
//!
//! Enforces:
//! - Background-coordinator-only peer confinement (workers, progression,
//!   interactive coordinator, human CLI, and unidentified peers are denied).
//! - Kill-switch feature flag `bg_coordinator_conversation_read`.
//! - Fail-closed redaction (handoff authorization/reset markers, known session
//!   credentials, credential-shaped strings, user-marked pasted blocks, and
//!   system/hook tags) before grep filtering or truncation.
//! - Nonce-tagged "data, not instructions" framing on the returned text.

use super::*;
use boss_engine_coordinator_chat::{
    ChatError, ConversationQuery, ConversationRedactor, CredentialRedactor, DEFAULT_CONVERSATION_WINDOW_SECS,
    GenerationItems, GenerationStore, build_conversation_page, load_archived_generations_since,
};
use boss_protocol::{CoordinatorChatOperation, CoordinatorChatOutcome};

impl ServerState {
    pub(super) fn conversation_redactor(&self) -> Arc<dyn ConversationRedactor> {
        self.conversation_redactor
            .lock()
            .expect("conversation_redactor lock")
            .clone()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn set_conversation_redactor(&self, redactor: Arc<dyn ConversationRedactor>) {
        *self.conversation_redactor.lock().expect("conversation_redactor lock") = redactor;
    }
}

pub(super) async fn handle_get_coordinator_conversation(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let FrontendRequest::GetCoordinatorConversation(boss_protocol::CoordinatorConversationRequest {
        since_epoch_secs,
        limit,
        grep,
        before,
        max_bytes,
    }) = req
    else {
        unreachable!()
    };

    let peer = server_state.classify_peer(peer_pid);
    if peer_pid.is_none() || peer != PeerClass::BackgroundCoordinator {
        send_response(
            &sink,
            &request_id,
            FrontendEvent::WorkerTierDenied {
                denial: WorkerTierDenial {
                    verb: "GetCoordinatorConversation".to_owned(),
                    reason: WorkerTierDenialReason::CoordinatorOnly,
                    message:
                        "Only the engine's background coordinator may read the interactive coordinator conversation."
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
            "interactive coordinator conversation access is disabled by feature flag `bg_coordinator_conversation_read`",
        );
        return;
    }

    // Fail closed if we cannot read the current handoff credential for exact redaction.
    let known_secrets = match server_state.work_db.coordinator_handoff_authorization() {
        Ok(Some(secret)) => CredentialRedactor::new(secret),
        Ok(None) => CredentialRedactor::none(),
        Err(err) => {
            tracing::error!(
                ?err,
                "get_coordinator_conversation: failed to load session handoff authorization; failing closed"
            );
            send_work_error(
                &sink,
                &request_id,
                format!("fail-closed redaction error: could not read session authorization: {err}"),
            );
            return;
        }
    };

    let now_epoch_secs = boss_engine_utils::epoch_time::now_epoch_secs();
    let effective_since =
        since_epoch_secs.unwrap_or_else(|| now_epoch_secs.saturating_sub(DEFAULT_CONVERSATION_WINDOW_SECS));

    let live_generation = match fetch_live_generation(&server_state).await {
        Ok(live) => live,
        Err(err) => {
            send_work_error(&sink, &request_id, err);
            return;
        }
    };
    let live_gen_id = live_generation.as_ref().map(|g| g.generation_id.clone());

    let mut generations = if let Some(store_root) = server_state.coordinator_chat_store_root() {
        let store = GenerationStore::new(store_root);
        let skip = live_gen_id.clone();
        let secrets = known_secrets.clone();
        match tokio::task::spawn_blocking(move || {
            load_archived_generations_since(&store, effective_since, skip.as_deref(), &secrets)
        })
        .await
        {
            Ok(Ok(archived)) => archived,
            Ok(Err(err)) => {
                send_work_error(&sink, &request_id, err);
                return;
            }
            Err(err) => {
                send_work_error(
                    &sink,
                    &request_id,
                    format!("failed to join coordinator conversation reader task: {err}"),
                );
                return;
            }
        }
    } else {
        Vec::new()
    };

    if let Some(live) = live_generation {
        generations.push(live);
    }

    let query = ConversationQuery::builder()
        .now_epoch_secs(now_epoch_secs)
        .maybe_since_epoch_secs(since_epoch_secs)
        .maybe_limit(limit)
        .maybe_grep(grep)
        .maybe_before(before)
        .maybe_max_bytes(max_bytes)
        .build();
    let redactor = server_state.conversation_redactor();

    match build_conversation_page(&generations, &query, redactor.as_ref(), &known_secrets) {
        Ok(page) => send_response(
            &sink,
            &request_id,
            FrontendEvent::CoordinatorConversationResult { page },
        ),
        Err(err) => send_work_error(&sink, &request_id, err),
    }
}

async fn fetch_live_generation(server_state: &ServerState) -> Result<Option<GenerationItems>, String> {
    if let Some(service) = server_state.live_coordinator_chat_service() {
        return match service.fetch(0).await {
            Ok(outcome) => Ok(Some(GenerationItems {
                generation_id: service.generation_id().to_owned(),
                items: outcome.items,
            })),
            Err(ChatError::NotRunning(_)) => Ok(None),
            Err(err) => Err(format!("fetching live coordinator chat: {err}")),
        };
    }
    let Some(backend) = server_state.coordinator_chat() else {
        return Ok(None);
    };
    match backend.handle(CoordinatorChatOperation::Fetch { after_seq: 0 }).await {
        Ok(CoordinatorChatOutcome::Fetch(outcome)) => {
            let generation_id = if outcome.generation.is_empty() {
                "live".to_owned()
            } else {
                outcome.generation
            };
            Ok(Some(GenerationItems {
                generation_id,
                items: outcome.items,
            }))
        }
        Ok(CoordinatorChatOutcome::BackendNotRunning { .. }) | Err(ChatError::NotRunning(_)) => Ok(None),
        Ok(_) => Err("unexpected outcome from coordinator chat fetch".to_owned()),
        Err(err) => Err(format!("fetching coordinator chat backend: {err}")),
    }
}
