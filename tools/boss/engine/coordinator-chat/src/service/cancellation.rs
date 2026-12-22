//! Turn-scoped cancellation and content-free lifecycle observations.

use boss_acp_client::schema::RequestId;
use boss_agent_host::journal::{Direction, WireRecord};
use boss_protocol::CoordinatorChatItemKind;
use serde_json::Value;

use crate::{ConversationReducer, CredentialRedactor};

#[derive(Clone, Copy, Debug)]
pub(super) enum Initiator {
    ClientStop,
    EnginePrompt,
}

impl Initiator {
    fn label(self) -> &'static str {
        match self {
            Self::ClientStop => "client_stop",
            Self::EnginePrompt => "engine_prompt",
        }
    }
}

/// Keep the request and native turn separate: a prompt may span native turns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Target {
    session_id: Option<String>,
    request_id: Option<RequestId>,
    native_turn_id: Option<String>,
    agent_turns: Vec<String>,
    boundary_seq: Option<u64>,
}

impl Target {
    pub(super) fn capture(reducer: &ConversationReducer) -> Self {
        let queue = reducer.queue();
        Self {
            session_id: reducer.state().session_id.clone(),
            request_id: queue
                .in_flight()
                .or_else(|| queue.dispatched_awaiting_wire().first())
                .map(|prompt| prompt.request_id.clone())
                .or_else(|| queue.unbound_prompt_ids().first().cloned()),
            native_turn_id: reducer.native_turn_id().map(str::to_owned),
            agent_turns: queue.open_agent_turns().to_vec(),
            boundary_seq: reducer
                .items()
                .iter()
                .rev()
                .find(|item| matches!(item.kind, CoordinatorChatItemKind::TurnBoundary(_)))
                .map(|item| item.seq),
        }
    }

    fn still_active(&self, reducer: &ConversationReducer) -> bool {
        if !reducer.queue().has_active_turn() {
            return false;
        }
        let current = Self::capture(reducer);
        self.session_id == current.session_id
            && self.request_id == current.request_id
            && self.agent_turns == current.agent_turns
            && self.boundary_seq == current.boundary_seq
            && (self.native_turn_id.is_none() || self.native_turn_id == current.native_turn_id)
            // Unidentified work cannot authorize replay of a destructive action.
            && (self.request_id.is_some() || self.native_turn_id.is_some() || !self.agent_turns.is_empty())
    }

    pub(super) fn log(
        &self,
        generation: &str,
        redactor: &CredentialRedactor,
        seq: u64,
        event: &'static str,
        initiator: Option<Initiator>,
    ) {
        tracing::info!(
            generation,
            session_id = ?self.session_id.as_deref().map(|id| safe_id(id, redactor)),
            prompt_request_id = ?self.request_id.as_ref().map(|id| safe_id(&id.to_string(), redactor)),
            native_turn_id = ?self.native_turn_id.as_deref().map(|id| safe_id(id, redactor)),
            wire_seq = seq,
            event,
            initiator = initiator.map(Initiator::label).unwrap_or("not_attributed"),
            "coordinator_turn_lifecycle"
        );
    }
}

#[derive(Clone, Debug)]
pub(super) struct PendingCancel {
    pub(super) target: Target,
    pub(super) initiator: Initiator,
    pub(super) requested_after_seq: u64,
    wire_observed: bool,
}

impl PendingCancel {
    pub(super) fn new(reducer: &ConversationReducer, initiator: Initiator) -> Self {
        Self {
            target: Target::capture(reducer),
            initiator,
            requested_after_seq: reducer.last_wire_seq(),
            wire_observed: false,
        }
    }

    pub(super) fn observe(&mut self, record: &WireRecord) {
        if record.seq <= self.requested_after_seq || record.dir != Direction::ToAgent {
            return;
        }
        if let Ok(value) = serde_json::from_str::<Value>(&record.line)
            && value["method"] == "session/cancel"
            && value["params"]["sessionId"].as_str() == self.target.session_id.as_deref()
        {
            self.wire_observed = true;
        }
    }

    pub(super) fn may_retry(&self, reducer: &ConversationReducer) -> bool {
        !self.wire_observed && self.target.still_active(reducer)
    }
}

// Protocol identities only. Redact credentials and refuse arbitrary content.
fn safe_id(id: &str, redactor: &CredentialRedactor) -> String {
    let id = redactor.redact_str(id);
    if id.len() > 128 || !id.chars().all(|c| c.is_ascii_alphanumeric() || "-_.:".contains(c)) {
        return "redacted".to_owned();
    }
    id
}

/// Observe before reducing, while the original request and cancel state exist.
/// Unknown or stale replies remain observations; they do not finish a turn.
pub(super) fn observe_terminal(
    reducer: &ConversationReducer,
    record: &WireRecord,
    generation: &str,
    redactor: &CredentialRedactor,
    replay: bool,
) {
    if record.dir == Direction::ToAgent
        && let Ok(value) = serde_json::from_str::<Value>(&record.line)
        && value["method"] == "session/cancel"
    {
        Target::capture(reducer).log(generation, redactor, record.seq, "cancel_wire_observed", None);
    }
    let Some(observation) = terminal_observation(reducer, record) else {
        return;
    };
    Target::capture(reducer).log(generation, redactor, record.seq, observation.event, None);
    tracing::info!(
        generation, wire_seq = record.seq, replay,
        event = observation.event,
        response_request_id = ?observation.request_id.as_deref().map(|id| safe_id(id, redactor)),
        reported_turn_id = ?observation.turn_id.as_deref().map(|id| safe_id(id, redactor)),
        matched_prompt = observation.matched_prompt,
        wire_cancel_observed = reducer.state().cancel_requested,
        terminal_kind = observation.kind,
        error_code = observation.error_code,
        adapter_client_cancel = observation.signals.client_cancel,
        adapter_request_aborted = observation.signals.request_aborted,
        adapter_session_closing = observation.signals.session_closing,
        "coordinator_turn_terminal"
    );
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct TerminalObservation {
    event: &'static str,
    request_id: Option<String>,
    turn_id: Option<String>,
    matched_prompt: bool,
    kind: &'static str,
    error_code: Option<i64>,
    #[builder(default)]
    signals: AdapterSignals,
}

#[derive(Default)]
struct AdapterSignals {
    client_cancel: Option<bool>,
    request_aborted: Option<bool>,
    session_closing: Option<bool>,
}

fn terminal_observation(reducer: &ConversationReducer, record: &WireRecord) -> Option<TerminalObservation> {
    if record.dir != Direction::FromAgent || record.invalid.is_some() {
        return None;
    }
    let value: Value = serde_json::from_str(&record.line).ok()?;
    let id = value
        .get("id")
        .and_then(|id| serde_json::from_value::<RequestId>(id.clone()).ok());
    if let Some(id) = id {
        let matched_prompt = reducer.queue().in_flight().is_some_and(|p| p.request_id == id)
            || reducer.queue().unbound_prompt_ids().contains(&id);
        let reason = value.pointer("/result/stopReason").and_then(Value::as_str);
        let error_code = value.pointer("/error/code").and_then(Value::as_i64);
        if reason.is_none() && !(matched_prompt && error_code.is_some()) {
            return None;
        }
        return Some(
            TerminalObservation::builder()
                .event("prompt_response")
                .request_id(id.to_string())
                .maybe_turn_id(
                    value
                        .pointer("/result/_meta/bossCancellation/turnId")
                        .and_then(Value::as_str),
                )
                .matched_prompt(matched_prompt)
                .kind(terminal_kind(reason.unwrap_or("error")))
                .signals(AdapterSignals {
                    client_cancel: value
                        .pointer("/result/_meta/bossCancellation/clientCancelRequested")
                        .and_then(Value::as_bool),
                    request_aborted: value
                        .pointer("/result/_meta/bossCancellation/requestAborted")
                        .and_then(Value::as_bool),
                    session_closing: value
                        .pointer("/result/_meta/bossCancellation/sessionClosing")
                        .and_then(Value::as_bool),
                })
                .maybe_error_code(error_code)
                .build(),
        );
    }
    if value["method"] != "session/update"
        || value["params"]["sessionId"].as_str() != reducer.state().session_id.as_deref()
    {
        return None;
    }
    let codex = value.pointer("/params/update/_meta/codex")?;
    Some(
        TerminalObservation::builder()
            .event("native_turn_completed")
            .turn_id(codex["completedTurnId"].as_str()?.to_owned())
            .matched_prompt(reducer.native_turn_id() == codex["completedTurnId"].as_str())
            .kind(terminal_kind(
                codex["completedTurnStatus"].as_str().unwrap_or("unknown"),
            ))
            .build(),
    )
}

fn terminal_kind(reason: &str) -> &'static str {
    match reason {
        "cancelled" => "cancelled",
        "end_turn" | "completed" => "completed",
        "interrupted" => "interrupted",
        "error" | "failed" => "failed",
        "max_tokens" => "max_tokens",
        "max_turn_requests" => "max_turn_requests",
        "refusal" => "refusal",
        _ => "unknown",
    }
}

#[cfg(test)]
mod log_tests;
#[cfg(test)]
mod tests;
