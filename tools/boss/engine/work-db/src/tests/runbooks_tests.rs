use super::*;
use crate::runbooks::*;

fn task(db: &WorkDb) -> String {
    let product = make_revision_product(db, "runbooks");
    db.create_chore(
        CreateChoreInput::builder()
            .product_id(product)
            .name("Release setup")
            .description("Setup runbook")
            .human_driven(true)
            .build(),
    )
    .unwrap()
    .id
}

fn checked_step(id: &str) -> String {
    format!(
        "- [ ] Setup {{#{id} who=person after=none}}\n\n  ```runbook-check\n  kind: engine_state\n  query: ready\n  ```\n"
    )
}

fn manual_step() -> String {
    "- [ ] Seat the cable {#cable who=person after=none}\n\n  ```runbook-check\n  kind: none\n  reason: Cable seating has no observable sensor\n  ```\n".into()
}

fn result(db: &WorkDb, task: &str, step: &str, outcome: CheckOutcome) -> RunbookCheckResult {
    let state = db
        .get_runbook(task)
        .unwrap()
        .unwrap()
        .steps
        .into_iter()
        .find(|s| s.step_id == step)
        .unwrap();
    RunbookCheckResult::builder()
        .check_fingerprint_sha256(state.check_fingerprint_sha256)
        .outcome(outcome)
        .reason(CheckReason::Passive)
        .summary("Observed public state")
        .build()
}

fn state(db: &WorkDb, task: &str, step: &str) -> RunbookStepState {
    db.get_runbook(task)
        .unwrap()
        .unwrap()
        .steps
        .into_iter()
        .find(|s| s.step_id == step)
        .unwrap()
}

fn projection(db: &WorkDb, id: &str) -> Option<boss_protocol::NavigatorRunbook> {
    let conn = db.connect().unwrap();
    crate::runbook_projection::project(&conn, &query_task(&conn, id).unwrap().unwrap()).unwrap()
}

#[test]
fn runbooks_reconcile_preserves_truth_and_claims_are_not_truth() {
    let (_dir, db) = open_db();
    let id = task(&db);
    let source = checked_step("signing") + &manual_step();
    let run = db.reconcile_runbook(&id, &source, None).unwrap();
    db.record_runbook_claim(
        &run,
        "signing",
        &StepClaim {
            actor: "action".into(),
            at: "100".into(),
            note: "Action finished".into(),
        },
    )
    .unwrap();
    assert_eq!(state(&db, &id, "signing").state, StepState::Ready);
    assert_eq!(projection(&db, &id).unwrap().checked, 0);
    let mut pass = result(&db, &id, "signing", CheckOutcome::Pass);
    pass.detail = Some(StepEvidenceDetail {
        signing: None,
        verified_build: Some(VerifiedBuild {
            buildkite_build_number: 41,
            testflight_build_numbers: vec!["42".into()],
        }),
    });
    db.record_runbook_check(&run, "signing", &pass).unwrap();
    db.mark_unverifiable_step_done(&run, "cable", true).unwrap();
    let before = state(&db, &id, "signing");
    let reordered = manual_step() + &checked_step("signing").replace("Setup", "New prose");
    assert_eq!(db.reconcile_runbook(&id, &reordered, Some("runbook.md")).unwrap(), run);
    assert_eq!(state(&db, &id, "signing"), before);
    assert_eq!(state(&db, &id, "cable").state, StepState::UnverifiableDone);
    let changed = reordered.replace("query: ready", "query: new_contract");
    db.reconcile_runbook(&id, &changed, None).unwrap();
    assert!(state(&db, &id, "signing").check_stale);
    assert_eq!(state(&db, &id, "signing").satisfied_at, before.satisfied_at);
    assert!(!projection(&db, &id).unwrap().can_complete);
    assert!(db.record_runbook_check(&run, "signing", &pass).is_err());
    let fail = result(&db, &id, "signing", CheckOutcome::NotYetPresent);
    db.record_runbook_check(&run, "signing", &fail).unwrap();
    let regressed = state(&db, &id, "signing");
    assert_eq!(regressed.state, StepState::Regressed);
    assert!(regressed.regressed_at.is_some());
    assert_eq!(regressed.evidence_detail, before.evidence_detail);
    assert_eq!(projection(&db, &id).unwrap().regressed, 1);
    db.reconcile_runbook(&id, &manual_step(), None).unwrap();
    assert!(!state(&db, &id, "signing").active);
    let projected = projection(&db, &id).unwrap();
    assert_eq!(projected.applicable_total, 1);
    assert_eq!(projected.regressed, 0);
    assert!(projected.can_complete);
}

#[test]
fn runbooks_owner_done_undo_and_completion_are_distinct_from_checks() {
    let (_dir, db) = open_db();
    let id = task(&db);
    let run = db
        .reconcile_runbook(&id, &(checked_step("check") + &manual_step()), None)
        .unwrap();
    assert!(db.mark_unverifiable_step_done(&run, "check", true).is_err());
    assert!(db.mark_unverifiable_step_done(&run, "check", false).is_err());
    assert!(
        db.record_runbook_check(&run, "cable", &result(&db, &id, "cable", CheckOutcome::Pass))
            .is_err()
    );
    db.record_runbook_check(&run, "check", &result(&db, &id, "check", CheckOutcome::Pass))
        .unwrap();
    db.mark_unverifiable_step_done(&run, "cable", true).unwrap();
    assert!(projection(&db, &id).unwrap().can_complete);
    assert_ne!(
        db.get_task_including_deleted(&id).unwrap().unwrap().status,
        TaskStatus::Done
    );
    db.mark_unverifiable_step_done(&run, "cable", false).unwrap();
    assert_eq!(state(&db, &id, "cable").state, StepState::Ready);
    assert!(!projection(&db, &id).unwrap().can_complete);
    assert!(db.complete_owner_confirmed_runbook(&run).is_err());
    assert!(
        db.runbook_step_events(&run)
            .unwrap()
            .iter()
            .any(|e| e.event_kind == "owner_undo")
    );
    db.mark_unverifiable_step_done(&run, "cable", true).unwrap();
    db.complete_owner_confirmed_runbook(&run).unwrap();
    assert_eq!(
        db.get_task_including_deleted(&id).unwrap().unwrap().status,
        TaskStatus::Done
    );
}

#[test]
fn runbooks_checks_complete_and_switch_rejects_late_writes() {
    let (_dir, db) = open_db();
    let id = task(&db);
    let run = db.reconcile_runbook(&id, &checked_step("check"), None).unwrap();
    let pass = result(&db, &id, "check", CheckOutcome::Pass);
    db.set_runbook_surface(false).unwrap();
    assert!(db.require_runbook_surface().is_err());
    assert!(db.get_runbook(&id).is_err());
    assert!(projection(&db, &id).is_none());
    assert!(db.record_runbook_check(&run, "check", &pass).is_err());
    assert!(db.reconcile_runbook(&id, &checked_step("check"), None).is_err());
    assert!(db.mark_unverifiable_step_done(&run, "check", false).is_err());
    assert_ne!(
        db.get_task_including_deleted(&id).unwrap().unwrap().status,
        TaskStatus::Done
    );
    db.set_runbook_surface(true).unwrap();
    db.record_runbook_check(&run, "check", &pass).unwrap();
    let done = db.get_task_including_deleted(&id).unwrap().unwrap();
    assert_eq!(done.status, TaskStatus::Done);
    assert!(done.completion_summary.unwrap().contains("verified"));
}

#[test]
fn runbooks_passive_missing_is_quiet_but_explicit_failure_is_not() {
    let (_dir, db) = open_db();
    let id = task(&db);
    let source = checked_step("first") + &checked_step("second").replace("after=none", "after=first");
    let run = db.reconcile_runbook(&id, &source, None).unwrap();
    assert_eq!(state(&db, &id, "second").state, StepState::Blocked);
    let mut absent = result(&db, &id, "second", CheckOutcome::NotYetPresent);
    db.record_runbook_check(&run, "second", &absent).unwrap();
    assert_eq!(state(&db, &id, "second").state, StepState::Blocked);
    absent.reason = CheckReason::Explicit;
    db.record_runbook_check(&run, "second", &absent).unwrap();
    assert_eq!(state(&db, &id, "second").state, StepState::Failed);
    absent.reason = CheckReason::Passive;
    db.record_runbook_check(&run, "second", &absent).unwrap();
    assert_eq!(state(&db, &id, "second").state, StepState::Failed);
    db.record_runbook_check(&run, "second", &result(&db, &id, "second", CheckOutcome::Pass))
        .unwrap();
    assert_eq!(state(&db, &id, "second").state, StepState::Checked);
    assert_ne!(
        db.get_task_including_deleted(&id).unwrap().unwrap().status,
        TaskStatus::Done
    );
}

#[test]
fn runbooks_upgrade_and_restart_retain_state_and_audit() {
    let (dir, path) = disk_db_path("runbooks-upgrade");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute_batch("DROP TABLE runbook_step_events; DROP TABLE runbook_step_states; DROP TABLE runbook_runs;")
            .unwrap();
        conn.execute(
            "DELETE FROM schema_migrations WHERE id = ?1",
            [crate::runbook_schema::MIGRATION_ID],
        )
        .unwrap();
    }
    drop(db);
    let db = WorkDb::open(path.clone()).unwrap();
    let id = task(&db);
    let run = db
        .reconcile_runbook(&id, &(checked_step("signing") + &manual_step()), None)
        .unwrap();
    let mut pass = result(&db, &id, "signing", CheckOutcome::Pass);
    pass.detail = Some(StepEvidenceDetail {
        signing: Some(
            LocalSigningFacts::builder()
                .cert_subject_cn("Apple Distribution")
                .cert_team_id("TEAM")
                .cert_sha1_hex("public-fingerprint")
                .cert_not_after_ms(2000)
                .profile_name("Distribution")
                .profile_uuid("profile")
                .profile_team_id("TEAM")
                .profile_app_id("TEAM.app")
                .profile_get_task_allow(false)
                .profile_device_count(0)
                .profile_cert_sha1s(vec!["public-fingerprint".into()])
                .profile_expires_at_ms(3000)
                .build(),
        ),
        verified_build: None,
    });
    db.record_runbook_check(&run, "signing", &pass).unwrap();
    db.mark_unverifiable_step_done(&run, "cable", true).unwrap();
    let before = db.get_runbook(&id).unwrap().unwrap();
    let events = db.runbook_step_events(&run).unwrap();
    drop(db);
    let reopened = WorkDb::open(path).unwrap();
    assert_eq!(reopened.get_runbook(&id).unwrap().unwrap(), before);
    assert_eq!(reopened.runbook_step_events(&run).unwrap(), events);
    reopened.mark_unverifiable_step_done(&run, "cable", false).unwrap();
    assert_eq!(state(&reopened, &id, "cable").state, StepState::Ready);
    drop(dir);
}

#[test]
fn runbooks_actions_project_without_verifying_and_definition_edits_cancel_approval() {
    let (_dir, db) = open_db();
    let id = task(&db);
    let run = db.reconcile_runbook(&id, &checked_step("check"), None).unwrap();
    let digest = db.get_runbook(&id).unwrap().unwrap().definition_sha256;
    db.record_runbook_action(
        &run,
        "check",
        &digest,
        &RunbookActionUpdate::AwaitingApproval {
            proposal_json: r#"{"target":"release"}"#.into(),
        },
    )
    .unwrap();
    assert_eq!(projection(&db, &id).unwrap().awaiting_approval, 1);
    db.reconcile_runbook(
        &id,
        &checked_step("check").replace("query: ready", "query: different"),
        None,
    )
    .unwrap();
    assert!(state(&db, &id, "check").pending_proposal_json.is_none());
    assert!(
        db.record_runbook_action(&run, "check", &digest, &RunbookActionUpdate::Running)
            .is_err()
    );
    let digest = db.get_runbook(&id).unwrap().unwrap().definition_sha256;
    db.record_runbook_action(&run, "check", &digest, &RunbookActionUpdate::Running)
        .unwrap();
    assert_eq!(projection(&db, &id).unwrap().active_actions, 1);
    assert_eq!(projection(&db, &id).unwrap().checked, 0);
}

#[test]
fn runbooks_incremental_navigator_tracks_regressions_and_surface_toggle() {
    use super::board_projection_tests::check;
    let (_dir, db) = open_db();
    let id = task(&db);
    let product = db.get_task_including_deleted(&id).unwrap().unwrap().product_id;
    let run = db
        .reconcile_runbook(&id, &(checked_step("check") + &manual_step()), None)
        .unwrap();
    let mut model = None;
    check(&db, &product, &mut model, 100);
    db.record_runbook_check(&run, "check", &result(&db, &id, "check", CheckOutcome::Pass))
        .unwrap();
    check(&db, &product, &mut model, 100);
    db.record_runbook_check(&run, "check", &result(&db, &id, "check", CheckOutcome::NotYetPresent))
        .unwrap();
    check(&db, &product, &mut model, 100);
    let tree = model.as_ref().unwrap().tree();
    let card = tree.chores.iter().chain(&tree.tasks).find(|t| t.id == id).unwrap();
    let root = card.navigator.as_ref().unwrap().root.as_ref().unwrap();
    assert_eq!(root.section, boss_protocol::NavigatorSection::NeedsAttention);
    assert_eq!(root.runbook.as_ref().unwrap().regressed, 1);
    db.set_runbook_surface(false).unwrap();
    check(&db, &product, &mut model, 100);
    let tree = model.as_ref().unwrap().tree();
    let card = tree.chores.iter().chain(&tree.tasks).find(|t| t.id == id).unwrap();
    assert!(
        card.navigator
            .as_ref()
            .unwrap()
            .root
            .as_ref()
            .unwrap()
            .runbook
            .is_none()
    );
}

#[test]
fn runbooks_completion_respects_dependencies_and_parking() {
    let (_dir, db) = open_db();
    let id = task(&db);
    let dep = task(&db);
    db.add_dependency(AddDependencyInput {
        prerequisite: dep.clone(),
        dependent: id.clone(),
        relation: None,
    })
    .unwrap();
    let run = db.reconcile_runbook(&id, &checked_step("check"), None).unwrap();
    db.record_runbook_check(&run, "check", &result(&db, &id, "check", CheckOutcome::Pass))
        .unwrap();
    assert_ne!(
        db.get_task_including_deleted(&id).unwrap().unwrap().status,
        TaskStatus::Done
    );
    db.update_work_item(
        &dep,
        WorkItemPatch::builder()
            .status("done")
            .completion_summary("Ready")
            .build(),
    )
    .unwrap();
    db.update_work_item(&id, WorkItemPatch::builder().parked(true).build())
        .unwrap();
    db.record_runbook_check(&run, "check", &result(&db, &id, "check", CheckOutcome::Pass))
        .unwrap();
    assert_ne!(
        db.get_task_including_deleted(&id).unwrap().unwrap().status,
        TaskStatus::Done
    );
    db.update_work_item(&id, WorkItemPatch::builder().parked(false).build())
        .unwrap();
    db.record_runbook_check(&run, "check", &result(&db, &id, "check", CheckOutcome::Pass))
        .unwrap();
    assert_eq!(
        db.get_task_including_deleted(&id).unwrap().unwrap().status,
        TaskStatus::Done
    );
}
