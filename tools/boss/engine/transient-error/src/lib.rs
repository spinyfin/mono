//! Classification of Claude API errors observed in a worker's
//! transcript, and the bounded-retry policy the engine uses to decide
//! whether to auto-resume a stalled/dead worker or escalate it for
//! human attention.
//!
//! Consumed by both `boss_engine` (which re-exports it as
//! `boss_engine::transient_error`) and `boss_engine_driver`, whose
//! `ClaudeDriver` delegates its `classify_error` /
//! `extract_error_from_transcript` capability methods here. It sits
//! below both so that edge stays one-directional.
//!
//! ## Why Boss owns this rather than the agent
//!
//! A Boss worker is an interactive `claude` session in a libghostty
//! pane (`runner.rs` launches `claude …` behind the PTY brief launcher,
//! which pastes the brief into the composer, with no `--print`). When claude hits a fatal API error mid-run it
//! prints the error, ends the turn, and returns to its REPL — the
//! process stays **alive but idle**. The events socket reports the
//! turn-ending `Stop` as `Idle`, so the worker looks "done" while
//! actually being wedged. Neither the dead-PID sweep (PID is alive)
//! nor the completion path (no PR, no clean finish) recovers it; a
//! human has to notice. This module is the classification half of the
//! engine-owned reconciler (`boss_engine::transient_recovery`) that
//! closes that gap.
//!
//! ## Ground truth
//!
//! The transcript JSONL is the authoritative signal. We only treat a
//! worker as recoverable when the **last meaningful transcript entry**
//! is an API-error message ([`extract_worker_error`]): if the worker
//! emitted any normal assistant/tool/user activity after the error, it
//! recovered on its own and we leave it alone. This avoids trusting a
//! single fragile surface (an `Idle` hook can mean "finished cleanly"
//! or "wedged on an error" — only the transcript disambiguates).
//!
//! ## Classification rules
//!
//! [`classify_claude_error`] maps an error string to one of three
//! classes. The rules are intentionally conservative — when in doubt
//! we do NOT skip straight to a confirmed non-retryable verdict:
//!
//! - [`ErrorClass::Transient`] — retryable infrastructure hiccups:
//!   socket closed / connection reset / broken pipe, connection refused
//!   / unable to connect / DNS resolution failure (the canonical
//!   sleep-wake network-drop signatures), `overloaded_error` (HTTP 529),
//!   `rate_limit`/HTTP 429, request timeouts, and HTTP 5xx (`api_error`,
//!   500/502/503/504, "internal server error", "service unavailable",
//!   "bad gateway", "gateway timeout").
//! - [`ErrorClass::Permanent`] — non-retryable; retrying would just
//!   reproduce the failure: `authentication_error`/401,
//!   `permission_error`/403, `invalid_request_error`/400,
//!   `not_found_error`/404, `request_too_large`, `billing_error`,
//!   context-length overflow.
//! - [`ErrorClass::Indeterminate`] — an API error we recognise as an
//!   error but cannot confidently bucket. [`RecoveryPolicy`] gives it
//!   the same bounded retry budget as [`ErrorClass::Transient`] (an
//!   unrecognised message is, by definition, one we haven't seen
//!   before — it may well be a transient condition under a new error
//!   string, e.g. a sleep/wake artifact not yet in [`TRANSIENT_MARKERS`]).
//!   Only once retries are exhausted does it escalate, same as a
//!   confirmed-transient error that never cleared.

use std::time::Duration;

use serde_json::Value;

/// How an observed Claude API error should be handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorClass {
    /// Retryable infrastructure error — auto-resume is appropriate.
    Transient,
    /// Non-retryable error — auto-resume would just reproduce it.
    Permanent,
    /// Recognised as an API error but not confidently classifiable.
    /// The policy gives it the same bounded retry budget as
    /// [`ErrorClass::Transient`] — see [`RecoveryPolicy::decide`].
    Indeterminate,
}

impl ErrorClass {
    /// Label used on dispatch events / attention items so an operator can
    /// see what the classifier actually detected, independent of *why*
    /// the policy stopped retrying (see [`EscalateReason`]).
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorClass::Transient => "transient",
            ErrorClass::Permanent => "permanent",
            ErrorClass::Indeterminate => "indeterminate",
        }
    }
}

/// Substrings (matched against a lowercased haystack) that mark a
/// **permanent**, non-retryable failure. Checked before the transient
/// markers so an unambiguous auth/billing/invalid-request error never
/// gets auto-retried just because the message also mentions, say, a
/// status code we'd otherwise read as transient.
const PERMANENT_MARKERS: &[&str] = &[
    "authentication_error",
    "authentication error",
    "invalid api key",
    "invalid x-api-key",
    "x-api-key",
    "could not resolve authentication",
    "permission_error",
    "permission denied",
    "invalid_request_error",
    "invalid request",
    "not_found_error",
    "model not found",
    "request_too_large",
    "request too large",
    "prompt is too long",
    "maximum context length",
    "context window",
    "context_length_exceeded",
    "billing_error",
    "credit balance is too low",
    "quota",
    " 400 ",
    " 401 ",
    " 403 ",
    " 404 ",
    "http 400",
    "http 401",
    "http 403",
    "http 404",
    "error code: 400",
    "error code: 401",
    "error code: 403",
    "error code: 404",
];

/// Substrings (matched against a lowercased haystack) that mark a
/// **transient**, retryable failure.
const TRANSIENT_MARKERS: &[&str] = &[
    // Transport / connection.
    "socket connection was closed",
    "socket hang up",
    "connection was closed",
    "connection closed",
    "connection reset",
    "econnreset",
    "connection error",
    "connection aborted",
    "connection refused",
    "connectionrefused",
    "econnrefused",
    "unable to connect",
    "network is unreachable",
    "enetunreach",
    "no route to host",
    "ehostunreach",
    "getaddrinfo",
    "enotfound",
    "name resolution",
    "temporary failure in name resolution",
    "broken pipe",
    "epipe",
    "network error",
    "unexpected eof",
    "incomplete chunked",
    "stream interrupted",
    "stream error",
    // Structured Anthropic error types.
    "overloaded_error",
    "overloaded",
    "api_error",
    "rate_limit_error",
    "rate_limit",
    "rate limit",
    "too many requests",
    // Timeouts.
    "request timed out",
    "timed out",
    "timeout",
    "etimedout",
    "deadline exceeded",
    // HTTP 5xx / 429 / 529.
    "internal server error",
    "service unavailable",
    "bad gateway",
    "gateway timeout",
    " 429 ",
    " 500 ",
    " 502 ",
    " 503 ",
    " 504 ",
    " 529 ",
    "http 429",
    "http 500",
    "http 502",
    "http 503",
    "http 504",
    "http 529",
    "error code: 429",
    "error code: 500",
    "error code: 502",
    "error code: 503",
    "error code: 504",
    "error code: 529",
];

/// Classify a Claude API error string. See the module docs for the
/// rule set. The match is case-insensitive and substring-based; we
/// pad the haystack with spaces so bare-number markers like `" 500 "`
/// match a code at the very start or end of the string.
pub fn classify_claude_error(text: &str) -> ErrorClass {
    let haystack = format!(" {} ", text.to_lowercase());
    // Permanent wins on overlap: never auto-retry an unambiguous
    // non-retryable failure.
    if PERMANENT_MARKERS.iter().any(|m| haystack.contains(m)) {
        return ErrorClass::Permanent;
    }
    if TRANSIENT_MARKERS.iter().any(|m| haystack.contains(m)) {
        return ErrorClass::Transient;
    }
    ErrorClass::Indeterminate
}

/// Extract the worker-halting API-error text from a transcript, but
/// only when it is the **last meaningful entry** — i.e. the worker did
/// not recover and continue working after it.
///
/// Returns `None` when there is no API error, or when the worker
/// emitted normal activity (assistant text/tool use, a user/tool
/// result) after the most recent API error. `lines` is a slice of
/// parsed transcript JSONL values, oldest-first.
pub fn extract_worker_error(lines: &[Value]) -> Option<String> {
    extract_trailing_error(lines, /*flag_only=*/ false)
}

/// Extract a trailing API-error using only `isApiErrorMessage: true`.
///
/// Same last-meaningful-entry rule as [`extract_worker_error`], without the
/// Claude-only `starts_with("api error")` prose fallback. Drivers whose
/// normaliser always flags a real error (agy's `ERROR_MESSAGE` →
/// `isApiErrorMessage: true`) must use this so ordinary assistant prose
/// that happens to begin "API Error" is not treated as a halt.
pub fn extract_flagged_worker_error(lines: &[Value]) -> Option<String> {
    extract_trailing_error(lines, /*flag_only=*/ true)
}

fn extract_trailing_error(lines: &[Value], flag_only: bool) -> Option<String> {
    let mut last_error: Option<(usize, String)> = None;
    let mut last_progress: Option<usize> = None;
    for (i, line) in lines.iter().enumerate() {
        if let Some(text) = entry_api_error_text(line, flag_only) {
            last_error = Some((i, text));
        } else if is_progress_entry(line) {
            last_progress = Some(i);
        }
    }
    match last_error {
        Some((error_idx, text)) if last_progress.is_none_or(|progress_idx| progress_idx < error_idx) => Some(text),
        _ => None,
    }
}

/// If `line` is an API-error transcript entry, return its error text.
///
/// Claude Code records a fatal API error as an assistant entry flagged
/// `isApiErrorMessage: true` whose text content reads `API Error: …`.
/// When `flag_only` is false we also accept any assistant/system entry
/// whose extracted text begins with `api error` (case-insensitive) as a
/// belt-and-braces fallback in case the flag is absent on a given Claude
/// client version. That fallback is Claude-shaped: other drivers must pass
/// `flag_only` so ordinary prose is not a halt.
fn entry_api_error_text(line: &Value, flag_only: bool) -> Option<String> {
    let entry_type = line.get("type").and_then(Value::as_str).unwrap_or("");
    if entry_type != "assistant" && entry_type != "system" {
        return None;
    }
    let flagged = line.get("isApiErrorMessage").and_then(Value::as_bool).unwrap_or(false);
    let text = entry_text(line);
    let looks_like_error = text.trim_start().to_lowercase().starts_with("api error");
    if flagged || (!flag_only && looks_like_error) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            // Flagged but no text we could pull — still a real error.
            Some("API Error (no message text in transcript)".to_owned())
        } else {
            Some(trimmed.to_owned())
        }
    } else {
        None
    }
}

/// True when `lines` contains no evidence the worker ever did anything —
/// no progress (assistant/tool/user activity) and no recognised API
/// error either. Distinct from "no error" ([`extract_worker_error`]
/// returning `None`), which is also true of a transcript that shows the
/// worker recovered and kept working: this function only answers "is
/// the transcript entirely inert."
///
/// Used to detect a resumed/nudged session that came up (a fresh claude
/// process spawned, or a nudge was delivered) but never actually got a
/// continuation prompt into the model — the worker parks at its REPL
/// (often surfacing as `waiting_for_input` on a permission/notification
/// hook) with an empty or bookkeeping-only transcript. A bare resume is
/// not, by itself, proof of continuation; this is the verification half
/// of that check.
pub fn transcript_shows_no_activity(lines: &[Value]) -> bool {
    lines
        .iter()
        .all(|line| entry_api_error_text(line, /*flag_only=*/ false).is_none() && !is_progress_entry(line))
}

/// True when `line` represents the worker doing real work — used to
/// detect that it recovered after an error. Assistant entries that are
/// themselves API errors are excluded by the caller (they're matched
/// by [`entry_api_error_text`] first).
///
/// Canonical shapes:
/// - Claude nested `{type:assistant|user, message:{content:[{type:tool_use|tool_result}]}}`
/// - flattened `{type:assistant|user, content:[{type:tool_use|tool_result}]}` (agy planner)
/// - top-level `{type:tool_result}` (agy tool step)
fn is_progress_entry(line: &Value) -> bool {
    match line.get("type").and_then(Value::as_str) {
        Some("assistant") | Some("user") => {
            !entry_text(line).trim().is_empty() || content_has_tool_block(line.get("message").unwrap_or(line))
        }
        Some("tool_result") => true,
        _ => false,
    }
}

fn content_has_tool_block(value: &Value) -> bool {
    value.get("content").and_then(Value::as_array).is_some_and(|blocks| {
        blocks.iter().any(|block| {
            matches!(
                block.get("type").and_then(Value::as_str),
                Some("tool_use") | Some("tool_result")
            )
        })
    })
}

/// Concatenate the text content of a transcript entry. Handles both
/// the `{message:{content:[{type:"text",text}]}}` shape and the flatter
/// `{message:{text}}` / top-level `{content}` shapes.
fn entry_text(line: &Value) -> String {
    let message = line.get("message").unwrap_or(line);
    // Native Kiro errors normalize to a system row with a string message.
    if let Some(text) = message.as_str() {
        return text.to_owned();
    }
    if let Some(blocks) = message.get("content").and_then(Value::as_array) {
        let mut parts = Vec::new();
        for block in blocks {
            if let Some(t) = block.get("text").and_then(Value::as_str) {
                parts.push(t);
            }
        }
        if !parts.is_empty() {
            return parts.join(" ");
        }
    }
    if let Some(t) = message.get("content").and_then(Value::as_str) {
        return t.to_owned();
    }
    if let Some(t) = message.get("text").and_then(Value::as_str) {
        return t.to_owned();
    }
    String::new()
}

/// Why a worker is being escalated instead of auto-resumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscalateReason {
    /// The error is confidently non-retryable (auth, billing, invalid
    /// request, …) — escalated immediately, no retries spent.
    Permanent,
    /// The retry cap has been reached. Applies to both a confirmed
    /// [`ErrorClass::Transient`] error that never cleared and an
    /// [`ErrorClass::Indeterminate`] one that got the same bounded
    /// chances and still didn't resolve — the original class is
    /// reported separately (see [`ErrorClass::as_str`]) so operators
    /// can tell the two apart.
    RetriesExhausted,
}

impl EscalateReason {
    pub fn as_str(self) -> &'static str {
        match self {
            EscalateReason::Permanent => "permanent_error",
            EscalateReason::RetriesExhausted => "retries_exhausted",
        }
    }
}

/// The engine's decision for a stalled/dead worker whose last
/// transcript entry was an API error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryDecision {
    /// Auto-resume in a new execution that continues from the stalled run's
    /// preserved work. `attempt` is 1-based (the attempt number this resume
    /// represents) and `backoff` is how long to defer the resume dispatch.
    Resume { attempt: u32, backoff: Duration },
    /// Stop retrying and surface for human attention.
    Escalate { reason: EscalateReason },
}

/// Bounded-retry policy with exponential backoff. The cap and the
/// backoff schedule are the whole "no infinite restart loop"
/// guarantee: after `max_attempts` transient resumes the policy
/// escalates instead of resuming again.
#[derive(Debug, Clone)]
pub struct RecoveryPolicy {
    /// Backoff applied before the Nth resume (1-based). `backoff[i]` is
    /// used for attempt `i+1`. The length of this slice is the retry
    /// cap: once `prior_attempts >= backoff.len()` we escalate.
    backoff: Vec<Duration>,
}

impl Default for RecoveryPolicy {
    /// Three resume attempts with 30s / 2m / 5m exponential-ish
    /// backoff, then escalate.
    fn default() -> Self {
        Self {
            backoff: vec![
                Duration::from_secs(30),
                Duration::from_secs(120),
                Duration::from_secs(300),
            ],
        }
    }
}

impl RecoveryPolicy {
    /// Construct a policy from an explicit backoff schedule (used by
    /// tests). The schedule length is the retry cap.
    pub fn with_backoff(backoff: Vec<Duration>) -> Self {
        Self { backoff }
    }

    /// The retry cap — how many transient resumes are allowed before
    /// the policy escalates.
    pub fn max_attempts(&self) -> u32 {
        self.backoff.len() as u32
    }

    /// Decide what to do given the error class and how many transient
    /// resumes have already happened on this work item's chain
    /// (`prior_attempts`, i.e. the dead execution's
    /// `transient_failure_count`).
    ///
    /// [`ErrorClass::Transient`] and [`ErrorClass::Indeterminate`] share
    /// the same bounded retry budget: an unrecognised error is, by
    /// definition, one this classifier hasn't been taught yet — it may
    /// well be a transient condition surfacing under a message shape we
    /// haven't seen (a new API error string, a sleep/wake network
    /// artifact, …). A few cheap, backed-off retries cost little and let
    /// it self-heal; only [`ErrorClass::Permanent`] (confidently
    /// non-retryable) skips straight to escalation with zero attempts.
    pub fn decide(&self, class: ErrorClass, prior_attempts: u32) -> RecoveryDecision {
        match class {
            ErrorClass::Permanent => RecoveryDecision::Escalate {
                reason: EscalateReason::Permanent,
            },
            ErrorClass::Transient | ErrorClass::Indeterminate => {
                if (prior_attempts as usize) < self.backoff.len() {
                    RecoveryDecision::Resume {
                        attempt: prior_attempts + 1,
                        backoff: self.backoff[prior_attempts as usize],
                    }
                } else {
                    RecoveryDecision::Escalate {
                        reason: EscalateReason::RetriesExhausted,
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn string_messages_distinguish_errors_from_assistant_progress() {
        // Kiro native errors normalize to flagged system rows.
        let error = json!({"type":"system", "isApiErrorMessage":true, "message":"rate limit exceeded"});
        let assistant = json!({"type":"assistant", "message":"Continuing the interrupted step"});
        assert_eq!(
            extract_flagged_worker_error(std::slice::from_ref(&error)),
            Some("rate limit exceeded".into())
        );
        assert!(!is_progress_entry(&error));
        assert!(is_progress_entry(&assistant));
        assert_eq!(extract_flagged_worker_error(&[error, assistant]), None);
    }

    // ─── classify_claude_error ────────────────────────────────────────

    #[test]
    fn socket_closed_is_transient() {
        assert_eq!(
            classify_claude_error("API Error: The socket connection was closed unexpectedly."),
            ErrorClass::Transient,
        );
    }

    #[test]
    fn overloaded_and_rate_limit_and_5xx_are_transient() {
        for s in [
            "overloaded_error: Overloaded",
            "Error code: 529 - overloaded_error",
            "rate_limit_error: rate limit exceeded",
            "HTTP 429 Too Many Requests",
            "api_error: internal server error",
            "Error code: 503 - service unavailable",
            "502 Bad Gateway",
            "Request timed out after 600s",
            "connection reset by peer (ECONNRESET)",
            "write EPIPE: broken pipe",
        ] {
            assert_eq!(
                classify_claude_error(s),
                ErrorClass::Transient,
                "expected transient for: {s}",
            );
        }
    }

    /// Regression for the 2026-07-08 sleep/wake incident: the exact error
    /// text logged by `bossctl dispatch diagnose`
    /// (`transient_recovery_exhausted`, `class: indeterminate`,
    /// `prior_attempts: 0`) must classify as transient, plus the closely
    /// related connection-drop/DNS-failure shapes a network blip can
    /// surface as.
    #[test]
    fn connection_refused_and_network_errors_are_transient() {
        for s in [
            "API Error: Unable to connect to API (ConnectionRefused)",
            "connect ECONNREFUSED 127.0.0.1:443",
            "Error: connect ECONNREFUSED",
            "getaddrinfo ENOTFOUND api.anthropic.com",
            "Error: network is unreachable",
            "connect ENETUNREACH",
            "No route to host",
            "Temporary failure in name resolution",
        ] {
            assert_eq!(
                classify_claude_error(s),
                ErrorClass::Transient,
                "expected transient for: {s}",
            );
        }
    }

    #[test]
    fn auth_billing_invalid_are_permanent() {
        for s in [
            "authentication_error: invalid x-api-key",
            "Error code: 401 - authentication_error",
            "permission_error: permission denied",
            "invalid_request_error: messages.0 is invalid",
            "not_found_error: model not found",
            "billing_error: Your credit balance is too low",
            "prompt is too long: 250000 tokens > 200000 maximum",
        ] {
            assert_eq!(
                classify_claude_error(s),
                ErrorClass::Permanent,
                "expected permanent for: {s}",
            );
        }
    }

    #[test]
    fn unknown_text_is_indeterminate() {
        assert_eq!(
            classify_claude_error("API Error: something we have never seen"),
            ErrorClass::Indeterminate,
        );
        assert_eq!(classify_claude_error(""), ErrorClass::Indeterminate);
    }

    #[test]
    fn permanent_wins_over_transient_on_overlap() {
        // A message that mentions both an auth failure and a timeout
        // must NOT be auto-retried.
        assert_eq!(
            classify_claude_error("authentication_error after request timed out"),
            ErrorClass::Permanent,
        );
    }

    // ─── extract_worker_error ─────────────────────────────────────────

    fn assistant_text(text: &str) -> Value {
        json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": [{"type": "text", "text": text}]}
        })
    }

    fn api_error_entry(text: &str) -> Value {
        json!({
            "type": "assistant",
            "isApiErrorMessage": true,
            "message": {"role": "assistant", "content": [{"type": "text", "text": text}]}
        })
    }

    fn tool_use_entry(name: &str) -> Value {
        json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": [{"type": "tool_use", "name": name, "input": {}}]}
        })
    }

    #[test]
    fn trailing_api_error_is_extracted() {
        let lines = vec![
            assistant_text("working on it"),
            tool_use_entry("Edit"),
            api_error_entry("API Error: The socket connection was closed unexpectedly."),
        ];
        assert_eq!(
            extract_worker_error(&lines).as_deref(),
            Some("API Error: The socket connection was closed unexpectedly."),
        );
    }

    #[test]
    fn api_error_detected_by_text_prefix_without_flag() {
        let lines = vec![json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": [{"type": "text", "text": "API Error: 500 internal server error"}]}
        })];
        assert_eq!(
            extract_worker_error(&lines).as_deref(),
            Some("API Error: 500 internal server error"),
        );
    }

    #[test]
    fn error_followed_by_progress_yields_none() {
        // Worker hit an error but recovered and kept working — not a
        // stall, so we must NOT try to recover it.
        let lines = vec![
            api_error_entry("API Error: overloaded_error"),
            assistant_text("retrying"),
            tool_use_entry("Bash"),
        ];
        assert_eq!(extract_worker_error(&lines), None);
    }

    #[test]
    fn no_error_yields_none() {
        let lines = vec![assistant_text("all done"), tool_use_entry("Read")];
        assert_eq!(extract_worker_error(&lines), None);
    }

    #[test]
    fn flagged_error_without_text_still_extracts() {
        let lines = vec![json!({
            "type": "assistant",
            "isApiErrorMessage": true,
            "message": {"role": "assistant", "content": []}
        })];
        assert!(extract_worker_error(&lines).is_some());
    }

    #[test]
    fn empty_transcript_yields_none() {
        assert_eq!(extract_worker_error(&[]), None);
    }

    #[test]
    fn flagged_extractor_ignores_api_error_prose_without_the_flag() {
        let lines = vec![assistant_text("API Error handling is now fixed")];
        assert_eq!(
            extract_worker_error(&lines).as_deref(),
            Some("API Error handling is now fixed"),
            "Claude-shaped fallback still matches unflagged prose"
        );
        assert_eq!(
            extract_flagged_worker_error(&lines),
            None,
            "flag-only extractor must not halt on unflagged assistant prose"
        );
    }

    #[test]
    fn flagged_extractor_keeps_last_meaningful_flagged_entry() {
        let lines = vec![
            assistant_text("working on it"),
            api_error_entry("You have exhausted your quota on this model."),
        ];
        assert_eq!(
            extract_flagged_worker_error(&lines).as_deref(),
            Some("You have exhausted your quota on this model."),
        );
        let recovered = vec![
            api_error_entry("You have exhausted your quota on this model."),
            assistant_text("retrying"),
        ];
        assert_eq!(extract_flagged_worker_error(&recovered), None);
    }

    // ─── transcript_shows_no_activity ──────────────────────────────────

    #[test]
    fn empty_transcript_shows_no_activity() {
        assert!(transcript_shows_no_activity(&[]));
    }

    #[test]
    fn transcript_with_only_bookkeeping_shows_no_activity() {
        // A system entry (or one with empty content) carries no
        // progress and no error text.
        let lines = vec![json!({"type": "system", "message": {"content": ""}})];
        assert!(transcript_shows_no_activity(&lines));
    }

    #[test]
    fn transcript_with_assistant_text_shows_activity() {
        let lines = vec![assistant_text("working on it")];
        assert!(!transcript_shows_no_activity(&lines));
    }

    #[test]
    fn transcript_with_tool_use_shows_activity() {
        let lines = vec![tool_use_entry("Bash")];
        assert!(!transcript_shows_no_activity(&lines));
    }

    fn top_level_tool_use() -> Value {
        json!({"type": "assistant", "content": [{"type": "tool_use", "name": "Bash", "input": {}}]})
    }

    fn top_level_tool_result() -> Value {
        json!({"type": "tool_result", "content": "ok", "is_error": false, "tool_name": "Bash"})
    }

    #[test]
    fn top_level_tool_use_is_progress() {
        assert!(is_progress_entry(&top_level_tool_use()));
        assert!(!transcript_shows_no_activity(&[top_level_tool_use()]));
    }

    #[test]
    fn top_level_tool_result_is_progress() {
        assert!(is_progress_entry(&top_level_tool_result()));
        assert!(!transcript_shows_no_activity(&[top_level_tool_result()]));
    }

    #[test]
    fn error_followed_by_top_level_tool_progress_yields_none() {
        let lines = vec![
            api_error_entry("API Error: You have exhausted your quota on this model."),
            top_level_tool_use(),
            top_level_tool_result(),
        ];
        assert_eq!(extract_worker_error(&lines), None);
    }

    #[test]
    fn tool_only_tail_is_activity() {
        let lines = vec![top_level_tool_use(), top_level_tool_result()];
        assert!(!transcript_shows_no_activity(&lines));
        assert_eq!(extract_worker_error(&lines), None);
    }

    #[test]
    fn transcript_with_trailing_error_does_not_show_no_activity() {
        // An API error is itself evidence something happened (the
        // request was made); callers distinguish this case via
        // extract_worker_error, not this function.
        let lines = vec![api_error_entry("API Error: overloaded_error")];
        assert!(!transcript_shows_no_activity(&lines));
    }

    // ─── RecoveryPolicy::decide ───────────────────────────────────────

    #[test]
    fn transient_resumes_until_cap_then_escalates() {
        let policy = RecoveryPolicy::default();
        assert_eq!(policy.max_attempts(), 3);

        // prior_attempts 0,1,2 → resume with growing backoff.
        match policy.decide(ErrorClass::Transient, 0) {
            RecoveryDecision::Resume { attempt, backoff } => {
                assert_eq!(attempt, 1);
                assert_eq!(backoff, Duration::from_secs(30));
            }
            other => panic!("expected resume, got {other:?}"),
        }
        match policy.decide(ErrorClass::Transient, 1) {
            RecoveryDecision::Resume { attempt, backoff } => {
                assert_eq!(attempt, 2);
                assert_eq!(backoff, Duration::from_secs(120));
            }
            other => panic!("expected resume, got {other:?}"),
        }
        match policy.decide(ErrorClass::Transient, 2) {
            RecoveryDecision::Resume { attempt, backoff } => {
                assert_eq!(attempt, 3);
                assert_eq!(backoff, Duration::from_secs(300));
            }
            other => panic!("expected resume, got {other:?}"),
        }
        // prior_attempts 3 == cap → escalate, no infinite loop.
        assert_eq!(
            policy.decide(ErrorClass::Transient, 3),
            RecoveryDecision::Escalate {
                reason: EscalateReason::RetriesExhausted
            },
        );
        // And it stays escalated beyond the cap.
        assert_eq!(
            policy.decide(ErrorClass::Transient, 9),
            RecoveryDecision::Escalate {
                reason: EscalateReason::RetriesExhausted
            },
        );
    }

    #[test]
    fn backoff_is_monotonically_non_decreasing() {
        let policy = RecoveryPolicy::default();
        let mut prev = Duration::ZERO;
        for attempts in 0..policy.max_attempts() {
            if let RecoveryDecision::Resume { backoff, .. } = policy.decide(ErrorClass::Transient, attempts) {
                assert!(backoff >= prev, "backoff must not shrink");
                prev = backoff;
            } else {
                panic!("expected resume under cap");
            }
        }
    }

    #[test]
    fn permanent_always_escalates_with_zero_attempts() {
        let policy = RecoveryPolicy::default();
        assert_eq!(
            policy.decide(ErrorClass::Permanent, 0),
            RecoveryDecision::Escalate {
                reason: EscalateReason::Permanent
            },
        );
    }

    /// Regression for the 2026-07-08 sleep/wake incident: an unrecognised
    /// error (e.g. a `ConnectionRefused` message shape the classifier
    /// hasn't been taught yet) must NOT escalate at `prior_attempts == 0`
    /// the way a confirmed-permanent error does. It gets the same bounded
    /// retry budget as `Transient` and only escalates once that is
    /// genuinely exhausted — this is what lets a transient-but-unrecognised
    /// network blip self-heal instead of stranding the work item pending
    /// human attention after zero actual retries.
    #[test]
    fn indeterminate_resumes_until_cap_then_escalates() {
        let policy = RecoveryPolicy::default();

        match policy.decide(ErrorClass::Indeterminate, 0) {
            RecoveryDecision::Resume { attempt, backoff } => {
                assert_eq!(attempt, 1);
                assert_eq!(backoff, Duration::from_secs(30));
            }
            other => panic!("expected resume, got {other:?}"),
        }
        match policy.decide(ErrorClass::Indeterminate, 2) {
            RecoveryDecision::Resume { attempt, .. } => assert_eq!(attempt, 3),
            other => panic!("expected resume, got {other:?}"),
        }
        // Cap reached → escalate as retries-exhausted, not immediately.
        assert_eq!(
            policy.decide(ErrorClass::Indeterminate, 3),
            RecoveryDecision::Escalate {
                reason: EscalateReason::RetriesExhausted
            },
        );
    }
}
