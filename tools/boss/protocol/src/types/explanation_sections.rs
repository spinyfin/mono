//! Shared labelled-explanation parser. Evidence after Details is opaque.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplanationSection {
    pub heading: String,
    pub body: String,
}

/// Parse a required sequence of nonempty sections followed by optional Details.
/// `headings` includes `Details:` as its final entry. Unknown labels are body
/// text, preserving the CLI's existing multiple-choice format.
pub fn parse_explanation_sections<H: AsRef<str>>(raw: &str, headings: &[H]) -> Result<Vec<ExplanationSection>, String> {
    if headings.last().map(AsRef::as_ref) != Some("Details:") {
        return Err("The final explanation heading must be Details:.".into());
    }
    let mut sections: Vec<ExplanationSection> = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        let next = sections.len();
        if next < headings.len() && headings.iter().any(|h| h.as_ref() == trimmed) {
            if trimmed != headings[next].as_ref() || sections.last().is_some_and(|s| s.body.trim().is_empty()) {
                return Err(format!(
                    "Expected a nonempty {} section in order.",
                    headings[next].as_ref()
                ));
            }
            sections.push(ExplanationSection {
                heading: trimmed.into(),
                body: String::new(),
            });
        } else if next > 0 || !trimmed.is_empty() {
            if next == 0 || (next < headings.len() && matches!(trimmed, "Yes:" | "No:")) {
                return Err("Unexpected text or decision heading in the explanation.".into());
            }
            let section = sections.last_mut().expect("a heading preceded the body");
            section.body.push_str(line);
            section.body.push('\n');
        }
    }
    if sections.len() < headings.len() - 1 || sections.last().is_none_or(|s| s.body.trim().is_empty()) {
        return Err("Every required explanation section must have content.".into());
    }
    for section in &mut sections {
        section.body = section.body.trim_matches('\n').to_owned();
    }
    Ok(sections)
}

/// Match whole words, including phrases separated by punctuation or newlines.
fn matching_phrase(text: &str, phrases: &[&str]) -> Option<String> {
    let words: Vec<_> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    phrases.iter().find_map(|phrase| {
        let needle: Vec<_> = phrase.split_whitespace().collect();
        words
            .windows(needle.len())
            .any(|window| window.iter().map(String::as_str).eq(needle.iter().copied()))
            .then(|| (*phrase).to_owned())
    })
}

/// A pointer is required when visible wording refers to unseen content.
pub fn missing_content_reference(text: &str, has_pointer: bool) -> Option<String> {
    if has_pointer {
        return None;
    }
    matching_phrase(text, &["above", "below", "attached", "the changes"])
}

/// Process narration belongs in Details, never in the decision itself.
pub fn request_process_vocabulary(text: &str) -> Option<String> {
    matching_phrase(
        text,
        &[
            "forwarded",
            "relied on",
            "gatekeeper",
            "background reviewer",
            "background coordinator",
            "interactive coordinator",
            "operator",
            "worker",
            "review supervisor",
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_crlf_and_keeps_details_opaque() {
        let sections = parse_explanation_sections(
            "Context:\r\nA choice.\r\nRecommendation:\r\nWait.\r\nDetails:\r\nContext:\r\nQuoted text.",
            &["Context:", "Recommendation:", "Details:"],
        )
        .unwrap();
        assert_eq!(sections[2].body, "Context:\nQuoted text.");
        assert!(
            parse_explanation_sections(
                "Context:\nA choice.\nContext:\nRepeated.\nRecommendation:\nWait.",
                &["Context:", "Recommendation:", "Details:"]
            )
            .is_err()
        );
        assert!(
            parse_explanation_sections(
                "Context:\n\nRecommendation:\nWait.",
                &["Context:", "Recommendation:", "Details:"]
            )
            .is_err()
        );
    }

    #[test]
    fn new_lints_use_word_boundaries_and_pointer_presence() {
        assert_eq!(
            missing_content_reference("Inspect the changes above.", false).as_deref(),
            Some("above")
        );
        assert!(missing_content_reference("Inspect the changes above.", true).is_none());
        assert!(missing_content_reference("The attachedness score is low.", false).is_none());
        assert_eq!(
            request_process_vocabulary("The background\nreviewer relied on a guess.").as_deref(),
            Some("relied on")
        );
        assert!(request_process_vocabulary("A coworker fixes the forwarding address.").is_none());
    }

    #[test]
    fn technical_details_preserve_indentation_and_blank_lines() {
        let sections = parse_explanation_sections(
            "Context:\nA choice.\nRecommendation:\nWait for the test.\nDetails:\n    command output\n\n- evidence\n  - nested item",
            &["Context:", "Recommendation:", "Details:"],
        ).unwrap();
        assert_eq!(sections[2].body, "    command output\n\n- evidence\n  - nested item");
    }
}
