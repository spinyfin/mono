use boss_protocol::CoordinatorChatWithdrawalStatus;

use super::{Actor, ChatError, PromptOrigin, WithdrawReason};

impl Actor {
    pub(super) fn withdraw_message(
        &mut self,
        generation: &str,
        client_message_id: &str,
    ) -> Result<CoordinatorChatWithdrawalStatus, ChatError> {
        if generation != self.wiring.generation.id() {
            return Err(ChatError::Rejected(
                "the message belongs to a different conversation".to_owned(),
            ));
        }
        // A lost response can be retried even after the kill switch is disabled.
        if self.convo.cancelled_client_message_ids.contains(client_message_id) {
            return Ok(CoordinatorChatWithdrawalStatus::Withdrawn);
        }
        if !self.wiring.tuning.withdrawal_gate.enabled() {
            return Err(ChatError::Rejected(
                "individual message cancellation is disabled".to_owned(),
            ));
        }
        let intent_id = self.convo.reducer.queue().queued().iter().find_map(|prompt| {
            (prompt.origin == PromptOrigin::Operator && prompt.client_message_id.as_deref() == Some(client_message_id))
                .then_some(prompt.intent_id)
        });
        let Some(intent_id) = intent_id else {
            // Dispatch reserves a prompt before writing to the host. Once reserved,
            // delivery may have won even if its echo is still outstanding. Never
            // append a withdrawal or issue session/cancel in that case.
            return Ok(if self.convo.client_message_ids.contains(client_message_id) {
                CoordinatorChatWithdrawalStatus::AlreadyDispatched
            } else {
                CoordinatorChatWithdrawalStatus::NotFound
            });
        };
        // Steering keeps its prompt in queued() until the host acknowledges it.
        // Once reserved, injection may already have happened.
        if self.convo.reducer.queue().has_steering_attempt_for(intent_id) {
            return Ok(CoordinatorChatWithdrawalStatus::AlreadyDispatched);
        }
        let record = self
            .convo
            .intent
            .append_withdrawn(intent_id, WithdrawReason::OperatorCancelled)
            .map_err(|error| self.storage_failed(&error))?;
        self.convo.reducer.apply_intent_record(&record);
        self.convo
            .cancelled_client_message_ids
            .insert(client_message_id.to_owned());
        // Keep the accepted id as a tombstone: retrying the original send must
        // never resurrect a confirmed cancellation, including after replay.
        Ok(CoordinatorChatWithdrawalStatus::Withdrawn)
    }
}
