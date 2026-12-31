//! Per-session working notes, and the phone (`device:<id>`) lifecycle steps
//! that keep them from being lost: the wait before a recreate and the handover
//! to `main` on revocation.

use crate::app::coordinator_chat::CoordinatorInstanceError;
use crate::app::*;
use std::path::Path;

use boss_engine_coordinator_chat::CredentialRedactor;
use boss_engine_runtime::coordinator_handoff::handoff_view;
use boss_engine_runtime::coordinator_tmux::reset_handoff::{HandoffRequest, HandoffWaitOutcome, request_and_wait};
use boss_protocol::CoordinatorHandoffMutationResult;

/// `boss handoff notes write` from an authenticated coordinator session.
#[derive(bon::Builder)]
pub(in crate::app) struct NotesWrite<'a> {
    pub server_state: &'a Arc<ServerState>,
    pub sink: &'a SessionSink,
    pub request_id: &'a str,
    pub peer_pid: Option<i32>,
    pub instance_id: &'a str,
    pub writer: &'a str,
    pub now: i64,
}

impl NotesWrite<'_> {
    /// `None` is the explicit "nothing to carry forward" confirmation.
    pub(in crate::app) fn run(self, body: Option<String>) {
        if let Some(body) = body.as_deref()
            && let Err(error) = boss_work_db::validate_working_notes_body(body)
        {
            return send_work_error(self.sink, self.request_id, format!("{error:#}"));
        }
        let body = body.unwrap_or_default();
        match self
            .server_state
            .work_db
            .set_coordinator_reset_notes(&body, self.writer, self.instance_id, self.now)
        {
            Ok((note, reconcile, _mirror)) => {
                crate::app::coordinator_handoff::record_reconcile_audit(self.instance_id, &reconcile);
                self.server_state.coordinator.handoff_written.notify_waiters();
                boss_engine_runtime::audit::record_event(
                    "coordinator_working_notes_written",
                    &serde_json::json!({
                        "bytes": note.body.len(),
                        "pid": self.peer_pid,
                        "writer_instance_id": self.instance_id,
                        "write_id": note.write_id,
                    }),
                );
                purge_stale_device_notes(self.server_state, self.now);
                send_response(
                    self.sink,
                    self.request_id,
                    FrontendEvent::CoordinatorHandoffSet {
                        handoff: handoff_view(&note, Some(self.writer), self.now),
                        mutation_result: Some(CoordinatorHandoffMutationResult::NotesWritten {
                            instance_id: self.instance_id.to_owned(),
                            bytes: note.body.len(),
                        }),
                    },
                );
            }
            Err(error) => send_work_error(
                self.sink,
                self.request_id,
                format!("could not save working notes: {error:#}"),
            ),
        }
    }
}

/// Opportunistically drop notes of paired phones that have been inactive for
/// the retention period. Phones with a live session are never touched.
pub(in crate::app) fn purge_stale_device_notes(server_state: &ServerState, now_epoch_secs: i64) {
    let live: Vec<String> = {
        let registry = server_state.coordinator.chat.lock().expect("coordinator_chat lock");
        registry
            .instance_ids()
            .into_iter()
            .filter(|id| {
                registry
                    .slot(id)
                    .is_some_and(|slot| slot.live_service.is_some() || slot.pane_pid.is_some())
            })
            .collect()
    };
    if let Err(error) = server_state
        .work_db
        .purge_stale_device_working_notes(&live, now_epoch_secs)
    {
        tracing::warn!(error = %format!("{error:#}"), "could not purge stale device working notes");
    }
}

/// A phone coordinator that is ready to be replaced.
pub(in crate::app) struct DeviceRecreate<'a> {
    /// The instance lifecycle lock, re-acquired after the notes wait.
    pub guard: tokio::sync::MutexGuard<'a, ()>,
    /// The retiring session saved no fresh notes.
    pub without_handoff: bool,
    /// The frozen retiring chat service; unfreeze it if recreation fails.
    pub frozen: Option<boss_engine_coordinator_chat::ChatService>,
}

/// Give the retiring phone session a bounded chance to save its notes, then
/// freeze it and persist a recovery brief for its replacement when the notes
/// are missing or work was interrupted. Never refuses the recreate over a
/// failed handoff: the recreate has already been requested.
///
/// Must be called without the instance lock held.
pub(in crate::app) async fn prepare_device_recreate<'a>(
    server_state: &Arc<ServerState>,
    lock: &'a tokio::sync::Mutex<()>,
    tmux: &boss_tmux::Tmux,
    working_directory: &Path,
    instance_id: &str,
    record: &boss_work_db::CoordinatorTmuxRecord,
    expected_generation_id: &str,
) -> anyhow::Result<DeviceRecreate<'a>> {
    let delivery = crate::app::coordinator_handoff::ServerHandoffDelivery::for_instance(
        server_state.clone(),
        instance_id.to_owned(),
    );
    let outcome = request_and_wait(
        HandoffRequest::builder()
            .work_db(server_state.work_db.as_ref())
            .tmux(tmux)
            .lifecycle_lock(lock)
            .written(&server_state.coordinator.handoff_written)
            .expected_token(&record.spawn_token)
            .force(false)
            .timeout(server_state.coordinator.handoff_timeout)
            .delivery(&delivery)
            .reason(boss_protocol::CoordinatorRecreateReason::OperatorReset)
            .require_fresh(true)
            .idle_reap(false)
            .instance_id(instance_id)
            .codex_inline_handoff_write(
                server_state
                    .feature_flags
                    .is_enabled(boss_feature_flags::CODEX_COORDINATOR_INLINE_HANDOFF_WRITE_FLAG),
            )
            .structured_handoff_enabled(true)
            .build(),
    )
    .await;
    let written = match outcome {
        Ok(outcome) => matches!(
            outcome,
            HandoffWaitOutcome::Written | HandoffWaitOutcome::TurnStillActive
        ),
        Err(error) => {
            tracing::warn!(instance_id, error = %format!("{error:#}"), "phone coordinator notes request failed");
            false
        }
    };

    let guard = lock.lock().await;
    let service = server_state.live_coordinator_chat_service_for_instance(instance_id);
    let current_generation = service
        .as_ref()
        .map(|service| service.generation_id().to_owned())
        .unwrap_or_default();
    if current_generation != expected_generation_id {
        return Err(CoordinatorInstanceError::StaleGeneration {
            expected: expected_generation_id.to_owned(),
            current: current_generation,
        }
        .into());
    }

    let mut frozen = None;
    let mut prep = None;
    if let Some(service) = service {
        match service.prepare_for_replacement().await {
            Ok(prepared) => {
                prep = Some(prepared);
                frozen = Some(service);
            }
            Err(boss_engine_coordinator_chat::ChatError::NotRunning(_)) => {}
            Err(error) => anyhow::bail!("preparing retiring phone coordinator chat session: {error}"),
        }
    }
    let needs_brief = prep
        .as_ref()
        .is_some_and(|prep| !written || prep.interrupted_turn || !prep.interrupted_agents.is_empty())
        && server_state
            .feature_flags
            .is_enabled(boss_feature_flags::COORDINATOR_REPLACEMENT_RECOVERY_FLAG);
    if needs_brief {
        let built = crate::app::sessions::persist_switch_recovery_brief(
            server_state,
            crate::app::sessions::SwitchRecoveryRequest::builder()
                .instance_id(instance_id)
                .working_directory(working_directory)
                .previous_spawn_token(&record.spawn_token)
                .source_driver(record.driver)
                .target_driver(server_state.snapshot_coordinator_target(false).driver)
                .forced_without_handoff(false)
                .maybe_prep(prep.as_ref())
                .build(),
        )
        .await;
        if let Err(error) = built {
            tracing::warn!(
                instance_id,
                error = %format!("{error:#}"),
                "recreating phone coordinator without a recovery brief"
            );
            boss_engine_runtime::coordinator_handoff::clear_switch_recovery(working_directory);
        }
    } else {
        boss_engine_runtime::coordinator_handoff::clear_switch_recovery(working_directory);
    }
    Ok(DeviceRecreate {
        guard,
        without_handoff: !written,
        frozen,
    })
}

/// What a phone session was still doing when its pairing was revoked, for the
/// notes handed to `main`. Freezes the service, which the caller tears down.
pub(in crate::app) async fn interrupted_work_summary(server_state: &ServerState, instance_id: &str) -> Option<String> {
    let service = server_state.live_coordinator_chat_service_for_instance(instance_id)?;
    let prep = service.prepare_for_replacement().await.ok()?;
    let redactor = match server_state
        .work_db
        .coordinator_handoff_authorization_for_instance(instance_id)
    {
        Ok(Some(secret)) => CredentialRedactor::new(secret),
        Ok(None) => CredentialRedactor::none(),
        // Fail closed: without the secret the labels cannot be redacted.
        Err(_) => return None,
    };
    let mut lines = Vec::new();
    if prep.interrupted_turn {
        lines.push("A turn was still in progress when the phone was unpaired.".to_owned());
    }
    lines.extend(
        prep.interrupted_agents
            .iter()
            .map(|agent| format!("Interrupted subagent: {}", redactor.redact_str(&agent.label))),
    );
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// Keep a revoked phone's notes for `main` (structured handoff on) or delete
/// them immediately (off).
pub(in crate::app) fn hand_over_revoked_notes(
    server_state: &ServerState,
    instance_id: &str,
    interrupted: Option<&str>,
) {
    let structured = server_state
        .feature_flags
        .is_enabled(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG);
    match server_state.work_db.hand_over_revoked_device_notes(
        instance_id,
        interrupted,
        structured,
        boss_engine_utils::epoch_time::now_epoch_secs(),
    ) {
        Ok(outcome) => tracing::info!(instance_id, ?outcome, "handled revoked phone working notes"),
        Err(error) => tracing::warn!(
            instance_id,
            error = %format!("{error:#}"),
            "could not hand over revoked phone working notes"
        ),
    }
}
