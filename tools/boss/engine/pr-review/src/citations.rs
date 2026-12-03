//! Matching resolution evidence against concrete citations.
use boss_pr_reference::scan_pr_citations;

/// Whether every reference in the rationale is supported by evidence.
pub fn evidence_matches_resolution_rationale(evidence: &str, rationale: &str) -> bool {
    unmatched_resolution_citations(evidence, rationale).is_empty()
}

/// Missing references, formatted for an actionable refusal. With no references,
/// evidence must quote the entire rationale (ignoring case and whitespace).
pub fn unmatched_resolution_citations(evidence: &str, rationale: &str) -> Vec<String> {
    let required_prs = scan_pr_citations(rationale);
    let evidence_prs = scan_pr_citations(evidence);
    let required_files = file_line_citations(rationale);
    let evidence_files = file_line_citations(evidence);
    let required_shas = sha_citations(rationale);
    let evidence_shas = sha_citations(evidence);
    if required_prs.is_empty() && required_files.is_empty() && required_shas.is_empty() {
        let normalize = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
        let quote = normalize(rationale);
        return if !quote.is_empty() && normalize(evidence).contains(&quote) {
            vec![]
        } else {
            vec![format!("quote the complete rationale: `{}`", rationale.trim())]
        };
    }
    let mut missing: Vec<String> = required_prs
        .iter()
        .filter(|required| !evidence_prs.iter().any(|found| required.matches(found)))
        .map(|reference| reference.label())
        .collect();
    missing.extend(
        required_files
            .into_iter()
            .filter(|cite| !evidence_files.iter().any(|found| same_file_line(cite, found))),
    );
    missing.extend(required_shas.into_iter().filter(|cite| {
        !evidence_shas
            .iter()
            .any(|found| cite.starts_with(found) || found.starts_with(cite))
    }));
    missing.sort();
    missing.dedup();
    missing
}

fn same_file_line(left: &str, right: &str) -> bool {
    let Some((left_path, left_line)) = left.rsplit_once(':') else {
        return false;
    };
    let Some((right_path, right_line)) = right.rsplit_once(':') else {
        return false;
    };
    let suffix_path = |long: &str, short: &str| long.strip_suffix(short).is_some_and(|prefix| prefix.ends_with('/'));
    left_line.trim_start_matches('0') == right_line.trim_start_matches('0')
        && (left_path == right_path || suffix_path(left_path, right_path) || suffix_path(right_path, left_path))
}

/// Extract file and line references, including paths without an extension.
pub fn file_line_citations(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b':' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            let mut line_end = i + 1;
            while line_end < bytes.len() && bytes[line_end].is_ascii_digit() {
                line_end += 1;
            }
            let mut start = i;
            while start > 0 {
                let prev = bytes[start - 1];
                if prev.is_ascii_alphanumeric() || matches!(prev, b'.' | b'_' | b'-' | b'/') {
                    start -= 1;
                } else {
                    break;
                }
            }
            let path = &text[start..i];
            if (path.contains('.') || path.contains('/')) && path.chars().any(|c| c.is_ascii_alphabetic()) {
                out.push(format!("{path}:{}", &text[i + 1..line_end]));
            }
            i = line_end;
            continue;
        }
        i += 1;
    }
    out
}

fn sha_citations(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for token in text.split(|c: char| !c.is_alphanumeric() && c != '_') {
        if (7..=40).contains(&token.len())
            && token.bytes().any(|b| b.is_ascii_alphabetic())
            && token.bytes().any(|b| b.is_ascii_digit())
            && token.bytes().all(|b| b.is_ascii_hexdigit())
        {
            out.push(token.to_ascii_lowercase());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_words_do_not_require_sha_evidence() {
        for word in ["feedback", "review_feedback", "add_feedback", "defaced", "effaced"] {
            assert!(evidence_matches_resolution_rationale(
                "Deferred to mono#4200, see docs/plan.md:12",
                &format!("Deferred per {word}; tracked in mono#4200")
            ));
        }
        assert_eq!(
            unmatched_resolution_citations("mono#4200", "commit abc1234; mono#4200"),
            ["abc1234"]
        );
        assert!(evidence_matches_resolution_rationale(
            "commit ABC1234",
            "commit abc1234"
        ));
        assert!(evidence_matches_resolution_rationale("abc12345", "commit abc1234"));
        assert!(evidence_matches_resolution_rationale(
            "abc1234567890123456789012345678901234567",
            "commit abc1234"
        ));
        assert!(evidence_matches_resolution_rationale("abc1234", "commit abc12345"));
        assert!(!evidence_matches_resolution_rationale("abd1234", "commit abc1234"));
    }

    #[test]
    fn pr_forms_match_symmetrically_with_exact_numbers_and_qualifiers() {
        let forms = [
            "https://github.com/spinyfin/mono/pull/3780",
            "spinyfin/mono#3780",
            "spinyfin/mono #3780",
            "mono#3780",
            "PR #3780",
            "#3780",
            "https://github.com/spinyfin/mono/issues/3780",
            "http://github.com/spinyfin/mono/issue/3780",
            "github.com/spinyfin/mono/pull/3780",
            "<https://github.com/spinyfin/mono/pull/3780>",
        ];
        for rationale in forms {
            for evidence in forms {
                assert!(
                    evidence_matches_resolution_rationale(evidence, rationale),
                    "{evidence} vs {rationale}"
                );
            }
            assert!(!evidence_matches_resolution_rationale("mono#37800", rationale));
            assert!(!evidence_matches_resolution_rationale(
                "src/lib.rs:1",
                &format!("{rationale}; src/lib.rs:1")
            ));
            assert!(evidence_matches_resolution_rationale(
                "Landed in <https://github.com/spinyfin/mono/pull/3780>; see src/lib.rs:1",
                rationale
            ));
            assert!(!evidence_matches_resolution_rationale(
                "already landed in an earlier change, src/foo.rs:1",
                &format!("Already landed in {rationale}")
            ));
        }
        assert!(!evidence_matches_resolution_rationale(
            "other/repo#3780",
            "spinyfin/mono#3780"
        ));
        assert!(!evidence_matches_resolution_rationale(
            "other/mono#3780",
            "spinyfin/mono#3780"
        ));
    }

    #[test]
    fn file_lines_and_missing_citations_are_specific() {
        assert!(evidence_matches_resolution_rationale(
            "see a/b/foo:12",
            "implemented at a/b/foo:12"
        ));
        assert_eq!(
            unmatched_resolution_citations("mono#4200; a/b/foo:123", "mono#4200; a/b/foo:12; commit abc1234"),
            ["a/b/foo:12", "abc1234"]
        );
        for short in ["types.rs:419", "src/types.rs:419"] {
            assert!(evidence_matches_resolution_rationale(
                "tools/boss/engine/pr-review/src/types.rs:419",
                short
            ));
        }
        assert!(!evidence_matches_resolution_rationale("src/foo.rs:120", "foo.rs:12"));
        assert!(!evidence_matches_resolution_rationale("src/notfoo.rs:12", "foo.rs:12"));
        assert!(file_line_citations("10:30 and 1:2").is_empty());
        assert!(!evidence_matches_resolution_rationale(
            "the PR description already records the gap as intentionally deferred",
            "intentionally deferred; the PR description already records the gap"
        ));
        assert!(!evidence_matches_resolution_rationale(
            "out of scope",
            "out of scope because the API was removed"
        ));
        assert_eq!(
            unmatched_resolution_citations("intentionally", "intentionally excluded"),
            ["quote the complete rationale: `intentionally excluded`"]
        );
    }
}
