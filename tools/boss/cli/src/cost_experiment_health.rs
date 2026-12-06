use super::{DisplayTz, format_epoch};
use boss_protocol::{ExperimentGateProjection, ExperimentHealth};

pub(super) fn lines(health: &ExperimentHealth, tz: &DisplayTz) -> Vec<String> {
    let mut lines = Vec::new();
    for cohort in std::iter::once(&health.overall).chain(&health.by_driver) {
        let label = cohort.driver.as_deref().unwrap_or("overall");
        let ratio = &cohort.sample_ratio;
        let p = ratio
            .two_sided_p_value
            .map(|p| format!("{p:.6}"))
            .unwrap_or_else(|| "unknown (no enrolled families)".into());
        lines.push(format!("  Health ({label}): treatment {} / control {} families; expected {:.0}% treatment; two-sided binomial p={p}{}",
            ratio.treatment_families, ratio.control_families, ratio.expected_treatment_share * 100.0,
            if ratio.warning { " — WARNING: sample-ratio mismatch (p < 0.01)" } else { "" }));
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
            let unknown_note = match (
                arm.unknown_qualification_runs,
                arm.qualifying_events.is_some(),
                arm.qualification_recorded_since.as_deref(),
            ) {
                (0, _, _) => String::new(),
                (_, true, Some(since)) => {
                    format!(" (count is a lower bound; qualification not recorded before {since})")
                }
                (_, false, Some(since)) => format!(" (qualification not recorded before {since})"),
                (_, true, None) => " (count is a lower bound)".into(),
                (_, false, None) => String::new(),
            };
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
}
