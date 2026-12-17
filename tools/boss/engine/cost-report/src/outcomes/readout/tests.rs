use boss_engine_storage_values::{CostRunRecord, FamilyOutcomeRecord, RecordedLaunchArm};
use boss_feature_flags::ExperimentSwitchTime;
use boss_protocol::{
    ExperimentMetricEstimate, ExperimentMetricVerdict as Verdict, ExperimentReadout,
    ExperimentReadoutPopulation as Population,
};

use super::{attach_readout, experiment_timing};
use crate::outcomes::{
    CONTROL, ExperimentOutcomesOptions, MIN_COMPARABLE_FAMILIES_PER_ARM, TREATMENT,
    build_experiment_outcomes_with_options,
};

const GATE: usize = MIN_COMPARABLE_FAMILIES_PER_ARM as usize;

fn family(arm: &str, index: usize, merged: bool, tokens: Option<i64>) -> FamilyOutcomeRecord {
    let run = CostRunRecord::builder()
        .run_id(format!("{arm}-{index}"))
        .execution_id("execution")
        .work_item_id("item")
        .execution_kind("task_implementation")
        .execution_status("completed")
        .run_status("completed")
        .created_at_epoch_s(1)
        .model("model")
        .maybe_input_tokens(tokens)
        .build();
    FamilyOutcomeRecord::builder()
        .family_root(format!("{arm}-{index}"))
        .launch_arms(vec![RecordedLaunchArm::Arm(arm.to_owned())])
        .merged(merged)
        .revisions(1)
        .review_batches(0)
        .findings(0)
        .followups(0)
        .opened_at_epoch_s(0)
        .merged_at_epoch_s(100)
        .runs(vec![run])
        .build()
}

fn arm(arm: &str, count: usize, merged: usize, tokens: i64) -> Vec<FamilyOutcomeRecord> {
    (0..count)
        .map(|i| family(arm, i, i < merged, Some(tokens + i as i64)))
        .collect()
}

fn options() -> ExperimentOutcomesOptions<'static> {
    ExperimentOutcomesOptions {
        experiment: Some("alpha"),
        primary_stage: Some("filed_work"),
        ..Default::default()
    }
}

fn read(
    families: &[FamilyOutcomeRecord],
    options: &ExperimentOutcomesOptions<'_>,
) -> (ExperimentReadout, Option<ExperimentReadout>) {
    let mut outcomes = build_experiment_outcomes_with_options(families, options);
    attach_readout(&mut outcomes, families, options);
    (outcomes.readout.unwrap(), outcomes.whole_family_readout)
}

fn metric<'a>(readout: &'a ExperimentReadout, id: &str) -> &'a ExperimentMetricEstimate {
    readout.metrics.iter().find(|m| m.metric == id).unwrap()
}

#[test]
fn the_state_change_warning_follows_the_window_and_never_invents_a_date() {
    let switched = |at| ExperimentSwitchTime {
        running: true,
        switched_on: Some(at),
        switched_on_by: None,
    };
    // Launch time is reported whatever window was asked for.
    for since in [None, Some(50), Some(500)] {
        assert_eq!(
            experiment_timing(Some(100), switched(200), since, None).first_launch_epoch_s,
            Some(100)
        );
    }
    assert!(experiment_timing(Some(100), switched(200), None, None).state_changed_in_window);
    assert!(!experiment_timing(Some(100), switched(200), Some(200), None).state_changed_in_window);
    assert!(!experiment_timing(Some(100), switched(200), None, Some(150)).state_changed_in_window);

    let inexact = ExperimentSwitchTime {
        running: true,
        switched_on: None,
        switched_on_by: Some(200),
    };
    let timing = experiment_timing(None, inexact, None, None);
    assert_eq!((timing.first_launch_epoch_s, timing.switched_on_epoch_s), (None, None));
    assert!(!timing.state_changed_in_window);
}

#[test]
fn small_samples_show_values_without_a_verdict() {
    let mut families = arm(TREATMENT, GATE - 1, GATE - 1, 100);
    families.extend(arm(CONTROL, GATE, 0, 1_000));
    let (readout, whole) = read(&families, &options());

    assert!(whole.is_none());
    assert_eq!(readout.population, Population::AllFamilies);
    let merge = metric(&readout, "merge_rate");
    assert_eq!((merge.treatment, merge.control), (Some(1.0), Some(0.0)));
    assert_eq!(merge.verdict, Verdict::NotEnoughData);
    assert_eq!((merge.difference, merge.interval_low), (None, None));
    assert!(merge.reason.as_deref().unwrap().contains("needs"));
}

#[test]
fn equal_arms_are_not_a_difference_and_separated_arms_are() {
    let mut equal = arm(TREATMENT, 30, 30, 1_000);
    equal.extend(arm(CONTROL, 30, 30, 1_000));
    let (readout, _) = read(&equal, &options());
    for id in [
        "merge_rate",
        "tokens_per_merged_family",
        "revisions_per_family",
        "time_to_merge",
    ] {
        assert_eq!(metric(&readout, id).verdict, Verdict::NoClearDifference, "{id}");
    }

    let mut separated = arm(TREATMENT, 30, 30, 100);
    separated.extend(arm(CONTROL, 30, 5, 10_000));
    // The token gate counts merged families, so merge enough controls.
    for family in separated.iter_mut().skip(30).take(GATE) {
        family.merged = true;
    }
    let (readout, _) = read(&separated, &options());
    for id in ["merge_rate", "tokens_per_merged_family"] {
        let estimate = metric(&readout, id);
        assert_eq!(estimate.verdict, Verdict::TreatmentBetter, "{id}");
        let (low, high) = (estimate.interval_low.unwrap(), estimate.interval_high.unwrap());
        let difference = estimate.difference.unwrap();
        assert!(
            low <= difference && difference <= high,
            "{id}: {low} {difference} {high}"
        );
    }
}

#[test]
fn missing_token_and_cost_measurements_withhold_the_comparison() {
    let mut families = arm(TREATMENT, 30, 30, 100);
    families.extend(arm(CONTROL, 30, 30, 10_000));
    families.push(family(TREATMENT, 99, true, None));
    let (readout, _) = read(&families, &options());

    let tokens = metric(&readout, "tokens_per_merged_family");
    assert_eq!(tokens.verdict, Verdict::NoClearDifference);
    assert!(tokens.reason.as_deref().unwrap().contains("unmeasured"));
    // "model" has no price, so neither arm has an estimate to compare.
    let cost = metric(&readout, "cost_per_merged_family");
    assert_eq!(cost.verdict, Verdict::NotEnoughData);
    assert_eq!(cost.difference, None);
    assert!(cost.reason.is_some());
}

#[test]
fn a_qualifying_condition_headlines_qualifying_families_and_keeps_the_rest_second() {
    let mut families = arm(TREATMENT, 20, 20, 100);
    families.extend(arm(CONTROL, 20, 20, 100));
    // Three treatment families matched, one recorded no answer, and the rest
    // were evaluated and did not match.
    for (i, family) in families.iter_mut().enumerate() {
        if i == 3 {
            continue;
        }
        let run_id = family.runs[0].run_id.clone();
        let matched = if i < 3 { vec!["alpha".to_owned()] } else { Vec::new() };
        family.run_experiment_matches.insert(run_id, matched);
    }
    // A family with no run in the stage is untouched by the experiment.
    let mut untouched = family(CONTROL, 99, false, None);
    untouched.runs.clear();
    families.push(untouched);

    let options = ExperimentOutcomesOptions {
        has_run_predicate: true,
        ..options()
    };
    let (headline, whole) = read(&families, &options);
    assert_eq!(headline.population, Population::QualifyingFamilies);
    assert_eq!((headline.treatment_families, headline.control_families), (3, 0));
    assert_eq!(headline.unknown_qualification_families, 1);
    let whole = whole.unwrap();
    assert_eq!(whole.population, Population::AllFamilies);
    assert_eq!((whole.treatment_families, whole.control_families), (20, 21));
}
