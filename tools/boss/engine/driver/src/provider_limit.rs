//! Typed provider quota / rate-limit signal shared by every agent driver.
//!
//! Detection only: callers classify and record diagnostics. Routing, traffic
//! split, retry accounting, and engine-wide notices are out of scope.

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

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
    let (reset_epoch_s, retry_after_secs) = parse_reset_fields(text, now_epoch_s);
    ProviderLimitSignal {
        kind,
        provider_message: clip_to_bytes(preferred_provider_message(text), PROVIDER_MESSAGE_MAX_BYTES),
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

/// True when a log line looks like it carries a credential, token, or
/// account identifier and must not be copied into error text.
pub fn looks_like_credential_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("authorization:")
        || lower.contains("api_key")
        || lower.contains("api-key")
        || lower.contains("bearer ")
        || lower.contains("access_token")
        || lower.contains("x-api-key")
        || lower.contains("sk-ant-")
        || lower.contains("sk-")
}

/// Bounded tail of a driver's private log, credential-shaped lines dropped.
/// Prefers error-report lines when any are present.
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
    let kept: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter(|line| !looks_like_credential_line(line))
        .collect();
    if kept.is_empty() {
        return None;
    }
    let error_report: Vec<&str> = kept
        .iter()
        .copied()
        .filter(|line| {
            let lower = line.to_ascii_lowercase();
            lower.contains("errorreport.go") || lower.contains("agent executor error")
        })
        .collect();
    let chosen = if error_report.is_empty() { kept } else { error_report };
    let start = chosen.len().saturating_sub(LAST_ERROR_MAX_LINES);
    Some(clip_to_bytes(&chosen[start..].join("\n"), LAST_ERROR_MAX_BYTES))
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

fn preferred_provider_message(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|line| {
            !line.is_empty() && !looks_like_credential_line(line) && {
                let lower = line.to_ascii_lowercase();
                lower.contains("errorreport.go")
                    || lower.contains("agent executor error")
                    || lower.contains("resource_exhausted")
                    || lower.contains("quota")
                    || lower.contains("usage limit")
                    || lower.contains("rate_limit")
                    || lower.contains("rate limit")
            }
        })
        .unwrap_or_else(|| text.trim())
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
    fn credential_lines_are_recognised() {
        assert!(looks_like_credential_line("Authorization: Bearer abc"));
        assert!(looks_like_credential_line("api_key=sk-ant-secret"));
        assert!(!looks_like_credential_line(
            "RESOURCE_EXHAUSTED (code 429): Individual quota reached."
        ));
    }
}
