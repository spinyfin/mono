//! Codex lifecycle extensions; standard ACP messages, images and permission
//! requests continue through the shared reducer.
use std::collections::BTreeMap;

use super::*;
use crate::queue::PromptOrigin;
use boss_protocol::CoordinatorChatAgentStatus;

const AUTONOMOUS_TURN: &str = "codex-root-thread";
const WAKE_ID_PREFIX: &str = "codex-child-wake:";

pub fn is_codex_agent(name: Option<&str>) -> bool {
    matches!(name, Some("@agentclientprotocol/codex-acp" | "codex-acp"))
}

/// Only coarse auth facts cross into chat state; account/plan fields do not.
pub fn codex_auth_state(params: &Value) -> Option<&'static str> {
    match params.pointer("/authStatus/kind").and_then(Value::as_str) {
        Some("none") => Some("unauthenticated"),
        Some("account" | "api_key" | "gateway" | "external") => Some("authenticated"),
        _ => None,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CodexState {
    #[serde(default)]
    pending_wakes: BTreeMap<u64, String>,
    #[serde(default)]
    wake_queued_through: u64,
}

impl ConversationReducer {
    pub(crate) fn is_codex(&self) -> bool {
        is_codex_agent(self.state.agent_name.as_deref())
    }

    /// Durable intent ids acknowledge completion events, including when replay
    /// reads intents before their wire events or resumes from a snapshot.
    pub(super) fn acknowledge_codex_wake(&mut self, origin: PromptOrigin, id: Option<&str>) {
        if origin != PromptOrigin::EngineControl {
            return;
        }
        if let Some(seq) = id
            .and_then(|id| id.strip_prefix(WAKE_ID_PREFIX))
            .and_then(|seq| seq.parse::<u64>().ok())
        {
            self.wire.codex.wake_queued_through = self.wire.codex.wake_queued_through.max(seq);
            self.wire.codex.pending_wakes.retain(|pending, _| *pending > seq);
        }
    }

    pub(crate) fn pending_codex_wakes(&self) -> Vec<(String, String)> {
        self.wire.codex.pending_wakes.iter().map(|(seq, child)| (
            format!("{WAKE_ID_PREFIX}{seq}"),
            format!("A background coordinator child ({child}) finished. Read its result, continue any pending coordination, and report useful results to the owner. Do not wait synchronously for other children."),
        )).collect()
    }

    pub(super) fn handle_codex_update(&mut self, record: &WireRecord, params: &Value, delta: &mut ReduceDelta) -> bool {
        if !self.is_codex() || params["sessionId"].as_str() != self.state.session_id.as_deref() {
            return false;
        }
        let update = &params["update"];
        self.observe_codex_turn(update);
        if update["sessionUpdate"] == "subagent_state_update"
            && matches!(update["state"].as_str(), Some("completed" | "failed"))
            && let Some(id) = update["subagentSessionId"].as_str()
            && let Some(idx) = self.agent_index(id)
            && let CoordinatorChatItemKind::Agent(agent) = &self.items.items[idx].kind
            && !matches!(
                agent.status,
                CoordinatorChatAgentStatus::Completed
                    | CoordinatorChatAgentStatus::Failed
                    | CoordinatorChatAgentStatus::Stopped
            )
            && record.seq > self.wire.codex.wake_queued_through
        {
            self.wire
                .codex
                .pending_wakes
                .insert(record.seq, self.redactor.redact_str(id));
        }
        let Some(status) = update.pointer("/_meta/codex/threadStatus/type").and_then(Value::as_str) else {
            return false;
        };
        match status {
            "active" if !self.has_active_turn() => {
                self.queue_state.queue.on_agent_turn_started(AUTONOMOUS_TURN);
                self.wire.turns.current_turn_origin = Some(CoordinatorChatTurnOrigin::TaskNotification);
                self.wire.turns.current_turn_origin_from_intent = false;
                self.recompute_phase();
            }
            "idle" => {
                // A thread-idle notification is advisory while a prompt is in
                // flight: its response remains the authoritative turn boundary.
                if self.queue_state.queue.on_agent_turn_finished(AUTONOMOUS_TURN) {
                    self.flush_streams(record.seq, delta);
                    self.state.cancel_requested = false;
                    let origin = self.wire.turns.current_turn_origin.take();
                    self.push_turn_boundary(record, true, origin, Some("end_turn".to_owned()), None, delta);
                }
                self.recompute_phase();
            }
            "systemError" => {
                let reason = "Codex thread reported a system error".to_owned();
                self.flush_streams(record.seq, delta);
                self.push_notice(record, CoordinatorChatNoticeKind::Error, reason.clone(), delta);
                self.state.phase = CoordinatorChatConnectionPhase::Failed { reason };
            }
            _ => {}
        }
        true
    }
}

#[cfg(test)]
mod tests;
