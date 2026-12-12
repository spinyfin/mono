//! Text rendering for `boss cost quota-weights`.
//!
//! Every figure here is an estimate the engine fitted from its own token
//! records against the provider's quota readings. Each series therefore
//! prints the sample counts, date range and fit quality behind it, and a
//! series whose weights are not well identified prints its reasons in place
//! of numbers. Pools are printed one at a time and never totalled across
//! providers.

use boss_protocol::{
    KiroAllowanceSource, KiroCreditPool, KiroPlanReport, QuotaCalibrationReport, QuotaCalibrationStatus,
    QuotaClassWeight, QuotaClassWeightStatus, QuotaFitQuality, QuotaIntervalCounts, QuotaModelTokens, QuotaRefusalKind,
    QuotaSeriesCalibration,
};

use super::credits::format_credit_amount;
use super::{DisplayTz, format_epoch, format_tokens};
use crate::cost_quota_cmds::quota_allowance_heading;

pub(super) fn print_quota_weights(report: &QuotaCalibrationReport, tz: &DisplayTz) {
    for line in quota_weights_lines(report, tz) {
        println!("{line}");
    }
}

fn quota_weights_lines(report: &QuotaCalibrationReport, tz: &DisplayTz) -> Vec<String> {
    let mut lines = vec![
        "Estimated quota weights: percentage points of a provider quota window per million tokens of each class."
            .to_owned(),
        "ESTIMATES fitted by the engine from its own run token records against the provider's quota readings; not \
         provider figures."
            .to_owned(),
    ];
    match report.fitted_at_epoch_s {
        Some(fitted_at) => {
            let origin = if report.stored {
                "stored by the engine's scheduled refit"
            } else {
                "computed for this read and not stored"
            };
            lines.push(format!(
                "Fitted {} ({}), {origin}.",
                format_epoch(fitted_at, tz),
                tz.label
            ));
        }
        None => lines.push("The engine has not fitted a calibration yet.".to_owned()),
    }
    if let (Some(since), Some(until)) = (report.since_epoch_s, report.until_epoch_s) {
        lines.push(format!(
            "Quota history read: {} to {}.",
            format_epoch(since, tz),
            format_epoch(until, tz)
        ));
    }
    lines.push(
        "Each allowance of each driver is its own quota pool; percentages are never added across pools or providers."
            .to_owned(),
    );
    if report.series.is_empty() {
        lines.push(String::new());
        lines.push("No pair of consecutive quota readings is recorded yet, so nothing was fitted.".to_owned());
    }
    for series in &report.series {
        lines.push(String::new());
        lines.extend(series_lines(series, tz));
    }
    if !report.drivers_without_readings.is_empty() {
        lines.push(String::new());
        lines.push("Not calibrated, nothing to fit:".to_owned());
        for gap in &report.drivers_without_readings {
            lines.push(format!("  {}: {}", gap.driver, gap.detail));
        }
    }
    if let Some(kiro) = &report.kiro {
        lines.push(String::new());
        lines.extend(kiro_lines(kiro, tz));
    }
    lines
}

fn series_lines(series: &QuotaSeriesCalibration, tz: &DisplayTz) -> Vec<String> {
    let status = match series.status {
        QuotaCalibrationStatus::Calibrated => "calibrated",
        QuotaCalibrationStatus::NotCalibrated => "NOT CALIBRATED",
    };
    let label = series.limit_label.as_deref();
    // The provider's label can repeat across allowances of one driver; its
    // id cannot, so the id is printed whenever it says more than the label.
    let id = series
        .limit_id
        .as_deref()
        .filter(|id| Some(*id) != label)
        .map(|id| format!(" [{id}]"))
        .unwrap_or_default();
    let mut lines = vec![format!(
        "=== {} · {}{id} quota: {status} ===",
        series.driver,
        quota_allowance_heading(series.window, label)
    )];
    if series.limit_id.is_none() {
        lines.push(
            "  Older readings, stored before each allowance was kept separately: a pool of its own, never merged \
             with a named allowance."
                .to_owned(),
        );
    }
    if let Some(group) = &series.model_group {
        lines.push(format!(
            "  Provider model group: {group}. The fit counts the tokens of every model the driver ran, so these \
             weights are an average over the model mix below."
        ));
    }
    for reason in &series.reasons {
        lines.push(format!("  Why not ({}): {}", refusal_label(reason.kind), reason.detail));
    }
    if !series.weights.is_empty() {
        lines.push("  Weights, in points per million tokens ± one standard error:".to_owned());
        for weight in &series.weights {
            lines.push(format!("    {}", weight_line(weight, series.status)));
        }
    }
    if let Some(rate) = series.background_points_per_hour {
        let error = series
            .background_standard_error
            .map(|error| format!(" ± {}", significant(error)))
            .unwrap_or_default();
        lines.push(format!(
            "  Background (quota use the engine's tokens do not explain): {}{error} points per hour.",
            significant(rate)
        ));
    }
    match &series.fit {
        Some(fit) => lines.extend(fit_lines(fit, tz)),
        None => lines.push("  No fit ran.".to_owned()),
    }
    lines.push(intervals_line(&series.intervals));
    if let Some(mix) = model_mix_line(&series.model_mix) {
        lines.push(mix);
    }
    lines
}

fn weight_line(weight: &QuotaClassWeight, series: QuotaCalibrationStatus) -> String {
    let value = match (weight.status, weight.points_per_million_tokens) {
        (QuotaClassWeightStatus::Identified, Some(points)) => match weight.standard_error {
            Some(error) => format!("{} ± {}", significant(points), significant(error)),
            None => significant(points),
        },
        (QuotaClassWeightStatus::Identified, None) => match series {
            QuotaCalibrationStatus::NotCalibrated => "identified, withheld because the series is not calibrated",
            QuotaCalibrationStatus::Calibrated => "no weight reported",
        }
        .to_owned(),
        (QuotaClassWeightStatus::NotIdentified, _) => {
            let mut text = "not identified".to_owned();
            if let Some(other) = &weight.trades_off_with {
                text.push_str(&format!(", cannot be separated from {other}"));
            }
            if let Some(share) = weight.uncertainty_share {
                text.push_str(&format!(
                    " (one standard error is {:.0}% of the recorded movement)",
                    share * 100.0
                ));
            }
            text
        }
        (QuotaClassWeightStatus::NoTokens, _) => "no tokens in the sample, so no weight (not zero)".to_owned(),
        (QuotaClassWeightStatus::NotReported, _) => "not recorded by this driver, so no weight (not zero)".to_owned(),
    };
    let tokens = format_tokens(weight.tokens);
    let sample = match weight.status {
        QuotaClassWeightStatus::NotReported => format!("the {tokens} tokens recorded for it are left out of the fit"),
        QuotaClassWeightStatus::Identified
        | QuotaClassWeightStatus::NotIdentified
        | QuotaClassWeightStatus::NoTokens => {
            format!("{tokens} tokens in the sample")
        }
    };
    format!("{:<15} {value}; {sample}", weight.class.as_str())
}

fn fit_lines(fit: &QuotaFitQuality, tz: &DisplayTz) -> Vec<String> {
    let full_weight = fit.active_blocks.saturating_sub(fit.downweighted_blocks);
    let step = if fit.resolution_points > 0.0 {
        format!("{} points", significant(fit.resolution_points))
    } else {
        "finer than 0.001 points".to_owned()
    };
    let token_error = fit
        .token_points_standard_error
        .map(|error| format!(" ± {}", significant(error)))
        .unwrap_or_default();
    let idle_aside = if fit.downweighted_idle_blocks > 0 {
        format!(
            ", and {} more blocks with no engine tokens, {} points",
            fit.downweighted_idle_blocks,
            significant(fit.downweighted_idle_points),
        )
    } else {
        String::new()
    };
    vec![
        format!(
            "  Sample: {} blocks with engine tokens ({} blocks and {} fitted terms in all), each block {} long, from \
             {} to {}.",
            fit.active_blocks,
            fit.blocks,
            fit.parameters,
            span_label(fit.block_span_seconds),
            format_epoch(fit.first_epoch_s, tz),
            format_epoch(fit.last_epoch_s, tz),
        ),
        format!(
            "  Fit quality: R² {:.3} and residual RMS {} points over the {full_weight} blocks kept at full weight; \
             largest residual {} points.",
            fit.r_squared,
            significant(fit.residual_rms_points),
            significant(fit.max_abs_residual_points),
        ),
        format!(
            "  Set aside as likely usage outside Boss: {} of {} blocks, {} points unexplained{idle_aside}.",
            fit.downweighted_blocks,
            fit.active_blocks,
            significant(fit.downweighted_points),
        ),
        format!(
            "  Quota moved {} points across those blocks: {}{token_error} attributed to engine tokens, {} to the \
             background rate, the rest residual.",
            significant(fit.movement_points),
            significant(fit.token_points),
            significant(fit.background_points),
        ),
        format!(
            "  Provider reporting step: {step}; rounding is {:.0}% of the variation between blocks.",
            fit.quantization_share * 100.0
        ),
    ]
}

fn intervals_line(counts: &QuotaIntervalCounts) -> String {
    format!(
        "  Intervals: {} in all. Fitted: {} with engine tokens ({:.1} h), {} idle and {} with usage outside Boss only \
         ({} points; {:.1} h together). Excluded: {} crossed a reset, {} before token capture, {} with incomplete \
         token counts, {} where quota fell.",
        counts.total,
        counts.active,
        counts.active_hours,
        counts.idle,
        counts.external_only,
        significant(counts.external_only_points),
        counts.idle_hours,
        counts.crossed_reset,
        counts.tokens_unknown,
        counts.tokens_incomplete,
        counts.quota_fell,
    )
}

/// Weights are fitted per token class across every model the driver ran, so
/// the mix is part of what a weight means.
fn model_mix_line(mix: &[QuotaModelTokens]) -> Option<String> {
    let total: i64 = mix.iter().map(|model| model.tokens).sum();
    if total <= 0 {
        return None;
    }
    let shares: Vec<String> = mix
        .iter()
        .map(|model| format!("{} {:.0}%", model.model, model.tokens as f64 / total as f64 * 100.0))
        .collect();
    Some(format!("  Model mix of the fitted tokens: {}.", shares.join(", ")))
}

fn kiro_lines(kiro: &KiroCreditPool, tz: &DisplayTz) -> Vec<String> {
    let portion = |amount: Option<f64>| amount.map_or_else(|| "none recorded".to_owned(), format_credit_amount);
    let floor = if kiro.main_credits_partial {
        " (a floor: some runs recorded no main portion)"
    } else {
        ""
    };
    let mut lines = vec![
        "=== kiro · credit allowance: its own pool, measured in credits, never converted to tokens ===".to_owned(),
        kiro_plan_line(kiro.plan.as_ref(), tz),
        kiro_allowance_line(kiro),
        format!(
            "  Engine runs, trailing {} days, {} to {}: {} run(s) with recorded credits. This window is not Kiro's \
             billing period: Kiro reports when the plan resets, not when the period began.",
            kiro.billing_period_days,
            format_epoch(kiro.since_epoch_s, tz),
            format_epoch(kiro.until_epoch_s, tz),
            kiro.runs_with_credits,
        ),
        format!(
            "  Main credits: {}{floor}. Not counted in the share: auxiliary {}, delegated {}.",
            portion(kiro.main_credits),
            portion(kiro.auxiliary_credits),
            portion(kiro.delegated_credits),
        ),
    ];
    match (kiro.allowance_credits, kiro.percent_of_allowance) {
        (None, _) => {}
        (Some(allowance), Some(percent)) => lines.push(format!(
            "  Engine runs used {percent:.2}% of the {}-credit allowance.",
            format_credit_amount(allowance)
        )),
        (Some(_), None) => {
            lines.push("  No main credits recorded in this window, so no share of the allowance.".to_owned());
        }
    }
    lines
}

/// Kiro's own figures, which count everything on the account and not only
/// engine runs.
fn kiro_plan_line(plan: Option<&KiroPlanReport>, tz: &DisplayTz) -> String {
    let Some(plan) = plan else {
        return "  Kiro's own report: none read yet. The engine reads it with each quota sample once kiro-cli is \
                installed and signed in."
            .to_owned();
    };
    let used = match plan.used_credits {
        Some(used) => format!(
            "{} of {} plan credits used ({}%)",
            format_credit_amount(used),
            format_credit_amount(plan.allowance_credits),
            format_credit_amount(plan.used_percent),
        ),
        None => format!(
            "{}% of {} plan credits used",
            format_credit_amount(plan.used_percent),
            format_credit_amount(plan.allowance_credits),
        ),
    };
    let resets = plan
        .resets_on
        .as_ref()
        .map_or_else(String::new, |date| format!(", resets on {date}"));
    format!(
        "  Kiro's own report, read {}: {used}{resets}. It counts everything on the account, and plan credits \
         only: trial and add-on credits are separate pools.",
        format_epoch(plan.observed_at_epoch_s, tz),
    )
}

fn kiro_allowance_line(kiro: &KiroCreditPool) -> String {
    let Some(allowance) = kiro.allowance_credits else {
        return "  Allowance not set: Kiro has reported no plan total and \"kiro.credit_allowance\" is not set. The \
                engine reads the total with its next quota sample once kiro-cli is signed in. To supply it by \
                hand, put \"kiro.credit_allowance\" (plan credits per billing period) in the engine's \
                settings.toml and restart the engine."
            .to_owned();
    };
    let allowance = format_credit_amount(allowance);
    match (kiro.allowance_source, kiro.plan.as_ref()) {
        (Some(KiroAllowanceSource::Setting), Some(plan)) => format!(
            "  Allowance: {allowance} credits, from the \"kiro.credit_allowance\" setting, which overrides the {} \
             Kiro reported.",
            format_credit_amount(plan.allowance_credits)
        ),
        (Some(KiroAllowanceSource::Setting), None) => {
            format!("  Allowance: {allowance} credits, from the \"kiro.credit_allowance\" setting.")
        }
        (Some(KiroAllowanceSource::ProviderReport) | None, _) => {
            format!("  Allowance: {allowance} credits, the plan total Kiro reported.")
        }
    }
}

fn refusal_label(kind: QuotaRefusalKind) -> &'static str {
    match kind {
        QuotaRefusalKind::NoUsableIntervals => "no usable intervals",
        QuotaRefusalKind::NoBossTokens => "no engine tokens",
        QuotaRefusalKind::TooFewSamples => "too few samples",
        QuotaRefusalKind::TooLittleMovement => "too little quota movement",
        QuotaRefusalKind::ReadingsTooCoarse => "readings too coarse",
        QuotaRefusalKind::NotCumulative => "quota not cumulative",
        QuotaRefusalKind::PoorFit => "poor fit",
        QuotaRefusalKind::Contaminated => "too much usage outside Boss",
        QuotaRefusalKind::ClassesNotSeparable => "token classes not separable",
    }
}

fn span_label(seconds: i64) -> String {
    if seconds > 0 && seconds % 86_400 == 0 {
        format!("{} d", seconds / 86_400)
    } else if seconds > 0 && seconds % 3_600 == 0 {
        format!("{} h", seconds / 3_600)
    } else {
        format!("{seconds} s")
    }
}

/// Three significant digits without scientific notation, so a weight of
/// `0.000412` and a movement of `85.2` both read at a glance.
fn significant(value: f64) -> String {
    if !value.is_finite() {
        return "unknown".to_owned();
    }
    if value == 0.0 {
        return "0".to_owned();
    }
    let decimals = (2.0 - value.abs().log10().floor()).clamp(0.0, 9.0) as usize;
    format!("{value:.decimals$}")
}

#[cfg(test)]
mod tests {
    use boss_protocol::{DriverQuotaWindow, QuotaCalibrationRefusal, QuotaDriverGap, QuotaTokenClass};
    use clap::Parser;

    use super::*;
    use crate::{Cli, Commands};

    fn utc() -> DisplayTz {
        crate::resolve_display_tz(true)
    }

    fn weight(class: QuotaTokenClass, status: QuotaClassWeightStatus, points: Option<f64>) -> QuotaClassWeight {
        QuotaClassWeight::builder()
            .class(class)
            .status(status)
            .tokens(40_000_000)
            .maybe_points_per_million_tokens(points)
            .maybe_standard_error(points.map(|points| points / 10.0))
            .build()
    }

    fn fit() -> QuotaFitQuality {
        QuotaFitQuality::builder()
            .blocks(60)
            .active_blocks(40)
            .parameters(4)
            .block_span_seconds(7_200)
            .resolution_points(1.0)
            .movement_points(85.2)
            .first_epoch_s(1_797_408_000)
            .last_epoch_s(1_800_000_000)
            .r_squared(0.9312)
            .residual_rms_points(0.412)
            .max_abs_residual_points(1.9)
            .downweighted_blocks(3)
            .downweighted_points(4.5)
            .downweighted_idle_blocks(2)
            .downweighted_idle_points(1.5)
            .quantization_share(0.04)
            .token_points(70.1)
            .token_points_standard_error(3.2)
            .background_points(6.0)
            .build()
    }

    fn intervals() -> QuotaIntervalCounts {
        QuotaIntervalCounts::builder()
            .total(2_000)
            .active(400)
            .idle(1_500)
            .external_only(50)
            .crossed_reset(10)
            .tokens_unknown(20)
            .tokens_incomplete(15)
            .quota_fell(5)
            .external_only_points(12.0)
            .idle_hours(387.5)
            .active_hours(100.0)
            .build()
    }

    fn calibrated() -> QuotaSeriesCalibration {
        QuotaSeriesCalibration::builder()
            .driver("claude")
            .window(DriverQuotaWindow::Weekly)
            .status(QuotaCalibrationStatus::Calibrated)
            .weights(vec![
                weight(QuotaTokenClass::Input, QuotaClassWeightStatus::Identified, Some(0.5)),
                weight(QuotaTokenClass::Output, QuotaClassWeightStatus::Identified, Some(2.25)),
                weight(
                    QuotaTokenClass::CacheCreation,
                    QuotaClassWeightStatus::NotReported,
                    None,
                ),
                weight(
                    QuotaTokenClass::CacheRead,
                    QuotaClassWeightStatus::Identified,
                    Some(0.000_412),
                ),
            ])
            .background_points_per_hour(0.015)
            .background_standard_error(0.002)
            .fit(fit())
            .intervals(intervals())
            .model_mix(vec![
                QuotaModelTokens {
                    model: "model-a".to_owned(),
                    tokens: 90,
                },
                QuotaModelTokens {
                    model: "model-b".to_owned(),
                    tokens: 30,
                },
            ])
            .build()
    }

    fn refused() -> QuotaSeriesCalibration {
        QuotaSeriesCalibration::builder()
            .driver("codex")
            .window(DriverQuotaWindow::Other { minutes: 300 })
            .limit_id("codex:primary")
            .limit_label("primary")
            .status(QuotaCalibrationStatus::NotCalibrated)
            .reasons(vec![QuotaCalibrationRefusal {
                kind: QuotaRefusalKind::ClassesNotSeparable,
                detail: "output cannot be separated from cache_read".to_owned(),
            }])
            .weights(vec![
                weight(QuotaTokenClass::Input, QuotaClassWeightStatus::Identified, None),
                QuotaClassWeight::builder()
                    .class(QuotaTokenClass::Output)
                    .status(QuotaClassWeightStatus::NotIdentified)
                    .tokens(1_234_567)
                    .uncertainty_share(0.34)
                    .trades_off_with("cache_read")
                    .build(),
                weight(QuotaTokenClass::CacheCreation, QuotaClassWeightStatus::NoTokens, None),
            ])
            .fit(fit())
            .intervals(intervals())
            .build()
    }

    fn text(report: &QuotaCalibrationReport) -> String {
        quota_weights_lines(report, &utc()).join("\n")
    }

    #[test]
    fn a_calibrated_series_prints_weights_with_the_sample_and_fit_behind_them() {
        let report = QuotaCalibrationReport::builder()
            .fitted_at_epoch_s(1_800_000_000)
            .stored(true)
            .since_epoch_s(1_797_408_000)
            .until_epoch_s(1_800_000_000)
            .series(vec![calibrated()])
            .build();
        let text = text(&report);

        assert!(text.contains("ESTIMATES"), "{text}");
        assert!(text.contains("stored by the engine's scheduled refit"), "{text}");
        // A series with no allowance id is the older summary-only history.
        assert!(text.contains("=== claude · weekly quota: calibrated ==="), "{text}");
        assert!(
            text.contains("Older readings, stored before each allowance was kept separately"),
            "{text}"
        );
        assert!(!text.contains("Provider model group"), "{text}");
        assert!(
            text.contains("input           0.500 ± 0.0500; 40,000,000 tokens in the sample"),
            "{text}"
        );
        assert!(text.contains("output          2.25 ± 0.225;"), "{text}");
        assert!(text.contains("cache_read      0.000412 ± 0.0000412;"), "{text}");
        assert!(
            text.contains(
                "cache_creation  not recorded by this driver, so no weight (not zero); the 40,000,000 tokens recorded \
                 for it are left out of the fit"
            ),
            "{text}"
        );
        assert!(text.contains("0.0150 ± 0.00200 points per hour"), "{text}");
        // Sample count, block length and date range.
        assert!(
            text.contains(
                "Sample: 40 blocks with engine tokens (60 blocks and 4 fitted terms in all), each block 2 h long"
            ),
            "{text}"
        );
        assert!(
            text.contains("from 2026-12-16T08:00:00Z to 2027-01-15T08:00:00Z."),
            "{text}"
        );
        // Fit quality, over the blocks that kept full weight.
        assert!(
            text.contains("R² 0.931 and residual RMS 0.412 points over the 37 blocks kept at full weight"),
            "{text}"
        );
        assert!(
            text.contains("Set aside as likely usage outside Boss: 3 of 40 blocks, 4.50 points unexplained"),
            "{text}"
        );
        assert!(
            text.contains("and 2 more blocks with no engine tokens, 1.50 points"),
            "{text}"
        );
        assert!(text.contains("70.1 ± 3.20 attributed to engine tokens"), "{text}");
        // Every interval is accounted for, including the ones left out.
        assert!(text.contains("Intervals: 2000 in all."), "{text}");
        assert!(
            text.contains(
                "Excluded: 10 crossed a reset, 20 before token capture, 15 with incomplete token counts, 5 where \
                 quota fell."
            ),
            "{text}"
        );
        assert!(text.contains("50 with usage outside Boss only (12.0 points"), "{text}");
        assert!(
            text.contains("Model mix of the fitted tokens: model-a 75%, model-b 25%."),
            "{text}"
        );
    }

    #[test]
    fn a_refused_series_prints_its_reasons_and_no_weight() {
        let report = QuotaCalibrationReport::builder()
            .fitted_at_epoch_s(1_800_000_000)
            .series(vec![refused()])
            .drivers_without_readings(vec![QuotaDriverGap {
                driver: "grok".to_owned(),
                detail: "no quota probe outcome is stored for this period".to_owned(),
            }])
            .build();
        let text = text(&report);

        assert!(text.contains("computed for this read and not stored"), "{text}");
        // The id is shown because the label alone does not name the pool.
        assert!(
            text.contains("=== codex · primary (300m) [codex:primary] quota: NOT CALIBRATED ==="),
            "{text}"
        );
        assert!(!text.contains("Older readings"), "{text}");
        assert!(
            text.contains("Why not (token classes not separable): output cannot be separated from cache_read"),
            "{text}"
        );
        assert!(
            text.contains("input           identified, withheld because the series is not calibrated;"),
            "{text}"
        );
        assert!(
            text.contains(
                "output          not identified, cannot be separated from cache_read (one standard error is 34% of \
                 the recorded movement); 1,234,567 tokens in the sample"
            ),
            "{text}"
        );
        assert!(
            text.contains("cache_creation  no tokens in the sample, so no weight (not zero)"),
            "{text}"
        );
        assert!(!text.contains(" ± 0."), "a refused series must print no weight: {text}");
        assert!(!text.contains("points per hour"), "{text}");
        // The fit quality stays visible so the refusal can be checked.
        assert!(text.contains("R² 0.931"), "{text}");
        assert!(text.contains("Not calibrated, nothing to fit:"), "{text}");
        assert!(
            text.contains("  grok: no quota probe outcome is stored for this period"),
            "{text}"
        );
    }

    #[test]
    fn allowances_of_one_driver_print_as_separate_pools() {
        let allowance = |label: &str, group: Option<&str>| {
            let mut series = calibrated();
            series.limit_id = Some(label.to_owned());
            series.limit_label = Some(label.to_owned());
            series.model_group = group.map(str::to_owned);
            series
        };
        let report = QuotaCalibrationReport::builder()
            .fitted_at_epoch_s(1_800_000_000)
            .series(vec![
                allowance("Current week (all models)", Some("all models")),
                allowance("Current week (Sonnet)", Some("Sonnet")),
            ])
            .build();
        let text = text(&report);

        assert!(
            text.contains("Each allowance of each driver is its own quota pool"),
            "{text}"
        );
        // The label is the id here, so it is not printed twice.
        assert!(
            text.contains("=== claude · Current week (all models) (weekly) quota: calibrated ==="),
            "{text}"
        );
        assert!(
            text.contains("=== claude · Current week (Sonnet) (weekly) quota: calibrated ==="),
            "{text}"
        );
        assert!(
            text.contains(
                "Provider model group: Sonnet. The fit counts the tokens of every model the driver ran, so these \
                 weights are an average over the model mix below."
            ),
            "{text}"
        );
        assert!(!text.contains("Older readings"), "{text}");
    }

    #[test]
    fn an_empty_report_says_nothing_was_fitted() {
        let text = text(&QuotaCalibrationReport::default());
        assert!(text.contains("The engine has not fitted a calibration yet."), "{text}");
        assert!(text.contains("nothing was fitted"), "{text}");
    }

    fn kiro_pool() -> KiroCreditPool {
        KiroCreditPool::builder()
            .billing_period_days(30)
            .since_epoch_s(1_797_408_000)
            .until_epoch_s(1_800_000_000)
            .runs_with_credits(12)
            .main_credits(150.0)
            .main_credits_partial(true)
            .auxiliary_credits(4.0)
            .build()
    }

    fn kiro_plan() -> KiroPlanReport {
        KiroPlanReport {
            observed_at_epoch_s: 1_799_999_100,
            allowance_credits: 9326.0,
            used_credits: Some(20.07),
            used_percent: 0.2,
            resets_on: Some("2027-01-01".to_owned()),
        }
    }

    #[test]
    fn kiro_reads_allowance_not_set_until_kiro_reports_it_or_the_setting_is_filled() {
        let unset = kiro_lines(&kiro_pool(), &utc()).join("\n");
        assert!(unset.contains("Allowance not set"), "{unset}");
        assert!(unset.contains("\"kiro.credit_allowance\""), "{unset}");
        assert!(unset.contains("Kiro's own report: none read yet."), "{unset}");
        assert!(!unset.contains('%'), "no share without an allowance: {unset}");
        assert!(unset.contains("never converted to tokens"), "{unset}");
        assert!(
            unset.contains(
                "Main credits: 150 (a floor: some runs recorded no main portion). Not counted in the share: \
                 auxiliary 4, delegated none recorded."
            ),
            "{unset}"
        );

        let set = KiroCreditPool {
            allowance_credits: Some(2_000.0),
            allowance_source: Some(KiroAllowanceSource::Setting),
            percent_of_allowance: Some(7.5),
            ..kiro_pool()
        };
        let set = kiro_lines(&set, &utc()).join("\n");
        assert!(
            set.contains("Allowance: 2000 credits, from the \"kiro.credit_allowance\" setting."),
            "{set}"
        );
        assert!(
            set.contains("Engine runs used 7.50% of the 2000-credit allowance."),
            "{set}"
        );

        let no_credits = KiroCreditPool {
            allowance_credits: Some(2_000.0),
            allowance_source: Some(KiroAllowanceSource::Setting),
            main_credits: None,
            ..kiro_pool()
        };
        let no_credits = kiro_lines(&no_credits, &utc()).join("\n");
        assert!(
            no_credits.contains("No main credits recorded in this window, so no share of the allowance."),
            "{no_credits}"
        );
    }

    #[test]
    fn kiro_shows_its_own_plan_report_and_where_the_allowance_came_from() {
        let reported = KiroCreditPool {
            allowance_credits: Some(9326.0),
            allowance_source: Some(KiroAllowanceSource::ProviderReport),
            plan: Some(kiro_plan()),
            percent_of_allowance: Some(150.0 / 9326.0 * 100.0),
            ..kiro_pool()
        };
        let lines = kiro_lines(&reported, &utc());
        assert_eq!(
            lines[1],
            format!(
                "  Kiro's own report, read {}: 20.07 of 9326 plan credits used (0.2%), resets on 2027-01-01. It \
                 counts everything on the account, and plan credits only: trial and add-on credits are separate \
                 pools.",
                format_epoch(1_799_999_100, &utc())
            )
        );
        assert_eq!(lines[2], "  Allowance: 9326 credits, the plan total Kiro reported.");
        assert_eq!(
            lines.last().map(String::as_str),
            Some("  Engine runs used 1.61% of the 9326-credit allowance.")
        );

        let overridden = KiroCreditPool {
            allowance_credits: Some(2_000.0),
            allowance_source: Some(KiroAllowanceSource::Setting),
            plan: Some(KiroPlanReport {
                used_credits: None,
                resets_on: None,
                ..kiro_plan()
            }),
            ..kiro_pool()
        };
        let lines = kiro_lines(&overridden, &utc());
        assert!(
            lines[1].contains(": 0.2% of 9326 plan credits used. It counts"),
            "{}",
            lines[1]
        );
        assert_eq!(
            lines[2],
            "  Allowance: 2000 credits, from the \"kiro.credit_allowance\" setting, which overrides the 9326 Kiro \
             reported."
        );
    }

    #[test]
    fn significant_keeps_three_digits_at_any_scale() {
        assert_eq!(significant(0.0), "0");
        assert_eq!(significant(0.000_412_3), "0.000412");
        assert_eq!(significant(0.5), "0.500");
        assert_eq!(significant(12.34), "12.3");
        assert_eq!(significant(-1234.5), "-1234");
        assert_eq!(significant(f64::NAN), "unknown");
        assert_eq!(span_label(3_600), "1 h");
        assert_eq!(span_label(172_800), "2 d");
        assert_eq!(span_label(900), "900 s");
    }

    #[test]
    fn quota_weights_takes_recompute_and_utc() {
        let cli = Cli::try_parse_from(["boss", "cost", "quota-weights", "--recompute", "--utc"]).unwrap();
        let Commands::Cost {
            command: super::super::CostCommand::QuotaWeights(args),
        } = cli.command
        else {
            panic!("expected cost quota-weights");
        };
        assert!(args.recompute);
        assert!(args.utc);

        let cli = Cli::try_parse_from(["boss", "cost", "quota-weights"]).unwrap();
        let Commands::Cost {
            command: super::super::CostCommand::QuotaWeights(args),
        } = cli.command
        else {
            panic!("expected cost quota-weights");
        };
        assert!(!args.recompute, "the stored fit is the default read");
    }
}
