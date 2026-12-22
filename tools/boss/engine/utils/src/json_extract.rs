//! Shared, low-level helpers for cleaning up and extracting from an LLM's
//! text reply.
//!
//! The bulk is string/escape-aware balanced-JSON-object extraction, used by
//! any call site that has to pull a `{...}` object out of an LLM reply that
//! may be wrapped in prose or a markdown fence. Originally lived only in
//! `pr_review.rs`; lifted here so classifiers (and any future caller) share
//! the same brace-narrowing pass instead of a second, weaker
//! `find('{')`/`rfind('}')` implementation that mis-bounds on a `}` inside a
//! string value or trailing prose. [`extract_json_object`] is the fence-strip
//! plus that scan, so comment-classifier and coordinator-thread-classifier
//! do not each copy the ` ```json ` prefix/suffix walk.
//!
//! It also hosts [`strip_wrapping_quotes`], the tiny prelude both worker
//! summarizers (`pane_summary` and `live_status` in `boss_engine`) run over
//! a model reply before their post-processing diverges.

/// Trim a model reply and strip any surrounding quote/backtick characters
/// plus a trailing period, returning the inner slice.
///
/// Models routinely wrap a short phrase in quotes or backticks and tack on a
/// period (`"fixing the scraper."`), none of which belongs in a UI label.
/// Both `pane_summary::clean_summary` and
/// `live_status::clean_summary` (in `boss_engine`) begin with this identical pass and
/// then diverge (pane word-clamps and strips a leading `is `; live_status
/// redacts), so the shared prelude lives here as one helper.
pub fn strip_wrapping_quotes(raw: &str) -> &str {
    raw.trim()
        .trim_start_matches(['"', '\'', '`'])
        .trim_end_matches(['"', '\'', '`', '.'])
        .trim()
}

/// Given a string starting with `{`, return the slice covering the balanced
/// `{…}` object (handling nested braces and string literals). Returns `None`
/// if the input doesn't start with `{` or the braces are unbalanced.
pub fn extract_balanced_object(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'{') {
        return None;
    }
    let mut depth: usize = 0;
    let mut in_string = false;
    let mut escape_next = false;
    for (i, &b) in bytes.iter().enumerate() {
        if escape_next {
            escape_next = false;
            continue;
        }
        if in_string {
            match b {
                b'\\' => escape_next = true,
                b'"' => in_string = false,
                _ => {}
            }
        } else {
            match b {
                b'"' => in_string = true,
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(&s[..=i]);
                    }
                }
                _ => {}
            }
        }
    }
    None
}

/// Scan `s` for the first balanced `{…}` object at any starting offset
/// (string/escape-aware via [`extract_balanced_object`]). Unlike that
/// function, the input need not itself start with `{` — this walks forward
/// looking for the first `{` that yields a balanced object.
pub fn find_first_balanced_object(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{'
            && let Some(obj) = extract_balanced_object(&s[i..])
        {
            return Some(obj);
        }
        i += 1;
    }
    None
}

/// Strip an optional leading/trailing markdown fence from a model reply, then
/// return the first balanced `{…}` object (or the remaining text if none is
/// found).
///
/// The prompt asks for a bare object, but smaller models sometimes wrap the
/// reply in a ` ```json ` / ` ``` ` fence anyway, or sandwich it in prose.
/// Callers that need to reject an empty reply should check that before calling
/// this; an empty input yields an empty slice.
pub fn extract_json_object(text: &str) -> &str {
    let text = text.trim();
    let fenced = text
        .strip_prefix("```json")
        .or_else(|| text.strip_prefix("```"))
        .map(str::trim_start)
        .and_then(|rest| rest.strip_suffix("```"))
        .map(str::trim);
    let candidate = fenced.unwrap_or(text);
    find_first_balanced_object(candidate).unwrap_or(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_wrapping_quotes_trims_quotes_backticks_and_trailing_period() {
        // The exact byte-for-byte prelude both summarizers rely on:
        // outer whitespace, wrapping quote/backtick, and a trailing period
        // all come off; interior characters are untouched.
        assert_eq!(
            strip_wrapping_quotes("  \"fixing the scraper.\"  "),
            "fixing the scraper"
        );
        assert_eq!(strip_wrapping_quotes("`running bazel build`"), "running bazel build");
        assert_eq!(strip_wrapping_quotes("'reading the config'"), "reading the config");
        // No wrapping to strip — returned unchanged after the trim.
        assert_eq!(strip_wrapping_quotes("editing card layout"), "editing card layout");
        // Empty / whitespace-only collapses to empty.
        assert_eq!(strip_wrapping_quotes("   "), "");
    }

    #[test]
    fn extract_balanced_object_handles_nested_braces_and_strings() {
        let s = r#"{"a": {"b": 1}, "c": "}"}"#;
        assert_eq!(extract_balanced_object(s), Some(s));
    }

    #[test]
    fn extract_balanced_object_ignores_a_brace_inside_a_string() {
        let s = r#"{"note": "${NOTES_FILE}"}"#;
        assert_eq!(extract_balanced_object(s), Some(s));
    }

    #[test]
    fn extract_balanced_object_rejects_input_not_starting_with_brace() {
        assert_eq!(extract_balanced_object("not json"), None);
    }

    #[test]
    fn find_first_balanced_object_skips_leading_prose() {
        let s = r#"Here's the result: {"intent": "question"} thanks"#;
        assert_eq!(find_first_balanced_object(s), Some(r#"{"intent": "question"}"#));
    }

    #[test]
    fn find_first_balanced_object_returns_none_without_braces() {
        assert_eq!(find_first_balanced_object("no braces here"), None);
    }

    #[test]
    fn find_first_balanced_object_recovers_after_unbalanced_first_brace() {
        // The first `{` opens an object that never closes (its inner `{"k": 1}`
        // balances back to depth 1, then the input ends), so extraction from
        // offset 0 fails. The scan must keep walking and return the *later*
        // balanced object rather than giving up with None.
        let s = r#"{ oops {"k": 1}"#;
        assert_eq!(find_first_balanced_object(s), Some(r#"{"k": 1}"#));
    }

    #[test]
    fn extract_balanced_object_returns_none_on_missing_closing_brace() {
        assert_eq!(extract_balanced_object(r#"{"a": 1"#), None);
    }

    #[test]
    fn find_first_balanced_object_returns_none_on_missing_closing_brace() {
        assert_eq!(find_first_balanced_object(r#"prefix {"a": 1"#), None);
    }

    #[test]
    fn extract_balanced_object_returns_none_on_unterminated_string() {
        // The `}` that would close the object never appears because the string
        // literal is never closed, so every subsequent byte is consumed as
        // string content and the object stays open.
        assert_eq!(extract_balanced_object(r#"{"a": "oops"#), None);
    }

    #[test]
    fn find_first_balanced_object_returns_none_on_unterminated_string() {
        assert_eq!(find_first_balanced_object(r#"reply: {"a": "oops"#), None);
    }

    #[test]
    fn extract_balanced_object_handles_brace_inside_string_at_start() {
        // The very first content after `{` is a string whose value opens with a
        // `{`; that brace must not increment depth.
        let s = r#"{"tmpl": "{unresolved}", "ok": true}"#;
        assert_eq!(extract_balanced_object(s), Some(s));
    }

    #[test]
    fn extract_balanced_object_closes_after_inner_strings_containing_braces() {
        // Nested object whose inner string values contain unbalanced braces;
        // the outer object must still close at the correct terminal `}` and the
        // returned slice must stop there, dropping trailing prose.
        let s = r#"{"outer": {"a": "{{", "b": "}}"}} trailing"#;
        assert_eq!(extract_balanced_object(s), Some(r#"{"outer": {"a": "{{", "b": "}}"}}"#));
    }

    #[test]
    fn extract_json_object_strips_json_and_bare_fences_and_prose() {
        assert_eq!(
            extract_json_object("```json\n{\"action\":\"none\"}\n```"),
            r#"{"action":"none"}"#
        );
        assert_eq!(
            extract_json_object("```\n{\"action\":\"none\"}\n```"),
            r#"{"action":"none"}"#
        );
        assert_eq!(
            extract_json_object("Here you go: {\"action\":\"none\"} Hope that helps!"),
            r#"{"action":"none"}"#
        );
        assert_eq!(extract_json_object("not json"), "not json");
        assert_eq!(extract_json_object("   "), "");
    }
}
