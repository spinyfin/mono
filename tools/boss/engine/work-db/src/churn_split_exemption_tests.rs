//! The churn counts after runs end in accepted over-limit splits.

use boss_protocol::{FileCountBypassSpec, OperatorAnswerType, OperatorQuestion, TaskStatus};

use super::*;
use crate::test_support::{create_test_chore, create_test_product, open_db};

fn split_question(piece: usize) -> OperatorQuestion {
    OperatorQuestion {
        text: format!("Split this 48-file change (limit 30) by landing capability {piece} first."),
        answer_type: OperatorAnswerType::CreatePrerequisiteTask {
            name: format!("Extract capability {piece}"),
            brief: format!("Land pull request {piece}."),
            file_count_bypass: Some(FileCountBypassSpec::new(48, 30)),
            option_labels: None,
            existing_id: None,
            existing_pr: None,
        },
        explanation: "Context:\n48 files, limit 30.\nRecommendation:\nSplit.".into(),
    }
}

/// Start the item's next run: the continuation a split left queued, else a
/// new one.
fn start_run(db: &WorkDb, work_item_id: &str) -> String {
    let queued = db
        .list_executions(Some(work_item_id))
        .unwrap()
        .into_iter()
        .find(|execution| !execution.status.is_terminal());
    match queued {
        Some(execution) => {
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET status = 'running' WHERE id = ?1",
                    [&execution.id],
                )
                .unwrap();
            execution.id
        }
        None => {
            db.create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(work_item_id)
                    .kind(ExecutionKind::ChoreImplementation)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap()
            .id
        }
    }
}

fn set_status(db: &WorkDb, work_item_id: &str, status: &str) {
    db.update_work_item(
        work_item_id,
        WorkItemPatch {
            status: Some(status.to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
}

/// End a run of `work_item_id` in an auto-applied split; returns the run and
/// the prerequisite the item now waits on.
fn split_run(db: &WorkDb, work_item_id: &str, piece: usize) -> (String, String) {
    let execution_id = start_run(db, work_item_id);
    db.record_worker_awaiting_operator_answer(&execution_id, "over the file limit", &split_question(piece))
        .unwrap();
    let prerequisite_id: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT id FROM tasks WHERE name = ?1",
            [format!("Extract capability {piece}")],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Failed);
    (execution_id, prerequisite_id)
}

fn crash_run(db: &WorkDb, work_item_id: &str) -> String {
    let execution_id = start_run(db, work_item_id);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'abandoned' WHERE id = ?1",
            [&execution_id],
        )
        .unwrap();
    execution_id
}

fn chore(db: &WorkDb) -> String {
    let product = create_test_product(db);
    create_test_chore(db, product.id, "Sweep every date format").id
}

/// What all three churn queries count for the item, sorted by id.
fn counted(db: &WorkDb, work_item_id: &str) -> Vec<String> {
    // A queued continuation is live, which would end the consecutive streak by
    // itself. Drop it so the finished runs are what gets counted.
    db.connect()
        .unwrap()
        .execute(
            "DELETE FROM work_executions WHERE work_item_id = ?1 AND status IN ('ready', 'waiting_dependency')",
            [work_item_id],
        )
        .unwrap();
    let mut consecutive = db
        .list_consecutive_unproductive_terminal_execution_ids(work_item_id)
        .unwrap();
    let mut windowed = db.list_recent_terminal_execution_ids(work_item_id, 0, None).unwrap();
    assert_eq!(
        db.count_recent_terminal_executions(work_item_id, 0, None).unwrap(),
        windowed.len() as i64
    );
    consecutive.sort();
    windowed.sort();
    assert_eq!(consecutive, windowed);
    consecutive
}

fn sorted(mut ids: Vec<String>) -> Vec<String> {
    ids.sort();
    ids
}

#[test]
fn chain_of_completed_splits_counts_nothing_until_the_flag_is_off() {
    let (_tmp, db) = open_db();
    let item = chore(&db);
    let mut runs = Vec::new();
    for piece in 1..=4 {
        let (run, prerequisite) = split_run(&db, &item, piece);
        // Neutral while the prerequisite is still open, and once it is done.
        assert!(counted(&db, &item).is_empty());
        set_status(&db, &prerequisite, "done");
        runs.push(run);
    }
    assert!(counted(&db, &item).is_empty());

    db.set_churn_guard_ignores_accepted_splits(false).unwrap();
    assert_eq!(counted(&db, &item), sorted(runs));

    db.set_churn_guard_ignores_accepted_splits(true).unwrap();
    assert!(counted(&db, &item).is_empty());
}

#[test]
fn genuine_failures_still_count() {
    let (_tmp, db) = open_db();
    let item = chore(&db);
    let crashes: Vec<String> = (0..3).map(|_| crash_run(&db, &item)).collect();
    assert_eq!(counted(&db, &item), sorted(crashes));
}

#[test]
fn splits_between_failures_neither_count_nor_break_the_streak() {
    let (_tmp, db) = open_db();
    let item = chore(&db);
    let mut crashes = Vec::new();
    for piece in 1..=3 {
        crashes.push(crash_run(&db, &item));
        let (_, prerequisite) = split_run(&db, &item, piece);
        set_status(&db, &prerequisite, "done");
    }
    assert_eq!(counted(&db, &item), sorted(crashes));
}

#[test]
fn split_counts_again_when_its_prerequisite_is_dropped_unfinished() {
    let (_tmp, db) = open_db();
    let item = chore(&db);
    let (archived_run, archived) = split_run(&db, &item, 1);
    set_status(&db, &archived, "archived");
    assert_eq!(counted(&db, &item), vec![archived_run.clone()]);

    let (deleted_run, deleted) = split_run(&db, &item, 2);
    db.delete_work_item(&deleted).unwrap();
    assert_eq!(counted(&db, &item), sorted(vec![archived_run, deleted_run]));
}

#[test]
fn split_stays_exempt_when_a_completed_prerequisite_is_archived() {
    let (_tmp, db) = open_db();
    let item = chore(&db);
    let (_, prerequisite) = split_run(&db, &item, 1);
    set_status(&db, &prerequisite, "done");
    set_status(&db, &prerequisite, "archived");
    let status: String = db
        .connect()
        .unwrap()
        .query_row("SELECT status FROM tasks WHERE id = ?1", [&prerequisite], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(status, TaskStatus::Archived.as_str());
    assert!(counted(&db, &item).is_empty());
}

#[test]
fn auto_split_terminalizes_asking_run_before_parking() {
    for neutral_questions in [true, false] {
        for revision in [false, true] {
            let (_tmp, db) = open_db();
            db.set_owner_question_neutral_run(neutral_questions).unwrap();
            let item = chore(&db);
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'active', kind = ?2 WHERE id = ?1",
                params![item, if revision { "revision" } else { "chore" }],
            )
            .unwrap();
            drop(conn);
            let execution = db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(&item)
                        .kind(if revision {
                            ExecutionKind::RevisionImplementation
                        } else {
                            ExecutionKind::ChoreImplementation
                        })
                        .status(ExecutionStatus::Running)
                        .build(),
                )
                .unwrap();
            db.record_worker_awaiting_operator_answer(&execution.id, "over the file limit", &split_question(1))
                .unwrap();

            let conn = db.connect().unwrap();
            let (status, cancel_reason, cause, error): (String, Option<String>, Option<String>, String) = conn
                .query_row(
                    "SELECT status, cancel_reason, terminal_cause, last_error FROM work_executions WHERE id = ?1",
                    [&execution.id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .unwrap();
            assert_eq!(status, "failed");
            assert_eq!(cancel_reason, None);
            assert_eq!(cause, None);
            assert!(error.starts_with("over the file limit"), "{error}");
            assert!(!error.contains("Waiting for an answer"), "{error}");
            let task = query_task(&conn, &item).unwrap().unwrap();
            assert_eq!(task.status, TaskStatus::Blocked);
            assert_eq!(task.blocked_reason.as_deref(), Some("dependency"));
            drop(conn);
            if revision {
                let executions = db.list_executions(Some(&item)).unwrap();
                assert_eq!(executions.len(), 1, "a revision must wait for its reconciler");
                assert_eq!(executions[0].id, execution.id);
            }
            assert!(counted(&db, &item).is_empty());
        }
    }
}
