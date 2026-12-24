//! Thread names come from the conversation topic, in the owner's words when
//! those are usable. A work-item or agent name is only a fallback.

use boss_engine_coordinator_chat::MAX_TURN_EXCERPT_CHARS;

/// A non-model name must already read as a short noun phrase. Anything longer
/// or sentence-shaped is left for the model to name before the thread appears.
const MAX_TOPIC_CHARS: usize = 80;
const MAX_TOPIC_WORDS: usize = 12;

/// Words that open a request without adding any topic of their own. Stripped
/// repeatedly, so "can you please look into …" loses all three.
const LEADS: &[&str] = &[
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

/// Imperatives whose removal leaves the topic of a request: "add retries" ->
/// "retries", "investigate the cache" -> "cache". Words that commonly name a
/// thing themselves (`file`, `build`, `run`) or change what the request means
/// (`delete`, `stop`, `remove`) are deliberately not stripped.
const IMPERATIVES: &[&str] = &[
    "add",
    "analyze",
    "analyse",
    "check",
    "configure",
    "create",
    "deploy",
    "document",
    "enable",
    "ensure",
    "examine",
    "explore",
    "fix",
    "handle",
    "implement",
    "improve",
    "include",
    "investigate",
    "make",
    "measure",
    "migrate",
    "plan",
    "queue",
    "refactor",
    "rename",
    "research",
    "review",
    "roll out",
    "set up",
    "ship",
    "split",
    "start",
    "support",
    "test",
    "use",
    "verify",
    "wire",
    "write",
];

/// Turns that only acknowledge or approve. They carry no topic, so the
/// work-item or agent name is the only honest name.
const ACKNOWLEDGEMENTS: &[&str] = &[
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
    "let s do it",
    "lets do it",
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
    "try again",
    "will do",
    "yes",
    "yes do it",
    "yes file that",
    "yes go ahead",
    "yes please",
    "yep",
    "yeah",
    "yup",
    "great thanks",
    "looks good to me",
    "sounds good go ahead",
    "yes go with option b",
];

/// Leading approval or acknowledgement phrases. A short remainder made only of
/// `ACK_TAIL` words is still an answer, not a topic ("yes, go with option B").
const ACK_STARTS: &[&str] = &[
    "awesome",
    "continue",
    "cool",
    "do it",
    "go ahead",
    "go for it",
    "great",
    "keep going",
    "let s do it",
    "lets do it",
    "lgtm",
    "looks good",
    "nice",
    "ok",
    "okay",
    "perfect",
    "please",
    "proceed",
    "ship it",
    "sounds good",
    "sure",
    "thank you",
    "thanks",
    "that works",
    "try again",
    "will do",
    "yes",
    "yeah",
    "yep",
    "yup",
];

const ACK_TAIL: &[&str] = &[
    "again", "ahead", "b", "c", "d", "do", "file", "first", "go", "good", "great", "it", "let", "looks", "me", "one",
    "option", "please", "s", "second", "sounds", "that", "thanks", "third", "this", "three", "to", "two", "with",
    "works", "yes",
];

const PRONOUNS: &[&str] = &[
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

const STOP_WORDS: &[&str] = &[
    "a", "an", "and", "do", "file", "for", "go", "it", "me", "now", "please", "so", "that", "the", "then", "this",
    "to", "yes", "ahead", "on", "with", "you",
];

/// Short labels that introduce the real topic after `:` or an em dash.
const LABEL_WORDS: &[&str] = &[
    "bug", "chore", "context", "design", "feature", "feedback", "fyi", "idea", "issue", "note", "plan", "problem",
    "proposal", "question", "report", "request", "status", "story", "task", "ticket", "todo", "topic",
];

/// Verbs that make a leading word a command rather than a noun. They are only
/// checked at the start, so "test run" is still a noun phrase.
const COMMAND_WORDS: &[&str] = &[
    "change", "clean", "delete", "disable", "drop", "move", "prune", "remove", "revert", "run", "stop", "try",
    "update", "why",
];

/// Words that make the text a clause or a question rather than a noun phrase.
const CLAUSE_WORDS: &[&str] = &[
    "am",
    "are",
    "be",
    "been",
    "being",
    "can",
    "could",
    "did",
    "do",
    "does",
    "fail",
    "failed",
    "fails",
    "had",
    "has",
    "have",
    "how",
    "is",
    "let",
    "may",
    "might",
    "must",
    "never",
    "no",
    "ok",
    "okay",
    "should",
    "sure",
    "was",
    "were",
    "what",
    "when",
    "where",
    "who",
    "why",
    "will",
    "would",
    "yes",
    "yeah",
    "yep",
    "don",
    "doesn",
    "didn",
    "isn",
    "aren",
    "wasn",
    "weren",
    "won",
    "couldn",
    "shouldn",
    "wouldn",
    "always",
    "sometimes",
    "retrying",
];

/// A short topic taken from the owner's own words. `None` when there is no
/// usable noun phrase, so the caller can leave the name to the model or fall
/// back to a work-item or agent name. This is the non-model path: it must never
/// turn an acknowledgement, an approval, a question, or a sentence into a
/// permanent name.
pub fn topic_from_owner(excerpt: &str) -> Option<String> {
    // The stored excerpt has already collapsed whitespace; accepting raw text
    // too keeps the first non-empty line meaningful.
    let line = excerpt.lines().map(str::trim).find(|line| !line.is_empty())?;
    let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let (sentence, clipped) = first_sentence(&collapsed);
    if clipped {
        return None;
    }
    let sentence = sentence.trim_matches(|c| c == '"' || c == '\'' || c == '`').trim();
    let question = sentence.ends_with('?');
    let sentence = sentence.trim_end_matches(['.', '!', '?']).trim();
    if question || sentence.is_empty() || is_acknowledgement(sentence) {
        return None;
    }
    let without_leads = strip_request_leads(sentence);
    if without_leads.is_empty() || is_acknowledgement(&without_leads) {
        return None;
    }
    let clause = first_clause(&without_leads)?;
    let topic = strip_leading_article(strip_imperative(clause));
    let topic = topic.trim().trim_end_matches(['.', '!', '?']).trim();
    if !clear_noun_phrase(topic) {
        return None;
    }
    Some(topic.to_owned())
}

/// `(title, title_source)` for a newly shown thread. `title_source` is `topic`
/// when the owner's words already name it. Otherwise the title is the fallback
/// work-item or agent name and `seed` marks it for the pre-publish naming pass,
/// which replaces it with a model-written noun phrase or settles the fallback
/// as `work_item`. No model credential still reaches the same fallback.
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
        "seed".into(),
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

/// A noun phrase often ends at the clause that elaborates it. A short label or
/// acknowledgement before the boundary is not the topic, so use what follows
/// it. Leave URLs such as `https://…` alone.
fn first_clause(text: &str) -> Option<&str> {
    for (index, c) in text.char_indices() {
        let boundary = match c {
            // A colon separates a clause only when it is followed by space or
            // the end; URLs and `host:port` stay whole.
            ':' => text[index + 1..].chars().next().is_none_or(char::is_whitespace),
            ';' => true,
            '—' => true,
            _ => false,
        };
        if !boundary {
            continue;
        }
        let prefix = text[..index].trim().trim_end_matches([',', ' ']).trim();
        let rest = text[index + c.len_utf8()..].trim();
        if prefix.is_empty() || is_acknowledgement(prefix) || is_label(prefix) {
            if rest.is_empty() {
                return None;
            }
            return first_clause(rest);
        }
        if usable(prefix) && prefix.split_whitespace().count() > 2 {
            return Some(prefix);
        }
        // A short unexplained prefix is not a name. The model or fallback is
        // safer than "Bug" or a one-word truncation.
        return None;
    }
    let text = text.trim();
    (!text.is_empty()).then_some(text)
}

fn is_label(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let words = lower.split_whitespace().collect::<Vec<_>>();
    !words.is_empty() && words.len() <= 2 && words.iter().all(|word| LABEL_WORDS.contains(word))
}

fn strip_imperative(text: &str) -> &str {
    let lower = text.to_ascii_lowercase();
    for verb in IMPERATIVES {
        if lower == *verb {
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
    for start in ACK_STARTS {
        if normalized == *start {
            return true;
        }
        if let Some(rest) = normalized.strip_prefix(start).and_then(|rest| rest.strip_prefix(' ')) {
            if rest
                .split_whitespace()
                .all(|word| STOP_WORDS.contains(&word) || ACK_TAIL.contains(&word) || word.chars().count() == 1)
            {
                return true;
            }
        }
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

/// Whether the non-model path may store `text` as a permanent name. It must
/// already look like a short noun phrase, not a sentence, a question, an
/// approval, or a clipped fragment.
fn clear_noun_phrase(text: &str) -> bool {
    if !usable(text) {
        return false;
    }
    if text.chars().count() > MAX_TOPIC_CHARS {
        return false;
    }
    let words = text.split_whitespace().collect::<Vec<_>>();
    if words.len() > MAX_TOPIC_WORDS {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    let tokens = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    let Some(first) = tokens.first() else {
        return false;
    };
    if COMMAND_WORDS.contains(first) {
        return false;
    }
    !tokens.iter().any(|word| CLAUSE_WORDS.contains(word))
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
    fn a_short_or_empty_prompt_leaves_a_seed_for_the_naming_pass() {
        let long = "NativeLink worker rollout: skip only when a newer build is healthy";
        assert_eq!(named("ok", long), (long.to_owned(), "seed".into()));
        assert_eq!(named("  ", long), (long.to_owned(), "seed".into()));
        assert_eq!(named("", ""), ("Background work".into(), "seed".into()));
    }

    #[test]
    fn the_first_sentence_is_kept_and_request_leads_are_dropped() {
        assert_eq!(
            topic_from_owner("Please add retries for uploads. Also mention downloads.").as_deref(),
            Some("retries for uploads")
        );
        assert_eq!(
            topic_from_owner("Please measure cache hit rate by output size.").as_deref(),
            Some("cache hit rate by output size")
        );
        assert_eq!(
            topic_from_owner("Can you please look into the cache misses").as_deref(),
            Some("cache misses")
        );
        assert_eq!(
            topic_from_owner("Could you measure cache hit rate by output size?"),
            None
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
            "Sounds good, go ahead",
            "Yes, go with option B",
            "Looks good to me",
            "Great, thanks",
            "Try again",
            "Let's do it",
            "Why is the build slow?",
        ] {
            assert_eq!(topic_from_owner(text), None, "{text}");
            assert_eq!(named(text, "Retry uploads").1, "seed", "{text}");
        }
        assert_eq!(
            named("Yes, file that", "Retry uploads"),
            ("Retry uploads".into(), "seed".into())
        );
        assert_eq!(
            named("Add a retry to uploads", "Retry uploads"),
            ("retry to uploads".into(), "topic".into())
        );
    }

    #[test]
    fn short_labels_and_acknowledgements_do_not_become_the_whole_name() {
        assert_eq!(topic_from_owner("Bug: uploads never retry"), None);
        assert_eq!(
            topic_from_owner("Idea: cache by output size").as_deref(),
            Some("cache by output size")
        );
        assert_eq!(topic_from_owner("Sure — add retries").as_deref(), Some("retries"));
    }

    #[test]
    fn a_leading_word_is_only_dropped_when_the_rest_stays_a_noun_phrase() {
        for text in [
            "File uploads fail on macOS",
            "Build cache is cold",
            "Delete the staging database",
            "Stop retrying uploads",
        ] {
            assert_eq!(topic_from_owner(text), None, "{text}");
        }
        assert_eq!(topic_from_owner("Fix foo.rs crash").as_deref(), Some("foo.rs crash"));
        assert_eq!(
            topic_from_owner("Add a retry to uploads").as_deref(),
            Some("retry to uploads")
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
        assert_eq!(topic_from_owner("The cache is cold\nSecond line"), None);
    }

    #[test]
    fn a_long_sentence_is_not_a_non_model_topic_name() {
        let long = format!("Cache {}", "word ".repeat(120));
        assert_eq!(topic_from_owner(&long), None);
    }

    #[test]
    fn a_long_clipped_excerpt_is_not_a_non_model_topic_name() {
        let long = format!("Investigate {}", "word ".repeat(120));
        let clipped = long.chars().take(MAX_TURN_EXCERPT_CHARS).collect::<String>();
        assert_eq!(topic_from_owner(&clipped), None);
    }
}
