//! Reject labels that leave readers guessing which change is being discussed.

use crate::GuideValidationIssue;

pub(crate) fn validate(raw: &str) -> Vec<GuideValidationIssue> {
    let labels = regex::Regex::new(
        r"(?i)\bthe\s+(?:original\s+change|parent\s+task|earlier\s+attempt|prior\s+run|previous\s+run|review\s+revision|review-fix\s+revision)\b",
    )
    .expect("static regex");
    // Require the identifying apposition immediately after the label, rather
    // than letting an unrelated source link elsewhere excuse an opaque label.
    let reference = regex::Regex::new(
        r#"(?i)^\s*(?:\*\*|__)?\s*[(,:—–-]?\s*(?:\[?PR\s*#\d+\b|(?:commits?\s+)?(?:`|\[)?[0-9a-f]{7,40}\b|["“][^"”\n]+["”])"#,
    )
    .expect("static regex");
    labels
        .find_iter(raw)
        .filter(|label| !reference.is_match(&raw[label.end()..]))
        .map(|label| GuideValidationIssue::VagueChangeReference {
            phrase: label.as_str().to_owned(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unresolved_original_change_even_with_unrelated_reference() {
        assert!(!validate("The original change fixes timing.").is_empty());
        assert!(!validate("The original\nchange fixes timing.").is_empty());
        assert!(!validate("The original change fixes timing. See PR #5159.").is_empty());
    }

    #[test]
    fn accepts_named_commits_prs_and_work_titles() {
        for text in [
            "The original change (commits abc1234..def5678) fixes timing.",
            "**The original change** (commit abc1234) fixes timing.",
            "The review revision (commit 9876fed) adds the assertion.",
            "The review revision (commit [9876fed](https://github.com/acme/widget/commit/9876fed)) adds the assertion.",
            "The original change ([PR #5159 (Fix timing)](https://github.com/spinyfin/mono/pull/5159)) fixes timing.",
            "The parent task (\"Fix board timing\") adds the logger.",
            "The original change, PR #5159 (Fix timing), fixes timing.",
            "The review revision — commit 9876fed — adds the assertion.",
        ] {
            assert!(validate(text).is_empty(), "{text}");
        }
    }

    #[test]
    fn checks_each_label_case_insensitively() {
        assert_eq!(
            validate("THE PRIOR RUN failed; the earlier attempt failed too.").len(),
            2
        );
        assert!(!validate("The original change (commit abc) fixes timing.").is_empty());
    }
}
