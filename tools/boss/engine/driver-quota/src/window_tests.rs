use crate::{agy, parse};
use boss_protocol::{DriverQuotaOutcome, DriverQuotaWindow};

#[test]
fn agy_preserves_every_captured_group_and_window() {
    let DriverQuotaOutcome::Reading(reading) = agy::parse_usage_json(include_str!("agy_usage_fixture.json")) else {
        panic!("reading")
    };
    assert_eq!(reading.windows.len(), 3);
    let windows = &reading.windows;
    assert_eq!(windows[0].id, "gemini-weekly");
    assert_eq!(windows[1].id, "gemini-5h");
    assert_eq!(windows[1].window, DriverQuotaWindow::from_minutes(300));
    assert_eq!(windows[1].resets_at_epoch_s, Some(1795232069));
    assert_eq!(windows[1].model_group.as_deref(), Some("Gemini Models"));
    assert_eq!(windows[2].id, "3p-weekly");
    assert!(!windows[2].applies_to_dispatch);
    assert_eq!(windows[2].used_percent, 0.0);
}

#[test]
fn agy_exhausted_five_hour_limit_does_not_disappear_behind_a_healthy_week() {
    let mut fixture: serde_json::Value = serde_json::from_str(include_str!("agy_usage_fixture.json")).unwrap();
    fixture["command"]["data"]["groups"][0]["buckets"][1]["remaining_fraction"] = 0.into();
    let DriverQuotaOutcome::Reading(reading) = agy::parse_usage_json(&fixture.to_string()) else {
        panic!("reading")
    };
    assert!(reading.used_percent < 1.0);
    assert!(reading.windows[1].exhausted_at(1795232000));
    assert!(!reading.windows[1].exhausted_at(1795232069));
}

#[test]
fn unknown_agy_windows_keep_the_provider_label_without_claiming_a_duration() {
    let mut fixture: serde_json::Value = serde_json::from_str(include_str!("agy_usage_fixture.json")).unwrap();
    fixture["command"]["data"]["groups"][0]["buckets"][1]["window"] = "burst".into();
    let DriverQuotaOutcome::Reading(reading) = agy::parse_usage_json(&fixture.to_string()) else {
        panic!("reading")
    };
    assert_eq!(reading.windows[1].label, "burst");
    assert_eq!(reading.windows[1].window, DriverQuotaWindow::Other { minutes: 0 });
}

// Synthetic values in the installed CLI's generated GetAccountRateLimitsResponse
// schema (2026-12-03): primary/secondary are RateLimitWindow, independent of
// their duration; rateLimitsByLimitId repeats snapshots by metered limit ID.
#[test]
fn codex_keeps_secondary_groups_and_individual_limits_without_duplicate_plan_rows() {
    let plan = serde_json::json!({
        "limitId": "codex", "limitName": "Codex",
        "primary": {"usedPercent": 100, "windowDurationMins": 300, "resetsAt": 2000},
        "secondary": {"usedPercent": 26, "windowDurationMins": 10080, "resetsAt": 9000},
        "individualLimit": {"remainingPercent": 70, "used": "30", "limit": "100", "resetsAt": 12000}
    });
    let result = serde_json::json!({"rateLimits": plan, "rateLimitsByLimitId": {
        "codex": plan,
        "other": {"primary": {"usedPercent": 12, "windowDurationMins": null, "resetsAt": null}}
    }});
    let DriverQuotaOutcome::Reading(reading) = parse::parse_codex_rate_limits(&result) else {
        panic!("reading")
    };
    assert_eq!(reading.windows.len(), 4);
    assert_eq!(reading.window, DriverQuotaWindow::from_minutes(300));
    assert!(reading.windows[0].exhausted_at(1000));
    assert_eq!(reading.windows[1].window, DriverQuotaWindow::Weekly);
    assert_eq!(reading.windows[1].resets_at_epoch_s, Some(9000));
    assert_eq!(reading.windows[2].label, "Individual spending limit");
    assert_eq!(reading.windows[2].used_percent, 30.0);
    assert_eq!(reading.windows[3].id, "other:primary");
    assert_eq!(reading.windows[3].window, DriverQuotaWindow::Other { minutes: 0 });
}

#[test]
fn malformed_additional_window_fails_instead_of_showing_a_healthy_partial_reading() {
    for result in [
        serde_json::json!({"rateLimits": {"primary": {"usedPercent": 0}, "secondary": {"resetsAt": 2000}}}),
        serde_json::json!({"rateLimits": {"primary": {"usedPercent": 0}}, "rateLimitsByLimitId": []}),
    ] {
        assert!(matches!(
            parse::parse_codex_rate_limits(&result),
            DriverQuotaOutcome::Unavailable { .. }
        ));
    }
    assert!(matches!(
        parse::parse_claude_usage_report("Current week (all models): 0% used\nCurrent session: NaN% used", 1000),
        DriverQuotaOutcome::Unavailable { .. }
    ));
}
