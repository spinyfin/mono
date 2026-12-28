//! agy 1.5.10 local `/usage` JSON: provider fractions, not token accounting.
use boss_protocol::{
    DRIVER_SLUG_AGY, DRIVER_SLUG_AGY_3P, DriverCreditState, DriverQuotaEntry, DriverQuotaFailureKind, DriverQuotaLimit,
    DriverQuotaOutcome, DriverQuotaReading, DriverQuotaWindow,
};

use crate::parse::unavailable;

// agy can report a small provider accounting overshoot (observed 1.0000765).
// Bound the tolerance to one percentage point; never allow negative usage.
const MAX_REMAINING_FRACTION: f64 = 1.01;

/// Preserve all reported groups and buckets. Combined form: Gemini gates `agy`
/// dispatch; third-party buckets stay display-only until [`fanout_entry`].
pub fn parse_usage_json(stdout: &str) -> DriverQuotaOutcome {
    let malformed = || unavailable(DriverQuotaFailureKind::Unparseable, "Unrecognized agy quota output");
    let Ok(payload) = serde_json::from_str::<serde_json::Value>(stdout) else {
        return malformed();
    };
    if payload.get("status").and_then(|v| v.as_str()) != Some("SUCCESS") {
        return unavailable(
            DriverQuotaFailureKind::ProbeFailed,
            "agy could not report quota; check agy sign-in",
        );
    }
    if payload.pointer("/command/name").and_then(|v| v.as_str()) != Some("usage")
        || payload.get("num_turns").and_then(|v| v.as_u64()) != Some(0)
    {
        return malformed();
    }
    let Some(groups) = payload.pointer("/command/data/groups").and_then(|v| v.as_array()) else {
        return malformed();
    };
    let mut windows = Vec::new();
    for (group_index, group) in groups.iter().enumerate() {
        let Some(name) = group.get("name").and_then(|v| v.as_str()) else {
            return malformed();
        };
        let Some(buckets) = group.get("buckets").and_then(|v| v.as_array()) else {
            return malformed();
        };
        for (bucket_index, bucket) in buckets.iter().enumerate() {
            let rejected = |field: &str| {
                // Only known provider bucket ids and scalar numbers are safe to echo.
                let id = bucket
                    .get("id")
                    .and_then(|v| v.as_str())
                    .filter(|id| matches!(*id, "gemini-weekly" | "gemini-5h" | "3p-weekly" | "3p-5h"))
                    .unwrap_or("unrecognized");
                let value = match bucket.get(field) {
                    None => "missing".to_owned(),
                    Some(serde_json::Value::Number(n)) => n.to_string(),
                    Some(serde_json::Value::Null) => "null".to_owned(),
                    Some(serde_json::Value::Bool(v)) => v.to_string(),
                    Some(_) => "[redacted non-numeric value]".to_owned(),
                };
                unavailable(
                    DriverQuotaFailureKind::Unparseable,
                    format!(
                        "Unrecognized agy quota output: bucket {id} (groups[{group_index}].buckets[{bucket_index}]), {field}={value}"
                    ),
                )
            };
            let Some(id) = bucket.get("id").and_then(|v| v.as_str()) else {
                return rejected("id");
            };
            let Some(label) = bucket.get("window").and_then(|v| v.as_str()) else {
                return rejected("window");
            };
            let window = match label {
                "weekly" => DriverQuotaWindow::Weekly,
                "5h" => DriverQuotaWindow::from_minutes(300),
                _ => DriverQuotaWindow::Other { minutes: 0 },
            };
            let Some(remaining) = bucket
                .get("remaining_fraction")
                .and_then(|v| v.as_f64())
                .filter(|r| r.is_finite() && (0.0..=MAX_REMAINING_FRACTION).contains(r))
            else {
                return rejected("remaining_fraction");
            };
            let remaining = remaining.min(1.0);
            let reset = match bucket.get("reset_time") {
                None | Some(serde_json::Value::Null) => None,
                Some(value) if value.as_i64() == Some(0) => None,
                Some(value) => match value
                    .as_str()
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                {
                    // agy reports epoch zero for an unused bucket with no known reset.
                    Some(time) => (time.timestamp() > 0).then_some(time.timestamp()),
                    None => return rejected("reset_time"),
                },
            };
            if windows.iter().any(|w: &DriverQuotaLimit| w.id == id) {
                return malformed();
            }
            windows.push(
                DriverQuotaLimit::builder()
                    .id(id)
                    .label(label)
                    .model_group(name)
                    .applies_to_dispatch(id.starts_with("gemini-"))
                    .used_percent((1.0 - remaining) * 100.0)
                    .window(window)
                    .covers_all_models(window == DriverQuotaWindow::Weekly)
                    .maybe_resets_at_epoch_s(reset)
                    .source("agy --print /usage")
                    .build(),
            );
        }
    }
    if windows.is_empty() {
        return unavailable(DriverQuotaFailureKind::NotReported, "Quota not reported by agy");
    }
    let summary = windows.iter().position(|w| w.id == "gemini-weekly").unwrap_or(0);
    DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(windows, summary))
}

/// Read only a successful zero-turn credits command's nonnegative whole balance.
/// Missing or malformed credits never invalidate the independent quota reading.
pub fn with_credits(
    mut outcome: DriverQuotaOutcome,
    stdout: Option<&str>,
    enabled: Option<bool>,
) -> DriverQuotaOutcome {
    let remaining_credits = stdout.and_then(|text| {
        let payload: serde_json::Value = serde_json::from_str(text).ok()?;
        if payload.get("status")?.as_str()? != "SUCCESS"
            || payload.get("num_turns")?.as_u64()? != 0
            || payload.pointer("/command/name")?.as_str()? != "credits"
        {
            return None;
        }
        payload.pointer("/command/data/remaining_credits")?.as_u64()
    });
    if remaining_credits.is_none() {
        tracing::warn!("agy credit balance unknown: missing or malformed credits response");
    }
    if let DriverQuotaOutcome::Reading(reading) = &mut outcome {
        reading.credits = Some(DriverCreditState {
            codex: None,
            claude: None,
            enabled,
            remaining_credits,
        });
    }
    outcome
}

/// Split one Antigravity `/usage` outcome into `agy` and `agy-3p` entries.
///
/// A failed or malformed read is copied to both slugs. An absent bucket is
/// omitted rather than invented; a slug with no windows is `NotReported`.
/// Unrecognised groups stay display-only under `agy` and are logged.
pub fn fanout_entry(entry: DriverQuotaEntry) -> Vec<DriverQuotaEntry> {
    if entry.driver != DRIVER_SLUG_AGY {
        return vec![entry];
    }
    let observed_at_epoch_s = entry.observed_at_epoch_s;
    let (agy_outcome, third_party_outcome) = fanout_outcome(entry.outcome);
    vec![
        DriverQuotaEntry {
            driver: DRIVER_SLUG_AGY.to_owned(),
            observed_at_epoch_s,
            outcome: agy_outcome,
        },
        DriverQuotaEntry {
            driver: DRIVER_SLUG_AGY_3P.to_owned(),
            observed_at_epoch_s,
            outcome: third_party_outcome,
        },
    ]
}

/// Snapshot slugs produced by one physical probe. The Antigravity `/usage`
/// probe answers for both quota groups.
pub fn snapshot_slugs_for_probe(driver: &str) -> Vec<String> {
    if driver == DRIVER_SLUG_AGY {
        vec![DRIVER_SLUG_AGY.to_owned(), DRIVER_SLUG_AGY_3P.to_owned()]
    } else {
        vec![driver.to_owned()]
    }
}

fn fanout_outcome(outcome: DriverQuotaOutcome) -> (DriverQuotaOutcome, DriverQuotaOutcome) {
    match outcome {
        DriverQuotaOutcome::Unavailable { kind, reason } => (
            DriverQuotaOutcome::Unavailable {
                kind,
                reason: reason.clone(),
            },
            DriverQuotaOutcome::Unavailable { kind, reason },
        ),
        DriverQuotaOutcome::Reading(reading) if reading.windows.is_empty() => (
            DriverQuotaOutcome::Reading(reading),
            unavailable(DriverQuotaFailureKind::NotReported, "Quota not reported by agy"),
        ),
        DriverQuotaOutcome::Reading(reading) => {
            let mut gemini = Vec::new();
            let mut third_party = Vec::new();
            for mut window in reading.windows {
                if window.id.starts_with("gemini-") {
                    window.applies_to_dispatch = true;
                    gemini.push(window);
                } else if window.id.starts_with("3p-") {
                    window.applies_to_dispatch = true;
                    third_party.push(window);
                } else {
                    tracing::info!(
                        bucket_id = %window.id,
                        model_group = window.model_group.as_deref().unwrap_or(""),
                        "agy quota: unknown group kept display-only under agy"
                    );
                    window.applies_to_dispatch = false;
                    gemini.push(window);
                }
            }
            (
                reading_from_windows(gemini, "gemini-weekly", reading.credits),
                reading_from_windows(third_party, "3p-weekly", reading.credits),
            )
        }
    }
}

fn reading_from_windows(
    windows: Vec<DriverQuotaLimit>,
    summary_id: &str,
    credits: Option<DriverCreditState>,
) -> DriverQuotaOutcome {
    if windows.is_empty() {
        return unavailable(DriverQuotaFailureKind::NotReported, "Quota not reported by agy");
    }
    let summary = windows.iter().position(|w| w.id == summary_id).unwrap_or(0);
    let mut reading = DriverQuotaReading::from_windows(windows, summary);
    reading.credits = credits;
    DriverQuotaOutcome::Reading(reading)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> serde_json::Value {
        serde_json::from_str(include_str!("agy_usage_fixture.json")).unwrap()
    }

    #[test]
    fn credits_preserve_positive_zero_disabled_and_unknown_state_on_both_slugs() {
        for enabled in [None, Some(false), Some(true)] {
            for balance in [
                serde_json::json!(20000),
                serde_json::json!(0),
                serde_json::json!(-1),
                serde_json::json!(0.5),
                serde_json::json!("20000"),
                serde_json::Value::Null,
            ] {
                let payload = serde_json::json!({"status":"SUCCESS","num_turns":0,"command":{"name":"credits","data":{"remaining_credits":balance}}});
                let outcome = with_credits(
                    parse_usage_json(&fixture().to_string()),
                    Some(&payload.to_string()),
                    enabled,
                );
                let entries = fanout_entry(DriverQuotaEntry {
                    driver: "agy".into(),
                    observed_at_epoch_s: 12,
                    outcome,
                });
                assert_eq!(
                    entries.iter().map(|entry| entry.driver.as_str()).collect::<Vec<_>>(),
                    ["agy", "agy-3p"]
                );
                for entry in entries {
                    let DriverQuotaOutcome::Reading(reading) = entry.outcome else {
                        panic!("reading")
                    };
                    assert_eq!(
                        reading.credits,
                        Some(DriverCreditState {
                            codex: None,
                            claude: None,
                            enabled,
                            remaining_credits: balance.as_u64()
                        })
                    );
                }
            }
        }
    }

    #[test]
    fn credit_errors_or_model_turns_never_imply_a_balance() {
        for stdout in [
            None,
            Some("bad"),
            Some("{}"),
            Some(r#"{"status":"ERROR","num_turns":0,"command":{"name":"credits","data":{"remaining_credits":20000}}}"#),
            Some(
                r#"{"status":"SUCCESS","num_turns":1,"command":{"name":"credits","data":{"remaining_credits":20000}}}"#,
            ),
            Some(r#"{"status":"SUCCESS","num_turns":0,"command":{"name":"usage","data":{"remaining_credits":20000}}}"#),
        ] {
            let outcome = with_credits(parse_usage_json(&fixture().to_string()), stdout, Some(true));
            let DriverQuotaOutcome::Reading(reading) = outcome else {
                panic!("quota survives")
            };
            assert_eq!(reading.credits.unwrap().remaining_credits, None);
            assert!(!reading.windows.is_empty());
        }
    }

    #[test]
    fn captured_usage_selects_gemini_weekly_and_converts_remaining_to_used() {
        let DriverQuotaOutcome::Reading(reading) = parse_usage_json(&fixture().to_string()) else {
            panic!("expected reading");
        };
        assert!((reading.used_percent - 0.84230303764343).abs() < 0.000001);
        assert_eq!(reading.window, DriverQuotaWindow::Weekly);
        assert_eq!(reading.resets_at_epoch_s, Some(1795567941));
    }

    #[test]
    fn missing_weekly_bucket_preserves_the_five_hour_reading() {
        let mut value = fixture();
        value["command"]["data"]["groups"][0]["buckets"]
            .as_array_mut()
            .unwrap()
            .remove(0);
        let DriverQuotaOutcome::Reading(reading) = parse_usage_json(&value.to_string()) else {
            panic!("reading")
        };
        assert_eq!(reading.windows.len(), 2);
        assert_eq!(reading.windows[0].id, "gemini-5h");
        assert_eq!(reading.windows[0].window, DriverQuotaWindow::from_minutes(300));
        assert!(reading.windows[0].applies_to_dispatch);
        assert!(!reading.windows[1].applies_to_dispatch);
    }

    #[test]
    fn unused_window_reset_sentinels_stay_absent_through_fanout_and_serialization() {
        for reset in [
            None,
            Some(serde_json::Value::Null),
            Some(serde_json::json!(0)),
            Some(serde_json::json!("1970-01-01T00:00:00Z")),
        ] {
            let mut payload: serde_json::Value =
                serde_json::from_str(include_str!("agy_usage_all_groups_fixture.json")).unwrap();
            let bucket = &mut payload["command"]["data"]["groups"][1]["buckets"][1];
            bucket["remaining_fraction"] = serde_json::json!(1);
            bucket.as_object_mut().unwrap().remove("reset_time");
            if let Some(reset) = reset {
                bucket["reset_time"] = reset;
            }
            // Make the five-hour bucket the summary too, so both protocol fields are checked.
            payload["command"]["data"]["groups"][1]["buckets"]
                .as_array_mut()
                .unwrap()
                .remove(0);
            let (_, outcome) = fanout_from(&payload.to_string());
            let DriverQuotaOutcome::Reading(reading) = outcome else {
                panic!("expected reading");
            };
            assert_eq!(reading.used_percent, 0.0);
            assert_eq!(reading.resets_at_epoch_s, None);
            assert_eq!(reading.windows[0].id, "3p-5h");
            assert_eq!(reading.windows[0].resets_at_epoch_s, None);
            let wire = serde_json::to_value(reading).unwrap();
            assert!(wire["resets_at_epoch_s"].is_null());
            assert!(wire["windows"][0]["resets_at_epoch_s"].is_null());
        }
    }

    #[test]
    fn malformed_fraction_reset_and_window_fail_without_echoing_payload() {
        for (field, value) in [
            ("remaining_fraction", serde_json::json!(-0.1)),
            ("remaining_fraction", serde_json::json!(1.1)),
            ("remaining_fraction", serde_json::json!(1.010001)),
            ("remaining_fraction", serde_json::json!("NaN")),
            ("remaining_fraction", serde_json::json!("Infinity")),
            ("remaining_fraction", serde_json::Value::Null),
            ("reset_time", serde_json::json!("secret")),
            ("window", serde_json::Value::Null),
        ] {
            let mut payload = fixture();
            payload["command"]["data"]["groups"][0]["buckets"][0][field] = value;
            let outcome = parse_usage_json(&payload.to_string());
            assert!(matches!(
                outcome,
                DriverQuotaOutcome::Unavailable {
                    kind: DriverQuotaFailureKind::Unparseable,
                    ..
                }
            ));
            let details = format!("{outcome:?}");
            assert!(details.contains("gemini-weekly"));
            assert!(details.contains(field));
            assert!(!details.contains("secret"));
        }
    }

    #[test]
    fn remaining_fraction_tolerance_is_bounded_and_clamped() {
        for fraction in [0.0, 1.0, 1.0000765323638916, MAX_REMAINING_FRACTION] {
            let mut payload = fixture();
            payload["command"]["data"]["groups"][0]["buckets"][0]["remaining_fraction"] = serde_json::json!(fraction);
            let DriverQuotaOutcome::Reading(reading) = parse_usage_json(&payload.to_string()) else {
                panic!("expected bounded fraction to parse");
            };
            assert_eq!(reading.used_percent, (1.0 - fraction.min(1.0)) * 100.0);
        }
        let mut payload = fixture();
        payload["command"]["data"]["groups"][0]["buckets"][0]["remaining_fraction"] = serde_json::json!(1.1);
        let details = format!("{:?}", parse_usage_json(&payload.to_string()));
        assert!(details.contains("remaining_fraction=1.1"));
    }

    #[test]
    fn absent_fraction_never_defaults_to_zero() {
        let mut payload = fixture();
        payload["command"]["data"]["groups"][0]["buckets"][0]
            .as_object_mut()
            .unwrap()
            .remove("remaining_fraction");
        assert!(matches!(
            parse_usage_json(&payload.to_string()),
            DriverQuotaOutcome::Unavailable { .. }
        ));
    }

    fn fanout_from(stdout: &str) -> (DriverQuotaOutcome, DriverQuotaOutcome) {
        let entries = fanout_entry(DriverQuotaEntry {
            driver: DRIVER_SLUG_AGY.to_owned(),
            observed_at_epoch_s: 1,
            outcome: parse_usage_json(stdout),
        });
        assert_eq!(entries[0].driver, DRIVER_SLUG_AGY);
        assert_eq!(entries[1].driver, DRIVER_SLUG_AGY_3P);
        (entries[0].outcome.clone(), entries[1].outcome.clone())
    }

    #[test]
    fn fanout_maps_each_bucket_to_the_entry_it_gates() {
        let (agy, third_party) = fanout_from(include_str!("agy_usage_all_groups_fixture.json"));
        let DriverQuotaOutcome::Reading(agy) = agy else {
            panic!("agy reading");
        };
        let DriverQuotaOutcome::Reading(third_party) = third_party else {
            panic!("agy-3p reading");
        };
        assert_eq!(agy.windows.len(), 2);
        assert_eq!(agy.windows[0].id, "gemini-weekly");
        assert!(agy.windows[0].covers_all_models);
        assert!(agy.windows.iter().all(|w| w.applies_to_dispatch));
        assert_eq!(agy.used_percent, 0.0);
        assert_eq!(third_party.windows.len(), 2);
        assert_eq!(third_party.windows[0].id, "3p-weekly");
        assert_eq!(third_party.windows[1].id, "3p-5h");
        assert!(third_party.windows[0].covers_all_models);
        assert!(!third_party.windows[1].covers_all_models);
        assert!(third_party.windows.iter().all(|w| w.applies_to_dispatch));
        assert!((third_party.used_percent - 95.77507637441158).abs() < 0.000001);
        assert_eq!(third_party.window, DriverQuotaWindow::Weekly);
    }

    #[test]
    fn absent_third_party_bucket_is_omitted_rather_than_invented() {
        let (agy, third_party) = fanout_from(&fixture().to_string());
        let DriverQuotaOutcome::Reading(agy) = agy else {
            panic!("agy reading");
        };
        let DriverQuotaOutcome::Reading(third_party) = third_party else {
            panic!("agy-3p reading");
        };
        assert_eq!(agy.windows.len(), 2);
        assert_eq!(third_party.windows.len(), 1);
        assert_eq!(third_party.windows[0].id, "3p-weekly");
        assert!(third_party.windows.iter().all(|w| w.id != "3p-5h"));
    }

    #[test]
    fn missing_third_party_group_is_not_reported_for_agy_3p() {
        let mut value = fixture();
        value["command"]["data"]["groups"].as_array_mut().unwrap().pop();
        let (agy, third_party) = fanout_from(&value.to_string());
        assert!(matches!(agy, DriverQuotaOutcome::Reading(_)));
        assert!(matches!(
            third_party,
            DriverQuotaOutcome::Unavailable {
                kind: DriverQuotaFailureKind::NotReported,
                ..
            }
        ));
    }

    #[test]
    fn unknown_group_stays_display_only_under_agy() {
        let mut value = fixture();
        value["command"]["data"]["groups"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "name": "Future Models",
                "buckets": [{
                    "id": "future-weekly",
                    "window": "weekly",
                    "remaining_fraction": 0.5,
                    "reset_time": "2026-11-27T22:43:49Z"
                }]
            }));
        let (agy, third_party) = fanout_from(&value.to_string());
        let DriverQuotaOutcome::Reading(agy) = agy else {
            panic!("agy reading");
        };
        let unknown = agy.windows.iter().find(|w| w.id == "future-weekly").expect("kept");
        assert!(!unknown.applies_to_dispatch);
        assert_eq!(unknown.model_group.as_deref(), Some("Future Models"));
        let DriverQuotaOutcome::Reading(third_party) = third_party else {
            panic!("agy-3p reading");
        };
        assert!(third_party.windows.iter().all(|w| w.id != "future-weekly"));
    }

    #[test]
    fn failed_read_marks_both_entries() {
        let entries = fanout_entry(DriverQuotaEntry {
            driver: DRIVER_SLUG_AGY.to_owned(),
            observed_at_epoch_s: 9,
            outcome: unavailable(DriverQuotaFailureKind::ProbeFailed, "agy could not report quota"),
        });
        assert_eq!(entries.len(), 2);
        for entry in entries {
            assert!(matches!(
                entry.outcome,
                DriverQuotaOutcome::Unavailable {
                    kind: DriverQuotaFailureKind::ProbeFailed,
                    ..
                }
            ));
        }
    }

    #[test]
    fn non_agy_entries_are_left_alone() {
        let entry = DriverQuotaEntry {
            driver: "claude".to_owned(),
            observed_at_epoch_s: 1,
            outcome: unavailable(DriverQuotaFailureKind::Timeout, "no answer"),
        };
        let out = fanout_entry(entry.clone());
        assert_eq!(out, vec![entry]);
    }
}
