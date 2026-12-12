//! Estimated quota weights: how many percentage points of a provider quota
//! window one million tokens of each class is fitted to consume.
//!
//! # What this is, and what it is not
//!
//! [`super::DriverQuotaReading`] is the provider's own figure. Everything in
//! this module is the opposite: an *estimate* the engine fits by comparing
//! the provider's readings with its own per-run token records. A weight is
//! therefore only as good as the fit behind it, so no weight travels without
//! the sample count, date range and fit quality it came from, and a series
//! whose weights are not well identified carries reasons instead of numbers.
//! Nothing here is a provider figure and nothing here is hard-coded.
//!
//! # Separate pools
//!
//! Each series is one provider allowance on one driver, and is its own quota
//! pool: a driver, the allowance's id and its window length. A provider can
//! report several allowances of the same length (a whole-plan weekly
//! allowance beside per-model ones), so two series of one driver are
//! different pools too. Percentages are never added across pools or across
//! providers, and Kiro's credit allowance ([`KiroCreditPool`]) is a further
//! pool measured in credits, never tokens.

use serde::{Deserialize, Serialize};

use super::DriverQuotaWindow;

/// The token classes a quota weight is fitted for. They are the four classes
/// the engine records per run; no other split is available to calibrate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaTokenClass {
    Input,
    Output,
    CacheCreation,
    CacheRead,
}

impl QuotaTokenClass {
    /// Every class, in the order weights and covariance terms are reported.
    pub const ALL: [Self; 4] = [Self::Input, Self::Output, Self::CacheCreation, Self::CacheRead];

    /// Stable lowercase slug, matching the serde form.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::Output => "output",
            Self::CacheCreation => "cache_creation",
            Self::CacheRead => "cache_read",
        }
    }
}

/// The covariance term naming the fitted background (non-Boss) usage rate,
/// in percentage points per hour. Listed after the token classes.
pub const QUOTA_BACKGROUND_TERM: &str = "background_hours";

/// Whether a series' weights may be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaCalibrationStatus {
    /// Every check passed; the weights are reported with their uncertainty.
    Calibrated,
    /// At least one check failed. [`QuotaSeriesCalibration::reasons`] says
    /// which, and no weight is reported.
    NotCalibrated,
}

/// How well one class's weight is pinned down by the recorded data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaClassWeightStatus {
    /// The weight's uncertainty is small against the recorded quota movement.
    Identified,
    /// The data cannot separate this class's weight from the other terms.
    NotIdentified,
    /// No token of this class was recorded in the fitted sample, so the data
    /// says nothing about its weight. This is not a weight of zero.
    NoTokens,
    /// The driver's runs do not record this class (most intervals with
    /// measured runs carry no figure for it), so no weight can be fitted.
    /// Whatever the provider charges for it lands in the other weights, the
    /// background rate or the residual. This is not a weight of zero.
    NotReported,
}

/// Why a series was refused. Distinct kinds because the remedies differ:
/// more history, finer provider readings, or less interactive use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaRefusalKind {
    /// No interval survived classification (all crossed a reset, lacked
    /// complete token counts, or showed quota falling).
    NoUsableIntervals,
    /// Usable intervals exist but the engine recorded no tokens in them.
    NoBossTokens,
    /// Too few observations for the number of fitted terms.
    TooFewSamples,
    /// The quota moved too little to measure a slope.
    TooLittleMovement,
    /// The provider reports in steps too large for the movement recorded.
    ReadingsTooCoarse,
    /// Quota fell without a reset too often for deltas to mean consumption.
    NotCumulative,
    /// The fitted model explains too little of the quota movement.
    PoorFit,
    /// Too many observations had to be down-weighted as non-Boss usage.
    Contaminated,
    /// At least one token class cannot be separated from the others.
    ClassesNotSeparable,
}

impl QuotaRefusalKind {
    /// One short phrase for a readout. Both the stored report and the
    /// experiment readouts use this wording so the same refusal reads the
    /// same on every surface.
    pub fn label(self) -> &'static str {
        match self {
            Self::NoUsableIntervals => "no usable intervals",
            Self::NoBossTokens => "no engine tokens",
            Self::TooFewSamples => "too few samples",
            Self::TooLittleMovement => "too little quota movement",
            Self::ReadingsTooCoarse => "readings too coarse",
            Self::NotCumulative => "quota not cumulative",
            Self::PoorFit => "poor fit",
            Self::Contaminated => "too much usage outside Boss",
            Self::ClassesNotSeparable => "token classes not separable",
        }
    }
}

/// One reason a series is not calibrated, with the numbers behind it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaCalibrationRefusal {
    pub kind: QuotaRefusalKind,
    /// One sentence naming the measured value and the limit it missed.
    pub detail: String,
}

/// The fitted weight for one token class.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct QuotaClassWeight {
    pub class: QuotaTokenClass,
    pub status: QuotaClassWeightStatus,
    /// Tokens of this class recorded in the fitted sample. For a class that
    /// is [`QuotaClassWeightStatus::NotReported`] these are the few figures
    /// that were recorded; the fit ignores them.
    pub tokens: i64,
    /// Percentage points of the quota window per million tokens. Present
    /// only when the series is calibrated and this class is identified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub points_per_million_tokens: Option<f64>,
    /// One standard error of [`Self::points_per_million_tokens`], in the
    /// same unit. Present exactly when the weight is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standard_error: Option<f64>,
    /// How far one standard error of this weight would move the explained
    /// quota, as a fraction of all recorded movement. The identification
    /// test. Absent when the class had no tokens, when there are too few
    /// active blocks to estimate it, or when the class cannot be separated
    /// from another term at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncertainty_share: Option<f64>,
    /// The term this weight's estimate trades off against most strongly,
    /// when it is not identified: a class slug or [`QUOTA_BACKGROUND_TERM`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trades_off_with: Option<String>,
}

/// Every interval of a series, counted by what was done with it. The seven
/// counts sum to [`Self::total`]: no interval is dropped without a count.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, bon::Builder)]
pub struct QuotaIntervalCounts {
    pub total: u32,
    /// The engine recorded tokens; used in the fit.
    #[builder(default)]
    pub active: u32,
    /// No engine tokens and the quota did not move; used in the fit, where
    /// it pins the background rate at zero.
    #[builder(default)]
    pub idle: u32,
    /// No engine tokens but the quota moved: usage outside Boss. Flagged
    /// here and used in the fit only to estimate the background rate.
    #[builder(default)]
    pub external_only: u32,
    /// The window reset between the two readings; excluded.
    #[builder(default)]
    pub crossed_reset: u32,
    /// A boundary predates token capture; excluded.
    #[builder(default)]
    pub tokens_unknown: u32,
    /// A run in the interval has no token record, or lacks a class the
    /// driver's runs otherwise record; excluded.
    #[builder(default)]
    pub tokens_incomplete: u32,
    /// The quota fell with no reset reported; excluded.
    #[builder(default)]
    pub quota_fell: u32,
    /// Percentage points the quota moved across `external_only` intervals.
    #[builder(default)]
    pub external_only_points: f64,
    /// Hours covered by `idle` and `external_only` intervals.
    #[builder(default)]
    pub idle_hours: f64,
    /// Hours covered by `active` intervals.
    #[builder(default)]
    pub active_hours: f64,
}

/// Fit quality for one series. Present whenever a fit ran, including for a
/// series that was then refused, so the refusal can be checked.
///
/// Observations are time blocks: consecutive intervals merged so the
/// provider's rounding is small against each block's movement. A block is
/// *active* when the engine recorded tokens in it. The weights rest on the
/// active blocks, so every quality figure below is over those; blocks with
/// no engine tokens stay in the fit only to pin down the background rate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
pub struct QuotaFitQuality {
    /// Every block in the fit.
    pub blocks: u32,
    /// Sample count behind the weights: blocks with engine tokens.
    pub active_blocks: u32,
    /// Fitted terms: token classes with tokens, plus the background rate.
    pub parameters: u32,
    /// Length of the time blocks intervals were merged into, in seconds.
    pub block_span_seconds: i64,
    /// Estimated step the provider reports in, in percentage points: the
    /// largest step that divides every movement between consecutive
    /// readings, which is never smaller than the true step. `0` when the
    /// readings are finer than a thousandth of a point.
    pub resolution_points: f64,
    /// Percentage points the quota moved across the active blocks.
    pub movement_points: f64,
    /// Start of the earliest fitted block (epoch seconds).
    pub first_epoch_s: i64,
    /// End of the latest fitted block (epoch seconds).
    pub last_epoch_s: i64,
    /// Share of the variation in quota movement between active blocks at
    /// full weight that the model explains. Negative when the model does
    /// worse than a constant. Down-weighted blocks are left out of this and
    /// counted in `downweighted_blocks`.
    pub r_squared: f64,
    /// Root mean square residual over active blocks at full weight.
    pub residual_rms_points: f64,
    /// Largest absolute residual over active blocks.
    pub max_abs_residual_points: f64,
    /// Active blocks down-weighted because the quota moved more than the
    /// engine's tokens and the background rate explain.
    pub downweighted_blocks: u32,
    /// Movement in those blocks the model left unexplained, in points.
    pub downweighted_points: f64,
    /// Blocks with no engine tokens that were down-weighted for the same
    /// reason: a burst of outside usage while the engine was idle. They pull
    /// the background rate down if left at full weight, so they are counted
    /// apart from the active blocks above.
    #[serde(default)]
    #[builder(default)]
    pub downweighted_idle_blocks: u32,
    /// Movement in those blocks the model left unexplained, in points.
    #[serde(default)]
    #[builder(default)]
    pub downweighted_idle_points: f64,
    /// Rounding noise from the provider's reporting step, as a share of the
    /// variation in block movement. The block length is chosen to keep this
    /// small.
    pub quantization_share: f64,
    /// Of `movement_points`, how much the fit attributes to the engine's
    /// tokens. Reported for refused series too: the total is often pinned
    /// down when the split between classes is not.
    pub token_points: f64,
    /// One standard error of `token_points`. Absent when there are too few
    /// active blocks to estimate it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_points_standard_error: Option<f64>,
    /// Of `movement_points`, how much the fit attributes to the background
    /// rate. The remainder is residual.
    pub background_points: f64,
}

/// One model's share of the tokens in the fitted sample. Weights are fitted
/// per token class across every model the driver ran, so a weight describes
/// this mix and not any single model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaModelTokens {
    pub model: String,
    pub tokens: i64,
}

/// Covariance of the fitted terms, kept so an estimate built from several
/// weights can carry its own uncertainty.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaWeightCovariance {
    /// Term names: [`QuotaTokenClass::as_str`] slugs for the fitted classes,
    /// then [`QUOTA_BACKGROUND_TERM`].
    pub terms: Vec<String>,
    /// Row-major `terms.len()` by `terms.len()` matrix. Class terms are in
    /// points per million tokens; the background term in points per hour.
    pub values: Vec<f64>,
}

/// The calibration of one quota pool: one provider allowance on one driver.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct QuotaSeriesCalibration {
    /// Driver slug, same vocabulary as [`super::DriverQuotaEntry::driver`].
    pub driver: String,
    pub window: DriverQuotaWindow,
    /// The provider allowance this series follows, from
    /// [`super::DriverQuotaLimit::id`]. Together with `driver` and `window`
    /// it identifies the pool. `None` for readings stored before each
    /// allowance was kept separately; that older series is never merged into
    /// a named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_id: Option<String>,
    /// The provider's wording for the allowance, from
    /// [`super::DriverQuotaLimit::label`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_label: Option<String>,
    /// The model group the provider scopes this allowance to, when it names
    /// one. The fit does not use it: the weights below count the tokens of
    /// every model the driver ran (see `model_mix`), so for an allowance
    /// that only some models draw on they are an average over that mix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_group: Option<String>,
    /// Provider-derived all-models mark carried from the stored allowance.
    /// The readout uses this provider-derived mark to lead with the
    /// all-models allowance; it never infers the mark from the label or from
    /// a missing model group.
    #[serde(default)]
    #[builder(default)]
    pub covers_all_models: bool,
    pub status: QuotaCalibrationStatus,
    /// Why the series is not calibrated; empty when it is.
    #[serde(default)]
    #[builder(default)]
    pub reasons: Vec<QuotaCalibrationRefusal>,
    /// One entry per [`QuotaTokenClass`], in [`QuotaTokenClass::ALL`] order.
    #[serde(default)]
    #[builder(default)]
    pub weights: Vec<QuotaClassWeight>,
    /// Fitted usage the engine's tokens do not account for, in percentage
    /// points per hour. Present only when the series is calibrated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_points_per_hour: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_standard_error: Option<f64>,
    /// Present only when the series is calibrated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub covariance: Option<QuotaWeightCovariance>,
    /// Absent when no fit could run at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fit: Option<QuotaFitQuality>,
    pub intervals: QuotaIntervalCounts,
    /// Tokens in the fitted sample by model, largest first.
    #[serde(default)]
    #[builder(default)]
    pub model_mix: Vec<QuotaModelTokens>,
}

/// A driver with a quota probe but nothing to fit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaDriverGap {
    pub driver: String,
    /// One sentence: no readings stored, or every probe failed and how.
    pub detail: String,
}

/// Where [`KiroCreditPool::allowance_credits`] came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KiroAllowanceSource {
    /// The plan total in `kiro-cli`'s own usage report.
    ProviderReport,
    /// The `kiro.credit_allowance` setting, which overrides the report.
    Setting,
}

/// The plan figures in the latest `kiro-cli` usage report the engine read.
/// They cover the plan's own credits only: Kiro counts trial and add-on
/// credits in separate pools.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KiroPlanReport {
    pub observed_at_epoch_s: i64,
    /// Plan credits for the billing period.
    pub allowance_credits: f64,
    /// Plan credits used so far this period by everything on the account,
    /// not only by engine runs. `None` when the report gave no amount.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_credits: Option<f64>,
    /// Kiro's own percentage of the plan used.
    pub used_percent: f64,
    /// The date the plan resets, as Kiro printed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_on: Option<String>,
}

/// Resolved Kiro plan allowance, independent of measured usage.
#[derive(Debug, Clone, Copy, PartialEq, bon::Builder)]
pub struct KiroAllowance {
    pub allowance_credits: Option<f64>,
    pub allowance_source: Option<KiroAllowanceSource>,
}

/// Kiro's quota pool. Kiro bills credits against a plan allowance, so its
/// share is direct (credits over allowance) and involves no fitted weight.
/// Credits are never converted to tokens and this pool is never added to
/// another provider's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
pub struct KiroCreditPool {
    /// Plan credits per billing period: the `kiro.credit_allowance` setting
    /// when it is set, otherwise the plan total Kiro last reported. `None`
    /// means neither is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowance_credits: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowance_source: Option<KiroAllowanceSource>,
    /// Kiro's own latest plan report. `None` until a Kiro quota probe has
    /// returned one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<KiroPlanReport>,
    /// Length in days of the window below, from `kiro.billing_period_days`.
    pub billing_period_days: i64,
    /// The trailing window the engine-recorded credit totals below cover. It
    /// has the length of one billing period but is not Kiro's own billing
    /// cycle: Kiro reports when the plan resets, not when the period began.
    pub since_epoch_s: i64,
    pub until_epoch_s: i64,
    /// Kiro runs with recorded credits in that window.
    #[builder(default)]
    pub runs_with_credits: u32,
    /// Main-portion credits recorded in that window; the portion Kiro's own
    /// cumulative session total reports. `None` when no run recorded one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_credits: Option<f64>,
    /// True when some runs with credits recorded no main portion, so
    /// `main_credits` is a floor.
    #[serde(default)]
    #[builder(default)]
    pub main_credits_partial: bool,
    /// Recorded separately and not counted in the share: whether Kiro draws
    /// these from the plan allowance has not been verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auxiliary_credits: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegated_credits: Option<f64>,
    /// `main_credits` as a percentage of `allowance_credits`. `None` until
    /// the allowance is known and at least one run recorded credits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent_of_allowance: Option<f64>,
}

/// Output of `boss cost quota-weights`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, bon::Builder)]
pub struct QuotaCalibrationReport {
    /// When the fit below was computed. `None` means the engine has not
    /// stored a calibration yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fitted_at_epoch_s: Option<i64>,
    /// True for the fit the engine stored on its schedule; false for one
    /// recomputed for this read and not stored.
    #[serde(default)]
    #[builder(default)]
    pub stored: bool,
    /// The span of recorded quota history the fit read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_epoch_s: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_epoch_s: Option<i64>,
    /// One entry per `(driver, allowance, window)` with at least one
    /// interval.
    #[serde(default)]
    #[builder(default)]
    pub series: Vec<QuotaSeriesCalibration>,
    /// Probed drivers with no interval to fit.
    #[serde(default)]
    #[builder(default)]
    pub drivers_without_readings: Vec<QuotaDriverGap>,
    /// Kiro's credit pool, read from Kiro's latest plan report, settings and
    /// run records at request time. Never part of the stored fit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kiro: Option<KiroCreditPool>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn class_slugs_match_the_wire_form() {
        for class in QuotaTokenClass::ALL {
            let wire = serde_json::to_value(class).expect("serialize");
            assert_eq!(wire, class.as_str());
        }
    }

    #[test]
    fn empty_report_reads_as_never_fitted() {
        let report: QuotaCalibrationReport = serde_json::from_str("{}").expect("deserialize");
        assert_eq!(report.fitted_at_epoch_s, None);
        assert!(report.series.is_empty());
        assert!(report.kiro.is_none());
    }

    #[test]
    fn refused_series_carries_no_weight_on_the_wire() {
        let series = QuotaSeriesCalibration::builder()
            .driver("claude")
            .window(DriverQuotaWindow::Weekly)
            .status(QuotaCalibrationStatus::NotCalibrated)
            .reasons(vec![QuotaCalibrationRefusal {
                kind: QuotaRefusalKind::TooFewSamples,
                detail: "3 blocks; 12 needed".to_owned(),
            }])
            .weights(vec![
                QuotaClassWeight::builder()
                    .class(QuotaTokenClass::Output)
                    .status(QuotaClassWeightStatus::NotIdentified)
                    .tokens(10)
                    .build(),
            ])
            .intervals(QuotaIntervalCounts::builder().total(4).active(4).build())
            .build();
        let wire = serde_json::to_value(&series).expect("serialize");
        assert_eq!(wire["status"], "not_calibrated");
        assert_eq!(wire["reasons"][0]["kind"], "too_few_samples");
        assert!(wire["weights"][0].get("points_per_million_tokens").is_none());
        assert!(wire.get("covariance").is_none());
        let back: QuotaSeriesCalibration = serde_json::from_value(wire).expect("deserialize");
        assert_eq!(back, series);
    }

    #[test]
    fn unknown_kiro_allowance_is_absent_not_zero() {
        let pool = KiroCreditPool::builder()
            .billing_period_days(30)
            .since_epoch_s(0)
            .until_epoch_s(2_592_000)
            .build();
        let wire = serde_json::to_value(&pool).expect("serialize");
        assert!(wire.get("allowance_credits").is_none());
        assert!(wire.get("allowance_source").is_none());
        assert!(wire.get("plan").is_none());
        assert!(wire.get("percent_of_allowance").is_none());
    }

    #[test]
    fn kiro_plan_report_round_trips_with_its_source() {
        let pool = KiroCreditPool::builder()
            .allowance_credits(9326.0)
            .allowance_source(KiroAllowanceSource::ProviderReport)
            .plan(KiroPlanReport {
                observed_at_epoch_s: 1_800_000_000,
                allowance_credits: 9326.0,
                used_credits: Some(20.07),
                used_percent: 0.2,
                resets_on: Some("2027-01-01".to_owned()),
            })
            .billing_period_days(30)
            .since_epoch_s(0)
            .until_epoch_s(2_592_000)
            .build();
        let wire = serde_json::to_value(&pool).expect("serialize");
        assert_eq!(wire["allowance_source"], "provider_report");
        assert_eq!(wire["plan"]["resets_on"], "2027-01-01");
        let back: KiroCreditPool = serde_json::from_value(wire).expect("deserialize");
        assert_eq!(back, pool);
    }
}
