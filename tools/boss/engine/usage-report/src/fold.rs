//! The one accumulator behind every token figure the engine reports.
//!
//! `boss cost` and the usage rows request both fold runs into a
//! [`CostMeasurement`], so the NULL-versus-zero rules live here once: a run
//! with no recorded token class is unmeasured and excluded from every sum, a
//! class is unknown when any measured run lacks it, and nothing coalesces
//! NULL to zero. Callers project their own run shape into a [`RunSample`] and
//! decide the USD outcome themselves, because pricing rules are theirs.

use std::collections::{BTreeMap, BTreeSet};

use boss_protocol::{
    CallStats, CostMeasurement, InputConvention, ProviderCreditTotals, RunCoverage, RunProviderCredits, RunToolCalls,
    ToolCallClass, ToolCallClassAverage, ToolCallStats, ToolClassBreakdown, UnpricedCauseCount,
};

/// Copyable core of a credit-derived USD figure. The unit comes from the run's
/// recorded provider credits when the protocol shape is built.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CreditUsd {
    pub credits: f64,
    pub usd_per_credit: f64,
    pub usd: f64,
}

impl CreditUsd {
    pub fn to_derivation(self, unit: &str) -> boss_protocol::CreditUsdDerivation {
        boss_protocol::CreditUsdDerivation {
            unit: unit.to_owned(),
            credits: self.credits,
            usd_per_credit: self.usd_per_credit,
            usd: self.usd,
        }
    }
}

/// The USD outcome for one run.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum UsdOutcome {
    NotRequested,
    Estimate {
        usd: f64,
        unsplit_cache_write: bool,
        notes: crate::PricingNotes,
        /// Set when this figure was derived from provider credits at a
        /// configured per-credit rate rather than from token list prices.
        credit_derived: Option<CreditUsd>,
    },
    Unpriceable(&'static str),
}

/// Total recorded credits across main, auxiliary and delegated portions.
/// `None` when no portion was recorded (unknown, never zero).
pub fn recorded_credit_total(credits: &RunProviderCredits) -> Option<f64> {
    let portions = [credits.main, credits.auxiliary, credits.delegated];
    let mut total = 0.0;
    let mut any = false;
    for portion in portions.into_iter().flatten() {
        if portion.is_finite() {
            total += portion;
            any = true;
        }
    }
    any.then_some(total)
}

/// The one conversion from provider credits to a derived USD figure. The
/// model's multiplier is already reflected in the recorded credits, so it is
/// never applied again. Returns `None` when no credit amount was recorded or
/// the rate is not a finite non-negative number.
pub fn credit_usd_derivation(
    credits: &RunProviderCredits,
    usd_per_credit: f64,
) -> Option<boss_protocol::CreditUsdDerivation> {
    if !usd_per_credit.is_finite() || usd_per_credit < 0.0 {
        return None;
    }
    let total = recorded_credit_total(credits)?;
    Some(boss_protocol::CreditUsdDerivation {
        unit: credits.unit.clone(),
        credits: total,
        usd_per_credit,
        usd: total * usd_per_credit,
    })
}

/// Map recorded credits and a per-credit rate onto a [`UsdOutcome`]. The
/// usage series and `boss cost` both call this so a missing amount or invalid
/// rate cannot be `$0` in one view and unpriced in the other.
pub fn credit_usd_outcome(credits: Option<&RunProviderCredits>, usd_per_credit: f64) -> UsdOutcome {
    match credits.and_then(|credits| credit_usd_derivation(credits, usd_per_credit)) {
        Some(derived) => UsdOutcome::Estimate {
            usd: derived.usd,
            unsplit_cache_write: false,
            notes: crate::PricingNotes::default(),
            credit_derived: Some(CreditUsd {
                credits: derived.credits,
                usd_per_credit: derived.usd_per_credit,
                usd: derived.usd,
            }),
        },
        None => UsdOutcome::Unpriceable(crate::cause::CREDIT_BILLED_UNPRICED),
    }
}

/// The four token classes that decide a run's measurement state. Cache-creation
/// TTL splits are detail of `cache_creation` and never decide state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunTokens {
    pub input: Option<i64>,
    pub output: Option<i64>,
    pub cache_creation: Option<i64>,
    pub cache_read: Option<i64>,
}

impl RunTokens {
    /// The classes by name, in report order.
    pub fn classes(&self) -> [(&'static str, Option<i64>); 4] {
        [
            ("input", self.input),
            ("output", self.output),
            ("cache_creation", self.cache_creation),
            ("cache_read", self.cache_read),
        ]
    }

    /// Measured when any class is present.
    pub fn is_measured(&self) -> bool {
        self.classes().iter().any(|(_, value)| value.is_some())
    }

    /// The sum of the classes the run reported; an unreported class adds
    /// nothing, so a partial run's figure is a floor.
    pub fn known_total(&self) -> i64 {
        self.classes().iter().filter_map(|(_, value)| *value).sum()
    }

    /// Unmeasured when no class is present, zero when all four are exactly
    /// zero, partial when measured but a class is NULL.
    pub fn coverage(&self) -> RunCoverage {
        let classes = self.classes();
        if classes.iter().all(|(_, value)| value.is_none()) {
            RunCoverage::Unmeasured
        } else if classes.iter().any(|(_, value)| value.is_none()) {
            RunCoverage::Partial
        } else if classes.iter().all(|(_, value)| *value == Some(0)) {
            RunCoverage::Zero
        } else {
            RunCoverage::Measured
        }
    }
}

/// One run, reduced to what an accumulator needs.
#[derive(Debug, Clone, Copy, bon::Builder)]
pub struct RunSample<'a> {
    pub tokens: RunTokens,
    pub agent_active_ms: Option<i64>,
    pub usage_unavailable: Option<&'a str>,
    pub usd: UsdOutcome,
    pub convention: InputConvention,
    /// `true` for runs billed in provider credits (e.g. Kiro) rather than
    /// provider tokens: excluded from token sums and never counted as zero.
    pub credit_billed: bool,
    /// Recorded provider credits for this run, if any.
    pub provider_credits: Option<&'a RunProviderCredits>,
}

/// Per-unit credit accumulator shared by [`RunFold`], `boss cost top`, and
/// `boss cost series`. Distinct units stay in separate map entries and are
/// never summed together; main, auxiliary and delegated portions stay separate
/// and unrecorded portions stay `None` (never zero).
#[derive(Debug, Default, Clone)]
pub struct CreditFold {
    units: BTreeMap<String, UnitCreditAcc>,
}

#[derive(Debug, Default, Clone, bon::Builder)]
struct UnitCreditAcc {
    runs_with_credits: u32,
    main_sum: f64,
    runs_with_main: u32,
    auxiliary_sum: f64,
    runs_with_auxiliary: u32,
    delegated_sum: f64,
    runs_with_delegated: u32,
}

impl CreditFold {
    pub fn add(&mut self, credits: &RunProviderCredits) {
        if credits.main.is_none() && credits.auxiliary.is_none() && credits.delegated.is_none() {
            return;
        }
        let acc = self.units.entry(credits.unit.clone()).or_default();
        acc.runs_with_credits += 1;
        if let Some(main) = credits.main {
            acc.main_sum += main;
            acc.runs_with_main += 1;
        }
        if let Some(auxiliary) = credits.auxiliary {
            acc.auxiliary_sum += auxiliary;
            acc.runs_with_auxiliary += 1;
        }
        if let Some(delegated) = credits.delegated {
            acc.delegated_sum += delegated;
            acc.runs_with_delegated += 1;
        }
    }

    pub fn finish(&self) -> Vec<ProviderCreditTotals> {
        self.units
            .iter()
            .map(|(unit, acc)| {
                ProviderCreditTotals::builder()
                    .unit(unit.clone())
                    .runs_with_credits(acc.runs_with_credits)
                    .maybe_main((acc.runs_with_main > 0).then_some(acc.main_sum))
                    .runs_with_main(acc.runs_with_main)
                    .maybe_auxiliary((acc.runs_with_auxiliary > 0).then_some(acc.auxiliary_sum))
                    .runs_with_auxiliary(acc.runs_with_auxiliary)
                    .maybe_delegated((acc.runs_with_delegated > 0).then_some(acc.delegated_sum))
                    .runs_with_delegated(acc.runs_with_delegated)
                    .build()
            })
            .collect()
    }
}

/// Running totals for one set of runs, folded in one pass.
#[derive(Debug, Default, bon::Builder)]
pub struct RunFold {
    total: u32,
    measured: u32,
    unmeasured: u32,
    zero: u32,
    excluded_credit_billed: u32,
    credits: CreditFold,
    unpriced_causes: BTreeMap<&'static str, u32>,
    input: i64,
    output: i64,
    cache_creation: i64,
    cache_read: i64,
    agent_active_ms: i64,
    runs_with_active_time: u32,
    unknown_classes: BTreeSet<&'static str>,
    unavailable: BTreeSet<String>,
    priced_runs: u32,
    priced_usd: f64,
    usd_partial: bool,
    /// (unit, rate bits) -> (credits, usd_per_credit, usd).
    credit_derived: BTreeMap<(String, u64), (f64, f64, f64)>,
    unsplit_cache_write_runs: u32,
    unpriced_tokens: Option<i64>,
    pricing_notes: BTreeSet<String>,
    contains_gross: bool,
    subscription_priced_usd: f64,
    subscription_priced_runs: u32,
}

impl RunFold {
    pub fn add(&mut self, run: &RunSample<'_>) {
        self.total += 1;
        if run.usd != UsdOutcome::NotRequested {
            self.unpriced_tokens.get_or_insert(0);
        }
        if let Some(duration) = run.agent_active_ms {
            self.agent_active_ms = self.agent_active_ms.saturating_add(duration);
            self.runs_with_active_time += 1;
        }
        if let Some(reason) = run.usage_unavailable {
            self.unavailable.insert(reason.to_owned());
        }
        if let Some(credits) = run.provider_credits {
            self.credits.add(credits);
        }
        if let UsdOutcome::Unpriceable(cause) = run.usd
            && crate::classify::is_driver_unpriced_cause(cause)
        {
            *self.unpriced_causes.entry(cause).or_default() += 1;
        }
        // Price credit-derived estimates before the token-coverage early
        // returns: credit-billed runs carry no token classes but still
        // contribute their derived USD view when one is requested.
        match run.usd {
            UsdOutcome::NotRequested => {}
            UsdOutcome::Estimate {
                usd,
                unsplit_cache_write,
                notes,
                credit_derived,
            } => {
                self.priced_runs += 1;
                self.priced_usd += usd;
                self.pricing_notes
                    .extend(notes.iter().map(|(_, detail)| detail.to_owned()));
                if notes.subscription {
                    self.subscription_priced_runs += 1;
                    self.subscription_priced_usd += usd;
                }
                if unsplit_cache_write {
                    self.unsplit_cache_write_runs += 1;
                }
                if let Some(derivation) = credit_derived {
                    let unit = run
                        .provider_credits
                        .map(|credits| credits.unit.clone())
                        .unwrap_or_default();
                    let key = (unit, derivation.usd_per_credit.to_bits());
                    let acc = self
                        .credit_derived
                        .entry(key)
                        .or_insert((0.0, derivation.usd_per_credit, 0.0));
                    acc.0 += derivation.credits;
                    acc.2 += derivation.usd;
                }
            }
            UsdOutcome::Unpriceable(cause)
                if crate::classify::is_driver_unpriced_cause(cause) || cause == crate::cause::UNMEASURED => {}
            UsdOutcome::Unpriceable(_) => {
                self.usd_partial = true;
                *self.unpriced_tokens.get_or_insert(0) += run.tokens.known_total();
            }
        }
        let coverage = run.tokens.coverage();
        if run.credit_billed && coverage == RunCoverage::Unmeasured {
            self.excluded_credit_billed += 1;
            return;
        }
        if coverage == RunCoverage::Unmeasured {
            self.unmeasured += 1;
            return;
        }
        self.measured += 1;
        if coverage == RunCoverage::Zero {
            self.zero += 1;
        }
        if run.convention == InputConvention::Gross {
            self.contains_gross = true;
        }
        let tokens = run.tokens;
        for (name, value, sum) in [
            ("input", tokens.input, &mut self.input),
            ("output", tokens.output, &mut self.output),
            ("cache_creation", tokens.cache_creation, &mut self.cache_creation),
            ("cache_read", tokens.cache_read, &mut self.cache_read),
        ] {
            match value {
                Some(count) => *sum += count,
                None => {
                    self.unknown_classes.insert(name);
                }
            }
        }
    }

    /// A class is known only when a run was measured and no measured run lacks it.
    fn class(&self, name: &str, value: i64) -> Option<i64> {
        (self.measured > 0 && !self.unknown_classes.contains(name)).then_some(value)
    }

    pub fn finish(&self) -> CostMeasurement {
        CostMeasurement::builder()
            .maybe_agent_active_ms((self.runs_with_active_time > 0).then_some(self.agent_active_ms))
            .runs_with_active_time(self.runs_with_active_time)
            .maybe_cache_creation_tokens(self.class("cache_creation", self.cache_creation))
            .maybe_cache_read_tokens(self.class("cache_read", self.cache_read))
            .estimated_usd_partial(self.usd_partial)
            .maybe_input_tokens(self.class("input", self.input))
            .maybe_output_tokens(self.class("output", self.output))
            .tokens_partial(!self.unknown_classes.is_empty())
            .usage_unavailable(self.unavailable.iter().cloned().collect())
            .runs_measured(self.measured)
            .runs_total(self.total)
            .runs_unmeasured(self.unmeasured)
            .runs_zero(self.zero)
            .runs_excluded_credit_billed(self.excluded_credit_billed)
            .provider_credits(self.credits.finish())
            .credit_derived_usd(
                self.credit_derived
                    .iter()
                    .map(
                        |((unit, _), &(credits, usd_per_credit, usd))| boss_protocol::CreditUsdDerivation {
                            unit: unit.clone(),
                            credits,
                            usd_per_credit,
                            usd,
                        },
                    )
                    .collect(),
            )
            .unpriced_causes(
                self.unpriced_causes
                    .iter()
                    .map(|(&cause, &runs)| UnpricedCauseCount {
                        cause: cause.to_owned(),
                        runs,
                    })
                    .collect(),
            )
            .total_tokens(self.input + self.output + self.cache_creation + self.cache_read)
            .maybe_estimated_usd((self.priced_runs > 0).then_some(self.priced_usd))
            .unsplit_cache_write_runs(self.unsplit_cache_write_runs)
            .maybe_unpriced_tokens(self.unpriced_tokens)
            .pricing_notes(self.pricing_notes.iter().cloned().collect())
            .contains_gross(self.contains_gross)
            .maybe_subscription_estimated_usd(
                (self.subscription_priced_runs > 0).then_some(self.subscription_priced_usd),
            )
            .build()
    }
}

/// One run, reduced to what the call statistics need. Each figure is `None`
/// exactly when the run did not record it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunCalls {
    pub rounds: Option<i64>,
    /// The token classes the run reported, summed; `None` when it reported none.
    pub known_tokens: Option<i64>,
    pub first_call_context: Option<i64>,
    pub peak_context: Option<i64>,
    pub compactions: Option<i64>,
}

/// Running call statistics for one set of runs, folded in one pass.
///
/// A figure is read only over the runs that recorded it: a run with no recorded
/// peak is absent from the peak's median and maximum rather than counted as a
/// zero peak, and every `runs_with_*` count says how many runs a figure is over.
/// A ratio whose denominator is zero is `None`.
#[derive(Debug, Default, bon::Builder)]
pub struct CallFold {
    runs_with_rounds: u32,
    rounds: i64,
    /// Rounds and tokens of the runs that have both, so the ratio's numerator
    /// and denominator are over the same runs.
    paired_rounds: i64,
    paired_tokens: i64,
    paired_runs: u32,
    first_call_contexts: Vec<i64>,
    peak_contexts: Vec<i64>,
    runs_with_compactions: u32,
    runs_compacted: u32,
}

impl CallFold {
    pub fn add(&mut self, run: &RunCalls) {
        if let Some(rounds) = run.rounds {
            self.runs_with_rounds += 1;
            self.rounds = self.rounds.saturating_add(rounds);
            if let Some(tokens) = run.known_tokens {
                self.paired_runs += 1;
                self.paired_rounds = self.paired_rounds.saturating_add(rounds);
                self.paired_tokens = self.paired_tokens.saturating_add(tokens);
            }
        }
        self.first_call_contexts.extend(run.first_call_context);
        self.peak_contexts.extend(run.peak_context);
        if let Some(compactions) = run.compactions {
            self.runs_with_compactions += 1;
            if compactions > 0 {
                self.runs_compacted += 1;
            }
        }
    }

    pub fn finish(mut self) -> CallStats {
        let rounds_per_run = (self.runs_with_rounds > 0).then(|| self.rounds as f64 / f64::from(self.runs_with_rounds));
        let tokens_per_round = (self.paired_runs > 0 && self.paired_rounds > 0)
            .then(|| self.paired_tokens as f64 / self.paired_rounds as f64);
        CallStats::builder()
            .runs_with_rounds(self.runs_with_rounds)
            .rounds(self.rounds)
            .runs_with_first_call_context(self.first_call_contexts.len() as u32)
            .runs_with_peak_context(self.peak_contexts.len() as u32)
            .runs_with_compactions_recorded(self.runs_with_compactions)
            .runs_compacted(self.runs_compacted)
            .maybe_rounds_per_run(rounds_per_run)
            .maybe_tokens_per_round(tokens_per_round)
            .maybe_median_first_call_context(median(&mut self.first_call_contexts))
            .maybe_median_peak_context(median(&mut self.peak_contexts))
            .maybe_max_peak_context(self.peak_contexts.iter().copied().max())
            .build()
    }
}

/// The middle value, or the mean of the two middle values; `None` for no values.
pub fn median(values: &mut [i64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let middle = values.len() / 2;
    Some(if values.len() % 2 == 1 {
        values[middle] as f64
    } else {
        (values[middle - 1] as f64 + values[middle] as f64) / 2.0
    })
}

/// The mean after dropping the `floor(trim_each_side * n)` smallest and the
/// same number of largest values; `None` for no values.
///
/// Robust to a single runaway family that would drag a plain mean: with
/// `trim_each_side = 0.1`, ten or more values lose their extreme on each end.
/// With fewer values than the fraction can trim, nothing is dropped and this is
/// the plain mean. `trim_each_side` is clamped to `[0, 0.5)` so at least one
/// value always remains.
pub fn trimmed_mean(values: &mut [i64], trim_each_side: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let fraction = if trim_each_side.is_finite() {
        trim_each_side.clamp(0.0, 0.499)
    } else {
        0.0
    };
    let drop = (values.len() as f64 * fraction).floor() as usize;
    let kept = &values[drop..values.len() - drop];
    Some(kept.iter().map(|&v| v as f64).sum::<f64>() / kept.len() as f64)
}

/// Running tool-call class statistics for one set of runs, folded in one pass.
///
/// Only runs that recorded a [`RunToolCalls`] contribute to class totals and
/// per-run averages; NULL runs are never folded in as zeros. Poll requested
/// yield and wall-clock gap averages divide by the runs that recorded those
/// poll metrics (`runs_with_poll_yield`, `runs_with_poll_wall_gap`) and return
/// `None` when none contributed.
#[derive(Debug, Default, bon::Builder)]
pub struct ToolCallFold {
    runs_with_tool_calls: u32,
    shell_classes_approximate: bool,
    calls: [i64; 8],
    result_bytes: [i64; 8],
    runs_with_poll_yield: u32,
    poll_requested_yield_ms: i64,
    runs_with_poll_wall_gap: u32,
    poll_wall_gap_ms: i64,
    runs_with_wait_wall_gap: u32,
    wait_wall_gap_ms: i64,
    tool_class: ToolClassBreakdown,
}

impl ToolCallFold {
    /// Fold in a run's token breakdown. `None` for a run with no recorded
    /// tokens. Separate from [`Self::add`] because a run with no tool-call
    /// summary still has tokens to report as unattributed.
    pub fn add_tool_class(&mut self, run: Option<&ToolClassBreakdown>) {
        if let Some(run) = run {
            self.tool_class.add(run);
        }
    }

    pub fn add(&mut self, run: Option<&RunToolCalls>) {
        let Some(run) = run else {
            return;
        };
        self.runs_with_tool_calls += 1;
        self.shell_classes_approximate |= run.shell_classes_approximate;
        for (index, class) in ToolCallClass::ALL.into_iter().enumerate() {
            let bucket = run.class(class);
            self.calls[index] = self.calls[index].saturating_add(bucket.calls);
            self.result_bytes[index] = self.result_bytes[index].saturating_add(bucket.result_bytes);
        }
        if let Some(yield_ms) = run.poll_requested_yield_ms {
            self.runs_with_poll_yield += 1;
            self.poll_requested_yield_ms = self.poll_requested_yield_ms.saturating_add(yield_ms);
        }
        if let Some(wall_gap_ms) = run.wait_wall_gap_ms {
            self.runs_with_wait_wall_gap += 1;
            self.wait_wall_gap_ms = self.wait_wall_gap_ms.saturating_add(wall_gap_ms);
        }
        if let Some(wall_gap_ms) = run.poll_wall_gap_ms {
            self.runs_with_poll_wall_gap += 1;
            self.poll_wall_gap_ms = self.poll_wall_gap_ms.saturating_add(wall_gap_ms);
        }
    }

    pub fn finish(self) -> ToolCallStats {
        let denom = self.runs_with_tool_calls;
        let class_avg = |index: usize| ToolCallClassAverage {
            calls: self.calls[index],
            result_bytes: self.result_bytes[index],
            calls_per_run: (denom > 0).then(|| self.calls[index] as f64 / f64::from(denom)),
            result_bytes_per_run: (denom > 0).then(|| self.result_bytes[index] as f64 / f64::from(denom)),
        };
        let total_calls = self.calls.iter().fold(0_i64, |sum, n| sum.saturating_add(*n));
        let total_result_bytes = self.result_bytes.iter().fold(0_i64, |sum, n| sum.saturating_add(*n));
        let calls_per_run = (denom > 0).then(|| total_calls as f64 / f64::from(denom));
        let result_bytes_per_run = (denom > 0).then(|| total_result_bytes as f64 / f64::from(denom));
        let poll_requested_yield_ms_per_run = (self.runs_with_poll_yield > 0)
            .then(|| self.poll_requested_yield_ms as f64 / f64::from(self.runs_with_poll_yield));
        let poll_wall_gap_ms_per_run = (self.runs_with_poll_wall_gap > 0)
            .then(|| self.poll_wall_gap_ms as f64 / f64::from(self.runs_with_poll_wall_gap));

        // Indices match `ToolCallClass::ALL`:
        // [FileRead, Search, Edit, BuildOrTest, Poll, Wait, CiWatch, Other]
        ToolCallStats::builder()
            .file_read(class_avg(0))
            .search(class_avg(1))
            .edit(class_avg(2))
            .build_or_test(class_avg(3))
            .poll(class_avg(4))
            .wait(class_avg(5))
            .ci_watch(class_avg(6))
            .other(class_avg(7))
            .runs_with_tool_calls(denom)
            .shell_classes_approximate(self.shell_classes_approximate)
            .total_calls(total_calls)
            .total_result_bytes(total_result_bytes)
            .runs_with_poll_yield(self.runs_with_poll_yield)
            .poll_requested_yield_ms(self.poll_requested_yield_ms)
            .runs_with_poll_wall_gap(self.runs_with_poll_wall_gap)
            .poll_wall_gap_ms(self.poll_wall_gap_ms)
            .maybe_calls_per_run(calls_per_run)
            .maybe_result_bytes_per_run(result_bytes_per_run)
            .maybe_poll_requested_yield_ms_per_run(poll_requested_yield_ms_per_run)
            .maybe_poll_wall_gap_ms_per_run(poll_wall_gap_ms_per_run)
            .runs_with_wait_wall_gap(self.runs_with_wait_wall_gap)
            .wait_wall_gap_ms(self.wait_wall_gap_ms)
            .tool_class(self.tool_class)
            .maybe_wait_wall_gap_ms_per_run(
                (self.runs_with_wait_wall_gap > 0)
                    .then(|| self.wait_wall_gap_ms as f64 / f64::from(self.runs_with_wait_wall_gap)),
            )
            .build()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credit_usd_outcome_maps_recorded_credits_and_falls_back_unpriced() {
        let credits = RunProviderCredits::builder().unit("kiro_credit").main(4.0).build();
        let UsdOutcome::Estimate {
            usd,
            unsplit_cache_write,
            notes,
            credit_derived,
        } = credit_usd_outcome(Some(&credits), 0.04)
        else {
            panic!("expected estimate");
        };
        assert!((usd - 0.16).abs() < 1e-12);
        assert!(!unsplit_cache_write);
        assert_eq!(notes, crate::PricingNotes::default());
        let derived = credit_derived.expect("credit derived");
        assert_eq!(derived.credits, 4.0);
        assert_eq!(derived.usd_per_credit, 0.04);
        assert!((derived.usd - 0.16).abs() < 1e-12);
        assert_eq!(
            credit_usd_outcome(None, 0.04),
            UsdOutcome::Unpriceable(crate::cause::CREDIT_BILLED_UNPRICED)
        );
        assert_eq!(
            credit_usd_outcome(Some(&credits), f64::NAN),
            UsdOutcome::Unpriceable(crate::cause::CREDIT_BILLED_UNPRICED)
        );
    }

    fn sample(tokens: RunTokens, usd: UsdOutcome) -> RunSample<'static> {
        RunSample {
            tokens,
            agent_active_ms: Some(10),
            usage_unavailable: None,
            usd,
            convention: InputConvention::Unknown,
            credit_billed: false,
            provider_credits: None,
        }
    }

    fn all(value: i64) -> RunTokens {
        RunTokens {
            input: Some(value),
            output: Some(value),
            cache_creation: Some(value),
            cache_read: Some(value),
        }
    }

    #[test]
    fn active_time_has_its_own_coverage_and_preserves_unknown_and_zero() {
        let mut fold = RunFold::default();
        assert_eq!(fold.finish().agent_active_ms, None);
        let mut run = sample(all(1), UsdOutcome::NotRequested);
        run.agent_active_ms = None;
        fold.add(&run);
        assert_eq!(fold.finish().agent_active_ms, None);
        assert_eq!(fold.finish().runs_with_active_time, 0);
        run.agent_active_ms = Some(0);
        fold.add(&run);
        assert_eq!(fold.finish().agent_active_ms, Some(0));
        assert_eq!(fold.finish().runs_with_active_time, 1);
        run.agent_active_ms = Some(1200);
        run.tokens = RunTokens::default();
        fold.add(&run);
        let result = fold.finish();
        assert_eq!(result.agent_active_ms, Some(1200));
        assert_eq!((result.runs_with_active_time, result.runs_total), (2, 3));
        assert_eq!((result.runs_measured, result.runs_unmeasured), (2, 1));
    }

    #[test]
    fn unmeasured_runs_are_counted_but_never_summed_as_zero() {
        let mut fold = RunFold::default();
        fold.add(&sample(all(2), UsdOutcome::NotRequested));
        fold.add(&sample(RunTokens::default(), UsdOutcome::NotRequested));
        let m = fold.finish();
        assert_eq!((m.runs_total, m.runs_measured, m.runs_unmeasured), (2, 1, 1));
        assert_eq!(m.total_tokens, 8);
        assert_eq!(m.input_tokens, Some(2));
    }

    #[test]
    fn a_class_is_unknown_when_any_measured_run_lacks_it() {
        let mut fold = RunFold::default();
        fold.add(&sample(all(1), UsdOutcome::NotRequested));
        fold.add(&sample(
            RunTokens {
                input: Some(5),
                ..RunTokens::default()
            },
            UsdOutcome::NotRequested,
        ));
        let m = fold.finish();
        assert!(m.tokens_partial);
        assert_eq!(m.input_tokens, Some(6));
        assert_eq!(m.output_tokens, None);
    }

    #[test]
    fn all_zero_runs_are_measured_and_counted_zero() {
        let mut fold = RunFold::default();
        fold.add(&sample(all(0), UsdOutcome::NotRequested));
        let m = fold.finish();
        assert_eq!((m.runs_measured, m.runs_zero), (1, 1));
        assert_eq!(m.input_tokens, Some(0));
    }

    #[test]
    fn usd_is_partial_when_any_measured_run_is_unpriceable() {
        let mut fold = RunFold::default();
        fold.add(&sample(
            all(1),
            UsdOutcome::Estimate {
                usd: 1.5,
                unsplit_cache_write: false,
                notes: crate::PricingNotes::default(),
                credit_derived: None,
            },
        ));
        fold.add(&sample(all(1), UsdOutcome::Unpriceable("x")));
        let m = fold.finish();
        assert!(m.estimated_usd_partial);
        assert_eq!(m.estimated_usd, Some(1.5));
        assert_eq!(m.unsplit_cache_write_runs, 0);
    }

    #[test]
    fn unpriced_subscription_tokens_mark_usd_partial() {
        let mut fold = RunFold::default();
        fold.add(&sample(
            all(1),
            UsdOutcome::Estimate {
                usd: 1.5,
                unsplit_cache_write: true,
                notes: crate::PricingNotes {
                    subscription: true,
                    ..Default::default()
                },
                credit_derived: None,
            },
        ));
        fold.add(&sample(
            all(1),
            UsdOutcome::Unpriceable(crate::classify::cause::UNKNOWN_MODEL),
        ));
        let m = fold.finish();
        assert!(m.estimated_usd_partial);
        assert_eq!(m.unpriced_tokens, Some(4));
        assert_eq!(m.estimated_usd, Some(1.5));
        assert_eq!(m.subscription_estimated_usd, Some(1.5));
        assert_eq!(m.unsplit_cache_write_runs, 1);
    }

    #[test]
    fn measured_gross_runs_mark_the_total() {
        let mut fold = RunFold::default();
        fold.add(&RunSample {
            tokens: all(1),
            agent_active_ms: Some(1),
            usage_unavailable: None,
            usd: UsdOutcome::NotRequested,
            convention: InputConvention::Gross,
            credit_billed: false,
            provider_credits: None,
        });
        fold.add(&sample(all(1), UsdOutcome::NotRequested));
        assert!(fold.finish().contains_gross);
    }

    #[test]
    fn unmeasured_gross_runs_do_not_mark_the_total() {
        let mut fold = RunFold::default();
        fold.add(&RunSample {
            tokens: RunTokens::default(),
            agent_active_ms: None,
            usage_unavailable: None,
            usd: UsdOutcome::NotRequested,
            convention: InputConvention::Gross,
            credit_billed: false,
            provider_credits: None,
        });
        fold.add(&sample(all(1), UsdOutcome::NotRequested));
        assert!(!fold.finish().contains_gross);
    }
    #[test]
    fn median_and_trimmed_mean_resist_one_runaway_value() {
        // Nine ordinary families and one 128M-token outlier.
        let ordinary = [10_000_000, 11_000_000, 12_000_000, 10_500_000, 11_500_000];
        let mut values: Vec<i64> = ordinary.iter().chain(&ordinary).copied().collect();
        values[9] = 128_000_000;
        let mean = values.iter().sum::<i64>() as f64 / values.len() as f64;
        assert!(mean > 20_000_000.0, "the outlier drags the plain mean to {mean}");
        assert_eq!(median(&mut values.clone()), Some(11_000_000.0));
        // One value off each end of ten: the outlier and the smallest go.
        let trimmed = trimmed_mean(&mut values, 0.1).unwrap();
        assert!((trimmed - 11_000_000.0).abs() < 100_000.0, "trimmed mean {trimmed}");
    }

    #[test]
    fn trimmed_mean_edges() {
        assert_eq!(trimmed_mean(&mut [], 0.1), None);
        assert_eq!(trimmed_mean(&mut [7], 0.1), Some(7.0));
        // Too few values for the fraction to drop one: the plain mean.
        assert_eq!(trimmed_mean(&mut [1, 2, 6], 0.1), Some(3.0));
        // Never trims everything away.
        assert_eq!(trimmed_mean(&mut [1, 5, 9], 0.9), Some(5.0));
        assert_eq!(trimmed_mean(&mut [1, 2, 3], f64::NAN), Some(2.0));
    }

    #[test]
    fn fold_with_one_priced_and_one_unmeasured_run_is_not_partial_usd() {
        let mut fold = RunFold::default();
        fold.add(&RunSample {
            tokens: RunTokens {
                input: Some(1_000),
                output: Some(200),
                cache_creation: Some(0),
                cache_read: Some(0),
            },
            agent_active_ms: Some(1_000),
            usage_unavailable: None,
            usd: UsdOutcome::Estimate {
                usd: 1.5,
                unsplit_cache_write: false,
                notes: crate::PricingNotes::default(),
                credit_derived: None,
            },
            convention: InputConvention::Net,
            credit_billed: false,
            provider_credits: None,
        });
        fold.add(&RunSample {
            tokens: RunTokens {
                input: None,
                output: None,
                cache_creation: None,
                cache_read: None,
            },
            agent_active_ms: Some(1_000),
            usage_unavailable: Some("missing"),
            usd: UsdOutcome::Unpriceable(crate::cause::UNMEASURED),
            convention: InputConvention::Net,
            credit_billed: false,
            provider_credits: None,
        });
        let m = fold.finish();
        assert_eq!(m.estimated_usd, Some(1.5));
        assert!(!m.estimated_usd_partial);
        assert_eq!(m.unpriced_tokens, Some(0));
        assert_eq!(m.runs_unmeasured, 1);
    }
}
