//! Engine-prompt handoff delivery for the native coordinator chat backend.
//!
//! Implements [`super::inbox::HandoffDelivery`] over
//! [`boss_engine_coordinator_chat::ChatService`] so reset requests, handoff
//! write authorization deliveries/redeliveries travel through the single-flight
//! engine turn queue with wire-confirmed delivery and ACP prompt-response turn
//! boundaries. Prompt-changed nudges return at durable queue acceptance; their
//! wire confirmation is audited separately without a deadline. The caller advances
//! the nudge hash at acceptance, preventing duplicate nudges on repeated attach;
//! a later send failure does not reset that baseline.
//!
//! Mapping onto the queue:
//! - [`HandoffDelivery::deliver`] / [`HandoffDelivery::deliver_locked`]:
//!   appends the prompt to the intent log, releases the lifecycle lock, and
//!   waits up to [`super::inbox::DELIVERY_TIMEOUT`] for the host's wire echo
//!   confirming `session/prompt` was sent. The deadline starts at durable
//!   acceptance (socket dispatch cannot delay it) and socket writes are
//!   bounded. On deadline expiry a still-queued entry is withdrawn
//!   (`WithdrawReason::Timeout`) so it is never delivered late; a prompt that
//!   was already written to the host cannot be recalled, so it is reported as
//!   unconfirmed rather than withdrawn. The error names the factual queue wait
//!   state (for example, that the coordinator is mid-turn).
//! - [`HandoffDelivery::deliver_accepted`]: reports acceptance once the prompt
//!   is durable in `intent.jsonl`, releases the lifecycle lock, and returns a
//!   [`PendingConfirmation`] that resolves when `session/prompt` is sent on
//!   the wire (withdrawing the queued entry if dropped before confirmation).
//! - Turn end: the ACP JSON-RPC response to that `session/prompt`.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use boss_engine_coordinator_chat::{
    ChatService, ConnectionStatus, EnginePromptTurnEnd, EnginePromptWaitReason, EngineWithdrawal, PromptOrigin,
    QueuedPrompt, StalePromptFilter, WithdrawReason,
};

pub use boss_engine_coordinator_chat::{AUTHORIZATION_MARKER_PREFIX, RESET_REQUEST_MARKER_PREFIX};
use boss_protocol::CoordinatorChatEngineMessageKind;
use serde_json::json;

use super::inbox::{DELIVERY_TIMEOUT, HandoffDelivery, PendingConfirmation, PendingTurnEnd};
use super::{CoordinatorTmuxRecord, Tmux, reset_handoff};

/// Cap on each follow-up round trip to the chat service after the delivery
/// deadline expires (queue inspection and withdrawal). Above the service's
/// socket write bound so a withdrawal queued behind one stalled write still
/// lands.
const SERVICE_ROUNDTRIP_TIMEOUT: Duration = Duration::from_secs(6);

/// How long to wait for the wire echo of a prompt that was already written to
/// the host when the deadline expired, before reporting it unconfirmed.
const DISPATCHED_ECHO_GRACE: Duration = Duration::from_secs(1);

/// Audit event name mirroring `coordinator_inbox_delivery_stage` for the chat
/// backend transport.
pub const CHAT_DELIVERY_STAGE_EVENT: &str = "coordinator_chat_delivery_stage";

/// Predicate checking whether a `[Boss handoff authorization id=<id>]` prompt
/// is still pending in this engine for `(authorization_id, spawn_token)`.
pub type AuthorizationPendingFn = dyn Fn(&str, &str) -> bool + Send + Sync;
pub type AuthorizationPendingChecker = Arc<AuthorizationPendingFn>;

/// [`HandoffDelivery`] implementation backed by a live [`ChatService`].
pub struct ChatDelivery {
    service: Option<ChatService>,
    timeout: Duration,
}

impl ChatDelivery {
    /// Construct a chat delivery transport using the production
    /// [`DELIVERY_TIMEOUT`].
    pub fn new(service: ChatService) -> Self {
        Self::with_timeout(service, DELIVERY_TIMEOUT)
    }

    /// Construct a chat delivery transport with an explicit delivery deadline
    /// (for tests).
    pub fn with_timeout(service: ChatService, timeout: Duration) -> Self {
        Self {
            service: Some(service),
            timeout,
        }
    }

    /// Construct from an optional live [`ChatService`]. When `None`, delivery
    /// fails cleanly before `service_resolved` with an actionable error.
    pub fn from_optional(service: Option<ChatService>, timeout: Duration) -> Self {
        Self { service, timeout }
    }

    fn resolve_service(&self, record: &CoordinatorTmuxRecord, stages: &Stages) -> Result<ChatService> {
        let Some(service) = self.service.as_ref() else {
            bail!("coordinator chat service is not running");
        };
        if record.chat_generation_id.as_deref() != Some(service.generation_id()) {
            bail!(
                "coordinator chat service generation ({}) does not match live record ({:?})",
                service.generation_id(),
                record.chat_generation_id
            );
        }
        if let ConnectionStatus::Stopped { reason } = service.status().borrow().clone() {
            bail!("coordinator chat service is stopped: {reason}");
        }
        stages.reached("service_resolved");
        Ok(service.clone())
    }

    async fn queue_and_await_sent(
        &self,
        record: &CoordinatorTmuxRecord,
        prompt: &str,
        guard: Option<tokio::sync::MutexGuard<'_, ()>>,
    ) -> Result<EnginePromptTurnEnd> {
        let stages = Arc::new(Stages::new(self.timeout, &record.spawn_token));
        let service = self.resolve_service(record, &stages)?;
        let mut delivery = service
            .queue_engine_prompt_tracked_as(prompt.to_owned(), engine_message_kind(prompt))
            .await
            .context("queueing engine prompt on chat backend")?;
        let intent_id = delivery.intent_id();
        stages.reached("intent_queued");
        if let Some(guard) = guard {
            drop(guard);
            stages.reached("lifecycle_lock_released");
        }
        match tokio::time::timeout(self.timeout, delivery.wait_sent()).await {
            Ok(Ok(())) => {
                stages.reached("prompt_sent");
                Ok(delivery.into_turn_end())
            }
            Ok(Err(error)) => {
                stages.reached("prompt_failed");
                Err(anyhow!("{error}"))
            }
            Err(_) => {
                // The lifecycle lock is already released, so these round trips
                // only bound the caller. Each is capped so a service stuck on a
                // blocked host write cannot extend the deadline unboundedly.
                let wait_reason = tokio::time::timeout(SERVICE_ROUNDTRIP_TIMEOUT, service.queue_wait_reason(intent_id))
                    .await
                    .ok()
                    .and_then(Result::ok);
                let withdrawal = stages
                    .await_withdrawal(service.withdraw_engine_prompt(intent_id, WithdrawReason::Timeout))
                    .await;
                match withdrawal {
                    Ok(EngineWithdrawal::Withdrawn) => {
                        stages.reached("prompt_withdrawn");
                        Err(stages.expiry_error(wait_reason.as_ref(), true))
                    }
                    Ok(EngineWithdrawal::AlreadyDispatched | EngineWithdrawal::NotPending) => {
                        // The prompt is already on the wire (or echoed): it cannot be
                        // recalled, so wait briefly for the echo instead of reporting
                        // a withdrawal that did not happen.
                        match tokio::time::timeout(DISPATCHED_ECHO_GRACE, delivery.wait_sent()).await {
                            Ok(Ok(())) => {
                                stages.reached("prompt_sent");
                                Ok(delivery.into_turn_end())
                            }
                            _ => {
                                stages.reached("prompt_dispatched_unconfirmed");
                                Err(stages.expiry_error(Some(&EnginePromptWaitReason::AwaitingHostEcho), false))
                            }
                        }
                    }
                    Err(_) => Err(stages.expiry_error(wait_reason.as_ref(), false)),
                }
            }
        }
    }

    /// Like [`HandoffDelivery::deliver_locked`], returning a `'static`
    /// [`PendingTurnEnd`] future so wrappers that construct [`ChatDelivery`]
    /// per call can forward the turn-end waiter without borrowing `self`.
    pub async fn deliver_locked_turn_end(
        &self,
        record: &CoordinatorTmuxRecord,
        prompt: &str,
        guard: tokio::sync::MutexGuard<'_, ()>,
    ) -> Result<PendingTurnEnd> {
        let turn_end = self.queue_and_await_sent(record, prompt, Some(guard)).await?;
        Ok(Box::pin(async move {
            turn_end.wait().await;
        }))
    }
}

#[async_trait::async_trait]
impl HandoffDelivery for ChatDelivery {
    async fn deliver(&self, _tmux: &Tmux, record: &CoordinatorTmuxRecord, prompt: &str) -> Result<()> {
        self.queue_and_await_sent(record, prompt, None).await.map(|_| ())
    }

    async fn deliver_locked<'a>(
        &'a self,
        _tmux: &'a Tmux,
        record: &'a CoordinatorTmuxRecord,
        prompt: &str,
        guard: tokio::sync::MutexGuard<'_, ()>,
    ) -> Result<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>> {
        self.deliver_locked_turn_end(record, prompt, guard).await
    }

    async fn deliver_accepted<'a>(
        &'a self,
        _tmux: &'a Tmux,
        record: &'a CoordinatorTmuxRecord,
        prompt: &str,
        guard: tokio::sync::MutexGuard<'_, ()>,
    ) -> Result<PendingConfirmation> {
        let stages = Arc::new(Stages::new(self.timeout, &record.spawn_token));
        let service = self.resolve_service(record, &stages)?;
        let mut delivery = service
            .queue_engine_prompt_tracked_as(prompt.to_owned(), engine_message_kind(prompt))
            .await
            .context("queueing engine prompt on chat backend")?;
        let intent_id = delivery.intent_id();
        stages.reached("intent_queued");
        drop(guard);
        stages.reached("lifecycle_lock_released");
        let mut withdraw_on_drop = WithdrawOnDrop::new(service, intent_id, stages.clone());
        Ok(Box::pin(async move {
            match delivery.wait_sent().await {
                Ok(()) => {
                    withdraw_on_drop.disarm();
                    stages.reached("prompt_sent");
                    let turn_end = delivery.into_turn_end();
                    Ok(Box::pin(async move {
                        turn_end.wait().await;
                    }) as PendingTurnEnd)
                }
                Err(error) => {
                    withdraw_on_drop.disarm();
                    stages.reached("prompt_failed");
                    Err(anyhow!("{error}"))
                }
            }
        }))
    }
}

/// Withdraws an unconfirmed queued prompt if the caller drops the
/// [`PendingConfirmation`] future (for example when
/// `AUTHORIZATION_CONFIRMATION_TIMEOUT` elapses).
struct WithdrawOnDrop {
    service: ChatService,
    intent_id: u64,
    stages: Arc<Stages>,
    armed: bool,
}

impl WithdrawOnDrop {
    fn new(service: ChatService, intent_id: u64, stages: Arc<Stages>) -> Self {
        Self {
            service,
            intent_id,
            stages,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for WithdrawOnDrop {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let service = self.service.clone();
        let intent_id = self.intent_id;
        let stages = self.stages.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if matches!(
                    tokio::time::timeout(
                        SERVICE_ROUNDTRIP_TIMEOUT,
                        service.withdraw_engine_prompt(intent_id, WithdrawReason::Timeout)
                    )
                    .await,
                    Ok(Ok(EngineWithdrawal::Withdrawn))
                ) {
                    stages.reached("prompt_withdrawn");
                }
            });
        }
    }
}

/// Records each chat delivery stage to the engine audit log so stalls and
/// mid-turn waits are as observable as inbox delivery stages.
struct Stages {
    started: std::time::Instant,
    timeout: Duration,
    spawn_token: String,
}

impl Stages {
    fn new(timeout: Duration, spawn_token: &str) -> Self {
        Self {
            started: std::time::Instant::now(),
            timeout,
            spawn_token: spawn_token.to_owned(),
        }
    }

    async fn await_withdrawal(
        &self,
        withdrawal: impl std::future::Future<Output = Result<EngineWithdrawal, boss_engine_coordinator_chat::ChatError>>,
    ) -> Result<EngineWithdrawal> {
        let reason = match tokio::time::timeout(SERVICE_ROUNDTRIP_TIMEOUT, withdrawal).await {
            Ok(Ok(result)) => return Ok(result),
            Ok(Err(error)) => boss_engine_live_status_redact::redact_text(&format!("withdrawal failed: {error}")),
            Err(_) => format!(
                "withdrawal timed out after {} ms",
                SERVICE_ROUNDTRIP_TIMEOUT.as_millis()
            ),
        };
        self.reached_with_reason("prompt_withdraw_failed", Some(&reason));
        Err(anyhow!(reason))
    }

    fn reached(&self, stage: &'static str) {
        self.reached_with_reason(stage, None);
    }

    fn reached_with_reason(&self, stage: &'static str, reason: Option<&str>) {
        crate::audit::record_event(
            CHAT_DELIVERY_STAGE_EVENT,
            &json!({
                "stage": stage,
                "reason": reason,
                "spawn_token": self.spawn_token,
                "elapsed_ms": self.started.elapsed().as_millis(),
                "ts_epoch_ms": boss_engine_utils::epoch_time::now_epoch_ms(),
            }),
        );
        tracing::info!(
            stage,
            reason,
            elapsed_ms = self.started.elapsed().as_millis(),
            "coordinator chat delivery"
        );
    }

    fn expiry_error(&self, wait_reason: Option<&EnginePromptWaitReason>, withdrawn: bool) -> anyhow::Error {
        let secs = self.timeout.as_secs();
        let withdrawn_note = if withdrawn {
            " (the request was withdrawn from the queue)"
        } else {
            ""
        };
        let detail = match wait_reason {
            Some(EnginePromptWaitReason::CoordinatorMidTurn) => {
                format!("after the request was queued: the coordinator is mid-turn{withdrawn_note}")
            }
            Some(EnginePromptWaitReason::AwaitingHostEcho) => {
                "after the request was written to the agent host: the agent host did not confirm it before the deadline, and it may still run"
                    .to_owned()
            }
            Some(EnginePromptWaitReason::HostNotLive { status }) => {
                format!(
                    "after the request was queued: the agent host connection is not live ({status}){withdrawn_note}"
                )
            }
            Some(EnginePromptWaitReason::SessionNotReady) => {
                format!("after the request was queued: the ACP session is not ready{withdrawn_note}")
            }
            Some(EnginePromptWaitReason::SessionFailed { reason }) => {
                format!("after the request was queued: the chat session failed ({reason})")
            }
            Some(EnginePromptWaitReason::QueuedBehindEnginePrompt) => {
                format!("after the request was queued behind an earlier engine prompt{withdrawn_note}")
            }
            Some(EnginePromptWaitReason::NotWaiting) | None => {
                format!("after the request was queued{withdrawn_note}")
            }
        };
        anyhow!("coordinator prompt delivery deadline ({secs}s) expired {detail}")
    }
}

/// Kind of control message the engine is about to queue for the coordinator.
///
/// `prompt` is text the engine itself composed in a handoff or reset delivery
/// path, so its prefix reflects what the engine is sending. The result is
/// recorded on the queued message so the app never has to inspect text: a
/// session-authored message that merely imitates a marker never reaches this
/// path and carries no kind.
fn engine_message_kind(prompt: &str) -> Option<CoordinatorChatEngineMessageKind> {
    if extract_reset_request_id(prompt).is_some() {
        Some(CoordinatorChatEngineMessageKind::ResetRequest)
    } else if extract_authorization_id(prompt).is_some() {
        Some(CoordinatorChatEngineMessageKind::HandoffAuthorization)
    } else {
        None
    }
}

/// Extract `<id>` from a `[Boss reset request id=<id>]` engine prompt.
pub fn extract_reset_request_id(prompt: &str) -> Option<&str> {
    prompt
        .strip_prefix(RESET_REQUEST_MARKER_PREFIX)
        .and_then(|rest| rest.split(']').next())
        .filter(|id| !id.is_empty())
}

/// Extract `<id>` from a `[Boss handoff authorization id=<id>]` engine prompt.
pub fn extract_authorization_id(prompt: &str) -> Option<&str> {
    prompt
        .strip_prefix(AUTHORIZATION_MARKER_PREFIX)
        .and_then(|rest| rest.split(']').next())
        .filter(|id| !id.is_empty())
}

/// True when `prompt` is a queued engine prompt carrying a reset or
/// authorization id that this engine no longer holds for `spawn_token` (for
/// example after an engine restart). Non-id engine prompts (session-start
/// brief, prompt-changed nudge) and operator prompts are never stale.
pub fn is_stale_engine_prompt(
    prompt: &QueuedPrompt,
    spawn_token: &str,
    is_authorization_pending: Option<&AuthorizationPendingFn>,
) -> bool {
    if prompt.origin != PromptOrigin::Engine {
        return false;
    }
    if let Some(reset_id) = extract_reset_request_id(prompt.text()) {
        return !reset_handoff::is_request_pending_for(reset_id, spawn_token);
    }
    if let Some(auth_id) = extract_authorization_id(prompt.text()) {
        return !is_authorization_pending.is_some_and(|check| check(auth_id, spawn_token));
    }
    false
}

/// Build the [`StalePromptFilter`] installed on a generation's [`ChatService`]
/// so stale reset/authorization prompts in `intent.jsonl` are withdrawn with
/// [`WithdrawReason::StaleOnRestart`] when catch-up finishes after a restart.
pub fn stale_prompt_filter(
    spawn_token: String,
    is_authorization_pending: Option<AuthorizationPendingChecker>,
) -> StalePromptFilter {
    StalePromptFilter::new(move |prompt| {
        is_stale_engine_prompt(prompt, &spawn_token, is_authorization_pending.as_deref())
    })
}

/// Queue an adopted session's prompt-changed nudge on the chat backend and
/// return once the intent is durable. The nudge is idempotent guidance, not a
/// request with a deadline: it is dispatched at the next turn boundary and is
/// never withdrawn on a timeout. Wire confirmation is only audited, from a task
/// detached from the caller (and so from the lifecycle lock).
pub(super) async fn deliver_prompt_change_nudge(
    service: Option<&ChatService>,
    record: &CoordinatorTmuxRecord,
    message: &str,
) -> Result<()> {
    let delivery = ChatDelivery::from_optional(service.cloned(), DELIVERY_TIMEOUT);
    let stages = Arc::new(Stages::new(delivery.timeout, &record.spawn_token));
    let service = delivery.resolve_service(record, &stages)?;
    let mut tracked = service
        .queue_engine_prompt_tracked(message.to_owned())
        .await
        .context("queueing prompt-change nudge on chat backend")?;
    stages.reached("intent_queued");
    tokio::spawn(async move {
        match tracked.wait_sent().await {
            Ok(()) => stages.reached("prompt_sent"),
            Err(_) => stages.reached("prompt_failed"),
        }
    });
    Ok(())
}

#[cfg(test)]
#[path = "chat_delivery_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "chat_withdrawal_tests.rs"]
mod withdrawal_tests;
