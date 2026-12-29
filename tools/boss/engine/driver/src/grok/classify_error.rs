//! Grok/xAI error classification for [`crate::AgentDriver::classify_error`]
//! (design T-13). Must not route through
//! `boss_engine_transient_error::classify_claude_error` — Grok's error
//! taxonomy is xAI-owned and, per its own bundled docs, only partially
//! overlaps with Claude Code's.
//!
//! ## Ground truth
//!
//! Grok's bundled CLI documentation (`~/.grok/docs/user-guide/10-hooks.md`,
//! shipped alongside the `grok` binary) documents the exact classification
//! vocabulary its `StopFailure` hook emits:
//!
//! > the emitted set is Claude Code's vocabulary — `rate_limit`,
//! > `authentication_failed`, `invalid_request`, `server_error`,
//! > `max_output_tokens`, `unknown`. grok emits a subset: capacity errors
//! > (503/529) fold into `rate_limit` as in Claude, and `billing_error` is
//! > never emitted (no signal).
//!
//! `StopFailure` is wired in `GROK_HOOK_EVENTS` (`grok/hooks.rs`) and drives
//! the provider-limit requeue path when a live session reports quota
//! exhaustion (falling back to the visible pane dialog when `errorDetails`
//! lacks quota wording). What remains unverified is the exact live
//! `StopFailure` payload format emitted for Grok's weekly-limit dialog, since
//! no real capture has been observed yet. Consequently Grok still has no
//! fatal-path transcript error source: `extract_error_from_transcript` returns
//! `None` (the ACP stream carries no error record) and `last_error_lines`
//! keeps its `None` default (no private error log). Only the alive path (error
//! text captured by transient recovery), the wired `StopFailure` hook, and the
//! visible pane dialog are classified. See the turn-end-recovery module for
//! the same caution applied to `events.jsonl`. The categories above are still
//! the right vocabulary for classifying whatever raw error text Grok's own
//! error rendering surfaces elsewhere (the transcript, a rendered error line),
//! because they are xAI's own documented taxonomy for exactly this failure
//! population — not a guess imported from Claude's classifier.
//!
//! ## Classification rules
//!
//! - [`WorkerErrorClass::Transient`] — `rate_limit` / `server_error`
//!   (Grok folds 503/529 into `rate_limit`, matching Claude's treatment of
//!   overload as retryable), plus generic transport-level failures
//!   (connection reset, timeout, DNS) that are provider-agnostic.
//! - [`WorkerErrorClass::Permanent`] — `authentication_failed`,
//!   `invalid_request`, `max_output_tokens` (a deterministic limit on the
//!   same request; retrying reproduces it, unlike a transient capacity
//!   error). No `billing_error` markers: Grok's own docs say it never emits
//!   one, so matching for it here would be speculative.
//! - [`WorkerErrorClass::Indeterminate`] — anything else, including Grok's
//!   own `unknown` bucket. Gets the same bounded retry budget as
//!   `Transient` (see `boss_engine_transient_error::RecoveryPolicy`).

use crate::WorkerErrorClass;

/// Substrings (matched against a lowercased, space-padded haystack) marking
/// a **permanent**, non-retryable failure: xAI's `authentication_failed`,
/// `invalid_request`, and `max_output_tokens` `StopFailure` classes, plus
/// their common HTTP/prose renderings.
const PERMANENT_MARKERS: &[&str] = &[
    "authentication_failed",
    "authentication failed",
    "invalid api key",
    "invalid x-api-key",
    "x-api-key",
    "unauthorized",
    " 401 ",
    "http 401",
    "error code: 401",
    "invalid_request",
    "invalid request",
    " 400 ",
    " 404 ",
    "http 400",
    "http 404",
    "error code: 400",
    "error code: 404",
    "model not found",
    "max_output_tokens",
    "maximum output tokens",
    "max output tokens",
    "context window",
    "context_length_exceeded",
    "prompt is too long",
];

/// Substrings marking a **transient**, retryable failure: xAI's
/// `server_error` `StopFailure` class and 5xx/529 capacity errors, plus
/// generic transport-level errors. `rate_limit` / 429 wording never reaches
/// this list: `extract_grok_provider_limit` claims it first.
const TRANSIENT_MARKERS: &[&str] = &[
    "server_error",
    " 500 ",
    " 502 ",
    " 503 ",
    " 504 ",
    " 529 ",
    "http 500",
    "http 502",
    "http 503",
    "http 504",
    "http 529",
    "error code: 500",
    "error code: 502",
    "error code: 503",
    "error code: 504",
    "error code: 529",
    "overloaded",
    "internal server error",
    "service unavailable",
    "bad gateway",
    "gateway timeout",
    // Transport / connection — provider-agnostic, same signatures Claude's
    // classifier treats as transient sleep/wake or network-blip artifacts.
    "socket connection was closed",
    "socket hang up",
    "connection reset",
    "econnreset",
    "connection refused",
    "econnrefused",
    "unable to connect",
    "network is unreachable",
    "enetunreach",
    "no route to host",
    "ehostunreach",
    "getaddrinfo",
    "enotfound",
    "name resolution",
    "broken pipe",
    "epipe",
    "unexpected eof",
    "stream error",
    "request timed out",
    "timed out",
    "timeout",
    "etimedout",
    "deadline exceeded",
];

/// Extract a provider quota or rate-limit signal from Grok error text.
///
/// Grok 1.0.70's bundled hooks guide documents `StopFailure` class
/// `rate_limit` with `errorDetails`. Account-window wording
/// (`usage_limit_reached`, `usage_pool_exhausted`, "You hit your weekly
/// limit.") is quota exhaustion; a bare `rate_limit` / 429 stays a
/// short-window rate limit.
pub fn extract_grok_provider_limit(text: &str, now_epoch_s: i64) -> Option<crate::ProviderLimitSignal> {
    use crate::provider_limit::{ProviderLimitKind, contains_any, has_status_token, signal_from_text};
    let lower = text.to_ascii_lowercase();
    if contains_any(
        &lower,
        &[
            "usage_limit_reached",
            "usage_pool_exhausted",
            "you hit your weekly limit",
            "you've hit your weekly limit",
            "you have hit your weekly limit",
            "weekly limit",
        ],
    ) {
        return Some(signal_from_text(ProviderLimitKind::QuotaExhausted, text, now_epoch_s));
    }
    if contains_any(&lower, &["rate_limit", "rate limit", "too many requests"])
        || has_status_token(&lower, "429")
        || lower.contains("http 429")
    {
        return Some(signal_from_text(ProviderLimitKind::RateLimit, text, now_epoch_s));
    }
    None
}

const GROK_PANE_TAIL_WINDOW_LINES: usize = 20;

const EXPLICIT_PANE_LIMIT_MARKERS: &[&str] = &[
    "you hit your weekly limit",
    "you've hit your weekly limit",
    "you have hit your weekly limit",
    "usage_limit_reached",
    "usage_pool_exhausted",
];

const PANE_LIMIT_CHOICE_MARKERS: &[&str] = &["buy more credits", "buy credits", "try again"];

const CHOICE_PAIRED_PANE_LIMIT_MARKERS: &[&str] = &["weekly limit", "usage limit"];

fn strip_grok_choice_prefix(s: &str) -> (&str, bool) {
    let mut rest = s.trim_start();
    let mut had_prefix = false;
    // Optional leading option number (e.g. "1 ", "2. ", "1) ").
    let digit_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digit_len > 0 {
        let after_digits = rest[digit_len..].trim_start_matches(['.', ')']);
        if after_digits.starts_with(char::is_whitespace) {
            rest = after_digits.trim_start();
            had_prefix = true;
        }
    }
    // Optional radio glyph: "(●)", "(○)", "●", "○".
    if let Some(after_radio) = rest
        .strip_prefix("(●)")
        .or_else(|| rest.strip_prefix("(○)"))
        .or_else(|| rest.strip_prefix('●'))
        .or_else(|| rest.strip_prefix('○'))
    {
        rest = after_radio.trim_start();
        had_prefix = true;
    }
    (rest, had_prefix)
}

fn has_grok_choice_suffix(rest: &str, had_choice_prefix: bool) -> bool {
    if rest.is_empty() {
        return true;
    }
    if had_choice_prefix {
        return rest.starts_with(char::is_whitespace);
    }
    if let Some(after_ws) = rest.strip_prefix("  ") {
        return !after_ws.trim().is_empty();
    }
    let Some(first) = rest.chars().next() else {
        return true;
    };
    if !first.is_whitespace() {
        return false;
    }
    let trailing = rest.trim_start();
    trailing.starts_with(['(', '[', '│', '┃', '║', '|', '·', '—', '–', '-', ':']) || trailing == "later"
}

fn is_grok_dialog_choice_label(after_prompt: &str) -> bool {
    let cleaned = clean_grok_dialog_line(after_prompt).to_ascii_lowercase();
    let (label, had_choice_prefix) = strip_grok_choice_prefix(&cleaned);
    PANE_LIMIT_CHOICE_MARKERS.iter().any(|marker| {
        label
            .strip_prefix(marker)
            .is_some_and(|rest| has_grok_choice_suffix(rest, had_choice_prefix))
    })
}

fn is_grok_boxed_composer_start(line: &str) -> bool {
    let Some(rest) = line.strip_prefix(['│', '┃', '║', '|']) else {
        return false;
    };
    let Some(after_prompt) = rest.trim_start().strip_prefix('❯') else {
        return false;
    };
    !is_grok_dialog_choice_label(after_prompt)
}

fn is_grok_box_bottom_border(line: &str) -> bool {
    line.starts_with(['╰', '└', '┗'])
}

fn clean_grok_dialog_line(line: &str) -> &str {
    const TRIM_CHARS: &[char] = &[
        '╭', '╮', '╰', '╯', '┌', '┐', '└', '┘', '│', '┃', '║', '|', '─', '━', ' ', '\t',
    ];
    line.trim_matches(TRIM_CHARS)
}

/// Extract a provider quota-exhaustion signal when Grok Build's interactive
/// usage-limit dialog owns the active bottom surface of the visible pane.
///
/// Under `--no-alt-screen`, Grok's live composer renders a boxed `│ ❯` prompt
/// closed by a `╰…╯` border on every idle and busy poll, while historical user
/// messages in scrollback render a bare `❯` without the box border. When a
/// modal dialog (such as `"You hit your weekly limit"` with choices to buy more
/// credits or try again) opens, it replaces that live composer at the bottom of
/// the screen. Scanning only below any closed `│ ❯` composer box (and refusing
/// active busy chrome such as `Ctrl+c:cancel` / `[stop]`) ensures assistant prose, file
/// reads, or test output above an active composer can never match as a dialog.
pub fn extract_grok_pane_provider_limit(pane_text: &str, now_epoch_s: i64) -> Option<crate::ProviderLimitSignal> {
    use crate::provider_limit::{ProviderLimitKind, contains_any, signal_from_text};

    let lines: Vec<&str> = pane_text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }

    let active_start = if let Some(composer_idx) = lines.iter().rposition(|line| is_grok_boxed_composer_start(line)) {
        let rel_close = lines[composer_idx + 1..]
            .iter()
            .position(|line| is_grok_box_bottom_border(line))?;
        composer_idx + 1 + rel_close + 1
    } else {
        lines.len().saturating_sub(GROK_PANE_TAIL_WINDOW_LINES)
    };
    if active_start >= lines.len() {
        return None;
    }

    let active = &lines[active_start..];
    if active.iter().any(|line| {
        ["Ctrl+c:cancel", "Esc:cancel", "[stop]"]
            .iter()
            .any(|busy| line.contains(busy))
    }) {
        return None;
    }

    let cleaned: Vec<&str> = active
        .iter()
        .map(|line| clean_grok_dialog_line(line))
        .filter(|line| !line.is_empty())
        .collect();
    if cleaned.is_empty() {
        return None;
    }

    let joined = cleaned.join("\n");
    let lower = joined.to_ascii_lowercase();
    let has_explicit = contains_any(&lower, EXPLICIT_PANE_LIMIT_MARKERS);
    let has_choices = contains_any(&lower, PANE_LIMIT_CHOICE_MARKERS);
    let has_choice_paired = has_choices && contains_any(&lower, CHOICE_PAIRED_PANE_LIMIT_MARKERS);
    if !has_explicit && !has_choice_paired {
        return None;
    }

    let mut signal = signal_from_text(ProviderLimitKind::QuotaExhausted, &joined, now_epoch_s);
    if let Some(headline) = cleaned.iter().copied().find(|line| {
        let l = line.to_ascii_lowercase();
        contains_any(&l, EXPLICIT_PANE_LIMIT_MARKERS) || contains_any(&l, CHOICE_PAIRED_PANE_LIMIT_MARKERS)
    }) {
        let redacted = crate::redact_diagnostic(headline);
        if !redacted.is_empty() {
            signal.provider_message = redacted;
        }
    }
    Some(signal)
}

/// Classify a raw Grok/xAI error string. See the module docs for the rule
/// set. Case-insensitive, substring-based; the haystack is space-padded so
/// a bare status code like `"500"` at the very start or end still matches
/// `" 500 "`.
pub fn classify_grok_error(text: &str) -> WorkerErrorClass {
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    if let Some(signal) = extract_grok_provider_limit(text, now) {
        return signal.worker_error_class(now);
    }
    let haystack = format!(" {} ", text.to_lowercase());
    // Permanent wins on overlap: never auto-retry an unambiguous
    // non-retryable failure just because the message also mentions
    // something that would otherwise read as transient.
    if PERMANENT_MARKERS.iter().any(|m| haystack.contains(m)) {
        return WorkerErrorClass::Permanent;
    }
    if TRANSIENT_MARKERS.iter().any(|m| haystack.contains(m)) {
        return WorkerErrorClass::Transient;
    }
    WorkerErrorClass::Indeterminate
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limit_and_server_error_and_folded_capacity_are_transient() {
        for s in [
            "rate_limit: too many requests",
            "HTTP 429 Too Many Requests",
            "server_error: internal server error",
            "Error code: 503 - service unavailable",
            "Error code: 529 - overloaded",
            "502 Bad Gateway",
            "Request timed out after 600s",
            "connection reset by peer (ECONNRESET)",
        ] {
            assert_eq!(
                classify_grok_error(s),
                WorkerErrorClass::Transient,
                "expected transient for: {s}"
            );
        }
    }

    #[test]
    fn network_blip_shapes_are_transient() {
        for s in [
            "Unable to connect to API (ConnectionRefused)",
            "connect ECONNREFUSED 127.0.0.1:443",
            "getaddrinfo ENOTFOUND api.x.ai",
            "Temporary failure in name resolution",
        ] {
            assert_eq!(
                classify_grok_error(s),
                WorkerErrorClass::Transient,
                "expected transient for: {s}"
            );
        }
    }

    #[test]
    fn authentication_invalid_request_and_max_output_tokens_are_permanent() {
        for s in [
            "authentication_failed: invalid x-api-key",
            "Error code: 401 - unauthorized",
            "invalid_request: messages.0 is invalid",
            "Error code: 400 - invalid_request",
            "max_output_tokens: response truncated at configured limit",
            "prompt is too long: 250000 tokens > 200000 maximum",
        ] {
            assert_eq!(
                classify_grok_error(s),
                WorkerErrorClass::Permanent,
                "expected permanent for: {s}"
            );
        }
    }

    #[test]
    fn unknown_text_is_indeterminate() {
        assert_eq!(
            classify_grok_error("something we have never seen"),
            WorkerErrorClass::Indeterminate
        );
        assert_eq!(classify_grok_error(""), WorkerErrorClass::Indeterminate);
        // Grok's own StopFailure "unknown" bucket text should not
        // accidentally match a Permanent/Transient marker.
        assert_eq!(classify_grok_error("unknown error"), WorkerErrorClass::Indeterminate);
    }

    #[test]
    fn permanent_wins_over_transient_on_overlap() {
        assert_eq!(
            classify_grok_error("authentication_failed after request timed out"),
            WorkerErrorClass::Permanent,
        );
    }

    #[test]
    fn does_not_match_speculative_billing_error() {
        // Grok's own docs say billing_error is never emitted (no signal).
        // A message mentioning "billing" with nothing else recognisable
        // must not be misclassified as Permanent by a marker we have no
        // evidence for.
        assert_eq!(
            classify_grok_error("billing question from support"),
            WorkerErrorClass::Indeterminate
        );
    }

    /// Template from grok 1.0.70's bundled hooks guide (`StopFailure`
    /// class `rate_limit` + `errorDetails`). Not a live capture.
    const GROK_WEEKLY_LIMIT: &str = "error=rate_limit errorDetails=You hit your weekly limit.";

    #[test]
    fn weekly_limit_is_quota_exhausted_with_no_reset() {
        let signal = extract_grok_provider_limit(GROK_WEEKLY_LIMIT, 0).expect("weekly-limit template");
        assert_eq!(signal.kind, crate::ProviderLimitKind::QuotaExhausted);
        assert_eq!(signal.reset_epoch_s, None);
        assert_eq!(classify_grok_error(GROK_WEEKLY_LIMIT), WorkerErrorClass::QuotaExhausted);
    }

    #[test]
    fn short_retry_after_rate_limit_stays_transient() {
        let text = "rate_limit: too many requests. Retry-After: 8s";
        let signal = extract_grok_provider_limit(text, 0).expect("rate-limit signal");
        assert_eq!(signal.kind, crate::ProviderLimitKind::RateLimit);
        assert_eq!(signal.retry_after_secs, Some(8));
        assert_eq!(classify_grok_error(text), WorkerErrorClass::Transient);
    }

    #[test]
    fn weekly_limit_dialog_in_pane_is_quota_exhausted() {
        let dialog = "\
            Worked for 14m\n\
            ╭──────────────────────────────────────────────╮\n\
            │ You hit your weekly limit                    │\n\
            │ 1 (●) Buy more credits                       │\n\
            │ 2 (○) Try again                              │\n\
            ╰──────────────────────────────────────────────╯\n\
            Shift+Tab:mode  │  Ctrl+.:shortcuts\n";
        let signal = extract_grok_pane_provider_limit(dialog, 1_000).expect("pane weekly-limit dialog");
        assert_eq!(signal.kind, crate::ProviderLimitKind::QuotaExhausted);
        assert_eq!(signal.provider_message, "You hit your weekly limit");
        assert_eq!(signal.worker_error_class(1_000), WorkerErrorClass::QuotaExhausted);

        let with_reset = "\
            You hit your weekly limit\n\
            Resets in 29h\n\
            ❯ Buy more credits\n\
              Try again\n";
        let reset_signal = extract_grok_pane_provider_limit(with_reset, 1_000).expect("pane dialog with reset");
        assert_eq!(reset_signal.kind, crate::ProviderLimitKind::QuotaExhausted);
        assert_eq!(reset_signal.provider_message, "You hit your weekly limit");
        assert_eq!(reset_signal.reset_epoch_s, Some(1_000 + 29 * 3600));
    }

    #[test]
    fn pane_limit_extractor_ignores_transcript_above_composer_or_busy_turn() {
        let idle_with_transcript_mention = "\
            Found string: \"You hit your weekly limit\"\n\
            1 (●) Buy more credits\n\
            2 (○) Try again\n\
            Worked for 19s\n\
            ╭─────────────────────────────────────────────╮\n\
            │ ❯                                           │\n\
            ╰──────────────────── Grok 4.6 (high) · always-approve ─╯\n\
            Shift+Tab:mode  │  Ctrl+.:shortcuts\n";
        assert_eq!(
            extract_grok_pane_provider_limit(idle_with_transcript_mention, 1_000),
            None
        );

        let multiline_composer = "\
            ╭─────────────────────────────────────────────╮\n\
            │ ❯ Fix the bug when Grok Build shows         │\n\
            │   \"You hit your weekly limit\" / Try again │\n\
            ╰──────────────────── Grok 4.6 (high) · always-approve ─╯\n\
            Shift+Tab:mode  │  Ctrl+.:shortcuts\n";
        assert_eq!(extract_grok_pane_provider_limit(multiline_composer, 1_000), None);

        let composer_draft_with_try_again = "\
            Found string: \"You hit your weekly limit\"\n\
            1 (●) Buy more credits\n\
            2 (○) Try again\n\
            ╭─────────────────────────────────────────────╮\n\
            │ ❯ Fix the bug when Grok says \"try again\"    │\n\
            ╰──────────────────── Grok 4.6 (high) · always-approve ─╯\n\
            Shift+Tab:mode  │  Ctrl+.:shortcuts\n";
        assert_eq!(
            extract_grok_pane_provider_limit(composer_draft_with_try_again, 1_000),
            None
        );

        let busy_turn = "\
            You hit your weekly limit\n\
            Shift+Tab:mode  │  Esc:cancel  │  Ctrl+.:shortcuts\n";
        assert_eq!(extract_grok_pane_provider_limit(busy_turn, 1_000), None);

        let approval_dialog = "\
            ›  Discover boss CLI and propose verbs\n\
            1 (○) Yes, and don't ask again for anything (always-approve mode)\n\
            2 (●) Yes, proceed\n\
            3 (○) No, reject (type to add feedback)\n";
        assert_eq!(extract_grok_pane_provider_limit(approval_dialog, 1_000), None);
    }

    #[test]
    fn boxed_choice_row_with_prompt_glyph_is_not_mistaken_for_composer() {
        let dialog = "\
            Worked for 14m\n\
            ╭──────────────────────────────────────────────╮\n\
            │ You hit your weekly limit                    │\n\
            │ ❯ Buy more credits                           │\n\
            │   Try again                                  │\n\
            ╰──────────────────────────────────────────────╯\n\
            Shift+Tab:mode  │  Ctrl+.:shortcuts\n";
        let signal = extract_grok_pane_provider_limit(dialog, 1_000).expect("boxed choice row must not hide dialog");
        assert_eq!(signal.kind, crate::ProviderLimitKind::QuotaExhausted);
        assert_eq!(signal.provider_message, "You hit your weekly limit");

        let numbered_radio = "\
            Worked for 14m\n\
            ╭──────────────────────────────────────────────╮\n\
            │ You hit your weekly limit                    │\n\
            │ ❯ 1 (●) Buy more credits                     │\n\
            │   2 (○) Try again                            │\n\
            ╰──────────────────────────────────────────────╯\n\
            Shift+Tab:mode  │  Ctrl+.:shortcuts\n";
        let signal =
            extract_grok_pane_provider_limit(numbered_radio, 1_000).expect("numbered radio row must not hide dialog");
        assert_eq!(signal.kind, crate::ProviderLimitKind::QuotaExhausted);
        assert_eq!(signal.provider_message, "You hit your weekly limit");

        let suffixed_parenthetical = "\
            Worked for 14m\n\
            ╭──────────────────────────────────────────────╮\n\
            │ You hit your weekly limit                    │\n\
            │ ❯ Buy more credits (recommended)             │\n\
            │   Try again later                            │\n\
            ╰──────────────────────────────────────────────╯\n\
            Shift+Tab:mode  │  Ctrl+.:shortcuts\n";
        let signal = extract_grok_pane_provider_limit(suffixed_parenthetical, 1_000)
            .expect("parenthetical-suffixed choice row must not hide dialog");
        assert_eq!(signal.kind, crate::ProviderLimitKind::QuotaExhausted);

        let suffixed_later = "\
            Worked for 14m\n\
            ╭──────────────────────────────────────────────╮\n\
            │ You hit your weekly limit                    │\n\
            │   Buy more credits                           │\n\
            │ ❯ Try again later                            │\n\
            ╰──────────────────────────────────────────────╯\n\
            Shift+Tab:mode  │  Ctrl+.:shortcuts\n";
        let signal = extract_grok_pane_provider_limit(suffixed_later, 1_000)
            .expect("Try again later choice row must not hide dialog");
        assert_eq!(signal.kind, crate::ProviderLimitKind::QuotaExhausted);

        let draft_starting_with_try_again = "\
            Found string: \"You hit your weekly limit\"\n\
            1 (●) Buy more credits\n\
            2 (○) Try again\n\
            ╭─────────────────────────────────────────────╮\n\
            │ ❯ Try again to fix the flaky test           │\n\
            ╰──────────────────── Grok 4.6 (high) · always-approve ─╯\n\
            Shift+Tab:mode  │  Ctrl+.:shortcuts\n";
        assert_eq!(
            extract_grok_pane_provider_limit(draft_starting_with_try_again, 1_000),
            None,
            "unnumbered composer draft starting with 'try again' must still be treated as composer"
        );
    }
}
