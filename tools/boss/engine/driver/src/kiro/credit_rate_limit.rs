//! The interactive credit-rate refusal is distinct from an empty credit balance.

pub const MESSAGE: &str =
    "You're using credits faster than your rate limit allows. Please wait a few minutes before trying again.";

pub fn is_credit_rate_limit(text: &str) -> bool {
    text.contains(MESSAGE)
        || super::throttle_turn::is_throttle_evidence(text)
        || text.to_ascii_lowercase().contains("credit_consumption_rate_exceeded")
}

pub fn from_pane(text: &str) -> Option<String> {
    super::turn_failure::from_pane(text).filter(|text| is_credit_rate_limit(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AgentDriver, KiroDriver, ProviderLimitKind, WorkerErrorClass};

    fn pane(message: &str) -> String {
        format!(
            "• {message} (Request ID: request-123)\n▸ Credits: turn 16.92 • session 16.92 | Time: 55m 45s\n> ask a question or describe a task"
        )
    }

    #[test]
    fn recognizes_the_reported_idle_refusal_and_wrapping() {
        let raw = pane(MESSAGE);
        let evidence = from_pane(&raw).unwrap();
        assert!(evidence.contains("request-123"));
        assert_eq!(from_pane(&raw.replace("rate limit", "rate\nlimit")), Some(evidence));
        let signal = KiroDriver::default().extract_provider_limit(MESSAGE, 100).unwrap();
        assert_eq!(signal.kind, ProviderLimitKind::RateLimit);
        assert_eq!(signal.worker_error_class(100), WorkerErrorClass::Transient);
    }

    #[test]
    fn ordinary_idle_busy_and_quoted_messages_are_not_refusals() {
        for text in [
            "> ask a question or describe a task".to_owned(),
            pane("Some other error"),
            pane(MESSAGE).replace("• You're", "Quoted: You're"),
            pane(MESSAGE).replace("> ask a question or describe a task", "Kiro is working"),
            format!("{}\nThinking... (esc to cancel)", pane(MESSAGE)),
            pane(MESSAGE).replace("▸ Credits:", "output:"),
        ] {
            assert_eq!(from_pane(&text), None, "{text}");
        }
    }
}
