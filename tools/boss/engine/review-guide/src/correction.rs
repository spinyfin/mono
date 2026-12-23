//! Correcting a single-call reply the validator refused.
//!
//! A single call has no session to read the validator's answer in, so the next
//! generation has to carry the refused reply and the errors itself.

use crate::GuideValidationIssue;

/// Regenerations one attempt may spend correcting refused replies.
pub const SINGLE_CALL_CORRECTION_LIMIT: usize = 2;

/// Which refused reply a correction prompt is answering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CorrectionRound {
    /// The reply an earlier attempt at the same capture ended with.
    EarlierAttempt,
    /// The given regeneration of this attempt, counted from 1.
    Regeneration(usize),
}

impl GuideValidationIssue {
    /// What a regeneration should do about this error, or `None` when showing
    /// the model its error cannot fix it. There is deliberately no wildcard arm:
    /// a new error has to be placed here before the crate builds.
    pub fn correction_hint(&self) -> Option<&'static str> {
        match self {
            Self::Empty => Some("reply with the complete guide in Markdown."),
            Self::MissingTitle => Some("start the guide with a `# ` title line."),
            Self::MissingOrientation => Some("make the first `##` section a nonempty `## Orientation`."),
            Self::TooFewSections { .. } => Some(
                "use the `##` sections the instructions list. In the short format the explanation of the code goes under `## Core implementation`.",
            ),
            Self::MissingEvidence => Some(
                "add a nonempty `## Evidence` section; with no behavioural evidence, write only `No behavioural evidence reported.`",
            ),
            Self::VagueChangeReference { .. } => Some(
                "follow the label with a short-hash commit link, `PR #N` or a quoted work title, or reword it to name what ran.",
            ),
            Self::BareCommitHash { .. } => Some(
                "replace the hash with a Markdown link whose text is its first 7 characters plus a few words on what the commit did.",
            ),
            Self::CaptureWording { .. } => Some("describe the change in plain language instead."),
            Self::InvalidVerdict { .. } => Some(
                "delete the `Verdict:` line unless the purpose of the PR is performance; test pass rates and test durations do not make it one. Only on a performance PR, make it the first line of `## Evidence` in the format the instructions give.",
            ),
            Self::InventedReference { .. } => Some(
                "copy the repository and the whole 40-character SHA from that file's Linkable sources and use only shown line numbers, or drop the link.",
            ),
            Self::UnsupportedNavigation { .. } => Some(
                "use a blob link with a line anchor or a `/compare/<full sha>..<full sha>` range, or drop the link.",
            ),
        }
    }
}

/// `prompt` followed by the refused `reply` and everything wrong with it, or
/// `None` when any of the errors is one a regeneration cannot fix.
///
/// `prompt` is the original request, not an earlier correction, so refused
/// replies do not pile up in the request.
pub fn render_correction_prompt(
    prompt: &str,
    reply: &str,
    issues: &[GuideValidationIssue],
    round: CorrectionRound,
) -> Option<String> {
    let errors = issues
        .iter()
        .map(|issue| Some(format!("- {issue}\n  Fix: {}\n", issue.correction_hint()?)))
        .collect::<Option<String>>()?;
    let round = match round {
        CorrectionRound::EarlierAttempt => "an earlier attempt at this guide was refused".to_owned(),
        CorrectionRound::Regeneration(number) => {
            format!("correction {number} of {SINGLE_CALL_CORRECTION_LIMIT}")
        }
    };
    Some(format!(
        "{prompt}\n\n## Correction: {round}\n\nThe previous reply was rejected by the guide validator. Fix every error below without introducing another, then reply with the entire corrected guide as Markdown only.\n\nErrors:\n{errors}\nRejected reply:\n{reply}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_correction_prompt_carries_the_request_the_reply_and_each_error() {
        let issues = [
            GuideValidationIssue::TooFewSections { found: 3 },
            GuideValidationIssue::InvalidVerdict {
                reason: "each quantity must show its before → after values",
            },
        ];

        let prompt = render_correction_prompt("PR request", "# Refused", &issues, CorrectionRound::Regeneration(1))
            .expect("both errors are correctable");

        assert!(
            prompt.starts_with("PR request\n\n## Correction: correction 1 of 2"),
            "{prompt}"
        );
        assert!(prompt.ends_with("Rejected reply:\n# Refused"), "{prompt}");
        for issue in &issues {
            assert!(prompt.contains(&issue.to_string()), "{prompt}");
            assert!(prompt.contains(issue.correction_hint().unwrap()), "{prompt}");
        }
    }
}
