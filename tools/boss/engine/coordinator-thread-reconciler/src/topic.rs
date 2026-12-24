//! Thread names start from a `seed` holding the work-item or agent name so
//! the utility model writes a short noun phrase from the conversation off the
//! publish path. When no model credential is available or naming fails, the
//! fallback name is settled as `work_item`.

/// `(title, title_source)` for a newly created thread.
///
/// The non-model heuristic path was removed because owner messages that are
/// approvals, answers, or sentences cannot be distinguished reliably from short
/// noun phrases with word lists. Every new thread starts as `seed` carrying the
/// full work-item or agent name until the detached naming pass settles it as
/// `utility_refined` or `work_item`.
pub fn named(_owner: &str, fallback: &str) -> (String, String) {
    let fallback = fallback.trim();
    (
        if fallback.is_empty() {
            "Background work".into()
        } else {
            fallback.to_owned()
        },
        "seed".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approvals_answers_and_sentences_leave_a_seed_for_the_model() {
        for text in [
            "Approved",
            "Sounds great, go ahead",
            "Go with option B",
            "Use the second one",
            "Show me the diff",
            "I want retries on uploads",
            "Uploads keep timing out",
            "Yes, file that",
            "Go ahead",
            "Thanks!",
            "Sounds good",
            "Do it",
            "Please",
            "Add it",
            "Fix that",
            "Sounds good, go ahead",
            "Yes, go with option B",
            "Looks good to me",
            "Great, thanks",
            "Try again",
            "Let's do it",
            "Why is the build slow?",
            "Look into NativeLink worker rollout: skip only when a newer build is healthy",
        ] {
            assert_eq!(
                named(text, "Retry uploads"),
                ("Retry uploads".into(), "seed".into()),
                "{text}"
            );
        }
    }

    #[test]
    fn an_empty_fallback_uses_background_work_as_the_seed_title() {
        assert_eq!(named("ok", "  "), ("Background work".into(), "seed".into()));
        assert_eq!(named("", ""), ("Background work".into(), "seed".into()));
    }

    #[test]
    fn a_non_empty_fallback_is_preserved_without_truncation() {
        let long = "NativeLink worker rollout: skip only when a newer build is healthy";
        assert_eq!(named("ok", long), (long.to_owned(), "seed".into()));
    }
}
