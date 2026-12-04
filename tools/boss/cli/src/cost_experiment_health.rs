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
            let events = arm
                .qualifying_events
                .map(|n| n.to_string())
                .unwrap_or_else(|| "unknown".into());
            let rate = arm
                .qualifying_events_per_day
                .map(|r| format!("{r:.2}/day"))
                .unwrap_or_else(|| "rate unknown".into());
            let window = arm
                .window_days
                .map(|days| format!(" over {days:.1} days"))
                .unwrap_or_default();
            lines.push(format!(
                "    {}: {events} known qualifying events, {rate}{window}; {} runs with unknown qualification",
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
    lines.push("  Projections assume the observed arrival rate of each gate sample continues; repeated runs do not advance family gates. Eligibility rates exclude unmeasured runs and use the measured span when legacy data exists. SRM uses enrolled families and the current configured split; historical split changes can explain a warning.".into());
    lines
}

fn projection(gate: &ExperimentGateProjection, tz: &DisplayTz) -> String {
    let progress = format!("{}/{} {}", gate.observed, gate.required_per_arm, gate.unit);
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
}
