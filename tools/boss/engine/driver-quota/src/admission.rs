//! Fresh, model-scoped admission evidence, separate from cached display readings.
//! No result reserves capacity: another request can consume it immediately.
use std::time::{Duration, Instant};

use serde_json::Value;

/// No provider output or credential material is carried in failure values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionFailure {
    Unknown,
    Authentication,
    Network,
    Timeout,
    NotInstalled,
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
            Some((used, at)) if used.is_finite() && (0.0..=100.0).contains(&used) => {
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
pub fn codex(value: &Value) -> AdmissionOutcome {
    let boss_protocol::DriverQuotaOutcome::Reading(reading) = crate::windows::codex(value) else {
        return unknown();
    };
    complete(&reading.windows, &["codex:primary", "codex:secondary"])
}

/// Gemini admission uses the shared provider window parser.
pub fn agy(stdout: &str, model: &str) -> AdmissionOutcome {
    if !model.starts_with("gemini-") {
        return unknown();
    }
    let boss_protocol::DriverQuotaOutcome::Reading(reading) = crate::agy::parse_usage_json(stdout) else {
        return unknown();
    };
    complete(&reading.windows, &["gemini-weekly", "gemini-5h"])
}

fn complete(limits: &[boss_protocol::DriverQuotaLimit], required: &[&str]) -> AdmissionOutcome {
    let mut readings: Vec<_> = limits
        .iter()
        .filter(|w| w.applies_to_dispatch)
        .map(|w| {
            let valid_window =
                w.id.ends_with(":individual") || w.window != boss_protocol::DriverQuotaWindow::Other { minutes: 0 };
            (valid_window && w.resets_at_epoch_s.is_some()).then_some((w.used_percent, w.resets_at_epoch_s))
        })
        .collect();
    for id in required {
        if !limits.iter().any(|w| w.id == *id) {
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
            return AdmissionOutcome::Exhausted {
                resets_at_epoch_s: v["rate_limit_info"]["resetsAt"].as_i64(),
            };
        }
        if v["type"] == "result" {
            result = if v["subtype"] == "success"
                && v["is_error"] == false
                && v["num_turns"].as_u64().is_some_and(|n| n > 0)
                && v["usage"]["output_tokens"].as_u64().is_some_and(|n| n > 0)
            {
                AdmissionOutcome::Verified
            } else {
                unknown()
            };
        }
        match v["error"].as_str().or_else(|| v["error"]["type"].as_str()) {
            Some("authentication_error" | "authentication_failed") => {
                return AdmissionOutcome::Failed(AdmissionFailure::Authentication);
            }
            Some("rate_limit_error") => {
                return AdmissionOutcome::Exhausted {
                    resets_at_epoch_s: v["resets_at"].as_i64(),
                };
            }
            Some("api_connection_error") => return AdmissionOutcome::Failed(AdmissionFailure::Network),
            _ => {}
        }
    }
    result
}

/// HTTP success alone does not prove an inference completed.
pub fn grok(status: u16, body: &str, retry_after_epoch_s: Option<i64>) -> AdmissionOutcome {
    match status {
        401 | 403 => return AdmissionOutcome::Failed(AdmissionFailure::Authentication),
        429 => {
            return AdmissionOutcome::Exhausted {
                resets_at_epoch_s: retry_after_epoch_s,
            };
        }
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
