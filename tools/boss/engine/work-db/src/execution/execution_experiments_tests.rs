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
    db.record_execution_launch(
        &ExecutionLaunchRecord::builder()
            .execution_id(&execution.id)
            .driver("claude")
            .model("model")
            .maybe_experiment_arms(arms)
            .build(),
    )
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
    applications.insert(
        "terse_worker_output".into(),
        TreatmentApplication::applied(Some("instructions")),
    );
    applications.insert(
        "delta_rereview".into(),
        TreatmentApplication::not_applied("review_role"),
    );
    applications
}

#[test]
fn an_execution_without_recorded_arms_reports_not_recorded() {
    let (_dir, db) = open_db();
    let execution = launched_execution(&db, None);
    let read = db.execution_experiments(&[&execution.id], &every_driver, true).unwrap();
    let experiments = &read[&execution.id];
    assert_eq!(experiments.arms, None);
    assert_eq!(experiments.launch, None);
}

#[test]
fn recorded_arms_and_launch_outcomes_are_read_back_without_redrawing() {
    let (_dir, db) = open_db();
    let execution = launched_execution(&db, Some(ARMS));
    let launch_id = record_launch(&db, &execution, "prompt", &mixed_outcomes());

    let read = db.execution_experiments(&[&execution.id], &every_driver, true).unwrap();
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
    assert!(db.execution_experiments(&[], &every_driver, true).unwrap().is_empty());
    assert!(
        db.execution_experiments(&["exec_missing"], &every_driver, true)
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
        summary.applications["terse_worker_output"].channel.as_deref(),
        Some("instructions")
    );
    assert_eq!(
        summary.applications["delta_rereview"].reason.as_deref(),
        Some("review_role")
    );
    assert_eq!(summary.applications["delta_rereview"].channel, None);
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
    db.record_execution_launch(
        &ExecutionLaunchRecord::builder()
            .execution_id(&first.id)
            .driver("claude")
            .model("model")
            .experiment_arms(r#"{"exp_a":"treatment"}"#)
            .build(),
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/o/r/pull/1' WHERE id = ?1",
            [&enrolled_task.id],
        )
        .unwrap();

    let read = db.execution_experiments(&[&first.id], &every_driver, true).unwrap();
    let family = read[&first.id].family.as_ref().expect("family present");
    assert!(family.report_eligible);
    assert_eq!(family.first_execution_id.as_deref(), Some(first.id.as_str()));
    assert_eq!(family.unlisted_status, FamilyEnrolmentStatus::NotEnrolled);
    assert_eq!(family.experiments["exp_a"].status, FamilyEnrolmentStatus::Enrolled);
    assert_eq!(family.experiments["exp_a"].counted_arm.as_deref(), Some("treatment"));

    // Mixed: a second launched execution in the same family draws a different arm.
    let second = create_ready_chore_execution(&db, &enrolled_task.id);
    db.record_execution_launch(
        &ExecutionLaunchRecord::builder()
            .execution_id(&second.id)
            .driver("claude")
            .model("model")
            .experiment_arms(r#"{"exp_a":"control"}"#)
            .build(),
    )
    .unwrap();
    let read_mixed = db.execution_experiments(&[&second.id], &every_driver, true).unwrap();
    let mixed_family = read_mixed[&second.id].family.as_ref().expect("family present");
    assert_eq!(mixed_family.first_execution_id.as_deref(), Some(first.id.as_str()));
    assert_eq!(mixed_family.experiments["exp_a"].status, FamilyEnrolmentStatus::Mixed);
    assert_eq!(mixed_family.experiments["exp_a"].counted_arm, None);

    // Not enrolled: launched execution recorded an empty arm set (`{}`).
    let unenrolled_task = create_test_chore(&db, &product.id, "NotEnrolled");
    let third = create_ready_chore_execution(&db, &unenrolled_task.id);
    db.record_execution_launch(
        &ExecutionLaunchRecord::builder()
            .execution_id(&third.id)
            .driver("claude")
            .model("model")
            .experiment_arms("{}")
            .build(),
    )
    .unwrap();
    let read_unenrolled = db.execution_experiments(&[&third.id], &every_driver, true).unwrap();
    let unenrolled_family = read_unenrolled[&third.id].family.as_ref().expect("family present");
    assert!(unenrolled_family.experiments.is_empty());
    assert_eq!(unenrolled_family.unlisted_status, FamilyEnrolmentStatus::NotEnrolled);
}

#[test]
fn family_first_driver_follows_outcome_ledger_when_launch_sort_order_differs() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, &product.id, "Ledger driver wins");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/o/r/pull/9' WHERE id = ?1",
            [&task.id],
        )
        .unwrap();

    // First launch opens the outcome ledger with first_driver = "codex".
    let ledger_opener = create_ready_chore_execution(&db, &task.id);
    db.record_execution_launch(
        &ExecutionLaunchRecord::builder()
            .execution_id(&ledger_opener.id)
            .driver("codex")
            .model("model")
            .experiment_arms(r#"{"exp_codex":"treatment","exp_claude":"treatment"}"#)
            .build(),
    )
    .unwrap();

    // A second execution launches with "claude" but carries an earlier timestamp,
    // so it sorts first in `launches` even though the ledger recorded "codex".
    let earlier_sorted = create_ready_chore_execution(&db, &task.id);
    db.record_execution_launch(
        &ExecutionLaunchRecord::builder()
            .execution_id(&earlier_sorted.id)
            .driver("claude")
            .model("model")
            .experiment_arms(r#"{"exp_codex":"treatment","exp_claude":"treatment"}"#)
            .build(),
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET started_at = '100', created_at = '100' WHERE id = ?1",
            [&earlier_sorted.id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET started_at = '200', created_at = '200' WHERE id = ?1",
            [&ledger_opener.id],
        )
        .unwrap();

    let scope = |key: &str| match key {
        "exp_codex" => Some(&["codex"][..]),
        "exp_claude" => Some(&["claude"][..]),
        _ => None,
    };

    let read = db.execution_experiments(&[&ledger_opener.id], &scope, true).unwrap();
    let family = read[&ledger_opener.id].family.as_ref().expect("family present");
    // `first_execution_id` still reflects timestamp order, while driver-scoped
    // enrolment follows `pr_family_outcomes.first_driver` ("codex"), matching
    // `family_outcome_records`.
    assert_eq!(family.first_execution_id.as_deref(), Some(earlier_sorted.id.as_str()));
    assert_eq!(family.experiments["exp_codex"].status, FamilyEnrolmentStatus::Enrolled);
    assert_eq!(
        family.experiments["exp_codex"].counted_arm.as_deref(),
        Some("treatment")
    );
    assert_eq!(
        family.experiments["exp_claude"].status,
        FamilyEnrolmentStatus::NotApplicable
    );
    assert_eq!(family.experiments["exp_claude"].counted_arm, None);

    // Cross-check directly against the outcome ledger read used by `boss cost experiment`.
    let ledger = db.family_outcome_records(Some("exp_codex"), None, None).unwrap();
    assert_eq!(ledger.len(), 1);
    assert_eq!(ledger[0].first_driver.as_deref(), Some("codex"));
    assert_eq!(
        experiment_enrolment(
            &ledger[0].launch_arms,
            ledger[0].first_driver.as_deref(),
            scope("exp_codex"),
            true
        ),
        Enrolment::Arm("treatment")
    );
}

#[test]
fn corrupted_launch_applications_json_degrades_consistently_across_reads() {
    let (_dir, db) = open_db();
    let execution = launched_execution(&db, Some(ARMS));
    let launch_id = record_launch(&db, &execution, "persisted prompt body", &mixed_outcomes());
    db.connect()
        .unwrap()
        .execute(
            "UPDATE worker_launch_evidence SET applications = '{corrupt-json' WHERE id = ?1",
            [launch_id],
        )
        .unwrap();

    // `execution_experiments` treats unreadable outcomes as missing launch evidence.
    let read = db.execution_experiments(&[&execution.id], &every_driver, true).unwrap();
    assert_eq!(read[&execution.id].launch, None);

    // `launch_prompt_view` still returns the launch metadata and prompt body with empty applications.
    let view = db.launch_prompt_view(&execution.id, None, 1 << 20).unwrap();
    assert_eq!(view.state, LaunchPromptState::Recorded);
    assert_eq!(view.prompt.as_deref(), Some("persisted prompt body"));
    let summary = view.launch.expect("launch summary");
    assert_eq!(summary.launch_id, launch_id);
    assert!(summary.applications.is_empty());
}

#[test]
fn a_recorded_kiro_family_follows_enrol_kiro_and_a_non_kiro_family_stays_enrolled() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let kiro_task = create_test_chore(&db, &product.id, "Kiro");
    let kiro = create_ready_chore_execution(&db, &kiro_task.id);
    db.record_execution_launch(
        &ExecutionLaunchRecord::builder()
            .execution_id(&kiro.id)
            .driver("kiro")
            .model("model")
            .experiment_arms(r#"{"exp_a":"treatment"}"#)
            .build(),
    )
    .unwrap();
    let claude_task = create_test_chore(&db, &product.id, "Claude");
    let claude = create_ready_chore_execution(&db, &claude_task.id);
    db.record_execution_launch(
        &ExecutionLaunchRecord::builder()
            .execution_id(&claude.id)
            .driver("claude")
            .model("model")
            .experiment_arms(r#"{"exp_a":"treatment"}"#)
            .build(),
    )
    .unwrap();

    let ids = [kiro.id.as_str(), claude.id.as_str()];
    let on = db.execution_experiments(&ids, &every_driver, true).unwrap();
    assert_eq!(
        on[&kiro.id].family.as_ref().unwrap().experiments["exp_a"].status,
        FamilyEnrolmentStatus::Enrolled
    );
    assert_eq!(
        on[&claude.id].family.as_ref().unwrap().experiments["exp_a"].status,
        FamilyEnrolmentStatus::Enrolled
    );

    let off = db.execution_experiments(&ids, &every_driver, false).unwrap();
    assert_eq!(
        off[&kiro.id].family.as_ref().unwrap().experiments["exp_a"].status,
        FamilyEnrolmentStatus::NotApplicable
    );
    assert_eq!(
        off[&claude.id].family.as_ref().unwrap().experiments["exp_a"].status,
        FamilyEnrolmentStatus::Enrolled
    );
}
