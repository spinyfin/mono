use super::*;
use boss_engine_storage_values::CostRunRecord;

mod compact_build;

fn run(tokens: Option<i64>) -> CostRunRecord {
    CostRunRecord::builder()
        .run_id("run")
        .execution_id("execution")
        .work_item_id("item")
        .execution_kind("task_implementation")
        .execution_status("completed")
        .run_status("completed")
        .created_at_epoch_s(1)
        .model("model")
        .maybe_input_tokens(tokens)
        .build()
}

/// A merged family that recorded `arms` at its launches, with one run.
fn family(arms: &[RecordedLaunchArm]) -> FamilyOutcomeRecord {
    FamilyOutcomeRecord::builder()
        .family_root("root")
        .launch_arms(arms.to_vec())
        .merged(true)
        .revisions(0)
        .review_batches(0)
        .findings(0)
        .followups(0)
        .runs(vec![run(Some(100))])
        .build()
}

#[test]
fn unpublished_and_deleted_families_are_diagnosed_without_entering_arms() {
    let mut unpublished = family(&[arm_val(TREATMENT)]);
    unpublished.exclusion = Some("no_pr".into());
    unpublished.first_driver = Some("claude".into());
    let mut deleted = family(&[arm_val(CONTROL)]);
    deleted.exclusion = Some("deleted".into());
    deleted.first_driver = Some("claude".into());
    let report = build_experiment_outcomes(Some("alpha"), &[unpublished, deleted]);
    assert!(report.arms.iter().all(|arm| arm.outcomes.families == 0));
    assert!(!report.comparable);
    assert!(
        report
            .notes
            .iter()
            .any(|note| note.contains("no_pr, arm=treatment, first_driver=claude: 1"))
    );
    assert!(
        report
            .notes
            .iter()
            .any(|note| note.contains("deleted, arm=control, first_driver=claude: 1"))
    );
}

fn arm_val(name: &str) -> RecordedLaunchArm {
    RecordedLaunchArm::Arm(name.to_owned())
}

fn arm<'a>(outcomes: &'a ExperimentOutcomes, name: &str) -> &'a ArmOutcomes {
    outcomes.arms.iter().find(|arm| arm.arm == name).unwrap()
}

#[test]
fn retired_prompt_placement_retries_leave_the_old_comparison() {
    use boss_feature_flags::{ExperimentArm, ExperimentArmSet, FeatureFlagsStore, TERSE_WORKER_OUTPUT_EXPERIMENT};
    let tmp = tempfile::TempDir::new().unwrap();
    let flags = FeatureFlagsStore::new(tmp.path().join("flags.toml"));
    flags.load().unwrap();
    let completed: ExperimentArmSet = [(TERSE_WORKER_OUTPUT_EXPERIMENT, ExperimentArm::Treatment)]
        .into_iter()
        .collect();
    let mut retry = completed.clone();
    flags.stop_experiments_not_running(&mut retry);
    let outcomes = build_experiment_outcomes(
        Some(TERSE_WORKER_OUTPUT_EXPERIMENT),
        &[
            family(&[arm_val(completed.get(TERSE_WORKER_OUTPUT_EXPERIMENT).unwrap().as_str())]),
            family(&[arm_val(retry.get(TERSE_WORKER_OUTPUT_EXPERIMENT).unwrap().as_str())]),
        ],
    );
    assert_eq!(outcomes.stopped_families, 1);
    assert_eq!(arm(&outcomes, "treatment").outcomes.families, 1);
    assert_eq!(arm(&outcomes, "control").outcomes.families, 0);
}

#[test]
fn a_family_enrols_in_the_arm_every_launch_recorded() {
    let outcomes = build_experiment_outcomes(
        Some("alpha"),
        &[
            family(&[arm_val("treatment")]),
            family(&[arm_val("treatment"), arm_val("treatment"), arm_val("treatment")]),
            family(&[arm_val("control"), arm_val("control")]),
        ],
    );
    assert_eq!(outcomes.experiment.as_deref(), Some("alpha"));
    assert_eq!(arm(&outcomes, "treatment").outcomes.families, 2);
    assert_eq!(arm(&outcomes, "control").outcomes.families, 1);
    assert_eq!(
        (
            outcomes.mixed_families,
            outcomes.stopped_families,
            outcomes.not_enrolled_families,
            outcomes.not_recorded_families,
        ),
        (0, 0, 0, 0)
    );
}

#[test]
fn both_arms_are_present_and_empty_reads_as_zero_not_missing() {
    let outcomes = build_experiment_outcomes(Some("alpha"), &[]);
    let names: Vec<_> = outcomes.arms.iter().map(|arm| arm.arm.as_str()).collect();
    assert_eq!(names, ["treatment", "control"]);
    let treatment = &arm(&outcomes, "treatment").outcomes;
    assert_eq!(treatment.families, 0);
    assert_eq!(treatment.merge_rate, None);
    assert_eq!(treatment.first_attempt_ci_pass_rate, None);
    assert_eq!(treatment.ci_fix_loops_per_family, None);
    assert_eq!(treatment.median_ci_fix_loops_per_family, None);
    assert_eq!(treatment.median_time_to_merge_secs, None);
    assert_eq!(treatment.revisions_per_family, None);
    assert_eq!(treatment.revisions_per_merged_pr, None);
    assert_eq!(treatment.tokens_per_merged_family, None);
    assert!(arm(&outcomes, "treatment").by_driver.is_empty());
    assert!(!outcomes.comparable);
    assert_eq!(outcomes.min_comparable_families, MIN_COMPARABLE_FAMILIES_PER_ARM);
    assert_eq!(
        outcomes.not_comparable_reason.as_deref(),
        Some("treatment has 0 families and control has 0 families; need 15 per arm")
    );
    assert!(outcomes.deltas.is_none());
}

#[test]
fn not_enrolled_and_not_recorded_families_are_counted_distinctly() {
    let outcomes = build_experiment_outcomes(
        Some("alpha"),
        &[
            // Every launch recorded a valid arm set without the experiment.
            family(&[RecordedLaunchArm::NotEnrolled]),
            family(&[RecordedLaunchArm::NotEnrolled, RecordedLaunchArm::NotEnrolled]),
            // Missing/unreadable launch data (or mixed not_enrolled + not_recorded, or no launches).
            family(&[RecordedLaunchArm::NotRecorded]),
            family(&[RecordedLaunchArm::NotEnrolled, RecordedLaunchArm::NotRecorded]),
            family(&[]),
        ],
    );
    assert_eq!(arm(&outcomes, "treatment").outcomes.families, 0);
    assert_eq!(arm(&outcomes, "control").outcomes.families, 0);
    assert_eq!(
        (
            outcomes.mixed_families,
            outcomes.stopped_families,
            outcomes.not_enrolled_families,
            outcomes.not_recorded_families,
        ),
        (0, 0, 2, 3)
    );
}

#[test]
fn a_family_whose_launches_disagree_is_mixed_and_counted_not_compared() {
    let outcomes = build_experiment_outcomes(
        Some("alpha"),
        &[
            // The other arm at a later launch.
            family(&[arm_val("treatment"), arm_val("control")]),
            // A launch that recorded nothing for the experiment, before and after.
            family(&[RecordedLaunchArm::NotEnrolled, arm_val("treatment")]),
            family(&[arm_val("control"), RecordedLaunchArm::NotRecorded]),
            // An arm this build cannot compare.
            family(&[arm_val("holdout")]),
            family(&[arm_val("control")]),
        ],
    );
    assert_eq!(outcomes.mixed_families, 4);
    assert_eq!(outcomes.not_enrolled_families, 0);
    assert_eq!(outcomes.not_recorded_families, 0);
    assert_eq!(arm(&outcomes, "treatment").outcomes.families, 0);
    assert_eq!(arm(&outcomes, "control").outcomes.families, 1);
}

#[test]
fn any_stopped_execution_leaves_the_family_out_whichever_arm_it_held() {
    let outcomes = build_experiment_outcomes(
        Some("alpha"),
        &[
            family(&[arm_val("treatment"), arm_val("stopped")]),
            family(&[arm_val("stopped")]),
            family(&[arm_val("control"), arm_val("stopped"), arm_val("control")]),
            family(&[arm_val("treatment")]),
        ],
    );
    assert_eq!(outcomes.stopped_families, 3);
    assert_eq!(outcomes.mixed_families, 0);
    assert_eq!(arm(&outcomes, "treatment").outcomes.families, 1);
    assert_eq!(arm(&outcomes, "control").outcomes.families, 0);
}

#[test]
fn without_an_experiment_every_family_is_in_one_arm_and_none_is_excluded() {
    let outcomes = build_experiment_outcomes(
        None,
        &[
            family(&[]),
            family(&[arm_val("treatment"), arm_val("control")]),
            family(&[arm_val("stopped")]),
        ],
    );
    assert_eq!(outcomes.experiment, None);
    assert_eq!(outcomes.arms.len(), 1);
    assert_eq!(outcomes.arms[0].arm, ALL_FAMILIES_ARM);
    assert_eq!(outcomes.arms[0].outcomes.families, 3);
    assert_eq!(
        (
            outcomes.mixed_families,
            outcomes.stopped_families,
            outcomes.not_enrolled_families,
            outcomes.not_recorded_families,
        ),
        (0, 0, 0, 0)
    );
    assert!(!outcomes.comparable);
    assert_eq!(outcomes.not_comparable_reason, None);
    assert!(outcomes.deltas.is_none());
}

#[test]
fn families_split_by_the_driver_of_their_first_launch() {
    let on = |driver: Option<&str>, tokens| {
        let mut record = family(&[arm_val("treatment")]);
        record.first_driver = driver.map(str::to_owned);
        record.runs = vec![run(Some(tokens))];
        record
    };
    let outcomes = build_experiment_outcomes(
        Some("alpha"),
        &[
            on(Some("claude"), 100),
            on(Some("claude"), 300),
            on(Some("codex"), 50),
            on(None, 7),
        ],
    );
    let treatment = arm(&outcomes, "treatment");
    assert_eq!(treatment.outcomes.families, 4);
    let drivers: Vec<_> = treatment
        .by_driver
        .iter()
        .map(|row| {
            (
                row.driver.as_str(),
                row.outcomes.families,
                row.outcomes.tokens_per_merged_family,
            )
        })
        .collect();
    assert_eq!(
        drivers,
        [
            ("claude", 2, Some(200.0)),
            ("codex", 1, Some(50.0)),
            (UNKNOWN_DRIVER, 1, Some(7.0)),
        ]
    );
    // The arm figure is over every family, whatever its driver.
    assert_eq!(treatment.outcomes.tokens_per_merged_family, Some(114.25));
}

#[test]
fn per_driver_deltas_apply_the_comparability_gate_to_each_cohort() {
    let min = MIN_COMPARABLE_FAMILIES_PER_ARM as usize;
    let on = |arm: &str, driver: &str, merged: bool| {
        let mut record = family(&[arm_val(arm)]);
        record.first_driver = Some(driver.to_owned());
        record.merged = merged;
        record
    };
    let mut records = Vec::new();
    for i in 0..min {
        records.push(on("treatment", "claude", i < 12));
        records.push(on("control", "claude", i < 9));
    }
    // codex is far below the gate in treatment and absent from control.
    records.push(on("treatment", "codex", true));
    let outcomes = build_experiment_outcomes(Some("alpha"), &records);
    // The overall comparison is gated on all families; codex's thinness
    // must not borrow that comparability.
    assert!(outcomes.comparable);
    let drivers: Vec<_> = outcomes.by_driver.iter().map(|row| row.driver.as_str()).collect();
    assert_eq!(drivers, ["claude", "codex"]);
    let claude = &outcomes.by_driver[0];
    assert!(claude.comparable);
    assert_eq!(claude.not_comparable_reason, None);
    let merge_delta = claude
        .deltas
        .as_ref()
        .and_then(|d| d.merge_rate)
        .expect("claude merge delta");
    assert!((merge_delta - 0.2).abs() < 1e-9, "got {merge_delta}");
    let codex = &outcomes.by_driver[1];
    assert!(!codex.comparable);
    assert_eq!(
        codex.not_comparable_reason.as_deref(),
        Some("treatment has 1 family and control has 0 families; need 15 per arm")
    );
    assert!(codex.deltas.is_none());
    // No experiment, no per-driver comparison.
    assert!(build_experiment_outcomes(None, &records).by_driver.is_empty());
}

#[test]
fn rates_divide_by_their_own_denominators() {
    let mut open = family(&[arm_val("treatment")]);
    open.merged = false;
    open.runs = vec![];
    open.review_batches = 3;
    open.findings = 4;
    open.accepted_reviews = 3;
    open.first_ci = Some(false);
    open.ci_fix_loops = 4;
    open.revisions = 9; // counted in all-families revisions, not merged-only revisions
    let mut merged = family(&[arm_val("treatment")]);
    merged.revisions = 2;
    merged.ci_fix_loops = 1;
    merged.review_batches = 1;
    merged.findings = 2;
    merged.accepted_reviews = 2;
    merged.followups = 3;
    merged.first_ci = Some(true);
    merged.opened_at_epoch_s = Some(100);
    merged.merged_at_epoch_s = Some(700);
    let mut unobserved = family(&[arm_val("treatment")]);
    unobserved.followups = 1;
    unobserved.ci_fix_loops = 0;
    unobserved.opened_at_epoch_s = Some(200);
    unobserved.merged_at_epoch_s = Some(500);
    let outcomes = build_experiment_outcomes(Some("alpha"), &[open, merged, unobserved]);
    let treatment = &arm(&outcomes, "treatment").outcomes;
    assert_eq!(treatment.families, 3);
    assert_eq!(treatment.merged_families, 2);
    assert_eq!(treatment.merge_rate, Some(2.0 / 3.0));
    // CI: two observed, one pass; the unobserved family is not in the rate.
    assert_eq!(
        (treatment.ci_observed_families, treatment.first_attempt_ci_passes),
        (2, 1)
    );
    assert_eq!(treatment.first_attempt_ci_pass_rate, Some(0.5));
    // CI-fix loops: over every family (open + merged): [4, 1, 0] -> sum 5, mean 5/3, median 1.0.
    assert_eq!(treatment.ci_fix_loops, 5);
    assert_eq!(treatment.ci_fix_loops_per_family, Some(5.0 / 3.0));
    assert_eq!(treatment.median_ci_fix_loops_per_family, Some(1.0));
    // Median time to merge: over merged families with valid durations [600, 300] -> 450.0.
    assert_eq!(treatment.median_time_to_merge_secs, Some(450.0));
    // All-families revisions vs merged-only revisions stay distinct.
    assert_eq!(treatment.revisions, 11);
    assert_eq!(treatment.revisions_per_family, Some(11.0 / 3.0));
    assert_eq!(treatment.revisions_before_merge, 2);
    assert_eq!(treatment.revisions_per_merged_pr, Some(1.0));
    assert_eq!(treatment.post_merge_followups, 4);
    assert_eq!(treatment.post_merge_followups_per_merged_pr, Some(2.0));
    // Batches and findings: over every family, merged or not.
    assert_eq!(treatment.review_batches_per_pr, Some(4.0 / 3.0));
    assert_eq!(treatment.review_findings_per_pr, Some(2.0));
    assert_eq!(treatment.review_findings_per_review, Some(6.0 / 5.0));
}

#[test]
fn median_time_to_ready_covers_open_families_and_skips_missing_or_negative_durations() {
    let timed = |opened: Option<i64>, green: Option<i64>, merged: bool| {
        let mut record = family(&[arm_val("treatment")]);
        record.opened_at_epoch_s = opened;
        record.first_green_at_epoch_s = green;
        record.merged = merged;
        record
    };
    // Valid: 600 (merged), 120 (open), 0 (open) -> median 120. Negative skew
    // and families with no green CI or no start are left out.
    let outcomes = build_experiment_outcomes(
        Some("alpha"),
        &[
            timed(Some(100), Some(700), true),
            timed(Some(100), Some(220), false),
            timed(Some(100), Some(100), false),
            timed(Some(500), Some(100), true),
            timed(Some(100), None, true),
            timed(None, Some(500), true),
        ],
    );
    assert_eq!(
        arm(&outcomes, "treatment").outcomes.median_time_to_ready_secs,
        Some(120.0)
    );
    let outcomes = build_experiment_outcomes(Some("alpha"), &[timed(Some(1), None, true)]);
    assert_eq!(arm(&outcomes, "treatment").outcomes.median_time_to_ready_secs, None);
}

#[test]
fn median_time_to_merge_handles_odd_even_zero_and_skips_missing_or_negative_durations() {
    let timed = |opened: Option<i64>, merged_at: Option<i64>, merged: bool| {
        let mut record = family(&[arm_val("treatment")]);
        record.opened_at_epoch_s = opened;
        record.merged_at_epoch_s = merged_at;
        record.merged = merged;
        record
    };
    // Odd count (3 valid): 0, 120, 600 -> median 120.0. Open and negative-skew are excluded.
    let outcomes = build_experiment_outcomes(
        Some("alpha"),
        &[
            timed(Some(100), Some(100), true),  // 0s (valid)
            timed(Some(100), Some(700), true),  // 600s
            timed(Some(100), Some(220), true),  // 120s
            timed(Some(500), Some(100), true),  // negative skew (ignored)
            timed(None, Some(500), true),       // missing opened_at (ignored)
            timed(Some(100), Some(900), false), // open (ignored)
        ],
    );
    assert_eq!(
        arm(&outcomes, "treatment").outcomes.median_time_to_merge_secs,
        Some(120.0)
    );

    // Even count (2 valid): 100, 300 -> median 200.0.
    let outcomes = build_experiment_outcomes(
        Some("alpha"),
        &[timed(Some(10), Some(110), true), timed(Some(10), Some(310), true)],
    );
    assert_eq!(
        arm(&outcomes, "treatment").outcomes.median_time_to_merge_secs,
        Some(200.0)
    );

    // No valid durations -> None.
    let outcomes = build_experiment_outcomes(Some("alpha"), &[timed(Some(500), Some(100), true)]);
    assert_eq!(arm(&outcomes, "treatment").outcomes.median_time_to_merge_secs, None);
}

#[test]
fn ci_fix_loops_median_handles_even_count() {
    let with_loops = |loops: u64| {
        let mut record = family(&[arm_val("control")]);
        record.ci_fix_loops = loops;
        record
    };
    let outcomes = build_experiment_outcomes(
        Some("alpha"),
        &[with_loops(0), with_loops(1), with_loops(4), with_loops(9)],
    );
    let control = &arm(&outcomes, "control").outcomes;
    assert_eq!(control.ci_fix_loops, 14);
    assert_eq!(control.ci_fix_loops_per_family, Some(3.5));
    assert_eq!(control.median_ci_fix_loops_per_family, Some(2.5));
}

#[test]
fn not_comparable_reasons_name_the_short_arm_and_omit_deltas() {
    let min = MIN_COMPARABLE_FAMILIES_PER_ARM as usize;
    // Only treatment short (2 vs 15).
    let mut records: Vec<_> = (0..2).map(|_| family(&[arm_val("treatment")])).collect();
    records.extend((0..min).map(|_| family(&[arm_val("control")])));
    let outcomes = build_experiment_outcomes(Some("alpha"), &records);
    assert!(!outcomes.comparable);
    assert_eq!(
        outcomes.not_comparable_reason.as_deref(),
        Some(format!("treatment has 2 families; need {min}").as_str())
    );
    assert!(outcomes.deltas.is_none());

    // Only control short (15 vs 1).
    let mut records: Vec<_> = (0..min).map(|_| family(&[arm_val("treatment")])).collect();
    records.push(family(&[arm_val("control")]));
    let outcomes = build_experiment_outcomes(Some("alpha"), &records);
    assert!(!outcomes.comparable);
    assert_eq!(
        outcomes.not_comparable_reason.as_deref(),
        Some(format!("control has 1 family; need {min}").as_str())
    );
    assert!(outcomes.deltas.is_none());

    // Both short (14 vs 14, just below threshold).
    let mut records: Vec<_> = (0..min - 1).map(|_| family(&[arm_val("treatment")])).collect();
    records.extend((0..min - 1).map(|_| family(&[arm_val("control")])));
    let outcomes = build_experiment_outcomes(Some("alpha"), &records);
    assert!(!outcomes.comparable);
    assert_eq!(
        outcomes.not_comparable_reason.as_deref(),
        Some(
            format!(
                "treatment has {} families and control has {} families; need {min} per arm",
                min - 1,
                min - 1
            )
            .as_str()
        )
    );
    assert!(outcomes.deltas.is_none());
}

#[test]
fn comparable_experiment_emits_treatment_minus_control_deltas_for_every_metric() {
    let min = MIN_COMPARABLE_FAMILIES_PER_ARM as usize;
    let mut records = Vec::new();
    for i in 0..min {
        let mut treated = family(&[arm_val("treatment")]);
        treated.merged = i < 12; // 12/15 = 0.8
        treated.opened_at_epoch_s = Some(1_000);
        treated.merged_at_epoch_s = treated.merged.then_some(1_600); // 600s
        treated.first_ci = Some(i < 9); // 9/15 = 0.6
        treated.ci_fix_loops = 1; // mean 1.0, median 1.0
        treated.revisions = if treated.merged { 1 } else { 4 }; // merged: 12/12 = 1.0; all: 24/15 = 1.6
        treated.review_batches = 2; // 2.0/PR
        treated.findings = 3; // 3.0/PR
        treated.followups = 1; // 1.0/merged PR
        treated.runs = if treated.merged { vec![run(Some(500))] } else { vec![] }; // 500 tokens/merged
        records.push(treated);

        let mut control = family(&[arm_val("control")]);
        control.merged = i < 9; // 9/15 = 0.6
        control.opened_at_epoch_s = Some(1_000);
        control.merged_at_epoch_s = control.merged.then_some(2_000); // 1000s
        control.first_ci = Some(i < 6); // 6/15 = 0.4
        control.ci_fix_loops = 3; // mean 3.0, median 3.0
        control.revisions = 2; // merged: 2.0; all: 2.0
        control.review_batches = 3; // 3.0/PR
        control.findings = 5; // 5.0/PR
        control.followups = 2; // 2.0/merged PR
        control.runs = if control.merged { vec![run(Some(800))] } else { vec![] }; // 800 tokens/merged
        records.push(control);
    }

    let outcomes = build_experiment_outcomes_in_window(Some("alpha"), None, &records, Some(100), Some(5_000));
    assert!(outcomes.comparable);
    assert_eq!(outcomes.not_comparable_reason, None);
    assert_eq!(outcomes.since_epoch_s, Some(100));
    assert_eq!(outcomes.until_epoch_s, Some(5_000));
    let deltas = outcomes.deltas.expect("deltas emitted when comparable");
    let approx = |actual: Option<f64>, expected: f64| {
        let value = actual.expect("expected Some delta");
        assert!((value - expected).abs() < 1e-9, "expected {expected}, got {value}");
    };
    approx(deltas.merge_rate, 0.2);
    approx(deltas.first_attempt_ci_pass_rate, 0.2);
    approx(deltas.ci_fix_loops_per_family, -2.0);
    approx(deltas.median_ci_fix_loops_per_family, -2.0);
    approx(deltas.median_time_to_merge_secs, -400.0);
    approx(deltas.revisions_per_family, -0.4);
    approx(deltas.revisions_per_merged_pr, -1.0);
    approx(deltas.review_batches_per_pr, -1.0);
    approx(deltas.review_findings_per_pr, -2.0);
    approx(deltas.post_merge_followups_per_merged_pr, -1.0);
    approx(deltas.tokens_per_merged_family, -300.0);
    assert_eq!(deltas.tokens_per_ci_fix_run, None);
    assert_eq!(deltas.median_ci_fix_wall_secs, None);
    assert_eq!(deltas.next_ci_green_rate, None);
    assert_eq!(deltas.ci_fix_bandaid_rate, None);
}

#[test]
fn ci_fix_run_metrics_fold_tokens_wall_and_next_ci_green() {
    let mut treated = family(&[arm_val("treatment")]);
    treated.ci_fix_run_tokens = vec![100, 300];
    treated.ci_fix_run_wall_ms = vec![4_000, 6_000];
    treated.ci_fix_succeeded = 1;
    treated.ci_fix_attempts = 2;
    treated.ci_fix_bandaid_detected = 1;
    treated.ci_fix_bandaid_measured = 2;
    let mut control = family(&[arm_val("control")]);
    control.ci_fix_run_tokens = vec![200];
    control.ci_fix_run_wall_ms = vec![10_000];
    control.ci_fix_succeeded = 0;
    control.ci_fix_attempts = 1;
    let treatment = metrics(&[&treated]);
    let control_m = metrics(&[&control]);
    assert_eq!(treatment.tokens_per_ci_fix_run, Some(200.0));
    assert_eq!(treatment.median_ci_fix_wall_secs, Some(5.0));
    assert_eq!(treatment.next_ci_green_rate, Some(0.5));
    assert_eq!(treatment.ci_fix_bandaid_rate, Some(0.5));
    assert_eq!(control_m.tokens_per_ci_fix_run, Some(200.0));
    assert_eq!(control_m.median_ci_fix_wall_secs, Some(10.0));
    assert_eq!(control_m.next_ci_green_rate, Some(0.0));
    let deltas = compute_deltas(&treatment, &control_m, Some("ci_fix_revision"));
    assert_eq!(deltas.tokens_per_ci_fix_run, Some(0.0));
    assert_eq!(deltas.median_ci_fix_wall_secs, Some(-5.0));
    assert_eq!(deltas.next_ci_green_rate, Some(0.5));
    assert_eq!(deltas.ci_fix_bandaid_rate, None);
}

#[test]
fn fallback_families_remain_in_intent_to_treat_metrics() {
    let mut fallback = family(&[arm_val("treatment")]);
    fallback.ci_fix_fallbacks = 1;
    fallback.ci_fix_run_tokens = vec![900];
    fallback.ci_fix_attempts = 1;
    fallback.ci_fix_succeeded = 1;
    fallback.ci_fix_loops = 2;
    fallback.ci_fix_run_wall_ms = vec![4000];
    fallback.ci_fix_bandaid_detected = 1;
    fallback.ci_fix_bandaid_measured = 2;
    let mut control = fallback.clone();
    control.launch_arms = family(&[arm_val("control")]).launch_arms;
    control.ci_fix_fallbacks = 0;
    let result = metrics(&[&fallback]);
    let comparison = metrics(&[&control]);
    assert_eq!(result.next_ci_green_rate, comparison.next_ci_green_rate);
    assert_eq!(result.tokens_per_ci_fix_run, comparison.tokens_per_ci_fix_run);
    assert_eq!(result.median_ci_fix_wall_secs, comparison.median_ci_fix_wall_secs);
    assert_eq!(result.ci_fix_loops_per_family, comparison.ci_fix_loops_per_family);
    assert_eq!(result.ci_fix_bandaid_rate, comparison.ci_fix_bandaid_rate);
    assert_eq!(result.ci_fix_fallbacks, 1);
    assert_eq!(result.ci_fix_attempts, 1);
    assert_eq!(result.next_ci_green_rate, Some(1.0));
    assert_eq!(result.tokens_per_ci_fix_run, Some(900.0));
}

#[test]
fn comparable_delta_is_none_for_individual_metrics_missing_a_denominator() {
    let min = MIN_COMPARABLE_FAMILIES_PER_ARM as usize;
    let mut records = Vec::new();
    for _ in 0..min {
        let mut treated = family(&[arm_val("treatment")]);
        treated.merged = false; // no merged families in treatment
        treated.runs = vec![];
        records.push(treated);
        records.push(family(&[arm_val("control")]));
    }
    let outcomes = build_experiment_outcomes(Some("alpha"), &records);
    assert!(outcomes.comparable);
    let deltas = outcomes.deltas.expect("deltas struct emitted when comparable");
    assert_eq!(deltas.merge_rate, Some(-1.0));
    assert_eq!(deltas.first_attempt_ci_pass_rate, None);
    assert_eq!(deltas.revisions_per_merged_pr, None);
    assert_eq!(deltas.median_time_to_merge_secs, None);
    assert_eq!(deltas.tokens_per_merged_family, None);
    assert_eq!(deltas.revisions_per_family, Some(0.0));
}

#[test]
fn an_unmeasured_family_is_counted_and_does_not_hide_the_measured_ones() {
    let with_tokens = |tokens: Option<i64>| {
        let mut record = family(&[arm_val("control")]);
        record.runs = vec![run(Some(100)), run(tokens)];
        record
    };
    let outcomes = build_experiment_outcomes(
        Some("alpha"),
        &[with_tokens(Some(100)), with_tokens(Some(300)), with_tokens(None)],
    );
    let control = &arm(&outcomes, "control").outcomes;
    assert_eq!(control.merged_families, 3);
    assert_eq!(control.tokens_per_merged_family, Some(300.0));
    assert_eq!(control.merged_families_tokens_unmeasured, 1);
    assert_eq!(control.merged_cost.runs_unmeasured, 1);
}

#[test]
fn a_merged_family_with_no_recorded_run_is_unmeasured_not_zero_tokens() {
    let mut record = family(&[arm_val("control")]);
    record.runs = vec![];
    let outcomes = build_experiment_outcomes(Some("alpha"), &[record]);
    let control = &arm(&outcomes, "control").outcomes;
    assert_eq!(control.tokens_per_merged_family, None);
    assert_eq!(control.merged_families_tokens_unmeasured, 1);
}

#[test]
fn an_open_family_costs_nothing_to_the_token_figure() {
    let mut open = family(&[arm_val("control")]);
    open.merged = false;
    open.runs = vec![run(None)];
    let outcomes = build_experiment_outcomes(Some("alpha"), &[open]);
    let control = &arm(&outcomes, "control").outcomes;
    assert_eq!(control.families, 1);
    assert_eq!(control.merged_families, 0);
    assert_eq!(control.merged_families_tokens_unmeasured, 0);
    assert_eq!(control.tokens_per_merged_family, None);
    assert_eq!(control.output_tokens_per_merged_family, None);
    assert_eq!(control.cache_read_tokens_per_merged_family, None);
}

#[test]
fn output_and_cache_read_per_merged_family_average_measured_classes_and_emit_deltas() {
    let full_run = |input: i64, output: Option<i64>, cache_read: Option<i64>| {
        CostRunRecord::builder()
            .run_id("run")
            .execution_id("execution")
            .work_item_id("item")
            .execution_kind("task_implementation")
            .execution_status("completed")
            .run_status("completed")
            .created_at_epoch_s(1)
            .model("model")
            .input_tokens(input)
            .maybe_output_tokens(output)
            .maybe_cache_read_tokens(cache_read)
            .build()
    };

    let min = MIN_COMPARABLE_FAMILIES_PER_ARM as usize;
    let mut records = Vec::new();
    for i in 0..min {
        let mut treated = family(&[arm_val("treatment")]);
        // One family lacks output_tokens on its second run; one lacks cache_read_tokens.
        // Neither may be coerced to zero.
        treated.runs = match i {
            0 => vec![full_run(100, Some(200), Some(1_000)), full_run(50, None, Some(2_000))],
            1 => vec![full_run(100, Some(300), None)],
            _ => vec![full_run(100, Some(300), Some(3_000))],
        };
        records.push(treated);

        let mut control = family(&[arm_val("control")]);
        control.runs = vec![full_run(100, Some(500), Some(5_000))];
        records.push(control);
    }

    let outcomes = build_experiment_outcomes(Some("terse_worker_output_instructions"), &records);
    assert!(outcomes.comparable);
    let treatment = &arm(&outcomes, "treatment").outcomes;
    assert_eq!(treatment.output_tokens_per_merged_family, Some(300.0));
    assert_eq!(treatment.merged_families_output_tokens_unmeasured, 1);
    assert_eq!(treatment.cache_read_tokens_per_merged_family, Some(3_000.0));
    assert_eq!(treatment.merged_families_cache_read_tokens_unmeasured, 1);

    let control = &arm(&outcomes, "control").outcomes;
    assert_eq!(control.output_tokens_per_merged_family, Some(500.0));
    assert_eq!(control.merged_families_output_tokens_unmeasured, 0);
    assert_eq!(control.cache_read_tokens_per_merged_family, Some(5_000.0));
    assert_eq!(control.merged_families_cache_read_tokens_unmeasured, 0);

    let deltas = outcomes.deltas.clone().expect("deltas emitted when comparable");
    assert_eq!(deltas.output_tokens_per_merged_family, Some(-200.0));
    assert_eq!(deltas.cache_read_tokens_per_merged_family, Some(-2_000.0));
    // Dummy `model` has no table entry: unpriced, never $0, cost delta withheld.
    assert!(treatment.unpriced_runs > 0);
    assert!(treatment.estimated_usd_per_merged_family.is_none());
    assert!(deltas.estimated_usd_per_merged_family.is_none());
    assert!(
        outcomes
            .estimated_usd_not_comparable_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("unpriced")),
        "{:?}",
        outcomes.estimated_usd_not_comparable_reason
    );
    assert_eq!(
        outcomes.pricing_table_as_of.as_deref(),
        Some(boss_cost_pricing::PRICING_TABLE_AS_OF)
    );
}

fn sonnet_run(input: i64, output: i64, cache_creation: i64, cache_read: i64) -> CostRunRecord {
    CostRunRecord::builder()
        .run_id("run")
        .execution_id("execution")
        .work_item_id("item")
        .execution_kind("task_implementation")
        .execution_status("completed")
        .run_status("completed")
        .created_at_epoch_s(1)
        .driver("claude")
        .model("claude-sonnet-5-5")
        .input_tokens(input)
        .output_tokens(output)
        .cache_creation_tokens(cache_creation)
        .cache_read_tokens(cache_read)
        .build()
}

#[test]
fn estimated_cost_delta_is_treatment_minus_control_from_the_pricing_table() {
    let min = MIN_COMPARABLE_FAMILIES_PER_ARM as usize;
    let mut records = Vec::new();
    for _ in 0..min {
        let mut treated = family(&[arm_val("treatment")]);
        treated.runs = vec![sonnet_run(1_000_000, 0, 0, 0)];
        records.push(treated);
        let mut control = family(&[arm_val("control")]);
        control.runs = vec![sonnet_run(0, 1_000_000, 0, 0)];
        records.push(control);
    }
    let outcomes = build_experiment_outcomes(Some("alpha"), &records);
    assert!(outcomes.comparable);
    assert!(outcomes.estimated_usd_not_comparable_reason.is_none());
    let treatment = &arm(&outcomes, "treatment").outcomes;
    assert_eq!(treatment.estimated_usd_per_merged_family, Some(2.0));
    assert_eq!(treatment.unpriced_runs, 0);
    assert_eq!(treatment.priced_runs, min as u64);
    let control = &arm(&outcomes, "control").outcomes;
    assert_eq!(control.estimated_usd_per_merged_family, Some(10.0));
    let deltas = outcomes.deltas.clone().expect("deltas emitted when comparable");
    assert_eq!(deltas.estimated_usd_per_merged_family, Some(-8.0));
    assert_eq!(
        outcomes.pricing_table_as_of.as_deref(),
        Some(boss_cost_pricing::PRICING_TABLE_AS_OF)
    );
}

/// A merged family whose runs are `(kind, stage, tokens)` triples, as the family
/// outcome read stamps them with a pipeline stage.
fn staged_family(arm: &str, runs: &[(&str, &str, i64)]) -> FamilyOutcomeRecord {
    let mut family = family(&[arm_val(arm)]);
    family.runs = runs
        .iter()
        .map(|(kind, stage, tokens)| {
            let mut run = run(Some(*tokens));
            run.execution_kind = (*kind).to_owned();
            run.pipeline_stage = Some((*stage).to_owned());
            run
        })
        .collect();
    family
}

fn arm_of(records: Vec<FamilyOutcomeRecord>, name: &str) -> FamilyOutcomeMetrics {
    arm(&build_experiment_outcomes(Some("alpha"), &records), name)
        .outcomes
        .clone()
}

#[test]
fn median_and_trimmed_mean_ignore_one_runaway_family_the_mean_does_not() {
    // Nine ordinary families (1M tokens) and one 128M-token outlier.
    let mut records: Vec<_> = (0..9)
        .map(|_| staged_family("control", &[("task_implementation", "filed_work", 1_000_000)]))
        .collect();
    records.push(staged_family(
        "control",
        &[("task_implementation", "filed_work", 128_000_000)],
    ));
    let control = arm_of(records, "control");
    assert_eq!(control.tokens_per_merged_family, Some(13_700_000.0));
    assert_eq!(control.median_tokens_per_merged_family, Some(1_000_000.0));
    // One family off each end of ten: the outlier goes, the mean is ordinary.
    assert_eq!(control.trimmed_mean_tokens_per_merged_family, Some(1_000_000.0));
}

#[test]
fn stage_tokens_partition_the_family_total_and_the_means_sum_to_the_family_mean() {
    let records = vec![
        staged_family(
            "control",
            &[
                ("task_implementation", "filed_work", 600),
                ("pr_review", "pre_merge_review", 300),
                ("pr_review", "review_supervisor", 100),
            ],
        ),
        staged_family(
            "control",
            &[
                ("task_implementation", "filed_work", 400),
                ("revision_implementation", "ci_fix_revision", 200),
            ],
        ),
        // A stage this family never ran counts as zero in that stage's mean.
        staged_family("control", &[("task_implementation", "filed_work", 500)]),
    ];
    let control = arm_of(records, "control");
    let total = control.tokens_per_merged_family.unwrap();
    assert_eq!(total, (1_000.0 + 600.0 + 500.0) / 3.0);
    let by_stage: BTreeMap<_, _> = control
        .stage_tokens
        .iter()
        .map(|stage| (stage.stage.as_str(), stage))
        .collect();
    assert_eq!(
        control
            .stage_tokens
            .iter()
            .map(|stage| stage.stage.as_str())
            .collect::<Vec<_>>(),
        ["filed_work", "ci_fix_revision", "pre_merge_review", "review_supervisor"]
    );
    let summed: f64 = control
        .stage_tokens
        .iter()
        .map(|stage| stage.mean_tokens_per_merged_family.unwrap())
        .sum();
    assert!(
        (summed - total).abs() < 1e-9,
        "stage means {summed} vs family mean {total}"
    );
    assert_eq!(
        control.stage_tokens.iter().map(|stage| stage.total_tokens).sum::<u64>(),
        2_100
    );
    assert_eq!(by_stage["filed_work"].total_tokens, 1_500);
    assert_eq!(by_stage["filed_work"].median_tokens_per_merged_family, Some(500.0));
    // Two of three families ran no CI fix, so its median is zero.
    assert_eq!(by_stage["ci_fix_revision"].median_tokens_per_merged_family, Some(0.0));
}

#[test]
fn a_run_without_a_resolved_stage_is_bucketed_by_its_execution_kind() {
    let mut one = family(&[arm_val("control")]);
    let mut review = run(Some(40));
    review.execution_kind = "pr_review".to_owned();
    one.runs = vec![run(Some(60)), review];
    let control = arm_of(vec![one], "control");
    let stages: Vec<_> = control
        .stage_tokens
        .iter()
        .map(|s| (s.stage.as_str(), s.total_tokens))
        .collect();
    // A review with no role is not a supervisor, so it is a plain pre-merge review.
    assert_eq!(stages, [("filed_work", 60), ("pre_merge_review", 40)]);
}

#[test]
fn the_primary_stage_delta_leads_and_a_stage_one_arm_skipped_counts_as_zero() {
    let min = MIN_COMPARABLE_FAMILIES_PER_ARM as usize;
    let mut records = Vec::new();
    for _ in 0..min {
        // Treatment spends less in review and runs no supervisor.
        records.push(staged_family(
            "treatment",
            &[
                ("task_implementation", "filed_work", 1_000),
                ("pr_review", "pre_merge_review", 100),
            ],
        ));
        records.push(staged_family(
            "control",
            &[
                ("task_implementation", "filed_work", 1_000),
                ("pr_review", "pre_merge_review", 400),
                ("pr_review", "review_supervisor", 50),
            ],
        ));
    }
    let outcomes = build_experiment_outcomes_in_window(Some("alpha"), Some("pre_merge_review"), &records, None, None);
    assert_eq!(outcomes.primary_stage.as_deref(), Some("pre_merge_review"));
    let deltas = outcomes.deltas.expect("comparable");
    let stages: Vec<_> = deltas
        .stage_tokens
        .iter()
        .map(|stage| {
            (
                stage.stage.as_str(),
                stage.mean_tokens_per_merged_family,
                stage.median_tokens_per_merged_family,
            )
        })
        .collect();
    assert_eq!(
        stages,
        [
            ("pre_merge_review", Some(-300.0), Some(-300.0)),
            ("filed_work", Some(0.0), Some(0.0)),
            ("review_supervisor", Some(-50.0), Some(-50.0)),
        ]
    );
    // The per-stage deltas add up to the whole-family delta.
    let summed: f64 = deltas
        .stage_tokens
        .iter()
        .map(|stage| stage.mean_tokens_per_merged_family.unwrap())
        .sum();
    assert_eq!(Some(summed), deltas.tokens_per_merged_family);
    assert_eq!(deltas.median_tokens_per_merged_family, Some(-350.0));
    assert_eq!(deltas.trimmed_mean_tokens_per_merged_family, Some(-350.0));
    assert!(
        outcomes
            .notes
            .iter()
            .any(|note| note.contains("primary stage is `pre_merge_review`"))
    );
}

#[test]
fn a_post_merge_primary_stage_says_why_it_has_no_tokens_here() {
    let outcomes = build_experiment_outcomes_in_window(Some("alpha"), Some("post_merge_review"), &[], None, None);
    assert!(
        outcomes.notes.iter().any(|note| note.contains("runs after the merge")),
        "{:?}",
        outcomes.notes
    );
}

#[test]
fn driver_scoped_experiment_filters_historical_and_new_inapplicable_drivers_from_arms_and_gate() {
    let on = |driver: Option<&str>, launch_arm: RecordedLaunchArm, merged: bool, tokens: i64| {
        let mut record = family(&[launch_arm]);
        record.first_driver = driver.map(str::to_owned);
        record.merged = merged;
        record.runs = vec![run(Some(tokens))];
        record
    };
    let mut records = Vec::new();
    // Historical Claude-first families: 12 treatment vs 2 control (below 15-family gate).
    for _ in 0..12 {
        records.push(on(Some("claude"), arm_val("treatment"), true, 1_000));
    }
    for _ in 0..2 {
        records.push(on(Some("claude"), arm_val("control"), true, 1_000));
    }
    // Historical Grok-first families that drew arms before driver-scoped enrolment:
    // 2 treatment vs 6 control — enough to pollute headline figures if unfiltered.
    for _ in 0..2 {
        records.push(on(Some("grok"), arm_val("treatment"), true, 500));
    }
    for _ in 0..6 {
        records.push(on(Some("grok"), arm_val("control"), false, 5_000));
    }
    // New Grok-first launch recording `not_applicable`.
    records.push(on(Some("grok"), arm_val("not_applicable"), true, 500));
    // Unknown-driver historical family recording `treatment` is also not applicable.
    records.push(on(None, arm_val("treatment"), true, 500));
    // Pre-experiment Grok family (`not_enrolled`) stays `not_enrolled`, not `not_applicable`.
    records.push(on(Some("grok"), RecordedLaunchArm::NotEnrolled, true, 500));

    let outcomes = build_experiment_outcomes_for_drivers(
        Some("claude_lean_environment_v2"),
        None,
        &records,
        Some(&["claude"]),
        None,
        None,
    );
    assert_eq!(outcomes.applicable_drivers, vec!["claude"]);
    assert_eq!(arm(&outcomes, "treatment").outcomes.families, 12);
    assert_eq!(arm(&outcomes, "control").outcomes.families, 2);
    assert_eq!(outcomes.not_applicable_families, 10);
    assert_eq!(outcomes.not_enrolled_families, 1);
    assert_eq!(outcomes.mixed_families, 0);
    assert_eq!(outcomes.stopped_families, 0);
    assert!(!outcomes.comparable);
    assert_eq!(
        outcomes.not_comparable_reason.as_deref(),
        Some("treatment has 12 families and control has 2 families; need 15 per arm")
    );
    assert!(outcomes.deltas.is_none());
    let drivers: Vec<_> = outcomes.by_driver.iter().map(|d| d.driver.as_str()).collect();
    assert_eq!(drivers, ["claude"]);
}

#[test]
fn multi_driver_scoped_experiment_compares_applicable_drivers_and_emits_per_driver_deltas() {
    let min = MIN_COMPARABLE_FAMILIES_PER_ARM as usize;
    let on = |driver: &str, arm_name: &str, merged: bool| {
        let mut record = family(&[arm_val(arm_name)]);
        record.first_driver = Some(driver.to_owned());
        record.merged = merged;
        record
    };
    let mut records = Vec::new();
    for i in 0..min {
        records.push(on("claude", "treatment", i < 12));
        records.push(on("claude", "control", i < 9));
    }
    // Codex has 2 per arm (applicable, included in headline, individually below gate).
    for _ in 0..2 {
        records.push(on("codex", "treatment", true));
        records.push(on("codex", "control", false));
    }
    // Grok is inapplicable and excluded from headline arms and by_driver.
    for _ in 0..10 {
        records.push(on("grok", "control", false));
    }

    let outcomes = build_experiment_outcomes_for_drivers(
        Some("blocking_waits"),
        None,
        &records,
        Some(&["claude", "codex"]),
        None,
        None,
    );
    assert_eq!(outcomes.applicable_drivers, vec!["claude", "codex"]);
    assert_eq!(arm(&outcomes, "treatment").outcomes.families, (min + 2) as u64);
    assert_eq!(arm(&outcomes, "control").outcomes.families, (min + 2) as u64);
    assert_eq!(outcomes.not_applicable_families, 10);
    assert!(outcomes.comparable);
    assert!(outcomes.deltas.is_some());

    let drivers: Vec<_> = outcomes.by_driver.iter().map(|d| d.driver.as_str()).collect();
    assert_eq!(drivers, ["claude", "codex"]);
    assert!(outcomes.by_driver[0].comparable);
    assert!(outcomes.by_driver[0].deltas.is_some());
    assert!(!outcomes.by_driver[1].comparable);
    assert!(outcomes.by_driver[1].deltas.is_none());
}

fn staged_run(id: &str, stage: &str, tokens: Option<i64>) -> CostRunRecord {
    CostRunRecord::builder()
        .run_id(id)
        .execution_id(format!("exec-{id}"))
        .work_item_id("item")
        .execution_kind("task_implementation")
        .execution_status("completed")
        .run_status("completed")
        .created_at_epoch_s(10)
        .model("model")
        .maybe_input_tokens(tokens)
        .pipeline_stage(stage)
        .build()
}

#[test]
fn reached_stage_qualifies_both_arms_symmetrically_and_restricts_all_metrics() {
    let mut records = Vec::new();
    // Treatment: 2 qualifying (1 merged, 1 open) + 3 non-qualifying (all merged, huge tokens).
    let mut t_q_merged = family(&[arm_val("treatment")]);
    t_q_merged.first_driver = Some("claude".into());
    t_q_merged.opened_at_epoch_s = Some(100);
    t_q_merged.merged_at_epoch_s = Some(200);
    t_q_merged.revisions = 2;
    t_q_merged.findings = 4;
    t_q_merged.followups = 1;
    t_q_merged.runs = vec![
        staged_run("t-impl-1", "filed_work", Some(1_000)),
        staged_run("t-rev-1", "pre_merge_review", Some(200)),
        staged_run("t-rev-2", "pre_merge_review", Some(400)),
    ];
    records.push(t_q_merged);

    let mut t_q_open = family(&[arm_val("treatment")]);
    t_q_open.first_driver = Some("claude".into());
    t_q_open.merged = false;
    t_q_open.revisions = 0;
    t_q_open.findings = 2;
    t_q_open.runs = vec![
        staged_run("t-impl-2", "filed_work", Some(1_000)),
        staged_run("t-rev-3", "pre_merge_review", Some(600)),
    ];
    records.push(t_q_open);

    for i in 0..3 {
        let mut untouched = family(&[arm_val("treatment")]);
        untouched.first_driver = Some("codex".into());
        untouched.opened_at_epoch_s = Some(100);
        untouched.merged_at_epoch_s = Some(9_000);
        untouched.revisions = 9;
        untouched.findings = 9;
        untouched.followups = 9;
        untouched.runs = vec![staged_run(&format!("t-other-{i}"), "filed_work", Some(50_000))];
        records.push(untouched);
    }

    // Control: 1 qualifying (merged, with 1 measured and 1 unmeasured stage run) + 2 non-qualifying.
    let mut c_q_merged = family(&[arm_val("control")]);
    c_q_merged.first_driver = Some("claude".into());
    c_q_merged.opened_at_epoch_s = Some(100);
    c_q_merged.merged_at_epoch_s = Some(500);
    c_q_merged.revisions = 1;
    c_q_merged.findings = 1;
    c_q_merged.followups = 0;
    c_q_merged.runs = vec![
        staged_run("c-impl-1", "filed_work", Some(2_000)),
        staged_run("c-rev-1", "pre_merge_review", Some(1_000)),
        staged_run("c-rev-2", "pre_merge_review", None),
    ];
    records.push(c_q_merged);

    for i in 0..2 {
        let mut untouched = family(&[arm_val("control")]);
        untouched.first_driver = Some("claude".into());
        untouched.merged = false;
        untouched.runs = vec![staged_run(&format!("c-other-{i}"), "filed_work", Some(1_000))];
        records.push(untouched);
    }

    let restricted = build_experiment_outcomes_with_options(
        &records,
        &ExperimentOutcomesOptions {
            experiment: Some("delta_rereview"),
            primary_stage: Some("pre_merge_review"),
            reached_stage: true,
            ..Default::default()
        },
    );
    assert!(restricted.reached_stage);
    let t = &arm(&restricted, "treatment").outcomes;
    assert_eq!(t.families, 2, "only qualifying treatment families");
    assert_eq!(t.enrolled_families, Some(5));
    assert_eq!(t.qualifying_families, Some(2));
    assert_eq!(t.merged_families, 1);
    assert_eq!(t.merge_rate, Some(0.5));
    assert_eq!(t.median_time_to_merge_secs, Some(100.0));
    assert_eq!(t.revisions_per_family, Some(1.0));
    assert_eq!(t.review_findings_per_pr, Some(3.0));
    assert_eq!(t.post_merge_followups_per_merged_pr, Some(1.0));
    assert_eq!(t.tokens_per_merged_family, Some(1_600.0));

    // Affected-stage per-run figures over qualifying treatment families (open + merged):
    // runs: 200, 400, 600 -> 3 measured runs, mean 400, median 400, 1.5 runs/qualifying family.
    let t_runs = t.affected_stage_runs.as_ref().expect("stage run stats present");
    assert_eq!(t_runs.stage, "pre_merge_review");
    assert_eq!(t_runs.runs, 3);
    assert_eq!(t_runs.runs_measured, 3);
    assert_eq!(t_runs.runs_unmeasured, 0);
    assert_eq!(t_runs.mean_tokens_per_run, Some(400.0));
    assert_eq!(t_runs.median_tokens_per_run, Some(400.0));
    assert_eq!(t_runs.runs_per_qualifying_family, Some(1.5));

    let c = &arm(&restricted, "control").outcomes;
    assert_eq!(c.families, 1, "control qualifies symmetrically");
    assert_eq!(c.enrolled_families, Some(3));
    assert_eq!(c.qualifying_families, Some(1));
    assert_eq!(c.merge_rate, Some(1.0));
    let c_runs = c.affected_stage_runs.as_ref().expect("control stage run stats");
    assert_eq!(c_runs.runs, 2);
    assert_eq!(c_runs.runs_measured, 1);
    assert_eq!(c_runs.runs_unmeasured, 1);
    assert_eq!(
        c_runs.mean_tokens_per_run,
        Some(1_000.0),
        "unmeasured run not priced as zero"
    );
    assert_eq!(c_runs.median_tokens_per_run, Some(1_000.0));
    assert_eq!(c_runs.runs_per_qualifying_family, Some(2.0));

    // Per-driver rows also carry qualifying counts next to enrolled totals.
    let t_codex = arm(&restricted, "treatment")
        .by_driver
        .iter()
        .find(|d| d.driver == "codex")
        .unwrap();
    assert_eq!(t_codex.outcomes.families, 0);
    assert_eq!(t_codex.outcomes.enrolled_families, Some(3));
    assert_eq!(t_codex.outcomes.qualifying_families, Some(0));
}

#[test]
fn reached_stage_applies_15_family_gate_to_qualifying_families_and_emits_stage_run_deltas() {
    let min = MIN_COMPARABLE_FAMILIES_PER_ARM as usize;
    let make = |arm_name: &str, idx: usize, reached: bool, stage_tokens: i64| {
        let mut rec = family(&[arm_val(arm_name)]);
        rec.first_driver = Some("claude".into());
        rec.runs = if reached {
            vec![
                staged_run(&format!("{arm_name}-i-{idx}"), "filed_work", Some(1_000)),
                staged_run(&format!("{arm_name}-s-{idx}"), "review_supervisor", Some(stage_tokens)),
            ]
        } else {
            vec![staged_run(&format!("{arm_name}-i-{idx}"), "filed_work", Some(1_000))]
        };
        rec
    };

    // 20 enrolled per arm, but only 14 qualifying in control -> NOT comparable when restricted.
    let mut short_records = Vec::new();
    for i in 0..20 {
        short_records.push(make("treatment", i, i < min, 300));
        short_records.push(make("control", i, i < min - 1, 900));
    }
    let all_mode = build_experiment_outcomes_with_options(
        &short_records,
        &ExperimentOutcomesOptions {
            experiment: Some("supervisor_standard_tier"),
            primary_stage: Some("review_supervisor"),
            reached_stage: false,
            ..Default::default()
        },
    );
    assert!(all_mode.comparable, "20 enrolled per arm passes all-families gate");
    assert_eq!(arm(&all_mode, "control").outcomes.enrolled_families, Some(20));
    assert_eq!(arm(&all_mode, "control").outcomes.qualifying_families, Some(14));

    let restricted_short = build_experiment_outcomes_with_options(
        &short_records,
        &ExperimentOutcomesOptions {
            experiment: Some("supervisor_standard_tier"),
            primary_stage: Some("review_supervisor"),
            reached_stage: true,
            ..Default::default()
        },
    );
    assert!(!restricted_short.comparable, "14 qualifying in control fails gate");
    assert_eq!(
        restricted_short.not_comparable_reason.as_deref(),
        Some("control has 14 qualifying families; need 15")
    );
    assert!(restricted_short.deltas.is_none());

    // Add one more qualifying control family -> now 15 vs 15, comparable with per-run deltas.
    short_records.push(make("control", 99, true, 900));
    let restricted_ok = build_experiment_outcomes_with_options(
        &short_records,
        &ExperimentOutcomesOptions {
            experiment: Some("supervisor_standard_tier"),
            primary_stage: Some("review_supervisor"),
            reached_stage: true,
            ..Default::default()
        },
    );
    assert!(restricted_ok.comparable);
    let deltas = restricted_ok.deltas.as_ref().expect("deltas emitted at 15 qualifying");
    let run_deltas = deltas.affected_stage_runs.as_ref().expect("stage run deltas");
    assert_eq!(run_deltas.mean_tokens_per_run, Some(-600.0));
    assert_eq!(run_deltas.median_tokens_per_run, Some(-600.0));
    assert_eq!(run_deltas.runs_per_qualifying_family, Some(0.0));
}

#[test]
fn stage_reach_counts_all_stage_runs_while_health_tracks_run_predicate_qualification() {
    let mut records = Vec::new();
    // Treatment: 1 family with no-evidence CI-fix (matches predicate), 1 with evidence CI-fix (does NOT match).
    let mut t_match = family(&[arm_val("treatment")]);
    t_match.runs = vec![staged_run("t-no-ev", "ci_fix_revision", Some(250))];
    t_match
        .run_experiment_matches
        .insert("t-no-ev".into(), vec!["ci_fix_standard_tier".into()]);
    records.push(t_match);

    let mut t_evidence = family(&[arm_val("treatment")]);
    t_evidence.runs = vec![staged_run("t-ev", "ci_fix_revision", Some(900))];
    t_evidence.run_experiment_matches.insert("t-ev".into(), vec![]);
    records.push(t_evidence);

    // Control: 1 family with no-evidence CI-fix (matches predicate), 1 historical run with no match record.
    let mut c_match = family(&[arm_val("control")]);
    c_match.runs = vec![staged_run("c-no-ev", "ci_fix_revision", Some(750))];
    c_match
        .run_experiment_matches
        .insert("c-no-ev".into(), vec!["ci_fix_standard_tier".into()]);
    records.push(c_match);

    let mut c_historical = family(&[arm_val("control")]);
    c_historical.runs = vec![staged_run("c-old", "ci_fix_revision", Some(850))];
    records.push(c_historical.clone());

    let outcomes = build_experiment_outcomes_with_options(
        &records,
        &ExperimentOutcomesOptions {
            experiment: Some("ci_fix_standard_tier"),
            primary_stage: Some("ci_fix_revision"),
            run_predicate_label: Some("CI-fix revision with no failing check attached"),
            since_epoch_s: Some(0),
            until_epoch_s: Some(172_800),
            has_run_predicate: true,
            reached_stage: true,
            ..Default::default()
        },
    );
    assert_eq!(
        outcomes.run_predicate_label.as_deref(),
        Some("CI-fix revision with no failing check attached")
    );
    // Every family that ran `ci_fix_revision` counts as having reached it.
    let t = &arm(&outcomes, "treatment").outcomes;
    assert_eq!(t.families, 2);
    assert_eq!(t.enrolled_families, Some(2));
    assert_eq!(t.qualifying_families, Some(2));
    assert_eq!(t.affected_stage_runs.as_ref().unwrap().runs, 2);
    assert_eq!(t.affected_stage_runs.as_ref().unwrap().mean_tokens_per_run, Some(575.0));

    let c = &arm(&outcomes, "control").outcomes;
    assert_eq!(c.families, 2);
    assert_eq!(c.enrolled_families, Some(2));
    assert_eq!(c.qualifying_families, Some(2));
    assert_eq!(c.affected_stage_runs.as_ref().unwrap().runs, 2);
    assert_eq!(c.affected_stage_runs.as_ref().unwrap().mean_tokens_per_run, Some(800.0));

    // Narrow launch-predicate qualification remains distinct in sample health.
    let health = outcomes.health.unwrap();
    let treatment = &health.overall.arms[0];
    assert_eq!(treatment.qualifying_events, Some(1));
    assert_eq!(treatment.unknown_qualification_runs, 0);
    assert_eq!(treatment.qualification_recorded_since, None);
    assert_eq!(treatment.qualifying_events_per_day, Some(0.5));
    assert_eq!(treatment.comparison_projection.days_remaining, Some(13.0));
    assert_eq!(treatment.comparison_projection.projected_epoch_s, Some(1_296_000));
    let control = &health.overall.arms[1];
    assert_eq!(control.qualifying_events, Some(1));
    assert_eq!(control.unknown_qualification_runs, 1);
    assert_eq!(
        control.qualification_recorded_since.as_deref(),
        Some("2026-12-03T17:50:39Z")
    );
    assert_eq!(control.qualifying_events_per_day, Some(86_400.0 / 172_790.0));
    assert_eq!(control.comparison_projection.days_remaining, Some(13.0));

    // When only unmeasured historical runs exist, qualification is unknown (`None`), never `Some(0)`.
    let historical_only = build_experiment_outcomes_with_options(
        &[c_historical],
        &ExperimentOutcomesOptions {
            experiment: Some("ci_fix_standard_tier"),
            primary_stage: Some("ci_fix_revision"),
            run_predicate_label: Some("CI-fix revision with no failing check attached"),
            since_epoch_s: Some(0),
            until_epoch_s: Some(172_800),
            has_run_predicate: true,
            reached_stage: false,
            ..Default::default()
        },
    );
    assert_eq!(arm(&historical_only, "control").outcomes.qualifying_families, Some(1));
    let hist_control = &historical_only.health.unwrap().overall.arms[1];
    assert_eq!(hist_control.qualifying_events, None);
    assert_eq!(hist_control.unknown_qualification_runs, 1);
    assert_eq!(
        hist_control.qualification_recorded_since.as_deref(),
        Some("2026-12-03T17:50:39Z")
    );
}

#[test]
fn health_counts_runs_in_window_but_forecasts_distinct_families_and_empty_drivers() {
    let mut record = family(&[arm_val("treatment")]);
    record.first_driver = Some("claude".into());
    record.runs = vec![
        staged_run("a", "ci_fix_revision", Some(10)),
        staged_run("b", "ci_fix_revision", None),
    ];
    let mut outside = staged_run("outside", "ci_fix_revision", Some(10));
    outside.created_at_epoch_s = 86_400;
    record.runs.push(outside);
    let report = build_experiment_outcomes_with_options(
        &[record],
        &ExperimentOutcomesOptions {
            experiment: Some("example"),
            primary_stage: Some("ci_fix_revision"),
            applicable_drivers: Some(&["claude", "codex"]),
            since_epoch_s: Some(0),
            until_epoch_s: Some(172_800),
            observed_at_epoch_s: Some(86_400),
            ..Default::default()
        },
    );
    let health = report.health.unwrap();
    let t = &health.overall.arms[0];
    assert_eq!(t.qualifying_events, Some(2));
    assert_eq!(t.qualifying_events_per_day, Some(2.0));
    assert_eq!(t.comparison_projection.days_remaining, Some(14.0));
    assert_eq!(health.by_driver[0].arms[0], *t);
    let empty = &health.by_driver[1];
    assert_eq!(empty.driver.as_deref(), Some("codex"));
    assert_eq!(empty.arms[0].qualifying_events, Some(0));
    assert_eq!(empty.arms[0].comparison_projection.days_remaining, None);
    assert_eq!(
        empty.arms[0].comparison_projection.not_projected_reason.as_deref(),
        Some("0 comparison families in window")
    );
}

#[test]
fn health_warns_overall_and_per_driver_and_accounts_for_exclusions() {
    let mut families: Vec<_> = (0..40)
        .map(|i| {
            let mut f = family(&[arm_val(if i < 30 { "treatment" } else { "control" })]);
            f.first_driver = Some("claude".into());
            f
        })
        .collect();
    families.push(family(&[arm_val("treatment"), RecordedLaunchArm::NotEnrolled]));
    families.push(family(&[arm_val("treatment"), arm_val("control")]));
    let report = build_experiment_outcomes(Some("example"), &families);
    let health = report.health.unwrap();
    assert!(health.overall.sample_ratio.warning);
    assert_eq!(health.by_driver[0].sample_ratio, health.overall.sample_ratio);
    assert_eq!(health.overall.excluded.iter().map(|e| e.families).sum::<u64>(), 2);
    assert_eq!(health.overall.excluded[0].arm, "treatment");
    assert_eq!(health.overall.excluded[1].arm, "unassigned");
    assert_eq!(health.overall.arms[0].qualifying_events, None);
    assert_eq!(health.overall.arms[0].qualifying_events_per_day, None);
}

#[test]
fn investigation_health_counts_launch_eligibility_not_every_filed_work_run() {
    let mut f = family(&[arm_val("treatment")]);
    f.runs = vec![
        staged_run("design", "filed_work", Some(1)),
        staged_run("implementation", "filed_work", Some(1)),
    ];
    f.run_investigation_routing_qualification.insert("design".into(), true);
    f.run_investigation_routing_qualification
        .insert("implementation".into(), false);
    let options = ExperimentOutcomesOptions {
        experiment: Some("investigation_routing"),
        primary_stage: Some("filed_work"),
        since_epoch_s: Some(0),
        until_epoch_s: Some(86_400),
        ..Default::default()
    };
    let report = build_experiment_outcomes_with_options(&[f.clone()], &options);
    assert_eq!(report.arms[0].outcomes.affected_stage_runs.as_ref().unwrap().runs, 2);
    let arm = report.health.unwrap().overall.arms.remove(0);
    assert_eq!(arm.qualifying_events, Some(1));
    assert_eq!(arm.qualifying_events_per_day, Some(1.0));
    f.run_investigation_routing_qualification.clear();
    let legacy = build_experiment_outcomes_with_options(&[f], &options).health.unwrap();
    assert_eq!(legacy.overall.arms[0].qualifying_events, None);
    assert_eq!(legacy.overall.arms[0].unknown_qualification_runs, 2);
    assert_eq!(
        legacy.overall.arms[0].qualification_recorded_since.as_deref(),
        Some("2026-12-04T05:53:40Z")
    );
    assert_eq!(legacy.overall.arms[0].qualifying_events_per_day, None);
    assert_eq!(legacy.overall.arms[0].comparison_projection.days_remaining, Some(14.0));
}

fn kiro_run(id: &str, stage: &str) -> CostRunRecord {
    let mut run = staged_run(id, stage, None);
    run.driver = Some(boss_protocol::DRIVER_SLUG_KIRO.into());
    run
}

fn kiro_family(arm: &str) -> FamilyOutcomeRecord {
    let mut family = family(&[arm_val(arm)]);
    family.first_driver = Some(boss_protocol::DRIVER_SLUG_KIRO.into());
    family.merged = true;
    family.runs = vec![kiro_run("r_kiro", "filed_work")];
    family
}

fn comparable_claude_families() -> Vec<FamilyOutcomeRecord> {
    let mut families = Vec::new();
    for _ in 0..MIN_COMPARABLE_FAMILIES_PER_ARM {
        let mut t = family(&[arm_val(TREATMENT)]);
        t.first_driver = Some("claude".into());
        t.merged = true;
        t.runs = vec![priced_staged_run("filed_work", "claude-sonnet-5-5", 500_000, 0, 0, 0)];
        families.push(t);

        let mut c = family(&[arm_val(CONTROL)]);
        c.first_driver = Some("claude".into());
        c.merged = true;
        c.runs = vec![priced_staged_run("filed_work", "claude-sonnet-5-5", 1_000_000, 0, 0, 0)];
        families.push(c);
    }
    families
}

fn verdict_state(report: &ExperimentOutcomes) -> Option<boss_protocol::ExperimentVerdictState> {
    report
        .health
        .as_ref()
        .and_then(|health| health.overall.verdict.as_ref())
        .map(|verdict| verdict.state)
}

#[test]
fn kiro_families_enter_dollar_means_but_stay_out_of_token_figures() {
    use boss_engine_storage_values::provider_credits::{
        ProviderCreditBasis, ProviderCreditUnit, RunProviderCredits as StoredCredits,
    };

    let claude_run = |id: &str, input: i64| {
        let mut run = priced_staged_run("filed_work", "claude-sonnet-5-5", input, 0, 0, 0);
        run.run_id = id.to_owned();
        run
    };

    let mut claude_t = family(&[arm_val("treatment")]);
    claude_t.first_driver = Some("claude".into());
    claude_t.merged = true;
    claude_t.runs = vec![claude_run("r_c_t", 1_000_000)];

    let mut claude_c = family(&[arm_val("control")]);
    claude_c.first_driver = Some("claude".into());
    claude_c.merged = true;
    claude_c.runs = vec![claude_run("r_c_c", 1_000_000)];

    let mut kiro_t = family(&[arm_val("treatment")]);
    kiro_t.first_driver = Some(boss_protocol::DRIVER_SLUG_KIRO.into());
    kiro_t.merged = true;
    let mut kiro_run = CostRunRecord::builder()
        .run_id("r_k_t")
        .execution_id("exec-r_k_t")
        .work_item_id("item")
        .execution_kind("task_implementation")
        .execution_status("completed")
        .run_status("completed")
        .created_at_epoch_s(10)
        .driver(boss_protocol::DRIVER_SLUG_KIRO)
        .model("claude-sonnet-5-5")
        .pipeline_stage("filed_work")
        .build();
    kiro_run.provider_credits = Some(StoredCredits {
        unit: ProviderCreditUnit::KiroCredit,
        main: Some(2.5),
        auxiliary: None,
        delegated: None,
        basis: Some(ProviderCreditBasis::SessionCumulative),
    });
    kiro_t.runs = vec![kiro_run];

    // Kiro families enrol like any other driver when the experiment does not
    // exclude them. Their credits are valued in estimated USD (2.5 * 0.04 =
    // 0.10), while token figures still exclude them.
    let report = build_experiment_outcomes(
        Some("any_cost_experiment"),
        &[claude_t.clone(), claude_c.clone(), kiro_t.clone()],
    );
    assert_eq!(report.not_applicable_families, 0);
    assert_eq!(report.arms[0].outcomes.families, 2);
    assert_eq!(report.arms[1].outcomes.families, 1);
    assert_eq!(report.arms[0].outcomes.tokens_per_merged_family, Some(1_000_000.0));
    assert_eq!(report.arms[1].outcomes.tokens_per_merged_family, Some(1_000_000.0));
    assert_eq!(report.arms[0].outcomes.merged_families_tokens_credit_billed, 1);
    let default_rate = boss_cost_pricing::KIRO_USD_PER_CREDIT;
    let treatment_usd = report.arms[0].outcomes.estimated_usd_per_merged_family.unwrap();
    assert!((treatment_usd - (2.0 + 2.5 * default_rate) / 2.0).abs() < 1e-9);
    assert!(report.arms[0].by_driver.iter().any(|driver| driver.driver == "kiro"));

    // Overriding the Kiro per-credit rate changes the dollar mean only.
    let mut options = ExperimentOutcomesOptions {
        experiment: Some("any_cost_experiment"),
        ..Default::default()
    };
    options.kiro_usd_per_credit = Some(0.20);
    let overridden = build_experiment_outcomes_with_options(&[claude_t, claude_c, kiro_t.clone()], &options);
    let overridden_usd = overridden.arms[0].outcomes.estimated_usd_per_merged_family.unwrap();
    assert!((overridden_usd - (2.0 + 2.5 * 0.20) / 2.0).abs() < 1e-9);
    assert_eq!(overridden.arms[0].outcomes.tokens_per_merged_family, Some(1_000_000.0));

    // In the unexperimented all-families view, a Kiro family without recorded
    // credits is still not counted as a 0-token merged family.
    let mut kiro_without_credits = staged_run("r_k_t", "filed_work", None);
    kiro_without_credits.driver = Some(boss_protocol::DRIVER_SLUG_KIRO.into());
    kiro_t.runs = vec![kiro_without_credits];
    let all = build_experiment_outcomes(None, &[kiro_t]);
    let outcomes = &all.arms[0].outcomes;
    assert_eq!(outcomes.tokens_per_merged_family, None);
    assert_eq!(outcomes.merged_families_credit_billed, 1);
    assert_eq!(outcomes.merged_families_tokens_credit_billed, 1);
    assert_eq!(outcomes.credit_billed_runs, 1);
    assert_eq!(outcomes.merged_families_tokens_unmeasured, 0);
    assert_eq!(outcomes.unpriced_runs, 0);
    assert!(
        all.notes
            .iter()
            .any(|note| note.contains("no recorded credit amount to value")),
        "left out of the priced share, so it is stated: {:?}",
        all.notes
    );
}

#[test]
fn kiro_readout_enrolment_follows_the_kill_switch_and_declared_scope() {
    let mut claude = family(&[arm_val("treatment")]);
    claude.first_driver = Some("claude".into());
    let kiro = kiro_family("treatment");

    let off = build_experiment_outcomes_with_options(
        &[claude.clone(), kiro.clone()],
        &ExperimentOutcomesOptions {
            experiment: Some("any_token_experiment"),
            enrol_kiro: false,
            ..Default::default()
        },
    );
    assert_eq!(off.not_applicable_families, 1);
    assert_eq!(off.arms[0].outcomes.families, 1);
    assert!(
        off.arms[0]
            .by_driver
            .iter()
            .all(|driver| driver.driver != boss_protocol::DRIVER_SLUG_KIRO)
    );

    let scoped = build_experiment_outcomes_with_options(
        &[claude, kiro],
        &ExperimentOutcomesOptions {
            experiment: Some("any_token_experiment"),
            applicable_drivers: Some(&["claude"]),
            enrol_kiro: true,
            ..Default::default()
        },
    );
    assert_eq!(scoped.not_applicable_families, 1);
    assert_eq!(scoped.arms[0].outcomes.families, 1);
}

#[test]
fn adding_a_kiro_only_family_leaves_the_token_verdict_unchanged() {
    let base = comparable_claude_families();
    let mut with_kiro = base.clone();
    with_kiro.push(kiro_family(TREATMENT));
    let options = ExperimentOutcomesOptions {
        experiment: Some("any_cost_experiment"),
        ..Default::default()
    };
    let base_report = build_experiment_outcomes_with_options(&base, &options);
    let kiro_report = build_experiment_outcomes_with_options(&with_kiro, &options);
    assert_eq!(verdict_state(&base_report), verdict_state(&kiro_report));
    let base_verdict = base_report.health.as_ref().unwrap().overall.verdict.as_ref().unwrap();
    let kiro_verdict = kiro_report.health.as_ref().unwrap().overall.verdict.as_ref().unwrap();
    assert_eq!(base_verdict.treatment, kiro_verdict.treatment);
    assert_eq!(base_verdict.control, kiro_verdict.control);
    assert!(!kiro_verdict.detail.contains("Incomplete token coverage"));
    assert_eq!(
        arm(&kiro_report, TREATMENT).outcomes.tokens_per_merged_family,
        arm(&base_report, TREATMENT).outcomes.tokens_per_merged_family
    );
}

#[test]
fn mixed_kiro_and_token_family_is_left_out_of_the_token_mean_without_incomplete_coverage() {
    let base = comparable_claude_families();
    let mut mixed = kiro_family(TREATMENT);
    mixed
        .runs
        .push(priced_staged_run("filed_work", "claude-sonnet-5-5", 9_000_000, 0, 0, 0));
    let mut with_mixed = base.clone();
    with_mixed.push(mixed);
    let options = ExperimentOutcomesOptions {
        experiment: Some("any_cost_experiment"),
        ..Default::default()
    };
    let base_report = build_experiment_outcomes_with_options(&base, &options);
    let mixed_report = build_experiment_outcomes_with_options(&with_mixed, &options);
    assert_eq!(verdict_state(&base_report), verdict_state(&mixed_report));
    assert_eq!(
        arm(&mixed_report, TREATMENT).outcomes.tokens_per_merged_family,
        arm(&base_report, TREATMENT).outcomes.tokens_per_merged_family
    );
    assert_eq!(
        arm(&mixed_report, TREATMENT).outcomes.merged_families_tokens_unmeasured,
        0
    );
    let mixed_verdict = mixed_report.health.as_ref().unwrap().overall.verdict.as_ref().unwrap();
    assert!(!mixed_verdict.detail.contains("Incomplete token coverage"));
    assert_eq!(
        arm(&mixed_report, TREATMENT)
            .outcomes
            .merged_families_tokens_credit_billed,
        1
    );

    let mut messy = kiro_family(TREATMENT);
    messy.family_root = "mixed-messy".into();
    let mut unmeasured = priced_staged_run("filed_work", "claude-sonnet-5-5", 9_000_000, 0, 0, 0);
    unmeasured.run_id = "mixed-unmeasured".into();
    unmeasured.execution_id = "exec-mixed-unmeasured".into();
    unmeasured.input_tokens = None;
    unmeasured.output_tokens = None;
    unmeasured.cache_read_tokens = None;
    unmeasured.cache_creation_tokens = None;
    let mut partial = priced_staged_run("filed_work", "claude-sonnet-5-5", 9_000_000, 0, 0, 0);
    partial.run_id = "mixed-partial".into();
    partial.execution_id = "exec-mixed-partial".into();
    partial.cache_read_tokens = None;
    let mut other_class = priced_staged_run("filed_work", "claude-sonnet-5-5", 9_000_000, 0, 0, 0);
    other_class.run_id = "mixed-codex".into();
    other_class.execution_id = "exec-mixed-codex".into();
    other_class.driver = Some("codex".into());
    other_class.cache_creation_tokens = None;
    messy.runs.extend([unmeasured, partial, other_class]);
    let mut with_messy = base.clone();
    with_messy.push(messy);
    let messy_report = build_experiment_outcomes_with_options(&with_messy, &options);
    assert_eq!(verdict_state(&base_report), verdict_state(&messy_report));
    assert_eq!(
        arm(&messy_report, TREATMENT).outcomes.tokens_per_merged_family,
        arm(&base_report, TREATMENT).outcomes.tokens_per_merged_family
    );
    let messy_verdict = messy_report.health.as_ref().unwrap().overall.verdict.as_ref().unwrap();
    assert!(!messy_verdict.detail.contains("Incomplete token coverage"));
    assert!(!messy_verdict.detail.contains("coverage is not comparable"));
}

#[test]
fn adding_a_kiro_only_family_leaves_the_per_run_token_verdict_unchanged() {
    let post_merge = |id: &str, tokens: i64| {
        CostRunRecord::builder()
            .run_id(id)
            .execution_id(format!("exec-{id}"))
            .work_item_id("item")
            .execution_kind("pr_review")
            .execution_status("completed")
            .run_status("completed")
            .created_at_epoch_s(1)
            .driver("claude")
            .pipeline_stage("post_merge_review")
            .input_tokens(tokens)
            .output_tokens(0)
            .cache_read_tokens(0)
            .cache_creation_tokens(0)
            .build()
    };
    let claude_family = |arm: &str, tokens: i64| {
        FamilyOutcomeRecord::builder()
            .family_root(format!("{arm}-{tokens}"))
            .first_driver("claude")
            .launch_arms(vec![arm_val(arm)])
            .merged(true)
            .revisions(0)
            .review_batches(0)
            .findings(0)
            .followups(0)
            .runs(Vec::new())
            .post_merge_runs(vec![post_merge(&format!("{arm}-pm"), tokens)])
            .build()
    };
    let mut kiro = kiro_family(TREATMENT);
    kiro.runs.clear();
    kiro.post_merge_runs = vec![kiro_run("r_kiro_pm", "post_merge_review")];
    let base = vec![claude_family(TREATMENT, 100), claude_family(CONTROL, 200)];
    let mut with_kiro = base.clone();
    with_kiro.push(kiro);
    let options = ExperimentOutcomesOptions {
        experiment: Some("post_merge_review_sonnet"),
        primary_stage: Some("post_merge_review"),
        ..Default::default()
    };
    let base_report = build_experiment_outcomes_with_options(&base, &options);
    let kiro_report = build_experiment_outcomes_with_options(&with_kiro, &options);
    assert_eq!(verdict_state(&base_report), verdict_state(&kiro_report));
    let base_verdict = base_report.health.as_ref().unwrap().overall.verdict.as_ref().unwrap();
    let kiro_verdict = kiro_report.health.as_ref().unwrap().overall.verdict.as_ref().unwrap();
    assert_eq!(base_verdict.treatment, Some(100.0));
    assert_eq!(kiro_verdict.treatment, Some(100.0));
    assert_eq!(kiro_verdict.control, Some(200.0));
    assert!(!kiro_verdict.detail.contains("Incomplete token coverage"));
    assert!(!kiro_verdict.detail.contains("unmeasured"));
}

#[test]
fn kiro_family_with_no_headline_stage_run_is_not_a_zero_token_or_usd_observation() {
    let stage = "review_finding_revision";
    let mut base = Vec::new();
    for _ in 0..MIN_COMPARABLE_FAMILIES_PER_ARM {
        let mut t = family(&[arm_val(TREATMENT)]);
        t.first_driver = Some("claude".into());
        t.merged = true;
        t.runs = vec![priced_staged_run(stage, "claude-sonnet-5-5", 500_000, 0, 0, 0)];
        base.push(t);
        let mut c = family(&[arm_val(CONTROL)]);
        c.first_driver = Some("claude".into());
        c.merged = true;
        c.runs = vec![priced_staged_run(stage, "claude-sonnet-5-5", 1_000_000, 0, 0, 0)];
        base.push(c);
    }
    let mut kiro_only = kiro_family(TREATMENT);
    kiro_only.family_root = "kiro-off-stage".into();
    kiro_only.runs = vec![kiro_run("r_kiro_filed", "filed_work")];
    let mut mixed = kiro_family(TREATMENT);
    mixed.family_root = "mixed-off-stage".into();
    mixed.runs = vec![
        kiro_run("r_kiro_off", "filed_work"),
        priced_staged_run(stage, "claude-sonnet-5-5", 9_000_000, 0, 0, 0),
    ];
    let mut with_kiro = base.clone();
    with_kiro.push(kiro_only);
    with_kiro.push(mixed);
    let options = ExperimentOutcomesOptions {
        experiment: Some("revision_gate_bar"),
        primary_stage: Some(stage),
        reached_stage: false,
        ..Default::default()
    };
    let base_report = build_experiment_outcomes_with_options(&base, &options);
    let kiro_report = build_experiment_outcomes_with_options(&with_kiro, &options);
    assert_eq!(verdict_state(&base_report), verdict_state(&kiro_report));
    let base_verdict = base_report.health.as_ref().unwrap().overall.verdict.as_ref().unwrap();
    let kiro_verdict = kiro_report.health.as_ref().unwrap().overall.verdict.as_ref().unwrap();
    assert_eq!(base_verdict.treatment, kiro_verdict.treatment);
    assert_eq!(base_verdict.control, kiro_verdict.control);
    assert!(!kiro_verdict.detail.contains("Incomplete token coverage"));
    assert_eq!(
        arm(&kiro_report, TREATMENT).outcomes.estimated_usd_per_merged_family,
        arm(&base_report, TREATMENT).outcomes.estimated_usd_per_merged_family
    );
    assert_eq!(
        arm(&kiro_report, TREATMENT).outcomes.merged_families_credit_billed,
        arm(&base_report, TREATMENT).outcomes.merged_families_credit_billed + 2
    );
}

#[test]
fn kiro_only_families_stay_out_of_comparison_counts() {
    let base = comparable_claude_families();
    let mut with_kiro = base.clone();
    with_kiro.push(kiro_family(TREATMENT));
    let options = ExperimentOutcomesOptions {
        experiment: Some("any_cost_experiment"),
        ..Default::default()
    };
    let base_report = build_experiment_outcomes_with_options(&base, &options);
    let kiro_report = build_experiment_outcomes_with_options(&with_kiro, &options);
    let base_health = base_report.health.as_ref().unwrap();
    let kiro_health = kiro_report.health.as_ref().unwrap();
    assert_eq!(
        kiro_health.overall.arms[0].comparison_projection.observed,
        base_health.overall.arms[0].comparison_projection.observed
    );
    assert_eq!(
        kiro_health.overall.sample_ratio.treatment_families,
        base_health.overall.sample_ratio.treatment_families + 1
    );
    let base_verdict = base_health.overall.verdict.as_ref().unwrap();
    let kiro_verdict = kiro_health.overall.verdict.as_ref().unwrap();
    assert_eq!(
        kiro_verdict.treatment_measured_families,
        base_verdict.treatment_measured_families
    );
    assert_eq!(verdict_state(&base_report), verdict_state(&kiro_report));
}

#[test]
fn merged_family_with_kiro_and_measured_unpriced_run_stays_accounted_on_both_sides() {
    let mut mixed = family(&[]);
    mixed.first_driver = Some("claude".into());
    mixed.merged = true;
    let mut kiro_run = staged_run("r_kiro", "filed_work", None);
    kiro_run.driver = Some(boss_protocol::DRIVER_SLUG_KIRO.into());
    let mut unpriced_measured = priced_staged_run("pre_merge_review", "unknown-future-model", 100, 50, 20, 30);
    unpriced_measured.driver = Some("claude".into());
    mixed.runs = vec![kiro_run, unpriced_measured];

    let report = build_experiment_outcomes(None, &[mixed]);
    let outcomes = &report.arms[0].outcomes;
    assert_eq!(outcomes.merged_families, 1);
    // Token side: measured (0) + unmeasured (0) + tokens_credit_billed (1) == merged_families (1).
    assert_eq!(outcomes.tokens_per_merged_family, None);
    assert_eq!(outcomes.merged_families_tokens_unmeasured, 0);
    assert_eq!(outcomes.merged_families_tokens_credit_billed, 1);
    assert_eq!(outcomes.merged_families_input_tokens_unmeasured, 0);
    assert_eq!(outcomes.merged_families_output_tokens_unmeasured, 0);
    assert_eq!(outcomes.merged_families_cache_read_tokens_unmeasured, 0);
    assert_eq!(outcomes.merged_families_cache_creation_tokens_unmeasured, 0);
    assert_eq!(outcomes.merged_families_cache_creation_tokens_not_provided, 0);
    // Cost side: unpriced takes precedence over credit-billed so the pricing gap stays in the gate.
    assert_eq!(outcomes.estimated_usd_per_merged_family, None);
    assert_eq!(outcomes.merged_families_cost_unpriced, 1);
    assert_eq!(outcomes.merged_families_credit_billed, 0);
}

fn priced_staged_run(
    stage: &str,
    model: &str,
    input: i64,
    output: i64,
    cache_creation: i64,
    cache_read: i64,
) -> CostRunRecord {
    CostRunRecord::builder()
        .run_id(format!("{stage}-{model}"))
        .execution_id("execution")
        .work_item_id("item")
        .execution_kind("task_implementation")
        .execution_status("completed")
        .run_status("completed")
        .created_at_epoch_s(1)
        .driver("claude")
        .model(model)
        .pipeline_stage(stage)
        .input_tokens(input)
        .output_tokens(output)
        .cache_creation_tokens(cache_creation)
        .cache_read_tokens(cache_read)
        .build()
}

/// Runs the real engine pricing and outcome fold on synthetic merged
/// families carrying the `terse_worker_output_instructions` aggregate
/// token mix (treatment: 20.6M total / 110k output / 19.5M cache-read;
/// control: 19.3M total / 104k output / 18.3M cache-read).
///
/// Explicit assumption: only the total, output and cache-read means are
/// known for this experiment, so the remaining tokens are assigned to
/// `input_tokens` (990k treatment, 896k control) with
/// `cache_creation_tokens = 0` at Claude Sonnet list rates.
#[test]
fn terse_worker_token_mix_prices_through_real_outcome_fold() {
    let mut families = Vec::new();
    for _ in 0..MIN_COMPARABLE_FAMILIES_PER_ARM {
        let mut t = family(&[arm_val(TREATMENT)]);
        t.runs = vec![priced_staged_run(
            "filed_work",
            "claude-sonnet-5-5",
            990_000,
            110_000,
            0,
            19_500_000,
        )];
        families.push(t);

        let mut c = family(&[arm_val(CONTROL)]);
        c.runs = vec![priced_staged_run(
            "filed_work",
            "claude-sonnet-5-5",
            896_000,
            104_000,
            0,
            18_300_000,
        )];
        families.push(c);
    }
    let report = build_experiment_outcomes_with_options(
        &families,
        &ExperimentOutcomesOptions {
            experiment: Some("terse_worker_output_instructions"),
            primary_stage: Some("filed_work"),
            ..Default::default()
        },
    );
    assert!(report.comparable);
    assert_eq!(report.estimated_usd_not_comparable_reason, None);
    let t_out = &report.arms[0].outcomes;
    let c_out = &report.arms[1].outcomes;
    // Sonnet: $2/M input, $10/M output, $0.10/M cache-read.
    // Treatment: 0.990*2 + 0.110*10 + 19.5*0.10 = 1.98 + 1.10 + 1.95 = $5.03.
    // Control:   0.896*2 + 0.104*10 + 18.3*0.10 = 1.792 + 1.04 + 1.83 = $4.662.
    assert!((t_out.estimated_usd_per_merged_family.unwrap() - 5.03).abs() < 1e-6);
    assert!((c_out.estimated_usd_per_merged_family.unwrap() - 4.662).abs() < 1e-6);
    // Fifteen identical families per arm, so median and trimmed mean equal the mean.
    assert!((t_out.median_estimated_usd_per_merged_family.unwrap() - 5.03).abs() < 1e-6);
    assert!((t_out.trimmed_mean_estimated_usd_per_merged_family.unwrap() - 5.03).abs() < 1e-6);
    assert!((c_out.median_estimated_usd_per_merged_family.unwrap() - 4.662).abs() < 1e-6);
    assert!((c_out.trimmed_mean_estimated_usd_per_merged_family.unwrap() - 4.662).abs() < 1e-6);
    assert_eq!(t_out.tokens_per_merged_family, Some(20_600_000.0));
    assert_eq!(c_out.tokens_per_merged_family, Some(19_300_000.0));
    let deltas = report.deltas.as_ref().unwrap();
    assert!((deltas.estimated_usd_per_merged_family.unwrap() - 0.368).abs() < 1e-6);
    assert!((deltas.median_estimated_usd_per_merged_family.unwrap() - 0.368).abs() < 1e-6);
    assert!((deltas.trimmed_mean_estimated_usd_per_merged_family.unwrap() - 0.368).abs() < 1e-6);
    assert_eq!(deltas.tokens_per_merged_family, Some(1_300_000.0));
}

#[test]
fn affected_stage_cost_delta_gates_on_stage_coverage_including_post_merge() {
    // Case 1: post_merge_review runs are 100% priced, while every family's
    // pre-merge runs are unpriced (no fully priced merged family).
    // Whole-family cost delta must be withheld, but post_merge_review
    // affected-stage cost delta must still be emitted.
    let mut post_merge_priced = Vec::new();
    for _ in 0..MIN_COMPARABLE_FAMILIES_PER_ARM {
        let mut t = family(&[arm_val(TREATMENT)]);
        t.runs = vec![priced_staged_run("filed_work", "mystery-model", 1_000_000, 0, 0, 0)];
        t.post_merge_runs = vec![priced_staged_run(
            "post_merge_review",
            "claude-sonnet-5-5",
            1_000_000,
            0,
            0,
            0,
        )]; // $2
        post_merge_priced.push(t);

        let mut c = family(&[arm_val(CONTROL)]);
        c.runs = vec![priced_staged_run("filed_work", "mystery-model", 1_000_000, 0, 0, 0)];
        c.post_merge_runs = vec![priced_staged_run(
            "post_merge_review",
            "claude-sonnet-5-5",
            2_000_000,
            0,
            0,
            0,
        )]; // $4
        post_merge_priced.push(c);
    }
    let report = build_experiment_outcomes_with_options(
        &post_merge_priced,
        &ExperimentOutcomesOptions {
            experiment: Some("post_merge_review_slim"),
            primary_stage: Some("post_merge_review"),
            ..Default::default()
        },
    );
    assert!(report.comparable);
    assert!(report.estimated_usd_not_comparable_reason.is_some());
    let deltas = report.deltas.as_ref().unwrap();
    assert_eq!(deltas.estimated_usd_per_merged_family, None);
    let stage_deltas = deltas.affected_stage_runs.as_ref().unwrap();
    assert_eq!(stage_deltas.estimated_usd_not_comparable_reason, None);
    assert!((stage_deltas.mean_estimated_usd_per_run.unwrap() - -2.0).abs() < 1e-6);
    assert!((stage_deltas.median_estimated_usd_per_run.unwrap() - -2.0).abs() < 1e-6);

    // Case 2: family pre-merge runs are 100% priced, while 90% of treatment
    // post_merge_review runs are unpriced. Whole-family cost delta must be
    // emitted, but affected-stage cost delta must be withheld with a
    // stage-specific reason.
    let mut post_merge_unpriced = Vec::new();
    for i in 0..MIN_COMPARABLE_FAMILIES_PER_ARM {
        let mut t = family(&[arm_val(TREATMENT)]);
        t.runs = vec![priced_staged_run("filed_work", "claude-sonnet-5-5", 1_000_000, 0, 0, 0)];
        let pm_model = if i == 0 { "claude-sonnet-5-5" } else { "mystery-model" };
        t.post_merge_runs = vec![priced_staged_run("post_merge_review", pm_model, 1_000_000, 0, 0, 0)];
        post_merge_unpriced.push(t);

        let mut c = family(&[arm_val(CONTROL)]);
        c.runs = vec![priced_staged_run("filed_work", "claude-sonnet-5-5", 2_000_000, 0, 0, 0)];
        c.post_merge_runs = vec![priced_staged_run(
            "post_merge_review",
            "claude-sonnet-5-5",
            2_000_000,
            0,
            0,
            0,
        )];
        post_merge_unpriced.push(c);
    }
    let report2 = build_experiment_outcomes_with_options(
        &post_merge_unpriced,
        &ExperimentOutcomesOptions {
            experiment: Some("post_merge_review_slim"),
            primary_stage: Some("post_merge_review"),
            ..Default::default()
        },
    );
    assert!(report2.comparable);
    assert_eq!(report2.estimated_usd_not_comparable_reason, None);
    let deltas2 = report2.deltas.as_ref().unwrap();
    assert!((deltas2.estimated_usd_per_merged_family.unwrap() - -2.0).abs() < 1e-6);
    let stage_deltas2 = deltas2.affected_stage_runs.as_ref().unwrap();
    assert_eq!(stage_deltas2.mean_estimated_usd_per_run, None);
    assert_eq!(stage_deltas2.median_estimated_usd_per_run, None);
    let reason = stage_deltas2
        .estimated_usd_not_comparable_reason
        .as_deref()
        .expect("stage-specific not-comparable reason expected");
    assert!(reason.contains("unpriced affected-stage runs"), "{reason}");
}

#[test]
fn stage_cost_deltas_isolate_primary_stage_from_whole_family_cost() {
    let mut families = Vec::new();
    for _ in 0..MIN_COMPARABLE_FAMILIES_PER_ARM {
        // Treatment: filed_work = $2 (1M input), pre_merge_review = $8 (4M input) -> family $10.
        let mut t = family(&[arm_val(TREATMENT)]);
        t.runs = vec![
            priced_staged_run("filed_work", "claude-sonnet-5-5", 1_000_000, 0, 0, 0),
            priced_staged_run("pre_merge_review", "claude-sonnet-5-5", 4_000_000, 0, 0, 0),
        ];
        families.push(t);

        // Control: filed_work = $4 (2M input), pre_merge_review = $2 (1M input) -> family $6.
        let mut c = family(&[arm_val(CONTROL)]);
        c.runs = vec![
            priced_staged_run("filed_work", "claude-sonnet-5-5", 2_000_000, 0, 0, 0),
            priced_staged_run("pre_merge_review", "claude-sonnet-5-5", 1_000_000, 0, 0, 0),
        ];
        families.push(c);
    }
    let report = build_experiment_outcomes_with_options(
        &families,
        &ExperimentOutcomesOptions {
            experiment: Some("alpha"),
            primary_stage: Some("filed_work"),
            ..Default::default()
        },
    );
    let deltas = report.deltas.as_ref().unwrap();
    // Whole-family cost rose by +$4, while primary stage filed_work fell by -$2.
    assert!((deltas.estimated_usd_per_merged_family.unwrap() - 4.0).abs() < 1e-6);
    let filed = deltas
        .stage_tokens
        .iter()
        .find(|entry| entry.stage == "filed_work")
        .unwrap();
    assert!((filed.mean_estimated_usd_per_merged_family.unwrap() - -2.0).abs() < 1e-6);
    assert!((filed.median_estimated_usd_per_merged_family.unwrap() - -2.0).abs() < 1e-6);
    let review = deltas
        .stage_tokens
        .iter()
        .find(|entry| entry.stage == "pre_merge_review")
        .unwrap();
    assert!((review.mean_estimated_usd_per_merged_family.unwrap() - 6.0).abs() < 1e-6);
}

#[test]
fn post_merge_review_sonnet_outcomes_report_stage_cost_findings_and_followup_dispositions() {
    let mut families = Vec::new();
    for i in 0..MIN_COMPARABLE_FAMILIES_PER_ARM {
        let mut t = family(&[arm_val(TREATMENT)]);
        t.runs = vec![priced_staged_run("filed_work", "claude-sonnet-5-5", 1_000_000, 0, 0, 0)];
        t.post_merge_runs = vec![priced_staged_run(
            "post_merge_review",
            "claude-sonnet-5-5",
            1_000_000,
            0,
            0,
            0,
        )]; // $2
        t.post_merge_reviews = 1;
        t.post_merge_findings = 2;
        t.followups = 1;
        t.post_merge_followups_confirmed = u64::from(i < 9); // 9/15 = 0.60
        t.post_merge_followups_rejected = u64::from(i >= 12); // 3/15 = 0.20
        families.push(t);

        let mut c = family(&[arm_val(CONTROL)]);
        c.runs = vec![priced_staged_run("filed_work", "claude-sonnet-5-5", 1_000_000, 0, 0, 0)];
        c.post_merge_runs = vec![priced_staged_run(
            "post_merge_review",
            "claude-opus-5-5",
            1_000_000,
            0,
            0,
            0,
        )]; // $4
        c.post_merge_reviews = 1;
        c.post_merge_findings = 3;
        c.followups = 1;
        c.post_merge_followups_confirmed = u64::from(i < 12); // 12/15 = 0.80
        c.post_merge_followups_rejected = u64::from(i >= 13); // 2/15 = 0.1333...
        families.push(c);
    }

    let report = build_experiment_outcomes_with_options(
        &families,
        &ExperimentOutcomesOptions {
            experiment: Some("post_merge_review_sonnet"),
            primary_stage: Some("post_merge_review"),
            guardrail: Some(boss_feature_flags::GuardrailSample::QualifyingRuns),
            ..Default::default()
        },
    );
    assert!(report.comparable);
    let t = &arm(&report, TREATMENT).outcomes;
    let c = &arm(&report, CONTROL).outcomes;
    assert_eq!(t.post_merge_reviews, 15);
    assert_eq!(t.post_merge_findings, 30);
    assert_eq!(t.post_merge_findings_per_review, Some(2.0));
    assert_eq!(t.post_merge_followups, 15);
    assert_eq!(t.post_merge_followups_confirmed, 9);
    assert_eq!(t.post_merge_followups_rejected, 3);
    assert!((t.post_merge_followups_confirmed_per_merged_pr.unwrap() - 0.6).abs() < 1e-9);
    assert!((t.post_merge_followups_rejected_per_merged_pr.unwrap() - 0.2).abs() < 1e-9);

    assert_eq!(c.post_merge_findings_per_review, Some(3.0));
    assert!((c.post_merge_followups_confirmed_per_merged_pr.unwrap() - 0.8).abs() < 1e-9);

    let deltas = report.deltas.as_ref().unwrap();
    assert!((deltas.post_merge_findings_per_review.unwrap() - -1.0).abs() < 1e-9);
    assert!((deltas.post_merge_followups_confirmed_per_merged_pr.unwrap() - -0.2).abs() < 1e-9);
    assert!((deltas.post_merge_followups_rejected_per_merged_pr.unwrap() - (1.0 / 15.0)).abs() < 1e-9);
    let stage_deltas = deltas.affected_stage_runs.as_ref().unwrap();
    assert!((stage_deltas.mean_estimated_usd_per_run.unwrap() - -2.0).abs() < 1e-6);
    assert!((stage_deltas.median_estimated_usd_per_run.unwrap() - -2.0).abs() < 1e-6);
}

#[test]
fn unmeasured_non_kiro_run_does_not_raise_unpriced_runs_or_cost_gap() {
    let mut fam = family(&[]);
    fam.first_driver = Some("claude".into());
    fam.merged = true;
    let mut unmeasured = staged_run("r_unm", "filed_work", None);
    unmeasured.driver = Some("claude".into());
    fam.runs = vec![unmeasured];

    let report = build_experiment_outcomes(None, &[fam]);
    let outcomes = &report.arms[0].outcomes;
    assert_eq!(outcomes.unpriced_runs, 0);
    assert_eq!(outcomes.merged_families_cost_unpriced, 0);
    assert_eq!(outcomes.merged_families_tokens_unmeasured, 1);
}
