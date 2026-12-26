//! Acknowledged Codex input does not open or finish a conversation turn.

use super::*;

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SteeringState {
    pub supported: bool,
    pub active_turn_id: Option<String>,
}

impl ConversationReducer {
    pub(crate) fn native_turn_id(&self) -> Option<&str> {
        self.wire.steering.active_turn_id.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn has_uncertain_steering(&self) -> bool {
        self.queue_state.queue.has_uncertain_steering()
    }

    pub(super) fn resolve_uncertain_steering_if_turn_ended(&mut self, record: &WireRecord, delta: &mut ReduceDelta) {
        if self.queue_state.queue.has_active_turn() {
            return;
        }
        let resolved = self.queue_state.queue.resolve_uncertain_steering();
        if !resolved.is_empty() {
            let reason =
                "Codex finished the turn without confirming delivery of a pending message. It was not resent automatically."
                    .to_owned();
            self.push_notice(record, CoordinatorChatNoticeKind::Error, reason, delta);
        }
    }

    pub(crate) fn steering_candidate(&self) -> Option<(&QueuedPrompt, &str)> {
        if !self.is_codex() || !self.wire.steering.supported || !self.wire.pending_agent_permissions.is_empty() {
            return None;
        }
        let turn_id = self.wire.steering.active_turn_id.as_deref()?;
        Some((self.queue_state.queue.peek_steerable(turn_id)?, turn_id))
    }

    pub(super) fn observe_codex_turn(&mut self, update: &Value) {
        if let Some(turn_id) = update.pointer("/_meta/codex/activeTurnId").and_then(Value::as_str) {
            self.wire.steering.active_turn_id = Some(turn_id.to_owned());
        }
        if let Some(turn_id) = update.pointer("/_meta/codex/completedTurnId").and_then(Value::as_str)
            && self.wire.steering.active_turn_id.as_deref() == Some(turn_id)
        {
            self.wire.steering.active_turn_id = None;
        }
    }

    pub(super) fn handle_steering_response(
        &mut self,
        record: &WireRecord,
        id: &RequestId,
        message: &Map<String, Value>,
        delta: &mut ReduceDelta,
    ) {
        let Some(attempt) = self.queue_state.queue.steering_attempt(id) else {
            return;
        };
        let result = message.get("result").unwrap_or(&Value::Null);
        let inserted = result["outcome"] == "injected" && result["turnId"].as_str() == Some(&attempt.turn_id);
        let unsupported = message.get("error").and_then(|error| error["code"].as_i64()) == Some(-32601);
        let rejected = matches!(
            message.get("error").and_then(|error| error["code"].as_i64()),
            Some(-32602..=-32600)
        );
        if !inserted && result["outcome"] != "promptRequired" && !unsupported && !rejected {
            // An uncertain acknowledgement can never authorize automatic replay.
            let reason =
                "Codex could not confirm message delivery. The pending message will not be resent automatically."
                    .to_owned();
            self.push_notice(record, CoordinatorChatNoticeKind::Error, reason, delta);
            self.queue_state.queue.mark_steering_uncertain(id);
            if !self.queue_state.queue.has_active_turn() {
                self.queue_state.queue.resolve_uncertain_steering();
            }
            self.recompute_phase();
            return;
        }
        if unsupported {
            self.wire.steering.supported = false;
        }
        let attempt = self
            .queue_state
            .queue
            .finish_steering(id, inserted)
            .expect("known steering attempt");
        if inserted {
            self.flush_streams(record.seq, delta);
            let prompt = attempt.prompt;
            let item_id = prompt
                .message_id
                .clone()
                .unwrap_or_else(|| format!("steer-{}", record.seq));
            let item = CoordinatorChatItem {
                id: item_id.clone(),
                seq: record.seq,
                updated_seq: record.seq,
                ts_ms: record.ts_ms,
                kind: CoordinatorChatItemKind::Message(
                    CoordinatorChatMessageItem::builder()
                        .role(prompt.origin.message_role())
                        .text(self.redactor.redact_str(prompt.text()))
                        .images(crate::images::project(prompt.images(), &self.redactor))
                        .maybe_client_message_id(prompt.client_message_id.clone())
                        .build(),
                ),
            };
            if let Some(filter) = &prompt.thread_filter {
                self.wire
                    .prompt_threads
                    .insert(item_id.clone(), filter.thread_id.clone());
            }
            self.insert_item(item);
            delta.upserted_item_ids.push(item_id);
            delta.inserted_steering_intent_id = Some(prompt.intent_id);
        } else {
            delta.rejected_steering_intent_id = Some(attempt.prompt.intent_id);
        }
        self.recompute_phase();
    }
}
