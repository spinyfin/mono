//! Execution cohort tables; family-first-driver rows remain in the family section.

use boss_protocol::{DurationMetric, ExperimentExecutionOutcomes};

use super::{DisplayTz, format_duration_coverage, format_duration_stat, format_epoch, format_optional_share};

pub(super) fn lines(report: &ExperimentExecutionOutcomes, tz: &DisplayTz) -> Vec<String> {
    let mut lines = vec![String::new(), format!(
        "Execution cohort: {} v{} (as of {})",
        report.basis, report.version, format_epoch(report.report.as_of_epoch_s, tz),
    ), "  Window: execution first start; restricted to arm-consistent enrolled families, then the experiment's affected stage and launch-time predicate. Driver: each execution's recorded launch.".into(),
    "  Family outcomes above use the family's first launch driver. --reached-stage applies only to that family cohort.".into(),
    format!("  Guardrail instrumentation since: {}", report.guardrails_since_epoch_s.map(|t| format_epoch(t, tz)).unwrap_or_else(|| "unknown".into())),
    format!("  Deltas require {} distinct measured families per arm and at least {:.0}% measured / started executions, including ongoing executions in the coverage denominator.", report.min_measured_families, 100.0 * (1.0 - report.max_unmeasured_share))];
    lines.push(format!(
        "  Ongoing execution age: {}",
        format_duration_stat(&report.report.censored_age)
    ));
    for exclusion in &report.exclusions {
        let mut counts = Vec::new();
        if exclusion.families > 0 {
            counts.push(format!("{} families", exclusion.families));
        }
        if exclusion.executions > 0 {
            counts.push(format!("{} executions", exclusion.executions));
        }
        lines.push(format!(
            "  Cohort exclusion {}: {}",
            exclusion.reason,
            counts.join(", ")
        ));
    }
    for group in &report.groups {
        let d = &group.duration;
        lines.push(format!(
            "  {} | {} | {} | {}",
            d.driver_label.as_deref().unwrap_or(&d.driver),
            d.pipeline_stage,
            d.execution_kind,
            d.experiment_arm
        ));
        lines.push(
            "    Metric                            Distribution                         Measured families".into(),
        );
        for stat in group.statistics() {
            let families = group
                .measured_families
                .iter()
                .find(|f| f.metric == stat.metric)
                .map_or(0, |f| f.families);
            lines.push(format!(
                "    {:<33} {} | {families}",
                metric_label(stat.metric),
                format_duration_stat(stat)
            ));
            lines.push(format!("      {}", format_duration_coverage(&stat.coverage)));
        }
        let g = &group.guardrails;
        lines.push(format!("    Guardrails: {} instrumented started executions ({} ongoing); {} started before/without instrumentation",
            g.instrumented_executions, g.ongoing_instrumented_executions, g.uninstrumented_executions));
        lines.push(format!(
            "      Reaped executions: {}/{} ({}); stale-reap events {}; cleanup failures {}",
            g.covered.executions_reaped,
            g.instrumented_executions,
            format_optional_share(g.stale_reap_rate),
            g.covered.stale_reaps,
            g.covered.cleanup_failures
        ));
        lines.push(format!(
            "      Expired waits: {}/{} declared waits ({}); affected executions {}/{} ({})",
            g.covered.waits_expired,
            g.covered.waits_declared,
            format_optional_share(g.wait_expiry_rate),
            g.covered.executions_wait_expired,
            g.instrumented_executions,
            format_optional_share(g.wait_expired_execution_rate)
        ));
        if g.observed != g.covered {
            lines.push(format!("      All persisted observations, including old executions: {} reaps, {} expiry events, {} declared waits, {} cleanup failures; old executions do not enter rates",
                g.observed.stale_reaps, g.observed.waits_expired, g.observed.waits_declared, g.observed.cleanup_failures));
        }
    }
    for d in &report.comparisons {
        let label = format!(
            "{} | {} | {} | {}",
            d.driver,
            d.pipeline_stage,
            d.execution_kind,
            metric_label(d.metric)
        );
        if let Some(reason) = &d.not_comparable_reason {
            lines.push(format!("  Delta {label}: not comparable: {reason}"));
        } else {
            let relative = d
                .median_relative_change
                .map(|v| format!("{:+.1}%", v * 100.0))
                .unwrap_or_else(|| "unknown (zero control median)".into());
            lines.push(format!(
                "  Delta {label}: median {} ({relative}), p90 {}, mean {}; measured families treatment/control {}/{}",
                signed_ms(d.median_ms),
                signed_ms(d.p90_ms),
                signed_ms(d.mean_ms),
                d.treatment_measured_families,
                d.control_measured_families
            ));
        }
    }
    for note in &report.report.notes {
        lines.push(format!("  NOTE ({}): {}", note.code, note.detail));
    }
    lines.push("  Raw wall includes sleep and all waits. Sleep-excluded wall is separate; engine-down-excluded wall is diagnostic only. Active time is not the blocking-waits guardrail. Missing measurements never enter quantiles as zero.".into());
    lines
}

fn signed_ms(value: Option<f64>) -> String {
    super::experiment_format::format_optional_signed_duration_secs(value.map(|ms| ms / 1000.0))
}

fn metric_label(metric: DurationMetric) -> &'static str {
    match metric {
        DurationMetric::RawWall => "raw wall (includes sleep)",
        DurationMetric::WallExclSleep => "wall excluding sleep",
        DurationMetric::WallExclSleepAndEngineDown => "wall excluding sleep/down (diag)",
        DurationMetric::CompleteActive => "complete active (raw)",
        DurationMetric::SleepCleanActive => "sleep-clean active",
        DurationMetric::CensoredAge => "ongoing age",
    }
}
