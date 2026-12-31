use super::{DisplayTz, format_epoch};
use boss_protocol::{ExperimentGateProjection, ExperimentHealth};

pub(super) fn lines(health: &ExperimentHealth, tz: &DisplayTz) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(balance) = &health.balance {
        lines.extend(balance_lines(balance));
    }
    for cohort in std::iter::once(&health.overall).chain(&health.by_driver) {
        let label = cohort.driver.as_deref().unwrap_or("overall");
        if cohort.driver.is_none() || health.balance.is_none() {
            let ratio = &cohort.sample_ratio;
            let p = ratio
                .two_sided_p_value
                .map(|p| format!("{p:.6}"))
                .unwrap_or_else(|| "unknown (no enrolled families)".into());
            lines.push(format!("  Health ({label}): treatment {} / control {} families; expected {:.0}% treatment; two-sided binomial p={p}{}",
                ratio.treatment_families, ratio.control_families, ratio.expected_treatment_share * 100.0,
                if ratio.warning { " — WARNING: sample-ratio mismatch (p < 0.01)" } else { "" }));
        } else {
            lines.push(format!("  Health ({label}):"));
        }
        for excluded in &cohort.excluded {
            lines.push(format!(
                "    Left out: {} {} families ({})",
                excluded.families, excluded.arm, excluded.reason
            ));
        }
        for arm in &cohort.arms {
            let events = match arm.qualifying_events {
                Some(n) => format!("{n} known qualifying events"),
                None => "unknown qualifying events".into(),
            };
            let rate = arm
                .qualifying_events_per_day
                .map(|r| format!("{r:.2}/day"))
                .unwrap_or_else(|| "rate unknown".into());
            let window = arm
                .window_days
                .map(|days| format!(" over {days:.1} days"))
                .unwrap_or_default();
            let unknown_note = unknown_qualification_note(arm);
            lines.push(format!(
                "    {}: {events}, {rate}{window}; {} runs with unknown qualification{unknown_note}",
                arm.arm, arm.unknown_qualification_runs
            ));
            lines.push(format!(
                "      Comparison: {}",
                projection(&arm.comparison_projection, tz)
            ));
            if let Some(gate) = &arm.guardrail_projection {
                lines.push(format!("      Guardrail: {}", projection(gate, tz)));
            }
        }
    }
    lines.push("  Projections assume the observed arrival rate of each gate sample continues; repeated runs do not advance family gates. Per-driver family counts use first-launched driver; qualifying event counts use the stage run's launch driver. Eligibility rates exclude unmeasured runs and use the measured span when legacy data exists. SRM uses enrolled families and the current configured split; historical split changes can explain a warning.".into());
    lines
}

/// The headline verdict of each cohort: the same title, numbers and limits the
/// app's Experiments view shows. An older engine sends none.
pub(super) fn verdict_lines(health: &ExperimentHealth) -> Vec<String> {
    let mut lines = Vec::new();
    for cohort in std::iter::once(&health.overall).chain(&health.by_driver) {
        let Some(verdict) = &cohort.verdict else {
            continue;
        };
        let label = cohort.driver.as_deref().unwrap_or("overall");
        lines.push(format!("  Token signal ({label}): {}", verdict.title()));
        if let Some(explanation) = &verdict.explanation {
            lines.push(format!("    {explanation}"));
        }
        let number = |value: Option<f64>| value.map_or_else(|| "unknown".to_owned(), |v| format!("{v:.0}"));
        let effect = match (verdict.delta, verdict.interval_low, verdict.interval_high) {
            (Some(delta), Some(low), Some(high)) => {
                format!("; delta {delta:.0}, approximate 95% interval {low:.0} to {high:.0}")
            }
            _ => String::new(),
        };
        lines.push(format!(
            "    {}: treatment {} vs control {}{effect}",
            verdict.metric,
            number(verdict.treatment),
            number(verdict.control),
        ));
        lines.extend(verdict.caveats.iter().map(|caveat| format!("    {caveat}")));
    }
    lines
}

fn balance_lines(balance: &boss_protocol::ExperimentBalance) -> Vec<String> {
    let mut lines =
        vec!["  Balance checks: enrolled families before PR/stage exclusions; warnings do not withhold deltas.".into()];
    for (dimension, groups) in [
        ("first-launch driver", &balance.by_first_driver),
        ("product", &balance.by_product),
    ] {
        if groups.is_empty() {
            lines.push(format!("    Balance by {dimension}: no enrolled families."));
        }
        for group in groups {
            let ratio = &group.sample_ratio;
            let label = match &group.key {
                Some(key) if key != &group.label => format!("{} ({key})", group.label),
                _ => group.label.clone(),
            };
            let p = ratio
                .two_sided_p_value
                .map(|p| format!("{p:.6}"))
                .unwrap_or_else(|| "unknown".into());
            lines.push(format!("    Balance by {dimension} — {label}: treatment {} / control {}; expected {:.0}% treatment; two-sided binomial p={p}{}",
                ratio.treatment_families, ratio.control_families, ratio.expected_treatment_share * 100.0,
                if ratio.warning { " — WARNING: imbalance (p < 0.01)" } else { "" }));
        }
    }
    lines
}

fn unknown_qualification_note(arm: &boss_protocol::ExperimentArmHealth) -> String {
    if arm.unknown_qualification_runs == 0 {
        return String::new();
    }
    let mut parts = Vec::new();
    if arm.qualifying_events.is_some() {
        parts.push("count is a lower bound".to_owned());
    }
    if let Some(since) = arm.qualification_recorded_since.as_deref() {
        let before = arm.unknown_qualification_runs_before_recording;
        let after = arm.unknown_qualification_runs_after_recording;
        let run_noun = |count: u64| if count == 1 { "run" } else { "runs" };
        if before > 0 && after > 0 {
            parts.push(format!(
                "{before} {} before {since} (qualification not recorded); {after} {} after {since} launched without a qualification record",
                run_noun(before),
                run_noun(after)
            ));
        } else if after > 0 {
            parts.push(format!(
                "{after} {} after {since} launched without a qualification record",
                run_noun(after)
            ));
        } else {
            parts.push(format!("qualification not recorded before {since}"));
        }
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join("; "))
    }
}

fn projection(gate: &ExperimentGateProjection, tz: &DisplayTz) -> String {
    let observed = if gate.observed_unknown {
        "unknown".to_owned()
    } else {
        gate.observed.to_string()
    };
    let progress = format!("{observed}/{} {}", gate.required_per_arm, gate.unit);
    match gate.days_remaining {
        Some(0.0) => format!("{progress}; reached"),
        Some(days) => format!(
            "{progress}; ~{days:.1} days at current rate{}",
            gate.projected_epoch_s
                .map(|date| format!(" ({})", format_epoch(date, tz)))
                .unwrap_or_default()
        ),
        None => format!(
            "{progress}; not projected: {}",
            gate.not_projected_reason.as_deref().unwrap_or("rate unknown")
        ),
    }
}

#[cfg(test)]
mod balance_tests {
    use super::*;

    #[test]
    fn subgroup_warnings_counts_and_unknown_values_are_rendered() {
        let balance: boss_protocol::ExperimentBalance = serde_json::from_value(serde_json::json!({
            "by_first_driver": [{"key":"codex", "label":"codex", "sample_ratio": {
                "treatment_families":26, "control_families":57, "expected_treatment_share":0.5,
                "two_sided_p_value":0.00087755178, "warning":true}}],
            "by_product": [{"key":"product-a", "label":"A", "sample_ratio": {
                "treatment_families":11, "control_families":0, "expected_treatment_share":1.0,
                "two_sided_p_value":null, "warning":false}}]
        }))
        .unwrap();
        let lines = balance_lines(&balance).join("\n");
        assert!(lines.contains("first-launch driver — codex: treatment 26 / control 57"));
        assert!(lines.contains("p=0.000878 — WARNING: imbalance (p < 0.01)"));
        assert!(lines.contains(
            "product — A (product-a): treatment 11 / control 0; expected 100% treatment; two-sided binomial p=unknown"
        ));
        assert_eq!(lines.matches("WARNING").count(), 1);
        assert!(
            balance_lines(&boss_protocol::ExperimentBalance {
                by_first_driver: vec![],
                by_product: vec![]
            })
            .iter()
            .any(|line| line.contains("Balance by product: no enrolled families"))
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snake_case_health_prints_warning_counts_and_zero_event_reason() {
        let cohort = serde_json::json!({
            "sample_ratio": {"treatment_families": 30, "control_families": 10,
                "expected_treatment_share": 0.5, "two_sided_p_value": 0.002221433773,
                "warning": true},
            "arms": [{"arm": "control", "qualifying_events": 0,
                "unknown_qualification_runs": 0, "qualifying_events_per_day": 0.0,
                "window_days": 2.0, "comparison_projection": {
                    "required_per_arm": 15, "unit": "families", "observed": 10,
                    "not_projected_reason": "0 qualifying events in window"}}],
            "excluded": [{"arm": "unassigned", "reason": "mixed", "families": 3}]
        });
        let mut driver = cohort.clone();
        driver["driver"] = "claude".into();
        let wire = serde_json::json!({"overall": cohort, "by_driver": [driver]});
        let health: ExperimentHealth = serde_json::from_value(wire).unwrap();
        let text = lines(&health, &super::super::resolve_display_tz(true)).join("\n");
        assert!(text.contains("WARNING: sample-ratio mismatch"));
        assert!(text.contains("two-sided binomial p=0.002221"));
        assert!(text.contains("Health (claude)"));
        assert!(text.contains("3 unassigned families (mixed)"));
        assert!(text.contains("0 known qualifying events, 0.00/day"));
        assert!(text.contains("not projected: 0 qualifying events in window"));
        let mut with_balance = health.clone();
        with_balance.balance = Some(boss_protocol::ExperimentBalance {
            by_first_driver: vec![boss_protocol::ExperimentBalanceGroup {
                key: Some("claude".into()),
                label: "claude".into(),
                sample_ratio: with_balance.by_driver[0].sample_ratio.clone(),
            }],
            by_product: vec![],
        });
        let balanced_text = lines(&with_balance, &super::super::resolve_display_tz(true)).join("\n");
        assert!(balanced_text.contains("Health (claude):\n"));
        assert!(balanced_text.contains("Balance by first-launch driver — claude: treatment 30 / control 10"));
        assert_eq!(balanced_text.matches("two-sided binomial p=").count(), 2);
        assert!(balanced_text.contains("3 unassigned families (mixed)"));
        let serialized = serde_json::to_value(health).unwrap();
        assert_eq!(
            serialized["overall"]["arms"][0]["comparison_projection"]["days_remaining"],
            serde_json::Value::Null
        );
    }

    #[test]
    fn unknown_qualification_is_printed_as_unknown_with_recording_cutoff_never_zero() {
        let cohort = serde_json::json!({
            "sample_ratio": {"treatment_families": 10, "control_families": 10,
                "expected_treatment_share": 0.5, "two_sided_p_value": 1.0,
                "warning": false},
            "arms": [{"arm": "treatment", "qualifying_events": null,
                "unknown_qualification_runs": 30,
                "qualification_recorded_since": "2026-12-03T17:50:39Z",
                "qualifying_events_per_day": null,
                "window_days": null,
                "comparison_projection": {
                    "required_per_arm": 15, "unit": "families", "observed": 10,
                    "days_remaining": 1.0, "projected_epoch_s": 1796406400},
                "guardrail_projection": {
                    "required_per_arm": 40, "unit": "qualifying events", "observed": 0,
                    "observed_unknown": true,
                    "not_projected_reason": "qualification not recorded before 2026-12-03T17:50:39Z; select a window after measurement began with --since"}}],
            "excluded": []
        });
        let wire = serde_json::json!({"overall": cohort, "by_driver": []});
        let health: ExperimentHealth = serde_json::from_value(wire).unwrap();
        let text = lines(&health, &super::super::resolve_display_tz(true)).join("\n");
        assert!(
            text.contains(
                "treatment: unknown qualifying events, rate unknown; 30 runs with unknown qualification (qualification not recorded before 2026-12-03T17:50:39Z)"
            ),
            "{text}"
        );
        assert!(
            !text.contains("0 known qualifying events"),
            "unknown qualification must never print as 0: {text}"
        );
        assert!(
            text.contains(
                "Guardrail: unknown/40 qualifying events; not projected: qualification not recorded before 2026-12-03T17:50:39Z"
            ),
            "{text}"
        );
    }

    #[test]
    fn post_cutoff_and_mixed_unknown_qualification_notes_avoid_false_pre_cutoff_claim() {
        let cohort = serde_json::json!({
            "sample_ratio": {"treatment_families": 10, "control_families": 10,
                "expected_treatment_share": 0.5, "two_sided_p_value": 1.0,
                "warning": false},
            "arms": [
                {"arm": "treatment", "qualifying_events": null,
                 "unknown_qualification_runs": 2,
                 "unknown_qualification_runs_after_recording": 2,
                 "qualification_recorded_since": "2026-12-03T17:50:39Z",
                 "qualifying_events_per_day": null,
                 "window_days": null,
                 "comparison_projection": {"required_per_arm": 15, "unit": "families", "observed": 10},
                 "guardrail_projection": {
                     "required_per_arm": 40, "unit": "qualifying events", "observed": 0,
                     "observed_unknown": true,
                     "not_projected_reason": "2 runs after 2026-12-03T17:50:39Z launched without a qualification record"}},
                {"arm": "control", "qualifying_events": 1,
                 "unknown_qualification_runs": 3,
                 "unknown_qualification_runs_before_recording": 2,
                 "unknown_qualification_runs_after_recording": 1,
                 "qualification_recorded_since": "2026-12-03T17:50:39Z",
                 "qualifying_events_per_day": 1.0,
                 "window_days": 1.0,
                 "comparison_projection": {"required_per_arm": 15, "unit": "families", "observed": 10}}
            ],
            "excluded": []
        });
        let health: ExperimentHealth =
            serde_json::from_value(serde_json::json!({"overall": cohort, "by_driver": []})).unwrap();
        let text = lines(&health, &super::super::resolve_display_tz(true)).join("\n");
        assert!(
            text.contains(
                "treatment: unknown qualifying events, rate unknown; 2 runs with unknown qualification (2 runs after 2026-12-03T17:50:39Z launched without a qualification record)"
            ),
            "{text}"
        );
        assert!(
            !text.contains("qualification not recorded before 2026-12-03T17:50:39Z"),
            "{text}"
        );
        assert!(
            text.contains(
                "control: 1 known qualifying events, 1.00/day over 1.0 days; 3 runs with unknown qualification (count is a lower bound; 2 runs before 2026-12-03T17:50:39Z (qualification not recorded); 1 run after 2026-12-03T17:50:39Z launched without a qualification record)"
            ),
            "{text}"
        );
    }

    #[test]
    fn a_cannot_tell_headline_prints_the_reason_interval_and_caveat() {
        let cohort = serde_json::json!({
            "sample_ratio": {"treatment_families": 40, "control_families": 40,
                "expected_treatment_share": 0.5, "two_sided_p_value": 1.0,
                "warning": false},
            "arms": [],
            "excluded": [],
            "verdict": {
                "state": "cannot_tell",
                "metric": "Mean tokens / merged family",
                "treatment": 195.0,
                "control": 200.0,
                "delta": -5.0,
                "interval_low": -6.0,
                "interval_high": -4.0,
                "treatment_measured_families": 40,
                "control_measured_families": 40,
                "detail": "Approximate 95% interval, clustered by family.",
                "cannot_tell_reason": "cache writes cannot be compared between the arms",
                "caveats": [
                    "Cache writes are recorded nowhere for 2 treatment and 0 control runs, so their totals omit them."
                ]
            }
        });
        let health: ExperimentHealth =
            serde_json::from_value(serde_json::json!({"overall": cohort, "by_driver": []})).unwrap();
        let text = verdict_lines(&health).join("\n");
        assert!(
            text.contains("Cannot tell: cache writes cannot be compared between the arms"),
            "{text}"
        );
        assert!(text.contains("delta -5, approximate 95% interval -6 to -4"), "{text}");
        assert!(
            text.contains(
                "Cache writes are recorded nowhere for 2 treatment and 0 control runs, so their totals omit them."
            ),
            "{text}"
        );
    }
}
