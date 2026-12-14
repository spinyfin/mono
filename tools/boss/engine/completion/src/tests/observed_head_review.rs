use super::delta_rereview::ModeAwareStubEnqueuer;
use super::*;
use crate::work::ReviewVerdictInput;

const PR: &str = "https://github.com/spinyfin/mono/pull/4381";

#[tokio::test]
async fn an_equivalent_patch_skips_review_before_the_cycle_limit() {
    let (_dir, db, root, _) = setup(None, 3);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&root])
        .unwrap();
    let verifier = StubBranchVerifier::ok("branch");
    verifier.set_base_ref(Ok("main".into())).await;
    for head in ["old", "new"] {
        verifier
            .set_diff_signature("main", head, Ok("same authored patch".into()))
            .await;
    }
    let handler = integration_handler(db.clone(), PR)
        .with_enable_revision_triggered_reviews(true)
        .with_branch_verifier(verifier)
        .with_max_review_cycles(3)
        .with_review_batch_enqueuer(ModeAwareStubEnqueuer::new("new"));
    handler.reconcile_observed_head_review(&root, PR, "new").await;
    assert!(db.review_batches_for_cycle_root(&root).unwrap().is_empty());
    let outcome: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT gate_outcome FROM pr_review_verdicts WHERE work_item_id = ?1 AND head_sha = 'new'",
            [&root],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(outcome, "skipped_noop_clean");
    let item = db.get_work_item(&root).unwrap();
    let (WorkItem::Task(task) | WorkItem::Chore(task)) = item else {
        panic!("expected a task")
    };
    assert_eq!(task.status, TaskStatus::InReview);
}

fn setup(source: Option<ExecutionKind>, cycle: i64) -> (TempDir, Arc<WorkDb>, String, String) {
    let workspace = tempdir().unwrap();
    let (dir, db, _, revision, producer) = revision_fixture(workspace.path(), PR, "old");
    let root = db.review_cycle_root_id(&revision);
    // Revision creation also queues an execution; the shared fixture starts a
    // separate one explicitly. Retire the unused writer as completion does.
    for execution in db.list_executions(Some(&revision)).unwrap() {
        if execution.id != producer && !execution.status.is_terminal() {
            db.mark_execution_redundant(&execution.id).unwrap();
        }
    }
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&revision])
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed', kind = ?2, pr_head_after = ?3 WHERE id = ?1",
            rusqlite::params![
                producer,
                source
                    .as_ref()
                    .map_or("revision_implementation".into(), ToString::to_string),
                source.as_ref().map(|_| "new")
            ],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = 'new', last_reviewed_sha = 'old', review_cycle = ?2 WHERE id = ?1",
            rusqlite::params![root, cycle],
        )
        .unwrap();
    let review = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&root)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    WorkDb::insert_review_verdict_in_tx(
        &db.connect().unwrap(),
        &review.id,
        &root,
        &ReviewVerdictInput {
            head_sha: Some("old".into()),
            findings_count: 4,
            revision_warranted: false,
            gate_outcome: crate::work::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
        },
    )
    .unwrap();
    (dir, db, root, producer)
}

#[tokio::test]
async fn moved_heads_from_each_push_source_get_one_review_and_respect_the_cycle_cap() {
    for source in [
        None,
        Some(ExecutionKind::RevisionImplementation),
        Some(ExecutionKind::CiRemediation),
        Some(ExecutionKind::ConflictResolution),
    ] {
        for cycle in [1, 3] {
            let (_dir, db, root, _) = setup(source.clone(), cycle);
            let handler = integration_handler(db.clone(), PR)
                .with_enable_revision_triggered_reviews(true)
                .with_max_review_cycles(3)
                .with_review_batch_enqueuer(ModeAwareStubEnqueuer::new("new"));
            handler.reconcile_observed_head_review(&root, PR, "new").await;
            handler.reconcile_observed_head_review(&root, PR, "new").await;
            let batches = db.review_batches_for_cycle_root(&root).unwrap();
            if cycle < 3 {
                assert_eq!(batches.len(), 1, "source: {source:?}");
                assert_eq!(batches[0].target_sha, "new");
            } else {
                assert!(batches.is_empty(), "source: {source:?}");
                let outcome: String = db
                    .connect()
                    .unwrap()
                    .query_row(
                        "SELECT gate_outcome FROM pr_review_verdicts WHERE work_item_id = ?1 AND head_sha = 'new'",
                        [&root],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(outcome, "skipped_cycle_cap");
            }
        }
    }
}

#[tokio::test]
async fn reconciliation_waits_for_writers_and_recovers_on_a_later_probe() {
    let (_dir, db, root, producer) = setup(Some(ExecutionKind::RevisionImplementation), 1);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'running' WHERE id = ?1",
            [&producer],
        )
        .unwrap();
    let handler = integration_handler(db.clone(), PR)
        .with_enable_revision_triggered_reviews(true)
        .with_review_batch_enqueuer(ModeAwareStubEnqueuer::new("new"));
    handler.reconcile_observed_head_review(&root, PR, "new").await;
    assert!(db.review_batches_for_cycle_root(&root).unwrap().is_empty());
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&producer],
        )
        .unwrap();
    handler.reconcile_observed_head_review(&root, PR, "new").await;
    assert_eq!(db.review_batches_for_cycle_root(&root).unwrap().len(), 1);
}

#[test]
fn reconciliation_preserves_skips_parking_and_revision_review_switch() {
    let (_dir, db, root, producer) = setup(Some(ExecutionKind::RevisionImplementation), 1);
    assert!(
        db.moved_head_review_candidate(&root, PR, "new", false)
            .unwrap()
            .is_none()
    );
    assert!(
        db.moved_head_review_candidate(&root, PR, "old", true)
            .unwrap()
            .is_none()
    );
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET parked_at = '1' WHERE id = ?1", [&root])
        .unwrap();
    assert!(
        db.moved_head_review_candidate(&root, PR, "new", true)
            .unwrap()
            .is_none()
    );
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET parked_at = NULL WHERE id = ?1", [&root])
        .unwrap();
    assert!(
        db.moved_head_review_candidate(&root, PR, "new", true)
            .unwrap()
            .is_some()
    );
    db.record_settled_review_skip(
        &producer,
        &root,
        Some("new"),
        crate::work::REVIEW_GATE_OUTCOME_SKIPPED_NOOP,
        None,
    )
    .unwrap();
    assert!(
        db.moved_head_review_candidate(&root, PR, "new", true)
            .unwrap()
            .is_none()
    );
}
