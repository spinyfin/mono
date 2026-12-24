//! Thread names come from the conversation topic, in the owner's words when
//! those are usable. A work-item or agent name is only a fallback.

/// A short topic taken from the owner's own words. `None` when there is
/// nothing usable, so the caller can fall back to a work-item or agent name.
pub fn topic_from_owner(excerpt: &str) -> Option<String> {
    let collapsed = excerpt.split_whitespace().collect::<Vec<_>>().join(" ");
    let sentence = collapsed
        .split_inclusive(['.', '!', '?', '\n'])
        .map(str::trim)
        .find(|part| !part.is_empty())?;
    let stripped = sentence
        .trim_matches(|c| c == '"' || c == '\'' || c == '`')
        .trim_end_matches(['.', '!', '?'])
        .trim();
    let topic = strip_request_lead(stripped);
    (topic.chars().count() >= 3).then_some(topic)
}

/// `(title, title_source)` for a newly shown thread. `title_source` is `topic`
/// when the owner's words named it, otherwise `work_item` for the fallback
/// work-item or agent name. Either way the name is settled as soon as it is
/// stored: later automatic passes do not rename it.
pub fn named(owner: &str, fallback: &str) -> (String, String) {
    if let Some(title) = topic_from_owner(owner) {
        return (title, "topic".into());
    }
    let fallback = fallback.trim();
    (
        if fallback.is_empty() {
            "Background work".into()
        } else {
            fallback.to_owned()
        },
        "work_item".into(),
    )
}

const LEADS: [&str; 10] = [
    "please ",
    "pls ",
    "hey ",
    "can you ",
    "could you ",
    "would you ",
    "will you ",
    "look into ",
    "look at ",
    "help me ",
];

fn strip_request_lead(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    for lead in LEADS {
        if lower.starts_with(lead) {
            return text[lead.len()..].trim_start().to_owned();
        }
    }
    text.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_words_become_the_topic_without_cutting_mid_word() {
        let owner = "Look into NativeLink worker rollout: skip only when a newer build is healthy";
        let (title, source) = named(owner, "Retry uploads");
        assert_eq!(
            title,
            "NativeLink worker rollout: skip only when a newer build is healthy"
        );
        assert_eq!(source, "topic");
        assert!(title.chars().count() > 48);
    }

    #[test]
    fn a_short_or_empty_prompt_falls_back_to_the_full_item_name() {
        let long = "NativeLink worker rollout: skip only when a newer build is healthy";
        assert_eq!(named("ok", long), (long.to_owned(), "work_item".into()));
        assert_eq!(named("  ", long), (long.to_owned(), "work_item".into()));
        assert_eq!(named("", ""), ("Background work".into(), "work_item".into()));
    }

    #[test]
    fn the_first_sentence_is_kept_and_request_leads_are_dropped() {
        assert_eq!(
            topic_from_owner("Please add retries for uploads. Also mention downloads.").as_deref(),
            Some("add retries for uploads")
        );
        assert_eq!(
            topic_from_owner("Could you measure cache hit rate by output size?").as_deref(),
            Some("measure cache hit rate by output size")
        );
    }
}
