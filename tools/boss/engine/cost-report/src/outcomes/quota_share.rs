//! Estimated weekly quota share per merged family, from the stored fit.
//!
//! Tokens are summed by the driver of each run (a quota pool is charged by
//! whoever ran), divided by the arm's merged families, then weighted by the
//! stored class weights. Each weekly allowance of a driver is its own line;
//! lines are never added across allowances or providers. Kiro is credits over
//! the plan allowance, never tokens.

use std::collections::{BTreeMap, BTreeSet};

use boss_engine_storage_values::FamilyOutcomeRecord;
use boss_protocol::{
    DRIVER_QUOTA_ORDER, DRIVER_SLUG_KIRO, DriverQuotaWindow, KiroCreditPool, KiroQuotaShare, KiroQuotaShareDelta,
    QUOTA_BACKGROUND_TERM, QuotaCalibrationReport, QuotaCalibrationStatus, QuotaClassWeightStatus, QuotaShareDelta,
    QuotaShareLine, QuotaTokenClass, QuotaWeightCovariance,
};
use boss_usage_report::{RunTokens, normalise_run_tokens};

use super::CostRunRecord;

const TOKENS_PER_MILLION: f64 = 1.0e6;

#[derive(Clone, Debug, Default)]
struct ArmUsage {
    merged_families: u64,
    /// Driver slug → summed token classes in [`QuotaTokenClass::ALL`] order.
    tokens: BTreeMap<String, [i64; 4]>,
    kiro_main: f64,
    kiro_runs: u32,
    kiro_missing_main: bool,
}

impl ArmUsage {
    fn per_family(&self, driver: &str) -> [f64; 4] {
        let denom = self.merged_families as f64;
        if denom == 0.0 {
            return [0.0; 4];
        }
        match self.tokens.get(driver) {
            Some(raw) => raw.map(|count| count as f64 / denom),
            None => [0.0; 4],
        }
    }

    fn kiro_main_per_family(&self) -> f64 {
        let denom = self.merged_families as f64;
        if denom == 0.0 { 0.0 } else { self.kiro_main / denom }
    }
}

/// Quota-share lines for one arm's merged families.
pub(super) fn for_arm(
    merged: Vec<&FamilyOutcomeRecord>,
    calibration: Option<&QuotaCalibrationReport>,
    kiro: Option<&KiroCreditPool>,
) -> (Vec<QuotaShareLine>, Option<KiroQuotaShare>) {
    let usage = usage(&merged);
    (share_lines(&usage, calibration), kiro_share(&usage, kiro))
}

/// Treatment-minus-control of the same weekly allowances, using the difference
/// of the two token vectors and the stored covariance.
pub(super) fn deltas(
    treatment: Vec<&FamilyOutcomeRecord>,
    control: Vec<&FamilyOutcomeRecord>,
    calibration: Option<&QuotaCalibrationReport>,
    kiro: Option<&KiroCreditPool>,
) -> (Vec<QuotaShareDelta>, Option<KiroQuotaShareDelta>) {
    let treatment = usage(&treatment);
    let control = usage(&control);
    let mut keys: BTreeSet<(String, Option<String>)> = BTreeSet::new();
    for line in share_lines(&treatment, calibration)
        .into_iter()
        .chain(share_lines(&control, calibration))
    {
        keys.insert((line.driver, line.limit_id));
    }
    let mut deltas = Vec::new();
    for (driver, limit_id) in keys {
        let t = treatment.per_family(&driver);
        let c = control.per_family(&driver);
        let delta_tokens = std::array::from_fn(|i| t[i] - c[i]);
        let series = weekly_series(calibration, &driver, limit_id.as_deref());
        let fitted_at = calibration.and_then(|report| report.fitted_at_epoch_s);
        let treatment_line = line_from_series(&driver, series, calibration, fitted_at, t);
        let control_line = line_from_series(&driver, series, calibration, fitted_at, c);
        let mut line = line_from_series(&driver, series, calibration, fitted_at, delta_tokens);
        if let Some(reason) = delta_refusal(&treatment, &control, &treatment_line, &control_line) {
            line = without_estimate(line, reason);
        }
        deltas.push(line);
    }
    deltas.sort_by(|a, b| {
        driver_order(&a.driver)
            .cmp(&driver_order(&b.driver))
            .then_with(|| b.covers_all_models.cmp(&a.covers_all_models))
            .then_with(|| a.limit_id.cmp(&b.limit_id))
    });
    (
        deltas.into_iter().map(into_delta).collect(),
        kiro_delta(&treatment, &control, kiro),
    )
}

fn delta_refusal(
    treatment: &ArmUsage,
    control: &ArmUsage,
    treatment_line: &QuotaShareLine,
    control_line: &QuotaShareLine,
) -> Option<String> {
    match (treatment.merged_families, control.merged_families) {
        (0, 0) => return Some("both arms have no merged families".to_owned()),
        (0, _) => return Some("the treatment arm has no merged families".to_owned()),
        (_, 0) => return Some("the control arm has no merged families".to_owned()),
        _ => {}
    }
    match (
        treatment_line.not_calibrated_reason.as_deref(),
        control_line.not_calibrated_reason.as_deref(),
    ) {
        (None, None) => None,
        (Some(treatment), Some(control)) if treatment == control => Some(treatment.to_owned()),
        (Some(treatment), Some(control)) => Some(format!("treatment: {treatment}; control: {control}")),
        (Some(treatment), None) => Some(format!("treatment: {treatment}")),
        (None, Some(control)) => Some(format!("control: {control}")),
    }
}

/// A delta must not carry a number when either arm's own line had to refuse
/// one, even if the signed token difference would pass the fit's checks.
fn without_estimate(mut line: QuotaShareLine, reason: String) -> QuotaShareLine {
    line.percent_per_merged_family = None;
    line.standard_error = None;
    line.not_calibrated_reason = Some(reason);
    line
}

fn usage(merged: &[&FamilyOutcomeRecord]) -> ArmUsage {
    let mut usage = ArmUsage {
        merged_families: merged.len() as u64,
        ..ArmUsage::default()
    };
    for family in merged {
        for run in &family.runs {
            accumulate_run(&mut usage, run);
        }
    }
    usage
}

fn accumulate_run(usage: &mut ArmUsage, run: &CostRunRecord) {
    let driver = run.driver.as_deref().filter(|slug| !slug.is_empty());
    if driver == Some(DRIVER_SLUG_KIRO) {
        usage.kiro_runs += 1;
        match run.provider_credits.as_ref().and_then(|credits| credits.main) {
            Some(main) => usage.kiro_main += main,
            None => usage.kiro_missing_main = true,
        }
        return;
    }
    let Some(driver) = driver else {
        return;
    };
    let tokens = normalise_run_tokens(
        Some(driver),
        RunTokens {
            input: run.input_tokens,
            output: run.output_tokens,
            cache_creation: run.cache_creation_tokens,
            cache_read: run.cache_read_tokens,
        },
    );
    let entry = usage.tokens.entry(driver.to_owned()).or_insert([0; 4]);
    for (slot, count) in entry
        .iter_mut()
        .zip([tokens.input, tokens.output, tokens.cache_creation, tokens.cache_read])
    {
        *slot += count.unwrap_or(0);
    }
}

fn share_lines(usage: &ArmUsage, calibration: Option<&QuotaCalibrationReport>) -> Vec<QuotaShareLine> {
    let fitted_at = calibration.and_then(|report| report.fitted_at_epoch_s);
    let mut lines = Vec::new();
    for driver in usage.tokens.keys() {
        let weekly = weekly_series_for_driver(calibration, driver);
        let tokens = usage.per_family(driver);
        if weekly.is_empty() {
            lines.push(uncalibrated_driver_line(driver, calibration, fitted_at));
            continue;
        }
        for series in weekly {
            lines.push(line_from_series(driver, Some(series), calibration, fitted_at, tokens));
        }
    }
    lines.sort_by(|a, b| {
        driver_order(&a.driver)
            .cmp(&driver_order(&b.driver))
            .then_with(|| b.covers_all_models.cmp(&a.covers_all_models))
            .then_with(|| a.limit_id.cmp(&b.limit_id))
    });
    lines
}

fn weekly_series_for_driver<'a>(
    calibration: Option<&'a QuotaCalibrationReport>,
    driver: &str,
) -> Vec<&'a boss_protocol::QuotaSeriesCalibration> {
    let Some(report) = calibration else {
        return Vec::new();
    };
    let mut series: Vec<_> = report
        .series
        .iter()
        .filter(|series| {
            series.driver == driver && series.window == DriverQuotaWindow::Weekly && series.limit_id.is_some()
        })
        .collect();
    // Lead with the allowance the provider selected as the reading's summary:
    // for Claude that is the all-models week, for Codex the whole-plan
    // allowance. The mark was recorded by the provider parser, so it does
    // not depend on label wording or on the absence of a model group.
    series.sort_by(|a, b| {
        b.is_summary
            .cmp(&a.is_summary)
            .then_with(|| a.limit_id.cmp(&b.limit_id))
    });
    series
}

fn weekly_series<'a>(
    calibration: Option<&'a QuotaCalibrationReport>,
    driver: &str,
    limit_id: Option<&str>,
) -> Option<&'a boss_protocol::QuotaSeriesCalibration> {
    weekly_series_for_driver(calibration, driver)
        .into_iter()
        .find(|series| series.limit_id.as_deref() == limit_id)
}

fn uncalibrated_driver_line(
    driver: &str,
    calibration: Option<&QuotaCalibrationReport>,
    fitted_at: Option<i64>,
) -> QuotaShareLine {
    let reason = calibration
        .and_then(|report| {
            report
                .drivers_without_readings
                .iter()
                .find(|gap| gap.driver == driver)
                .map(|gap| gap.detail.clone())
        })
        .unwrap_or_else(|| {
            if calibration.is_some() {
                "no weekly allowance in the stored fit".to_owned()
            } else {
                "the engine has not fitted a calibration yet".to_owned()
            }
        });
    QuotaShareLine::builder()
        .driver(driver)
        .covers_all_models(true)
        .not_calibrated_reason(reason)
        .maybe_fitted_at_epoch_s(fitted_at)
        .build()
}

fn line_from_series(
    driver: &str,
    series: Option<&boss_protocol::QuotaSeriesCalibration>,
    calibration: Option<&QuotaCalibrationReport>,
    fitted_at: Option<i64>,
    tokens_per_family: [f64; 4],
) -> QuotaShareLine {
    let Some(series) = series else {
        return uncalibrated_driver_line(driver, calibration, fitted_at);
    };
    let covers_all_models = series.is_summary;
    let builder = QuotaShareLine::builder()
        .driver(driver)
        .covers_all_models(covers_all_models)
        .maybe_limit_id(series.limit_id.clone())
        .maybe_limit_label(series.limit_label.clone())
        .maybe_model_group(series.model_group.clone())
        .maybe_fitted_at_epoch_s(fitted_at)
        .maybe_r_squared(series.fit.as_ref().map(|fit| fit.r_squared))
        .maybe_active_blocks(series.fit.as_ref().map(|fit| fit.active_blocks));

    if series.status != QuotaCalibrationStatus::Calibrated {
        let reason = series
            .reasons
            .first()
            .map(|reason| format!("{}: {}", reason.kind.label(), reason.detail))
            .unwrap_or_else(|| "not calibrated".to_owned());
        return builder.not_calibrated_reason(reason).build();
    }

    match estimate(series, tokens_per_family) {
        Estimate::Value {
            percent,
            standard_error,
            excluded_classes,
        } => builder
            .percent_per_merged_family(percent)
            .maybe_standard_error(standard_error)
            .excluded_classes(excluded_classes)
            .build(),
        Estimate::NotCalibrated {
            reason,
            excluded_classes,
        } => builder
            .not_calibrated_reason(reason)
            .excluded_classes(excluded_classes)
            .build(),
    }
}

enum Estimate {
    Value {
        percent: f64,
        standard_error: Option<f64>,
        excluded_classes: Vec<String>,
    },
    NotCalibrated {
        reason: String,
        excluded_classes: Vec<String>,
    },
}

fn estimate(series: &boss_protocol::QuotaSeriesCalibration, tokens_per_family: [f64; 4]) -> Estimate {
    let mut excluded = Vec::new();
    let mut millions = [0.0; 4];
    let mut weights = [0.0; 4];
    for (index, class) in QuotaTokenClass::ALL.iter().enumerate() {
        let Some(weight) = series.weights.iter().find(|weight| weight.class == *class) else {
            if tokens_per_family[index] > 0.0 {
                return Estimate::NotCalibrated {
                    reason: format!("{} has no stored weight", class.as_str()),
                    excluded_classes: excluded,
                };
            }
            continue;
        };
        match weight.status {
            QuotaClassWeightStatus::NotReported => {
                excluded.push(class.as_str().to_owned());
            }
            QuotaClassWeightStatus::NoTokens => {
                if tokens_per_family[index] > 0.0 {
                    return Estimate::NotCalibrated {
                        reason: format!(
                            "the arm has tokens in {}, which the fit reports as having no tokens",
                            class.as_str()
                        ),
                        excluded_classes: excluded,
                    };
                }
            }
            QuotaClassWeightStatus::Identified => {
                let Some(points) = weight.points_per_million_tokens else {
                    return Estimate::NotCalibrated {
                        reason: format!("{} has no fitted weight", class.as_str()),
                        excluded_classes: excluded,
                    };
                };
                millions[index] = tokens_per_family[index] / TOKENS_PER_MILLION;
                weights[index] = points;
            }
            QuotaClassWeightStatus::NotIdentified => {
                return Estimate::NotCalibrated {
                    reason: format!("{} is not identified in the fit", class.as_str()),
                    excluded_classes: excluded,
                };
            }
        }
    }
    let percent: f64 = millions.iter().zip(weights).map(|(t, w)| t * w).sum();
    let standard_error = series
        .covariance
        .as_ref()
        .and_then(|covariance| quadratic_form(covariance, &millions));
    Estimate::Value {
        percent,
        standard_error,
        excluded_classes: excluded,
    }
}

/// √(tᵀ Σ t) over the class terms of `covariance`. The background term is
/// left out: the estimate is engine tokens only.
fn quadratic_form(covariance: &QuotaWeightCovariance, millions: &[f64; 4]) -> Option<f64> {
    let n = covariance.terms.len();
    if n == 0 || covariance.values.len() != n * n {
        return None;
    }
    let mut t = vec![0.0; n];
    for (index, name) in covariance.terms.iter().enumerate() {
        if name == QUOTA_BACKGROUND_TERM {
            continue;
        }
        let class_index = QuotaTokenClass::ALL.iter().position(|class| class.as_str() == name)?;
        t[index] = millions[class_index];
    }
    let mut variance = 0.0;
    for (a, t_a) in t.iter().enumerate() {
        for (b, t_b) in t.iter().enumerate() {
            variance += t_a * t_b * covariance.values[a * n + b];
        }
    }
    Some(variance.max(0.0).sqrt())
}

fn into_delta(line: QuotaShareLine) -> QuotaShareDelta {
    QuotaShareDelta::builder()
        .driver(line.driver)
        .covers_all_models(line.covers_all_models)
        .excluded_classes(line.excluded_classes)
        .maybe_limit_id(line.limit_id)
        .maybe_limit_label(line.limit_label)
        .maybe_model_group(line.model_group)
        .maybe_not_calibrated_reason(line.not_calibrated_reason)
        .maybe_percent_per_merged_family(line.percent_per_merged_family)
        .maybe_standard_error(line.standard_error)
        .build()
}

fn kiro_share(usage: &ArmUsage, kiro: Option<&KiroCreditPool>) -> Option<KiroQuotaShare> {
    if usage.kiro_runs == 0 {
        return None;
    }
    let percent = kiro
        .and_then(|pool| pool.allowance_credits)
        .filter(|credits| *credits > 0.0 && credits.is_finite())
        .map(|credits| usage.kiro_main_per_family() / credits * 100.0);
    Some(
        KiroQuotaShare::builder()
            .lower_bound(usage.kiro_missing_main)
            .maybe_allowance_credits(kiro.and_then(|pool| pool.allowance_credits))
            .maybe_allowance_source(kiro.and_then(|pool| pool.allowance_source))
            .maybe_percent_per_merged_family(percent)
            .build(),
    )
}

fn kiro_delta(treatment: &ArmUsage, control: &ArmUsage, kiro: Option<&KiroCreditPool>) -> Option<KiroQuotaShareDelta> {
    if treatment.kiro_runs == 0 && control.kiro_runs == 0 {
        return None;
    }
    match (treatment.merged_families, control.merged_families) {
        (0, 0) => {
            return Some(
                KiroQuotaShareDelta::builder()
                    .not_comparable_reason("both arms have no merged families".to_owned())
                    .build(),
            );
        }
        (0, _) => {
            return Some(
                KiroQuotaShareDelta::builder()
                    .not_comparable_reason("the treatment arm has no merged families".to_owned())
                    .build(),
            );
        }
        (_, 0) => {
            return Some(
                KiroQuotaShareDelta::builder()
                    .not_comparable_reason("the control arm has no merged families".to_owned())
                    .build(),
            );
        }
        _ => {}
    }
    // A difference of two credit floors is not itself a floor: when the
    // control is incomplete the difference is an upper bound, and when both
    // are incomplete it has no direction. Keep the per-arm lower bounds, but
    // withhold the delta rather than label a number with the wrong bound.
    match (treatment.kiro_missing_main, control.kiro_missing_main) {
        (true, true) => {
            return Some(
                KiroQuotaShareDelta::builder()
                    .not_comparable_reason("both arms have Kiro runs without recorded main credits".to_owned())
                    .build(),
            );
        }
        (true, false) => {
            return Some(
                KiroQuotaShareDelta::builder()
                    .not_comparable_reason("the treatment arm has Kiro runs without recorded main credits".to_owned())
                    .build(),
            );
        }
        (false, true) => {
            return Some(
                KiroQuotaShareDelta::builder()
                    .not_comparable_reason("the control arm has Kiro runs without recorded main credits".to_owned())
                    .build(),
            );
        }
        (false, false) => {}
    }
    let Some(credits) = kiro
        .and_then(|pool| pool.allowance_credits)
        .filter(|credits| *credits > 0.0 && credits.is_finite())
    else {
        return Some(
            KiroQuotaShareDelta::builder()
                .not_comparable_reason("allowance not set".to_owned())
                .build(),
        );
    };
    let percent = (treatment.kiro_main_per_family() - control.kiro_main_per_family()) / credits * 100.0;
    Some(
        KiroQuotaShareDelta::builder()
            .percent_per_merged_family(percent)
            .build(),
    )
}

fn driver_order(driver: &str) -> (usize, &str) {
    match DRIVER_QUOTA_ORDER.iter().position(|slug| *slug == driver) {
        Some(index) => (index, driver),
        None => (DRIVER_QUOTA_ORDER.len(), driver),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_engine_storage_values::{CostRunRecord, FamilyOutcomeRecord, provider_credits};
    use boss_protocol::{
        KiroAllowanceSource, QuotaCalibrationRefusal, QuotaClassWeight, QuotaFitQuality, QuotaIntervalCounts,
        QuotaRefusalKind, QuotaSeriesCalibration, QuotaTokenClass,
    };

    const FITTED_AT: i64 = 1_800_000_000;

    fn run(
        id: &str,
        driver: &str,
        input: i64,
        output: i64,
        cache_creation: Option<i64>,
        cache_read: i64,
    ) -> CostRunRecord {
        CostRunRecord::builder()
            .run_id(id)
            .execution_id(format!("exec-{id}"))
            .work_item_id("item")
            .execution_kind("task_implementation")
            .execution_status("completed")
            .run_status("completed")
            .created_at_epoch_s(1)
            .driver(driver)
            .input_tokens(input)
            .output_tokens(output)
            .maybe_cache_creation_tokens(cache_creation)
            .cache_read_tokens(cache_read)
            .build()
    }

    fn kiro_run(id: &str, main: Option<f64>) -> CostRunRecord {
        CostRunRecord::builder()
            .run_id(id)
            .execution_id(format!("exec-{id}"))
            .work_item_id("item")
            .execution_kind("task_implementation")
            .execution_status("completed")
            .run_status("completed")
            .created_at_epoch_s(1)
            .driver(DRIVER_SLUG_KIRO)
            .provider_credits(provider_credits::RunProviderCredits {
                unit: provider_credits::ProviderCreditUnit::KiroCredit,
                main,
                auxiliary: None,
                delegated: None,
                basis: None,
            })
            .build()
    }

    fn family(root: &str, runs: Vec<CostRunRecord>) -> FamilyOutcomeRecord {
        FamilyOutcomeRecord::builder()
            .family_root(root)
            .merged(true)
            .revisions(0)
            .review_batches(0)
            .findings(0)
            .followups(0)
            .runs(runs)
            .build()
    }

    fn identified(class: QuotaTokenClass, points: f64) -> QuotaClassWeight {
        QuotaClassWeight::builder()
            .class(class)
            .status(QuotaClassWeightStatus::Identified)
            .tokens(1_000)
            .points_per_million_tokens(points)
            .standard_error(0.01)
            .build()
    }

    fn class_status(class: QuotaTokenClass, status: QuotaClassWeightStatus) -> QuotaClassWeight {
        QuotaClassWeight::builder()
            .class(class)
            .status(status)
            .tokens(0)
            .build()
    }

    fn all_weights(points: [f64; 4]) -> Vec<QuotaClassWeight> {
        QuotaTokenClass::ALL
            .into_iter()
            .zip(points)
            .map(|(class, points)| identified(class, points))
            .collect()
    }

    fn weekly(
        driver: &str,
        limit_id: &str,
        limit_label: &str,
        model_group: Option<&str>,
        is_summary: bool,
        weights: Vec<QuotaClassWeight>,
        covariance: Option<QuotaWeightCovariance>,
    ) -> QuotaSeriesCalibration {
        QuotaSeriesCalibration::builder()
            .driver(driver)
            .window(DriverQuotaWindow::Weekly)
            .limit_id(limit_id)
            .limit_label(limit_label)
            .maybe_model_group(model_group.map(str::to_owned))
            .is_summary(is_summary)
            .status(QuotaCalibrationStatus::Calibrated)
            .weights(weights)
            .maybe_covariance(covariance)
            .fit(
                QuotaFitQuality::builder()
                    .blocks(40)
                    .active_blocks(40)
                    .parameters(5)
                    .block_span_seconds(3_600)
                    .resolution_points(0.0)
                    .movement_points(10.0)
                    .first_epoch_s(FITTED_AT - 7 * 86_400)
                    .last_epoch_s(FITTED_AT)
                    .r_squared(0.91)
                    .residual_rms_points(0.1)
                    .max_abs_residual_points(0.2)
                    .downweighted_blocks(0)
                    .downweighted_points(0.0)
                    .quantization_share(0.01)
                    .token_points(8.0)
                    .background_points(1.0)
                    .build(),
            )
            .intervals(QuotaIntervalCounts::builder().total(40).active(40).build())
            .build()
    }

    fn report(series: Vec<QuotaSeriesCalibration>) -> QuotaCalibrationReport {
        QuotaCalibrationReport::builder()
            .fitted_at_epoch_s(FITTED_AT)
            .stored(true)
            .series(series)
            .build()
    }

    fn identity_cov(terms: &[&str]) -> QuotaWeightCovariance {
        let n = terms.len();
        let mut values = vec![0.0; n * n];
        for i in 0..n {
            values[i * n + i] = 1.0;
        }
        QuotaWeightCovariance {
            terms: terms.iter().map(|term| (*term).to_owned()).collect(),
            values,
        }
    }

    #[test]
    fn estimate_and_standard_error_match_a_hand_computed_case() {
        // Two merged families, each 1M input / 2M output / 0.5M cache-read.
        // Weights 1, 2, 0.5, 0.1 points per million. Cache-creation is not
        // recorded, so it is excluded. Covariance is identity over the three
        // fitted classes plus background.
        let weights = vec![
            identified(QuotaTokenClass::Input, 1.0),
            identified(QuotaTokenClass::Output, 2.0),
            class_status(QuotaTokenClass::CacheCreation, QuotaClassWeightStatus::NotReported),
            identified(QuotaTokenClass::CacheRead, 0.1),
        ];
        let covariance = identity_cov(&["input", "output", "cache_read", QUOTA_BACKGROUND_TERM]);
        let calibration = report(vec![weekly(
            "claude",
            "weekly:all",
            "Current week (all models)",
            Some("all models"),
            true,
            weights,
            Some(covariance),
        )]);
        let families = [
            family("a", vec![run("a", "claude", 1_000_000, 2_000_000, None, 500_000)]),
            family("b", vec![run("b", "claude", 1_000_000, 2_000_000, None, 500_000)]),
        ];
        let (lines, kiro) = for_arm(families.iter().collect(), Some(&calibration), None);
        assert!(kiro.is_none());
        assert_eq!(lines.len(), 1, "{lines:#?}");
        let line = &lines[0];
        // 1*1 + 2*2 + 0.1*0.5 = 5.05. Cache-creation is excluded, not zero.
        assert!((line.percent_per_merged_family.unwrap() - 5.05).abs() < 1e-12);
        // t = [1, 2, 0.5]; tᵀ I t = 1+4+0.25 = 5.25; √5.25.
        let se = line.standard_error.unwrap();
        assert!((se - 5.25_f64.sqrt()).abs() < 1e-12, "{se}");
        assert_eq!(line.excluded_classes, ["cache_creation"]);
        assert!(line.covers_all_models);
        assert_eq!(line.r_squared, Some(0.91));
        assert_eq!(line.active_blocks, Some(40));
        assert_eq!(line.fitted_at_epoch_s, Some(FITTED_AT));
    }

    #[test]
    fn multiple_weekly_allowances_of_one_driver_are_separate_lines() {
        let all = weekly(
            "claude",
            "weekly:all",
            "Current week (all models)",
            Some("all models"),
            true,
            all_weights([1.0, 1.0, 1.0, 1.0]),
            None,
        );
        let sonnet = weekly(
            "claude",
            "weekly:sonnet",
            "Current week (Sonnet)",
            Some("Sonnet"),
            false,
            all_weights([2.0, 2.0, 2.0, 2.0]),
            None,
        );
        let calibration = report(vec![sonnet, all]);
        let families = [family("a", vec![run("a", "claude", 1_000_000, 0, Some(0), 0)])];
        let (lines, _) = for_arm(families.iter().collect(), Some(&calibration), None);
        assert_eq!(lines.len(), 2, "{lines:#?}");
        assert!(lines[0].covers_all_models);
        assert_eq!(lines[0].limit_id.as_deref(), Some("weekly:all"));
        assert_eq!(lines[0].percent_per_merged_family, Some(1.0));
        assert!(!lines[1].covers_all_models);
        assert_eq!(lines[1].limit_id.as_deref(), Some("weekly:sonnet"));
        assert_eq!(lines[1].percent_per_merged_family, Some(2.0));
        let total: f64 = lines.iter().filter_map(|line| line.percent_per_merged_family).sum();
        assert!(
            (total - 3.0).abs() < 1e-12,
            "callers must not present {total} as a combined share"
        );
    }

    #[test]
    fn uncalibrated_and_no_tokens_classes_never_show_a_number() {
        let mut refused = weekly(
            "claude",
            "weekly:all",
            "Current week (all models)",
            Some("all models"),
            true,
            all_weights([1.0, 1.0, 1.0, 1.0]),
            None,
        );
        refused.status = QuotaCalibrationStatus::NotCalibrated;
        refused.reasons = vec![QuotaCalibrationRefusal {
            kind: QuotaRefusalKind::TooFewSamples,
            detail: "3 blocks; 12 needed".to_owned(),
        }];
        refused.weights.iter_mut().for_each(|weight| {
            weight.points_per_million_tokens = None;
            weight.standard_error = None;
        });
        let no_tokens = weekly(
            "codex",
            "codex:primary",
            "primary",
            Some("codex"),
            true,
            vec![
                identified(QuotaTokenClass::Input, 1.0),
                identified(QuotaTokenClass::Output, 1.0),
                class_status(QuotaTokenClass::CacheCreation, QuotaClassWeightStatus::NoTokens),
                identified(QuotaTokenClass::CacheRead, 1.0),
            ],
            None,
        );
        let calibration = report(vec![refused, no_tokens]);
        let families = [
            family("c", vec![run("c", "claude", 1_000_000, 0, Some(0), 0)]),
            family("x", vec![run("x", "codex", 1_000_000, 0, Some(50_000), 0)]),
        ];
        let (lines, _) = for_arm(families.iter().collect(), Some(&calibration), None);
        let claude = lines.iter().find(|line| line.driver == "claude").unwrap();
        assert!(claude.percent_per_merged_family.is_none());
        assert!(claude.standard_error.is_none());
        assert!(
            claude
                .not_calibrated_reason
                .as_deref()
                .unwrap()
                .contains("too few samples"),
            "{claude:?}"
        );
        let codex = lines.iter().find(|line| line.driver == "codex").unwrap();
        assert!(codex.percent_per_merged_family.is_none());
        assert!(
            codex
                .not_calibrated_reason
                .as_deref()
                .unwrap()
                .contains("cache_creation"),
            "{codex:?}"
        );
    }

    #[test]
    fn kiro_line_uses_the_allowance_and_marks_a_lower_bound() {
        let pool = KiroCreditPool::builder()
            .allowance_credits(1_000.0)
            .allowance_source(KiroAllowanceSource::ProviderReport)
            .billing_period_days(30)
            .since_epoch_s(0)
            .until_epoch_s(1)
            .build();
        let complete = [
            family("a", vec![kiro_run("a", Some(10.0))]),
            family("b", vec![kiro_run("b", Some(20.0))]),
        ];
        let (_, share) = for_arm(complete.iter().collect(), None, Some(&pool));
        let share = share.expect("kiro line");
        assert_eq!(share.percent_per_merged_family, Some(1.5));
        assert!(!share.lower_bound);
        assert_eq!(share.allowance_source, Some(KiroAllowanceSource::ProviderReport));

        let missing = [
            family("a", vec![kiro_run("a", Some(10.0))]),
            family("b", vec![kiro_run("b", None)]),
        ];
        let (_, share) = for_arm(missing.iter().collect(), None, Some(&pool));
        let share = share.expect("kiro line");
        assert!(share.lower_bound);
        assert_eq!(share.percent_per_merged_family, Some(0.5));

        let unset = KiroCreditPool::builder()
            .billing_period_days(30)
            .since_epoch_s(0)
            .until_epoch_s(1)
            .build();
        let (_, share) = for_arm(complete.iter().collect(), None, Some(&unset));
        let share = share.expect("kiro line");
        assert!(share.percent_per_merged_family.is_none());
        assert!(share.allowance_credits.is_none());

        let (_, share) = for_arm(complete.iter().collect(), None, None);
        let share = share.expect("kiro line without a pool");
        assert!(share.percent_per_merged_family.is_none());
        assert!(share.allowance_credits.is_none());
    }

    #[test]
    fn missing_fit_and_uncalibrated_delta_keep_the_stored_reason() {
        let families = [family("a", vec![run("a", "claude", 1_000_000, 0, Some(0), 0)])];
        let (lines, _) = for_arm(families.iter().collect(), None, None);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].percent_per_merged_family.is_none());
        assert!(
            lines[0]
                .not_calibrated_reason
                .as_deref()
                .unwrap()
                .contains("has not fitted"),
            "{:#?}",
            lines[0]
        );

        let mut gap_report = report(vec![]);
        gap_report.drivers_without_readings = vec![boss_protocol::QuotaDriverGap {
            driver: "claude".into(),
            detail: "every probe failed".into(),
        }];
        let (deltas, _) = deltas(
            families.iter().collect(),
            families.iter().collect(),
            Some(&gap_report),
            None,
        );
        assert_eq!(deltas.len(), 1);
        assert!(deltas[0].percent_per_merged_family.is_none());
        assert_eq!(
            deltas[0].not_calibrated_reason.as_deref(),
            Some("every probe failed"),
            "{:#?}",
            deltas[0]
        );
    }

    #[test]
    fn no_total_sums_across_drivers_or_allowances() {
        let claude = weekly(
            "claude",
            "weekly:all",
            "Current week (all models)",
            Some("all models"),
            true,
            all_weights([1.0, 0.0, 0.0, 0.0]),
            None,
        );
        let agy = weekly(
            "agy",
            "agy:week",
            "Gemini Models week",
            Some("Gemini Models"),
            true,
            all_weights([3.0, 0.0, 0.0, 0.0]),
            None,
        );
        let agy_3p = weekly(
            "agy-3p",
            "agy-3p:week",
            "3p week",
            Some("3p"),
            true,
            all_weights([5.0, 0.0, 0.0, 0.0]),
            None,
        );
        let calibration = report(vec![claude, agy, agy_3p]);
        let families = [family(
            "mix",
            vec![
                run("c", "claude", 1_000_000, 0, Some(0), 0),
                run("a", "agy", 1_000_000, 0, Some(0), 0),
                run("p", "agy-3p", 1_000_000, 0, Some(0), 0),
            ],
        )];
        let (lines, _) = for_arm(families.iter().collect(), Some(&calibration), None);
        let percents: Vec<_> = lines
            .iter()
            .map(|line| (line.driver.as_str(), line.percent_per_merged_family))
            .collect();
        assert_eq!(
            percents,
            [("agy", Some(3.0)), ("agy-3p", Some(5.0)), ("claude", Some(1.0)),]
        );
        assert!(
            lines.iter().all(|line| line.percent_per_merged_family != Some(9.0)),
            "agy and agy-3p must not be added together or to claude"
        );
    }

    #[test]
    fn delta_uses_the_difference_of_the_token_vectors() {
        let covariance = identity_cov(&["input", "output", QUOTA_BACKGROUND_TERM]);
        let calibration = report(vec![weekly(
            "claude",
            "weekly:all",
            "Current week (all models)",
            Some("all models"),
            true,
            vec![
                identified(QuotaTokenClass::Input, 1.0),
                identified(QuotaTokenClass::Output, 2.0),
                class_status(QuotaTokenClass::CacheCreation, QuotaClassWeightStatus::NotReported),
                class_status(QuotaTokenClass::CacheRead, QuotaClassWeightStatus::NotReported),
            ],
            Some(covariance),
        )]);
        let treatment = [family("t", vec![run("t", "claude", 2_000_000, 2_000_000, None, 0)])];
        let control = [family("c", vec![run("c", "claude", 1_000_000, 0, None, 0)])];
        let (deltas, _) = deltas(
            treatment.iter().collect(),
            control.iter().collect(),
            Some(&calibration),
            None,
        );
        assert_eq!(deltas.len(), 1);
        // Δt = [1M, 2M] → millions [1, 2]; 1*1 + 2*2 = 5.
        assert!((deltas[0].percent_per_merged_family.unwrap() - 5.0).abs() < 1e-12);
        // tᵀ I t = 1+4 = 5; √5.
        assert!((deltas[0].standard_error.unwrap() - 5.0_f64.sqrt()).abs() < 1e-12);
    }

    #[test]
    fn delta_refuses_when_either_arm_has_tokens_the_fit_does_not_support() {
        let calibration = report(vec![weekly(
            "claude",
            "weekly:all",
            "Current week (all models)",
            Some("all models"),
            true,
            vec![
                identified(QuotaTokenClass::Input, 1.0),
                identified(QuotaTokenClass::Output, 1.0),
                class_status(QuotaTokenClass::CacheCreation, QuotaClassWeightStatus::NoTokens),
                identified(QuotaTokenClass::CacheRead, 1.0),
            ],
            None,
        )]);
        let treatment = [family("t", vec![run("t", "claude", 1_000_000, 0, Some(0), 0)])];
        let control = [family("c", vec![run("c", "claude", 1_000_000, 0, Some(50_000), 0)])];
        let (delta_lines, _) = deltas(
            treatment.iter().collect(),
            control.iter().collect(),
            Some(&calibration),
            None,
        );
        assert_eq!(delta_lines.len(), 1);
        assert!(delta_lines[0].percent_per_merged_family.is_none(), "{delta_lines:#?}");
        assert!(delta_lines[0].standard_error.is_none(), "{delta_lines:#?}");
        let reason = delta_lines[0].not_calibrated_reason.as_deref().unwrap();
        assert!(
            reason.contains("control") && reason.contains("cache_creation"),
            "{reason}"
        );

        let both = [family("b", vec![run("b", "claude", 1_000_000, 0, Some(50_000), 0)])];
        let (delta_lines, _) = deltas(both.iter().collect(), both.iter().collect(), Some(&calibration), None);
        assert_eq!(delta_lines.len(), 1);
        assert!(delta_lines[0].percent_per_merged_family.is_none(), "{delta_lines:#?}");
        assert!(delta_lines[0].standard_error.is_none(), "{delta_lines:#?}");
        assert!(
            delta_lines[0]
                .not_calibrated_reason
                .as_deref()
                .unwrap()
                .contains("cache_creation"),
            "{delta_lines:#?}"
        );
    }

    #[test]
    fn deltas_require_merged_families_in_both_arms_but_not_driver_tokens() {
        let calibration = report(vec![weekly(
            "claude",
            "weekly:all",
            "Current week (all models)",
            Some("all models"),
            true,
            all_weights([1.0, 0.0, 0.0, 0.0]),
            None,
        )]);
        let treatment = [family("t", vec![run("t", "claude", 1_000_000, 0, Some(0), 0)])];
        let empty: Vec<FamilyOutcomeRecord> = Vec::new();
        let (delta_lines, _) = deltas(
            treatment.iter().collect(),
            empty.iter().collect(),
            Some(&calibration),
            None,
        );
        let claude = delta_lines.iter().find(|line| line.driver == "claude").unwrap();
        assert!(claude.percent_per_merged_family.is_none(), "{claude:?}");
        assert!(claude.standard_error.is_none(), "{claude:?}");
        assert_eq!(
            claude.not_calibrated_reason.as_deref(),
            Some("the control arm has no merged families")
        );

        // A driver absent from a nonempty cohort spent zero, which is a
        // measured usage rather than a missing denominator.
        let control = [family("c", vec![run("c", "codex", 1_000_000, 0, Some(0), 0)])];
        let (delta_lines, _) = deltas(
            treatment.iter().collect(),
            control.iter().collect(),
            Some(&calibration),
            None,
        );
        let claude = delta_lines.iter().find(|line| line.driver == "claude").unwrap();
        assert_eq!(claude.percent_per_merged_family, Some(1.0), "{claude:?}");
        assert!(claude.not_calibrated_reason.is_none(), "{claude:?}");
    }

    #[test]
    fn kiro_delta_with_missing_credits_is_not_a_lower_bound() {
        let pool = KiroCreditPool::builder()
            .allowance_credits(1_000.0)
            .allowance_source(KiroAllowanceSource::ProviderReport)
            .billing_period_days(30)
            .since_epoch_s(0)
            .until_epoch_s(1)
            .build();
        let complete = [family("a", vec![kiro_run("a", Some(10.0))])];
        let missing = [family("b", vec![kiro_run("b", None)])];
        let delta = kiro_delta(
            &usage(&complete.iter().collect::<Vec<_>>()),
            &usage(&missing.iter().collect::<Vec<_>>()),
            Some(&pool),
        )
        .unwrap();
        assert!(delta.percent_per_merged_family.is_none(), "{delta:?}");
        assert!(!delta.lower_bound, "{delta:?}");
        assert!(
            delta.not_comparable_reason.as_deref().unwrap().contains("control"),
            "{delta:?}"
        );

        let delta = kiro_delta(
            &usage(&missing.iter().collect::<Vec<_>>()),
            &usage(&missing.iter().collect::<Vec<_>>()),
            Some(&pool),
        )
        .unwrap();
        assert!(delta.percent_per_merged_family.is_none(), "{delta:?}");
        assert!(!delta.lower_bound, "{delta:?}");

        // No Kiro runs in a nonempty arm is zero usage, not a missing bound.
        let non_kiro = [family("c", vec![run("c", "claude", 1_000_000, 0, Some(0), 0)])];
        let delta = kiro_delta(
            &usage(&complete.iter().collect::<Vec<_>>()),
            &usage(&non_kiro.iter().collect::<Vec<_>>()),
            Some(&pool),
        )
        .unwrap();
        assert_eq!(delta.percent_per_merged_family, Some(1.0), "{delta:?}");
        assert!(!delta.lower_bound, "{delta:?}");

        // An arm with no merged families has no denominator at all.
        let empty: Vec<FamilyOutcomeRecord> = Vec::new();
        let delta = kiro_delta(
            &usage(&complete.iter().collect::<Vec<_>>()),
            &usage(&empty.iter().collect::<Vec<_>>()),
            Some(&pool),
        )
        .unwrap();
        assert!(delta.percent_per_merged_family.is_none(), "{delta:?}");
        assert_eq!(
            delta.not_comparable_reason.as_deref(),
            Some("the control arm has no merged families")
        );
    }

    #[test]
    fn a_class_with_no_stored_weight_is_not_silently_dropped() {
        let calibration = report(vec![weekly(
            "claude",
            "weekly:all",
            "Current week (all models)",
            Some("all models"),
            true,
            vec![
                identified(QuotaTokenClass::Input, 1.0),
                identified(QuotaTokenClass::Output, 1.0),
                identified(QuotaTokenClass::CacheRead, 1.0),
            ],
            None,
        )]);
        let families = [family("a", vec![run("a", "claude", 1_000_000, 0, Some(50_000), 0)])];
        let (lines, _) = for_arm(families.iter().collect(), Some(&calibration), None);
        assert_eq!(lines.len(), 1, "{lines:#?}");
        assert!(lines[0].percent_per_merged_family.is_none(), "{lines:#?}");
        assert!(lines[0].standard_error.is_none(), "{lines:#?}");
        assert_eq!(
            lines[0].not_calibrated_reason.as_deref(),
            Some("cache_creation has no stored weight")
        );
    }

    #[test]
    fn grouping_follows_the_run_driver_not_the_first_launch() {
        let calibration = report(vec![weekly(
            "codex",
            "codex:primary",
            "primary",
            Some("codex"),
            true,
            all_weights([1.0, 0.0, 0.0, 0.0]),
            None,
        )]);
        let mut mixed = family("m", vec![run("c", "codex", 1_000_000, 0, Some(0), 0)]);
        mixed.first_driver = Some("claude".into());
        let (lines, _) = for_arm(vec![&mixed], Some(&calibration), None);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].driver, "codex");
        assert_eq!(lines[0].percent_per_merged_family, Some(1.0));
    }
}
