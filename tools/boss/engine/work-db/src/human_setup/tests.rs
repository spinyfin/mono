use super::*;
use crate::gatekeeper_guard::GatekeeperBinding;
use crate::test_support::{create_execution_started_now, create_product, create_spawned_execution, open_db};
use boss_protocol::{
    CreateProjectInput, CreateTaskInput, GatekeeperResolution, ProposalKind, RequestExecutionInput, WorkItemPatch,
};

const PR: &str = "https://github.com/spinyfin/mono/pull/5798";

fn setup() -> RequiredHumanSetup {
    RequiredHumanSetup::builder()
        .action("Enable TestFlight releases")
        .nonfunctional_without("The release pipeline cannot sign or upload builds until Apple provisioning and Buildkite credentials exist.")
        .human_only_reason("Only the Apple account owner can sign in, accept Apple's terms and export the distribution credentials.")
        .steps(vec!["Create the app record in App Store Connect.".into(), "Create and export the provisioning profile and signing credential.".into(), "Add the four distribution secrets to Buildkite and create the release pipeline.".into()])
        .before_merge("Provision the Apple account and secrets before merge; enable the pipeline after merge.")
        .completion("The app record, provisioning profile, four secrets and enabled pipeline exist.")
        .build()
}

fn fixture(db: &WorkDb) -> (Task, String) {
    let product = create_product(db);
    let project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(&product)
                .name("Release to TestFlight")
                .goal("Ship the iOS app")
                .build(),
        )
        .unwrap();
    let origin = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product)
                .project_id(project.id)
                .name("Add TestFlight pipeline")
                .build(),
        )
        .unwrap();
    let execution = create_execution_started_now(db, &origin.id);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_url = ?2 WHERE id = ?1", params![origin.id, PR])
        .unwrap();
    (origin, execution)
}

fn submit(
    db: &WorkDb,
    origin: &Task,
    execution: &str,
    key: &str,
    human_setup: Option<&RequiredHumanSetup>,
    measurement: bool,
) -> String {
    let body = serde_json::json!({
        "category": "blocked", "blocker_kind": "credentials",
        "summary": if measurement { "Measure the scheduled release on a real Buildkite agent" } else { "Apple and Buildkite release provisioning" },
        "reason": "The worker has no Apple owner login or distribution credentials",
        "unblock_condition": "The account owner provisions Apple and Buildkite",
        "human_setup": human_setup,
    }).to_string();
    db.submit_worker_proposal(SubmitWorkerProposalInput {
        execution_id: execution,
        work_item_id: &origin.id,
        kind: ProposalKind::DeferredScope,
        payload_json: &body,
        idempotency_key: key,
    })
    .unwrap()
    .unwrap()
    .proposal
    .applied_ref
    .unwrap()
}

fn claim(db: &WorkDb, origin: &Task) -> GatekeeperBinding {
    db.enqueue_required_human_setup_reviews().unwrap();
    let event = db.get_active_gatekeeper_event_for_item(&origin.id).unwrap().unwrap();
    assert_eq!(event.trigger_kind, GatekeeperTriggerKind::RequiredHumanSetup);
    db.mark_gatekeeper_event_evaluating(&event.id, Some("setup-reviewer"))
        .unwrap()
        .unwrap();
    GatekeeperBinding {
        event_id: event.id,
        spawn_token: "setup-reviewer".into(),
    }
}

fn accept(db: &WorkDb, origin: &Task, setup: RequiredHumanSetup, existing: Option<String>) {
    db.resolve_gatekeeper_event(
        &claim(db, origin),
        "Required credentials keep release signing disabled; only the account owner can export them.",
        GatekeeperResolution::RequiredHumanSetup {
            setup: Some(Box::new(setup)),
            existing_task_id: existing,
        },
    )
    .unwrap();
}

fn human_tasks(db: &WorkDb, origin: &Task) -> Vec<Task> {
    let tasks = db
        .list_tasks(&origin.product_id, origin.project_id.as_deref(), None, false)
        .unwrap();
    let conn = db.connect().unwrap();
    tasks
        .into_iter()
        .map(|task| query_task(&conn, &task.id).unwrap().unwrap())
        .filter(|t| t.human_driven)
        .collect()
}

#[test]
fn provisioning_creates_one_human_task_but_measurement_only_records_a_rejection() {
    let (_dir, db) = open_db();
    let (origin, execution) = fixture(&db);
    let first = submit(&db, &origin, &execution, "provision", None, false);
    assert!(human_tasks(&db, &origin).is_empty());
    accept(&db, &origin, setup(), None);
    let tasks = human_tasks(&db, &origin);
    assert_eq!(tasks.len(), 1);
    let gate = &tasks[0];
    assert_eq!(gate.project_id, origin.project_id);
    assert!(gate.description.contains(PR));
    assert!(gate.description.contains("Before merge"));
    assert!(!gate.autostart);
    assert!(db.latest_execution_for_work_item(&gate.id).unwrap().is_none());
    assert!(
        db.request_execution(
            RequestExecutionInput::builder()
                .work_item_id(&gate.id)
                .explicit_start(true)
                .build()
        )
        .is_err()
    );
    assert!(db.origin_gap(&first).unwrap().is_some());

    let second = submit(&db, &origin, &execution, "measure", None, true);
    let reason = "Measurement is verification evidence, not setup required to make release signing functional.";
    db.resolve_gatekeeper_event(
        &claim(&db, &origin),
        reason,
        GatekeeperResolution::RequiredHumanSetup {
            setup: None,
            existing_task_id: None,
        },
    )
    .unwrap();
    assert_eq!(human_tasks(&db, &origin).len(), 1);
    assert!(db.origin_gap(&second).unwrap().is_some());
    let recorded: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT reason FROM required_human_setup_reviews WHERE gap_id = ?1 AND verdict = 'rejected'",
            [&second],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(recorded, reason);
}

#[test]
fn repeated_proposals_update_the_same_setup_and_closed_pr_archives_it() {
    let (_dir, db) = open_db();
    let (origin, execution) = fixture(&db);
    submit(&db, &origin, &execution, "first", Some(&setup()), false);
    accept(&db, &origin, setup(), None);
    let first_id = human_tasks(&db, &origin)[0].id.clone();
    let mut revised = setup();
    revised
        .steps
        .push("Enable the release schedule after the pipeline exists.".into());
    submit(&db, &origin, &execution, "second", Some(&revised), false);
    accept(&db, &origin, revised, None);
    let tasks = human_tasks(&db, &origin);
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].id, first_id);
    assert!(tasks[0].description.contains("Enable the release schedule"));
    db.mark_chore_pr_closed_unmerged(&origin.id, PR).unwrap();
    let gate = query_task(&db.connect().unwrap(), &first_id).unwrap().unwrap();
    assert_eq!(gate.status, TaskStatus::Archived);
    assert!(gate.archived_reason.unwrap().contains("closed without merging"));
    submit(&db, &origin, &execution, "after-close", Some(&setup()), false);
    db.enqueue_required_human_setup_reviews().unwrap();
    assert!(db.get_active_gatekeeper_event_for_item(&origin.id).unwrap().is_none());
}

#[test]
fn merges_into_plan_task_and_named_work_waits_until_human_completion() {
    let (_dir, db) = open_db();
    let (origin, execution) = fixture(&db);
    let plan = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(&origin.product_id)
                .project_id(origin.project_id.as_ref().unwrap())
                .name("Provision Apple distribution")
                .description("Keep the existing project setup instructions.")
                .human_driven(true)
                .autostart(false)
                .build(),
        )
        .unwrap();
    let dependent = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(&origin.product_id)
                .project_id(origin.project_id.as_ref().unwrap())
                .name("Publish first beta")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let running = create_spawned_execution(&db, &dependent.id, 4217);
    let mut setup = setup();
    setup.waiting_work_items.push(dependent.id.clone());
    submit(&db, &origin, &execution, "plan", Some(&setup), false);
    accept(&db, &origin, setup, Some(plan.id.clone()));
    let tasks = human_tasks(&db, &origin);
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].id, plan.id);
    assert!(
        tasks[0]
            .description
            .contains("Keep the existing project setup instructions.")
    );
    assert_eq!(db.get_execution(&running).unwrap().status, ExecutionStatus::Cancelled);
    let refused = db
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(&dependent.id)
                .explicit_start(true)
                .build(),
        )
        .unwrap_err();
    assert!(refused.to_string().contains("gated by"));
    let waiting = db.latest_execution_for_work_item(&dependent.id).unwrap().unwrap();
    assert_eq!(waiting.status, ExecutionStatus::WaitingDependency);
    db.update_work_item_as_actor(
        &plan.id,
        WorkItemPatch::builder()
            .status("done")
            .completion_summary("Apple provisioning and Buildkite setup are complete.")
            .build(),
        "human",
    )
    .unwrap();
    assert_eq!(db.get_execution(&waiting.id).unwrap().status, ExecutionStatus::Ready);
    assert!(db.latest_execution_for_work_item(&plan.id).unwrap().is_none());
}

#[test]
fn closing_the_pr_leaves_a_merged_into_plan_task_open_and_its_dependent_gated() {
    let (_dir, db) = open_db();
    let (origin, execution) = fixture(&db);
    let plan = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(&origin.product_id)
                .project_id(origin.project_id.as_ref().unwrap())
                .name("Provision Apple distribution")
                .description("Keep the existing project setup instructions.")
                .human_driven(true)
                .autostart(false)
                .build(),
        )
        .unwrap();
    let dependent = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(&origin.product_id)
                .project_id(origin.project_id.as_ref().unwrap())
                .name("Publish first beta")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let mut setup = setup();
    setup.waiting_work_items.push(dependent.id.clone());
    submit(&db, &origin, &execution, "plan", Some(&setup), false);
    accept(&db, &origin, setup, Some(plan.id.clone()));
    db.mark_chore_pr_closed_unmerged(&origin.id, PR).unwrap();
    let plan = query_task(&db.connect().unwrap(), &plan.id).unwrap().unwrap();
    assert_eq!(plan.status, TaskStatus::Todo);
    assert_eq!(plan.description, "Keep the existing project setup instructions.");
    let refused = db
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(&dependent.id)
                .explicit_start(true)
                .build(),
        )
        .unwrap_err();
    assert!(refused.to_string().contains("gated by"));
}

#[test]
fn reopening_a_closed_pr_reviews_the_accepted_gap_again_and_restores_setup() {
    let (_dir, db) = open_db();
    let (origin, execution) = fixture(&db);
    submit(&db, &origin, &execution, "first", Some(&setup()), false);
    accept(&db, &origin, setup(), None);
    let first_id = human_tasks(&db, &origin)[0].id.clone();
    db.mark_chore_pr_closed_unmerged(&origin.id, PR).unwrap();
    db.update_work_item_as_actor(
        &origin.id,
        WorkItemPatch::builder().status("in_review").build(),
        "human",
    )
    .unwrap();
    db.reopen_required_human_setup_pr(&origin.product_id, PR).unwrap();
    accept(&db, &origin, setup(), None);
    let open: Vec<_> = human_tasks(&db, &origin)
        .into_iter()
        .filter(|t| !t.status.is_terminal())
        .collect();
    assert_eq!(open.len(), 1);
    assert_ne!(open[0].id, first_id);
    assert!(open[0].description.contains(PR));
}

#[test]
fn closing_a_human_driven_origin_still_retires_its_setup() {
    let (_dir, db) = open_db();
    let (origin, execution) = fixture(&db);
    submit(&db, &origin, &execution, "first", Some(&setup()), false);
    accept(&db, &origin, setup(), None);
    let gate = human_tasks(&db, &origin)[0].id.clone();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET human_driven = 1 WHERE id = ?1", [&origin.id])
        .unwrap();
    db.mark_chore_pr_closed_unmerged(&origin.id, PR).unwrap();
    let gate = query_task(&db.connect().unwrap(), &gate).unwrap().unwrap();
    assert_eq!(gate.status, TaskStatus::Archived);
}

#[test]
fn setup_of_an_archived_or_deleted_origin_is_retired_when_its_pr_closes() {
    for deleted in [false, true] {
        for with_revision in [false, true] {
            let (_dir, db) = open_db();
            let (origin, execution) = fixture(&db);
            submit(&db, &origin, &execution, "first", Some(&setup()), false);
            accept(&db, &origin, setup(), None);
            let gate = human_tasks(&db, &origin)[0].id.clone();
            if with_revision {
                let revision = db
                    .create_task(
                        CreateTaskInput::builder()
                            .product_id(&origin.product_id)
                            .project_id(origin.project_id.as_ref().unwrap())
                            .name("Address review feedback")
                            .autostart(false)
                            .build(),
                    )
                    .unwrap();
                db.connect()
                    .unwrap()
                    .execute(
                        "UPDATE tasks SET kind = 'revision', parent_task_id = ?2, status = 'in_review' WHERE id = ?1",
                        params![revision.id, origin.id],
                    )
                    .unwrap();
            }
            let retire = if deleted {
                "UPDATE tasks SET deleted_at = '1' WHERE id = ?1"
            } else {
                "UPDATE tasks SET status = 'archived' WHERE id = ?1"
            };
            db.connect().unwrap().execute(retire, [&origin.id]).unwrap();
            let chains = db.list_orphaned_in_review_revision_chains().unwrap();
            assert_eq!(chains.len(), 1, "deleted={deleted} with_revision={with_revision}");
            db.end_orphaned_required_human_setup_pr(&chains[0], PrClose::ClosedUnmerged)
                .unwrap();
            let gate = query_task(&db.connect().unwrap(), &gate).unwrap().unwrap();
            assert_eq!(gate.status, TaskStatus::Archived);
        }
    }
}

#[test]
fn setup_verdicts_do_not_count_toward_the_autonomous_resolution_streak() {
    let (_dir, db) = open_db();
    let (origin, execution) = fixture(&db);
    for key in ["first", "second"] {
        submit(&db, &origin, &execution, key, Some(&setup()), false);
        accept(&db, &origin, setup(), None);
    }
    let conn = db.connect().unwrap();
    let streak = crate::gatekeeper::consecutive_autonomous_resolutions_in_tx(&conn, &origin.id).unwrap();
    assert_eq!(streak, 0);
}

#[test]
fn kill_switch_keeps_gap_only_and_refuses_an_inflight_acceptance() {
    let (_dir, db) = open_db();
    let (origin, execution) = fixture(&db);
    submit(&db, &origin, &execution, "queued", Some(&setup()), false);
    let binding = claim(&db, &origin);
    db.set_metadata(boss_feature_flags::REQUIRED_HUMAN_SETUP_TASKS_FLAG, "false")
        .unwrap();
    assert!(
        db.resolve_gatekeeper_event(
            &binding,
            "Setup required",
            GatekeeperResolution::RequiredHumanSetup {
                setup: Some(Box::new(setup())),
                existing_task_id: None
            }
        )
        .is_err()
    );
    let gap = submit(&db, &origin, &execution, "disabled", Some(&setup()), false);
    assert!(db.origin_gap(&gap).unwrap().is_some());
    let registered: bool = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM required_human_setup_reviews WHERE gap_id = ?1)",
            [&gap],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!registered);
    assert!(human_tasks(&db, &origin).is_empty());
}

#[test]
fn review_cannot_use_other_mutations_and_bad_dependents_roll_back_creation() {
    let (_dir, db) = open_db();
    let (origin, execution) = fixture(&db);
    submit(&db, &origin, &execution, "bad", Some(&setup()), false);
    let binding = claim(&db, &origin);
    assert!(
        db.resolve_gatekeeper_event(&binding, "Skip review", GatekeeperResolution::Answer { answer: None })
            .is_err()
    );
    let mut invalid = setup();
    invalid.waiting_work_items.push("task_missing".into());
    assert!(
        db.resolve_gatekeeper_event(
            &binding,
            "Required setup",
            GatekeeperResolution::RequiredHumanSetup {
                setup: Some(Box::new(invalid)),
                existing_task_id: None
            }
        )
        .is_err()
    );
    assert!(human_tasks(&db, &origin).is_empty());
    assert_eq!(
        db.get_gatekeeper_event(&binding.event_id).unwrap().unwrap().state,
        GatekeeperEventState::Evaluating
    );
}

#[test]
fn upgrade_preserves_work_and_installs_the_independent_setup_tables() {
    let (dir, db) = open_db();
    let (origin, _) = fixture(&db);
    {
        let conn = db.connect().unwrap();
        conn.execute_batch("DROP TABLE required_human_setup_reviews; DROP TABLE required_human_setup_prs;")
            .unwrap();
        conn.execute("DELETE FROM schema_migrations WHERE id = ?1", [MIGRATION_ID])
            .unwrap();
    }
    drop(db);
    let db = crate::test_support::open_with_cached_schema(dir.path().join("state.db")).unwrap();
    assert_eq!(
        query_task(&db.connect().unwrap(), &origin.id).unwrap().unwrap().name,
        origin.name
    );
    let execution = db.latest_execution_for_work_item(&origin.id).unwrap().unwrap();
    submit(&db, &origin, &execution.id, "after-upgrade", Some(&setup()), false);
    accept(&db, &origin, setup(), None);
    assert_eq!(human_tasks(&db, &origin).len(), 1);
}
