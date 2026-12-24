//! Steering reserves queued input until the adapter confirms its insertion.
//! The original prompt remains the only owner of the active turn.

use super::*;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SteeringAttempt {
    pub prompt: QueuedPrompt,
    pub request_id: RequestId,
    pub turn_id: String,
    pub wire_seq: Option<u64>,
    #[serde(default)]
    pub uncertain: bool,
}

impl TurnQueue {
    pub(crate) fn peek_steerable(&self, turn_id: &str) -> Option<&QueuedPrompt> {
        if !self.has_active_turn()
            || self.cancel_requested
            || !self.dispatched_awaiting_wire.is_empty()
            || self.has_pending_steering()
        {
            return None;
        }
        self.queued.first().filter(|prompt| {
            prompt.origin == PromptOrigin::Operator
                && !prompt.queue_only
                && !prompt.text().trim_start().starts_with('/')
                && !self.rejected_steering.contains(&(prompt.intent_id, turn_id.to_owned()))
        })
    }

    pub(crate) fn has_pending_steering(&self) -> bool {
        !self.steering.is_empty()
    }

    pub(crate) fn has_steering_attempt_for(&self, intent_id: u64) -> bool {
        self.steering
            .iter()
            .any(|attempt| attempt.prompt.intent_id == intent_id)
    }

    #[cfg(test)]
    pub(crate) fn has_uncertain_steering(&self) -> bool {
        self.steering.iter().any(|attempt| attempt.uncertain)
    }

    pub(crate) fn steering_client_ids(&self) -> impl Iterator<Item = &String> {
        self.steering
            .iter()
            .filter_map(|attempt| attempt.prompt.client_message_id.as_ref())
    }

    pub(crate) fn reserve_steering(&mut self, intent_id: u64, request_id: RequestId, turn_id: String) {
        let Some(prompt) = self.queued.iter().find(|prompt| prompt.intent_id == intent_id) else {
            return;
        };
        // Keep the queued intent until acknowledgement. Replay reads all intents
        // first, including a later normal dispatch after rejected steering.
        self.steering.push(SteeringAttempt {
            prompt: prompt.clone(),
            request_id,
            turn_id,
            wire_seq: None,
            uncertain: false,
        });
    }

    pub(crate) fn observe_steering_write(&mut self, request_id: &RequestId, seq: u64) {
        if let Some(attempt) = self
            .steering
            .iter_mut()
            .find(|attempt| request_ids_equal(&attempt.request_id, request_id))
        {
            attempt.wire_seq = Some(seq);
        }
    }

    pub(crate) fn steering_attempt(&self, request_id: &RequestId) -> Option<&SteeringAttempt> {
        self.steering
            .iter()
            .find(|attempt| request_ids_equal(&attempt.request_id, request_id))
    }

    pub(crate) fn mark_steering_uncertain(&mut self, request_id: &RequestId) -> Option<&SteeringAttempt> {
        let attempt = self
            .steering
            .iter_mut()
            .find(|attempt| request_ids_equal(&attempt.request_id, request_id))?;
        attempt.uncertain = true;
        Some(attempt)
    }

    pub(crate) fn finish_steering(&mut self, request_id: &RequestId, inserted: bool) -> Option<SteeringAttempt> {
        let index = self
            .steering
            .iter()
            .position(|attempt| request_ids_equal(&attempt.request_id, request_id))?;
        let attempt = self.steering.remove(index);
        if inserted {
            self.withdraw(attempt.prompt.intent_id);
            self.rejected_steering.retain(|(id, _)| *id != attempt.prompt.intent_id);
        } else {
            self.rejected_steering
                .insert((attempt.prompt.intent_id, attempt.turn_id.clone()));
        }
        Some(attempt)
    }

    /// Releases uncertain steering attempts after their turn has ended,
    /// removing their queued prompts so they are never auto-resent.
    pub(crate) fn resolve_uncertain_steering(&mut self) -> Vec<SteeringAttempt> {
        let mut resolved = Vec::new();
        let mut remaining = Vec::with_capacity(self.steering.len());
        for attempt in std::mem::take(&mut self.steering) {
            if attempt.uncertain {
                self.withdraw(attempt.prompt.intent_id);
                resolved.push(attempt);
            } else {
                remaining.push(attempt);
            }
        }
        self.steering = remaining;
        resolved
    }

    /// Only the host's takeover fence proves a write never reached the adapter.
    pub(crate) fn recover_unwritten_steering(&mut self) -> Vec<QueuedPrompt> {
        let mut recovered = Vec::new();
        let mut remaining = Vec::with_capacity(self.steering.len());
        for attempt in std::mem::take(&mut self.steering) {
            if attempt.wire_seq.is_some() {
                remaining.push(attempt);
            } else {
                recovered.push(attempt.prompt);
            }
        }
        self.steering = remaining;
        recovered
    }
}
