//! Shared per-family token measurement for outcome rows and verdicts.
use std::collections::{BTreeMap, BTreeSet};

use super::{FamilyOutcomeRecord, fold_record, run_stage};
use boss_protocol::CostMeasurement;
use boss_usage_report::RunFold;

pub(super) struct MeasuredFamily {
    pub measurement: CostMeasurement,
    pub stage_tokens: BTreeMap<&'static str, i64>,
}

pub(super) struct FamilyMeasurement {
    /// `None` when the family has no runs, an unmeasured run, or a
    /// credit-billed run; such a family is never counted as zero tokens.
    pub measured: Option<MeasuredFamily>,
    /// Runs that make the family incomplete, including credit-billed runs.
    pub unmeasured_runs: u64,
    /// Measured runs whose known token classes are a floor, not a total.
    pub partial_runs: u64,
}

/// Fold one family exactly as the per-finished-family outcome does: stage
/// totals are retained only when every run is measured and non-credit-billed,
/// and a stage the family never ran is zero once the family is measured.
pub(super) fn measure_family(family: &FamilyOutcomeRecord) -> FamilyMeasurement {
    let mut all = RunFold::default();
    let mut by_stage: BTreeMap<&'static str, i64> = BTreeMap::new();
    let mut unmeasured_runs = 0u64;
    let mut partial_runs = 0u64;
    let mut gaps = BTreeSet::new();
    for run in &family.runs {
        let mut one_run = RunFold::default();
        fold_record(&mut all, run, false, &mut gaps);
        fold_record(&mut one_run, run, false, &mut gaps);
        let run_measurement = one_run.finish();
        unmeasured_runs +=
            u64::from(run_measurement.runs_unmeasured) + u64::from(run_measurement.runs_excluded_credit_billed);
        partial_runs += u64::from(run_measurement.runs_measured > 0 && run_measurement.tokens_partial);
        *by_stage.entry(run_stage(run)).or_default() += run_measurement.total_tokens;
    }
    let measurement = all.finish();
    let measured =
        (!family.runs.is_empty() && measurement.runs_unmeasured == 0 && measurement.runs_excluded_credit_billed == 0)
            .then_some(MeasuredFamily {
                measurement,
                stage_tokens: by_stage,
            });
    FamilyMeasurement {
        measured,
        unmeasured_runs,
        partial_runs,
    }
}
