//! Fresh, model-scoped admission evidence, separate from cached display readings.
//! No result reserves capacity: another request can consume it immediately.
use std::time::{Duration, Instant};

use serde_json::Value;

const EXHAUSTION_HORIZON_S: i64 = 900;

/// No provider output or credential material is carried in failure values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionFailure {
    Unknown,
    Authentication,
    Network,
    Timeout,
    NotInstalled,
    UnsupportedModel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmissionOutcome {
    Verified,
    Exhausted { resets_at_epoch_s: Option<i64> },
    Failed(AdmissionFailure),
}

/// Local elapsed time includes credential resolution and transport startup.
/// `requests` counts quota/inference operations, excluding protocol handshake
/// and any opaque vendor CLI retries. No worker execution is created.
#[derive(Debug, Clone)]
pub struct AdmissionReport {
    pub outcome: AdmissionOutcome,
    pub requests: u32,
    pub elapsed: Duration,
}

impl AdmissionReport {
    pub fn new(outcome: AdmissionOutcome, requests: u32, started: Instant) -> Self {
        Self {
            outcome,
            requests,
            elapsed: started.elapsed(),
        }
    }
}

pub(crate) fn unknown() -> AdmissionOutcome {
    AdmissionOutcome::Failed(AdmissionFailure::Unknown)
}

/// Validate every required window before allowing admission. An observed
/// exhaustion remains actionable even when another window is missing.
fn windows(values: impl IntoIterator<Item = Option<(f64, Option<i64>)>>) -> AdmissionOutcome {
    let mut missing = false;
    let mut exhausted = false;
    let mut reset = None;
    let mut count = 0;
    for value in values {
        count += 1;
        match value {
            Some((used, at)) if used.is_finite() && used >= 0.0 => {
                if used >= 100.0 {
                    exhausted = true;
                    reset = reset.max(at);
                }
            }
            _ => missing = true,
        }
    }
    if exhausted {
        AdmissionOutcome::Exhausted {
            resets_at_epoch_s: reset,
        }
    } else if missing || count == 0 {
        unknown()
    } else {
        AdmissionOutcome::Verified
    }
}

/// Require complete plan evidence, including any individual spending cap.
///
/// The `"codex"` plan group (`applies_to_dispatch == true`: `codex:primary`,
/// `codex:secondary`, and any `codex:individual` spending cap) always gates
/// admission. Any non-plan metered limit group (`limitId != "codex"`) is
/// model-specific and gates admission only when its `limitId` or `limitName`
/// matches `model` (ASCII case-insensitive); when one matches, its `primary`
/// and `secondary` windows (plus any individual cap) are also required.
/// Models with no dedicated metered limit group are governed by the complete
/// `"codex"` plan windows.
pub fn codex(value: &Value, model: &str) -> AdmissionOutcome {
    use boss_protocol::{DriverQuotaFailureKind, DriverQuotaOutcome};
    let reading = match crate::windows::codex(value) {
        DriverQuotaOutcome::Reading(reading) => reading,
        DriverQuotaOutcome::Unavailable {
            kind: DriverQuotaFailureKind::NotAuthenticated,
            ..
        } => return AdmissionOutcome::Failed(AdmissionFailure::Authentication),
        _ => return unknown(),
    };
    let relevant = |w: &&boss_protocol::DriverQuotaLimit| {
        !w.applies_to_dispatch
            && (w
                .id
                .rsplit_once(':')
                .is_some_and(|(id, _)| id.eq_ignore_ascii_case(model))
                || w.model_group
                    .as_deref()
                    .is_some_and(|name| name.eq_ignore_ascii_case(model)))
    };
    let mut required = vec!["codex:primary".to_owned(), "codex:secondary".to_owned()];
    // Discover groups from the response, including groups with no emitted windows.
    let groups: std::collections::BTreeSet<_> = value
        .get("rateLimits")
        .map(|limits| crate::windows::codex_group(limits, None))
        .into_iter()
        .chain(
            value
                .get("rateLimitsByLimitId")
                .and_then(Value::as_object)
                .into_iter()
                .flat_map(|groups| {
                    groups
                        .iter()
                        .map(|(id, limits)| crate::windows::codex_group(limits, Some(id)))
                }),
        )
        .filter(|(id, name)| {
            *id != "codex"
                && (id.eq_ignore_ascii_case(model) || name.is_some_and(|name| name.eq_ignore_ascii_case(model)))
        })
        .map(|(id, _)| id)
        .collect();
    for group in &groups {
        required.extend([format!("{group}:primary"), format!("{group}:secondary")]);
    }
    let selected: Vec<_> = reading
        .windows
        .iter()
        .filter(|w| w.applies_to_dispatch || relevant(w))
        .cloned()
        .collect();
    complete(
        &selected,
        &required.iter().map(String::as_str).collect::<Vec<_>>(),
        false,
    )
}

/// Antigravity admission uses the shared provider window parser.
/// Gemini ids check `gemini-*` windows; Claude ids check `3p-*` windows.
pub fn agy(stdout: &str, model: &str) -> AdmissionOutcome {
    let expected: [(&str, boss_protocol::DriverQuotaWindow); 2] = if model.starts_with("gemini-") {
        [
            ("gemini-5h", boss_protocol::DriverQuotaWindow::from_minutes(300)),
            ("gemini-weekly", boss_protocol::DriverQuotaWindow::Weekly),
        ]
    } else if model.starts_with("claude-") {
        [
            ("3p-5h", boss_protocol::DriverQuotaWindow::from_minutes(300)),
            ("3p-weekly", boss_protocol::DriverQuotaWindow::Weekly),
        ]
    } else {
        return AdmissionOutcome::Failed(AdmissionFailure::UnsupportedModel);
    };
    let boss_protocol::DriverQuotaOutcome::Reading(reading) = crate::agy::parse_usage_json(stdout) else {
        return unknown();
    };
    let required: Vec<&str> = expected.iter().map(|(id, _)| *id).collect();
    let limits: Vec<_> = reading
        .windows
        .into_iter()
        .filter(|w| required.iter().any(|id| w.id == *id))
        .collect();
    let valid = expected.iter().all(|(id, duration)| {
        let matches: Vec<_> = limits.iter().filter(|w| w.id == *id).collect();
        matches.len() == 1 && matches[0].window == *duration
    });
    // A full Antigravity allowance needs no reset instant, including when the
    // provider omits it or supplies an epoch-zero placeholder.
    let result = complete(&limits, &required, true);
    if !valid && result == AdmissionOutcome::Verified {
        unknown()
    } else {
        result
    }
}

fn complete(
    limits: &[boss_protocol::DriverQuotaLimit],
    required: &[&str],
    allow_unused_without_reset: bool,
) -> AdmissionOutcome {
    let mut readings: Vec<_> = limits
        .iter()
        .map(|w| {
            let exhausted = w.used_percent.is_finite() && w.used_percent >= 100.0;
            let valid_window =
                w.id.ends_with(":individual") || w.window != boss_protocol::DriverQuotaWindow::Other { minutes: 0 };
            let complete_reset = w.resets_at_epoch_s.is_some() || (allow_unused_without_reset && w.used_percent == 0.0);
            (exhausted || (valid_window && complete_reset)).then_some((w.used_percent, w.resets_at_epoch_s))
        })
        .collect();
    for id in required {
        if limits.iter().filter(|w| w.id == *id).count() != 1 {
            readings.push(None);
        }
    }
    windows(readings)
}

/// Only a completed inference is proof; a usage report or a nominally
/// successful envelope without output tokens is insufficient.
pub fn claude(stdout: &str) -> AdmissionOutcome {
    let mut result = unknown();
    for line in stdout.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return unknown();
        };
        if v["type"] == "rate_limit_event" && v["rate_limit_info"]["status"] == "rejected" {
            result = AdmissionOutcome::Exhausted {
                resets_at_epoch_s: v["rate_limit_info"]["resetsAt"].as_i64(),
            };
        }
        if v["type"] == "result"
            && v["subtype"] == "success"
            && v["is_error"] == false
            && v["num_turns"].as_u64().is_some_and(|n| n > 0)
            && v["usage"]["output_tokens"].as_u64().is_some_and(|n| n > 0)
        {
            return AdmissionOutcome::Verified;
        }
        match v["error"].as_str().or_else(|| v["error"]["type"].as_str()) {
            Some("authentication_error" | "authentication_failed") => {
                return AdmissionOutcome::Failed(AdmissionFailure::Authentication);
            }
            Some("billing_error") => {
                return AdmissionOutcome::Exhausted {
                    resets_at_epoch_s: None,
                };
            }
            Some("api_connection_error") => return AdmissionOutcome::Failed(AdmissionFailure::Network),
            _ => {}
        }
        // Inspect provider text rather than accepting an API throttle as quota
        // exhaustion. Both consumers use the same Claude Code vocabulary.
        let text = v["result"].as_str().map(str::to_owned).unwrap_or_else(|| {
            v["message"]["content"]
                .as_array()
                .map(|blocks| {
                    blocks
                        .iter()
                        .filter_map(|b| b["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default()
        });
        if let Some(kind) = boss_engine_utils::claude_limit::classify(&text) {
            let now = crate::now_epoch_s();
            let (reset, retry) = boss_engine_utils::reset_time::parse_reset_fields(&text, now);
            if kind == boss_engine_utils::claude_limit::LimitKind::QuotaExhausted
                || retry.is_some_and(|s| s > EXHAUSTION_HORIZON_S as u64)
                || reset.is_some_and(|s| s.saturating_sub(now) > EXHAUSTION_HORIZON_S)
            {
                return AdmissionOutcome::Exhausted {
                    resets_at_epoch_s: reset,
                };
            }
            return unknown();
        }
        if matches!(v["error"].as_str(), Some("rate_limit" | "rate_limit_error")) {
            return unknown();
        }
    }
    result
}

fn grok_quota_error(body: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    matches!(
        value["error"]["code"]
            .as_str()
            .or_else(|| value["error"]["type"].as_str()),
        Some("insufficient_quota" | "quota_exceeded" | "quota_exhausted")
    )
}

/// HTTP success alone does not prove an inference completed.
pub fn grok(status: u16, body: &str, retry_after_epoch_s: Option<i64>) -> AdmissionOutcome {
    grok_at(crate::now_epoch_s(), status, body, retry_after_epoch_s)
}

fn grok_at(now: i64, status: u16, body: &str, retry_after_epoch_s: Option<i64>) -> AdmissionOutcome {
    match status {
        401 | 403 => return AdmissionOutcome::Failed(AdmissionFailure::Authentication),
        429 if retry_after_epoch_s.is_some_and(|at| at.saturating_sub(now) > EXHAUSTION_HORIZON_S)
            || grok_quota_error(body) =>
        {
            return AdmissionOutcome::Exhausted {
                resets_at_epoch_s: retry_after_epoch_s,
            };
        }
        429 => return unknown(),
        500..=599 => return AdmissionOutcome::Failed(AdmissionFailure::Network),
        200..=299 => {}
        _ => return unknown(),
    }
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return unknown();
    };
    if v["choices"].as_array().is_some_and(|choices| {
        choices.iter().any(|choice| {
            choice["message"]["role"] == "assistant"
                && (choice["message"]["content"].as_str().is_some_and(|s| !s.is_empty())
                    || v["usage"]["completion_tokens"].as_u64().is_some_and(|n| n > 0))
                && matches!(choice["finish_reason"].as_str(), Some("stop" | "length"))
        })
    }) {
        AdmissionOutcome::Verified
    } else {
        unknown()
    }
}

#[cfg(test)]
mod tests;
