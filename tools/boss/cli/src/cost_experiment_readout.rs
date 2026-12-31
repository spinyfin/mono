//! The headline of a `boss cost experiment` readout: what is being compared,
//! when it started, and the engine's per-metric intervals and verdicts.
//! Nothing here is computed; a report from an older engine prints nothing.

use boss_protocol::{
    ExperimentMetricEstimate, ExperimentMetricUnit, ExperimentMetricVerdict, ExperimentOutcomes, ExperimentReadout,
    ExperimentReadoutPopulation, ExperimentTiming,
};

use super::experiment_format::format_optional_signed_duration_secs;
use super::{DisplayTz, format_epoch, format_tokens, format_unsigned_duration_secs, format_usd_estimate};

/// Description, launch and switch times, and the state-change warning.
pub(super) fn context_lines(outcomes: &ExperimentOutcomes, tz: &DisplayTz) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(description) = &outcomes.experiment_description {
        lines.push(format!("  {description}"));
    }
    if let Some(timing) = &outcomes.timing {
        timing_lines(timing, tz, &mut lines);
    }
    lines
}

fn timing_lines(timing: &ExperimentTiming, tz: &DisplayTz, lines: &mut Vec<String>) {
    lines.push(match timing.first_launch_epoch_s {
        Some(at) => format!("  First launch of this key: {}", format_epoch(at, tz)),
        None => "  First launch of this key: unknown (none recorded)".to_owned(),
    });
    lines.push(
        match (
            timing.running,
            timing.switched_on_epoch_s,
            timing.switched_on_by_epoch_s,
        ) {
            (false, ..) if timing.first_launch_epoch_s.is_some() => {
                "  Not running now. The window may span the stop or hold, so it can mix states.".to_owned()
            }
            (false, ..) => "  Not running now.".to_owned(),
            (true, Some(at), _) => format!("  Current split/all state since: {}", format_epoch(at, tz)),
            (true, None, Some(by)) => format!(
                "  Current split/all state since: unknown (already in effect at {})",
                format_epoch(by, tz)
            ),
            (true, None, None) => "  Current split/all state since: unknown".to_owned(),
        },
    );
    if timing.state_changed_in_window
        && let Some(at) = timing.switched_on_epoch_s
    {
        lines.push(format!(
            "  WARNING: the experiment changed state inside this window; rerun with `--since {at}` ({}) to read only the current state.",
            format_epoch(at, tz)
        ));
    }
}

/// The verdict tables: the headline population first, then whole families when
/// the headline is restricted to qualifying ones.
pub(super) fn readout_lines(outcomes: &ExperimentOutcomes) -> Vec<String> {
    let mut lines = Vec::new();
    for readout in [&outcomes.readout, &outcomes.whole_family_readout]
        .into_iter()
        .flatten()
    {
        table(readout, &mut lines);
    }
    lines
}

fn table(readout: &ExperimentReadout, lines: &mut Vec<String>) {
    let population = match readout.population {
        ExperimentReadoutPopulation::QualifyingFamilies => "qualifying families only",
        ExperimentReadoutPopulation::AllFamilies => "whole families, every enrolled one",
    };
    lines.push(format!(
        "  Verdicts, {population} (treatment {}, control {}; gate {} per arm; 95% intervals of treatment - control):",
        readout.treatment_families, readout.control_families, readout.min_per_arm
    ));
    if readout.unknown_qualification_families > 0 {
        lines.push(format!(
            "    {} families recorded no qualification answer and are not counted here.",
            readout.unknown_qualification_families
        ));
    }
    for metric in &readout.metrics {
        lines.push(format!("    {}", metric_line(metric)));
    }
}

fn metric_line(metric: &ExperimentMetricEstimate) -> String {
    let value = |value: Option<f64>| value.map_or_else(|| "unknown".to_owned(), |v| format_value(metric.unit, v));
    let mut line = format!(
        "{}: treatment {} (n={}), control {} (n={})",
        metric.estimand,
        value(metric.treatment),
        metric.treatment_n,
        value(metric.control),
        metric.control_n
    );
    if let (Some(difference), Some(low), Some(high)) = (metric.difference, metric.interval_low, metric.interval_high) {
        line.push_str(&format!(
            "; difference {} [{} .. {}]",
            format_signed(metric.unit, difference),
            format_signed(metric.unit, low),
            format_signed(metric.unit, high)
        ));
    }
    line.push_str(match metric.verdict {
        ExperimentMetricVerdict::NotEnoughData => "; not enough data",
        ExperimentMetricVerdict::TreatmentBetter => "; treatment better",
        ExperimentMetricVerdict::TreatmentWorse => "; treatment worse",
        ExperimentMetricVerdict::NoClearDifference => "; no clear difference",
        ExperimentMetricVerdict::CannotTell => "; cannot tell",
    });
    if let Some(reason) = &metric.reason {
        line.push_str(&format!(" ({reason})"));
    }
    line
}

fn format_value(unit: ExperimentMetricUnit, value: f64) -> String {
    match unit {
        ExperimentMetricUnit::Proportion => format!("{:.1}%", value * 100.0),
        ExperimentMetricUnit::Tokens => format_tokens(value.round() as i64),
        ExperimentMetricUnit::Usd => format_usd_estimate(value),
        ExperimentMetricUnit::Count => format!("{value:.2}"),
        ExperimentMetricUnit::Seconds => format_unsigned_duration_secs(value.max(0.0).round() as u64),
    }
}

fn format_signed(unit: ExperimentMetricUnit, value: f64) -> String {
    let sign = if value > 0.0 {
        "+"
    } else if value < 0.0 {
        "-"
    } else {
        ""
    };
    match unit {
        ExperimentMetricUnit::Proportion => format!("{:+.1}pp", value * 100.0),
        ExperimentMetricUnit::Count => format!("{value:+.2}"),
        ExperimentMetricUnit::Seconds => format_optional_signed_duration_secs(Some(value)),
        unit => format!("{sign}{}", format_value(unit, value.abs())),
    }
}
