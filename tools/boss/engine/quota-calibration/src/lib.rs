//! Estimates how much of each provider quota window the engine's tokens
//! consume, from the quota readings and per-run token counts it records.
//!
//! A series is one provider allowance on one driver: a driver, the
//! allowance's id and its window length. A provider can report several
//! allowances of the same length (a whole-plan weekly allowance beside
//! per-model ones), so the window alone does not identify a pool, and two
//! allowances are never fitted together. For one series the model is
//!
//! ```text
//! quota movement = sum over token classes (weight * tokens) + background rate * hours
//! ```
//!
//! with every coefficient non-negative. The background rate absorbs usage of
//! the same account outside the engine, so a stretch where the quota moved
//! with no engine tokens informs that rate and is never thrown away.
//!
//! The crate is pure: it takes the [`DriverQuotaHistory`] the engine already
//! builds and returns typed results. It never reads a clock, a database or a
//! setting, and it contains no provider figure: every weight it reports was
//! fitted from the history it was handed, and a series whose weights the
//! data does not pin down is returned as not calibrated with the reasons.
//! See `tools/boss/docs/designs/quota-weight-calibration.md` for the method
//! and the reasoning behind each threshold below.

mod fit;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};

use boss_protocol::{
    CostMeasurement, DRIVER_QUOTA_ORDER, DRIVER_SLUG_KIRO, DriverQuotaHistory, DriverQuotaHistoryInterval,
    DriverQuotaOutcome, DriverQuotaWindow, QUOTA_BACKGROUND_TERM, QuotaCalibrationRefusal, QuotaCalibrationStatus,
    QuotaClassWeight, QuotaClassWeightStatus, QuotaDriverGap, QuotaFitQuality, QuotaIntervalCounts, QuotaModelTokens,
    QuotaRefusalKind, QuotaSeriesCalibration, QuotaTokenClass, QuotaWeightCovariance, driver_reports_cache_writes,
};

use crate::fit::{FitOutput, Observation};

/// Fewest blocks with engine tokens a calibrated series may rest on.
pub const MIN_ACTIVE_BLOCKS: u32 = 12;
/// Fewest blocks with engine tokens per fitted term.
pub const MIN_BLOCKS_PER_TERM: u32 = 3;
/// Least quota movement across blocks with engine tokens, in percentage
/// points.
pub const MIN_MOVEMENT_POINTS: f64 = 3.0;
/// Least quota movement, in multiples of the provider's reporting step.
pub const MIN_MOVEMENT_STEPS: f64 = 30.0;
/// Most of the variation in block movement that rounding may account for.
pub const MAX_QUANTIZATION_SHARE: f64 = 0.10;
/// Least share of the variation in block movement the fit must explain.
pub const MIN_R_SQUARED: f64 = 0.80;
/// Largest share of blocks with engine tokens that may be down-weighted.
pub const MAX_DOWNWEIGHTED_SHARE: f64 = 1.0 / 3.0;
/// Largest share of the recorded movement one standard error of a class
/// weight may shift.
pub const MAX_UNCERTAINTY_SHARE: f64 = 0.10;
/// Largest share of intervals in which quota may fall with no reset.
pub const MAX_QUOTA_FELL_SHARE: f64 = 0.10;
/// Least share of a series' intervals with measured runs that must carry a
/// figure for a token class before the driver counts as recording it.
pub const MIN_REPORTED_SHARE: f64 = 0.5;
/// Block lengths tried, shortest first. An hour is the floor so that the
/// lag between a run spending tokens and the engine recording them stays
/// small against a block.
pub const BLOCK_SPANS_SECONDS: [i64; 7] = [3_600, 7_200, 14_400, 28_800, 43_200, 86_400, 172_800];

const TOKENS_PER_UNIT: f64 = 1.0e6;
const SECONDS_PER_HOUR: f64 = 3_600.0;
/// Readings closer than this are treated as equal.
const MOVEMENT_TOLERANCE: f64 = 1.0e-9;
/// Two movements whose remainder is below this share a reporting step.
const STEP_TOLERANCE: f64 = 1.0e-6;
/// A reporting step below this many percentage points is treated as none.
const CONTINUOUS_BELOW_POINTS: f64 = 1.0e-3;

/// The result of fitting every series in a history.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Calibration {
    /// One entry per `(driver, allowance, window)` with at least one
    /// interval, ordered by driver, then window, then allowance id. Each is
    /// its own quota pool.
    pub series: Vec<QuotaSeriesCalibration>,
    /// Probed drivers with no interval to fit.
    pub drivers_without_readings: Vec<QuotaDriverGap>,
}

/// Fit every `(driver, allowance, window)` series in `history` independently.
///
/// The history already pairs readings per allowance, so an interval belongs
/// to exactly one series. Intervals with no allowance id come from readings
/// stored before each allowance was kept separately; they form a series of
/// their own and are never merged into a named allowance, because nothing
/// records which allowance that older figure was.
pub fn calibrate(history: &DriverQuotaHistory) -> Calibration {
    let mut by_series: BTreeMap<SeriesKey, Vec<&DriverQuotaHistoryInterval>> = BTreeMap::new();
    for interval in history
        .intervals
        .iter()
        .filter(|interval| metered_in_tokens(&interval.driver))
    {
        by_series
            .entry((
                interval.driver.clone(),
                WindowKey::of(interval.window),
                interval.limit_id.clone(),
            ))
            .or_default()
            .push(interval);
    }
    let series: Vec<QuotaSeriesCalibration> = by_series
        .into_iter()
        .map(|((driver, _, _), mut intervals)| {
            intervals.sort_by_key(|interval| (interval.start_epoch_s, interval.end_epoch_s));
            calibrate_series(&driver, &intervals)
        })
        .collect();
    let drivers_without_readings = driver_gaps(history, &series);
    Calibration {
        series,
        drivers_without_readings,
    }
}

/// Kiro meters credits against a plan allowance, so its share is credits
/// over allowance. No token weight is fitted for it, and it is reported
/// with its credit pool and not among the series or the gaps here.
fn metered_in_tokens(driver: &str) -> bool {
    driver != DRIVER_SLUG_KIRO
}

/// Driver, window, then the provider's allowance id (`None` for readings
/// stored before each allowance was kept separately, which sorts first).
type SeriesKey = (String, WindowKey, Option<String>);

/// Orders the weekly window first, then other windows by length.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct WindowKey(u8, u32);

impl WindowKey {
    fn of(window: DriverQuotaWindow) -> Self {
        match window {
            DriverQuotaWindow::Weekly => Self(0, 0),
            DriverQuotaWindow::Other { minutes } => Self(1, minutes),
        }
    }
}

/// What one interval is used for. Checked in this order, so each interval
/// has exactly one use and the counts add up to the total.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IntervalUse {
    CrossedReset,
    TokensUnknown,
    TokensIncomplete,
    QuotaFell,
    Active,
    ExternalOnly,
    Idle,
}

impl IntervalUse {
    fn of(interval: &DriverQuotaHistoryInterval, reported: &ReportedClasses) -> Self {
        if interval.crossed_reset {
            return Self::CrossedReset;
        }
        if interval.tokens_unknown {
            return Self::TokensUnknown;
        }
        let tokens = &interval.tokens;
        // The history marks an interval partial whenever any class is
        // missing. That is too strict here: a class the driver never records
        // is missing from every interval and says nothing about this one.
        let lacks_recorded_class = tokens.runs_measured > 0
            && class_figures(tokens)
                .iter()
                .zip(reported)
                .any(|(figure, reported)| *reported && figure.is_none());
        if tokens.runs_unmeasured > 0 || tokens.runs_excluded_credit_billed > 0 || lacks_recorded_class {
            return Self::TokensIncomplete;
        }
        let moved = interval.end_used_percent - interval.start_used_percent;
        // A reading that is not a number is not consumption either.
        if moved.is_nan() || moved < -MOVEMENT_TOLERANCE {
            return Self::QuotaFell;
        }
        if class_tokens(tokens, reported).iter().sum::<i64>() > 0 {
            Self::Active
        } else if moved > MOVEMENT_TOLERANCE {
            Self::ExternalOnly
        } else {
            Self::Idle
        }
    }

    fn fitted(self) -> bool {
        matches!(self, Self::Active | Self::ExternalOnly | Self::Idle)
    }
}

/// Whether the driver's runs record each class, in [`QuotaTokenClass::ALL`]
/// order.
type ReportedClasses = [bool; 4];

/// The recorded figure for each class, in [`QuotaTokenClass::ALL`] order.
/// `None` when no run was measured or a measured run lacks the class.
fn class_figures(tokens: &CostMeasurement) -> [Option<i64>; 4] {
    [
        tokens.input_tokens,
        tokens.output_tokens,
        tokens.cache_creation_tokens,
        tokens.cache_read_tokens,
    ]
}

/// Which classes this driver's runs record: those with a figure in at least
/// [`MIN_REPORTED_SHARE`] of the intervals with measured runs. Some drivers
/// never record cache writes, and treating that as a gap in every interval
/// would leave nothing to fit. A share, not "ever recorded", so that a few
/// stray figures do not turn every other interval into a gap.
///
/// Cache writes of a driver that does not reliably provide them
/// ([`driver_reports_cache_writes`]) count only when no measured interval
/// lacks them: the intervals without the figure are complete as far as the
/// driver goes, and a weight fitted from the rest would rest on a partial
/// count.
fn reported_classes(driver: &str, intervals: &[&DriverQuotaHistoryInterval]) -> ReportedClasses {
    let mut measured = 0_u32;
    let mut present = [0_u32; 4];
    for interval in intervals.iter().filter(|interval| interval.tokens.runs_measured > 0) {
        measured += 1;
        for (count, figure) in present.iter_mut().zip(class_figures(&interval.tokens)) {
            *count += u32::from(figure.is_some());
        }
    }
    std::array::from_fn(|index| {
        let unreliable =
            QuotaTokenClass::ALL[index] == QuotaTokenClass::CacheCreation && !driver_reports_cache_writes(driver);
        let least_share = if unreliable { 1.0 } else { MIN_REPORTED_SHARE };
        measured == 0 || f64::from(present[index]) >= least_share * f64::from(measured)
    })
}

/// Token totals the fit uses, in [`QuotaTokenClass::ALL`] order. A class the
/// driver does not record contributes nothing. A recorded class is absent
/// only when no run was measured, which the caller has already ruled out
/// for any interval with runs.
fn class_tokens(tokens: &CostMeasurement, reported: &ReportedClasses) -> [i64; 4] {
    let mut totals = [0; 4];
    for ((total, figure), reported) in totals.iter_mut().zip(class_figures(tokens)).zip(reported) {
        if *reported {
            *total = figure.unwrap_or(0).max(0);
        }
    }
    totals
}

fn hours(interval: &DriverQuotaHistoryInterval) -> f64 {
    (interval.end_epoch_s - interval.start_epoch_s).max(0) as f64 / SECONDS_PER_HOUR
}

/// Consecutive fitted intervals merged into one observation.
#[derive(Debug, Clone)]
struct Block {
    start_epoch_s: i64,
    end_epoch_s: i64,
    moved: f64,
    tokens: [i64; 4],
    hours: f64,
}

impl Block {
    fn active(&self) -> bool {
        self.tokens.iter().sum::<i64>() > 0
    }
}

fn calibrate_series(driver: &str, intervals: &[&DriverQuotaHistoryInterval]) -> QuotaSeriesCalibration {
    let window = intervals[0].window;
    // One allowance id per series. Its label and model group are the
    // provider's wording, which can change, so the latest interval's is kept.
    let allowance = intervals[intervals.len() - 1];
    let reported = reported_classes(driver, intervals);
    let uses: Vec<IntervalUse> = intervals
        .iter()
        .map(|interval| IntervalUse::of(interval, &reported))
        .collect();
    let counts = count_intervals(intervals, &uses);
    let mut reasons = Vec::new();

    if f64::from(counts.quota_fell) > MAX_QUOTA_FELL_SHARE * f64::from(counts.total) {
        reasons.push(refusal(
            QuotaRefusalKind::NotCumulative,
            format!(
                "quota fell with no reset reported in {} of {} intervals (limit {:.0}%), so its movement cannot be read as consumption",
                counts.quota_fell,
                counts.total,
                MAX_QUOTA_FELL_SHARE * 100.0
            ),
        ));
    }

    let chains = chains(intervals, &uses);
    let unfitted = |reasons: Vec<QuotaCalibrationRefusal>| {
        QuotaSeriesCalibration::builder()
            .driver(driver)
            .window(window)
            .maybe_limit_id(allowance.limit_id.clone())
            .maybe_limit_label(allowance.limit_label.clone())
            .maybe_model_group(allowance.model_group.clone())
            .covers_all_models(allowance.covers_all_models)
            .status(QuotaCalibrationStatus::NotCalibrated)
            .reasons(reasons)
            .weights(
                QuotaTokenClass::ALL
                    .into_iter()
                    .zip(reported)
                    .map(|(class, reported)| {
                        QuotaClassWeight::builder()
                            .class(class)
                            .status(if reported {
                                QuotaClassWeightStatus::NoTokens
                            } else {
                                QuotaClassWeightStatus::NotReported
                            })
                            .tokens(0)
                            .build()
                    })
                    .collect(),
            )
            .intervals(counts.clone())
            .build()
    };
    if chains.is_empty() {
        reasons.push(refusal(
            QuotaRefusalKind::NoUsableIntervals,
            format!(
                "none of the {} intervals can be fitted: {} crossed a reset, {} predate token capture, {} had a run with incomplete token counts, {} showed quota falling",
                counts.total, counts.crossed_reset, counts.tokens_unknown, counts.tokens_incomplete, counts.quota_fell
            ),
        ));
        return unfitted(reasons);
    }
    if counts.active == 0 {
        reasons.push(refusal(
            QuotaRefusalKind::NoBossTokens,
            format!(
                "the engine recorded no tokens in the {} intervals that can be fitted",
                counts.idle + counts.external_only
            ),
        ));
        return unfitted(reasons);
    }

    let resolution = resolution(intervals, &uses);
    let (span, blocks, quantization_share) = choose_blocks(&chains, &reported, resolution);
    let fitted_classes: Vec<usize> = (0..QuotaTokenClass::ALL.len())
        .filter(|class| blocks.iter().any(|block| block.tokens[*class] > 0))
        .collect();
    let terms = fitted_classes.len() + 1;
    let observations: Vec<Observation> = blocks
        .iter()
        .map(|block| Observation {
            y: block.moved,
            x: fitted_classes
                .iter()
                .map(|class| block.tokens[*class] as f64 / TOKENS_PER_UNIT)
                .chain(std::iter::once(block.hours))
                .collect(),
            active: block.active(),
        })
        .collect();
    let noise_floor = resolution / 6.0_f64.sqrt();
    let output = fit::fit(&observations, terms, noise_floor);
    let summary = Summary::of(&blocks, &fitted_classes, &output);

    let active_blocks = summary.active_blocks;
    let needed_blocks = MIN_ACTIVE_BLOCKS.max(MIN_BLOCKS_PER_TERM * terms as u32);
    if active_blocks < needed_blocks {
        reasons.push(refusal(
            QuotaRefusalKind::TooFewSamples,
            format!(
                "{active_blocks} blocks of {} with engine tokens; {needed_blocks} needed to fit {terms} terms",
                span_label(span)
            ),
        ));
    }
    let needed_movement = MIN_MOVEMENT_POINTS.max(MIN_MOVEMENT_STEPS * resolution);
    if summary.movement < needed_movement {
        reasons.push(refusal(
            QuotaRefusalKind::TooLittleMovement,
            format!(
                "quota moved {:.2} points across blocks with engine tokens; {:.2} needed",
                summary.movement, needed_movement
            ),
        ));
    }
    if quantization_share > MAX_QUANTIZATION_SHARE {
        reasons.push(refusal(
            QuotaRefusalKind::ReadingsTooCoarse,
            format!(
                "readings move in steps of {resolution} points; in blocks of {} rounding is {:.0}% of the variation in block movement (limit {:.0}%)",
                span_label(span),
                quantization_share * 100.0,
                MAX_QUANTIZATION_SHARE * 100.0
            ),
        ));
    }
    if summary.r_squared < MIN_R_SQUARED {
        reasons.push(refusal(
            QuotaRefusalKind::PoorFit,
            format!(
                "the fit explains {:.0}% of the variation in block movement; {:.0}% needed",
                summary.r_squared * 100.0,
                MIN_R_SQUARED * 100.0
            ),
        ));
    }
    if f64::from(summary.downweighted_blocks) > MAX_DOWNWEIGHTED_SHARE * f64::from(active_blocks) {
        reasons.push(refusal(
            QuotaRefusalKind::Contaminated,
            format!(
                "{} of {active_blocks} blocks with engine tokens moved more than those tokens and the background rate explain (limit one third)",
                summary.downweighted_blocks
            ),
        ));
    }

    let term_names: Vec<String> = fitted_classes
        .iter()
        .map(|class| QuotaTokenClass::ALL[*class].as_str().to_owned())
        .chain(std::iter::once(QUOTA_BACKGROUND_TERM.to_owned()))
        .collect();
    let mut weights = class_weights(&fitted_classes, &term_names, &output, &summary);
    for ((weight, reported), figures) in weights.iter_mut().zip(reported).zip(recorded_figures(intervals, &uses)) {
        if !reported {
            weight.status = QuotaClassWeightStatus::NotReported;
            weight.tokens = figures;
        }
    }
    let unseparated: Vec<String> = weights
        .iter()
        .filter(|weight| weight.status == QuotaClassWeightStatus::NotIdentified)
        .map(|weight| match &weight.trades_off_with {
            Some(other) => format!("{} (trades off with {other})", weight.class.as_str()),
            None => weight.class.as_str().to_owned(),
        })
        .collect();
    if !unseparated.is_empty() {
        let detail = if output.uncertainty.is_some() {
            format!(
                "the recorded token mix does not pin down a separate weight for {}",
                unseparated.join(", ")
            )
        } else {
            format!(
                "{active_blocks} blocks with engine tokens are too few to tell how well any of the {terms} terms is pinned down"
            )
        };
        reasons.push(refusal(QuotaRefusalKind::ClassesNotSeparable, detail));
    }

    let calibrated = reasons.is_empty();
    let background_term = terms - 1;
    let covariance = output.uncertainty.as_ref().filter(|_| calibrated);
    if !calibrated {
        for weight in &mut weights {
            weight.points_per_million_tokens = None;
            weight.standard_error = None;
        }
    }
    QuotaSeriesCalibration::builder()
        .driver(driver)
        .window(window)
        .maybe_limit_id(allowance.limit_id.clone())
        .maybe_limit_label(allowance.limit_label.clone())
        .maybe_model_group(allowance.model_group.clone())
        .covers_all_models(allowance.covers_all_models)
        .status(if calibrated {
            QuotaCalibrationStatus::Calibrated
        } else {
            QuotaCalibrationStatus::NotCalibrated
        })
        .reasons(reasons)
        .weights(weights)
        .maybe_background_points_per_hour(calibrated.then(|| output.coefficients[background_term]))
        .maybe_background_standard_error(
            covariance.map(|uncertainty| uncertainty.covariance[background_term * terms + background_term].sqrt()),
        )
        .maybe_covariance(covariance.map(|uncertainty| QuotaWeightCovariance {
            terms: term_names.clone(),
            values: uncertainty.covariance.clone(),
        }))
        .fit(
            QuotaFitQuality::builder()
                .blocks(blocks.len() as u32)
                .active_blocks(active_blocks)
                .parameters(terms as u32)
                .block_span_seconds(span)
                .resolution_points(resolution)
                .movement_points(summary.movement)
                .first_epoch_s(blocks.iter().map(|block| block.start_epoch_s).min().unwrap_or(0))
                .last_epoch_s(blocks.iter().map(|block| block.end_epoch_s).max().unwrap_or(0))
                .r_squared(summary.r_squared)
                .residual_rms_points(summary.residual_rms)
                .max_abs_residual_points(summary.max_abs_residual)
                .downweighted_blocks(summary.downweighted_blocks)
                .downweighted_points(summary.downweighted_points)
                .downweighted_idle_blocks(summary.downweighted_idle_blocks)
                .downweighted_idle_points(summary.downweighted_idle_points)
                .quantization_share(quantization_share)
                .token_points(summary.token_points)
                .maybe_token_points_standard_error(summary.token_points_standard_error)
                .background_points(summary.background_points)
                .build(),
        )
        .intervals(counts)
        .model_mix(model_mix(intervals, &uses))
        .build()
}

fn refusal(kind: QuotaRefusalKind, detail: String) -> QuotaCalibrationRefusal {
    QuotaCalibrationRefusal { kind, detail }
}

fn span_label(span_seconds: i64) -> String {
    format!("{} h", span_seconds / 3_600)
}

fn count_intervals(intervals: &[&DriverQuotaHistoryInterval], uses: &[IntervalUse]) -> QuotaIntervalCounts {
    let mut counts = QuotaIntervalCounts::builder().total(intervals.len() as u32).build();
    for (interval, interval_use) in intervals.iter().zip(uses) {
        match interval_use {
            IntervalUse::CrossedReset => counts.crossed_reset += 1,
            IntervalUse::TokensUnknown => counts.tokens_unknown += 1,
            IntervalUse::TokensIncomplete => counts.tokens_incomplete += 1,
            IntervalUse::QuotaFell => counts.quota_fell += 1,
            IntervalUse::Active => {
                counts.active += 1;
                counts.active_hours += hours(interval);
            }
            IntervalUse::ExternalOnly => {
                counts.external_only += 1;
                counts.external_only_points += interval.end_used_percent - interval.start_used_percent;
                counts.idle_hours += hours(interval);
            }
            IntervalUse::Idle => {
                counts.idle += 1;
                counts.idle_hours += hours(interval);
            }
        }
    }
    counts
}

/// Maximal runs of fitted intervals that follow one another without a gap.
/// An interval that is not fitted ends the run before it, so no block ever
/// spans a reset or a stretch whose token counts are unknown.
fn chains<'a>(
    intervals: &[&'a DriverQuotaHistoryInterval],
    uses: &[IntervalUse],
) -> Vec<Vec<&'a DriverQuotaHistoryInterval>> {
    let mut chains: Vec<Vec<&DriverQuotaHistoryInterval>> = Vec::new();
    let mut open = false;
    for (interval, interval_use) in intervals.iter().zip(uses) {
        if !interval_use.fitted() {
            open = false;
            continue;
        }
        let continues = open
            && chains
                .last()
                .and_then(|chain| chain.last())
                .is_some_and(|previous| previous.end_epoch_s == interval.start_epoch_s);
        if continues {
            chains.last_mut().expect("open chain").push(interval);
        } else {
            chains.push(vec![interval]);
        }
        open = true;
    }
    chains
}

/// The provider's reporting step, estimated as the largest step that divides
/// every movement between consecutive readings. Each movement is a whole
/// number of reporting steps, so this is never smaller than the true step.
/// `0` when the readings are finer than [`CONTINUOUS_BELOW_POINTS`].
fn resolution(intervals: &[&DriverQuotaHistoryInterval], uses: &[IntervalUse]) -> f64 {
    let mut step = 0.0;
    for (interval, _) in intervals
        .iter()
        .zip(uses)
        .filter(|(_, interval_use)| **interval_use != IntervalUse::CrossedReset)
    {
        let moved = (interval.end_used_percent - interval.start_used_percent).abs();
        if !moved.is_finite() || moved <= STEP_TOLERANCE {
            continue;
        }
        step = common_step(step, moved);
        if step < CONTINUOUS_BELOW_POINTS {
            return 0.0;
        }
    }
    step
}

/// Greatest common divisor of two non-negative reals, to within
/// [`STEP_TOLERANCE`]. Euclid's algorithm on the nearest-multiple remainder,
/// which stays exact enough when the inputs are decimal fractions.
fn common_step(a: f64, b: f64) -> f64 {
    let (mut large, mut small) = if a >= b { (a, b) } else { (b, a) };
    while small > STEP_TOLERANCE {
        let remainder = (large - small * (large / small).round()).abs();
        large = small;
        small = remainder;
    }
    large
}

/// Merge each chain into blocks of `span_seconds`, by the fixed clock bucket
/// each interval starts in. Buckets are chosen from time alone, never from
/// how the quota moved, so the choice cannot bias the fit.
fn blocks(chains: &[Vec<&DriverQuotaHistoryInterval>], reported: &ReportedClasses, span_seconds: i64) -> Vec<Block> {
    let mut blocks = Vec::new();
    for chain in chains {
        let mut bucket = None;
        for interval in chain {
            let interval_bucket = interval.start_epoch_s.div_euclid(span_seconds);
            if bucket != Some(interval_bucket) {
                bucket = Some(interval_bucket);
                blocks.push(Block {
                    start_epoch_s: interval.start_epoch_s,
                    end_epoch_s: interval.start_epoch_s,
                    moved: 0.0,
                    tokens: [0; 4],
                    hours: 0.0,
                });
            }
            let block = blocks.last_mut().expect("block pushed above");
            block.end_epoch_s = interval.end_epoch_s;
            block.moved += interval.end_used_percent - interval.start_used_percent;
            block.hours += hours(interval);
            for (total, class) in block.tokens.iter_mut().zip(class_tokens(&interval.tokens, reported)) {
                *total += class;
            }
        }
    }
    blocks
}

/// Rounding noise as a share of the variation in movement between blocks
/// with engine tokens. Each block's movement is the difference of two
/// rounded readings, so its rounding variance is `resolution^2 / 6`.
fn quantization_share(blocks: &[Block], resolution: f64) -> f64 {
    if resolution <= 0.0 {
        return 0.0;
    }
    let moved: Vec<f64> = blocks
        .iter()
        .filter(|block| block.active())
        .map(|block| block.moved)
        .collect();
    if moved.len() < 2 {
        return 1.0;
    }
    let mean = moved.iter().sum::<f64>() / moved.len() as f64;
    let variance = moved.iter().map(|value| (value - mean).powi(2)).sum::<f64>() / (moved.len() - 1) as f64;
    if variance <= 0.0 {
        return 1.0;
    }
    (resolution * resolution / 6.0 / variance).min(1.0)
}

/// The shortest block length at which rounding is small against block
/// movement; failing that, the length where it is smallest, so the refusal
/// can still report a fit.
fn choose_blocks(
    chains: &[Vec<&DriverQuotaHistoryInterval>],
    reported: &ReportedClasses,
    resolution: f64,
) -> (i64, Vec<Block>, f64) {
    let mut best: Option<(i64, Vec<Block>, f64)> = None;
    for span in BLOCK_SPANS_SECONDS {
        let candidate = blocks(chains, reported, span);
        let share = quantization_share(&candidate, resolution);
        if share <= MAX_QUANTIZATION_SHARE {
            return (span, candidate, share);
        }
        if best.as_ref().is_none_or(|(_, _, best_share)| share < *best_share) {
            best = Some((span, candidate, share));
        }
    }
    best.expect("at least one block span is configured")
}

/// Figures derived from a fit, all over the blocks with engine tokens.
#[derive(bon::Builder)]
struct Summary {
    active_blocks: u32,
    movement: f64,
    r_squared: f64,
    residual_rms: f64,
    max_abs_residual: f64,
    downweighted_blocks: u32,
    downweighted_points: f64,
    /// Down-weighted blocks with no engine tokens, and their unexplained
    /// points.
    downweighted_idle_blocks: u32,
    downweighted_idle_points: f64,
    /// Tokens per fitted class, in millions.
    class_units: Vec<f64>,
    token_points: f64,
    token_points_standard_error: Option<f64>,
    background_points: f64,
}

impl Summary {
    fn of(blocks: &[Block], fitted_classes: &[usize], output: &FitOutput) -> Self {
        let terms = fitted_classes.len() + 1;
        let mut active_blocks = 0;
        let mut movement = 0.0;
        let mut full_weight_blocks = 0_u32;
        let mut full_weight_movement = 0.0;
        let mut full_weight_square_error = 0.0;
        let mut max_abs_residual = 0.0_f64;
        let mut downweighted_blocks = 0;
        let mut downweighted_points = 0.0;
        let mut downweighted_idle_blocks = 0;
        let mut downweighted_idle_points = 0.0;
        let mut active_hours = 0.0;
        let mut class_units = vec![0.0; fitted_classes.len()];
        let active = || {
            blocks
                .iter()
                .zip(&output.residuals)
                .zip(&output.weights)
                .filter(|((block, _), _)| block.active())
                .map(|((block, residual), weight)| (block, *residual, *weight))
        };
        for ((block, residual), weight) in blocks.iter().zip(&output.residuals).zip(&output.weights) {
            if !block.active() && *weight < 1.0 {
                downweighted_idle_blocks += 1;
                downweighted_idle_points += residual;
            }
        }
        for (block, residual, weight) in active() {
            active_blocks += 1;
            movement += block.moved;
            max_abs_residual = max_abs_residual.max(residual.abs());
            active_hours += block.hours;
            if weight < 1.0 {
                downweighted_blocks += 1;
                downweighted_points += residual;
            } else {
                full_weight_blocks += 1;
                full_weight_movement += block.moved;
                full_weight_square_error += residual * residual;
            }
            for (units, class) in class_units.iter_mut().zip(fitted_classes) {
                *units += block.tokens[*class] as f64 / TOKENS_PER_UNIT;
            }
        }
        // Fit quality is judged on the blocks kept at full weight. The ones
        // set aside are reported beside it and capped by their own check.
        let mean = full_weight_movement / f64::from(full_weight_blocks.max(1));
        let variation: f64 = active()
            .filter(|(_, _, weight)| *weight >= 1.0)
            .map(|(block, _, _)| (block.moved - mean).powi(2))
            .sum();
        let r_squared = if variation > 0.0 {
            1.0 - full_weight_square_error / variation
        } else {
            0.0
        };
        let token_points: f64 = class_units
            .iter()
            .zip(&output.coefficients)
            .map(|(units, coefficient)| units * coefficient)
            .sum();
        let token_points_standard_error = output.uncertainty.as_ref().map(|uncertainty| {
            let mut variance = 0.0;
            for (a, units_a) in class_units.iter().enumerate() {
                for (b, units_b) in class_units.iter().enumerate() {
                    variance += units_a * units_b * uncertainty.covariance[a * terms + b];
                }
            }
            variance.max(0.0).sqrt()
        });
        let residual_rms = if full_weight_blocks > 0 {
            (full_weight_square_error / f64::from(full_weight_blocks)).sqrt()
        } else {
            0.0
        };
        Self::builder()
            .active_blocks(active_blocks)
            .movement(movement)
            .r_squared(r_squared)
            .residual_rms(residual_rms)
            .max_abs_residual(max_abs_residual)
            .downweighted_blocks(downweighted_blocks)
            .downweighted_points(downweighted_points)
            .downweighted_idle_blocks(downweighted_idle_blocks)
            .downweighted_idle_points(downweighted_idle_points)
            .class_units(class_units)
            .token_points(token_points)
            .maybe_token_points_standard_error(token_points_standard_error)
            .background_points(output.coefficients[terms - 1] * active_hours)
            .build()
    }
}

/// One entry per token class. A class is identified when one standard error
/// of its weight would shift the quota attributed to it by no more than
/// [`MAX_UNCERTAINTY_SHARE`] of the recorded movement. That is a test of how
/// well the weight is pinned down, not of how large it is: a class that
/// demonstrably costs almost nothing is identified.
fn class_weights(
    fitted_classes: &[usize],
    term_names: &[String],
    output: &FitOutput,
    summary: &Summary,
) -> Vec<QuotaClassWeight> {
    let terms = term_names.len();
    QuotaTokenClass::ALL
        .into_iter()
        .enumerate()
        .map(|(index, class)| {
            let Some(term) = fitted_classes.iter().position(|fitted| *fitted == index) else {
                return QuotaClassWeight::builder()
                    .class(class)
                    .status(QuotaClassWeightStatus::NoTokens)
                    .tokens(0)
                    .build();
            };
            let tokens = (summary.class_units[term] * TOKENS_PER_UNIT).round() as i64;
            let Some(uncertainty) = &output.uncertainty else {
                return QuotaClassWeight::builder()
                    .class(class)
                    .status(QuotaClassWeightStatus::NotIdentified)
                    .tokens(tokens)
                    .build();
            };
            let variance = |a: usize, b: usize| uncertainty.covariance[a * terms + b];
            let standard_error = variance(term, term).max(0.0).sqrt();
            let share = (!uncertainty.singular[term] && summary.movement > 0.0)
                .then(|| standard_error * summary.class_units[term] / summary.movement)
                .filter(|share| share.is_finite());
            let identified = share.is_some_and(|share| share <= MAX_UNCERTAINTY_SHARE);
            let trades_off_with = (!identified)
                .then(|| {
                    (0..terms)
                        .filter(|other| *other != term)
                        .map(|other| {
                            let scale = (variance(term, term) * variance(other, other)).sqrt();
                            let correlation = if scale > 0.0 {
                                (variance(term, other) / scale).abs()
                            } else {
                                0.0
                            };
                            (other, correlation)
                        })
                        .max_by(|a, b| a.1.total_cmp(&b.1))
                        .map(|(other, _)| term_names[other].clone())
                })
                .flatten();
            QuotaClassWeight::builder()
                .class(class)
                .status(if identified {
                    QuotaClassWeightStatus::Identified
                } else {
                    QuotaClassWeightStatus::NotIdentified
                })
                .tokens(tokens)
                .points_per_million_tokens(output.coefficients[term])
                .standard_error(standard_error)
                .maybe_uncertainty_share(share)
                .maybe_trades_off_with(trades_off_with)
                .build()
        })
        .collect()
}

/// Every figure recorded per class across the fitted intervals, whether or
/// not the fit used it. Reported for the classes the driver does not record
/// so the few figures the fit ignored stay visible.
fn recorded_figures(intervals: &[&DriverQuotaHistoryInterval], uses: &[IntervalUse]) -> [i64; 4] {
    let mut totals = [0_i64; 4];
    for (interval, _) in intervals.iter().zip(uses).filter(|(_, u)| u.fitted()) {
        for (total, figure) in totals.iter_mut().zip(class_figures(&interval.tokens)) {
            *total += figure.unwrap_or(0).max(0);
        }
    }
    totals
}

/// Tokens by model across the intervals with engine tokens, largest first.
fn model_mix(intervals: &[&DriverQuotaHistoryInterval], uses: &[IntervalUse]) -> Vec<QuotaModelTokens> {
    let mut by_model: BTreeMap<&str, i64> = BTreeMap::new();
    for (interval, _) in intervals.iter().zip(uses).filter(|(_, u)| **u == IntervalUse::Active) {
        for bucket in &interval.by_model {
            *by_model.entry(bucket.label.as_str()).or_default() += bucket.measurement.total_tokens;
        }
    }
    let mut mix: Vec<QuotaModelTokens> = by_model
        .into_iter()
        .filter(|(_, tokens)| *tokens > 0)
        .map(|(model, tokens)| QuotaModelTokens {
            model: model.to_owned(),
            tokens,
        })
        .collect();
    mix.sort_by(|a, b| b.tokens.cmp(&a.tokens).then_with(|| a.model.cmp(&b.model)));
    mix
}

/// Every probed driver that has no series, with what its stored probe
/// outcomes show.
fn driver_gaps(history: &DriverQuotaHistory, series: &[QuotaSeriesCalibration]) -> Vec<QuotaDriverGap> {
    let fitted: BTreeSet<&str> = series.iter().map(|series| series.driver.as_str()).collect();
    let drivers: BTreeSet<&str> = DRIVER_QUOTA_ORDER
        .into_iter()
        .chain(history.samples.iter().map(|sample| sample.driver.as_str()))
        .collect();
    drivers
        .into_iter()
        .filter(|driver| metered_in_tokens(driver) && !fitted.contains(driver))
        .map(|driver| {
            let samples: Vec<_> = history.samples.iter().filter(|sample| sample.driver == driver).collect();
            let readings = samples
                .iter()
                .filter(|sample| matches!(sample.outcome, DriverQuotaOutcome::Reading(_)))
                .count();
            let last_failure = samples.iter().rev().find_map(|sample| match &sample.outcome {
                DriverQuotaOutcome::Unavailable { kind, .. } => Some(kind.as_str()),
                DriverQuotaOutcome::Reading(_) => None,
            });
            let detail = match (samples.len(), readings, last_failure) {
                (0, _, _) => "no quota probe outcome is stored for this period".to_owned(),
                (stored, 0, Some(kind)) => {
                    format!("all {stored} stored probes failed; the latest failure was {kind}")
                }
                (stored, readings, _) => format!(
                    "{readings} of {stored} stored probes returned a reading; two readings of the same allowance are needed to form an interval"
                ),
            };
            QuotaDriverGap {
                driver: driver.to_owned(),
                detail,
            }
        })
        .collect()
}
