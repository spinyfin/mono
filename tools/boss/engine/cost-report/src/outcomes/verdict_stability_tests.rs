use super::*;
use boss_engine_storage_values::{CostRunRecord, RecordedLaunchArm};

fn run(id: String, tokens: i64) -> CostRunRecord {
    CostRunRecord::builder()
        .run_id(id)
        .execution_id("review")
        .work_item_id("family")
        .execution_kind("pr_review")
        .execution_status("completed")
        .run_status("completed")
        .created_at_epoch_s(100)
        .finished_at_epoch_s(101)
        .pipeline_stage("post_merge_review")
        .driver("claude")
        .input_tokens(tokens)
        .output_tokens(0)
        .cache_creation_tokens(0)
        .cache_read_tokens(0)
        .build()
}

fn family(arm: &str, i: usize) -> FamilyOutcomeRecord {
    let offset = if arm == TREATMENT { 1_000_000 } else { 2_000_000 };
    FamilyOutcomeRecord::builder()
        .family_root(format!("{arm}-{i}"))
        .first_driver("claude")
        .launch_arms(vec![RecordedLaunchArm::Arm(arm.into())])
        .merged(true)
        .revisions(0)
        .review_batches(0)
        .findings(0)
        .followups(0)
        .runs(Vec::new())
        .post_merge_runs(vec![run(format!("{arm}-{i}"), offset + i as i64 * 101)])
        .build()
}

fn families() -> Vec<FamilyOutcomeRecord> {
    [TREATMENT, CONTROL]
        .into_iter()
        .flat_map(|arm| (0..30).map(move |i| family(arm, i)))
        .collect()
}

fn options() -> ExperimentOutcomesOptions<'static> {
    ExperimentOutcomesOptions {
        experiment: Some("post_merge_review_sonnet"),
        primary_stage: Some("post_merge_review"),
        since_epoch_s: Some(0),
        until_epoch_s: Some(1_000),
        ..Default::default()
    }
}

fn verdict(families: &[FamilyOutcomeRecord], options: &ExperimentOutcomesOptions<'_>) -> ExperimentVerdict {
    super::super::build_experiment_outcomes_with_options(families, options)
        .health
        .unwrap()
        .overall
        .verdict
        .unwrap()
}

#[test]
fn live_capture_cannot_flip_a_completed_sample_and_rollback_reproduces_the_flip() {
    let mut families = families();
    let options = options();
    let baseline = verdict(&families, &options);
    assert_eq!(baseline.state, ExperimentVerdictState::Promising);
    let mut live = run("live".into(), 10_000_000);
    // Dispatch has finished, but the worker is still running. Neither the
    // run's completed status nor its finished_at means its tokens are final.
    live.execution_status = "running".into();
    live.input_tokens = None;
    live.output_tokens = None;
    live.cache_creation_tokens = None;
    live.cache_read_tokens = None;
    families[0].post_merge_runs.push(live);
    assert_eq!(verdict(&families, &options), baseline);
    let legacy = ExperimentOutcomesOptions {
        legacy_live_verdict: true,
        ..options.clone()
    };
    assert_eq!(
        verdict(&families, &legacy).state,
        ExperimentVerdictState::NoClearDifference
    );
    for status in ["running", "waiting_human", "waiting_review", "waiting_merge"] {
        let live = families[0].post_merge_runs.last_mut().unwrap();
        live.execution_status = status.into();
        live.input_tokens = Some(10_000_000);
        live.output_tokens = Some(0);
        live.cache_creation_tokens = Some(0);
        live.cache_read_tokens = Some(0);
        assert_eq!(verdict(&families, &options), baseline);
    }
    families[0].post_merge_runs.last_mut().unwrap().execution_status = "completed".into();
    let completed = verdict(&families, &options);
    assert_ne!(completed.interval_high, baseline.interval_high);
    assert!(completed.treatment.unwrap() > baseline.treatment.unwrap());
}

#[test]
fn live_only_families_do_not_change_verdict_ratio_but_remain_in_sample_health() {
    let mut families = families();
    let options = options();
    let baseline = verdict(&families, &options);
    for i in 30..130 {
        let mut live = family(TREATMENT, i);
        live.post_merge_runs[0].execution_status = "running".into();
        families.push(live);
    }
    let report = super::super::build_experiment_outcomes_with_options(&families, &options);
    let health = report.health.unwrap().overall;
    assert!(health.sample_ratio.warning);
    assert_eq!(health.verdict.unwrap(), baseline);
    // Once those executions settle, their imbalance is a verdict diagnostic
    // distinct from the all-enrolments randomization check.
    for family in &mut families {
        family.post_merge_runs[0].execution_status = "completed".into();
    }
    let completed = verdict(&families, &options);
    assert_eq!(completed.state, ExperimentVerdictState::NoClearDifference);
    assert!(completed.detail.contains("Completed-sample arm imbalance"));
}

#[test]
fn repeated_and_reordered_full_window_computations_have_identical_verdict_and_interval() {
    let mut families = families();
    // More observations than the usage reply cap; no capped rows enter the
    // outcomes builder. Unequal family weights exercise the ratio variance.
    for family in &mut families {
        for i in 1..101 {
            let mut extra = family.post_merge_runs[0].clone();
            extra.run_id = format!("{}-{i}", extra.run_id);
            extra.input_tokens = extra.input_tokens.map(|tokens| tokens + i * 37);
            family.post_merge_runs.push(extra);
        }
    }
    families[0].post_merge_runs.pop();
    let options = options();
    let baseline = verdict(&families, &options);
    assert_eq!(baseline.state, ExperimentVerdictState::Promising);
    for _ in 0..100 {
        assert_eq!(verdict(&families, &options), baseline);
        families.rotate_left(7);
        for family in &mut families {
            family.post_merge_runs.reverse();
        }
    }
    // Even the oldest observation contributes, independently of a reply cap.
    families[0].post_merge_runs[0].input_tokens = Some(1_000_000_000);
    assert_ne!(verdict(&families, &options).interval_high, baseline.interval_high);
}

#[test]
fn terminal_failures_and_missing_final_measurements_are_not_hidden() {
    let mut families = families();
    let options = options();
    let baseline = verdict(&families, &options);
    for status in ["failed", "cancelled", "abandoned", "orphaned"] {
        families[0].post_merge_runs[0].execution_status = status.into();
        assert_eq!(verdict(&families, &options), baseline);
    }
    families[0].post_merge_runs[0].output_tokens = None;
    let incomplete = verdict(&families, &options);
    assert_eq!(incomplete.state, ExperimentVerdictState::NoClearDifference);
    assert!(incomplete.detail.contains("partially measured"));
}

#[test]
fn family_total_waits_for_all_contributing_executions_to_settle() {
    let mut families = families();
    for family in &mut families {
        family.runs = std::mem::take(&mut family.post_merge_runs);
        for run in &mut family.runs {
            run.pipeline_stage = Some("filed_work".into());
        }
    }
    let options = ExperimentOutcomesOptions {
        primary_stage: Some("filed_work"),
        ..options()
    };
    families[0].runs[0].execution_status = "running".into();
    let baseline = verdict(&families, &options);
    assert_eq!(baseline.treatment_measured_families, 29);
    families[0].runs[0].input_tokens = Some(900_000_000);
    assert_eq!(verdict(&families, &options), baseline);
    families[0].runs[0].execution_status = "completed".into();
    let completed = verdict(&families, &options);
    assert_eq!(completed.treatment_measured_families, 30);
    assert_ne!(completed.interval_high, baseline.interval_high);
}
