use super::*;
use boss_protocol::CoordinatorChatApiRetry;

impl ConversationReducer {
    /// Metadata on a standard ACP text chunk distinguishes provider status from
    /// assistant prose. Unknown clients can still display the fallback text.
    pub(super) fn handle_api_retry(&mut self, record: &WireRecord, update: &Value, delta: &mut ReduceDelta) -> bool {
        let Some(retry) = update.pointer("/_meta/dev.spinyfin.boss~1apiRetry") else {
            return false;
        };
        let Some(message) = retry.get("message").and_then(Value::as_str) else {
            return false;
        };
        let message = self.redactor.redact_str(message);
        match retry.get("retrying").and_then(Value::as_bool) {
            Some(true) => {
                if let (Some(attempt), Some(max_retries), Some(retry_delay_ms)) = (
                    retry.get("attempt").and_then(Value::as_u64),
                    retry.get("maxRetries").and_then(Value::as_u64),
                    retry.get("retryDelayMs").and_then(Value::as_u64),
                ) {
                    if self.has_active_turn() {
                        self.state.api_retry = Some(CoordinatorChatApiRetry {
                            attempt,
                            max_retries,
                            retry_delay_ms,
                            message,
                        });
                    }
                } else {
                    return false;
                }
            }
            Some(false) => {
                self.state.api_retry = None;
                self.flush_streams(record.seq, delta);
                self.push_notice(record, CoordinatorChatNoticeKind::Error, message, delta);
            }
            None => return false,
        }
        true
    }
}
