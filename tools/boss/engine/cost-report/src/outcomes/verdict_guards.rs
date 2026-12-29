//! The rules between an experiment's token samples and its headline: which gaps
//! are tolerated and reported, and which stop a verdict. A guard that stops one
//! reads "Cannot tell", never "No clear difference", which is reserved for an
//! interval that includes zero.

use boss_protocol::{driver_counts_cache_writes_as_input, driver_reports_cache_writes};

use super::CostRunRecord;
use super::cost::MAX_UNPRICED_SHARE_FOR_COST_DELTA;

/// Largest share of an arm's units that may be left out for missing data, and
/// largest difference between the arms in the share of runs whose cache writes
/// are recorded nowhere. Both are tolerated up to and including this value: the
/// same 5% the estimated-cost delta tolerates.
pub(super) const MAX_UNCOUNTED_SHARE: f64 = MAX_UNPRICED_SHARE_FOR_COST_DELTA;

/// How the runs counted in one arm recorded their cache writes.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct CacheWriteReporting {
    /// Reported as their own token class.
    pub separate: u64,
    /// Not reported, but billed and counted as ordinary input.
    pub in_input: u64,
    /// Not recorded anywhere.
    pub unrecorded: u64,
}

impl CacheWriteReporting {
    /// Count one measured run. A run that should have reported its writes and
    /// did not is partly measured, and is left out before it gets here.
    ///
    /// Returns the tokens to take out of the run's total when the arms compare
    /// without cache writes.
    pub(super) fn count(&mut self, run: &CostRunRecord, without_cache_writes: bool) -> i64 {
        let driver = crate::record_driver_slug(run);
        // Historical Codex (and other in-input drivers) may store a placeholder
        // 0; that is not a separately reported class. A positive count is.
        let separately_reported = match run.cache_creation_tokens {
            Some(n) if n > 0 => true,
            Some(0) if driver.is_some_and(driver_counts_cache_writes_as_input) => false,
            Some(_) => true,
            None => false,
        };
        if separately_reported {
            self.separate += 1;
        } else if driver.is_some_and(driver_counts_cache_writes_as_input) {
            self.in_input += 1;
        } else if driver.is_some_and(|driver| !driver_reports_cache_writes(driver)) {
            self.unrecorded += 1;
        }
        if without_cache_writes {
            run.cache_creation_tokens.unwrap_or(0)
        } else {
            0
        }
    }

    pub(super) fn unrecorded_share(&self) -> f64 {
        share(self.unrecorded, self.separate + self.in_input + self.unrecorded)
    }
}

/// How the two arms' token totals can be compared like for like.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CacheWriteComparison {
    /// Compare every recorded class.
    AllTokens,
    /// Take cache writes out of both arms and compare the other classes.
    WithoutCacheWrites,
    /// One arm lacks writes that the other's input already includes.
    NoFairComparison,
}

/// Input, output and cached reads are recorded by every token-billed driver, so
/// only cache writes can differ between the arms. Writes counted inside input
/// are present in the total, so they compare with writes reported separately.
/// Writes recorded nowhere do not: if one arm has more of those, the separately
/// reported writes come out of both arms, which is impossible once some writes
/// sit inside input.
pub(super) fn compare_cache_writes(
    treatment: &CacheWriteReporting,
    control: &CacheWriteReporting,
) -> CacheWriteComparison {
    if (treatment.unrecorded_share() - control.unrecorded_share()).abs() <= MAX_UNCOUNTED_SHARE {
        CacheWriteComparison::AllTokens
    } else if treatment.in_input + control.in_input == 0 {
        CacheWriteComparison::WithoutCacheWrites
    } else {
        CacheWriteComparison::NoFairComparison
    }
}

/// Units (families or runs) an arm measured, and those left out because their
/// token data is missing or partial.
#[derive(Debug, Clone, Copy)]
pub(super) struct ArmUnits {
    pub measured: u64,
    pub left_out: u64,
}

impl ArmUnits {
    fn total(&self) -> u64 {
        self.measured + self.left_out
    }

    fn left_out_share(&self) -> f64 {
        share(self.left_out, self.total())
    }

    pub(super) fn too_much_left_out(&self) -> bool {
        self.left_out_share() > MAX_UNCOUNTED_SHARE
    }
}

fn share(part: u64, whole: u64) -> f64 {
    if whole == 0 { 0.0 } else { part as f64 / whole as f64 }
}

/// The measured difference a guard judges.
#[derive(Debug, Clone, Copy)]
pub(super) struct Interval {
    pub delta: f64,
    /// Bounds of the 95% interval.
    pub low: f64,
    pub high: f64,
    /// The control arm's value, which the difference is relative to.
    pub control: f64,
}

impl Interval {
    fn excludes_zero(&self) -> bool {
        self.low > 0.0 || self.high < 0.0
    }

    /// The difference as a share of the control value.
    fn relative_effect(&self) -> f64 {
        self.delta.abs() / self.control.abs()
    }
}

/// A rule that stops a verdict, in the order one is chosen as the headline
/// reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Guard {
    SampleRatio,
    TooMuchMissing,
    UnevenMissing,
    CacheWrites,
    NoVariation,
}

impl Guard {
    /// Follows "Cannot tell: " in a title.
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::SampleRatio => "arm sizes do not match the configured split",
            Self::TooMuchMissing => "too much token data is missing",
            Self::UnevenMissing => "missing token data could explain the difference",
            Self::CacheWrites => "cache writes cannot be compared between the arms",
            Self::NoVariation => "the samples show no variation",
        }
    }
}

#[derive(bon::Builder)]
pub(super) struct GuardInputs {
    pub ratio_warning: bool,
    pub treatment: ArmUnits,
    pub control: ArmUnits,
    pub cache_writes: CacheWriteComparison,
    /// Share of counted runs whose cache writes are recorded nowhere.
    pub treatment_unrecorded_share: f64,
    pub control_unrecorded_share: f64,
    /// `None` when the measured sample is too small for an interval.
    pub interval: Option<Interval>,
}

/// Every guard that stops this verdict, headline reason first.
pub(super) fn tripped(inputs: &GuardInputs) -> Vec<Guard> {
    let GuardInputs {
        ratio_warning,
        treatment,
        control,
        cache_writes,
        treatment_unrecorded_share,
        control_unrecorded_share,
        interval,
    } = inputs;
    // Left-out units are assumed to be worth, in both arms alike, between
    // nothing and twice the mean of the units kept. A difference `gap` in the
    // left-out share can then move the relative effect by about `gap`, so an
    // effect no larger than that is not evidence. An interval that includes
    // zero claims no effect to explain.
    let gap = (treatment.left_out_share() - control.left_out_share()).abs();
    let uneven = gap > 0.0 && interval.is_some_and(|i| i.excludes_zero() && gap >= i.relative_effect());
    // AllTokens is allowed while unrecorded-write shares differ by at most 5
    // points, but those omitted writes can still be the whole directional
    // effect. The same gap-vs-effect rule as left-out units then stops it.
    let write_gap = (treatment_unrecorded_share - control_unrecorded_share).abs();
    let unrecorded_explains = *cache_writes == CacheWriteComparison::AllTokens
        && write_gap > 0.0
        && interval.is_some_and(|i| i.excludes_zero() && write_gap >= i.relative_effect());
    [
        (*ratio_warning, Guard::SampleRatio),
        (
            treatment.too_much_left_out() || control.too_much_left_out(),
            Guard::TooMuchMissing,
        ),
        (uneven, Guard::UnevenMissing),
        (
            *cache_writes == CacheWriteComparison::NoFairComparison || unrecorded_explains,
            Guard::CacheWrites,
        ),
        (interval.is_some_and(|i| i.low == i.high), Guard::NoVariation),
    ]
    .into_iter()
    .filter_map(|(tripped, guard)| tripped.then_some(guard))
    .collect()
}

/// The sentence explaining one tripped guard. `sample_ratio` describes the arm
/// sizes; `units` is "families" or "runs".
pub(super) fn sentence(guard: Guard, inputs: &GuardInputs, sample_ratio: &str, units: &str) -> String {
    let GuardInputs {
        treatment,
        control,
        interval,
        ..
    } = inputs;
    let percent = |value: f64| format!("{:.1}%", value * 100.0);
    match guard {
        Guard::SampleRatio => format!("Arm sizes do not match the configured split ({sample_ratio})."),
        Guard::TooMuchMissing => format!(
            "Token data is missing or partial for {} of {} treatment and {} of {} control {units}; more than {:.0}% of an arm stops a verdict.",
            treatment.left_out,
            treatment.total(),
            control.left_out,
            control.total(),
            MAX_UNCOUNTED_SHARE * 100.0,
        ),
        Guard::UnevenMissing => format!(
            "The arms left out {} (treatment) and {} (control) of their {units} for missing token data, a gap large enough to explain a {} difference.",
            percent(treatment.left_out_share()),
            percent(control.left_out_share()),
            percent(interval.map_or(0.0, |i| i.relative_effect())),
        ),
        Guard::CacheWrites => {
            if inputs.cache_writes == CacheWriteComparison::AllTokens {
                format!(
                    "The arms omit cache writes from {} (treatment) and {} (control) of their runs, a gap large enough to explain a {} difference.",
                    percent(inputs.treatment_unrecorded_share),
                    percent(inputs.control_unrecorded_share),
                    percent(interval.map_or(0.0, |i| i.relative_effect())),
                )
            } else {
                "One arm has more runs that record no cache writes, and the other arm's writes are counted inside its input, so they cannot be taken out of both.".to_owned()
            }
        }
        Guard::NoVariation => "The measured samples show no variation, so there is no interval to judge.".to_owned(),
    }
}

/// Limits on a comparison that did not stop it.
pub(super) fn caveats(
    inputs: &GuardInputs,
    treatment_writes: &CacheWriteReporting,
    control_writes: &CacheWriteReporting,
    units: &str,
) -> Vec<String> {
    let mut caveats = Vec::new();
    let GuardInputs {
        treatment,
        control,
        cache_writes,
        ..
    } = inputs;
    if treatment.left_out + control.left_out > 0 {
        caveats.push(format!(
            "Left out for missing or partial token data: {} of {} treatment and {} of {} control {units}.",
            treatment.left_out,
            treatment.total(),
            control.left_out,
            control.total(),
        ));
    }
    match cache_writes {
        CacheWriteComparison::WithoutCacheWrites => caveats.push(
            "Cache writes are left out of both arms because one arm has more runs that do not record them; input, output and cached-read tokens are compared."
                .to_owned(),
        ),
        CacheWriteComparison::AllTokens => {
            let one_side_separate = (treatment_writes.separate == 0) != (control_writes.separate == 0);
            if one_side_separate && treatment_writes.in_input + control_writes.in_input > 0 {
                caveats.push(
                    "Only one arm reports cache writes as their own class; the other arm's input already includes them, so all tokens are compared."
                        .to_owned(),
                );
            }
            let unrecorded = treatment_writes.unrecorded + control_writes.unrecorded;
            if unrecorded > 0 {
                caveats.push(format!(
                    "Cache writes are recorded nowhere for {} treatment and {} control runs, so their totals omit them.",
                    treatment_writes.unrecorded, control_writes.unrecorded,
                ));
            }
        }
        CacheWriteComparison::NoFairComparison => {}
    }
    caveats
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arm(measured: u64, left_out: u64) -> ArmUnits {
        ArmUnits { measured, left_out }
    }

    /// A difference from a control value of 100, give or take `radius`.
    fn around(delta: f64, radius: f64) -> Interval {
        Interval {
            delta,
            low: delta - radius,
            high: delta + radius,
            control: 100.0,
        }
    }

    /// Nothing wrong: complete arms and half the control's tokens.
    fn inputs() -> GuardInputs {
        GuardInputs {
            ratio_warning: false,
            treatment: arm(40, 0),
            control: arm(40, 0),
            cache_writes: CacheWriteComparison::AllTokens,
            treatment_unrecorded_share: 0.0,
            control_unrecorded_share: 0.0,
            interval: Some(around(-50.0, 1.0)),
        }
    }

    #[test]
    fn a_clean_comparison_trips_nothing() {
        assert_eq!(tripped(&inputs()), []);
    }

    #[test]
    fn an_arm_may_leave_out_five_percent() {
        for (kept, left_out, stops) in [(39, 1, false), (38, 2, false), (37, 2, true), (37, 3, true)] {
            // Both arms alike, so that only the share itself is judged.
            let guards = tripped(&GuardInputs {
                treatment: arm(kept, left_out),
                control: arm(kept, left_out),
                ..inputs()
            });
            assert_eq!(guards.contains(&Guard::TooMuchMissing), stops, "{kept}+{left_out}");
            assert!(!guards.contains(&Guard::UnevenMissing));
        }
    }

    #[test]
    fn an_uneven_gap_stops_only_effects_it_could_explain() {
        // The arms' left-out shares differ by 5 points.
        let judge = |delta: f64, radius: f64| {
            tripped(&GuardInputs {
                treatment: arm(38, 2),
                interval: Some(around(delta, radius)),
                ..inputs()
            })
        };
        assert_eq!(judge(-6.0, 1.0), []);
        assert_eq!(judge(-5.0, 1.0), [Guard::UnevenMissing]);
        assert_eq!(judge(4.0, 1.0), [Guard::UnevenMissing]);
        // An interval that includes zero claims no difference to explain.
        assert_eq!(judge(-4.0, 6.0), []);
    }

    #[test]
    fn a_ratio_warning_and_a_flat_sample_stop_a_verdict_in_that_order() {
        let guards = tripped(&GuardInputs {
            ratio_warning: true,
            interval: Some(around(-50.0, 0.0)),
            ..inputs()
        });
        assert_eq!(guards, [Guard::SampleRatio, Guard::NoVariation]);
    }

    #[test]
    fn cache_writes_compare_while_unrecorded_shares_are_within_five_points() {
        let writes = |separate, in_input, unrecorded| CacheWriteReporting {
            separate,
            in_input,
            unrecorded,
        };
        let claude = writes(20, 0, 0);
        assert_eq!(
            compare_cache_writes(&claude, &writes(0, 20, 0)),
            CacheWriteComparison::AllTokens
        );
        assert_eq!(
            compare_cache_writes(&claude, &writes(19, 0, 1)),
            CacheWriteComparison::AllTokens
        );
        assert_eq!(
            compare_cache_writes(&claude, &writes(18, 0, 2)),
            CacheWriteComparison::WithoutCacheWrites
        );
        assert_eq!(
            compare_cache_writes(&claude, &writes(0, 18, 2)),
            CacheWriteComparison::NoFairComparison
        );
    }

    #[test]
    fn unrecorded_writes_that_could_explain_the_effect_stop_all_tokens() {
        let writes = |separate, in_input, unrecorded| CacheWriteReporting {
            separate,
            in_input,
            unrecorded,
        };
        // 5% unrecorded on treatment (Codex in input + agy-3p omitted), none on
        // control (Claude separate). Share tolerance still picks AllTokens.
        let treatment = writes(0, 950, 50);
        let control = writes(1_000, 0, 0);
        assert_eq!(
            compare_cache_writes(&treatment, &control),
            CacheWriteComparison::AllTokens
        );
        let at_bound = Interval {
            delta: -5.0,
            low: -6.35,
            high: -3.65,
            control: 200.0,
        };
        let below = Interval {
            delta: -4.0,
            low: -5.2,
            high: -2.8,
            control: 200.0,
        };
        let large = Interval {
            delta: -80.0,
            low: -90.0,
            high: -70.0,
            control: 200.0,
        };
        let judge = |unrecorded, interval| {
            tripped(&GuardInputs {
                cache_writes: CacheWriteComparison::AllTokens,
                treatment_unrecorded_share: unrecorded,
                control_unrecorded_share: 0.0,
                interval: Some(interval),
                ..inputs()
            })
        };
        assert_eq!(judge(0.05, at_bound), [Guard::CacheWrites]);
        assert_eq!(judge(0.04, below), [Guard::CacheWrites]);
        assert_eq!(judge(0.05, large), []);
    }

    fn run_with(driver: &str, cache_creation: Option<i64>) -> CostRunRecord {
        CostRunRecord::builder()
            .run_id("run")
            .execution_id("execution")
            .work_item_id("item")
            .execution_kind("task_implementation")
            .execution_status("completed")
            .run_status("completed")
            .created_at_epoch_s(1)
            .driver(driver)
            .maybe_cache_creation_tokens(cache_creation)
            .build()
    }

    #[test]
    fn a_codex_zero_placeholder_counts_as_writes_inside_input() {
        let classify = |driver, writes| {
            let mut reporting = CacheWriteReporting::default();
            reporting.count(&run_with(driver, writes), false);
            reporting
        };
        let historical = classify("codex", Some(0));
        assert_eq!(historical.in_input, 1);
        assert_eq!(historical.separate, 0);
        let current = classify("codex", None);
        assert_eq!(current.in_input, 1);
        assert_eq!(current.separate, 0);
        let positive = classify("codex", Some(40));
        assert_eq!(positive.separate, 1);
        assert_eq!(positive.in_input, 0);
        let claude_zero = classify("claude", Some(0));
        assert_eq!(claude_zero.separate, 1);
        assert_eq!(
            compare_cache_writes(&historical, &classify(boss_protocol::DRIVER_SLUG_AGY_3P, None)),
            CacheWriteComparison::NoFairComparison
        );
        assert_eq!(
            compare_cache_writes(&current, &classify(boss_protocol::DRIVER_SLUG_AGY_3P, None)),
            CacheWriteComparison::NoFairComparison
        );
    }
}
