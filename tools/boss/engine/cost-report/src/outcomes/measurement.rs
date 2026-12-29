//! Run measurement is shared by tables and verdicts. Table stage rows retain
//! whole-family coverage so they partition the total; stage verdicts consider
//! only contributing runs and may include additional families.
use std::collections::{BTreeMap, BTreeSet};

use super::cost::has_launched_run;
use super::{CostRunRecord, FamilyOutcomeRecord, fold_record, run_stage};
use boss_protocol::{CostMeasurement, ExecutionStatus};
use boss_usage_report::{ClassState, RunFold, class_state};

/// True when the run's execution has reached a terminal status, fencing live
/// launches and partial token counters out of settled gate counts and verdicts.
pub(super) fn run_is_settled(run: &CostRunRecord) -> bool {
    run.execution_status
        .parse::<ExecutionStatus>()
        .is_ok_and(|status| status.is_terminal())
}

/// True when a family has at least one terminal execution, either recorded
/// directly on the family (covering excluded `no_pr`/`deleted` families whose
/// run rows are not loaded) or observed on its loaded run rows.
pub(super) fn family_has_settled_execution(family: &FamilyOutcomeRecord) -> bool {
    family.has_terminal_execution || family.runs.iter().chain(&family.post_merge_runs).any(run_is_settled)
}

pub(super) struct MeasuredFamily {
    pub measurement: CostMeasurement,
    pub stage_tokens: BTreeMap<&'static str, i64>,
    /// No run misses a cache-creation count its driver provides, so a `None`
    /// family total is the drivers' limit and not a gap.
    pub cache_creation_gap_is_driver_limit: bool,
}

/// Why a family has no token total.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FamilyTokenGap {
    /// A launched, token-billed run has no token data, or nothing launched.
    Unmeasured,
    /// Every token-billed run is measured; the rest was billed in credits.
    CreditBilled,
}

/// One measured, non-credit-billed run, the token classes it reported and the
/// ones it should have reported. A class the driver does not provide is in
/// neither set.
pub(super) struct MeasuredRun {
    pub tokens: i64,
    pub present: BTreeSet<&'static str>,
    pub missing: BTreeSet<&'static str>,
}

/// Token-class coverage tracked across contributing measured runs in one arm.
#[derive(Default)]
pub(super) struct ClassCoverage {
    /// Token classes reported by at least one contributing measured run.
    pub present: BTreeSet<&'static str>,
    /// Missing classes expected from each run's own driver.
    pub partial_missing: Vec<BTreeSet<&'static str>>,
}

impl ClassCoverage {
    pub(super) fn note(&mut self, present: BTreeSet<&'static str>, missing: BTreeSet<&'static str>) {
        self.present.extend(present);
        if !missing.is_empty() {
            self.partial_missing.push(missing);
        }
    }

    pub(super) fn blocking_partial_runs(&self) -> u64 {
        self.partial_missing.len() as u64
    }

    pub(super) fn classes_differ(&self, other: &Self) -> bool {
        self.present != other.present
    }
}

/// Fold one family exactly as the per-finished-family outcome does: stage
/// totals are retained only when every run is measured and non-credit-billed,
/// and a stage the family never ran is zero once the family is measured.
/// Runs that ended before an agent launched called no model and are skipped.
/// An error when the family launched no run, or has an unmeasured or a
/// credit-billed run; such a family is never counted as zero tokens.
pub(super) fn measure_family_or_gap(family: &FamilyOutcomeRecord) -> Result<MeasuredFamily, FamilyTokenGap> {
    let mut all = RunFold::default();
    let mut by_stage: BTreeMap<&'static str, i64> = BTreeMap::new();
    let mut gaps = BTreeSet::new();
    let mut cache_creation_gap_is_driver_limit = true;
    for run in family.runs.iter().filter(|run| !crate::is_never_launched(run)) {
        cache_creation_gap_is_driver_limit &= class_state(
            crate::record_driver_slug(run),
            "cache_creation",
            run.cache_creation_tokens,
        ) != ClassState::Missing;
        let mut one_run = RunFold::default();
        fold_record(&mut all, run, false, boss_cost_pricing::KIRO_USD_PER_CREDIT, &mut gaps);
        fold_record(
            &mut one_run,
            run,
            false,
            boss_cost_pricing::KIRO_USD_PER_CREDIT,
            &mut gaps,
        );
        *by_stage.entry(run_stage(run)).or_default() += one_run.finish().total_tokens;
    }
    let measurement = all.finish();
    if measurement.runs_unmeasured > 0 || !has_launched_run(family) {
        Err(FamilyTokenGap::Unmeasured)
    } else if measurement.runs_excluded_credit_billed > 0 {
        Err(FamilyTokenGap::CreditBilled)
    } else {
        Ok(MeasuredFamily {
            measurement,
            stage_tokens: by_stage,
            cache_creation_gap_is_driver_limit,
        })
    }
}

/// [`measure_family_or_gap`] for callers that do not report why it failed.
pub(super) fn measure_family(family: &FamilyOutcomeRecord) -> Option<MeasuredFamily> {
    measure_family_or_gap(family).ok()
}

/// Measure one run the same way the outcome table does. `None` for unmeasured
/// or credit-billed runs, which never count as zero tokens.
pub(super) fn measure_run(run: &CostRunRecord) -> Option<MeasuredRun> {
    let mut one = RunFold::default();
    fold_record(
        &mut one,
        run,
        false,
        boss_cost_pricing::KIRO_USD_PER_CREDIT,
        &mut BTreeSet::new(),
    );
    let measured = one.finish();
    (measured.runs_measured > 0 && measured.runs_unmeasured == 0 && measured.runs_excluded_credit_billed == 0).then(
        || {
            let mut present = BTreeSet::new();
            let mut missing = BTreeSet::new();
            for (name, value) in [
                ("input", measured.input_tokens),
                ("output", measured.output_tokens),
                ("cache_creation", measured.cache_creation_tokens),
                ("cache_read", measured.cache_read_tokens),
            ] {
                match class_state(crate::record_driver_slug(run), name, value) {
                    ClassState::Measured => {
                        present.insert(name);
                    }
                    ClassState::Missing => {
                        missing.insert(name);
                    }
                    ClassState::NotProvided => {}
                }
            }
            MeasuredRun {
                tokens: measured.total_tokens,
                present,
                missing,
            }
        },
    )
}

/// Sum a family's contributing runs while applying the same coverage rules
/// everywhere. Visit every run even after a gap so coverage and gap counts
/// remain complete. Runs that never launched are skipped; with no launched
/// run left, the result is unmeasured.
pub(super) fn measure_family_runs<'a>(
    runs: impl IntoIterator<Item = &'a CostRunRecord>,
    coverage: &mut ClassCoverage,
) -> (Option<i64>, u64) {
    let mut tokens = 0;
    let mut count = 0;
    let mut unmeasured = 0;
    for run in runs.into_iter().filter(|run| !crate::is_never_launched(run)) {
        count += 1;
        match measure_run(run) {
            Some(measured) => {
                tokens += measured.tokens;
                coverage.note(measured.present, measured.missing);
            }
            None => unmeasured += 1,
        }
    }
    ((count > 0 && unmeasured == 0).then_some(tokens), unmeasured)
}
