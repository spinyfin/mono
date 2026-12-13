//! Specific interactive errors that leave Kiro at its empty prompt.

pub const NETWORK_MESSAGE: &str = "Kiro cannot reach the network. Check your connection and try again.";

pub fn is_network_failure(text: &str) -> bool {
    text.contains(NETWORK_MESSAGE)
}

pub fn is_recoverable(text: &str) -> bool {
    is_network_failure(text) || super::credit_rate_limit::is_credit_rate_limit(text)
}

pub fn from_pane(text: &str) -> Option<String> {
    pane_observation(text).map(|(message, _)| message)
}

/// True when the pane still shows Kiro working, including busy chrome with no prompt.
pub fn pane_is_busy(text: &str) -> bool {
    super::composer_text::composer_stable(text)
        .lines()
        .map(str::trim)
        .any(|line| line.contains("Kiro is working") || line.contains("esc to cancel"))
}

/// Accept only the specific terminal error, credit footer, and empty prompt.
/// Keep the footer as identity so later pane-only failures can be distinguished
/// from stale history even when no native turn boundary was written.
pub fn pane_observation(text: &str) -> Option<(String, String)> {
    let text = super::composer_text::composer_stable(text);
    let lines: Vec<_> = text.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    let prompt = lines.iter().rposition(|line| {
        [">", "›", "❯"].iter().any(|prefix| {
            line.strip_prefix(prefix)
                .is_some_and(|rest| rest.trim() == "ask a question or describe a task")
        })
    })?;
    // Busy chrome after a prompt means the capture is no longer idle.
    if lines[prompt + 1..].iter().any(|line| pane_is_busy(line)) {
        return None;
    }
    let error = lines[..prompt].iter().rposition(|line| line.starts_with("• "))?;
    let tail = lines[error..prompt].join(" ");
    let (error, footer) = tail.split_once("▸ Credits:")?;
    let (credits, elapsed) = footer.split_once("Time:")?;
    if !credits.contains("session") || !elapsed.chars().all(|c| c.is_ascii_digit() || " hms:.".contains(c)) {
        return None;
    }
    let error = error.strip_prefix("• ")?.trim();
    let message = [super::credit_rate_limit::MESSAGE, NETWORK_MESSAGE]
        .into_iter()
        .find(|message| error.starts_with(message))?;
    let suffix = error.strip_prefix(message)?.trim();
    if !suffix.is_empty() && !(suffix.starts_with("(Request ID: ") && suffix.ends_with(')') && !suffix.contains(" > "))
    {
        return None;
    }
    Some((error.to_owned(), tail.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AgentDriver, KiroDriver, WorkerErrorClass};

    fn pane() -> String {
        format!(
            "• {NETWORK_MESSAGE}\n▸ Credits: turn 6.01 • session 6.01 | Time: 55m 49s\n> ask a question or describe a task"
        )
    }

    #[test]
    fn observed_network_turn_end_is_transient_and_survives_wrapping() {
        assert_eq!(from_pane(&pane()).as_deref(), Some(NETWORK_MESSAGE));
        assert_eq!(
            from_pane(&pane().replace("the network", "the\nnetwork")).as_deref(),
            Some(NETWORK_MESSAGE)
        );
        assert_eq!(
            KiroDriver::default().classify_error(NETWORK_MESSAGE),
            WorkerErrorClass::Transient
        );
        assert!(
            KiroDriver::default()
                .extract_provider_limit(NETWORK_MESSAGE, 100)
                .is_none()
        );
    }

    #[test]
    fn ordinary_idle_busy_prose_and_stale_errors_do_not_arm_network_recovery() {
        for text in [
            "> ask a question or describe a task".into(),
            pane().replace("• Kiro", "Quoted: Kiro"),
            pane().replace("▸ Credits:", "output:"),
            pane().replace("> ask a question or describe a task", "Kiro is working"),
            format!("{}\nThinking... (esc to cancel)", pane()),
            pane().replace("Time: 55m 49s", "Time: 55m 49s\nThe task is complete."),
        ] {
            assert_eq!(from_pane(&text), None, "{text}");
        }
        assert!(pane_is_busy("Kiro is working"));
        assert!(pane_is_busy("Thinking... (esc to cancel)"));
        assert!(!pane_is_busy("> ask a question or describe a task"));
        assert!(!pane_is_busy(&pane()));
    }
}
