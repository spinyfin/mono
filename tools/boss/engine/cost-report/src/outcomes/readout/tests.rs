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
    let zero = tokens.map(|_| 0);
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
        .maybe_output_tokens(zero)
        .maybe_cache_creation_tokens(zero)
        .maybe_cache_read_tokens(zero)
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
}

#[test]
fn partial_token_class_coverage_holds_back_the_tokens_verdict_while_keeping_estimates() {
    let mut families = arm(TREATMENT, 30, 30, 100);
    families.extend(arm(CONTROL, 30, 30, 10_000));
    families[0].runs[0].driver = Some("claude".to_owned());
    families[0].runs[0].cache_read_tokens = None;

    let (readout, _) = read(&families, &options());
    let tokens = metric(&readout, "tokens_per_merged_family");
    assert_eq!(tokens.verdict, Verdict::NoClearDifference);
    assert!(tokens.treatment.is_some());
    assert!(tokens.control.is_some());
    assert!(tokens.difference.is_some());
    assert!(
        tokens
            .reason
            .as_deref()
            .unwrap()
            .contains("incomplete token-class coverage"),
        "reason={:?}",
        tokens.reason
    );
}

#[test]
fn different_reported_token_classes_across_arms_hold_back_the_tokens_verdict() {
    let mut families = arm(TREATMENT, 30, 30, 100);
    for family in &mut families {
        family.runs[0].driver = Some("codex".to_owned());
        family.runs[0].cache_creation_tokens = None;
    }
    let mut control = arm(CONTROL, 30, 30, 10_000);
    for family in &mut control {
        family.runs[0].driver = Some("claude".to_owned());
    }
    families.extend(control);

    let (readout, _) = read(&families, &options());
    let tokens = metric(&readout, "tokens_per_merged_family");
    assert_eq!(tokens.verdict, Verdict::NoClearDifference);
    assert!(tokens.treatment.is_some());
    assert!(tokens.control.is_some());
    assert!(
        tokens
            .reason
            .as_deref()
            .unwrap()
            .contains("arms report different token classes"),
        "reason={:?}",
        tokens.reason
    );

    // When both arms use codex (cache_creation exempt and present sets match),
    // the readout reports the clear separation.
    for family in &mut families {
        family.runs[0].driver = Some("codex".to_owned());
        family.runs[0].cache_creation_tokens = None;
    }
    let (readout, _) = read(&families, &options());
    let tokens = metric(&readout, "tokens_per_merged_family");
    assert_eq!(tokens.verdict, Verdict::TreatmentBetter);
    assert_eq!(tokens.reason, None);
}

/// A merged family on a priced model, with all four token classes.
fn priced_family(arm: &str, index: usize, tokens: i64) -> FamilyOutcomeRecord {
    let mut family = family(arm, index, true, Some(tokens));
    let run = &mut family.runs[0];
    run.driver = Some("claude".to_owned());
    run.model = Some("claude-sonnet-5-5".to_owned());
    run.output_tokens = Some(tokens);
    run.cache_creation_tokens = Some(0);
    run.cache_read_tokens = Some(0);
    family
}

#[test]
fn an_unpriced_share_above_the_cap_withholds_a_cost_comparison_that_clears_the_gate() {
    let mut families: Vec<_> = (0..30).map(|i| priced_family(TREATMENT, i, 1_000)).collect();
    families.extend((0..30).map(|i| priced_family(CONTROL, i, 100_000)));
    let (readout, _) = read(&families, &options());
    let cost = metric(&readout, "cost_per_merged_family");
    assert_eq!(cost.verdict, Verdict::TreatmentBetter);
    assert!(cost.difference.is_some());

    // "model" has no price.
    families.extend((30..33).map(|i| family(TREATMENT, i, true, Some(1_000))));
    let (readout, _) = read(&families, &options());
    let cost = metric(&readout, "cost_per_merged_family");
    assert_eq!((cost.treatment_n, cost.control_n), (30, 30));
    assert_eq!(cost.verdict, Verdict::NotEnoughData);
    assert_eq!(
        (cost.difference, cost.interval_low, cost.interval_high),
        (None, None, None)
    );
    assert!(cost.reason.as_deref().unwrap().contains("unpriced"));
}

#[test]
fn a_family_with_a_live_execution_adds_no_tokens_or_cost() {
    let mut families = Vec::new();
    for (name, tokens) in [(TREATMENT, 1_000), (CONTROL, 100_000)] {
        families.extend((0..GATE).map(|i| priced_family(name, i, tokens)));
        families.last_mut().unwrap().runs[0].execution_status = "running".to_owned();
    }
    let (readout, _) = read(&families, &options());
    for id in ["tokens_per_merged_family", "cost_per_merged_family"] {
        let estimate = metric(&readout, id);
        assert_eq!(
            (estimate.treatment_n, estimate.control_n),
            (GATE as u64 - 1, GATE as u64 - 1),
            "{id}"
        );
        assert_eq!(estimate.verdict, Verdict::NotEnoughData, "{id}");
        assert_eq!(estimate.difference, None, "{id}");
    }

    let legacy = ExperimentOutcomesOptions {
        legacy_live_verdict: true,
        ..options()
    };
    let (readout, _) = read(&families, &legacy);
    assert_eq!(metric(&readout, "tokens_per_merged_family").treatment_n, GATE as u64);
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

#[test]
fn ci_release_readout_includes_whole_family_cost_slot_time_and_quality() {
    let mut families = arm(TREATMENT, 20, 20, 1000);
    families.extend(arm(CONTROL, 20, 20, 1000));
    for (index, family) in families.iter_mut().enumerate() {
        let seconds = if index < 20 { 60 } else { 600 };
        family.merged_at_epoch_s = Some(1000);
        family.first_ci = Some(index != 0);
        family.ci_fix_loops = u64::from(index == 0);
        family.runs[0].started_at_epoch_s = Some(0);
        family.runs[0].finished_at_epoch_s = Some(seconds);
    }
    let options = ExperimentOutcomesOptions {
        experiment: Some("free_workers_during_ci_v1"),
        ..options()
    };
    let (readout, _) = read(&families, &options);
    let slots = metric(&readout, "worker_slot_seconds_per_merged_family");
    assert_eq!((slots.treatment, slots.control), (Some(60.0), Some(600.0)));
    assert_eq!(slots.verdict, Verdict::TreatmentBetter);
    assert_eq!(metric(&readout, "ci_fix_runs_per_family").treatment, Some(0.05));
    assert_eq!(metric(&readout, "first_ci_pass_rate").treatment, Some(0.95));
    assert_eq!(metric(&readout, "closed_unmerged_rate").treatment, Some(0.0));
    assert!(
        metric(&readout, "mean_cost_per_merged_family")
            .estimand
            .contains("all revisions and CI fixes")
    );
}

fn kiro_only_family(arm: &str, index: usize) -> FamilyOutcomeRecord {
    let mut family = family(arm, index, true, None);
    family.first_driver = Some(boss_protocol::DRIVER_SLUG_KIRO.into());
    family.runs[0].driver = Some(boss_protocol::DRIVER_SLUG_KIRO.into());
    family
}

fn mixed_kiro_family(arm: &str, index: usize, tokens: i64) -> FamilyOutcomeRecord {
    let mut family = priced_family(arm, index, tokens);
    family.first_driver = Some("claude".into());
    let mut kiro = family.runs[0].clone();
    kiro.run_id = format!("{arm}-{index}-kiro");
    kiro.execution_id = format!("exec-{arm}-{index}-kiro");
    kiro.driver = Some(boss_protocol::DRIVER_SLUG_KIRO.into());
    kiro.model = None;
    kiro.input_tokens = None;
    kiro.output_tokens = None;
    kiro.cache_creation_tokens = None;
    kiro.cache_read_tokens = None;
    family.runs.push(kiro);
    family
}

#[test]
fn adding_merged_kiro_only_and_mixed_families_leaves_the_token_readout_unchanged() {
    let mut base = arm(TREATMENT, 30, 30, 100);
    base.extend(arm(CONTROL, 30, 30, 10_000));
    let (base_readout, _) = read(&base, &options());
    let base_tokens = metric(&base_readout, "tokens_per_merged_family").clone();

    let mut with_kiro = base.clone();
    with_kiro.push(kiro_only_family(TREATMENT, 90));
    with_kiro.push(mixed_kiro_family(TREATMENT, 91, 9_000_000));
    let (kiro_readout, _) = read(&with_kiro, &options());
    let kiro_tokens = metric(&kiro_readout, "tokens_per_merged_family");

    assert_eq!(kiro_tokens.treatment, base_tokens.treatment);
    assert_eq!(kiro_tokens.control, base_tokens.control);
    assert_eq!(kiro_tokens.difference, base_tokens.difference);
    assert_eq!(kiro_tokens.interval_low, base_tokens.interval_low);
    assert_eq!(kiro_tokens.interval_high, base_tokens.interval_high);
    assert_eq!(kiro_tokens.verdict, base_tokens.verdict);
    assert_eq!(kiro_tokens.reason, base_tokens.reason);
    assert_eq!(kiro_tokens.treatment_n, base_tokens.treatment_n);
    assert_eq!(kiro_tokens.control_n, base_tokens.control_n);
}

#[test]
fn post_merge_kiro_review_keeps_pre_merge_token_readout_samples() {
    let mut families = arm(TREATMENT, GATE, GATE, 100);
    families.extend(arm(CONTROL, GATE, GATE, 10_000));
    let mut options = options();
    options.enrol_kiro = false;
    let (baseline, _) = read(&families, &options);
    for family in &mut families {
        family.first_driver = Some("claude".into());
        let mut review = family.runs[0].clone();
        review.driver = Some("kiro".into());
        review.pipeline_stage = Some("post_merge_review".into());
        review.input_tokens = None;
        family.post_merge_runs.push(review);
    }
    let (with_reviews, _) = read(&families, &options);
    let tokens = metric(&with_reviews, "tokens_per_merged_family");
    assert_eq!(tokens.treatment_n, GATE as u64);
    assert_eq!(tokens.control_n, GATE as u64);
    assert_eq!(tokens, metric(&baseline, "tokens_per_merged_family"));
}
