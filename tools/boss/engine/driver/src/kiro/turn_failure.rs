//! Specific interactive errors that leave Kiro at its empty prompt.

pub const NETWORK_MESSAGE: &str = "Kiro cannot reach the network. Check your connection and try again.";

pub fn is_network_failure(text: &str) -> bool {
    text.contains(super::error_turn::NETWORK_EVIDENCE_MARKER) || text.contains(NETWORK_MESSAGE) || {
        let lower = text.to_ascii_lowercase();
        [
            "connection was interrupted",
            "connection reset",
            "connection lost",
            "connection was lost",
            "connection was reset",
            "network is unreachable",
            "unexpected eof",
        ]
        .iter()
        .any(|message| lower.contains(message))
    }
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

/// Visible idle composer contents. A busy pane is never safe for Return or
/// cleanup keys. Wrapped prompt lines are joined in their display order.
pub fn composer_input(text: &str) -> Option<String> {
    if pane_is_busy(text) {
        return None;
    }
    let text = super::composer_text::composer_stable(text);
    let lines: Vec<_> = text.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    let (index, first) = lines
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, line)| prompt_body(line).map(|body| (index, body)))?;
    if first.is_empty() {
        return Some(String::new());
    }
    let content = std::iter::once(first.as_str())
        .chain(
            lines[index + 1..]
                .iter()
                .copied()
                .filter(|line| prompt_body(line).is_none() && !is_composer_chrome(line)),
        )
        .collect::<Vec<_>>()
        .join(" ");
    Some(content)
}

/// Accept only the specific terminal error, credit footer, and empty prompt.
/// Keep the footer as identity so later pane-only failures can be distinguished
/// from stale history even when no native turn boundary was written.
pub fn pane_observation(text: &str) -> Option<(String, String)> {
    observe(text, false)
}

/// Previous strict grammar, retained for the runtime recovery kill switch.
pub fn legacy_pane_observation(text: &str) -> Option<(String, String)> {
    observe(text, true)
}

fn observe(text: &str, legacy: bool) -> Option<(String, String)> {
    if !legacy && composer_input(text).as_deref() != Some("") {
        return None;
    }
    let text = super::composer_text::composer_stable(text);
    let lines: Vec<_> = text.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    let prompt = lines
        .iter()
        .rposition(|line| prompt_body(line).is_some_and(|body| body.is_empty()))?;
    // Busy chrome after a prompt means the capture is no longer idle.
    if lines[prompt + 1..].iter().any(|line| pane_is_busy(line)) {
        return None;
    }
    let footer_index = lines[..prompt]
        .iter()
        .rposition(|line| line.starts_with("▸ Credits:") || (!legacy && line.starts_with("Credits:")))?;
    if lines[footer_index + 1..prompt]
        .iter()
        .any(|line| !is_composer_chrome(line))
    {
        return None;
    }
    let footer = lines[footer_index];
    let (credits, elapsed) = footer.split_once("Time:")?;
    if !credits.contains("session") || !elapsed.chars().all(|c| c.is_ascii_digit() || " hms:.".contains(c)) {
        return None;
    }
    // Work backwards from the footer, accepting wrapping but no arbitrary
    // prose before/after the error. A footer and an idle empty composer are
    // independent evidence that this is terminal UI, not assistant output.
    let error_index = lines[..footer_index].iter().rposition(|line| {
        line.starts_with("• ")
            || (!legacy
                && (line.starts_with("Your connection") || line.starts_with("Kiro cannot") || network_anchor(line)))
    })?;
    let error_text = lines[error_index..footer_index].join(" ");
    let error = error_text.strip_prefix("• ").unwrap_or(&error_text).trim();
    let (error, request_id) = split_request_id(error);
    let message = [super::credit_rate_limit::MESSAGE, NETWORK_MESSAGE]
        .into_iter()
        .find(|message| error.starts_with(message));
    if let Some(message) = message {
        let suffix = error.strip_prefix(message)?.trim();
        if !suffix.is_empty() {
            return None;
        }
    } else if legacy || !is_network_failure(error) || !error.ends_with("Please try again in a moment.") {
        return None;
    }
    let error = match request_id {
        Some(suffix) => format!("{error} {suffix}"),
        None => error.to_owned(),
    };
    let tail = lines[error_index..prompt].join(" ");
    Some((error, tail))
}

fn prompt_body(line: &str) -> Option<String> {
    [">", "›", "❯"].into_iter().find_map(|prefix| {
        line.strip_prefix(prefix).map(|rest| {
            let rest = rest.trim().trim_end_matches('↵').trim();
            if rest == "ask a question or describe a task" {
                String::new()
            } else {
                rest.to_owned()
            }
        })
    })
}

fn is_composer_chrome(line: &str) -> bool {
    let line = line.trim();
    line.starts_with("boss-worker") || (!line.is_empty() && line.chars().all(|c| "─━-|·•═_ ".contains(c)))
}

fn network_anchor(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    [
        "the connection ",
        "connection was ",
        "connection reset",
        "connection lost",
        "network is unreachable",
        "unexpected eof",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

fn split_request_id(error: &str) -> (&str, Option<&str>) {
    let Some((message, suffix)) = error.rsplit_once("(Request ID: ") else {
        return (error, None);
    };
    if suffix.ends_with(')') && !suffix.contains(" > ") {
        (message.trim_end(), Some(&error[message.len()..]))
    } else {
        (error, None)
    }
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
    #[test]
    fn interrupted_connection_requires_terminal_structure_and_an_empty_composer() {
        let pane = "ran 105 commands · read 28 files · +3 more · 13 failed      2476.5s\nYour connection was interrupted. Please try again in a moment.\nCredits: turn 24.04 · session 24.04 | Time: 41m 41s\n> ask a question or describe a task";
        assert!(from_pane(pane).is_some());
        assert!(legacy_pane_observation(pane).is_none());
        assert_eq!(composer_input(pane).as_deref(), Some(""));
        assert!(from_pane(&pane.replace("was interrupted", "was lost")).is_some());
        for invalid in [
            pane.replace("Credits:", "Output:"),
            pane.replace("ask a question or describe a task", "try again"),
            format!("{pane}\nKiro is working"),
            pane.replace("Your connection", "The task says Your connection"),
        ] {
            assert!(from_pane(&invalid).is_none(), "{invalid}");
        }
        assert_eq!(
            composer_input("> retry the\ninterrupted step").as_deref(),
            Some("retry the interrupted step")
        );
        assert_eq!(composer_input("Kiro is working\n> retry"), None);
    }

    fn v3_idle(body: &str) -> String {
        format!("{body}\nboss-worker · claude-sonnet-5.5 · low · ◔ 0%\n›  ask a question or describe a task ↵")
    }

    #[test]
    fn v3_composer_chrome_and_placeholder_glyph_are_empty_idle() {
        let pane = v3_idle(&format!(
            "• {NETWORK_MESSAGE}\n▸ Credits: turn 6.01 • session 6.01 | Time: 55m 49s"
        ));
        assert_eq!(composer_input(&pane).as_deref(), Some(""));
        assert_eq!(from_pane(&pane).as_deref(), Some(NETWORK_MESSAGE));
        assert_eq!(composer_input(&v3_idle("hint below stays unused")).as_deref(), Some(""));
        assert_eq!(
            composer_input("boss-worker · claude-sonnet-5.5 · low · ◔ 0%\n›  try again ↵").as_deref(),
            Some("try again")
        );
        assert_eq!(
            composer_input("›  ask a question or describe a task ↵\nshift+tab to cycle").as_deref(),
            Some("")
        );
        assert!(
            from_pane(&pane.replace("boss-worker · claude-sonnet-5.5 · low · ◔ 0%", "The task is complete.")).is_none()
        );
    }

    #[test]
    fn interrupted_connection_accepts_a_request_id_and_unbulleted_network_phrases() {
        let pane = v3_idle(
            "Your connection was interrupted. Please try again in a moment. (Request ID: req-1)\nCredits: turn 24.04 · session 24.04 | Time: 41m 41s",
        );
        let observed = from_pane(&pane).unwrap();
        assert!(observed.contains("connection was interrupted"), "{observed}");
        assert!(observed.contains("req-1"), "{observed}");
        assert!(
            from_pane(&v3_idle(
                "The connection was lost. Please try again in a moment.\nCredits: turn 1 · session 1 | Time: 1s"
            ))
            .is_some()
        );
    }
}
