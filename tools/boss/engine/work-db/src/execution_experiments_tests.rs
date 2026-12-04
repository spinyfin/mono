use super::*;
use crate::launch_evidence::{LaunchEvidenceInput, TreatmentApplication, TreatmentApplications};
use crate::test_support::{create_ready_chore_execution, create_test_chore, create_test_product, open_db};

const ARMS: &str = r#"{"delta_rereview":"treatment","terse_worker_output":"treatment"}"#;

fn every_driver(_key: &str) -> Option<&'static [&'static str]> {
    None
}

fn launched_execution(db: &WorkDb, arms: Option<&str>) -> WorkExecution {
    let product = create_test_product(db);
    let task = create_test_chore(db, &product.id, "Experiments");
    let execution = create_ready_chore_execution(db, &task.id);
    db.record_execution_launch(&ExecutionLaunchRecord {
        execution_id: &execution.id,
        driver: "claude",
        model: "model",
        effort_level: None,
        experiment_arms: arms,
    })
    .unwrap();
    execution
}

fn record_launch(db: &WorkDb, execution: &WorkExecution, prompt: &str, applications: &TreatmentApplications) -> i64 {
    db.record_launch_evidence(
        &LaunchEvidenceInput::builder()
            .execution_id(&execution.id)
            .driver("claude")
            .model("model")
            .prompt(prompt)
            .arms(ARMS)
            .applications(applications)
            .transport("local")
            .build(),
    )
    .unwrap()
}

fn mixed_outcomes() -> TreatmentApplications {
    let mut applications = TreatmentApplications::new();
    applications.insert("terse_worker_output".into(), TreatmentApplication::Applied);
    applications.insert(
        "delta_rereview".into(),
        TreatmentApplication::NotApplied("review_role".into()),
    );
    applications
}

#[test]
fn an_execution_without_recorded_arms_reports_not_recorded() {
    let (_dir, db) = open_db();
    let execution = launched_execution(&db, None);
    let read = db.execution_experiments(&[&execution.id], &every_driver).unwrap();
    let experiments = &read[&execution.id];
    assert_eq!(experiments.arms, None);
    assert_eq!(experiments.launch, None);
}

#[test]
fn recorded_arms_and_launch_outcomes_are_read_back_without_redrawing() {
    let (_dir, db) = open_db();
    let execution = launched_execution(&db, Some(ARMS));
    let launch_id = record_launch(&db, &execution, "prompt", &mixed_outcomes());

    let read = db.execution_experiments(&[&execution.id], &every_driver).unwrap();
    let experiments = &read[&execution.id];
    let arms = experiments.arms.as_ref().expect("arms recorded");
    assert_eq!(arms["terse_worker_output"], "treatment");
    assert_eq!(arms["delta_rereview"], "treatment");
    let launch = experiments.launch.as_ref().expect("launch recorded");
    assert_eq!(launch.launch_id, launch_id);
    assert!(launch.applications["terse_worker_output"].applied);
    let not_applied = &launch.applications["delta_rereview"];
    assert!(!not_applied.applied);
    assert_eq!(not_applied.reason.as_deref(), Some("review_role"));
    // The family section is present for the run's PR family.
    assert!(experiments.family.is_some());
}

#[test]
fn unknown_executions_are_omitted_and_an_empty_request_reads_nothing() {
    let (_dir, db) = open_db();
    assert!(db.execution_experiments(&[], &every_driver).unwrap().is_empty());
    assert!(
        db.execution_experiments(&["exec_missing"], &every_driver)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn the_prompt_view_returns_the_persisted_prompt_with_its_outcomes() {
    let (_dir, db) = open_db();
    let execution = launched_execution(&db, Some(ARMS));
    let directive = "Keep your final report terse.";
    let launch_id = record_launch(
        &db,
        &execution,
        &format!("You are a worker.\n{directive}\n"),
        &mixed_outcomes(),
    );

    let view = db.launch_prompt_view(&execution.id, None, 1 << 20).unwrap();
    assert_eq!(view.state, LaunchPromptState::Recorded);
    assert!(view.prompt.as_deref().unwrap().contains(directive));
    let summary = view.launch.expect("launch summary");
    assert_eq!(summary.launch_id, launch_id);
    assert!(summary.applications["terse_worker_output"].applied);
    assert_eq!(
        summary.applications["delta_rereview"].reason.as_deref(),
        Some("review_role")
    );
    assert_eq!(summary.arms.unwrap()["terse_worker_output"], "treatment");
}

#[test]
fn the_prompt_view_selects_a_launch_and_reports_missing_and_pruned_prompts() {
    let (_dir, db) = open_db();
    let execution = launched_execution(&db, Some(ARMS));

    let none = db.launch_prompt_view(&execution.id, None, 1 << 20).unwrap();
    assert_eq!(none.state, LaunchPromptState::NotRecorded);
    assert!(none.launch.is_none() && none.prompt.is_none());

    let first = record_launch(&db, &execution, "first prompt", &mixed_outcomes());
    let second = record_launch(&db, &execution, "second prompt", &mixed_outcomes());
    let newest = db.launch_prompt_view(&execution.id, None, 1 << 20).unwrap();
    assert_eq!(newest.prompt.as_deref(), Some("second prompt"));
    let older = db.launch_prompt_view(&execution.id, Some(first), 1 << 20).unwrap();
    assert_eq!(older.prompt.as_deref(), Some("first prompt"));
    let absent = db
        .launch_prompt_view(&execution.id, Some(second + 100), 1 << 20)
        .unwrap();
    assert_eq!(absent.state, LaunchPromptState::NotRecorded);

    db.prune_launch_prompts(i64::MAX / 2, 1).unwrap();
    let pruned = db.launch_prompt_view(&execution.id, None, 1 << 20).unwrap();
    assert_eq!(pruned.state, LaunchPromptState::Pruned);
    assert!(pruned.prompt.is_none());
    assert!(pruned.launch.is_some(), "outcomes outlive the prompt body");

    assert!(db.launch_prompt_view("exec_missing", None, 1 << 20).is_err());
}

#[test]
fn family_attribution_distinguishes_enrolled_mixed_and_not_enrolled() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);

    // Enrolled: single launched execution (with a PR so report_eligible is true)
    // records treatment for `exp_a`, and omits `exp_other` -> unlisted is not_enrolled.
    let enrolled_task = create_test_chore(&db, &product.id, "Enrolled");
    let first = create_ready_chore_execution(&db, &enrolled_task.id);
    db.record_execution_launch(&ExecutionLaunchRecord {
        execution_id: &first.id,
        driver: "claude",
        model: "model",
        effort_level: None,
        experiment_arms: Some(r#"{"exp_a":"treatment"}"#),
    })
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/o/r/pull/1' WHERE id = ?1",
            [&enrolled_task.id],
        )
        .unwrap();

    let read = db.execution_experiments(&[&first.id], &every_driver).unwrap();
    let family = read[&first.id].family.as_ref().expect("family present");
    assert!(family.report_eligible);
    assert_eq!(family.first_execution_id.as_deref(), Some(first.id.as_str()));
    assert_eq!(family.unlisted_status, "not_enrolled");
    assert_eq!(family.experiments["exp_a"].status, "enrolled");
    assert_eq!(family.experiments["exp_a"].counted_arm.as_deref(), Some("treatment"));

    // Mixed: a second launched execution in the same family draws a different arm.
    let second = create_ready_chore_execution(&db, &enrolled_task.id);
    db.record_execution_launch(&ExecutionLaunchRecord {
        execution_id: &second.id,
        driver: "claude",
        model: "model",
        effort_level: None,
        experiment_arms: Some(r#"{"exp_a":"control"}"#),
    })
    .unwrap();
    let read_mixed = db.execution_experiments(&[&second.id], &every_driver).unwrap();
    let mixed_family = read_mixed[&second.id].family.as_ref().expect("family present");
    assert_eq!(mixed_family.first_execution_id.as_deref(), Some(first.id.as_str()));
    assert_eq!(mixed_family.experiments["exp_a"].status, "mixed");
    assert_eq!(mixed_family.experiments["exp_a"].counted_arm, None);

    // Not enrolled: launched execution recorded an empty arm set (`{}`).
    let unenrolled_task = create_test_chore(&db, &product.id, "NotEnrolled");
    let third = create_ready_chore_execution(&db, &unenrolled_task.id);
    db.record_execution_launch(&ExecutionLaunchRecord {
        execution_id: &third.id,
        driver: "claude",
        model: "model",
        effort_level: None,
        experiment_arms: Some("{}"),
    })
    .unwrap();
    let read_unenrolled = db.execution_experiments(&[&third.id], &every_driver).unwrap();
    let unenrolled_family = read_unenrolled[&third.id].family.as_ref().expect("family present");
    assert!(unenrolled_family.experiments.is_empty());
    assert_eq!(unenrolled_family.unlisted_status, "not_enrolled");
}
