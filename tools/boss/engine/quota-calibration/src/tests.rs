//! Fits on synthetic histories whose true weights are known.
//!
//! Every weight and rate in this file is invented for the test. None is a
//! provider figure.

use boss_protocol::{
    CostBucket, CostMeasurement, DriverQuotaEntry, DriverQuotaFailureKind, DriverQuotaHistory,
    DriverQuotaHistoryInterval, DriverQuotaOutcome, DriverQuotaReading, DriverQuotaWindow, QUOTA_BACKGROUND_TERM,
    QuotaCalibrationStatus, QuotaClassWeightStatus, QuotaRefusalKind, QuotaSeriesCalibration, QuotaTokenClass,
};

use super::*;
use crate::fit::Observation;

/// A whole number of hours, so one-hour blocks line up with the samples.
const START: i64 = 1_800_000_000;
/// The engine samples quota every fifteen minutes.
const TICK_SECONDS: i64 = 900;
const TICKS_PER_DAY: usize = 96;
const TICKS_PER_WEEK: usize = 7 * TICKS_PER_DAY;
/// Points per million tokens, in [`QuotaTokenClass::ALL`] order.
const TRUE_WEIGHTS: [f64; 4] = [0.5, 2.5, 0.6, 0.05];
/// Typical tokens per sample for one busy worker.
const BASE_TOKENS: [f64; 4] = [20_000.0, 4_000.0, 50_000.0, 1_000_000.0];

/// A small deterministic generator, so every run sees the same history.
struct Sequence(u64);

impl Sequence {
    /// Uniform in `[0, 1)`.
    fn next(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as f64 / (1_u64 << 31) as f64
    }

    fn pick(&mut self, options: &[f64]) -> f64 {
        options[(self.next() * options.len() as f64) as usize]
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Flaw {
    None,
    /// A boundary of the interval has no token capture.
    Unknown,
    /// A run in the interval recorded no token counts.
    Unmeasured,
    /// A run in the interval recorded every class but cache writes.
    MissingCacheWrites,
}

/// One fifteen-minute sample step.
#[derive(Debug, Clone, Copy)]
struct Tick {
    /// What the engine's runs spent, by class.
    tokens: [i64; 4],
    /// Quota movement no engine token accounts for, in points.
    outside: f64,
    flaw: Flaw,
    /// The window reset during this step.
    reset: bool,
}

impl Tick {
    fn idle() -> Self {
        Self {
            tokens: [0; 4],
            outside: 0.0,
            flaw: Flaw::None,
            reset: false,
        }
    }

    fn active(&self) -> bool {
        self.tokens.iter().sum::<i64>() > 0
    }
}

/// A bursty workload: every six hours each class picks its own level, and
/// some six-hour stretches are idle. `scale` multiplies every token count.
fn workload(seed: u64, ticks: usize, scale: f64) -> Vec<Tick> {
    let mut sequence = Sequence(seed);
    let mut levels = [0.0; 4];
    (0..ticks)
        .map(|index| {
            if index % 24 == 0 {
                let idle = sequence.next() < 0.3;
                for level in &mut levels {
                    let picked = sequence.pick(&[0.0, 0.5, 1.0, 3.0]);
                    *level = if idle { 0.0 } else { picked };
                }
            }
            let mut tick = Tick::idle();
            for ((tokens, base), level) in tick.tokens.iter_mut().zip(BASE_TOKENS).zip(levels) {
                *tokens = (base * level * scale * (0.5 + sequence.next())) as i64;
            }
            tick
        })
        .collect()
}

fn with_weekly_resets(mut ticks: Vec<Tick>) -> Vec<Tick> {
    for (index, tick) in ticks.iter_mut().enumerate() {
        tick.reset = index > 0 && index % TICKS_PER_WEEK == 0;
    }
    ticks
}

/// The classes a driver records when it records all four.
const ALL_CLASSES: [bool; 4] = [true; 4];
/// A driver whose runs never record cache writes.
const NO_CACHE_WRITES: [bool; 4] = [true, true, false, true];

/// What the history holds for runs that spent `tokens` and recorded only
/// the `recorded` classes: an unrecorded class is absent, never zero.
fn measurement(tokens: [i64; 4], unmeasured: bool, recorded: [bool; 4]) -> CostMeasurement {
    let measured = tokens.iter().sum::<i64>() > 0 && !unmeasured;
    let class = |index: usize| (measured && recorded[index]).then_some(tokens[index]);
    let total: i64 = (0..4).filter_map(class).sum();
    CostMeasurement::builder()
        .tokens_partial(measured && recorded.contains(&false))
        .maybe_input_tokens(class(0))
        .maybe_output_tokens(class(1))
        .maybe_cache_creation_tokens(class(2))
        .maybe_cache_read_tokens(class(3))
        .estimated_usd_partial(false)
        .runs_measured(u32::from(measured))
        .runs_total(u32::from(measured || unmeasured))
        .runs_unmeasured(u32::from(unmeasured))
        .runs_zero(0)
        .total_tokens(if measured { total } else { 0 })
        .build()
}

/// A synthetic driver account. Left at its defaults it reports exact weekly
/// readings, sees every reset and records every token class.
#[derive(bon::Builder)]
struct Series<'a> {
    driver: &'a str,
    #[builder(default = DriverQuotaWindow::Weekly)]
    window: DriverQuotaWindow,
    #[builder(default = TRUE_WEIGHTS)]
    weights: [f64; 4],
    /// The provider's reporting step; unset reports the exact figure.
    step: Option<f64>,
    /// What the quota read before the first tick.
    #[builder(default)]
    start_used: f64,
    /// Whether the history builder saw each reset.
    #[builder(default = true)]
    resets_reported: bool,
    /// Which classes the driver's runs record.
    #[builder(default = ALL_CLASSES)]
    records: [bool; 4],
    /// The provider's id for this allowance; unset is a reading stored
    /// before each allowance was kept separately.
    limit_id: Option<&'a str>,
    limit_label: Option<&'a str>,
    model_group: Option<&'a str>,
    /// For an allowance only some models draw on: a seed and the shares of
    /// the driver's tokens that count against it, one picked per six hours.
    /// Unset, every token counts.
    drawn_shares: Option<(u64, &'a [f64])>,
}

impl Series<'_> {
    fn exact(driver: &str) -> Series<'_> {
        Series::builder().driver(driver).build()
    }

    fn report(&self, used: f64) -> f64 {
        match self.step {
            Some(step) => (used / step).floor() * step,
            None => used,
        }
    }

    fn intervals(&self, ticks: &[Tick]) -> Vec<DriverQuotaHistoryInterval> {
        let mut used = self.start_used;
        let mut shares = self.drawn_shares.map(|(seed, options)| (Sequence(seed), options));
        let mut share = 1.0;
        ticks
            .iter()
            .enumerate()
            .map(|(index, tick)| {
                let start_used_percent = self.report(used);
                if tick.reset {
                    used = 0.0;
                }
                if let Some((sequence, options)) = &mut shares
                    && index % 24 == 0
                {
                    share = sequence.pick(options);
                }
                used += tick.outside;
                for (tokens, weight) in tick.tokens.iter().zip(self.weights) {
                    used += *tokens as f64 / 1.0e6 * weight * share;
                }
                let start_epoch_s = START + index as i64 * TICK_SECONDS;
                let total: i64 = tick.tokens.iter().sum();
                let by_model = if tick.active() && tick.flaw == Flaw::None {
                    let small = [
                        tick.tokens[0] / 4,
                        tick.tokens[1] / 4,
                        tick.tokens[2] / 4,
                        tick.tokens[3] / 4,
                    ];
                    let large = [
                        tick.tokens[0] - small[0],
                        tick.tokens[1] - small[1],
                        tick.tokens[2] - small[2],
                        tick.tokens[3] - small[3],
                    ];
                    assert_eq!(small.iter().sum::<i64>() + large.iter().sum::<i64>(), total);
                    vec![
                        CostBucket {
                            label: "model-small".to_owned(),
                            measurement: measurement(small, false, self.records),
                        },
                        CostBucket {
                            label: "model-large".to_owned(),
                            measurement: measurement(large, false, self.records),
                        },
                    ]
                } else {
                    Vec::new()
                };
                let mut recorded = self.records;
                if tick.flaw == Flaw::MissingCacheWrites {
                    recorded[2] = false;
                }
                DriverQuotaHistoryInterval::builder()
                    .driver(self.driver)
                    .window(self.window)
                    .maybe_limit_id(self.limit_id)
                    .maybe_limit_label(self.limit_label)
                    .maybe_model_group(self.model_group)
                    .start_epoch_s(start_epoch_s)
                    .end_epoch_s(start_epoch_s + TICK_SECONDS)
                    .start_used_percent(start_used_percent)
                    .end_used_percent(self.report(used))
                    .crossed_reset(tick.reset && self.resets_reported)
                    .tokens_unknown(tick.flaw == Flaw::Unknown)
                    .tokens(measurement(tick.tokens, tick.flaw == Flaw::Unmeasured, recorded))
                    .by_model(by_model)
                    .build()
            })
            .collect()
    }

    fn history(&self, ticks: &[Tick]) -> DriverQuotaHistory {
        DriverQuotaHistory {
            intervals: self.intervals(ticks),
            samples: Vec::new(),
        }
    }
}

fn only_series(history: &DriverQuotaHistory) -> QuotaSeriesCalibration {
    let mut calibration = calibrate(history);
    assert_eq!(calibration.series.len(), 1, "{:#?}", calibration.series);
    calibration.series.remove(0)
}

#[test]
fn series_keeps_the_provider_all_models_mark() {
    let mut history = Series::exact("claude").history(&[Tick::idle()]);
    assert!(!only_series(&history).covers_all_models);
    history.intervals[0].covers_all_models = true;
    assert!(only_series(&history).covers_all_models);
}

fn refusal_kinds(series: &QuotaSeriesCalibration) -> Vec<QuotaRefusalKind> {
    series.reasons.iter().map(|reason| reason.kind).collect()
}

/// Every weight is on the wire and within `tolerance` (relative) of truth.
fn assert_weights(series: &QuotaSeriesCalibration, expected: [f64; 4], tolerance: f64) {
    assert_eq!(series.status, QuotaCalibrationStatus::Calibrated, "{series:#?}");
    assert_eq!(series.reasons, Vec::new(), "{series:#?}");
    assert_eq!(series.weights.len(), 4);
    for ((weight, class), expected) in series.weights.iter().zip(QuotaTokenClass::ALL).zip(expected) {
        assert_eq!(weight.class, class);
        assert_eq!(weight.status, QuotaClassWeightStatus::Identified, "{series:#?}");
        let fitted = weight.points_per_million_tokens.expect("calibrated weight");
        assert!(
            (fitted - expected).abs() <= tolerance * expected,
            "{}: fitted {fitted}, expected {expected}\n{series:#?}",
            class.as_str()
        );
        assert!(weight.standard_error.is_some());
        assert!(
            weight
                .uncertainty_share
                .is_some_and(|share| share <= MAX_UNCERTAINTY_SHARE)
        );
        assert_eq!(weight.trades_off_with, None);
    }
}

/// A refused series carries the reasons and the fit behind them, but no
/// number that could be used as a weight.
fn assert_withholds_weights(series: &QuotaSeriesCalibration) {
    assert_eq!(series.status, QuotaCalibrationStatus::NotCalibrated, "{series:#?}");
    assert!(!series.reasons.is_empty());
    for reason in &series.reasons {
        assert!(!reason.detail.is_empty());
    }
    for weight in &series.weights {
        assert_eq!(weight.points_per_million_tokens, None, "{series:#?}");
        assert_eq!(weight.standard_error, None, "{series:#?}");
    }
    assert_eq!(series.background_points_per_hour, None);
    assert_eq!(series.background_standard_error, None);
    assert_eq!(series.covariance, None);
}

fn assert_counts_add_up(series: &QuotaSeriesCalibration) {
    let counts = &series.intervals;
    assert_eq!(
        counts.active
            + counts.idle
            + counts.external_only
            + counts.crossed_reset
            + counts.tokens_unknown
            + counts.tokens_incomplete
            + counts.quota_fell,
        counts.total,
        "{counts:#?}"
    );
}

fn assert_finite(series: &QuotaSeriesCalibration) {
    let fit = series.fit.as_ref().expect("fit ran");
    for value in [
        fit.resolution_points,
        fit.movement_points,
        fit.r_squared,
        fit.residual_rms_points,
        fit.max_abs_residual_points,
        fit.downweighted_points,
        fit.quantization_share,
        fit.token_points,
        fit.token_points_standard_error.unwrap_or(0.0),
        fit.background_points,
        series.background_points_per_hour.unwrap_or(0.0),
        series.background_standard_error.unwrap_or(0.0),
    ] {
        assert!(value.is_finite(), "{series:#?}");
    }
    for weight in &series.weights {
        for value in [
            weight.points_per_million_tokens,
            weight.standard_error,
            weight.uncertainty_share,
        ] {
            assert!(value.is_none_or(f64::is_finite), "{series:#?}");
        }
    }
    if let Some(covariance) = &series.covariance {
        assert_eq!(covariance.values.len(), covariance.terms.len() * covariance.terms.len());
        assert!(covariance.values.iter().all(|value| value.is_finite()));
    }
}

#[test]
fn recovers_known_weights_from_exact_readings() {
    let ticks = workload(1, 10 * TICKS_PER_DAY, 1.0);
    let series = only_series(&Series::exact("claude").history(&ticks));

    assert_weights(&series, TRUE_WEIGHTS, 1.0e-6);
    assert_finite(&series);
    assert_counts_add_up(&series);
    let fit = series.fit.as_ref().expect("fit ran");
    assert_eq!(fit.resolution_points, 0.0);
    assert_eq!(fit.block_span_seconds, 3_600);
    assert_eq!(fit.parameters, 5);
    assert!(fit.r_squared > 0.999_999, "{fit:#?}");
    assert_eq!(fit.downweighted_blocks, 0);
    assert_eq!(fit.first_epoch_s, START);
    assert_eq!(fit.last_epoch_s, START + (10 * TICKS_PER_DAY) as i64 * TICK_SECONDS);
    assert!((fit.token_points - fit.movement_points).abs() < 1.0e-6);
    assert!(series.background_points_per_hour.expect("calibrated") < 1.0e-9);
    assert_eq!(series.intervals.total, (10 * TICKS_PER_DAY) as u32);
    assert_eq!(
        series.intervals.active,
        ticks.iter().filter(|tick| tick.active()).count() as u32
    );
    assert_eq!(series.intervals.external_only, 0);
    let covariance = series.covariance.as_ref().expect("calibrated");
    assert_eq!(
        covariance.terms,
        ["input", "output", "cache_creation", "cache_read", QUOTA_BACKGROUND_TERM]
    );
}

#[test]
fn whole_percent_readings_are_fitted_over_longer_blocks() {
    let ticks = with_weekly_resets(workload(2, 30 * TICKS_PER_DAY, 1.0));
    let series = Series::builder().driver("claude").step(1.0).build();
    let series = only_series(&series.history(&ticks));

    let fit = series.fit.as_ref().expect("fit ran");
    assert_eq!(fit.resolution_points, 1.0);
    assert!(fit.block_span_seconds > 3_600, "{fit:#?}");
    assert!(fit.quantization_share <= MAX_QUANTIZATION_SHARE);
    assert_eq!(series.intervals.crossed_reset, 4);
    assert_finite(&series);
    assert_counts_add_up(&series);
    // Rounding to whole percents leaves real uncertainty, so the weights are
    // close to the truth, not equal to it, and each is within a few of its
    // own standard errors.
    assert_weights(&series, TRUE_WEIGHTS, 0.25);
    for (weight, expected) in series.weights.iter().zip(TRUE_WEIGHTS) {
        let fitted = weight.points_per_million_tokens.expect("calibrated weight");
        let standard_error = weight.standard_error.expect("calibrated weight");
        assert!(standard_error > 0.0);
        assert!(
            (fitted - expected).abs() <= 4.0 * standard_error,
            "{}: fitted {fitted} +/- {standard_error}, expected {expected}",
            weight.class.as_str()
        );
    }
}

#[test]
fn resets_are_counted_and_no_block_spans_one() {
    let ticks = with_weekly_resets(workload(3, 3 * TICKS_PER_WEEK, 1.0));
    let series = only_series(&Series::exact("claude").history(&ticks));

    // A block that spanned a reset would see the quota fall by tens of
    // points and the weights would not come back exact.
    assert_weights(&series, TRUE_WEIGHTS, 1.0e-6);
    assert_eq!(series.intervals.crossed_reset, 2);
    assert_eq!(series.intervals.quota_fell, 0);
    assert_counts_add_up(&series);
}

#[test]
fn quota_that_moves_while_the_engine_is_idle_sets_the_background_rate() {
    let mut ticks = workload(4, 10 * TICKS_PER_DAY, 1.0);
    for tick in &mut ticks {
        tick.outside = 0.02;
    }
    let series = only_series(&Series::exact("claude").history(&ticks));

    assert_weights(&series, TRUE_WEIGHTS, 1.0e-6);
    let idle_ticks = ticks.iter().filter(|tick| !tick.active()).count();
    assert!(idle_ticks > 0);
    assert_eq!(series.intervals.external_only, idle_ticks as u32);
    assert_eq!(series.intervals.idle, 0);
    assert!((series.intervals.external_only_points - 0.02 * idle_ticks as f64).abs() < 1.0e-6);
    assert!((series.intervals.idle_hours - idle_ticks as f64 / 4.0).abs() < 1.0e-9);
    let background = series.background_points_per_hour.expect("calibrated");
    assert!((background - 0.08).abs() < 1.0e-6, "{background}");
    let fit = series.fit.as_ref().expect("fit ran");
    assert!((fit.token_points + fit.background_points - fit.movement_points).abs() < 1.0e-6);
    assert!(fit.background_points > 0.0);
}

#[test]
fn bursts_of_outside_usage_are_downweighted_and_reported() {
    let mut ticks = with_weekly_resets(workload(5, 20 * TICKS_PER_DAY, 1.0));
    let mut burst_points = 0.0;
    let mut bursts = 0;
    for (index, tick) in ticks.iter_mut().enumerate() {
        if index % 53 == 7 && tick.active() && !tick.reset {
            tick.outside = 2.0;
            burst_points += 2.0;
            bursts += 1;
        }
    }
    assert!(bursts >= 10, "{bursts}");
    let series = Series::builder().driver("grok").step(0.1).build();
    let series = only_series(&series.history(&ticks));

    assert_weights(&series, TRUE_WEIGHTS, 0.10);
    assert_finite(&series);
    let fit = series.fit.as_ref().expect("fit ran");
    assert!((fit.resolution_points - 0.1).abs() < 1.0e-6, "{fit:#?}");
    assert!(fit.downweighted_blocks >= bursts, "{fit:#?}");
    assert!(
        (fit.downweighted_points - burst_points).abs() < 0.2 * burst_points,
        "{fit:#?}, bursts {burst_points}"
    );
    assert!(fit.max_abs_residual_points > 1.5, "{fit:#?}");
}

#[test]
fn bursts_of_outside_usage_while_the_engine_is_idle_are_reported() {
    let mut ticks = with_weekly_resets(workload(5, 20 * TICKS_PER_DAY, 1.0));
    let mut burst_points = 0.0;
    for (index, tick) in ticks.iter_mut().enumerate() {
        if index % 53 == 7 && !tick.active() && !tick.reset {
            tick.outside = 2.0;
            burst_points += 2.0;
        }
    }
    assert!(burst_points >= 10.0, "{burst_points}");
    let series = Series::builder().driver("grok").step(0.1).build();
    let series = only_series(&series.history(&ticks));

    let fit = series.fit.as_ref().expect("fit ran");
    assert!(fit.downweighted_idle_blocks > 0, "{fit:#?}");
    assert!(
        (fit.downweighted_idle_points - burst_points).abs() < 0.3 * burst_points,
        "{fit:#?}, bursts {burst_points}"
    );
}

#[test]
fn outside_usage_in_most_blocks_is_refused() {
    let mut ticks = workload(6, 10 * TICKS_PER_DAY, 1.0);
    let mut sequence = Sequence(60);
    for tick in &mut ticks {
        let burst = sequence.next() * 3.0;
        if tick.active() && sequence.next() < 0.2 {
            tick.outside = burst;
        }
    }
    let series = Series::builder().driver("grok").step(0.1).build();
    let series = only_series(&series.history(&ticks));

    // Too widespread to set aside: the fit absorbs it and explains little.
    assert_withholds_weights(&series);
    assert!(
        refusal_kinds(&series).contains(&QuotaRefusalKind::PoorFit),
        "{series:#?}"
    );
    let fit = series.fit.as_ref().expect("fit ran");
    assert!(fit.r_squared < MIN_R_SQUARED, "{fit:#?}");
    assert_finite(&series);
}

#[test]
fn a_fit_that_sets_aside_over_a_third_of_its_blocks_is_refused() {
    // The engine works one hour in four. In two of every five of those
    // hours it does little while the account is used heavily elsewhere.
    let mut sequence = Sequence(22);
    let mut ticks = Vec::new();
    let mut outside_hours = 0;
    for hour in 0..30 * 24 {
        let working = hour % 4 == 0;
        let outside = working && [0, 2].contains(&((hour / 4) % 5));
        outside_hours += u32::from(outside);
        let mut levels = [0.0; 4];
        for level in &mut levels {
            *level = sequence.pick(&[0.5, 1.0, 3.0]) * if outside { 0.02 } else { 1.0 };
        }
        for quarter in 0..4 {
            let mut tick = Tick::idle();
            if working {
                for ((tokens, base), level) in tick.tokens.iter_mut().zip(BASE_TOKENS).zip(levels) {
                    *tokens = (base * level * (0.5 + sequence.next())) as i64;
                }
            }
            if outside && quarter == 0 {
                tick.outside = 3.0;
            }
            ticks.push(tick);
        }
    }
    let series = Series::builder().driver("grok").step(0.1).build();
    let series = only_series(&series.history(&ticks));

    // The hours it kept fit well, and that is not enough.
    assert_withholds_weights(&series);
    assert_eq!(refusal_kinds(&series), [QuotaRefusalKind::Contaminated], "{series:#?}");
    let fit = series.fit.as_ref().expect("fit ran");
    assert!(fit.downweighted_blocks >= outside_hours, "{fit:#?}");
    assert!(f64::from(fit.downweighted_blocks) > MAX_DOWNWEIGHTED_SHARE * f64::from(fit.active_blocks));
    assert!(fit.r_squared > MIN_R_SQUARED, "{fit:#?}");
    assert_finite(&series);
}

/// Every class moves in step with the others, so only their total cost is
/// visible in the quota.
fn proportional_ticks(seed: u64, ticks: usize, jitter: f64) -> Vec<Tick> {
    let mut sequence = Sequence(seed);
    let mut level = 0.0;
    (0..ticks)
        .map(|index| {
            if index % 24 == 0 {
                level = sequence.pick(&[0.0, 0.5, 1.0, 3.0]);
            }
            let units = (level * (0.5 + sequence.next()) * 1_000.0) as i64;
            let mut tick = Tick::idle();
            for (tokens, base) in tick.tokens.iter_mut().zip(BASE_TOKENS) {
                let wobble = 1.0 + jitter * (sequence.next() - 0.5);
                *tokens = ((units * (base as i64 / 1_000)) as f64 * wobble) as i64;
            }
            tick
        })
        .collect()
}

#[test]
fn proportional_classes_are_refused_with_what_they_trade_off_against() {
    let ticks = proportional_ticks(7, 10 * TICKS_PER_DAY, 0.0);
    let series = only_series(&Series::exact("codex").history(&ticks));

    assert_withholds_weights(&series);
    assert_eq!(
        refusal_kinds(&series),
        [QuotaRefusalKind::ClassesNotSeparable],
        "{series:#?}"
    );
    assert!(series.reasons[0].detail.contains("trades off with"), "{series:#?}");
    for weight in &series.weights {
        assert_eq!(weight.status, QuotaClassWeightStatus::NotIdentified);
        assert_eq!(weight.uncertainty_share, None);
        assert!(weight.trades_off_with.is_some(), "{series:#?}");
        assert!(weight.tokens > 0);
    }
    // The total the tokens cost is still pinned down, and says so.
    let fit = series.fit.as_ref().expect("fit ran");
    assert!(
        (fit.token_points - fit.movement_points).abs() < 1.0e-6 * fit.movement_points,
        "{fit:#?}"
    );
    assert!(fit.token_points_standard_error.expect("uncertainty") < 1.0e-3);
    assert_finite(&series);
}

#[test]
fn nearly_proportional_classes_under_rounding_are_refused() {
    let ticks = with_weekly_resets(proportional_ticks(8, 20 * TICKS_PER_DAY, 0.04));
    let series = Series::builder().driver("grok").step(0.1).build();
    let series = only_series(&series.history(&ticks));

    assert_withholds_weights(&series);
    assert_eq!(
        refusal_kinds(&series),
        [QuotaRefusalKind::ClassesNotSeparable],
        "{series:#?}"
    );
    let unidentified: Vec<_> = series
        .weights
        .iter()
        .filter(|weight| weight.status == QuotaClassWeightStatus::NotIdentified)
        .collect();
    assert!(!unidentified.is_empty());
    for weight in unidentified {
        assert!(
            weight
                .uncertainty_share
                .is_some_and(|share| share > MAX_UNCERTAINTY_SHARE),
            "{series:#?}"
        );
        assert!(weight.trades_off_with.is_some());
    }
    let fit = series.fit.as_ref().expect("fit ran");
    let unexplained = (fit.token_points + fit.background_points - fit.movement_points).abs();
    assert!(unexplained < 0.02 * fit.movement_points, "{fit:#?}");
    assert_finite(&series);
}

#[test]
fn a_few_hours_of_history_is_too_few_samples() {
    let ticks: Vec<Tick> = (0..24_i64)
        .map(|index| Tick {
            tokens: [
                20_000 * (1 + index % 5),
                4_000 * (1 + index % 3),
                50_000 * (1 + index % 7),
                1_000_000 * (1 + index % 4),
            ],
            ..Tick::idle()
        })
        .collect();
    let series = only_series(&Series::exact("claude").history(&ticks));

    assert_withholds_weights(&series);
    let kinds = refusal_kinds(&series);
    assert!(kinds.contains(&QuotaRefusalKind::TooFewSamples), "{series:#?}");
    let fit = series.fit.as_ref().expect("fit ran");
    assert_eq!(fit.active_blocks, 6);
    assert_eq!(series.intervals.active, 24);
    assert_finite(&series);
}

#[test]
fn quota_that_barely_moved_is_refused() {
    let ticks = workload(9, 10 * TICKS_PER_DAY, 0.02);
    let series = only_series(&Series::exact("claude").history(&ticks));

    assert_withholds_weights(&series);
    assert_eq!(
        refusal_kinds(&series),
        [QuotaRefusalKind::TooLittleMovement],
        "{series:#?}"
    );
    let fit = series.fit.as_ref().expect("fit ran");
    assert!(fit.movement_points < MIN_MOVEMENT_POINTS);
}

#[test]
fn intervals_without_complete_token_counts_are_counted_and_not_fitted() {
    let mut ticks = workload(10, 10 * TICKS_PER_DAY, 1.0);
    for (index, tick) in ticks.iter_mut().enumerate() {
        if index % 50 == 3 {
            tick.flaw = Flaw::Unknown;
        } else if index % 77 == 5 {
            tick.flaw = Flaw::Unmeasured;
        }
    }
    let unknown = ticks.iter().filter(|tick| tick.flaw == Flaw::Unknown).count() as u32;
    let unmeasured = ticks.iter().filter(|tick| tick.flaw == Flaw::Unmeasured).count() as u32;
    assert!(unknown > 10 && unmeasured > 10);
    let series = only_series(&Series::exact("claude").history(&ticks));

    // The quota moved in those intervals by tokens the engine cannot count.
    // Had they been fitted, the weights would be off.
    assert_weights(&series, TRUE_WEIGHTS, 1.0e-6);
    assert_eq!(series.intervals.tokens_unknown, unknown);
    assert_eq!(series.intervals.tokens_incomplete, unmeasured);
    assert_counts_add_up(&series);
    let fit = series.fit.as_ref().expect("fit ran");
    assert_eq!(fit.downweighted_blocks, 0);
}

#[test]
fn a_class_the_driver_never_records_does_not_block_the_other_weights() {
    // Cache writes cost this quota nothing, so the three recorded classes
    // account for every movement.
    let weights = [TRUE_WEIGHTS[0], TRUE_WEIGHTS[1], 0.0, TRUE_WEIGHTS[3]];
    let ticks = workload(24, 10 * TICKS_PER_DAY, 1.0);
    let mut history = Series::builder()
        .driver("grok")
        .weights(weights)
        .records(NO_CACHE_WRITES)
        .build()
        .history(&ticks);
    for interval in &history.intervals {
        assert_eq!(interval.tokens.cache_creation_tokens, None);
        assert_eq!(interval.tokens.tokens_partial, interval.tokens.runs_measured > 0);
    }
    // A handful of runs did report a figure. Too few to make the driver one
    // that records the class, so they are shown and not fitted.
    let stray = 1_000;
    let strays: Vec<usize> = history
        .intervals
        .iter()
        .enumerate()
        .filter(|(_, interval)| interval.tokens.runs_measured > 0)
        .map(|(index, _)| index)
        .step_by(97)
        .collect();
    assert!(strays.len() > 3);
    for index in &strays {
        history.intervals[*index].tokens.cache_creation_tokens = Some(stray);
    }
    let series = only_series(&history);

    assert_eq!(series.status, QuotaCalibrationStatus::Calibrated, "{series:#?}");
    assert_eq!(series.intervals.tokens_incomplete, 0);
    assert_counts_add_up(&series);
    assert_finite(&series);
    let fit = series.fit.as_ref().expect("fit ran");
    assert_eq!(fit.parameters, 4);
    for (index, weight) in series.weights.iter().enumerate() {
        if index == 2 {
            assert_eq!(weight.class, QuotaTokenClass::CacheCreation);
            assert_eq!(weight.status, QuotaClassWeightStatus::NotReported);
            assert_eq!(weight.tokens, stray * strays.len() as i64);
            assert_eq!(weight.points_per_million_tokens, None);
            assert_eq!(weight.standard_error, None);
        } else {
            assert_eq!(weight.status, QuotaClassWeightStatus::Identified, "{series:#?}");
            let fitted = weight.points_per_million_tokens.expect("calibrated weight");
            assert!((fitted - weights[index]).abs() < 1.0e-6 * weights[index], "{series:#?}");
        }
    }
    let covariance = series.covariance.as_ref().expect("calibrated");
    assert_eq!(
        covariance.terms,
        ["input", "output", "cache_read", QUOTA_BACKGROUND_TERM]
    );
}

#[test]
fn a_series_with_nothing_fitted_still_says_which_classes_are_not_recorded() {
    let ticks: Vec<Tick> = workload(25, TICKS_PER_DAY, 1.0)
        .into_iter()
        .map(|mut tick| {
            tick.reset = true;
            tick
        })
        .collect();
    let series = only_series(
        &Series::builder()
            .driver("agy")
            .records(NO_CACHE_WRITES)
            .build()
            .history(&ticks),
    );

    assert_eq!(refusal_kinds(&series), [QuotaRefusalKind::NoUsableIntervals]);
    assert_withholds_weights(&series);
    let statuses: Vec<QuotaClassWeightStatus> = series.weights.iter().map(|weight| weight.status).collect();
    assert_eq!(
        statuses,
        [
            QuotaClassWeightStatus::NoTokens,
            QuotaClassWeightStatus::NoTokens,
            QuotaClassWeightStatus::NotReported,
            QuotaClassWeightStatus::NoTokens,
        ]
    );
}

#[test]
fn a_run_missing_a_class_the_driver_records_makes_its_interval_incomplete() {
    let mut ticks = workload(26, 10 * TICKS_PER_DAY, 1.0);
    for (index, tick) in ticks.iter_mut().enumerate() {
        if index % 41 == 7 && tick.active() {
            tick.flaw = Flaw::MissingCacheWrites;
        }
    }
    let missing = ticks
        .iter()
        .filter(|tick| tick.flaw == Flaw::MissingCacheWrites)
        .count() as u32;
    assert!(missing > 10);
    let series = only_series(&Series::exact("claude").history(&ticks));

    // The cache writes those runs made moved the quota uncounted. Had the
    // intervals been fitted with that class read as zero, the weights would
    // be off.
    assert_weights(&series, TRUE_WEIGHTS, 1.0e-6);
    assert_eq!(series.intervals.tokens_incomplete, missing);
    assert_counts_add_up(&series);
    let fit = series.fit.as_ref().expect("fit ran");
    assert_eq!(fit.downweighted_blocks, 0);
}

#[test]
fn quota_that_falls_without_a_reset_is_not_read_as_consumption() {
    let mut ticks = workload(11, 10 * TICKS_PER_DAY, 1.0);
    for (index, tick) in ticks.iter_mut().enumerate() {
        if index % 5 == 0 {
            tick.outside = -0.5;
        }
    }
    let series = Series::builder().driver("agy").start_used(60.0).build();
    let series = only_series(&series.history(&ticks));

    assert_withholds_weights(&series);
    assert!(
        refusal_kinds(&series).contains(&QuotaRefusalKind::NotCumulative),
        "{series:#?}"
    );
    assert!(f64::from(series.intervals.quota_fell) > MAX_QUOTA_FELL_SHARE * f64::from(series.intervals.total));
    assert_counts_add_up(&series);
}

#[test]
fn an_unreported_reset_is_counted_as_quota_falling() {
    let ticks = with_weekly_resets(workload(12, 3 * TICKS_PER_WEEK, 1.0));
    let series = Series::builder().driver("claude").resets_reported(false).build();
    let series = only_series(&series.history(&ticks));

    assert_weights(&series, TRUE_WEIGHTS, 1.0e-6);
    assert_eq!(series.intervals.crossed_reset, 0);
    assert_eq!(series.intervals.quota_fell, 2);
    assert_counts_add_up(&series);
}

#[test]
fn coarse_readings_over_a_short_history_are_refused() {
    let ticks = workload(13, 5 * TICKS_PER_DAY, 0.25);
    let series = Series::builder().driver("claude").step(1.0).build();
    let series = only_series(&series.history(&ticks));

    // Blocks are lengthened until rounding is small against their movement,
    // which leaves too few of them and too few reporting steps of movement.
    assert_withholds_weights(&series);
    let kinds = refusal_kinds(&series);
    assert!(kinds.contains(&QuotaRefusalKind::TooFewSamples), "{series:#?}");
    assert!(kinds.contains(&QuotaRefusalKind::TooLittleMovement), "{series:#?}");
    let fit = series.fit.as_ref().expect("fit ran");
    assert_eq!(fit.resolution_points, 1.0);
    assert_eq!(fit.block_span_seconds, 172_800);
    assert_finite(&series);
}

#[test]
fn steady_usage_read_in_whole_percents_is_too_coarse_to_fit() {
    // About one point a day, every day: whatever the block length, blocks
    // differ by less than the provider's rounding.
    let mut sequence = Sequence(21);
    let ticks: Vec<Tick> = (0..20 * TICKS_PER_DAY)
        .map(|_| {
            let mut tick = Tick::idle();
            for (tokens, base) in tick.tokens.iter_mut().zip(BASE_TOKENS) {
                *tokens = (base * 0.1 * (0.9 + 0.2 * sequence.next())) as i64;
            }
            tick
        })
        .collect();
    let series = Series::builder().driver("claude").step(1.0).build();
    let series = only_series(&series.history(&ticks));

    assert_withholds_weights(&series);
    assert!(
        refusal_kinds(&series).contains(&QuotaRefusalKind::ReadingsTooCoarse),
        "{series:#?}"
    );
    let fit = series.fit.as_ref().expect("fit ran");
    assert_eq!(fit.resolution_points, 1.0);
    assert!(fit.quantization_share > MAX_QUANTIZATION_SHARE, "{fit:#?}");
    assert_finite(&series);
}

#[test]
fn a_series_with_no_engine_tokens_is_refused_without_a_fit() {
    let mut ticks = vec![Tick::idle(); 200];
    for tick in &mut ticks {
        tick.outside = 0.05;
    }
    let series = only_series(&Series::exact("claude").history(&ticks));

    assert_withholds_weights(&series);
    assert_eq!(refusal_kinds(&series), [QuotaRefusalKind::NoBossTokens]);
    assert_eq!(series.fit, None);
    assert_eq!(series.intervals.external_only, 200);
    assert!((series.intervals.external_only_points - 10.0).abs() < 1.0e-9);
    for weight in &series.weights {
        assert_eq!(weight.status, QuotaClassWeightStatus::NoTokens);
    }
}

#[test]
fn a_series_with_nothing_usable_says_what_excluded_each_interval() {
    let mut ticks = workload(14, 40, 1.0);
    for (index, tick) in ticks.iter_mut().enumerate() {
        tick.flaw = if index % 2 == 0 {
            Flaw::Unknown
        } else {
            Flaw::Unmeasured
        };
    }
    let series = only_series(&Series::exact("claude").history(&ticks));

    assert_withholds_weights(&series);
    assert_eq!(refusal_kinds(&series), [QuotaRefusalKind::NoUsableIntervals]);
    assert_eq!(series.fit, None);
    assert_eq!(series.intervals.tokens_unknown, 20);
    assert_eq!(series.intervals.tokens_incomplete, 20);
    assert!(
        series.reasons[0].detail.contains("20 predate token capture"),
        "{series:#?}"
    );
    assert_counts_add_up(&series);
}

#[test]
fn a_class_with_no_tokens_is_reported_as_no_tokens_not_zero() {
    let mut ticks = workload(15, 10 * TICKS_PER_DAY, 1.0);
    for tick in &mut ticks {
        tick.tokens[2] = 0;
    }
    let series = only_series(&Series::exact("codex").history(&ticks));

    assert_eq!(series.status, QuotaCalibrationStatus::Calibrated, "{series:#?}");
    let fit = series.fit.as_ref().expect("fit ran");
    assert_eq!(fit.parameters, 4);
    for (index, weight) in series.weights.iter().enumerate() {
        if index == 2 {
            assert_eq!(weight.class, QuotaTokenClass::CacheCreation);
            assert_eq!(weight.status, QuotaClassWeightStatus::NoTokens);
            assert_eq!(weight.tokens, 0);
            assert_eq!(weight.points_per_million_tokens, None);
        } else {
            assert_eq!(weight.status, QuotaClassWeightStatus::Identified);
            let fitted = weight.points_per_million_tokens.expect("calibrated weight");
            assert!((fitted - TRUE_WEIGHTS[index]).abs() < 1.0e-6 * TRUE_WEIGHTS[index]);
        }
    }
    let covariance = series.covariance.as_ref().expect("calibrated");
    assert_eq!(
        covariance.terms,
        ["input", "output", "cache_read", QUOTA_BACKGROUND_TERM]
    );
}

#[test]
fn each_driver_and_window_is_its_own_pool() {
    let tripled = TRUE_WEIGHTS.map(|weight| weight * 3.0);
    let halved = TRUE_WEIGHTS.map(|weight| weight / 2.0);
    let mut history = DriverQuotaHistory::default();
    // Deliberately out of order: the result is ordered, not the input.
    history.intervals.extend(
        Series::builder()
            .driver("codex")
            .weights(tripled)
            .build()
            .intervals(&workload(16, 10 * TICKS_PER_DAY, 0.3)),
    );
    history.intervals.extend(
        Series::builder()
            .driver("claude")
            .window(DriverQuotaWindow::Other { minutes: 300 })
            .weights(halved)
            .build()
            .intervals(&workload(17, 10 * TICKS_PER_DAY, 1.0)),
    );
    history
        .intervals
        .extend(Series::exact("claude").intervals(&workload(18, 10 * TICKS_PER_DAY, 1.0)));

    let calibration = calibrate(&history);

    let pools: Vec<_> = calibration
        .series
        .iter()
        .map(|series| (series.driver.as_str(), series.window))
        .collect();
    assert_eq!(
        pools,
        [
            ("claude", DriverQuotaWindow::Weekly),
            ("claude", DriverQuotaWindow::Other { minutes: 300 }),
            ("codex", DriverQuotaWindow::Weekly),
        ]
    );
    assert_weights(&calibration.series[0], TRUE_WEIGHTS, 1.0e-6);
    assert_weights(&calibration.series[1], halved, 1.0e-6);
    assert_weights(&calibration.series[2], tripled, 1.0e-6);
    let without: Vec<_> = calibration
        .drivers_without_readings
        .iter()
        .map(|gap| gap.driver.as_str())
        .collect();
    assert_eq!(without, ["agy", "agy-3p", "grok"]);
}

#[test]
fn allowances_of_one_driver_with_the_same_window_are_separate_pools() {
    // One driver, one set of runs, three weekly figures: the whole-plan
    // allowance, a per-model allowance, and the older summary-only reading.
    // Each moves by its own weights for the same tokens.
    let ticks = workload(26, 10 * TICKS_PER_DAY, 1.0);
    let doubled = TRUE_WEIGHTS.map(|weight| weight * 2.0);
    let quartered = TRUE_WEIGHTS.map(|weight| weight / 4.0);
    let mut history = DriverQuotaHistory::default();
    // Deliberately out of order: the result is ordered, not the input.
    history.intervals.extend(
        Series::builder()
            .driver("claude")
            .limit_id("weekly:sonnet")
            .limit_label("Current week (Sonnet)")
            .model_group("Sonnet")
            .weights(doubled)
            .build()
            .intervals(&ticks),
    );
    history.intervals.extend(
        Series::builder()
            .driver("claude")
            .weights(quartered)
            .build()
            .intervals(&ticks),
    );
    history.intervals.extend(
        Series::builder()
            .driver("claude")
            .limit_id("weekly:all")
            .limit_label("Current week (all models)")
            .build()
            .intervals(&ticks),
    );

    let calibration = calibrate(&history);

    let pools: Vec<_> = calibration
        .series
        .iter()
        .map(|series| (series.limit_id.as_deref(), series.window))
        .collect();
    assert_eq!(
        pools,
        [
            (None, DriverQuotaWindow::Weekly),
            (Some("weekly:all"), DriverQuotaWindow::Weekly),
            (Some("weekly:sonnet"), DriverQuotaWindow::Weekly),
        ]
    );
    // Had the three been fitted as one weekly series, no weight would match.
    assert_weights(&calibration.series[0], quartered, 1.0e-6);
    assert_weights(&calibration.series[1], TRUE_WEIGHTS, 1.0e-6);
    assert_weights(&calibration.series[2], doubled, 1.0e-6);
    for series in &calibration.series {
        assert_eq!(series.intervals.total as usize, ticks.len(), "{series:#?}");
        assert_counts_add_up(series);
    }
    let all = &calibration.series[1];
    assert_eq!(all.limit_label.as_deref(), Some("Current week (all models)"));
    assert_eq!(all.model_group, None);
    let sonnet = &calibration.series[2];
    assert_eq!(sonnet.limit_label.as_deref(), Some("Current week (Sonnet)"));
    assert_eq!(sonnet.model_group.as_deref(), Some("Sonnet"));
    assert_eq!(calibration.series[0].limit_label, None);
}

#[test]
fn the_same_allowance_id_under_two_window_lengths_is_two_pools() {
    let mut history = DriverQuotaHistory::default();
    for (window, seed) in [
        (DriverQuotaWindow::Other { minutes: 300 }, 27),
        (DriverQuotaWindow::Weekly, 28),
    ] {
        history.intervals.extend(
            Series::builder()
                .driver("codex")
                .window(window)
                .limit_id("codex:primary")
                .build()
                .intervals(&workload(seed, 10 * TICKS_PER_DAY, 1.0)),
        );
    }

    let calibration = calibrate(&history);

    let pools: Vec<_> = calibration
        .series
        .iter()
        .map(|series| (series.limit_id.as_deref(), series.window))
        .collect();
    assert_eq!(
        pools,
        [
            (Some("codex:primary"), DriverQuotaWindow::Weekly),
            (Some("codex:primary"), DriverQuotaWindow::Other { minutes: 300 }),
        ]
    );
}

#[test]
fn an_allowance_only_some_models_draw_on_is_refused_when_the_mix_varies() {
    // The fit counts every model's tokens on the driver. When the share of
    // them that draws on a per-model allowance moves around, those tokens do
    // not explain the allowance and no weight is reported for it.
    let ticks = workload(29, 20 * TICKS_PER_DAY, 1.0);
    let varying = Series::builder()
        .driver("claude")
        .limit_id("weekly:sonnet")
        .model_group("Sonnet")
        .drawn_shares((290, &[0.0, 0.1, 0.5, 1.0]))
        .build();
    let series = only_series(&varying.history(&ticks));

    assert_withholds_weights(&series);
    let kinds = refusal_kinds(&series);
    assert!(
        kinds.contains(&QuotaRefusalKind::PoorFit) || kinds.contains(&QuotaRefusalKind::Contaminated),
        "{series:#?}"
    );
    assert_finite(&series);

    // With a steady mix the weights are that mix's average: here a quarter
    // of every token draws on the allowance.
    let steady = Series::builder()
        .driver("claude")
        .limit_id("weekly:sonnet")
        .model_group("Sonnet")
        .drawn_shares((291, &[0.25]))
        .build();
    let series = only_series(&steady.history(&ticks));
    assert_weights(&series, TRUE_WEIGHTS.map(|weight| weight / 4.0), 1.0e-6);
}

#[test]
fn model_mix_lists_the_models_behind_the_fitted_tokens() {
    let ticks = workload(19, 10 * TICKS_PER_DAY, 1.0);
    let series = only_series(&Series::exact("claude").history(&ticks));

    let models: Vec<_> = series.model_mix.iter().map(|model| model.model.as_str()).collect();
    assert_eq!(models, ["model-large", "model-small"]);
    let fitted: i64 = series.weights.iter().map(|weight| weight.tokens).sum();
    let mixed: i64 = series.model_mix.iter().map(|model| model.tokens).sum();
    assert_eq!(mixed, fitted);
    assert!(series.model_mix[0].tokens > series.model_mix[1].tokens);
}

fn sample(driver: &str, tick: i64, outcome: DriverQuotaOutcome) -> DriverQuotaEntry {
    DriverQuotaEntry {
        driver: driver.to_owned(),
        observed_at_epoch_s: START + tick * TICK_SECONDS,
        outcome,
    }
}

fn failed(kind: DriverQuotaFailureKind) -> DriverQuotaOutcome {
    DriverQuotaOutcome::Unavailable {
        kind,
        reason: "not shown by the calibration".to_owned(),
    }
}

#[test]
fn drivers_with_no_interval_are_listed_with_what_their_probes_show() {
    let reading = DriverQuotaOutcome::Reading(
        DriverQuotaReading::builder()
            .used_percent(12.0)
            .window(DriverQuotaWindow::Weekly)
            .source("test")
            .build(),
    );
    let history = DriverQuotaHistory {
        intervals: Series::exact("claude").intervals(&workload(20, 40, 1.0)),
        samples: vec![
            sample("codex", 0, failed(DriverQuotaFailureKind::Timeout)),
            sample("codex", 1, failed(DriverQuotaFailureKind::NotAuthenticated)),
            sample("grok", 0, failed(DriverQuotaFailureKind::ProbeFailed)),
            sample("grok", 1, reading),
            sample("another-driver", 0, failed(DriverQuotaFailureKind::NotInstalled)),
        ],
    };

    let calibration = calibrate(&history);

    let gaps: Vec<_> = calibration
        .drivers_without_readings
        .iter()
        .map(|gap| (gap.driver.as_str(), gap.detail.as_str()))
        .collect();
    assert_eq!(
        gaps,
        [
            ("agy", "no quota probe outcome is stored for this period"),
            ("agy-3p", "no quota probe outcome is stored for this period"),
            (
                "another-driver",
                "all 1 stored probes failed; the latest failure was not_installed"
            ),
            (
                "codex",
                "all 2 stored probes failed; the latest failure was not_authenticated"
            ),
            (
                "grok",
                "1 of 2 stored probes returned a reading; two readings of the same allowance are needed to form an interval"
            ),
        ]
    );
    // The provider's own failure text never travels into the calibration.
    assert!(gaps.iter().all(|(_, detail)| !detail.contains("not shown")));
}

#[test]
fn an_empty_history_fits_nothing_and_lists_every_probed_driver() {
    let calibration = calibrate(&DriverQuotaHistory::default());

    assert_eq!(calibration.series, Vec::new());
    let listed: Vec<_> = calibration
        .drivers_without_readings
        .iter()
        .map(|gap| gap.driver.as_str())
        .collect();
    assert_eq!(listed, ["agy", "agy-3p", "claude", "codex", "grok"]);
}

#[test]
fn a_driver_metered_in_credits_is_neither_fitted_nor_listed() {
    // Kiro's plan percentage is stored like any other reading, but its pool
    // is credits: fitting token weights to it would price credits in tokens.
    let plan = DriverQuotaWindow::Other { minutes: 0 };
    let mut history = Series::exact("claude").history(&workload(21, 10 * TICKS_PER_DAY, 1.0));
    history.intervals.extend(
        Series::builder()
            .driver("kiro")
            .window(plan)
            .build()
            .intervals(&workload(22, 10 * TICKS_PER_DAY, 1.0)),
    );
    history.samples.push(sample(
        "kiro",
        0,
        DriverQuotaOutcome::Reading(
            DriverQuotaReading::builder()
                .used_percent(0.2)
                .window(plan)
                .source("test")
                .build(),
        ),
    ));

    let calibration = calibrate(&history);

    let fitted: Vec<_> = calibration.series.iter().map(|series| series.driver.as_str()).collect();
    assert_eq!(fitted, ["claude"]);
    assert!(
        calibration
            .drivers_without_readings
            .iter()
            .all(|gap| gap.driver != "kiro")
    );
}

#[test]
fn fitted_coefficients_are_never_negative() {
    // Unconstrained least squares gives the second term -0.5 here.
    let observations = vec![
        Observation {
            y: 1.0,
            x: vec![1.0, 0.0],
            active: true,
        },
        Observation {
            y: -0.5,
            x: vec![0.0, 1.0],
            active: true,
        },
        Observation {
            y: 2.0,
            x: vec![2.0, 0.0],
            active: true,
        },
    ];

    let output = crate::fit::fit(&observations, 2, 0.0);

    assert!(
        (output.coefficients[0] - 1.0).abs() < 1.0e-12,
        "{:?}",
        output.coefficients
    );
    assert_eq!(output.coefficients[1], 0.0);
    assert!((output.residuals[1] + 0.5).abs() < 1.0e-12);
}

#[test]
fn only_movement_above_the_fit_is_downweighted() {
    // Twenty blocks on the line y = 2x, one far above it and one far below.
    let mut observations: Vec<Observation> = (1..=20)
        .map(|index| Observation {
            y: 2.0 * f64::from(index),
            x: vec![f64::from(index)],
            active: true,
        })
        .collect();
    observations.push(Observation {
        y: 2.0 * 7.0 + 30.0,
        x: vec![7.0],
        active: true,
    });
    observations.push(Observation {
        y: 2.0 * 9.0 - 3.0,
        x: vec![9.0],
        active: true,
    });

    let output = crate::fit::fit(&observations, 1, 0.1);

    assert!(output.weights[20] < 0.05, "{:?}", output.weights);
    assert_eq!(output.weights[21], 1.0);
    assert!(output.weights[..20].iter().all(|weight| *weight == 1.0));
    assert!((output.coefficients[0] - 2.0).abs() < 0.05, "{:?}", output.coefficients);
}
