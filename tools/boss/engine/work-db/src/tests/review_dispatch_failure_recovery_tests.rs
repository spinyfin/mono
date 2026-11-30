//! Dispatch-failure recovery for PR-bound review items: the outage path that
//! must outlive the automatic generation budget, explicit restores, the
//! configured pool size, and the status effects of guide failures.

use boss_protocol::{ReviewBatchPhase, ReviewBatchStatus, ReviewClassification, ReviewLanguageBucket, ReviewProfile};

use super::*;

const PR_URL: &str = "https://github.com/example/repo/pull/42";

fn input(root: &str) -> ReviewBatchCreateInput {
    ReviewBatchCreateInput::builder()
        .cycle_root_id(root)
        .base_sha("base-sha")
        .classification(
            ReviewClassification::builder()
                .changed_files(vec!["tools/boss/engine/pr-review/src/parsing.rs".to_owned()])
                .complexity_flags(vec![])
                .has_production_code(true)
                .metadata_missing(vec![])
                .production_languages(vec![ReviewLanguageBucket::Rust])
                .profile(ReviewProfile::Light)
                .subsystem_buckets(vec!["tools/boss/engine".to_owned()])
                .additions(12)
                .deletions(3)
                .build(),
        )
        .phase(ReviewBatchPhase::PreMerge)
        .pr_number(42)
        .pr_url(PR_URL)
        .target_sha("head")
        .build()
}

fn open_db_with_pr() -> (WorkDb, String) {
    let db = WorkDb::open(temp_db_path("review-dispatch-failure-recovery"))
        .unwrap()
        .with_pr_state_checker(std::sync::Arc::new(FakePrStateChecker::always(PrOpenState::Open)));
    let root = create_test_chore_manual(&db, create_test_product(&db).id, "outage root");
    db.update_work_item(&root.id, WorkItemPatch::builder().pr_url(PR_URL).build())
        .unwrap();
    (db, root.id)
}

fn task(db: &WorkDb, id: &str) -> Task {
    query_task(&db.connect().unwrap(), id).unwrap().unwrap()
}

/// Fail the newest generation before any reviewer started and stamp the root
/// exactly as a permanent pre-start dispatch failure does.
fn fail_newest_generation(db: &WorkDb, root: &str) {
    let batch = db.review_batches_for_cycle_root(root).unwrap().remove(0);
    let member = db.review_batch_members(&batch.id).unwrap().remove(0);
    db.fail_review_batch_for_dispatch_failure(member.execution_id.as_deref().unwrap(), "no_eligible_host", "down")
        .unwrap();
    db.bounce_dispatch_failed_to_backlog(root, "no_eligible_host", "down")
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET dispatch_failed_at = '1' WHERE id = ?1", [root])
        .unwrap();
}

fn poller_would_readmit(db: &WorkDb, root: &str) -> bool {
    let sql = format!(
        "SELECT {}",
        crate::review_batches::pre_merge_review_needs_readmission_sql("?1")
    );
    db.connect().unwrap().query_row(&sql, [root], |r| r.get(0)).unwrap()
}

#[test]
fn outage_outlasting_the_automatic_generation_budget_still_recovers() {
    let (db, root) = open_db_with_pr();
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let ReviewBatchDispatch::Created { .. } = db
        .create_pre_merge_review_batch(input(&root), "https://github.com/example/repo")
        .unwrap()
    else {
        panic!("expected generation 1")
    };
    fail_newest_generation(&db, &root);
    // The deferred-admission poller must leave a stamped root to the sweep,
    // otherwise it burns the automatic budget while dispatch is still refused.
    assert!(!poller_would_readmit(&db, &root));

    // Several sweep passes during the outage, each failing before start.
    for expected_generation in 2..=4 {
        let retried = db
            .retry_pr_review_after_dispatch_failure(&root, &checker)
            .unwrap()
            .expect("sweep admits a replacement generation");
        assert_eq!(task(&db, &root).status, TaskStatus::InReview);
        assert!(task(&db, &root).dispatch_failed_reason.is_none());
        let newest = db.review_batches_for_cycle_root(&root).unwrap().remove(0);
        assert_eq!(newest.generation, expected_generation);
        assert!(db.review_batch_member_for_execution(&retried.id).unwrap().is_some());
        fail_newest_generation(&db, &root);
        assert_eq!(
            db.review_batches_for_cycle_root(&root).unwrap().remove(0).status,
            ReviewBatchStatus::Failed
        );
    }
    // Hosts return: the next pass admits a fresh review that can run.
    let recovered = db
        .retry_pr_review_after_dispatch_failure(&root, &checker)
        .unwrap()
        .expect("review admitted after the outage");
    assert_eq!(db.review_batches_for_cycle_root(&root).unwrap().remove(0).generation, 5);
    assert_eq!(recovered.status, ExecutionStatus::Ready);
    assert_eq!(task(&db, &root).status, TaskStatus::InReview);
}

#[test]
fn churn_count_is_per_failed_generation_not_per_leaf_execution() {
    let (db, root) = open_db_with_pr();
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    db.create_pre_merge_review_batch(input(&root), "https://github.com/example/repo")
        .unwrap();
    fail_newest_generation(&db, &root);
    db.retry_pr_review_after_dispatch_failure(&root, &checker).unwrap();
    fail_newest_generation(&db, &root);
    let executions = i64::try_from(db.list_executions(Some(&root)).unwrap().len()).unwrap();
    assert!(executions > 2, "each generation owns several leaf executions");
    assert_eq!(db.count_recent_review_dispatch_failures(&root, 0).unwrap(), 2);
}

#[test]
fn explicit_restore_of_a_generation_two_failure_mints_generation_three() {
    let (db, root) = open_db_with_pr();
    db.create_pre_merge_review_batch(input(&root), "https://github.com/example/repo")
        .unwrap();
    fail_newest_generation(&db, &root);
    db.retry_pr_review_after_dispatch_failure(&root, &FakePrStateChecker::always(PrOpenState::Open))
        .unwrap()
        .unwrap();
    fail_newest_generation(&db, &root);
    assert_eq!(task(&db, &root).status, TaskStatus::InReview);
    // A bounced row (the legacy card state) restored by a human gesture.
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'todo', autostart = 0 WHERE id = ?1", [&root])
        .unwrap();
    db.request_execution(
        RequestExecutionInput::builder()
            .work_item_id(&root)
            .explicit_start(true)
            .build(),
    )
    .unwrap();
    let newest = db.review_batches_for_cycle_root(&root).unwrap().remove(0);
    assert_eq!(newest.generation, 3);
    assert!(newest.explicit);
    assert_eq!(task(&db, &root).status, TaskStatus::InReview);
    assert!(task(&db, &root).dispatch_failed_reason.is_none());
}

#[test]
fn recovery_admission_honors_a_non_default_review_pool_size() {
    let (db, root) = open_db_with_pr();
    let other = create_test_chore_manual(&db, create_test_product(&db).id, "occupies the pool");
    db.update_work_item(
        &other.id,
        WorkItemPatch::builder()
            .pr_url("https://github.com/example/repo/pull/43")
            .build(),
    )
    .unwrap();
    let mut occupying = input(&other.id);
    occupying.pr_url = "https://github.com/example/repo/pull/43".into();
    occupying.pr_number = 43;
    db.create_pre_merge_review_batch(occupying, "https://github.com/example/repo")
        .unwrap();
    db.create_pre_merge_review_batch(input(&root), "https://github.com/example/repo")
        .ok();
    fail_newest_generation(&db, &root);

    let tiny = db.clone().with_review_pool_size(1);
    let retried = tiny
        .retry_pr_review_after_dispatch_failure(&root, &FakePrStateChecker::always(PrOpenState::Open))
        .unwrap();
    assert!(retried.is_none(), "a one-slot pool is already full");
    assert!(task(&db, &root).dispatch_failed_reason.is_some());
    assert_eq!(db.review_batches_for_cycle_root(&root).unwrap().len(), 1);

    let roomy = db.clone().with_review_pool_size(8);
    assert!(
        roomy
            .retry_pr_review_after_dispatch_failure(&root, &FakePrStateChecker::always(PrOpenState::Open))
            .unwrap()
            .is_some()
    );
}

#[test]
fn failed_guide_retry_does_not_block_batch_review_recovery() {
    let (db, root) = open_db_with_pr();
    db.create_pre_merge_review_batch(input(&root), "https://github.com/example/repo")
        .unwrap();
    fail_newest_generation(&db, &root);
    // A guide failed pre-start for this root; its re-enqueue yields nothing.
    let conn = db.connect().unwrap();
    conn.execute(
        "INSERT INTO pr_review_guide_source_series (id, root_task_id, canonical_pr_url, created_at, updated_at)
         VALUES ('series-1', ?1, ?2, '1', '1')",
        rusqlite::params![root, PR_URL],
    )
    .ok();
    drop(conn);
    let retried = db
        .retry_pr_review_after_dispatch_failure(&root, &FakePrStateChecker::always(PrOpenState::Open))
        .unwrap();
    assert!(
        retried.is_some(),
        "the review is retried even though guide recovery produced nothing"
    );
    assert_eq!(task(&db, &root).status, TaskStatus::InReview);
}

#[test]
fn guide_failure_stamp_preserves_an_active_owner_status() {
    let (db, root) = open_db_with_pr();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&root])
        .unwrap();
    assert!(
        db.stamp_dispatch_failed_preserving_status(&root, "no_eligible_host", "down")
            .unwrap()
    );
    let after = task(&db, &root);
    assert_eq!(after.status, TaskStatus::Active);
    assert_eq!(after.dispatch_failed_reason.as_deref(), Some("no_eligible_host"));
}
