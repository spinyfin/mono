//! `boss cost experiment` end to end: the family outcome ledger written by the
//! launch, the merge poller's CI and merge observations, and the completion
//! path, read back by the work database and folded by the outcomes builder.

use super::raw;
use crate::cost_report::outcomes::{ALL_FAMILIES_ARM, build_experiment_outcomes};
use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
use crate::work::{ExecutionLaunchRecord, PrPollStateInput, WorkDb};
use boss_engine_effort::sol::{ASTRA_MODEL, SOL_MODEL};
use boss_protocol::{ArmOutcomes, ExperimentOutcomes, Task, WorkExecution};
use rusqlite::params;

const PR: &str = "https://github.com/org/repo/pull/1";
const TREATED: &str = r#"{"alpha":"treatment"}"#;
const CONTROL: &str = r#"{"alpha":"control"}"#;
const STOPPED: &str = r#"{"alpha":"stopped"}"#;

fn launch(db: &WorkDb, execution: &WorkExecution, driver: &str, arms: &str) {
    db.record_execution_launch(
        &ExecutionLaunchRecord::builder()
            .execution_id(&execution.id)
            .driver(driver)
            .model("model")
            .experiment_arms(arms)
            .build(),
    )
    .unwrap();
}

fn poll(db: &WorkDb, root: &Task, head: &str, ci: &str) {
    db.update_task_pr_poll_state(
        &root.id,
        PrPollStateInput {
            pr_head_sha: Some(head),
            ci_required_state: ci,
            ..Default::default()
        },
    )
    .unwrap();
}

/// A run of `execution` at `at` seconds with `tokens` input tokens, or none.
fn run(db: &WorkDb, execution: &WorkExecution, at: i64, tokens: Option<i64>) {
    let run = db
        .create_run(
            boss_protocol::CreateRunInput::builder()
                .execution_id(&execution.id)
                .agent_id("worker")
                .status("completed")
                .build(),
        )
        .unwrap();
    raw(db)
        .execute(
            "UPDATE work_runs SET model='model',input_tokens=?2,output_tokens=?3,created_at=?4 WHERE id=?1",
            params![run.id, tokens, tokens.map(|_| 0), at.to_string()],
        )
        .unwrap();
}

/// One PR family: a root task with a published PR whose first execution
/// launched on `driver` under `arms`, with one measured run, polled through a
/// CI result and (optionally) merged through the poller's path.
struct Family {
    root: Task,
    first: WorkExecution,
}

fn family(db: &WorkDb, product: &str, name: &str, driver: &str, arms: &str) -> Family {
    let root = create_test_chore(db, product, name);
    raw(db)
        .execute(
            "UPDATE tasks SET pr_url=?2, status='in_review' WHERE id=?1",
            params![root.id, PR],
        )
        .unwrap();
    let first = create_ready_chore_execution(db, &root.id);
    launch(db, &first, driver, arms);
    Family { root, first }
}

fn merged(db: &WorkDb, family: &Family) {
    db.mark_chore_pr_merged(&family.root.id, PR).unwrap();
}

fn arm<'a>(outcomes: &'a ExperimentOutcomes, name: &str) -> &'a ArmOutcomes {
    outcomes.arms.iter().find(|arm| arm.arm == name).unwrap()
}

#[test]
fn execution_durations_keep_actual_driver_and_unpublished_executions_separate_from_family_outcomes() {
    use crate::cost_report::duration_outcomes::{ExperimentExecutionCohort, build_experiment_execution_outcomes};
    use boss_usage_report::UsageRowsQuery;
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let f = family(&db, &product, "first launch", "claude", TREATED);
    let revision = create_test_chore(&db, &product, "codex revision");
    raw(&db)
        .execute(
            "UPDATE tasks SET kind='revision', parent_task_id=?2 WHERE id=?1",
            params![revision.id, f.root.id],
        )
        .unwrap();
    let second = create_ready_chore_execution(&db, &revision.id);
    launch(&db, &second, "codex", TREATED);
    let unpublished = create_test_chore(&db, &product, "no PR yet");
    let ongoing = create_ready_chore_execution(&db, &unpublished.id);
    launch(&db, &ongoing, "codex", CONTROL);
    for (execution, finish) in [(&f.first, Some(130)), (&second, Some(160)), (&ongoing, None)] {
        run(&db, execution, 900, None); // Recovered run outside the execution window.
        raw(&db)
            .execute(
                "UPDATE work_executions SET started_at='100', finished_at=?2, status=?3 WHERE id=?1",
                params![
                    execution.id,
                    finish.map(|v| v.to_string()),
                    if finish.is_some() { "completed" } else { "running" }
                ],
            )
            .unwrap();
    }
    raw(&db)
        .execute(
            "UPDATE metadata SET value='100' WHERE key='execution_guardrails_since'",
            [],
        )
        .unwrap();
    let wait = db
        .record_declared_wait(
            crate::work::DeclareDurableWaitInput::builder()
                .execution_id(&ongoing.id)
                .reason("CI wait")
                .declared_at_epoch(110)
                .expires_at_epoch(120)
                .granted_secs(10)
                .build(),
        )
        .unwrap();
    db.record_wait_expired_by_id(&wait.wait_id, 150).unwrap();
    let family_report = build_experiment_outcomes(
        Some("alpha"),
        &db.family_outcome_records(Some("alpha"), None, None).unwrap(),
    );
    assert_eq!(arm(&family_report, "treatment").outcomes.families, 1);
    assert_eq!(arm(&family_report, "treatment").by_driver[0].driver, "claude");
    assert_eq!(arm(&family_report, "control").outcomes.families, 0);
    let (records, _) = db
        .usage_duration_records_for_window(100, 101, true, None, None)
        .unwrap();
    assert!(
        records.runs.is_empty(),
        "execution-only projection skips token-window rows"
    );
    assert_eq!(
        records.duration_runs.len(),
        3,
        "recovered runs outside the window still contribute"
    );
    let ids = records
        .duration_executions
        .iter()
        .map(|e| e.execution_id.clone())
        .collect::<Vec<_>>();
    let q = UsageRowsQuery::builder()
        .experiment("alpha")
        .since_epoch_s(100)
        .until_epoch_s(101)
        .generated_at_epoch_s(1000)
        .capture_start_epoch_s(0)
        .retention_max_age_secs(1000)
        .build();
    let roots: Vec<&str> = records
        .duration_executions
        .iter()
        .filter_map(|e| e.experiment_family_root.as_deref())
        .collect();
    let enrolments = db.experiment_family_enrolment_records("alpha", &roots).unwrap();
    let report = build_experiment_execution_outcomes(
        &q,
        &records,
        db.execution_guardrails_since().unwrap(),
        &db.execution_guardrail_counts(&ids, 1000).unwrap(),
        ExperimentExecutionCohort {
            experiment: "alpha",
            focus: None,
            family_enrolments: &enrolments,
            off_stage_executions: 0,
            enrol_kiro: true,
        },
    );
    let codex = report
        .groups
        .iter()
        .find(|g| g.duration.driver == "codex" && g.duration.experiment_arm == "treatment")
        .unwrap();
    assert_eq!(codex.duration.wall.median_ms, Some(60_000.0));
    assert_eq!(codex.duration.complete_active.coverage.missing, 1);
    let ongoing = report
        .groups
        .iter()
        .find(|g| g.duration.experiment_arm == "control")
        .unwrap();
    assert_eq!(ongoing.duration.wall.coverage.censored, 1);
    assert!(ongoing.duration.wall.median_ms.is_none());
    assert_eq!(ongoing.guardrails.covered.waits_expired, 1);
    assert_eq!(ongoing.guardrails.wait_expiry_rate, Some(1.0));
    assert_eq!(ongoing.guardrails.ongoing_instrumented_executions, 1);
    assert_eq!(report.report.wall.coverage.measured, 2);
    assert_eq!(report.report.censored_age.median_ms, Some(900_000.0));
}

fn stamp_execution(db: &WorkDb, execution: &WorkExecution, started: i64, finished: Option<i64>, kind: &str) {
    raw(db)
        .execute(
            "UPDATE work_executions SET started_at=?2, finished_at=?3, status=?4, kind=?5 WHERE id=?1",
            params![
                execution.id,
                started.to_string(),
                finished.map(|v| v.to_string()),
                if finished.is_some() { "completed" } else { "running" },
                kind
            ],
        )
        .unwrap();
}

fn record_run_matches(db: &WorkDb, execution: &WorkExecution, matches: &[&str]) {
    let run = db
        .create_run(
            boss_protocol::CreateRunInput::builder()
                .execution_id(&execution.id)
                .agent_id("worker")
                .status("completed")
                .build(),
        )
        .unwrap();
    db.record_run_experiment_matches(
        &run.id,
        &matches.iter().map(|key| (*key).to_owned()).collect::<Vec<_>>(),
        None,
    )
    .unwrap();
}

fn duration_outcomes_for(
    db: &WorkDb,
    experiment: &str,
    since: i64,
    until: i64,
    focus: Option<boss_feature_flags::ExperimentFocus>,
) -> boss_protocol::ExperimentExecutionOutcomes {
    use crate::cost_report::duration_outcomes::{ExperimentExecutionCohort, build_experiment_execution_outcomes};
    use boss_usage_report::UsageRowsQuery;
    let include_matches = focus.as_ref().is_some_and(|focus| focus.run_predicate.is_some());
    let (family_records, _) = db
        .experiment_comparison_records(experiment, Some(since), Some(until))
        .unwrap();
    let (records, off_stage_executions) = db
        .usage_duration_records_for_window(
            since,
            until,
            include_matches,
            Some(experiment),
            focus.as_ref().map(|focus| focus.primary_stage),
        )
        .unwrap();
    let ids: Vec<_> = records
        .duration_executions
        .iter()
        .map(|e| e.execution_id.clone())
        .collect();
    let mut family_enrolments: Vec<_> = family_records
        .iter()
        .map(|family| boss_engine_storage_values::FamilyEnrolmentRecord {
            family_root: family.family_root.clone(),
            first_driver: family.first_driver.clone(),
            launch_arms: family.launch_arms.clone(),
        })
        .collect();
    let uncovered: Vec<String> = {
        let covered: std::collections::HashSet<&str> = family_enrolments
            .iter()
            .map(|family| family.family_root.as_str())
            .collect();
        records
            .duration_executions
            .iter()
            .filter_map(|execution| execution.experiment_family_root.as_deref())
            .filter(|root| !covered.contains(root))
            .map(str::to_owned)
            .collect()
    };
    if !uncovered.is_empty() {
        let uncovered_refs: Vec<&str> = uncovered.iter().map(String::as_str).collect();
        family_enrolments.extend(
            db.experiment_family_enrolment_records(experiment, &uncovered_refs)
                .unwrap(),
        );
    }
    let q = UsageRowsQuery::builder()
        .experiment(experiment)
        .since_epoch_s(since)
        .until_epoch_s(until)
        .generated_at_epoch_s(1000)
        .capture_start_epoch_s(0)
        .retention_max_age_secs(1000)
        .build();
    build_experiment_execution_outcomes(
        &q,
        &records,
        db.execution_guardrails_since().unwrap(),
        &db.execution_guardrail_counts(&ids, 1000).unwrap(),
        ExperimentExecutionCohort {
            experiment,
            focus,
            family_enrolments: &family_enrolments,
            off_stage_executions,
            enrol_kiro: true,
        },
    )
}

#[test]
fn execution_durations_exclude_a_family_mixed_by_a_launch_outside_the_window() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let f = family(&db, &product, "mixed later", "claude", CONTROL);
    stamp_execution(&db, &f.first, 50, Some(80), "chore_implementation");
    let revision = create_test_chore(&db, &product, "later treatment");
    raw(&db)
        .execute(
            "UPDATE tasks SET kind='revision', parent_task_id=?2 WHERE id=?1",
            params![revision.id, f.root.id],
        )
        .unwrap();
    let later = create_ready_chore_execution(&db, &revision.id);
    launch(&db, &later, "claude", TREATED);
    stamp_execution(&db, &later, 100, Some(160), "chore_implementation");
    let report = duration_outcomes_for(&db, "alpha", 100, 101, None);
    assert_eq!(report.report.wall.coverage.measured, 0);
    let mixed = report
        .exclusions
        .iter()
        .find(|exclusion| exclusion.reason == "family_mixed_or_unknown_arm")
        .expect("mixed family counted");
    assert_eq!((mixed.families, mixed.executions), (1, 1));
}

#[test]
fn execution_durations_select_matching_ci_fix_revisions_and_drop_non_matching_ones() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let key = "ci_fix_standard_tier_v2";
    let arms = format!(r#"{{"{key}":"treatment"}}"#);
    let f = family(&db, &product, "ci-fix family", "claude", &arms);
    stamp_execution(&db, &f.first, 100, Some(140), "chore_implementation");
    record_run_matches(&db, &f.first, &[]);

    let mut matching_id = String::new();
    let mut non_matching_id = String::new();
    for (name, matches, finished) in [
        ("matching ci-fix", &[key][..], 160),
        ("investigation ci-fix", &[][..], 180),
    ] {
        let revision = create_test_chore(&db, &product, name);
        raw(&db)
            .execute(
                "UPDATE tasks SET kind='revision', parent_task_id=?2, created_via='ci-fix:attempt' WHERE id=?1",
                params![revision.id, f.root.id],
            )
            .unwrap();
        let execution = create_ready_chore_execution(&db, &revision.id);
        launch(&db, &execution, "claude", &arms);
        stamp_execution(&db, &execution, 100, Some(finished), "revision_implementation");
        record_run_matches(&db, &execution, matches);
        if matches.is_empty() {
            non_matching_id = execution.id;
        } else {
            matching_id = execution.id;
        }
    }

    let spec = boss_feature_flags::experiment_spec(key).expect("registered v2");
    let report = duration_outcomes_for(&db, key, 100, 101, Some(spec.focus));
    assert_eq!(report.report.wall.coverage.measured, 1, "{:?}", report.exclusions);
    let group = report
        .groups
        .iter()
        .find(|group| group.duration.pipeline_stage == "ci_fix_revision")
        .expect("matching CI-fix revision remains in the affected stage");
    assert_eq!(group.duration.wall.coverage.measured, 1);
    assert_eq!(group.duration.wall.median_ms, Some(60_000.0));
    let not_matched = report
        .exclusions
        .iter()
        .find(|exclusion| exclusion.reason == "execution_predicate_not_matched")
        .expect("non-matching revision counted");
    assert_eq!(not_matched.executions, 1);
    let outside_stage = report
        .exclusions
        .iter()
        .find(|exclusion| exclusion.reason == "execution_outside_affected_stage")
        .expect("root chore is outside the affected stage");
    assert_eq!(outside_stage.executions, 1);
    let (records, _) = db
        .usage_duration_records_for_window(100, 101, true, None, None)
        .unwrap();
    let matching_run = records
        .duration_runs
        .iter()
        .find(|run| run.execution_id == matching_id)
        .unwrap();
    assert_eq!(matching_run.experiment_matches.as_deref(), Some(&[key.to_owned()][..]));
    let non_matching_run = records
        .duration_runs
        .iter()
        .find(|run| run.execution_id == non_matching_id)
        .unwrap();
    assert_eq!(non_matching_run.experiment_matches.as_deref(), Some(&[][..]));
}

#[test]
fn enrolled_family_executions_without_the_recorded_key_stay_in_the_duration_cohort() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let f = family(&db, &product, "recovered later", "claude", TREATED);
    stamp_execution(&db, &f.first, 50, Some(90), "chore_implementation");
    raw(&db)
        .execute(
            "UPDATE pr_family_outcomes SET opened_at='50' WHERE work_item_id=?1",
            [&f.root.id],
        )
        .unwrap();
    assert!(
        db.experiment_comparison_records("alpha", Some(100), Some(101))
            .unwrap()
            .0
            .is_empty()
    );
    let revision = create_test_chore(&db, &product, "later recovered");
    raw(&db)
        .execute(
            "UPDATE tasks SET kind='revision', parent_task_id=?2 WHERE id=?1",
            params![revision.id, f.root.id],
        )
        .unwrap();
    let recovered = create_ready_chore_execution(&db, &revision.id);
    stamp_execution(&db, &recovered, 100, Some(160), "chore_implementation");
    raw(&db)
        .execute(
            "UPDATE work_executions SET experiment_arms = NULL, driver = 'claude' WHERE id = ?1",
            params![recovered.id],
        )
        .unwrap();
    let report = duration_outcomes_for(&db, "alpha", 100, 101, None);
    let treatment: u32 = report
        .groups
        .iter()
        .filter(|group| group.duration.experiment_arm == "treatment")
        .map(|group| group.duration.wall.coverage.measured)
        .sum();
    assert_eq!(
        (report.report.wall.coverage.measured, treatment),
        (1, 1),
        "groups={:?} exclusions={:?}",
        report
            .groups
            .iter()
            .map(|group| (
                group.duration.driver.clone(),
                group.duration.pipeline_stage.clone(),
                group.duration.execution_kind.clone(),
                group.duration.experiment_arm.clone(),
                group.duration.wall.coverage.measured,
            ))
            .collect::<Vec<_>>(),
        report.exclusions
    );
}

#[test]
fn an_experiment_compares_arms_excludes_mixed_and_stopped_families_and_splits_by_driver() {
    let (_dir, db) = open_db();
    let product = create_product(&db);

    // Treatment: one merged family on claude whose first CI failed after a
    // revision, one merged on codex, one still open.
    let treated = family(&db, &product, "treated claude", "claude", TREATED);
    run(&db, &treated.first, 10, Some(1_000));
    poll(&db, &treated.root, "t1", "fail");
    let revision = create_test_chore(&db, &product, "revision");
    raw(&db)
        .execute(
            "UPDATE tasks SET kind='revision',parent_task_id=?2 WHERE id=?1",
            params![revision.id, treated.root.id],
        )
        .unwrap();
    let revision_execution = create_ready_chore_execution(&db, &revision.id);
    launch(&db, &revision_execution, "claude", TREATED);
    run(&db, &revision_execution, 20, Some(500));
    merged(&db, &treated);

    let treated_codex = family(&db, &product, "treated codex", "codex", TREATED);
    run(&db, &treated_codex.first, 10, Some(300));
    poll(&db, &treated_codex.root, "c1", "success");
    merged(&db, &treated_codex);

    let _open = family(&db, &product, "treated open", "claude", TREATED);

    // Control: one merged family whose run has no measurement.
    let control = family(&db, &product, "control", "claude", CONTROL);
    run(&db, &control.first, 10, None);
    poll(&db, &control.root, "k1", "success");
    merged(&db, &control);

    // Left out: a family whose revision launched under the other arm, one
    // whose experiment was stopped, and one that recorded nothing for it.
    let flipped = family(&db, &product, "flipped", "claude", TREATED);
    let flip = create_test_chore(&db, &product, "flip revision");
    raw(&db)
        .execute(
            "UPDATE tasks SET kind='revision',parent_task_id=?2 WHERE id=?1",
            params![flip.id, flipped.root.id],
        )
        .unwrap();
    launch(&db, &create_ready_chore_execution(&db, &flip.id), "claude", CONTROL);
    let _stopped = family(&db, &product, "stopped", "claude", STOPPED);
    let _unrelated = family(&db, &product, "unrelated", "claude", "{}");

    let records = db.family_outcome_records(Some("alpha"), None, None).unwrap();
    let outcomes = build_experiment_outcomes(Some("alpha"), &records);

    assert_eq!(
        (
            outcomes.mixed_families,
            outcomes.stopped_families,
            outcomes.not_enrolled_families,
            outcomes.not_recorded_families,
        ),
        (1, 1, 1, 0)
    );
    let treatment = arm(&outcomes, "treatment");
    assert_eq!(treatment.outcomes.families, 3);
    assert_eq!(treatment.outcomes.merged_families, 2);
    assert_eq!(treatment.outcomes.merge_rate, Some(2.0 / 3.0));
    assert_eq!(treatment.outcomes.revisions_before_merge, 1);
    assert_eq!(treatment.outcomes.revisions_per_merged_pr, Some(0.5));
    assert_eq!(treatment.outcomes.revisions, 1);
    assert_eq!(treatment.outcomes.revisions_per_family, Some(1.0 / 3.0));
    // First CI: claude's failed on its first head, codex's passed, the open one is unobserved.
    assert_eq!(treatment.outcomes.ci_observed_families, 2);
    assert_eq!(treatment.outcomes.first_attempt_ci_pass_rate, Some(0.5));
    // 1,500 and 300 tokens over the two merged families.
    assert_eq!(treatment.outcomes.tokens_per_merged_family, Some(900.0));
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
    assert_eq!(drivers, [("claude", 2, Some(1_500.0)), ("codex", 1, Some(300.0))]);

    let control = arm(&outcomes, "control");
    assert_eq!((control.outcomes.families, control.outcomes.merged_families), (1, 1));
    assert_eq!(control.outcomes.first_attempt_ci_pass_rate, Some(1.0));
    assert_eq!(control.outcomes.tokens_per_merged_family, None);
    assert_eq!(control.outcomes.merged_families_tokens_unmeasured, 1);
}

#[test]
fn without_an_experiment_every_family_gives_one_tokens_per_merged_pr_figure() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    for (name, tokens, arms) in [("one", 100, "{}"), ("two", 300, TREATED), ("three", 500, CONTROL)] {
        let family = family(&db, &product, name, "claude", arms);
        run(&db, &family.first, 10, Some(tokens));
        merged(&db, &family);
    }
    let outcomes = build_experiment_outcomes(None, &db.family_outcome_records(None, None, None).unwrap());
    assert_eq!(outcomes.arms.len(), 1);
    assert_eq!(outcomes.arms[0].arm, ALL_FAMILIES_ARM);
    assert_eq!(outcomes.arms[0].outcomes.families, 3);
    assert_eq!(outcomes.arms[0].outcomes.tokens_per_merged_family, Some(300.0));
}

#[test]
fn a_family_the_sol_share_enrolled_through_a_revision_keeps_its_sol_first_ci() {
    // The family ledger opens at the family's first launch; the Sol ledger at
    // its first Sol-eligible execution. Opening the first for every family must
    // not move the head the second judges CI on.
    let (_dir, db) = open_db();
    let product = create_product(&db);
    db.set_codex_sol_percentage(100).unwrap();
    let root = create_test_chore(&db, &product, "claude root");
    raw(&db)
        .execute(
            "UPDATE tasks SET pr_url=?2, status='in_review' WHERE id=?1",
            params![root.id, PR],
        )
        .unwrap();
    let original = create_ready_chore_execution(&db, &root.id);
    db.select_codex_sol_model(&original.id, false, ASTRA_MODEL).unwrap();
    launch(&db, &original, "claude", "{}");
    // The root's own first head passes CI before any Sol work exists.
    poll(&db, &root, "root-head", "success");

    let revision = create_test_chore(&db, &product, "codex revision");
    raw(&db)
        .execute(
            "UPDATE tasks SET kind='revision',parent_task_id=?2 WHERE id=?1",
            params![revision.id, root.id],
        )
        .unwrap();
    let revision_execution = create_ready_chore_execution(&db, &revision.id);
    assert_eq!(
        db.select_codex_sol_model(&revision_execution.id, true, ASTRA_MODEL)
            .unwrap(),
        SOL_MODEL
    );
    launch(&db, &revision_execution, "codex", "{}");
    raw(&db)
        .execute(
            "UPDATE work_executions SET created_at='20',started_at='20' WHERE id=?1",
            [&revision_execution.id],
        )
        .unwrap();
    // The Sol worker's push fails CI.
    poll(&db, &root, "fix-head", "fail");

    let sol = db.sol_comparison_records().unwrap();
    assert_eq!(sol.len(), 1);
    assert_eq!(
        sol[0].first_ci,
        Some(false),
        "Sol judges the first head after Sol enrolled"
    );
    let family = db.family_outcome_records(None, None, None).unwrap();
    assert_eq!(family.len(), 1);
    assert_eq!(
        family[0].first_ci,
        Some(true),
        "the family judges the first head after its first launch"
    );
    assert_eq!(family[0].first_driver.as_deref(), Some("claude"));
}

#[test]
fn historical_codex_family_matches_usage_report_after_driver_resolution() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let family = family(&db, &product, "historical Codex", "codex", TREATED);
    run(&db, &family.first, 10, Some(100_000));
    raw(&db)
        .execute("UPDATE tasks SET driver='codex' WHERE id=?1", [&family.root.id])
        .unwrap();
    raw(&db)
        .execute("UPDATE work_executions SET driver=NULL WHERE id=?1", [&family.first.id])
        .unwrap();
    raw(&db).execute("UPDATE work_runs SET output_tokens=5000,cache_creation_tokens=0,cache_read_tokens=80000 WHERE execution_id=?1", [&family.first.id]).unwrap();
    merged(&db, &family);
    let families = db.family_outcome_records(Some("alpha"), None, None).unwrap();
    assert_eq!(families[0].runs[0].driver.as_deref(), Some("codex"));
    let outcomes = build_experiment_outcomes(Some("alpha"), &families);
    let records = db.usage_records_for_window(0, 100).unwrap();
    let query = boss_usage_report::UsageRowsQuery::builder()
        .since_epoch_s(0)
        .until_epoch_s(100)
        .generated_at_epoch_s(100)
        .capture_start_epoch_s(0)
        .retention_max_age_secs(100)
        .build();
    let usage = boss_usage_report::build_usage_rows_report(&query, &records, None);
    assert_eq!(usage.overall.total_tokens, 105_000);
    assert_eq!(
        arm(&outcomes, "treatment").outcomes.tokens_per_merged_family,
        Some(usage.overall.total_tokens as f64)
    );
}

#[test]
fn large_duration_ledgers_load_keyless_members_and_count_off_stage_executions() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let f = family(&db, &product, "unassigned review", "claude", TREATED);
    stamp_execution(&db, &f.first, 100, Some(140), "pr_review");
    // Seed 260 ledger roots so the family ledger is well past the former 256-root cap.
    {
        let conn = raw(&db);
        for n in 0..260 {
            let root_id = format!("ledger-root-{n}");
            conn.execute(
                "INSERT INTO tasks (id, product_id, kind, name, status, created_at, updated_at)
                 VALUES (?1, ?2, 'chore', 'ledger filler', 'done', '50', '50')",
                params![root_id, product],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO pr_family_outcomes (work_item_id, opened_at, first_driver)
                 VALUES (?1, '50', 'claude')",
                params![root_id],
            )
            .unwrap();
        }
    }
    // Add a key-less child execution (NULL arms), a key-less root execution
    // (non-NULL JSON lacking `alpha`), a key-less review guide (NULL arms via
    // `owner_task_id`), and an unrelated non-family execution (NULL arms, must
    // not load).
    let revision = create_test_chore(&db, &product, "keyless child at large ledger");
    raw(&db)
        .execute(
            "UPDATE tasks SET kind='revision', parent_task_id=?2 WHERE id=?1",
            params![revision.id, f.root.id],
        )
        .unwrap();
    let keyless_child = create_ready_chore_execution(&db, &revision.id);
    stamp_execution(&db, &keyless_child, 100, Some(160), "chore_implementation");
    raw(&db)
        .execute(
            "UPDATE work_executions SET experiment_arms = NULL, driver = 'claude' WHERE id = ?1",
            params![keyless_child.id],
        )
        .unwrap();

    let keyless_other_exp = create_ready_chore_execution(&db, &f.root.id);
    stamp_execution(&db, &keyless_other_exp, 100, Some(150), "chore_implementation");
    raw(&db)
        .execute(
            "UPDATE work_executions SET experiment_arms = '{\"other\":\"treatment\"}', driver = 'claude' WHERE id = ?1",
            params![keyless_other_exp.id],
        )
        .unwrap();

    let keyless_guide = create_ready_chore_execution(&db, &f.root.id);
    stamp_execution(&db, &keyless_guide, 100, Some(155), "pr_review_guide");
    raw(&db)
        .execute(
            "UPDATE work_executions SET work_item_id = 'comparison-large', owner_task_id = ?2, experiment_arms = NULL, driver = 'claude' WHERE id = ?1",
            params![keyless_guide.id, f.root.id],
        )
        .unwrap();

    let non_family = create_test_chore(&db, &product, "non-family noise");
    let noise_exec = create_ready_chore_execution(&db, &non_family.id);
    stamp_execution(&db, &noise_exec, 100, Some(170), "chore_implementation");
    raw(&db)
        .execute(
            "UPDATE work_executions SET experiment_arms = NULL, driver = 'claude' WHERE id = ?1",
            params![noise_exec.id],
        )
        .unwrap();

    // No batch member means pre-merge review, rather than post-merge or supervisor.
    for stage in ["post_merge_review", "review_supervisor"] {
        let (records, off_stage) = db
            .usage_duration_records_for_window(100, 101, false, Some("alpha"), Some(stage))
            .unwrap();
        assert!(records.duration_executions.is_empty(), "{stage}");
        assert_eq!(off_stage, 1, "{stage}");
    }

    // For `review_guide`, the key-less guide owned by `f.root` loads via `owner_task_id`.
    let (guide_records, guide_off_stage) = db
        .usage_duration_records_for_window(100, 101, false, Some("alpha"), Some("review_guide"))
        .unwrap();
    assert_eq!(guide_records.duration_executions.len(), 1);
    assert_eq!(guide_records.duration_executions[0].execution_id, keyless_guide.id);
    assert_eq!(guide_off_stage, 1);

    // For `filed_work`, both key-less enrolled-family rows (NULL arms child and
    // non-NULL other-experiment root) load even with 261 ledger roots, while
    // the non-family noise execution stays out.
    let (records, off_stage) = db
        .usage_duration_records_for_window(100, 101, false, Some("alpha"), Some("filed_work"))
        .unwrap();
    let loaded_ids: std::collections::BTreeSet<&str> = records
        .duration_executions
        .iter()
        .map(|execution| execution.execution_id.as_str())
        .collect();
    let expected_ids: std::collections::BTreeSet<&str> = [keyless_child.id.as_str(), keyless_other_exp.id.as_str()]
        .into_iter()
        .collect();
    assert_eq!(loaded_ids, expected_ids);
    assert_eq!(off_stage, 1);
}

#[test]
fn live_no_pr_first_launch_from_comparison_records_does_not_move_verdict_or_families_guardrail() {
    use crate::cost_report::outcomes::{ExperimentOutcomesOptions, build_experiment_outcomes_with_options};
    use boss_protocol::ExperimentVerdictState;

    let (_dir, db) = open_db();
    let product = create_product(&db);
    let exp = "slim_worker_brief";
    let treated_json = r#"{"slim_worker_brief":"treatment"}"#;
    let control_json = r#"{"slim_worker_brief":"control"}"#;

    // Seed 15 settled merged families per arm with a clear token difference
    // (treatment cheaper than control) so the baseline verdict is Promising.
    for i in 0..15 {
        for (arm_label, arms_json, tokens) in [
            ("t", treated_json, 1_000 + i * 17),
            ("c", control_json, 10_000 + i * 17),
        ] {
            let f = family(&db, &product, &format!("{arm_label}-{i}"), "claude", arms_json);
            run(&db, &f.first, 100, Some(tokens));
            raw(&db)
                .execute(
                    "UPDATE work_runs SET cache_creation_tokens = 0, cache_read_tokens = 0 WHERE execution_id = ?1",
                    params![f.first.id],
                )
                .unwrap();
            raw(&db)
                .execute(
                    "UPDATE work_executions SET status = 'completed', started_at = '100', finished_at = '110' WHERE id = ?1",
                    params![f.first.id],
                )
                .unwrap();
            merged(&db, &f);
            raw(&db)
                .execute(
                    "UPDATE pr_family_outcomes SET merged_at = '200' WHERE work_item_id = ?1",
                    params![f.root.id],
                )
                .unwrap();
        }
    }

    // Add 40 new tasks whose first launch is still running and has no PR yet
    // (`exclusion = Some("no_pr")`, no loaded runs).
    let mut live_exec_ids = Vec::new();
    for i in 0..40 {
        let task = create_test_chore(&db, &product, format!("live-no-pr-{i}"));
        let exec = create_ready_chore_execution(&db, &task.id);
        launch(&db, &exec, "claude", treated_json);
        raw(&db)
            .execute(
                "UPDATE work_executions SET status = 'running', started_at = '150' WHERE id = ?1",
                params![exec.id],
            )
            .unwrap();
        live_exec_ids.push(exec.id);
    }

    let options = ExperimentOutcomesOptions {
        experiment: Some(exp),
        guardrail: Some(boss_feature_flags::GuardrailSample::Families),
        ..Default::default()
    };

    let (records, _) = db.experiment_comparison_records(exp, None, None).unwrap();
    let live_no_pr_records: Vec<_> = records
        .iter()
        .filter(|r| r.exclusion.as_deref() == Some("no_pr"))
        .collect();
    assert_eq!(live_no_pr_records.len(), 40);
    assert!(
        live_no_pr_records
            .iter()
            .all(|r| r.runs.is_empty() && !r.has_terminal_execution)
    );

    let live_health = build_experiment_outcomes_with_options(&records, &options)
        .health
        .unwrap()
        .overall;
    assert!(live_health.sample_ratio.warning);
    assert_eq!(live_health.arms[0].guardrail_projection.as_ref().unwrap().observed, 15);
    assert_eq!(
        live_health.verdict.as_ref().unwrap().state,
        ExperimentVerdictState::Promising
    );

    // Once those `no_pr` executions terminate (e.g. failed before opening a PR),
    // `experiment_comparison_records` marks `has_terminal_execution = true`,
    // advancing the Families guardrail and triggering the settled ratio veto.
    for exec_id in &live_exec_ids {
        raw(&db)
            .execute(
                "UPDATE work_executions SET status = 'failed', finished_at = '180' WHERE id = ?1",
                params![exec_id],
            )
            .unwrap();
    }

    let (settled_records, _) = db.experiment_comparison_records(exp, None, None).unwrap();
    assert!(
        settled_records
            .iter()
            .filter(|r| r.exclusion.as_deref() == Some("no_pr"))
            .all(|r| r.runs.is_empty() && r.has_terminal_execution)
    );
    let settled_health = build_experiment_outcomes_with_options(&settled_records, &options)
        .health
        .unwrap()
        .overall;
    assert_eq!(
        settled_health.arms[0].guardrail_projection.as_ref().unwrap().observed,
        55
    );
    let settled_verdict = settled_health.verdict.unwrap();
    assert_eq!(settled_verdict.state, ExperimentVerdictState::CannotTell);
    assert_eq!(
        settled_verdict.cannot_tell_reason.as_deref(),
        Some("arm sizes do not match the configured split")
    );
}
