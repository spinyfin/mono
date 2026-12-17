//! Preserve independent provider windows instead of selecting one allowance.
use boss_engine_utils::reset_time::parse_claude_reset_epoch;
use boss_protocol::{
    CodexCredits, DriverCreditState, DriverQuotaFailureKind, DriverQuotaLimit, DriverQuotaOutcome, DriverQuotaReading,
    DriverQuotaWindow,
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
                .covers_all_models(group.is_some_and(|g| g.eq_ignore_ascii_case("all models")))
                // Only the default Sonnet/Opus table gates driver-wide routing.
                .applies_to_dispatch(group.is_none_or(|g| {
                    let group = g.to_ascii_lowercase();
                    group == "all models" || group.contains("sonnet") || group.contains("opus")
                }))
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
    let mut reading = DriverQuotaReading::from_windows(windows, 0);
    reading.credits = codex_credits(result);
    DriverQuotaOutcome::Reading(reading)
}

/// Credits belong to the `codex` plan snapshot. A missing or malformed
/// `credits` object is no observation, leaving quota-only policy in place;
/// it never fails the quota reading itself.
fn codex_credits(result: &serde_json::Value) -> Option<DriverCreditState> {
    let plan = result
        .get("rateLimits")
        .into_iter()
        .filter(|limits| codex_group(limits, None).0 == "codex")
        .chain(result.get("rateLimitsByLimitId").and_then(|groups| groups.get("codex")))
        .find(|limits| limits.get("credits").is_some_and(|c| !c.is_null()))?;
    let credits = plan.get("credits")?;
    let has_credits = credits.get("hasCredits")?.as_bool()?;
    let unlimited = credits.get("unlimited")?.as_bool()?;
    let balance = credits
        .get("balance")
        .and_then(|v| v.as_str())
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|n| n.is_finite() && *n >= 0.0);
    // Only the plan-limit marker is compatible with spending credits; the
    // workspace credit / usage-cap markers, and any new one, are not.
    let reached = plan
        .get("rateLimitReachedType")
        .filter(|v| !v.is_null())
        .is_some_and(|v| v.as_str() != Some("rate_limit_reached"));
    let spend_capped = plan.get("spendControlReached").and_then(|v| v.as_bool()) == Some(true)
        || plan
            .get("individualLimit")
            .and_then(|v| v.get("remainingPercent"))
            .and_then(|v| v.as_f64())
            .is_some_and(|remaining| remaining <= 0.0);
    let funded = has_credits && (unlimited || balance.is_some_and(|n| n > 0.0));
    Some(DriverCreditState {
        claude: None,
        codex: Some(CodexCredits {
            unlimited,
            payable: funded && !reached && !spend_capped,
        }),
        enabled: None,
        remaining_credits: balance.map(|n| n as u64),
    })
}

/// Identity is available even when the provider omits every quota window.
pub(crate) fn codex_group<'a>(limits: &'a serde_json::Value, map_id: Option<&'a str>) -> (&'a str, Option<&'a str>) {
    // Legacy plan snapshots omit the id; the named plan copy is `codex`.
    let group = limits
        .get("limitId")
        .and_then(|v| v.as_str())
        .or(map_id)
        .unwrap_or("codex");
    let label = limits.get("limitName").and_then(|v| v.as_str()).or(Some(group));
    (group, label)
}

fn codex_windows(
    limits: &serde_json::Value,
    map_id: Option<&str>,
    windows: &mut Vec<DriverQuotaLimit>,
) -> Result<(), &'static str> {
    let (group, group_label) = codex_group(limits, map_id);
    let applies = group == "codex";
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
        let id = format!("{group}:{slot}");
        let limit = DriverQuotaLimit::builder()
            .id(id.clone())
            .label(slot)
            .maybe_model_group(group_label.map(str::to_owned))
            .applies_to_dispatch(applies)
            .covers_all_models(applies)
            .used_percent(used)
            .window(DriverQuotaWindow::from_minutes(minutes))
            .maybe_resets_at_epoch_s(reset)
            .source(SOURCE_CODEX)
            .build();
        if let Some(existing) = windows.iter().find(|w| w.id == id) {
            if !same_quota(existing, &limit) {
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
        let id = format!("{group}:individual");
        let window = DriverQuotaLimit::builder()
            .id(id.clone())
            .label("Individual spending limit")
            .maybe_model_group(group_label.map(str::to_owned))
            .applies_to_dispatch(applies)
            .covers_all_models(applies)
            .used_percent(100.0 - remaining)
            .window(DriverQuotaWindow::Other { minutes: 0 })
            .resets_at_epoch_s(reset)
            .source(SOURCE_CODEX)
            .build();
        if let Some(existing) = windows.iter().find(|w| w.id == id) {
            if !same_quota(existing, &window) {
                return Err("Codex reported conflicting copies of an individual limit");
            }
        } else {
            windows.push(window);
        }
    }
    Ok(())
}

fn same_quota(a: &DriverQuotaLimit, b: &DriverQuotaLimit) -> bool {
    a.used_percent == b.used_percent && a.window == b.window && a.resets_at_epoch_s == b.resets_at_epoch_s
}

fn malformed(reason: &str) -> DriverQuotaOutcome {
    unavailable(DriverQuotaFailureKind::Unparseable, reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opt_in_claude_windows_do_not_gate_default_models() {
        let DriverQuotaOutcome::Reading(reading) = claude(
            "Current session: 0% used\nCurrent week (all models): 0% used\nCurrent week (Sonnet): 5% used\nCurrent week (Fable): 100% used",
            100,
        ) else {
            panic!("expected reading")
        };
        assert_eq!(
            reading
                .windows
                .iter()
                .map(|w| w.applies_to_dispatch)
                .collect::<Vec<_>>(),
            vec![true, true, true, false]
        );
        assert_eq!(
            reading.windows.iter().map(|w| w.is_summary).collect::<Vec<_>>(),
            vec![false, true, false, false],
            "the all-models week is the provider-selected summary"
        );
        assert!(reading.windows[1].covers_all_models);
        assert!(!reading.windows[2].covers_all_models);
        assert!(
            !reading
                .windows
                .iter()
                .any(|w| w.applies_to_dispatch && w.exhausted_at(100))
        );
    }

    #[test]
    fn codex_credits_are_payable_only_with_a_balance_and_no_cap() {
        let funded = serde_json::json!({"hasCredits": true, "unlimited": false, "balance": "29996.3400295000"});
        let empty = serde_json::json!({"hasCredits": false, "unlimited": false, "balance": "0"});
        let unlimited = serde_json::json!({"hasCredits": true, "unlimited": true, "balance": null});
        for (credits, extra, expected) in [
            (funded.clone(), serde_json::json!({}), Some(true)),
            (
                funded.clone(),
                serde_json::json!({"rateLimitReachedType": "rate_limit_reached"}),
                Some(true),
            ),
            (unlimited, serde_json::json!({}), Some(true)),
            (empty, serde_json::json!({}), Some(false)),
            (
                funded.clone(),
                serde_json::json!({"spendControlReached": true}),
                Some(false),
            ),
            (
                funded.clone(),
                serde_json::json!({"rateLimitReachedType": "workspace_member_credits_depleted"}),
                Some(false),
            ),
            (
                funded,
                serde_json::json!({"individualLimit": {"remainingPercent": 0, "resetsAt": 9000}}),
                Some(false),
            ),
            (serde_json::Value::Null, serde_json::json!({}), None),
            (serde_json::json!({"balance": "50"}), serde_json::json!({}), None),
        ] {
            let mut plan = serde_json::json!({"primary": {"usedPercent": 100}, "credits": credits});
            plan.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            let DriverQuotaOutcome::Reading(reading) = codex(&serde_json::json!({"rateLimits": plan})) else {
                panic!("expected reading: {plan}")
            };
            assert_eq!(
                reading.credits.and_then(|c| c.codex).map(|c| c.payable),
                expected,
                "{plan}"
            );
        }
    }

    #[test]
    fn codex_weekly_plan_scope_is_independent_of_summary() {
        let DriverQuotaOutcome::Reading(reading) = codex(&serde_json::json!({
            "rateLimits": {
                "primary": {"usedPercent": 5, "windowDurationMins": 300},
                "secondary": {"usedPercent": 10, "windowDurationMins": 10080}
            },
            "rateLimitsByLimitId": {
                "other": {"secondary": {"usedPercent": 20, "windowDurationMins": 10080}}
            }
        })) else {
            panic!("expected reading")
        };
        let weekly = reading.windows.iter().find(|w| w.id == "codex:secondary").unwrap();
        assert_eq!(weekly.window, DriverQuotaWindow::Weekly);
        assert!(weekly.covers_all_models);
        assert!(!weekly.is_summary);
        assert!(
            !reading
                .windows
                .iter()
                .find(|w| w.id == "other:secondary")
                .unwrap()
                .covers_all_models
        );
    }

    #[test]
    fn claude_family_label_variants_gate_dispatch() {
        // These family labels are synthetic, not taken from a captured /usage fixture.
        for family in ["Sonnet only", "Opus only", "SONNET"] {
            let report = format!("Current week ({family}): 100% used");
            let DriverQuotaOutcome::Reading(reading) = claude(&report, 100) else {
                panic!("expected reading")
            };
            assert_eq!(reading.windows.len(), 1);
            assert!(reading.windows[0].applies_to_dispatch);
            assert!(reading.windows[0].exhausted_at(100));
        }
    }

    #[test]
    fn codex_plan_copies_ignore_metadata_and_other_limits_are_display_only() {
        for with_id in [false, true] {
            let mut plan = serde_json::json!({"limitName":"Codex plan", "primary":{"usedPercent":5,"windowDurationMins":300,"resetsAt":1000}});
            if with_id {
                plan["limitId"] = "codex".into();
            }
            let outcome = codex(&serde_json::json!({
                "rateLimits":plan,
                "rateLimitsByLimitId":{
                    "codex":{"primary":{"usedPercent":5,"windowDurationMins":300,"resetsAt":1000}},
                    "other":{"primary":{"usedPercent":100,"windowDurationMins":10080,"resetsAt":9000}}
                }
            }));
            let DriverQuotaOutcome::Reading(reading) = outcome else {
                panic!("expected reading: {outcome:?}")
            };
            assert_eq!(reading.windows.len(), 2);
            assert_eq!(
                reading.windows.iter().map(|w| w.is_summary).collect::<Vec<_>>(),
                vec![true, false],
                "the first window remains the compatibility summary"
            );
            assert!(
                !reading
                    .windows
                    .iter()
                    .any(|w| w.applies_to_dispatch && w.exhausted_at(100))
            );
        }
    }
}
