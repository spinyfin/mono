//! Run measurement is shared by tables and verdicts. Table stage rows retain
//! whole-family coverage so they partition the total; stage verdicts consider
//! only contributing runs and may include additional families.
use std::collections::{BTreeMap, BTreeSet};

use super::{CostRunRecord, FamilyOutcomeRecord, fold_record, run_stage};
use boss_protocol::{CostMeasurement, ExecutionStatus};
use boss_usage_report::RunFold;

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
}

/// One measured, non-credit-billed run and the token classes it reported.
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
    pub(super) fn note(
        &mut self,
        present: BTreeSet<&'static str>,
        mut missing: BTreeSet<&'static str>,
        driver: Option<&str>,
    ) {
        if boss_usage_report::classify::cache_writes_unreported_by_capture(driver) {
            missing.remove("cache_creation");
        }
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
/// `None` when the family has no runs, an unmeasured run, or a credit-billed
/// run; such a family is never counted as zero tokens.
pub(super) fn measure_family(family: &FamilyOutcomeRecord) -> Option<MeasuredFamily> {
    let mut all = RunFold::default();
    let mut by_stage: BTreeMap<&'static str, i64> = BTreeMap::new();
    let mut gaps = BTreeSet::new();
    for run in &family.runs {
        let mut one_run = RunFold::default();
        fold_record(&mut all, run, false, &mut gaps);
        fold_record(&mut one_run, run, false, &mut gaps);
        *by_stage.entry(run_stage(run)).or_default() += one_run.finish().total_tokens;
    }
    let measurement = all.finish();
    (!family.runs.is_empty() && measurement.runs_unmeasured == 0 && measurement.runs_excluded_credit_billed == 0)
        .then_some(MeasuredFamily {
            measurement,
            stage_tokens: by_stage,
        })
}

/// Measure one run the same way the outcome table does. `None` for unmeasured
/// or credit-billed runs, which never count as zero tokens.
pub(super) fn measure_run(run: &CostRunRecord) -> Option<MeasuredRun> {
    let mut one = RunFold::default();
    fold_record(&mut one, run, false, &mut BTreeSet::new());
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
                if value.is_some() {
                    present.insert(name);
                } else {
                    missing.insert(name);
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
/// remain complete. An empty iterator is unmeasured.
pub(super) fn measure_family_runs<'a>(
    runs: impl IntoIterator<Item = &'a CostRunRecord>,
    coverage: &mut ClassCoverage,
) -> (Option<i64>, u64) {
    let mut tokens = 0;
    let mut count = 0;
    let mut unmeasured = 0;
    for run in runs {
        count += 1;
        match measure_run(run) {
            Some(measured) => {
                tokens += measured.tokens;
                coverage.note(measured.present, measured.missing, run.driver.as_deref());
            }
            None => unmeasured += 1,
        }
    }
    ((count > 0 && unmeasured == 0).then_some(tokens), unmeasured)
}
