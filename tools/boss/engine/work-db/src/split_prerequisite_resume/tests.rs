use super::*;
use crate::test_support::{create_ready_chore_execution, create_test_chore, create_test_product, open_db};
use boss_protocol::OperatorQuestion;

const PR: &str = "https://github.com/spinyfin/mono/pull/42";
const REMAINDER: &str = "Finish the adapter and report like-for-like latency measurements.";

fn split(db: &WorkDb, pr: Option<&str>) -> (String, String) {
    let product = create_test_product(db);
    let task = create_test_chore(db, &product.id, "Complete adapter");
    let execution = create_ready_chore_execution(db, &task.id);
    let mut conn = db.connect().unwrap();
    let tx = conn.transaction().unwrap();
    tx.execute(
        "UPDATE work_executions SET status = 'failed' WHERE id = ?1",
        [&execution.id],
    )
    .unwrap();
    tx.execute(
        "UPDATE tasks SET description = ?2, pr_url = ?3, status = ?4 WHERE id = ?1",
        params![
            task.id,
            REMAINDER,
            pr,
            if pr.is_some() { "in_review" } else { "active" }
        ],
    )
    .unwrap();
    let task = query_task(&tx, &task.id).unwrap().unwrap();
    let question = OperatorQuestion {
        text: "Split the storage foundation into its own PR.".into(),
        answer_type: boss_protocol::OperatorAnswerType::CreatePrerequisiteTask {
            name: "Extract storage foundation".into(),
            brief: "Land the storage foundation independently.".into(),
            file_count_bypass: Some(boss_protocol::FileCountBypassSpec::new(60, 45)),
            option_labels: None,
            existing_id: None,
            existing_pr: None,
        },
        explanation: format!(
            "Context:\nThe storage foundation must land first.\nRecommendation:\nSplit.\nDetails:\n{REMAINDER}"
        ),
    };
    let linked = crate::prerequisite_question::auto_apply_over_limit_split_in_tx(
        &mut PendingEvents::new(),
        &tx,
        &task,
        &execution.id,
        &question,
        &now_string(),
    )
    .unwrap()
    .unwrap();
    tx.commit().unwrap();
    (task.id, linked.id)
}

fn complete(db: &WorkDb, prerequisite: &str, checker: &dyn PrStateChecker) -> Result<()> {
    let mut conn = db.connect()?;
    let tx = conn.transaction()?;
    tx.execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [prerequisite])?;
    crate::dep_helpers::cascade_dependents_after_prereq_status_change(
        &mut PendingEvents::new(),
        &tx,
        prerequisite,
        "done",
        &now_string(),
    )?;
    tx.commit()?;
    drop(conn);
    let ids = {
        let conn = db.connect()?;
        let mut stmt = conn.prepare("SELECT key FROM metadata WHERE key GLOB ?1")?;
        stmt.query_map(["split_prerequisite_request:*"], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for key in ids {
        db.resume_split_prerequisite(key.strip_prefix("split_prerequisite_request:").unwrap(), checker)?;
    }
    Ok(())
}

fn revisions(db: &WorkDb, root: &str) -> Vec<Task> {
    let conn = db.connect().unwrap();
    let mut stmt = conn
        .prepare("SELECT id FROM tasks WHERE parent_task_id = ?1 AND kind = 'revision'")
        .unwrap();
    stmt.query_map([root], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|id| query_task(&conn, &id.unwrap()).unwrap().unwrap())
        .collect()
}

fn latest(db: &WorkDb, item: &str) -> WorkExecution {
    query_latest_execution_for_work_item(&db.connect().unwrap(), item)
        .unwrap()
        .unwrap()
}

fn successor_of(db: &WorkDb, revision_id: &str) -> Task {
    let revision = query_task(&db.connect().unwrap(), revision_id).unwrap().unwrap();
    let chore_id = chore_id_from_parent_close_reason(revision.archived_reason.as_deref().unwrap())
        .expect("parent-close conversion records the replacement chore");
    query_task(&db.connect().unwrap(), chore_id).unwrap().unwrap()
}

fn legacy_waiting_revision(db: &WorkDb) -> (String, String, Task) {
    db.set_metadata(boss_feature_flags::SPLIT_PREREQUISITE_RESUME_FLAG, "false")
        .unwrap();
    let (root, prerequisite) = split(db, Some(PR));
    let revision = revisions(db, &root).pop().unwrap();
    crate::prerequisite_question::queue_continuation_for_execution(
        &db.connect().unwrap(),
        &revision,
        "",
        ExecutionStatus::WaitingDependency,
    )
    .unwrap();
    db.set_metadata(boss_feature_flags::SPLIT_PREREQUISITE_RESUME_FLAG, "true")
        .unwrap();
    (root, prerequisite, revision)
}

#[test]
fn no_pr_promotes_the_existing_continuation() {
    let (_dir, db) = open_db();
    let (task, prerequisite) = split(&db, None);
    let waiting = latest(&db, &task);
    assert_eq!(waiting.status, ExecutionStatus::WaitingDependency);
    complete(&db, &prerequisite, &FakePrStateChecker::always(PrOpenState::Open)).unwrap();
    let ready = latest(&db, &task);
    assert_eq!(ready.id, waiting.id);
    assert_eq!(ready.status, ExecutionStatus::Ready);
    assert!(revisions(&db, &task).is_empty());
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = ?2, status = 'in_review' WHERE id = ?1",
            params![task, PR],
        )
        .unwrap();
    complete(&db, &prerequisite, &FakePrStateChecker::always(PrOpenState::Open)).unwrap();
    assert!(
        revisions(&db, &task).is_empty(),
        "a repeated event after publication must not redo the resumed scope"
    );
}

#[test]
fn in_review_open_pr_resumes_once_with_the_saved_scope_and_measurements() {
    let (_dir, db) = open_db();
    let (task, prerequisite) = split(&db, Some(PR));
    assert!(
        revisions(&db, &task).is_empty(),
        "wait until the prerequisite completes"
    );
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    complete(&db, &prerequisite, &checker).unwrap();
    let revision = revisions(&db, &task).pop().unwrap();
    assert!(revision.description.contains(REMAINDER));
    assert!(
        revision
            .description
            .contains("Rebase onto the repository default branch (main)")
    );
    assert!(
        revision
            .description
            .contains("## Over-limit change split automatically")
    );
    assert_eq!(latest(&db, &revision.id).status, ExecutionStatus::Ready);
    assert_eq!(latest(&db, &revision.id).pr_url.as_deref(), Some(PR));
    complete(&db, &prerequisite, &checker).unwrap();
    assert_eq!(
        revisions(&db, &task).iter().map(|t| &t.id).collect::<Vec<_>>(),
        vec![&revision.id]
    );
    assert!(
        query_task(&db.connect().unwrap(), &task)
            .unwrap()
            .unwrap()
            .description
            .contains(&revision.id)
    );
}

#[test]
fn open_pr_resumes_from_every_stored_item_state() {
    for status in ["todo", "active", "blocked", "in_review", "done", "archived"] {
        let (_dir, db) = open_db();
        let (task, prerequisite) = split(&db, Some(PR));
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET status = ?2 WHERE id = ?1", params![task, status])
            .unwrap();
        complete(&db, &prerequisite, &FakePrStateChecker::always(PrOpenState::Open)).unwrap();
        let revision = revisions(&db, &task).pop().unwrap();
        assert_eq!(latest(&db, &revision.id).status, ExecutionStatus::Ready, "{status}");
    }
}

#[test]
fn new_revision_waits_for_the_existing_pr_writer() {
    let (_dir, db) = open_db();
    let (task, prerequisite) = split(&db, Some(PR));
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let earlier = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&task)
                .description("Existing correction")
                .build(),
            &checker,
        )
        .unwrap();
    complete(&db, &prerequisite, &checker).unwrap();
    let later = revisions(&db, &task).into_iter().find(|t| t.id != earlier.id).unwrap();
    assert!(db.gating_prereqs_for(&later.id).unwrap().contains(&earlier.id));
    assert_eq!(latest(&db, &later.id).status, ExecutionStatus::WaitingDependency);
}

#[test]
fn legacy_waiting_revision_is_reused_and_receives_the_original_scope() {
    let (_dir, db) = open_db();
    db.set_metadata(boss_feature_flags::SPLIT_PREREQUISITE_RESUME_FLAG, "false")
        .unwrap();
    let (task, prerequisite) = split(&db, Some(PR));
    let revision = revisions(&db, &task).pop().unwrap();
    crate::prerequisite_question::queue_continuation_for_execution(
        &db.connect().unwrap(),
        &revision,
        "",
        ExecutionStatus::WaitingDependency,
    )
    .unwrap();
    db.set_metadata(boss_feature_flags::SPLIT_PREREQUISITE_RESUME_FLAG, "true")
        .unwrap();
    complete(&db, &prerequisite, &FakePrStateChecker::always(PrOpenState::Open)).unwrap();
    let resumed = revisions(&db, &task).pop().unwrap();
    assert_eq!(resumed.id, revision.id);
    assert!(resumed.description.contains(REMAINDER));
    assert_eq!(latest(&db, &revision.id).status, ExecutionStatus::Ready);
}

#[test]
fn ended_pr_records_the_lifecycle_and_starts_a_new_chore() {
    for (state, expected) in [
        (PrOpenState::Merged, "merged"),
        (PrOpenState::ClosedUnmerged, "closed without merging"),
    ] {
        let (_dir, db) = open_db();
        let (task, prerequisite) = split(&db, Some(PR));
        // Test a terminal item and a stale in-review observation: live PR truth
        // must determine the continuation in both cases.
        if state == PrOpenState::Merged {
            db.connect()
                .unwrap()
                .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&task])
                .unwrap();
        }
        let checker = FakePrStateChecker::always(state);
        complete(&db, &prerequisite, &checker).unwrap();
        let conn = db.connect().unwrap();
        let original = query_task(&conn, &task).unwrap().unwrap();
        assert!(original.description.contains(expected));
        let chore_id: String = conn
            .query_row(
                "SELECT id FROM tasks WHERE name = 'Finish split work: Complete adapter'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let chore = query_task(&conn, &chore_id).unwrap().unwrap();
        assert!(chore.description.contains(REMAINDER));
        assert!(original.description.contains(&chore.id));
        assert!(chore.pr_url.is_none());
        drop(conn);
        assert_eq!(latest(&db, &chore_id).status, ExecutionStatus::Ready);
        complete(&db, &prerequisite, &checker).unwrap();
        assert!(revisions(&db, &task).is_empty());
    }
}

#[test]
fn last_dependency_releases_the_split_and_flag_off_preserves_previous_behavior() {
    let (_dir, db) = open_db();
    let (task, prerequisite) = split(&db, Some(PR));
    let conn = db.connect().unwrap();
    let owner = query_task(&conn, &task).unwrap().unwrap();
    drop(conn);
    let other = create_test_chore(&db, &owner.product_id, "Other required work");
    deps::insert_edge(&db.connect().unwrap(), &task, &other.id, RELATION_BLOCKS, &now_string()).unwrap();
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    complete(&db, &prerequisite, &checker).unwrap();
    assert!(revisions(&db, &task).is_empty());
    db.set_metadata(boss_feature_flags::SPLIT_PREREQUISITE_RESUME_FLAG, "false")
        .unwrap();
    complete(&db, &other.id, &checker).unwrap();
    assert!(revisions(&db, &task).is_empty());
    db.set_metadata(boss_feature_flags::SPLIT_PREREQUISITE_RESUME_FLAG, "true")
        .unwrap();
    complete(&db, &other.id, &checker).unwrap();
    assert_eq!(latest(&db, &revisions(&db, &task)[0].id).status, ExecutionStatus::Ready);
}

#[test]
fn failed_pr_probe_does_not_roll_back_completion_and_can_retry() {
    struct Unavailable;
    impl PrStateChecker for Unavailable {
        fn check(&self, _: &str) -> Result<PrOpenState> {
            anyhow::bail!("PR lookup unavailable")
        }
    }
    let (_dir, db) = open_db();
    let (task, prerequisite) = split(&db, Some(PR));
    let error = complete(&db, &prerequisite, &Unavailable).unwrap_err();
    assert!(error.to_string().contains("PR lookup unavailable"));
    assert_eq!(
        query_task(&db.connect().unwrap(), &prerequisite)
            .unwrap()
            .unwrap()
            .status,
        TaskStatus::Done
    );
    assert!(revisions(&db, &task).is_empty());
    complete(&db, &prerequisite, &FakePrStateChecker::always(PrOpenState::Open)).unwrap();
    assert_eq!(latest(&db, &revisions(&db, &task)[0].id).status, ExecutionStatus::Ready);
}

#[test]
fn revision_without_a_waiting_implementation_gets_a_fresh_revision() {
    for status in ["in_review", "done", "archived", "todo"] {
        let (_dir, db) = open_db();
        db.set_metadata(boss_feature_flags::SPLIT_PREREQUISITE_RESUME_FLAG, "false")
            .unwrap();
        let (root, prerequisite) = split(&db, Some(PR));
        let old = revisions(&db, &root).pop().unwrap();
        crate::prerequisite_question::queue_continuation_for_execution(
            &db.connect().unwrap(),
            &old,
            "",
            ExecutionStatus::WaitingDependency,
        )
        .unwrap();
        db.set_metadata(boss_feature_flags::SPLIT_PREREQUISITE_RESUME_FLAG, "true")
            .unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute("UPDATE tasks SET status = ?2 WHERE id = ?1", params![old.id, status])
                .unwrap();
            conn.execute(
                "UPDATE work_executions SET status = 'completed' WHERE work_item_id = ?1",
                [&old.id],
            )
            .unwrap();
        }
        let checker = FakePrStateChecker::always(PrOpenState::Open);
        complete(&db, &prerequisite, &checker).unwrap();
        let fresh = revisions(&db, &root).into_iter().find(|row| row.id != old.id).unwrap();
        assert!(fresh.description.contains(REMAINDER));
        assert_eq!(latest(&db, &fresh.id).status, ExecutionStatus::Ready, "{status}");
        complete(&db, &prerequisite, &checker).unwrap();
        assert_eq!(revisions(&db, &root).len(), 2);
    }
}

#[test]
fn parked_no_pr_split_advances_only_the_dependency_lifecycle() {
    let (_dir, db) = open_db();
    let (task, prerequisite) = split(&db, None);
    let before = {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET parked_at = ?2 WHERE id = ?1",
            params![task, now_string()],
        )
        .unwrap();
        query_task(&conn, &task).unwrap().unwrap()
    };
    let execution = latest(&db, &task);
    complete(&db, &prerequisite, &FakePrStateChecker::always(PrOpenState::Open)).unwrap();
    let after = query_task(&db.connect().unwrap(), &task).unwrap().unwrap();
    assert_eq!(after.status, TaskStatus::Todo);
    assert_eq!(after.autostart, before.autostart);
    assert_eq!(after.description, before.description);
    assert_eq!(latest(&db, &task).id, execution.id);
}

#[test]
fn legacy_waiting_revision_on_an_ended_pr_is_retired() {
    for state in [PrOpenState::Merged, PrOpenState::ClosedUnmerged] {
        let (_dir, db) = open_db();
        let (_, prerequisite, old) = legacy_waiting_revision(&db);
        complete(&db, &prerequisite, &FakePrStateChecker::always(state)).unwrap();
        let old = query_task(&db.connect().unwrap(), &old.id).unwrap().unwrap();
        assert_eq!(old.status, TaskStatus::Archived);
        assert!(old.description.contains("continue in chore"));
        assert_eq!(latest(&db, &old.id).status, ExecutionStatus::Abandoned);
    }
}

#[test]
fn legacy_waiting_revision_keeps_its_wait_when_the_parent_pr_ends_first() {
    for close in ["merged", "closed"] {
        let (_dir, db) = open_db();
        let (root, prerequisite, revision) = legacy_waiting_revision(&db);
        match close {
            "merged" => {
                db.mark_chore_pr_merged(&root, PR).unwrap();
            }
            _ => {
                db.mark_chore_pr_closed_unmerged(&root, PR).unwrap();
            }
        }
        let old = query_task(&db.connect().unwrap(), &revision.id).unwrap().unwrap();
        assert_eq!(old.status, TaskStatus::Archived, "{close}");
        assert!(old.deleted_at.is_some(), "{close}");
        let chore = successor_of(&db, &revision.id);
        assert!(chore.description.contains(REMAINDER), "{close}");
        assert!(chore.description.contains("## Original scope"), "{close}");
        assert!(chore.autostart, "{close}");
        assert_eq!(chore.status, TaskStatus::Blocked, "{close}");
        assert_eq!(chore.blocked_reason.as_deref(), Some("dependency"), "{close}");
        assert!(
            db.gating_prereqs_for(&chore.id).unwrap().contains(&prerequisite),
            "{close}"
        );
        assert!(
            deps::prerequisites_of(&db.connect().unwrap(), &revision.id, Some(RELATION_BLOCKS))
                .unwrap()
                .is_empty(),
            "the tombstone must not keep the wait: {close}"
        );
        assert_eq!(
            latest(&db, &chore.id).status,
            ExecutionStatus::WaitingDependency,
            "{close}"
        );

        complete(&db, &prerequisite, &FakePrStateChecker::always(PrOpenState::Open)).unwrap();
        let chore = query_task(&db.connect().unwrap(), &chore.id).unwrap().unwrap();
        assert!(
            chore.description.contains("## Split prerequisite continuation"),
            "{close}"
        );
        assert_eq!(latest(&db, &chore.id).status, ExecutionStatus::Ready, "{close}");
        let finish_split: i64 = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM tasks WHERE name LIKE 'Finish split work:%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(finish_split, 0, "resume must keep the converted chore: {close}");
    }
}

#[test]
fn parent_close_successor_without_a_copied_edge_still_resumes() {
    let (_dir, db) = open_db();
    let (root, prerequisite, revision) = legacy_waiting_revision(&db);
    let product_id = query_task(&db.connect().unwrap(), &root).unwrap().unwrap().product_id;
    let chore = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(product_id)
                .name(revision.name.clone())
                .description(revision.description.clone())
                .autostart(false)
                .force_duplicate(true)
                .build(),
        )
        .unwrap();
    {
        let conn = db.connect().unwrap();
        let mut pending = crate::event_publish::PendingEvents::new();
        archive_revision_task_as_actor(
            &conn,
            &mut pending,
            &revision.id,
            &now_string(),
            ArchiveProvenance::new(
                ARCHIVE_MECHANISM_PARENT_CLOSE_SWEEP,
                &parent_close_superseded_reason(&chore.id),
            ),
            "engine",
        )
        .unwrap();
    }
    complete(&db, &prerequisite, &FakePrStateChecker::always(PrOpenState::Open)).unwrap();
    let chore = query_task(&db.connect().unwrap(), &chore.id).unwrap().unwrap();
    assert!(chore.description.contains(REMAINDER));
    assert!(chore.description.contains("## Original scope"));
    assert!(chore.description.contains("## Split prerequisite continuation"));
    assert_eq!(latest(&db, &chore.id).status, ExecutionStatus::Ready);
}

#[test]
fn pr_checker_can_read_the_committed_prerequisite_without_the_connection_lock() {
    struct Inspect<'a>(&'a WorkDb, &'a str);
    impl PrStateChecker for Inspect<'_> {
        fn check(&self, _: &str) -> Result<PrOpenState> {
            let conn = self.0.connect()?;
            assert_eq!(query_task(&conn, self.1)?.unwrap().status, TaskStatus::Done);
            Ok(PrOpenState::Open)
        }
    }
    let (_dir, db) = open_db();
    let (task, prerequisite) = split(&db, Some(PR));
    complete(&db, &prerequisite, &Inspect(&db, &prerequisite)).unwrap();
    assert_eq!(latest(&db, &revisions(&db, &task)[0].id).status, ExecutionStatus::Ready);
}

fn archive_prereq(db: &WorkDb, prerequisite: &str, soft_delete: bool) -> Result<()> {
    let mut conn = db.connect()?;
    let tx = conn.transaction()?;
    if soft_delete {
        tx.execute(
            "UPDATE tasks SET status = 'archived', deleted_at = ?2 WHERE id = ?1",
            params![prerequisite, now_string()],
        )?;
    } else {
        tx.execute("UPDATE tasks SET status = 'archived' WHERE id = ?1", [prerequisite])?;
    }
    crate::dep_helpers::cascade_dependents_after_prereq_status_change(
        &mut PendingEvents::new(),
        &tx,
        prerequisite,
        "archived",
        &now_string(),
    )?;
    tx.commit()?;
    Ok(())
}

fn legacy_tombstone_without_copied_edge(db: &WorkDb) -> (String, String, Task) {
    let (root, prerequisite, revision) = legacy_waiting_revision(db);
    let product_id = query_task(&db.connect().unwrap(), &root).unwrap().unwrap().product_id;
    let chore = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(product_id)
                .name(revision.name.clone())
                .description(revision.description.clone())
                .autostart(false)
                .force_duplicate(true)
                .build(),
        )
        .unwrap();
    {
        let conn = db.connect().unwrap();
        let mut pending = crate::event_publish::PendingEvents::new();
        archive_revision_task_as_actor(
            &conn,
            &mut pending,
            &revision.id,
            &now_string(),
            ArchiveProvenance::new(
                ARCHIVE_MECHANISM_PARENT_CLOSE_SWEEP,
                &parent_close_superseded_reason(&chore.id),
            ),
            "engine",
        )
        .unwrap();
    }
    (root, prerequisite, revision)
}

fn runnable(db: &WorkDb, item: &str) -> bool {
    query_latest_execution_for_work_item(&db.connect().unwrap(), item)
        .unwrap()
        .is_some_and(|execution| execution.status == ExecutionStatus::Ready)
}

fn request_present(db: &WorkDb, id: &str) -> bool {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM metadata WHERE key = ?1)",
            [crate::split_prerequisite_requests::request_key(id)],
            |row| row.get(0),
        )
        .unwrap()
}

fn attach_parked_project(db: &WorkDb, root: &str, revision: &str) {
    let product_id = query_task(&db.connect().unwrap(), root).unwrap().unwrap().product_id;
    let project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(product_id)
                .name("Parked adapter")
                .no_design_task(true)
                .autostart(false)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET project_id = ?2 WHERE id IN (?1, ?3)",
            params![root, project.id, revision],
        )
        .unwrap();
    db.park_work_item_as_actor(&project.id, true, Some("later"), "human")
        .unwrap();
}

#[test]
fn archiving_the_prerequisite_of_a_pre_converted_tombstone_transfers_the_satisfied_edge() {
    let (_dir, db) = open_db();
    let (_, prerequisite, revision) = legacy_tombstone_without_copied_edge(&db);
    archive_prereq(&db, &prerequisite, false).unwrap();
    let chore = successor_of(&db, &revision.id);
    assert!(chore.description.contains("## Split prerequisite continuation"));
    assert_eq!(latest(&db, &chore.id).status, ExecutionStatus::Ready);
}

#[test]
fn parent_close_keeps_an_archived_or_soft_deleted_prerequisite_edge() {
    for soft_delete in [false, true] {
        let (_dir, db) = open_db();
        let (root, prerequisite, revision) = legacy_waiting_revision(&db);
        db.set_metadata(boss_feature_flags::SPLIT_PREREQUISITE_RESUME_FLAG, "false")
            .unwrap();
        archive_prereq(&db, &prerequisite, soft_delete).unwrap();
        db.set_metadata(boss_feature_flags::SPLIT_PREREQUISITE_RESUME_FLAG, "true")
            .unwrap();
        db.mark_chore_pr_merged(&root, PR).unwrap();
        let chore = successor_of(&db, &revision.id);
        assert!(chore.autostart, "soft_delete={soft_delete}");
        assert!(
            deps::prerequisites_of(&db.connect().unwrap(), &chore.id, Some(RELATION_BLOCKS))
                .unwrap()
                .iter()
                .any(|edge| edge.prerequisite_id == prerequisite),
            "satisfied edge must still be copied: soft_delete={soft_delete}"
        );
        assert!(
            db.gating_prereqs_for(&chore.id).unwrap().is_empty(),
            "archived prerequisite must not gate: soft_delete={soft_delete}"
        );
    }
}

#[test]
fn parent_close_with_the_resume_flag_off_keeps_the_previous_conversion() {
    let (_dir, db) = open_db();
    db.set_metadata(boss_feature_flags::SPLIT_PREREQUISITE_RESUME_FLAG, "false")
        .unwrap();
    let (root, prerequisite, revision) = {
        let (root, prerequisite) = split(&db, Some(PR));
        let revision = revisions(&db, &root).pop().unwrap();
        crate::prerequisite_question::queue_continuation_for_execution(
            &db.connect().unwrap(),
            &revision,
            "",
            ExecutionStatus::WaitingDependency,
        )
        .unwrap();
        (root, prerequisite, revision)
    };
    attach_parked_project(&db, &root, &revision.id);
    db.mark_chore_pr_merged(&root, PR).unwrap();
    let chore = successor_of(&db, &revision.id);
    assert!(!chore.autostart);
    assert!(
        chore.project_id.is_none(),
        "flag off must not join the replacement to the root's project"
    );
    assert!(
        !db.is_parked(&chore.id).unwrap(),
        "flag off must not copy parking onto the replacement"
    );
    assert!(
        db.gating_prereqs_for(&chore.id).unwrap().is_empty(),
        "flag off must drop the wait instead of transferring it"
    );
    complete(&db, &prerequisite, &FakePrStateChecker::always(PrOpenState::Open)).unwrap();
    assert!(!runnable(&db, &chore.id));
    assert!(!chore.description.contains("## Original scope"));
}

#[test]
fn ordinary_parent_close_conversion_does_not_join_the_root_project_or_park() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let root = create_test_chore(&db, &product.id, "Complete adapter");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = ?2, status = 'in_review' WHERE id = ?1",
            params![root.id, PR],
        )
        .unwrap();
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&root.id)
                .description("Ordinary correction")
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    attach_parked_project(&db, &root.id, &revision.id);
    db.mark_chore_pr_merged(&root.id, PR).unwrap();
    let chore = successor_of(&db, &revision.id);
    assert!(
        chore.project_id.is_none(),
        "ordinary conversion must stay a standalone chore"
    );
    assert!(
        !db.is_parked(&chore.id).unwrap(),
        "ordinary conversion must not copy parking"
    );
    assert!(!chore.autostart);
}

#[test]
fn parent_close_replacement_inherits_root_or_project_parking() {
    for via_project in [false, true] {
        let (_dir, db) = open_db();
        let (root, prerequisite, revision) = legacy_waiting_revision(&db);
        if via_project {
            let product_id = query_task(&db.connect().unwrap(), &root).unwrap().unwrap().product_id;
            let project = db
                .create_project(
                    CreateProjectInput::builder()
                        .product_id(product_id)
                        .name("Parked adapter")
                        .no_design_task(true)
                        .autostart(false)
                        .build(),
                )
                .unwrap();
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET project_id = ?2 WHERE id IN (?1, ?3)",
                    params![root, project.id, revision.id],
                )
                .unwrap();
            db.park_work_item_as_actor(&project.id, true, Some("later"), "human")
                .unwrap();
        } else {
            db.park_work_item_as_actor(&root, true, Some("later"), "human").unwrap();
        }
        db.mark_chore_pr_merged(&root, PR).unwrap();
        let chore = successor_of(&db, &revision.id);
        assert!(db.is_parked(&chore.id).unwrap(), "via_project={via_project}");
        complete(&db, &prerequisite, &FakePrStateChecker::always(PrOpenState::Open)).unwrap();
        let chore = query_task(&db.connect().unwrap(), &chore.id).unwrap().unwrap();
        assert!(db.is_parked(&chore.id).unwrap(), "via_project={via_project}");
        assert!(!runnable(&db, &chore.id), "via_project={via_project}");
        assert!(
            !chore.description.contains("## Split prerequisite continuation"),
            "parked remaining scope must not resume: via_project={via_project}"
        );
    }
}

#[test]
fn late_prerequisite_completion_does_not_reopen_a_terminal_successor() {
    for status in [TaskStatus::Done, TaskStatus::Archived] {
        let (_dir, db) = open_db();
        let (_, prerequisite, revision) = legacy_tombstone_without_copied_edge(&db);
        let chore = successor_of(&db, &revision.id);
        let before = chore.description.clone();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = ?2 WHERE id = ?1",
                params![chore.id, status.as_str()],
            )
            .unwrap();
        complete(&db, &prerequisite, &FakePrStateChecker::always(PrOpenState::Open)).unwrap();
        let chore = query_task(&db.connect().unwrap(), &chore.id).unwrap().unwrap();
        assert_eq!(chore.status, status);
        assert_eq!(chore.description, before);
        assert!(!runnable(&db, &chore.id));
        assert!(
            deps::prerequisites_of(&db.connect().unwrap(), &revision.id, Some(RELATION_BLOCKS))
                .unwrap()
                .is_empty(),
            "tombstone wait is dropped even when the successor stays terminal"
        );
    }
}

#[test]
fn parent_close_successor_appends_original_scope_without_overwriting() {
    let (_dir, db) = open_db();
    let (root, prerequisite, revision) = legacy_tombstone_without_copied_edge(&db);
    let chore = successor_of(&db, &revision.id);
    let edited = format!("{}\n\nHand-edited remaining notes.", chore.description);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET description = ?2 WHERE id = ?1",
            params![chore.id, edited],
        )
        .unwrap();
    complete(&db, &prerequisite, &FakePrStateChecker::always(PrOpenState::Open)).unwrap();
    let chore = query_task(&db.connect().unwrap(), &chore.id).unwrap().unwrap();
    let root = query_task(&db.connect().unwrap(), &root).unwrap().unwrap();
    assert!(chore.description.contains("Hand-edited remaining notes."));
    assert!(chore.description.contains("## Original scope"));
    assert!(chore.description.contains(&root.description));
    assert_eq!(latest(&db, &chore.id).status, ExecutionStatus::Ready);
}

#[test]
fn inline_resume_does_not_leave_a_request_on_a_still_gated_successor() {
    let (_dir, db) = open_db();
    let (root, prerequisite, revision) = legacy_waiting_revision(&db);
    let product_id = query_task(&db.connect().unwrap(), &root).unwrap().unwrap().product_id;
    let other = create_test_chore(&db, &product_id, "Other required work");
    deps::insert_edge(
        &db.connect().unwrap(),
        &revision.id,
        &other.id,
        RELATION_BLOCKS,
        &now_string(),
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO metadata (key, value) VALUES (?1, ?2)",
            params![
                crate::split_prerequisite_requests::request_key(&revision.id),
                revision.description
            ],
        )
        .unwrap();
    let chore = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(product_id)
                .name(revision.name.clone())
                .description(revision.description.clone())
                .autostart(false)
                .force_duplicate(true)
                .build(),
        )
        .unwrap();
    {
        let conn = db.connect().unwrap();
        let mut pending = crate::event_publish::PendingEvents::new();
        archive_revision_task_as_actor(
            &conn,
            &mut pending,
            &revision.id,
            &now_string(),
            ArchiveProvenance::new(
                ARCHIVE_MECHANISM_PARENT_CLOSE_SWEEP,
                &parent_close_superseded_reason(&chore.id),
            ),
            "engine",
        )
        .unwrap();
    }
    complete(&db, &prerequisite, &FakePrStateChecker::always(PrOpenState::Open)).unwrap();
    let chore = query_task(&db.connect().unwrap(), &chore.id).unwrap().unwrap();
    assert!(
        db.gating_prereqs_for(&chore.id).unwrap().contains(&other.id),
        "the extra prerequisite must still gate the successor"
    );
    assert!(
        !request_present(&db, &chore.id),
        "inline resume must not leave a request on a still-gated successor"
    );
    assert!(
        !chore.description.contains(RESUMED_HEADING),
        "gated successor must not be resumed yet"
    );
    complete(&db, &other.id, &FakePrStateChecker::always(PrOpenState::Open)).unwrap();
    let chore = query_task(&db.connect().unwrap(), &chore.id).unwrap().unwrap();
    assert!(chore.description.contains(RESUMED_HEADING));
    assert_eq!(latest(&db, &chore.id).status, ExecutionStatus::Ready);
    assert!(!request_present(&db, &chore.id));
}

#[test]
fn transferred_resume_request_stores_the_replacement_description() {
    let (_dir, db) = open_db();
    let (root, prerequisite, revision) = legacy_waiting_revision(&db);
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO metadata (key, value) VALUES (?1, ?2)",
            params![
                crate::split_prerequisite_requests::request_key(&revision.id),
                revision.description
            ],
        )
        .unwrap();
    db.set_metadata(boss_feature_flags::SPLIT_PREREQUISITE_RESUME_FLAG, "false")
        .unwrap();
    archive_prereq(&db, &prerequisite, false).unwrap();
    db.set_metadata(boss_feature_flags::SPLIT_PREREQUISITE_RESUME_FLAG, "true")
        .unwrap();
    db.mark_chore_pr_merged(&root, PR).unwrap();
    let chore = successor_of(&db, &revision.id);
    let stored: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [crate::split_prerequisite_requests::request_key(&chore.id)],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, chore.description);
    assert_ne!(stored, revision.description);
    db.resume_split_prerequisite(&chore.id, &FakePrStateChecker::always(PrOpenState::Open))
        .unwrap();
    assert_eq!(latest(&db, &chore.id).status, ExecutionStatus::Ready);
}

#[test]
fn stale_declared_edge_is_captured_before_graph_repair() {
    let (_dir, db) = open_db();
    let (task, prerequisite) = split(&db, Some(PR));
    // Reproduce a stored cycle from older producers without the edge-insertion
    // API's cycle guard. Completing the prerequisite repairs this stale edge.
    db.connect().unwrap().execute(
        "INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, relation, created_at) VALUES (?1, ?2, 'blocks', ?3)",
        params![prerequisite, task, now_string()],
    ).unwrap();
    complete(&db, &prerequisite, &FakePrStateChecker::always(PrOpenState::Open)).unwrap();
    let revision = revisions(&db, &task).pop().unwrap();
    assert!(revision.description.contains(REMAINDER));
    assert_eq!(latest(&db, &revision.id).status, ExecutionStatus::Ready);
}

#[tokio::test]
async fn fixture_resumer_applies_stored_request_with_injected_checker() {
    use std::sync::Arc;

    use boss_engine_callback_registry::{CallbackObserver, CallbackRegistry, InvocationRequest, StatementCoverage};

    let (_dir, db) = open_db();
    let db = Arc::new(db);
    let (task, prerequisite) = split(&db, Some(PR));
    {
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&prerequisite])
            .unwrap();
        crate::dep_helpers::cascade_dependents_after_prereq_status_change(
            &mut PendingEvents::new(),
            &tx,
            &prerequisite,
            "done",
            &now_string(),
        )
        .unwrap();
        tx.commit().unwrap();
    }
    let registry = CallbackRegistry::for_fixtures();
    let handle = registry.sync_scope(|| {
        db.spawn_split_prerequisite_resumer_with_checker(Arc::new(FakePrStateChecker::always(PrOpenState::Open)))
    });
    let coverage = Arc::new(StatementCoverage::new());
    let registration = registry
        .find_by_name("split_prerequisite_resumer")
        .pop()
        .expect("split resumer registration");
    registration
        .fixture_control()
        .invoke_with(
            InvocationRequest::event(Arc::new(Some(task.clone()))),
            Some(Arc::clone(&coverage) as Arc<dyn CallbackObserver>),
        )
        .await;
    let description = query_task(&db.connect().unwrap(), &task).unwrap().unwrap().description;
    assert!(
        description.contains(RESUMED_HEADING),
        "registered resume must write the continuation: {description}"
    );
    assert!(coverage.statement_count(registration.id()) > 0);
    handle.abort();
}
