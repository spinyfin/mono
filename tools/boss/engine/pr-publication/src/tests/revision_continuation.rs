use super::continuation::now_epoch_secs;
use super::*;
use boss_work_db::{CiAcceptance, CiContinuationState, WorkerPrCompletionExtras, WorkerPrCompletionTarget};

#[tokio::test]
async fn a_revision_of_a_reviewed_draft_releases_its_delivered_head_and_owes_review() {
    let f = fixture();
    let original = f.delivered_run("a");
    f.db.accept_draft_pr_delivery(URL, "a", Some(&original)).unwrap();
    f.db.connect().unwrap().execute(
        "UPDATE tasks SET status = 'in_review', last_status_actor = 'engine', last_reviewed_sha = 'a' WHERE id = ?1",
        [&f.task_id],
    ).unwrap();
    f.execution(ExecutionKind::PrReview, ExecutionStatus::Completed);
    let revision = "task_revision";
    f.db.connect()
        .unwrap()
        .execute(
            "INSERT INTO tasks (id, product_id, parent_task_id, kind, name, status, priority, created_at, updated_at)
         SELECT ?1, product_id, id, 'revision', 'Address review findings', 'active', 'medium', '2', '2'
           FROM tasks WHERE id = ?2",
            rusqlite::params![revision, f.task_id],
        )
        .unwrap();
    let execution =
        f.db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(revision)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    f.db.connect().unwrap().execute(
        "UPDATE work_executions SET started_at = CAST(strftime('%s', 'now') AS TEXT), run_done_outcome = 'delivered' WHERE id = ?1",
        [&execution.id],
    ).unwrap();
    f.pushed(&execution.id, "b");
    f.db.record_worker_pr_completion_with_extras(
        &execution.id,
        URL,
        WorkerPrCompletionTarget::PendingReview,
        WorkerPrCompletionExtras::builder()
            .pr_head_after("b")
            .ci_acceptance(CiAcceptance {
                head: "b",
                review_pending: true,
            })
            .build(),
    )
    .unwrap()
    .unwrap();
    let passing = green("b");
    let publication = f.pass_with(&passing, true, now_epoch_secs()).await;
    let report = f.observe(Some(passing), now_epoch_secs()).await;
    assert_eq!(
        report.review_due.len(),
        1,
        "hold: {:?}",
        f.db.ci_continuation(URL).unwrap()
    );
    assert_eq!(
        publication.published,
        vec![URL],
        "publication: {:?}; producers: {:?}",
        f.db.draft_publication(URL).unwrap(),
        f.db.draft_pr_producers(URL, &f.task_id, true).unwrap()
    );
    assert_eq!(report.review_due[0].delivering_item_id, revision);
    assert_eq!(report.review_due[0].state, CiContinuationState::Satisfied);
    assert!(!f.db.ci_continuation_blocks_review(&f.task_id).unwrap());
    assert!(!f.db.ci_continuation_blocks_review(revision).unwrap());
}
