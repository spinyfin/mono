//! A parent turn that Kiro ended because the provider throttled it.
//!
//! Kiro reports the refusal as a `session_metadata` `displayError` record whose
//! value carries structured `errorType` / `retryErrorType` fields, then closes
//! the turn with `turn_end` `stopReason: "error"`. Detection uses only those
//! structured fields: the human-readable message varies between refusals
//! ("sending requests faster…", "using credits faster…") and is carried as
//! evidence, never matched.

use serde_json::Value;

use crate::{ProviderLimitKind, ProviderLimitSignal};

/// `errorType` Kiro attaches to a client-side throttling refusal.
pub const CLIENT_THROTTLE_ERROR: &str = "ClientThrottleError";
/// `retryErrorType` Kiro attaches when the refused request may be retried later.
pub const THROTTLING_RETRY: &str = "THROTTLING";
/// Marker in evidence built by [`ThrottledTurn::evidence`]. Downstream
/// classifiers recognise this Boss-authored marker instead of provider prose.
pub const EVIDENCE_MARKER: &str = "[kiro-throttle ";
/// Identity prefix for recovery records keyed on a throttled turn.
pub const IDENTITY_PREFIX: &str = "kiro-throttle-turn:";

const DISPLAY_ERROR: &str = "displayError";

/// Structured evidence that the latest parent turn ended on a throttle.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct ThrottledTurn {
    pub turn_id: String,
    /// Native record id (or timestamp) of the `displayError` row.
    pub record: String,
    pub message: String,
    pub error_type: Option<String>,
    pub retry_error_type: Option<String>,
    pub retry_after_secs: Option<u64>,
    /// Timestamp of the `displayError` row, when Kiro recorded one.
    pub at: Option<String>,
}

impl ThrottledTurn {
    /// Stable per-refusal identity: a later throttle on a new turn differs.
    pub fn identity(&self) -> String {
        format!("{IDENTITY_PREFIX}{}:{}", self.turn_id, self.record)
    }

    /// Provider message plus the structured fields that classified it.
    pub fn evidence(&self) -> String {
        let mut out = format!(
            "{} {EVIDENCE_MARKER}errorType={} retryErrorType={}]",
            self.message,
            self.error_type.as_deref().unwrap_or("none"),
            self.retry_error_type.as_deref().unwrap_or("none"),
        );
        if let Some(secs) = self.retry_after_secs {
            out.push_str(&format!(" retryAfterHintMs: {}", secs.saturating_mul(1000)));
        }
        out
    }

    /// Rate-limit signal honouring a provider retry-after when one was given.
    pub fn provider_limit(&self, now_epoch_s: i64) -> ProviderLimitSignal {
        ProviderLimitSignal {
            kind: ProviderLimitKind::RateLimit,
            provider_message: self.evidence(),
            reset_epoch_s: self
                .retry_after_secs
                .and_then(|secs| i64::try_from(secs).ok())
                .map(|secs| now_epoch_s.saturating_add(secs)),
            retry_after_secs: self.retry_after_secs,
        }
    }
}

/// True for evidence built by [`ThrottledTurn::evidence`].
pub fn is_throttle_evidence(text: &str) -> bool {
    text.contains(EVIDENCE_MARKER)
}

fn is_throttle_display_error(line: &Value) -> bool {
    if line["subtype"] != "session_metadata" || (line["key"] != DISPLAY_ERROR && line["message"] != DISPLAY_ERROR) {
        return false;
    }
    let value = &line["value"];
    value["errorType"] == CLIENT_THROTTLE_ERROR || value["retryErrorType"] == THROTTLING_RETRY
}

fn is_progress(line: &Value) -> bool {
    line["isApiErrorMessage"] != true && matches!(line["type"].as_str(), Some("assistant" | "tool_result"))
}

fn retry_after_secs(value: &Value) -> Option<u64> {
    let ms = ["retryAfterHintMs", "retryAfterMs"]
        .into_iter()
        .find_map(|key| value[key].as_u64())
        .map(|ms| ms.div_ceil(1000));
    ms.or_else(|| value["retryAfterSeconds"].as_u64())
}

/// Find a throttled ending of the latest parent turn in a normalized tail.
///
/// Requires the last turn boundary to be `turn_end` with `stopReason: error`
/// and a throttle `displayError` from that turn with no model progress after
/// it. A later `turn_start` supersedes the refusal.
pub fn from_transcript(lines: &[Value]) -> Option<ThrottledTurn> {
    let end = lines
        .iter()
        .rposition(|line| matches!(line["subtype"].as_str(), Some("turn_start" | "turn_end")))?;
    let boundary = &lines[end];
    if boundary["subtype"] != "turn_end" || boundary["stopReason"] != "error" {
        return None;
    }
    let turn_id = boundary["turnId"].as_str().filter(|turn| !turn.is_empty())?;
    let start = lines[..end]
        .iter()
        .rposition(|line| line["subtype"] == "turn_start")
        .map_or(0, |index| index + 1);
    let turn = &lines[start..];
    let display = turn.iter().rposition(is_throttle_display_error)?;
    if turn[display..].iter().any(is_progress) {
        return None;
    }
    let row = &turn[display];
    let value = &row["value"];
    let text = |key: &str| value[key].as_str().map(str::to_owned);
    let record = row["id"]
        .as_str()
        .or_else(|| row["timestamp"].as_str())
        .unwrap_or_default();
    Some(
        ThrottledTurn::builder()
            .turn_id(turn_id)
            .record(record)
            .message(text("message").unwrap_or_else(|| "Kiro throttled the request".to_owned()))
            .maybe_error_type(text("errorType"))
            .maybe_retry_error_type(text("retryErrorType"))
            .maybe_retry_after_secs(retry_after_secs(value))
            .maybe_at(row["timestamp"].as_str())
            .build(),
    )
}

#[cfg(test)]
#[path = "throttle_turn_tests.rs"]
mod tests;
