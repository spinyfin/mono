//! Reject labels that leave readers guessing which change is being discussed.

use regex::Regex;

use crate::GuideValidationIssue;

/// Stands in for quoted bytes. It is neither a word nor a space character, so a
/// label can neither start inside quoted text nor continue across it.
const MASK: u8 = 1;

/// The label must be followed at once by an identifier, so that an unrelated
/// source link elsewhere cannot excuse an opaque label.
pub(crate) fn validate(raw: &str) -> Vec<GuideValidationIssue> {
    let mut issues = vague_labels(raw);
    issues.extend(bare_hashes(raw));
    issues.extend(capture_wording(raw));
    issues
}

fn vague_labels(raw: &str) -> Vec<GuideValidationIssue> {
    let labels = Regex::new(
        r"(?i)\bthe\s+(?:original\s+change|parent\s+task|earlier\s+attempt|prior\s+run|previous\s+run|review\s+revision|review-fix\s+revision)\b",
    )
    .expect("static regex");
    let references = References::new();
    labels
        .find_iter(&mask_quoted(raw))
        .filter(|label| !references.follow(&raw[label.end()..]))
        .map(|label| GuideValidationIssue::VagueChangeReference {
            phrase: raw[label.range()].to_owned(),
        })
        .collect()
}

/// Full 40-character hashes in visible text. Hashes that live only inside a
/// URL (including code permalinks) are left alone.
fn bare_hashes(raw: &str) -> Vec<GuideValidationIssue> {
    let hashes = Regex::new(r"(?i)\b[0-9a-f]{40}\b").expect("static regex");
    hashes
        .find_iter(&mask_urls(raw))
        .map(|found| GuideValidationIssue::BareCommitHash {
            hash: raw[found.range()].to_owned(),
        })
        .collect()
}

/// Case-insensitive regex fragments for capture wording that must not appear
/// in reader-facing text. Word gaps are `\s+` so a wrapped phrase still
/// matches; generic English is scoped to the leaked shapes.
pub const CAPTURE_TERMS: &[&str] = &[
    r"not\s+established\s+as\s+an\s+additive\s+sequence",
    r"relationship\b[\s\S]{0,80}?\bis\s+not\s+established",
    r"against\s+merge\s+base",
    r"observed\s+comparisons?",
    r"observed\s+heads?",
    r"additive\s+sequence",
];

fn capture_wording(raw: &str) -> Vec<GuideValidationIssue> {
    let masked = mask_quoted(raw);
    CAPTURE_TERMS
        .iter()
        .filter_map(|term| {
            let pattern = Regex::new(&format!("(?i){term}")).expect("static regex");
            pattern.find(&masked).map(|found| GuideValidationIssue::CaptureWording {
                phrase: raw[found.range()].to_owned(),
            })
        })
        .collect()
}

/// `raw` with URL destinations blanked, so a SHA in a permalink is not a
/// visible hash. Byte offsets are kept.
fn mask_urls(raw: &str) -> String {
    let urls = Regex::new(r#"https://[^\s<>)\]`'" ]+"#).expect("static regex");
    let mut bytes = raw.as_bytes().to_vec();
    for found in urls.find_iter(raw) {
        mask(&mut bytes[found.start()..found.end()]);
    }
    String::from_utf8(bytes).expect("only whole characters are masked")
}

/// `raw` with fenced blocks, inline code and quoted strings blanked out: text
/// quoted from code is not the guide naming a change. Byte offsets are kept.
fn mask_quoted(raw: &str) -> String {
    let mut bytes = raw.as_bytes().to_vec();
    let mut fence: Option<(u8, usize)> = None;
    let mut paragraph = 0;
    let mut offset = 0;
    for line in raw.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let text = line.trim_start_matches([' ', '\t', '>']).trim_end();
        let marker = text.bytes().next().filter(|byte| matches!(byte, b'`' | b'~'));
        let run = marker.map_or(0, |marker| text.bytes().take_while(|byte| *byte == marker).count());
        let fenced = match fence {
            Some((open, length)) => {
                if marker == Some(open) && run >= length && run == text.len() {
                    fence = None;
                }
                true
            }
            None if run >= 3 => {
                fence = marker.map(|marker| (marker, run));
                true
            }
            None => false,
        };
        if fenced || text.is_empty() {
            mask_spans(&mut bytes[paragraph..start]);
            paragraph = offset;
        }
        if fenced {
            mask(&mut bytes[start..offset]);
        }
    }
    if paragraph < bytes.len() {
        mask_spans(&mut bytes[paragraph..]);
    }
    String::from_utf8(bytes).expect("only whole characters are masked")
}

/// Blank the inline code spans and double-quoted strings of one paragraph.
fn mask_spans(paragraph: &mut [u8]) {
    let mut index = 0;
    while index < paragraph.len() {
        let rest = &paragraph[index..];
        let (length, end) = if rest[0] == b'`' {
            let run = rest.iter().take_while(|byte| **byte == b'`').count();
            (run, closing_backticks(rest, run))
        } else if rest[0] == b'"' {
            (1, find(rest, 1, b"\""))
        } else if rest.starts_with("“".as_bytes()) {
            ("“".len(), find(rest, "“".len(), "”".as_bytes()))
        } else {
            (1, None)
        };
        match end {
            Some(end) => {
                mask(&mut paragraph[index..index + end]);
                index += end;
            }
            None => index += length,
        }
    }
}

/// The end of the backtick run that closes a code span opened with `run` ticks.
fn closing_backticks(span: &[u8], run: usize) -> Option<usize> {
    let mut index = run;
    while index < span.len() {
        let length = span[index..].iter().take_while(|byte| **byte == b'`').count();
        if length == run {
            return Some(index + run);
        }
        index += length.max(1);
    }
    None
}

/// The end of the first `needle` at or after `from`.
fn find(haystack: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    haystack[from..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|position| from + position + needle.len())
}

fn mask(bytes: &mut [u8]) {
    for byte in bytes.iter_mut().filter(|byte| **byte != b'\n') {
        *byte = MASK;
    }
}

struct References {
    /// An identifier opening the text, behind any link, code or emphasis marks.
    leading: Regex,
    /// A quoted work title opening the text.
    title: Regex,
    /// An identifier anywhere in a parenthetical or appositive.
    contained: Regex,
}

impl References {
    fn new() -> Self {
        Self {
            leading: Regex::new(
                r"(?i)^[`\[*_]*(?:PR\s*[`\[*_]*#\d+|#\d+|(?:commits?\s+[`\[*_]*)?[0-9a-f]{7,40}(?:\b|_))",
            )
            .expect("static regex"),
            title: Regex::new(r#"^[\[*_]*["“][^"”\n]+["”]"#).expect("static regex"),
            contained: Regex::new(
                r"(?i)(?:\bPR\s*[`\[*_]*#\d+|(?:^|[\s(\[`*])#\d+|\bcommits?\s+[`\[*_]*[0-9a-f]{7,40}(?:\b|_)|(?P<bare>\b[0-9a-f]{7,40}\b))",
            )
            .expect("static regex"),
        }
    }

    /// Whether `rest`, the text right after a label, identifies the change.
    fn follow(&self, rest: &str) -> bool {
        let rest = skip_emphasis(rest);
        if rest.starts_with('(') {
            return self.within(clause(rest));
        }
        if let Some(appositive) = rest.strip_prefix([',', ':', '—', '–', '-']) {
            let appositive = skip_emphasis(appositive);
            return self.within(clause(appositive));
        }
        let rest = ["in ", "from ", "of "]
            .iter()
            .find_map(|word| rest.strip_prefix(word))
            .map_or(rest, str::trim_start);
        self.leading.is_match(rest) || self.title.is_match(rest)
    }

    fn within(&self, clause: &str) -> bool {
        let inner = clause.strip_prefix('(').unwrap_or(clause);
        self.title.is_match(inner)
            || self.contained.captures_iter(clause).any(|found| {
                // A bare run of hex letters can be an ordinary word.
                found
                    .name("bare")
                    .is_none_or(|bare| bare.as_str().bytes().any(|byte| byte.is_ascii_digit()))
            })
    }
}

fn skip_emphasis(text: &str) -> &str {
    text.trim_start()
        .trim_start_matches("**")
        .trim_start_matches("__")
        .trim_start()
}

/// The parenthetical `text` opens with, or else its first appositive: up to the
/// punctuation that closes it. Never leaves the paragraph.
fn clause(text: &str) -> &str {
    let text = text.split("\n\n").next().unwrap_or(text);
    let parenthetical = text.starts_with('(');
    let mut depth = 0_u32;
    for (index, character) in text.char_indices() {
        let next = &text[index + character.len_utf8()..];
        match character {
            '(' | '[' => depth += 1,
            ')' | ']' => {
                depth = depth.saturating_sub(1);
                if parenthetical && depth == 0 {
                    return &text[..=index];
                }
            }
            ',' | ';' | '—' | '–' if !parenthetical && depth == 0 => return &text[..index],
            '.' | '!' | '?' if !parenthetical && depth == 0 && next.chars().next().is_none_or(char::is_whitespace) => {
                return &text[..index];
            }
            _ => {}
        }
    }
    text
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

    #[test]
    fn accepts_every_concrete_reference_shape() {
        for text in [
            "The review-fix revision (commit [`9876fed`](https://github.com/acme/widget/commit/9876fed)) asserts it.",
            "The review revision ([commit 9876fed](https://github.com/acme/widget/commit/9876fed)) asserts it.",
            "The original change ([`abc1234`](https://github.com/acme/widget/commit/abc1234)) fixes timing.",
            "The original change (PR [#5159](https://github.com/spinyfin/mono/pull/5159)) fixes timing.",
            "The original change ([#5159](https://github.com/spinyfin/mono/pull/5159)) fixes timing.",
            "The original change (`commits abc1234..def5678`) fixes timing.",
            "The original change (the PR's first push, commits abc1234..def5678) fixes timing.",
            "The original change in PR #5159 fixes timing.",
        ] {
            assert!(validate(text).is_empty(), "{text}");
        }
    }

    #[test]
    fn rejects_a_reference_outside_the_parenthetical_or_appositive() {
        for text in [
            "The original change (which fixes timing). See PR #5159.",
            "The original change, which fixes timing, predates PR #5159.",
            "The original change.\n\nPR #5159 is related.",
        ] {
            assert_eq!(validate(text).len(), 1, "{text}");
        }
    }

    #[test]
    fn ignores_labels_in_quoted_text() {
        for text in [
            "```rust\n// the original change\n```",
            "~~~~\n```\nthe parent task\n~~~~",
            "> ```\n> the prior run\n> ```",
            "Rejects `the original change` as vague.",
            "Rejects ``a ` and the parent task`` as vague.",
            "Rejects \"the original change\" and \"the parent task\".",
            "Rejects “the previous run” as vague.",
        ] {
            assert!(validate(text).is_empty(), "{text}");
        }
        assert_eq!(
            validate("```\nquoted\n```\nThe original change fixes `timing`.").len(),
            1
        );
        assert_eq!(
            validate("A 5\" gap.\n\nThe original change fixes a \"timing\" bug.").len(),
            1
        );
    }

    const OBSERVED_COMPARISON: &str = "The original \"Launch Codex coordinator and research agents without routine permission prompts\" change (observed comparison f54beb0984a01edb7d5b91fd3afd2dc4ca67e080..46635021ef4f4b3df4cfa1bdbec4adc7dcb08f55) gives coordinators and fresh research children network and workspace/temporary-file access.";
    const OBSERVED_HEADS: &str = "The current history adds consent and credential protection in f00cfc6cf8e048a1e21b6d944aef1f84d4475e8d; wrapper, nested-shell and bundled-flag handling plus mid-launch flag coverage in ff07958f1b52dc5ce032181b23365f738c012255; and substitution/eval inspection in c5ae4d51d35f188ce36fdd66f03e508a0929d4c5. Earlier observed heads are not established as an additive sequence.";
    const SHORT_LINKS: &str = "The original \"Launch Codex coordinator and research agents without routine permission prompts\" change ([4663502](https://github.com/spinyfin/mono/commit/46635021ef4f4b3df4cfa1bdbec4adc7dcb08f55)) gives coordinators and fresh research children network and workspace/temporary-file access. The current history adds consent and credential protection in [f00cfc6](https://github.com/spinyfin/mono/commit/f00cfc6cf8e048a1e21b6d944aef1f84d4475e8d); wrapper, nested-shell and bundled-flag handling plus mid-launch flag coverage in [ff07958](https://github.com/spinyfin/mono/commit/ff07958f1b52dc5ce032181b23365f738c012255); and substitution/eval inspection in [c5ae4d5](https://github.com/spinyfin/mono/commit/c5ae4d51d35f188ce36fdd66f03e508a0929d4c5).";

    #[test]
    fn rejects_full_hashes_and_capture_wording_from_the_quoted_passages() {
        let comparison = validate(OBSERVED_COMPARISON);
        assert!(
            comparison
                .iter()
                .any(|issue| matches!(issue, GuideValidationIssue::CaptureWording { phrase } if phrase.eq_ignore_ascii_case("observed comparison"))),
            "{comparison:?}"
        );
        assert!(
            comparison
                .iter()
                .any(|issue| matches!(issue, GuideValidationIssue::BareCommitHash { .. })),
            "{comparison:?}"
        );
        let heads = validate(OBSERVED_HEADS);
        assert!(
            heads
                .iter()
                .any(|issue| matches!(issue, GuideValidationIssue::BareCommitHash { .. })),
            "{heads:?}"
        );
        assert!(
            heads
                .iter()
                .any(|issue| matches!(issue, GuideValidationIssue::CaptureWording { phrase } if phrase.eq_ignore_ascii_case("observed heads"))),
            "{heads:?}"
        );
        assert!(
            heads.iter().any(|issue| matches!(
                issue,
                GuideValidationIssue::CaptureWording { phrase }
                    if phrase.to_ascii_lowercase().contains("not established as an additive sequence")
            )),
            "{heads:?}"
        );
        assert!(
            heads.iter().any(|issue| matches!(
                issue,
                GuideValidationIssue::CaptureWording { phrase }
                    if phrase.eq_ignore_ascii_case("additive sequence")
            )),
            "{heads:?}"
        );
    }

    #[test]
    fn capture_wording_matches_wrapped_leaked_phrases() {
        let wrapped = "The original change (observed\ncomparison abc1234..def5678) landed first.";
        assert!(
            validate(wrapped).iter().any(|issue| matches!(
                issue,
                GuideValidationIssue::CaptureWording { phrase }
                    if phrase.to_ascii_lowercase().contains("observed")
            )),
            "{:?}",
            validate(wrapped)
        );
        let sequence = "Heads are not\nestablished as an additive\nsequence.";
        assert!(
            validate(sequence).iter().any(|issue| matches!(
                issue,
                GuideValidationIssue::CaptureWording { phrase }
                    if phrase.to_ascii_lowercase().contains("additive")
            )),
            "{:?}",
            validate(sequence)
        );
    }

    #[test]
    fn capture_wording_ignores_quoted_merge_base_and_ordinary_not_established() {
        for text in [
            "```\nmerge base\n```",
            "The helper takes the `merge base` SHA.",
            "The trigger is not established by the PR commits.",
            "This PR updates merge base computation.",
        ] {
            assert!(validate(text).is_empty(), "{text}: {:?}", validate(text));
        }
        assert!(!validate("Checked against merge base abc1234.").is_empty());
        assert!(!validate("The relationship to the previous head is not established.").is_empty());
    }

    #[test]
    fn accepts_the_same_changes_described_with_short_commit_links() {
        assert!(validate(SHORT_LINKS).is_empty(), "{:?}", validate(SHORT_LINKS));
    }

    #[test]
    fn a_full_hash_inside_a_permalink_is_not_bare() {
        let permalink = "See [the helper](https://github.com/acme/widget/blob/f54beb0984a01edb7d5b91fd3afd2dc4ca67e080/src/retry.rs#L1-L2).";
        assert!(validate(permalink).is_empty(), "{:?}", validate(permalink));
    }
}
