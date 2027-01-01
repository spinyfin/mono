//! Parks with a wake time (`crate::park_wake`).

use super::*;
use crate::test_support::seed_review_guide_series;
use boss_engine_utils::epoch_time::now_epoch_secs;
use boss_engine_utils::iso8601::format_epoch_iso8601;
use boss_protocol::{
    AddDependencyInput, ParkWake, ReviewBatchPhase, ReviewClassification, ReviewLanguageBucket, ReviewProfile,
};

const REASON: &str = "needs seven days of builds";

fn next_week() -> i64 {
    now_epoch_secs() + 7 * 86_400
}

fn park_until(db: &WorkDb, id: &str, wake: i64) -> ParkOutcome {
    let wake = ParkWake::At(format_epoch_iso8601(wake));
    db.park_work_item_with_wake(id, true, Some(REASON), Some(&wake), LAST_STATUS_ACTOR_HUMAN)
        .unwrap()
}

fn latest_execution(db: &WorkDb, id: &str) -> Option<WorkExecution> {
    query_latest_execution_for_work_item(&db.connect().unwrap(), id).unwrap()
}

/// The events the item's history records for its wake, oldest first.
fn wake_events(db: &WorkDb, id: &str) -> Vec<String> {
    db.work_item_history_snapshot(id)
        .unwrap()
        .audit_rows
        .into_iter()
        .filter(|row| row.property == "park_schedule")
        .map(|row| {
            let payload: serde_json::Value = serde_json::from_str(row.new_value.as_deref().unwrap()).unwrap();
            payload["event"].as_str().unwrap().to_owned()
        })
        .collect()
}

fn woken_ids(db: &WorkDb, now: i64) -> Vec<String> {
    db.wake_due_parks(now)
        .unwrap()
        .into_iter()
        .map(|park| park.work_item_id)
        .collect()
}

/// A chore with a worker on it, as an owner would find one to park.
fn running_chore(db: &WorkDb, product: &str) -> (String, String) {
    let id = create_test_chore_manual(db, product, "measure").id;
    let execution = create_ready_chore_execution(db, id.clone());
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'running' WHERE id = ?1",
        [&execution.id],
    )
    .unwrap();
    conn.execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&id])
        .unwrap();
    (id, execution.id)
}

#[test]
fn item_wakes_at_its_time_once_and_gets_a_new_run() {
    let (_dir, db, product) = fixture();
    let (id, running) = running_chore(&db, &product);
    let wake = next_week();

    let outcome = park_until(&db, &id, wake);
    assert_eq!(outcome.released_executions, std::slice::from_ref(&running));
    assert_eq!(latest_execution(&db, &id).unwrap().status, ExecutionStatus::Cancelled);
    assert_eq!(get_task(&db, &id).parked_until, Some(wake.to_string()));
    assert_eq!(db.next_park_wake().unwrap(), Some(wake));
    // A reconcile while parked starts nothing.
    db.reconcile_item_execution(&id).unwrap();
    assert_eq!(latest_execution(&db, &id).unwrap().id, running);

    assert!(woken_ids(&db, wake - 1).is_empty());
    assert_eq!(woken_ids(&db, wake), std::slice::from_ref(&id));
    assert!(woken_ids(&db, wake).is_empty());
    assert_eq!(db.next_park_wake().unwrap(), None);

    let task = get_task(&db, &id);
    assert!(!task.is_parked());
    assert_eq!(task.parked_until, None);
    for expected in [
        "## Parked and resumed".to_owned(),
        format!("until {}", format_epoch_iso8601(wake)),
        format!("Reason: {REASON}"),
        "It resumed at its scheduled time.".to_owned(),
        "Do not ask again".to_owned(),
    ] {
        assert!(task.description.contains(&expected), "{expected}: {}", task.description);
    }
    db.reconcile_item_execution(&id).unwrap();
    let next = latest_execution(&db, &id).unwrap();
    assert_ne!(next.id, running);
    assert_eq!(next.status, ExecutionStatus::Ready);
    assert_eq!(wake_events(&db, &id), ["scheduled", "woken"]);
}

#[test]
fn a_wake_missed_while_the_engine_was_down_fires_once_after_restart() {
    let (dir, db, product) = fixture();
    let chore = create_test_chore_manual(&db, &product, "measure").id;
    let wake = next_week();
    park_until(&db, &chore, wake);
    drop(db);

    let db = WorkDb::open_existing(dir.path().join("state.db")).unwrap();
    assert_eq!(db.next_park_wake().unwrap(), Some(wake));
    assert_eq!(woken_ids(&db, wake + 3 * 86_400), std::slice::from_ref(&chore));
    drop(db);

    let db = WorkDb::open_existing(dir.path().join("state.db")).unwrap();
    assert!(woken_ids(&db, wake + 4 * 86_400).is_empty());
    assert_eq!(wake_events(&db, &chore), ["scheduled", "woken"]);
}

#[test]
fn starting_early_cancels_the_wake() {
    let (_dir, db, product) = fixture();
    let (id, parked_run) = running_chore(&db, &product);
    let wake = next_week();
    park_until(&db, &id, wake);

    unpark(&db, &id).unwrap();

    let task = get_task(&db, &id);
    assert!(!task.is_parked());
    assert_eq!(task.parked_until, None);
    assert!(task.description.contains("The owner started it early."));
    db.reconcile_item_execution(&id).unwrap();
    assert_ne!(latest_execution(&db, &id).unwrap().id, parked_run);
    assert!(woken_ids(&db, wake + 1).is_empty());
    assert_eq!(wake_events(&db, &id), ["scheduled", "started_early"]);
}

#[test]
fn starting_early_records_the_caller_basis_as_you() {
    let (_dir, db, product) = fixture();
    let (id, _) = running_chore(&db, &product);
    park_until(&db, &id, next_week());
    let basis = "rpc:park_work_item peer=mac_app pid=20";
    db.park_work_item_with_wake_and_basis(&id, false, None, None, LAST_STATUS_ACTOR_HUMAN, Some(basis))
        .unwrap();
    let started = db
        .work_item_history_snapshot(&id)
        .unwrap()
        .audit_rows
        .into_iter()
        .find(|row| {
            row.property == "park_schedule"
                && row
                    .new_value
                    .as_deref()
                    .is_some_and(|value| value.contains("started_early"))
        })
        .expect("start-early writes a park_schedule row");
    assert_eq!(started.actor, LAST_STATUS_ACTOR_HUMAN);
    assert_eq!(started.basis, basis);
    assert_eq!(
        boss_protocol::actor_subject_with_basis(&started.actor, Some(&started.basis)),
        "You"
    );
}

#[test]
fn a_changed_date_replaces_the_wake() {
    let (_dir, db, product) = fixture();
    let chore = create_test_chore_manual(&db, &product, "measure").id;
    let first = next_week();
    let second = first + 86_400;
    park_until(&db, &chore, first);
    park_until(&db, &chore, second);
    // Repeating the same date records nothing.
    park_until(&db, &chore, second);

    assert!(woken_ids(&db, first).is_empty());
    assert_eq!(db.next_park_wake().unwrap(), Some(second));
    assert_eq!(woken_ids(&db, second), std::slice::from_ref(&chore));
    assert_eq!(wake_events(&db, &chore), ["scheduled", "changed", "woken"]);
}

#[test]
fn removing_the_date_leaves_the_item_parked_until_started() {
    let (_dir, db, product) = fixture();
    let (id, parked_run) = running_chore(&db, &product);
    let wake = next_week();
    park_until(&db, &id, wake);

    db.park_work_item_with_wake(&id, true, None, Some(&ParkWake::Clear), LAST_STATUS_ACTOR_HUMAN)
        .unwrap();

    assert!(get_task(&db, &id).is_parked());
    assert_eq!(db.next_park_wake().unwrap(), None);
    assert!(woken_ids(&db, wake + 1).is_empty());

    // The park still stopped a worker, so starting it restarts the work.
    unpark(&db, &id).unwrap();
    assert!(
        get_task(&db, &id)
            .description
            .contains("with no wake time (it was removed)")
    );
    db.reconcile_item_execution(&id).unwrap();
    assert_ne!(latest_execution(&db, &id).unwrap().id, parked_run);
    assert_eq!(wake_events(&db, &id), ["scheduled", "removed", "started_early"]);
}

#[test]
fn a_wake_does_not_lift_or_bypass_a_dispatch_pause() {
    use boss_engine_storage_values::dispatch_pause::METADATA_KEY_DISPATCH_PAUSED;
    let (_dir, db, product) = fixture();
    let (id, _) = running_chore(&db, &product);
    let wake = next_week();
    park_until(&db, &id, wake);
    db.set_metadata(METADATA_KEY_DISPATCH_PAUSED, "1").unwrap();

    assert_eq!(woken_ids(&db, wake), std::slice::from_ref(&id));
    db.reconcile_item_execution(&id).unwrap();

    {
        let conn = db.connect().unwrap();
        let pause = crate::dispatch_admission::PersistedPause::load(&conn)
            .unwrap()
            .expect("still paused");
        assert!(pause.holds(&conn, &id).unwrap());
    }
    let queued = latest_execution(&db, &id).unwrap();
    assert_eq!(queued.status, ExecutionStatus::Ready);
    assert!(!queued.force_launched && !queued.operator_forced_admission);
}

#[test]
fn an_unfinished_prerequisite_still_holds_the_item_after_the_wake() {
    let (_dir, db, product) = fixture();
    let prerequisite = create_test_chore_manual(&db, &product, "prerequisite").id;
    let chore = create_test_chore_manual(&db, &product, "dependent").id;
    db.add_dependency(AddDependencyInput {
        dependent: chore.clone(),
        prerequisite,
        relation: None,
    })
    .unwrap();
    let wake = next_week();
    park_until(&db, &chore, wake);

    assert_eq!(woken_ids(&db, wake), std::slice::from_ref(&chore));
    db.reconcile_item_execution(&chore).unwrap();

    let task = get_task(&db, &chore);
    assert!(!task.is_parked());
    assert_eq!(task.status, TaskStatus::Blocked);
    assert!(latest_execution(&db, &chore).is_none_or(|execution| execution.status != ExecutionStatus::Ready));
}

#[test]
fn finishing_archiving_or_deleting_cancels_the_wake() {
    for change in ["status = 'done'", "status = 'archived'", "deleted_at = '1'"] {
        let (_dir, db, product) = fixture();
        let chore = create_test_chore_manual(&db, &product, "measure").id;
        let wake = next_week();
        park_until(&db, &chore, wake);

        db.connect()
            .unwrap()
            .execute(&format!("UPDATE tasks SET {change} WHERE id = ?1"), [&chore])
            .unwrap();

        assert_eq!(db.next_park_wake().unwrap(), None, "{change}");
        assert!(woken_ids(&db, wake).is_empty(), "{change}");
        let cancelled: bool = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM park_schedule_events WHERE work_item_id = ?1 AND event = 'cancelled')",
                [&chore],
                |row| row.get(0),
            )
            .unwrap();
        assert!(cancelled, "{change}");
    }
}

#[test]
fn a_wake_after_a_clock_change_fires_at_the_instant_named() {
    let (_dir, db, product) = fixture();
    let chore = create_test_chore_manual(&db, &product, "measure").id;
    // 09:00 in Stockholm on the day its clocks go forward, so two hours ahead
    // of UTC although the park is made while the offset is one hour.
    let wake = ParkWake::At("2099-03-29T09:00:00+02:00".to_owned());
    db.park_work_item_with_wake(&chore, true, None, Some(&wake), LAST_STATUS_ACTOR_HUMAN)
        .unwrap();
    let instant = 4_078_450_800;

    assert_eq!(db.next_park_wake().unwrap(), Some(instant));
    assert!(woken_ids(&db, instant - 1).is_empty());
    assert_eq!(woken_ids(&db, instant), std::slice::from_ref(&chore));
}

#[test]
fn a_past_wake_time_is_refused_without_parking() {
    let (_dir, db, product) = fixture();
    let chore = create_test_chore_manual(&db, &product, "measure").id;
    let wake = ParkWake::At("2000-01-01T00:00:00Z".to_owned());

    let error = db
        .park_work_item_with_wake(&chore, true, None, Some(&wake), LAST_STATUS_ACTOR_HUMAN)
        .unwrap_err();

    assert!(format!("{error:#}").contains("that time has passed"), "{error:#}");
    assert!(!get_task(&db, &chore).is_parked());
}

fn set_status(db: &WorkDb, execution_id: &str, status: &str) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = ?2 WHERE id = ?1",
            [execution_id, status],
        )
        .unwrap();
}

fn status_of(db: &WorkDb, execution_id: &str) -> ExecutionStatus {
    query_execution(&db.connect().unwrap(), execution_id)
        .unwrap()
        .unwrap()
        .status
}

fn member_execution_ids(db: &WorkDb, batch_id: &str) -> Vec<String> {
    db.review_batch_members(batch_id)
        .unwrap()
        .into_iter()
        .filter_map(|member| member.execution_id)
        .collect()
}

#[test]
fn parking_releases_a_running_review_and_the_wake_restarts_it() {
    let (_dir, db, product) = fixture();
    let chore = create_test_chore_manual(&db, &product, "under review").id;
    let input = ReviewBatchCreateInput::builder()
        .cycle_root_id(chore.clone())
        .base_sha("base-sha")
        .classification(
            ReviewClassification::builder()
                .changed_files(vec!["src/lib.rs".to_owned()])
                .complexity_flags(vec![])
                .has_production_code(true)
                .metadata_missing(vec![])
                .production_languages(vec![ReviewLanguageBucket::Rust])
                .profile(ReviewProfile::Light)
                .subsystem_buckets(vec![])
                .additions(1)
                .deletions(0)
                .build(),
        )
        .phase(ReviewBatchPhase::PreMerge)
        .pr_number(42)
        .pr_url("https://github.com/example/repo/pull/42")
        .target_sha("head-sha")
        .build();
    let ReviewBatchDispatch::Created { batch, executions } = db
        .create_pre_merge_review_batch(input, "https://github.com/example/repo")
        .unwrap()
    else {
        panic!("expected a new review batch")
    };
    let review = executions[0].id.clone();
    set_status(&db, &review, "running");
    let members_before = db.review_batch_members(&batch.id).unwrap().len();
    let wake = next_week();

    let outcome = park_until(&db, &chore, wake);

    assert!(outcome.released_executions.contains(&review));
    let cancelled_ids = member_execution_ids(&db, &batch.id);
    assert!(
        cancelled_ids
            .iter()
            .all(|id| status_of(&db, id) == ExecutionStatus::Cancelled)
    );
    // While parked, neither re-admission nor the stale reaper touches it.
    // Recovery must not replace the park-cancelled executions with Ready ones.
    let execution_count = |db: &WorkDb| -> i64 {
        db.connect()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM work_executions", [], |row| row.get(0))
            .unwrap()
    };
    let executions_while_parked = execution_count(&db);
    db.reconcile_review_batches_for_quota().unwrap();
    assert_eq!(execution_count(&db), executions_while_parked);
    assert_eq!(member_execution_ids(&db, &batch.id), cancelled_ids);
    assert!(
        cancelled_ids
            .iter()
            .all(|id| status_of(&db, id) == ExecutionStatus::Cancelled)
    );
    assert!(db.reap_inert_review_batches(0).unwrap().is_empty());
    let held = db.review_batch(&batch.id).unwrap().unwrap();
    assert!(held.quota_parked_reason.is_some());

    assert_eq!(woken_ids(&db, wake), std::slice::from_ref(&chore));
    db.reconcile_review_batches_for_quota().unwrap();

    let members = db.review_batch_members(&batch.id).unwrap();
    assert_eq!(members.len(), members_before);
    assert!(
        member_execution_ids(&db, &batch.id)
            .iter()
            .all(|id| status_of(&db, id) == ExecutionStatus::Ready)
    );
    assert!(
        db.review_batch(&batch.id)
            .unwrap()
            .unwrap()
            .quota_parked_reason
            .is_none()
    );
}

#[test]
fn parking_releases_a_running_review_guide_and_unparking_requeues_it() {
    let (_dir, db, product) = fixture();
    let chore = create_test_chore_manual(&db, &product, "guided").id;
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET repo_remote_url = 'https://github.com/acme/widget.git' WHERE id = ?1",
            [&chore],
        )
        .unwrap();
    seed_review_guide_series(&db, &chore);
    let RetryReviewGuideOutcome::Created(attempt) = db.retry_pr_review_guide(&chore, None, "review-guide-v1").unwrap()
    else {
        panic!("must create")
    };
    let guide = attempt.execution_id.unwrap();
    set_status(&db, &guide, "running");

    let outcome = park_until(&db, &chore, next_week());

    assert_eq!(outcome.released_executions, std::slice::from_ref(&guide));
    assert_eq!(status_of(&db, &guide), ExecutionStatus::Cancelled);
    db.reconcile_pr_review_guide_attempts_with_live_runs(&HashSet::new(), &|_| false)
        .unwrap();
    let attempt_row = |db: &WorkDb| -> (String, Option<String>) {
        db.connect()
            .unwrap()
            .query_row(
                "SELECT status, execution_id FROM pr_review_guide_attempts WHERE id = ?1",
                [&attempt.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    };
    assert_eq!(attempt_row(&db).0, "cancelled");

    unpark(&db, &chore).unwrap();
    assert_eq!(attempt_row(&db), ("queued".to_owned(), None));
}

#[test]
fn a_new_undated_park_does_not_inherit_an_earlier_dated_one() {
    let (_dir, db, product) = fixture();
    let (id, _) = running_chore(&db, &product);
    park_until(&db, &id, next_week());
    unpark(&db, &id).unwrap();
    db.park_work_item_with_wake(&id, true, None, None, LAST_STATUS_ACTOR_HUMAN)
        .unwrap();
    unpark(&db, &id).unwrap();

    assert_eq!(wake_events(&db, &id), ["scheduled", "started_early"]);
}

#[test]
fn a_wake_under_a_parked_project_hands_the_hold_to_the_project() {
    let (_dir, db, product) = fixture();
    let project = db
        .create_project(
            boss_protocol::CreateProjectInput::builder()
                .product_id(product.clone())
                .name("measurements")
                .no_design_task(true)
                .build(),
        )
        .unwrap()
        .id;
    let chore = create_test_chore_manual(&db, &product, "measure").id;
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET project_id = ?2 WHERE id = ?1", [&chore, &project])
        .unwrap();
    let wake = next_week();
    park_until(&db, &chore, wake);
    db.park_work_item_with_wake(&project, true, None, None, LAST_STATUS_ACTOR_HUMAN)
        .unwrap();

    assert_eq!(woken_ids(&db, wake), std::slice::from_ref(&chore));

    let held = get_task(&db, &chore);
    assert!(held.is_parked());
    assert_eq!(held.parked_until, None);
    assert_eq!(held.parked_via, Some(boss_protocol::parked_via_project(&project)));
    assert_eq!(wake_events(&db, &chore), ["scheduled", "held_by_project"]);

    unpark(&db, &project).unwrap();
    assert!(!get_task(&db, &chore).is_parked());
}
