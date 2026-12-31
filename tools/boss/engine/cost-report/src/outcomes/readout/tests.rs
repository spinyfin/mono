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

fn tokens_row(families: &[FamilyOutcomeRecord], options: &ExperimentOutcomesOptions<'_>) -> ExperimentMetricEstimate {
    let (readout, _) = read(families, options);
    metric(&readout, "tokens_per_merged_family").clone()
}

fn legacy() -> ExperimentOutcomesOptions<'static> {
    ExperimentOutcomesOptions {
        legacy_verdict_rules: true,
        ..options()
    }
}

#[test]
fn unmeasured_families_hold_the_tokens_row_only_above_five_percent() {
    let mut families = arm(TREATMENT, 30, 30, 100);
    families.extend(arm(CONTROL, 30, 30, 10_000));
    families.push(family(TREATMENT, 98, true, None));

    let tolerated = tokens_row(&families, &options());
    assert_eq!(tolerated.verdict, Verdict::TreatmentBetter);
    assert_eq!(
        tolerated.reason.as_deref(),
        Some("Left out for missing or partial token data: 1 of 31 treatment and 0 of 30 control families.")
    );
    let old = tokens_row(&families, &legacy());
    assert_eq!(old.verdict, Verdict::NoClearDifference);
    assert!(old.reason.as_deref().unwrap().contains("unmeasured"));

    families.push(family(TREATMENT, 99, true, None));
    let held = tokens_row(&families, &options());
    assert_eq!(held.verdict, Verdict::CannotTell);
    assert!(held.difference.is_some() && held.interval_low.is_some());
    assert!(
        held.reason.as_deref().unwrap().contains("for 2 of 32 treatment"),
        "reason={:?}",
        held.reason
    );
}

#[test]
fn partly_measured_families_hold_the_tokens_row_only_above_five_percent() {
    let mut families = arm(TREATMENT, 30, 30, 100);
    families.extend(arm(CONTROL, 30, 30, 10_000));
    for family in &mut families[..2] {
        family.runs[0].driver = Some("claude".to_owned());
    }
    families[0].runs[0].cache_read_tokens = None;

    let tolerated = tokens_row(&families, &options());
    assert_eq!(tolerated.verdict, Verdict::TreatmentBetter);
    assert_eq!(tolerated.treatment_n, 29);
    let old = tokens_row(&families, &legacy());
    assert_eq!(old.verdict, Verdict::NoClearDifference);
    assert!(
        old.reason
            .as_deref()
            .unwrap()
            .contains("incomplete token-class coverage")
    );
    assert!(old.difference.is_some());

    families[1].runs[0].cache_read_tokens = None;
    // Keep both arms above the gate once two families are left out.
    families.extend((30..32).map(|i| family(TREATMENT, i, true, Some(100))));
    families.push(family(TREATMENT, 32, true, None));
    let held = tokens_row(&families, &options());
    assert_eq!(held.verdict, Verdict::CannotTell, "reason={:?}", held.reason);
}

/// 30 families an arm on the two drivers. Only Claude reports cache writes.
fn driver_arms(treatment_driver: &str, control_driver: &str) -> Vec<FamilyOutcomeRecord> {
    let mut families = arm(TREATMENT, 30, 30, 100);
    families.extend(arm(CONTROL, 30, 30, 10_000));
    for (index, family) in families.iter_mut().enumerate() {
        let driver = if index < 30 { treatment_driver } else { control_driver };
        family.runs[0].driver = Some(driver.to_owned());
        family.runs[0].cache_creation_tokens = (driver == "claude").then_some(500);
    }
    families
}

#[test]
fn differing_cache_write_reporting_compares_what_both_arms_count() {
    // Codex counts its writes inside input, so every token is compared.
    let inside_input = driver_arms("codex", "claude");
    let row = tokens_row(&inside_input, &options());
    assert_eq!(row.verdict, Verdict::TreatmentBetter);
    assert!(row.reason.as_deref().unwrap().contains("already includes them"));
    let old = tokens_row(&inside_input, &legacy());
    assert_eq!(old.verdict, Verdict::NoClearDifference);
    assert!(
        old.reason
            .as_deref()
            .unwrap()
            .contains("arms report different token classes")
    );

    // Writes recorded nowhere for one arm come out of the other too.
    let nowhere = driver_arms("claude", boss_protocol::DRIVER_SLUG_AGY_3P);
    let row = tokens_row(&nowhere, &options());
    assert_eq!(row.verdict, Verdict::TreatmentBetter);
    assert_eq!(row.treatment, Some(114.5));
    assert!(
        row.reason
            .as_deref()
            .unwrap()
            .starts_with("Cache writes are left out of both arms")
    );

    let neither = driver_arms("codex", boss_protocol::DRIVER_SLUG_AGY_3P);
    let row = tokens_row(&neither, &options());
    assert_eq!(row.verdict, Verdict::CannotTell);
    assert!(row.reason.as_deref().unwrap().contains("cannot be taken out of both"));

    for placeholder in [Some(0), None] {
        let mut families = driver_arms("codex", boss_protocol::DRIVER_SLUG_AGY_3P);
        for family in &mut families {
            if family.runs[0].driver.as_deref() == Some("codex") {
                family.runs[0].cache_creation_tokens = placeholder;
            }
        }
        let row = tokens_row(&families, &options());
        assert_eq!(row.verdict, Verdict::CannotTell, "{placeholder:?}");
        assert!(
            !row.reason
                .as_deref()
                .unwrap_or("")
                .starts_with("Cache writes are left out of both arms"),
            "{placeholder:?} {:?}",
            row.reason
        );
    }

    // Alike on both sides: nothing to say.
    let row = tokens_row(&driver_arms("codex", "codex"), &options());
    assert_eq!(row.verdict, Verdict::TreatmentBetter);
    assert_eq!(row.reason, None);
}

/// Each treatment family has `unrecorded_per_family` agy-3p runs that omit
/// writes; the rest are Codex with writes already in input. Control is Claude
/// reporting the same true total, writes separate.
fn omitted_write_families(
    n_families: usize,
    runs_per_family: usize,
    unrecorded_per_family: usize,
) -> Vec<FamilyOutcomeRecord> {
    let mut families = Vec::new();
    for i in 0..n_families {
        let bump = (i % 5) as i64;
        let mut runs = Vec::new();
        for r in 0..runs_per_family {
            let mut family = family(TREATMENT, i * runs_per_family + r, true, Some(200 + bump));
            let run = &mut family.runs[0];
            if r < unrecorded_per_family {
                run.driver = Some(boss_protocol::DRIVER_SLUG_AGY_3P.to_owned());
                run.input_tokens = Some(100 + bump);
                run.cache_creation_tokens = None;
            } else {
                run.driver = Some("codex".to_owned());
                run.input_tokens = Some(200 + bump);
                run.cache_creation_tokens = None;
            }
            runs.push(family.runs.remove(0));
        }
        families.push(
            FamilyOutcomeRecord::builder()
                .family_root(format!("t-{i}"))
                .launch_arms(vec![RecordedLaunchArm::Arm(TREATMENT.to_owned())])
                .merged(true)
                .revisions(1)
                .review_batches(0)
                .findings(0)
                .followups(0)
                .opened_at_epoch_s(0)
                .merged_at_epoch_s(100)
                .runs(runs)
                .build(),
        );
    }
    for i in 0..n_families {
        let bump = (i % 5) as i64;
        let mut runs = Vec::new();
        for r in 0..runs_per_family {
            let mut family = family(CONTROL, i * runs_per_family + r, true, Some(200 + bump));
            let run = &mut family.runs[0];
            run.driver = Some("claude".to_owned());
            run.input_tokens = Some(100 + bump);
            run.cache_creation_tokens = Some(100);
            runs.push(family.runs.remove(0));
        }
        families.push(
            FamilyOutcomeRecord::builder()
                .family_root(format!("c-{i}"))
                .launch_arms(vec![RecordedLaunchArm::Arm(CONTROL.to_owned())])
                .merged(true)
                .revisions(1)
                .review_batches(0)
                .findings(0)
                .followups(0)
                .opened_at_epoch_s(0)
                .merged_at_epoch_s(100)
                .runs(runs)
                .build(),
        );
    }
    families
}

#[test]
fn omitted_writes_within_five_percent_cannot_make_a_better_tokens_row() {
    // 20 runs → 5% unrecorded; 25 runs → 4%. Every family is shifted by the
    // omitted writes, so the median moves with the mean.
    for (runs, unrecorded) in [(20, 1), (25, 1)] {
        let row = tokens_row(&omitted_write_families(80, runs, unrecorded), &options());
        assert_eq!(row.verdict, Verdict::CannotTell, "runs={runs} unrecorded={unrecorded}");
        assert!(
            row.reason.as_deref().unwrap().contains("omit cache writes")
                || row.reason.as_deref().unwrap().contains("cannot be taken out of both"),
            "runs={runs} {:?}",
            row.reason
        );
        assert!(row.interval_high.unwrap() < 0.0, "{row:?}");
    }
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
