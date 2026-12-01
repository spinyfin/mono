//! Typed provider quota / rate-limit signal shared by every agent driver.
//!
//! Recognises provider quota and rate-limit failures in driver error text and
//! describes them (kind, the provider's own message, reset instant,
//! retry-after). Callers map the signal onto [`WorkerErrorClass`].

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use boss_engine_live_status_redact::redact_text;
use boss_engine_utils::iso8601::format_epoch_iso8601;
use boss_engine_utils::reset_time::parse_reset_fields;
use boss_engine_utils::string_clip::clip_to_bytes;

use crate::WorkerErrorClass;

/// A rate-limit wait at or below this duration stays on today's bounded
/// same-driver retry. Longer waits are classed as quota exhaustion because
/// the worker cannot usefully retry inside a typical recovery window.
pub const SHORT_RATE_LIMIT_MAX_RETRY_AFTER_SECS: u64 = 15 * 60;

const PROVIDER_MESSAGE_MAX_BYTES: usize = 4096;
const LAST_ERROR_LOG_TAIL_BYTES: u64 = 16 * 1024;
const LAST_ERROR_MAX_LINES: usize = 32;
const LAST_ERROR_MAX_BYTES: usize = 4096;

/// Whether the provider is reporting account/model quota exhaustion or a
/// short-window rate limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderLimitKind {
    QuotaExhausted,
    RateLimit,
}

/// A recognised provider quota or rate-limit failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderLimitSignal {
    pub kind: ProviderLimitKind,
    /// Provider's own message, verbatim (clipped, credentials dropped).
    pub provider_message: String,
    pub reset_epoch_s: Option<i64>,
    pub retry_after_secs: Option<u64>,
}

impl ProviderLimitSignal {
    /// Seconds until the provider will accept another request, preferring an
    /// explicit retry-after over `reset_epoch_s - now`.
    pub fn wait_secs(&self, now_epoch_s: i64) -> Option<u64> {
        if let Some(retry) = self.retry_after_secs {
            return Some(retry);
        }
        self.reset_epoch_s
            .map(|reset| u64::try_from(reset.saturating_sub(now_epoch_s)).unwrap_or(0))
    }

    /// Map the signal onto [`WorkerErrorClass`]. Quota exhaustion is always
    /// [`WorkerErrorClass::QuotaExhausted`]. A rate limit whose wait exceeds
    /// [`SHORT_RATE_LIMIT_MAX_RETRY_AFTER_SECS`] is also exhausted; a short
    /// or unspecified wait stays [`WorkerErrorClass::Transient`].
    pub fn worker_error_class(&self, now_epoch_s: i64) -> WorkerErrorClass {
        match self.kind {
            ProviderLimitKind::QuotaExhausted => WorkerErrorClass::QuotaExhausted,
            ProviderLimitKind::RateLimit => {
                if self
                    .wait_secs(now_epoch_s)
                    .is_some_and(|secs| secs > SHORT_RATE_LIMIT_MAX_RETRY_AFTER_SECS)
                {
                    WorkerErrorClass::QuotaExhausted
                } else {
                    WorkerErrorClass::Transient
                }
            }
        }
    }
}

/// Build a signal from `text`, parsing reset / retry-after with `now_epoch_s`.
pub fn signal_from_text(kind: ProviderLimitKind, text: &str, now_epoch_s: i64) -> ProviderLimitSignal {
    // Reset and retry-after come from the current error record only (its
    // line plus continuation lines), never from earlier records.
    let (reset_epoch_s, retry_after_secs) = parse_reset_fields(latest_error_record(text), now_epoch_s);
    ProviderLimitSignal {
        kind,
        provider_message: clip_to_bytes(&preferred_provider_message(text), PROVIDER_MESSAGE_MAX_BYTES),
        reset_epoch_s,
        retry_after_secs,
    }
}

/// Fatal-run error text naming the driver, the provider message, and the
/// reset instant when the provider gave one.
pub fn format_quota_terminal_detail(driver_name: &str, signal: &ProviderLimitSignal) -> String {
    let mut out = format!("{driver_name} quota exhausted: {}", signal.provider_message);
    if let Some(epoch) = signal.reset_epoch_s {
        out.push_str(" (resets at ");
        out.push_str(&format_epoch_iso8601(epoch));
        out.push(')');
    }
    out
}

/// Bounded tail of a driver's private log with credentials and account
/// identifiers redacted in place. Prefers error-report lines when any are
/// present, and keeps the *newest* lines when the bound forces a cut.
pub fn last_error_lines_from_file(path: &Path) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len == 0 {
        return None;
    }
    if len > LAST_ERROR_LOG_TAIL_BYTES {
        file.seek(SeekFrom::End(-(LAST_ERROR_LOG_TAIL_BYTES as i64))).ok()?;
    }
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).ok()?;
    let lossy = String::from_utf8_lossy(&buf);
    let text = if len > LAST_ERROR_LOG_TAIL_BYTES {
        lossy.split_once('\n').map(|(_, rest)| rest).unwrap_or(lossy.as_ref())
    } else {
        lossy.as_ref()
    };
    let kept: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(redact_text)
        .collect();
    if kept.is_empty() {
        return None;
    }
    let error_report: Vec<&String> = kept
        .iter()
        .filter(|line| {
            let lower = line.to_ascii_lowercase();
            lower.contains("errorreport.go") || lower.contains("agent executor error")
        })
        .collect();
    let chosen: Vec<&String> = if error_report.is_empty() {
        kept.iter().collect()
    } else {
        error_report
    };
    let start = chosen.len().saturating_sub(LAST_ERROR_MAX_LINES);
    Some(tail_lines_within_bytes(&chosen[start..], LAST_ERROR_MAX_BYTES))
}

/// Join as many of the newest `lines` as fit in `max_bytes`, in
/// chronological order. A single over-long newest line is clipped on a
/// UTF-8 boundary rather than dropped.
fn tail_lines_within_bytes(lines: &[&String], max_bytes: usize) -> String {
    let mut picked: Vec<&str> = Vec::new();
    let mut used = 0usize;
    for line in lines.iter().rev() {
        let cost = line.len() + usize::from(!picked.is_empty());
        if used + cost > max_bytes {
            if picked.is_empty() {
                return clip_to_bytes(line, max_bytes);
            }
            break;
        }
        used += cost;
        picked.push(line.as_str());
    }
    picked.reverse();
    picked.join("\n")
}

pub fn has_status_token(lower: &str, code: &str) -> bool {
    lower
        .split(|c: char| {
            c.is_ascii_whitespace()
                || matches!(c, ':' | ',' | '.' | ';' | '=' | '"' | '[' | ']' | '{' | '}' | '(' | ')')
        })
        .any(|word| word == code)
}

pub fn contains_any(lower: &str, markers: &[&str]) -> bool {
    markers.iter().any(|marker| lower.contains(marker))
}

/// The latest line that names the provider failure, redacted. Falls back to
/// the redacted whole text only after redaction, never the raw input.
fn preferred_provider_message(text: &str) -> String {
    let chosen = latest_relevant_line(text).unwrap_or_else(|| text.trim());
    redact_text(chosen)
}

fn latest_relevant_line(text: &str) -> Option<&str> {
    text.lines()
        .map(str::trim)
        .rev()
        .find(|line| is_error_record_start(line))
}

fn is_error_record_start(line: &str) -> bool {
    if line.is_empty() {
        return false;
    }
    let lower = line.to_ascii_lowercase();
    lower.contains("errorreport.go")
        || lower.contains("agent executor error")
        || lower.contains("resource_exhausted")
        || lower.contains("quota")
        || lower.contains("usage limit")
        || lower.contains("rate_limit")
        || lower.contains("rate limit")
}

/// The current (latest) error record in `text`: the latest line that names a
/// provider failure plus the continuation lines after it (such as
/// `Retry-After: 3600` or `resets Aug 25 at 7pm`). Earlier records are never
/// included, so kind, message and reset are all derived from one record.
/// Falls back to the whole trimmed text when no line names a failure.
pub fn latest_error_record(text: &str) -> &str {
    let mut offset = 0usize;
    let mut start = None;
    for raw in text.split_inclusive('\n') {
        if is_error_record_start(raw.trim()) {
            start = Some(offset);
        }
        offset += raw.len();
    }
    text[start.unwrap_or(0)..].trim()
}

/// Redact credentials and account identifiers from driver diagnostic text.
pub fn redact_diagnostic(text: &str) -> String {
    redact_text(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_rate_limit_stays_transient() {
        let signal = signal_from_text(
            ProviderLimitKind::RateLimit,
            "rate_limit: too many requests. Retry-After: 8s",
            0,
        );
        assert_eq!(signal.retry_after_secs, Some(8));
        assert_eq!(signal.worker_error_class(0), WorkerErrorClass::Transient);
    }

    #[test]
    fn long_rate_limit_wait_is_quota_exhausted() {
        let signal = signal_from_text(ProviderLimitKind::RateLimit, "rate_limit. Resets in 52h32m50s", 0);
        assert_eq!(signal.worker_error_class(0), WorkerErrorClass::QuotaExhausted);
    }

    #[test]
    fn quota_kind_is_exhausted_regardless_of_wait() {
        let signal = signal_from_text(ProviderLimitKind::QuotaExhausted, "quota reached. Retry-After: 8s", 0);
        assert_eq!(signal.worker_error_class(0), WorkerErrorClass::QuotaExhausted);
    }

    #[test]
    fn credential_bearing_quota_line_is_redacted_not_persisted() {
        let signal = signal_from_text(
            ProviderLimitKind::QuotaExhausted,
            "usage limit reached; api_key=sk-secret-value-12345",
            0,
        );
        assert!(
            !signal.provider_message.contains("sk-secret"),
            "{}",
            signal.provider_message
        );
        assert!(signal.provider_message.contains("usage limit reached"));
    }

    #[test]
    fn token_assignments_and_emails_are_redacted() {
        let text = "quota reached for bob@example.com refresh_token=abcdef12345 id_token: qwertyuiop";
        let msg = signal_from_text(ProviderLimitKind::QuotaExhausted, text, 0).provider_message;
        for leaked in ["bob@example.com", "abcdef12345", "qwertyuiop"] {
            assert!(!msg.contains(leaked), "{msg}");
        }
    }

    #[test]
    fn task_prefixed_words_survive_redaction() {
        let msg = signal_from_text(
            ProviderLimitKind::QuotaExhausted,
            "quota reached on task-runner disk-queue",
            0,
        )
        .provider_message;
        assert_eq!(msg, "quota reached on task-runner disk-queue");
    }

    #[test]
    fn retry_after_on_continuation_line_is_parsed() {
        let signal = signal_from_text(
            ProviderLimitKind::RateLimit,
            "rate_limit: too many requests\nRetry-After: 3600",
            0,
        );
        assert_eq!(signal.retry_after_secs, Some(3600));
        assert_eq!(signal.worker_error_class(0), WorkerErrorClass::QuotaExhausted);
    }

    #[test]
    fn relative_and_absolute_reset_on_continuation_line_are_parsed() {
        let relative = signal_from_text(
            ProviderLimitKind::QuotaExhausted,
            "Usage limit reached\nResets in 3h",
            0,
        );
        assert_eq!(relative.reset_epoch_s, Some(3 * 3600));
        let absolute = signal_from_text(
            ProviderLimitKind::QuotaExhausted,
            "Usage limit reached\nresets Aug 25 at 7pm (America/Chicago)",
            0,
        );
        assert!(absolute.reset_epoch_s.is_some(), "{absolute:?}");
    }

    #[test]
    fn earlier_records_do_not_lend_reset_fields() {
        let signal = signal_from_text(
            ProviderLimitKind::QuotaExhausted,
            "quota reached. Resets in 3h\nerrorreport.go:9 quota exhausted",
            0,
        );
        assert_eq!(signal.reset_epoch_s, None);
    }

    #[test]
    fn log_tail_keeps_newest_lines_and_redacts_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agy.log");
        let mut body = String::new();
        for i in 0..200 {
            body.push_str(&format!(
                "errorreport.go:1 agent executor error: retry {i} {}\n",
                "x".repeat(60)
            ));
        }
        body.push_str(
            "errorreport.go:9 agent executor error: RESOURCE_EXHAUSTED quota reached. Resets in 3h token=abcdefgh\n",
        );
        std::fs::write(&path, body).unwrap();
        let tail = last_error_lines_from_file(&path).unwrap();
        assert!(tail.len() <= LAST_ERROR_MAX_BYTES);
        assert!(tail.ends_with("Resets in 3h <redacted>"), "{tail}");
        let signal = signal_from_text(ProviderLimitKind::QuotaExhausted, &tail, 0);
        assert!(signal.provider_message.contains("RESOURCE_EXHAUSTED"));
        assert_eq!(signal.reset_epoch_s, Some(3 * 3600));
    }
}
