//! Thread names come from the conversation topic, in the owner's words when
//! those are usable. A work-item or agent name is only a fallback.

use boss_engine_coordinator_chat::MAX_TURN_EXCERPT_CHARS;

/// Words that open a request without adding any topic of their own. Stripped
/// repeatedly, so "can you please look into …" loses all three.
const LEADS: [&str; 15] = [
    "please ",
    "pls ",
    "hey ",
    "hi ",
    "hello ",
    "can you ",
    "could you ",
    "would you ",
    "will you ",
    "can we ",
    "could we ",
    "would we ",
    "look into ",
    "look at ",
    "help me ",
];

/// Leading imperative verbs. The rest of the sentence is already a noun
/// phrase ("add a retry to uploads" -> "retry to uploads"), so the owner's
/// words still name the topic without reading as a command. A command with
/// nothing left after the verb ("do it") is rejected by `usable`.
const IMPERATIVES: [&str; 52] = [
    "add",
    "analyze",
    "analyse",
    "build",
    "change",
    "check",
    "clean",
    "configure",
    "create",
    "delete",
    "deploy",
    "disable",
    "document",
    "drop",
    "enable",
    "ensure",
    "examine",
    "explore",
    "file",
    "fix",
    "handle",
    "implement",
    "improve",
    "include",
    "investigate",
    "make",
    "measure",
    "migrate",
    "move",
    "plan",
    "prune",
    "queue",
    "refactor",
    "remove",
    "rename",
    "research",
    "revert",
    "review",
    "roll out",
    "run",
    "set up",
    "ship",
    "split",
    "start",
    "stop",
    "support",
    "test",
    "update",
    "use",
    "verify",
    "wire",
    "write",
];

/// Turns that only acknowledge or approve. They carry no topic, so the
/// work-item or agent name is the only honest name.
const ACKNOWLEDGEMENTS: [&str; 36] = [
    "awesome",
    "continue",
    "cool",
    "do it",
    "file it",
    "file that",
    "go ahead",
    "go for it",
    "go on",
    "got it",
    "great",
    "keep going",
    "lgtm",
    "looks good",
    "nice",
    "ok",
    "okay",
    "perfect",
    "please",
    "please do",
    "proceed",
    "ship it",
    "sounds good",
    "sure",
    "thank you",
    "thanks",
    "that works",
    "will do",
    "yes",
    "yes do it",
    "yes file that",
    "yes go ahead",
    "yes please",
    "yep",
    "yeah",
    "yup",
];

const PRONOUNS: [&str; 10] = [
    "anything",
    "it",
    "nothing",
    "something",
    "that",
    "them",
    "these",
    "they",
    "this",
    "those",
];

const STOP_WORDS: [&str; 22] = [
    "a", "an", "and", "do", "file", "for", "go", "it", "me", "now", "please", "so", "that", "the", "then", "this",
    "to", "yes", "ahead", "on", "with", "you",
];

/// A short topic taken from the owner's own words. `None` when there is no
/// usable noun phrase, so the caller can fall back to a work-item or agent
/// name. This is the non-model path: it must never turn an acknowledgement,
/// an approval, or a content-free instruction into a permanent name. A
/// contentful request keeps its object and drops the command verb.
pub fn topic_from_owner(excerpt: &str) -> Option<String> {
    // The stored excerpt has already collapsed whitespace; accepting raw text
    // too keeps the first non-empty line meaningful.
    let line = excerpt.lines().map(str::trim).find(|line| !line.is_empty())?;
    let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let (sentence, clipped) = first_sentence(&collapsed);
    let sentence = sentence
        .trim_matches(|c| c == '"' || c == '\'' || c == '`')
        .trim_end_matches(['.', '!', '?'])
        .trim();
    if sentence.is_empty() || is_acknowledgement(sentence) {
        return None;
    }
    let without_leads = strip_request_leads(sentence);
    if without_leads.is_empty() || is_acknowledgement(&without_leads) {
        return None;
    }
    let clause = first_clause(&without_leads);
    let topic = strip_leading_article(strip_imperative(clause));
    let topic = topic.trim().trim_end_matches(['.', '!', '?']).trim();
    if !usable(topic) {
        return None;
    }
    let mut topic = topic.to_owned();
    if clipped && !topic.ends_with('…') {
        topic.push('…');
    }
    Some(topic)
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

/// The first sentence of `text`. A `.`, `!` or `?` ends it only at the end of
/// the text or before whitespace, so file names, versions and URLs stay whole.
/// Returns whether the text was cut at the excerpt cap in the middle of a word.
fn first_sentence(text: &str) -> (&str, bool) {
    let mut end = text.len();
    for (index, c) in text.char_indices() {
        if matches!(c, '.' | '!' | '?') {
            let after = index + c.len_utf8();
            if after == text.len() || text[after..].chars().next().is_some_and(char::is_whitespace) {
                end = after;
                break;
            }
        }
    }
    let sentence = text[..end].trim();
    // `owner_excerpt` is clipped at a fixed length by history import, which can
    // leave half a word. Do not carry that broken word into a permanent name.
    let clipped = text.chars().count() == MAX_TURN_EXCERPT_CHARS
        && sentence.chars().count() == text.chars().count()
        && !sentence.ends_with(['.', '!', '?']);
    if clipped {
        let trimmed = sentence
            .char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace())
            .map(|(index, _)| sentence[..index].trim_end())
            .unwrap_or(sentence);
        return (trimmed, true);
    }
    (sentence, false)
}

fn strip_request_leads(mut text: &str) -> String {
    loop {
        let lower = text.to_ascii_lowercase();
        let Some(lead) = LEADS.iter().find(|lead| lower.starts_with(**lead)) else {
            return text.trim().to_owned();
        };
        text = text[lead.len()..].trim_start();
    }
}

/// A noun phrase often ends at the clause that elaborates it. Keep the prefix
/// when it is usable; leave URLs such as `https://…` alone.
fn first_clause(text: &str) -> &str {
    for (index, c) in text.char_indices() {
        let boundary = match c {
            // A colon separates a clause only when it is followed by space or
            // the end; URLs and `host:port` stay whole.
            ':' => text[index + 1..].chars().next().is_none_or(char::is_whitespace),
            ';' => true,
            '—' => true,
            _ => false,
        };
        if boundary {
            let prefix = text[..index].trim().trim_end_matches([',', ' ']).trim();
            if usable(prefix) {
                return prefix;
            }
        }
    }
    text.trim()
}

fn strip_imperative(text: &str) -> &str {
    let lower = text.to_ascii_lowercase();
    for verb in IMPERATIVES {
        if lower == verb {
            return "";
        }
        if lower.starts_with(verb) && lower[verb.len()..].starts_with(char::is_whitespace) {
            return text[verb.len()..].trim_start();
        }
    }
    text.trim()
}

fn strip_leading_article(text: &str) -> &str {
    let lower = text.to_ascii_lowercase();
    for article in ["a ", "an ", "the "] {
        if lower.starts_with(article) {
            return text[article.len()..].trim_start();
        }
    }
    text.trim()
}

fn is_acknowledgement(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let normalized = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if ACKNOWLEDGEMENTS.contains(&normalized.as_str()) {
        return true;
    }
    let words: Vec<&str> = normalized.split_whitespace().collect();
    if words.first().is_some_and(|word| matches!(*word, "thanks" | "thank")) {
        return true;
    }
    if words
        .first()
        .is_some_and(|word| matches!(*word, "yes" | "yeah" | "yep" | "ok" | "okay" | "sure"))
        && words.iter().skip(1).all(|word| STOP_WORDS.contains(word))
    {
        return true;
    }
    false
}

fn usable(text: &str) -> bool {
    let text = text.trim();
    if text.chars().count() < 3 || !text.chars().any(char::is_alphanumeric) {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    !PRONOUNS.contains(&lower.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_words_become_the_topic_without_cutting_mid_word() {
        let owner = "Look into NativeLink worker rollout: skip only when a newer build is healthy";
        let (title, source) = named(owner, "Retry uploads");
        assert_eq!(title, "NativeLink worker rollout");
        assert_eq!(source, "topic");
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
            Some("retries for uploads")
        );
        assert_eq!(
            topic_from_owner("Could you measure cache hit rate by output size?").as_deref(),
            Some("cache hit rate by output size")
        );
        assert_eq!(
            topic_from_owner("Can you please look into the cache misses").as_deref(),
            Some("cache misses")
        );
    }

    #[test]
    fn approvals_and_bare_instructions_are_not_topic_names() {
        for text in [
            "Yes, file that",
            "Go ahead",
            "Thanks!",
            "Sounds good",
            "Do it",
            "File that",
            "Please",
            "Add it",
            "Fix that",
        ] {
            assert_eq!(topic_from_owner(text), None, "{text}");
        }
        assert_eq!(
            named("Yes, file that", "Retry uploads"),
            ("Retry uploads".into(), "work_item".into())
        );
        assert_eq!(
            named("Add a retry to uploads", "Retry uploads"),
            ("retry to uploads".into(), "topic".into())
        );
    }

    #[test]
    fn dots_in_file_names_versions_and_urls_do_not_end_the_sentence() {
        assert_eq!(topic_from_owner("Fix foo.rs crash").as_deref(), Some("foo.rs crash"));
        assert_eq!(topic_from_owner("Roll out v1.2.3").as_deref(), Some("v1.2.3"));
        assert_eq!(
            topic_from_owner("Check https://example.com/a.b?q=1 now").as_deref(),
            Some("https://example.com/a.b?q=1 now")
        );
    }

    #[test]
    fn the_first_non_empty_line_wins() {
        assert_eq!(
            topic_from_owner("\n  \nInvestigate the cache\nThen file it").as_deref(),
            Some("cache")
        );
        assert_eq!(
            topic_from_owner("The cache is cold\nSecond line").as_deref(),
            Some("cache is cold")
        );
    }

    #[test]
    fn full_owner_text_is_not_cut_at_the_excerpt_cap() {
        let long = format!("Cache {}", "word ".repeat(120));
        let title = topic_from_owner(&long).unwrap();
        assert!(
            title.chars().count() > MAX_TURN_EXCERPT_CHARS,
            "{}",
            title.chars().count()
        );
        assert!(!title.ends_with('…'));
    }

    #[test]
    fn a_long_clipped_excerpt_does_not_end_mid_word() {
        let long = format!("Investigate {}", "word ".repeat(120));
        let clipped = long.chars().take(MAX_TURN_EXCERPT_CHARS).collect::<String>();
        let title = topic_from_owner(&clipped).unwrap();
        assert!(title.ends_with('…'), "{title}");
        assert!(!title.contains("  "));
        assert!(title.chars().count() <= MAX_TURN_EXCERPT_CHARS);
    }
}
