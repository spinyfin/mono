//! Preserve independent provider windows instead of selecting one allowance.
use boss_engine_utils::reset_time::parse_claude_reset_epoch;
use boss_protocol::{
    DriverQuotaFailureKind, DriverQuotaLimit, DriverQuotaOutcome, DriverQuotaReading, DriverQuotaWindow,
};

use crate::parse::{SOURCE_CLAUDE, SOURCE_CODEX, unavailable};

pub(crate) fn claude(report: &str, now: i64) -> DriverQuotaOutcome {
    if report.contains("not logged in") || report.contains("/login") {
        return unavailable(DriverQuotaFailureKind::NotAuthenticated, "Claude Code is not logged in");
    }
    let mut windows = Vec::new();
    for line in report.lines().map(str::trim) {
        let Some((label, rest)) = line.split_once(':') else {
            continue;
        };
        let (window, group) = if label == "Current session" {
            (DriverQuotaWindow::from_minutes(300), None)
        } else if let Some(group) = label.strip_prefix("Current week (").and_then(|s| s.strip_suffix(')')) {
            (DriverQuotaWindow::Weekly, Some(group))
        } else {
            continue;
        };
        let Some((percent, tail)) = rest.split_once('%') else {
            return malformed("Claude quota window had no percentage");
        };
        let Some(used) = percent
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|p| p.is_finite() && *p >= 0.0)
        else {
            return malformed("Claude quota window had an invalid percentage");
        };
        let reset_text = tail
            .split_once("resets")
            .map(|(_, s)| s.trim())
            .filter(|s| !s.is_empty());
        let reset = reset_text.and_then(|s| parse_claude_reset_epoch(s, now));
        windows.push(
            DriverQuotaLimit::builder()
                .id(label)
                .label(label)
                .maybe_model_group(group.map(str::to_owned))
                .applies_to_dispatch(true)
                .used_percent(used)
                .window(window)
                .maybe_resets_at_epoch_s(reset)
                .maybe_resets_at_text(reset_text.filter(|_| reset.is_none()).map(str::to_owned))
                .source(SOURCE_CLAUDE)
                .build(),
        );
    }
    if windows.is_empty() {
        return malformed("`/usage` output had no quota windows");
    }
    let summary = windows
        .iter()
        .position(|w| w.label == "Current week (all models)")
        .unwrap_or(0);
    DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(windows, summary))
}

pub(crate) fn codex(result: &serde_json::Value) -> DriverQuotaOutcome {
    if result.get("rateLimits").is_none() && result.get("rateLimitsByLimitId").is_none() {
        return malformed("app-server reply had no `rateLimits` object");
    }
    let mut windows = Vec::new();
    if let Some(limits) = result.get("rateLimits").filter(|v| !v.is_null())
        && let Err(reason) = codex_windows(limits, None, &mut windows)
    {
        return malformed(reason);
    }
    if let Some(groups) = result.get("rateLimitsByLimitId").filter(|v| !v.is_null()) {
        let Some(groups) = groups.as_object() else {
            return malformed("`rateLimitsByLimitId` was not an object");
        };
        for (id, limits) in groups {
            if let Err(reason) = codex_windows(limits, Some(id), &mut windows) {
                return malformed(reason);
            }
        }
    }
    if windows.is_empty() {
        return unavailable(
            DriverQuotaFailureKind::NotAuthenticated,
            "Codex reported no plan rate limit — sign in with `codex login`",
        );
    }
    DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(windows, 0))
}

fn codex_windows(
    limits: &serde_json::Value,
    map_id: Option<&str>,
    windows: &mut Vec<DriverQuotaLimit>,
) -> Result<(), &'static str> {
    let group = limits.get("limitId").and_then(|v| v.as_str()).or(map_id);
    let group_label = limits.get("limitName").and_then(|v| v.as_str()).or(group);
    for slot in ["primary", "secondary"] {
        let Some(value) = limits.get(slot).filter(|v| !v.is_null()) else {
            continue;
        };
        let used = value
            .get("usedPercent")
            .and_then(|v| v.as_f64())
            .filter(|p| p.is_finite() && *p >= 0.0)
            .ok_or("Codex quota window had no valid `usedPercent`")?;
        let minutes = match value.get("windowDurationMins").filter(|v| !v.is_null()) {
            Some(v) => v
                .as_u64()
                .and_then(|m| u32::try_from(m).ok())
                .ok_or("Codex quota window had an invalid duration")?,
            None => 0,
        };
        let reset = match value.get("resetsAt").filter(|v| !v.is_null()) {
            Some(v) => Some(v.as_i64().ok_or("Codex quota window had an invalid reset")?),
            None => None,
        };
        let id = format!("{}:{slot}", group.unwrap_or("plan"));
        let limit = DriverQuotaLimit::builder()
            .id(id.clone())
            .label(slot)
            .maybe_model_group(group_label.map(str::to_owned))
            .applies_to_dispatch(true)
            .used_percent(used)
            .window(DriverQuotaWindow::from_minutes(minutes))
            .maybe_resets_at_epoch_s(reset)
            .source(SOURCE_CODEX)
            .build();
        if let Some(existing) = windows.iter().find(|w| w.id == id) {
            if existing != &limit {
                return Err("Codex reported conflicting copies of a quota window");
            }
        } else {
            windows.push(limit);
        }
    }
    if let Some(value) = limits.get("individualLimit").filter(|v| !v.is_null()) {
        let remaining = value
            .get("remainingPercent")
            .and_then(|v| v.as_f64())
            .filter(|p| p.is_finite() && (0.0..=100.0).contains(p))
            .ok_or("Codex individual limit had an invalid remaining percentage")?;
        let reset = value
            .get("resetsAt")
            .and_then(|v| v.as_i64())
            .ok_or("Codex individual limit had no reset")?;
        let id = format!("{}:individual", group.unwrap_or("plan"));
        let window = DriverQuotaLimit::builder()
            .id(id.clone())
            .label("Individual spending limit")
            .maybe_model_group(group_label.map(str::to_owned))
            .applies_to_dispatch(true)
            .used_percent(100.0 - remaining)
            .window(DriverQuotaWindow::Other { minutes: 0 })
            .resets_at_epoch_s(reset)
            .source(SOURCE_CODEX)
            .build();
        if let Some(existing) = windows.iter().find(|w| w.id == id) {
            if existing != &window {
                return Err("Codex reported conflicting copies of an individual limit");
            }
        } else {
            windows.push(window);
        }
    }
    Ok(())
}

fn malformed(reason: &str) -> DriverQuotaOutcome {
    unavailable(DriverQuotaFailureKind::Unparseable, reason)
}
