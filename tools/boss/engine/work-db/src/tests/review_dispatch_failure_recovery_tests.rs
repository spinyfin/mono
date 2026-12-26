//! Dispatch-failure recovery for PR-bound review items: the outage path that
//! must outlive the automatic generation budget, explicit restores, the
//! configured pool size, and the status effects of guide failures.

use boss_protocol::{
    ReviewBatchMemberRole, ReviewBatchMemberStatus, ReviewBatchPhase, ReviewBatchStatus, ReviewClassification,
    ReviewLanguageBucket, ReviewProfile,
};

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

fn open_db_with_pr() -> (tempfile::TempDir, WorkDb, String) {
    let (dir, db) = crate::test_support::open_db();
    let db = db.with_pr_state_checker(std::sync::Arc::new(FakePrStateChecker::always(PrOpenState::Open)));
    let root = create_test_chore_manual(&db, create_test_product(&db).id, "outage root");
    db.update_work_item(&root.id, WorkItemPatch::builder().pr_url(PR_URL).build())
        .unwrap();
    (dir, db, root.id)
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
    let (_dir, db, root) = open_db_with_pr();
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
    let (_dir, db, root) = open_db_with_pr();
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
    let (_dir, db, root) = open_db_with_pr();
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
    let launch = RequestExecutionInput::builder()
        .restore_review(db.board_launch_restores_review(&root).unwrap())
        .work_item_id(&root)
        .explicit_start(true)
        .build();
    let execution = db.request_execution(launch.clone()).unwrap();
    db.commit_board_launch(launch, &execution.id).unwrap();
    let newest = db.review_batches_for_cycle_root(&root).unwrap().remove(0);
    assert_eq!(newest.generation, 3);
    assert!(newest.explicit);
    assert_eq!(task(&db, &root).status, TaskStatus::InReview);
    assert!(task(&db, &root).dispatch_failed_reason.is_none());
}

#[test]
fn recovery_admission_honors_a_non_default_review_pool_size() {
    let (_dir, db, root) = open_db_with_pr();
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

    db.file_admission_deferred_attention(&root, PR_URL).unwrap();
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
    let (_dir, db, root) = open_db_with_pr();
    db.create_pre_merge_review_batch(input(&root), "https://github.com/example/repo")
        .unwrap();
    fail_newest_generation(&db, &root);
    let (series, comparison) = crate::test_support::seed_review_guide_series_for_pr(&db, &root, PR_URL, "base", "head");
    let attempt = db
        .create_pr_review_guide_attempt(&series, &comparison, "guide-v1")
        .unwrap();
    db.fail_pr_review_guide_attempt_pre_start(&attempt.id, "host unavailable")
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_guide_source_series SET last_capture_error = 'capture unavailable' WHERE id = ?1",
            [&series],
        )
        .unwrap();
    let (owned, execution) = db
        .retry_dispatch_failed_review_guide(&root, &FakePrStateChecker::always(PrOpenState::Open))
        .unwrap();
    assert!(owned);
    assert!(execution.is_none());
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_guide_attempts SET finished_at = '1' WHERE id = ?1",
            [&attempt.id],
        )
        .unwrap();
    assert!(db.list_dispatch_failed_recovery_candidates(0).unwrap().contains(&root));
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
    let (_dir, db, root) = open_db_with_pr();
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

#[test]
fn moved_head_returns_root_to_normal_admission() {
    struct MovedHead;
    impl PrStateChecker for MovedHead {
        fn check(&self, _: &str) -> anyhow::Result<PrOpenState> {
            Ok(PrOpenState::Open)
        }
        fn inspect(&self, _: &str) -> anyhow::Result<PrInspect> {
            Ok(PrInspect {
                open_state: PrOpenState::Open,
                head_sha: Some("new-head".into()),
                head_ref_name: None,
            })
        }
    }
    let (_dir, db, root) = open_db_with_pr();
    db.create_pre_merge_review_batch(input(&root), "https://github.com/example/repo")
        .unwrap();
    fail_newest_generation(&db, &root);
    for _ in 2..=3 {
        db.retry_pr_review_after_dispatch_failure(&root, &FakePrStateChecker::always(PrOpenState::Open))
            .unwrap()
            .unwrap();
        fail_newest_generation(&db, &root);
    }
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'todo' WHERE id = ?1", [&root])
        .unwrap();
    assert!(
        db.retry_pr_review_after_dispatch_failure(&root, &MovedHead)
            .unwrap()
            .is_none()
    );
    assert!(task(&db, &root).dispatch_failed_reason.is_none());
    assert_eq!(task(&db, &root).status, TaskStatus::InReview);
    assert!(
        db.list_tasks_awaiting_pre_merge_review_admission()
            .unwrap()
            .iter()
            .any(|candidate| candidate.task_id == root)
    );
    let mut fresh = input(&root);
    fresh.target_sha = "new-head".into();
    assert!(matches!(
        db.create_pre_merge_review_batch(fresh, "https://github.com/example/repo")
            .unwrap(),
        ReviewBatchDispatch::Created { .. }
    ));
}

#[test]
fn legacy_review_and_guide_failures_are_retried_independently() {
    for capture_error in [false, true] {
        let (_dir, db, root) = open_db_with_pr();
        let checker = FakePrStateChecker::always(PrOpenState::Open);
        db.update_work_item(&root, WorkItemPatch::builder().status("in_review").build())
            .unwrap();
        let legacy = db.request_pr_review(&root, &checker).unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'failed', finished_at = '1' WHERE id = ?1",
                [&legacy.id],
            )
            .unwrap();
        db.bounce_dispatch_failed_to_backlog(&root, "no_eligible_host", "down")
            .unwrap();
        let (series, comparison) =
            crate::test_support::seed_review_guide_series_for_pr(&db, &root, PR_URL, "base", "head");
        let attempt = db
            .create_pr_review_guide_attempt(&series, &comparison, "guide-v1")
            .unwrap();
        db.fail_pr_review_guide_attempt_pre_start(&attempt.id, "down").unwrap();
        if capture_error {
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE pr_review_guide_source_series SET last_capture_error = 'capture unavailable' WHERE id = ?1",
                    [&series],
                )
                .unwrap();
        }
        assert!(db.dispatch_failed_review_guide_is_owed(&root).unwrap());
        let retried = db
            .retry_pr_review_after_dispatch_failure(&root, &checker)
            .unwrap()
            .unwrap();
        assert_eq!(retried.kind, ExecutionKind::PrReview);
        assert_ne!(retried.id, legacy.id);
        let ready_guides: i64 = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM pr_review_guide_attempts a JOIN work_executions e ON e.id = a.execution_id WHERE a.series_id = ?1 AND a.status = 'running' AND e.status = 'ready' AND e.kind = 'pr_review_guide'",
                [&series],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(ready_guides, i64::from(!capture_error));
        assert_eq!(db.dispatch_failed_review_guide_is_owed(&root).unwrap(), capture_error);
        assert_eq!(task(&db, &root).dispatch_failed_reason.is_some(), capture_error);
    }
}

#[test]
fn stamped_failed_batches_are_due_at_every_generation() {
    let (_dir, db, root) = open_db_with_pr();
    db.create_pre_merge_review_batch(input(&root), "https://github.com/example/repo")
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'head' WHERE id = ?1", [&root])
        .unwrap();
    for generation in 1..=3 {
        fail_newest_generation(&db, &root);
        let sql = format!(
            "SELECT {}",
            crate::review_recovery_eligibility::dispatch_failed_review_due_sql("?1")
        );
        assert!(
            db.connect()
                .unwrap()
                .query_row(&sql, [&root], |r| r.get::<_, bool>(0))
                .unwrap(),
            "generation {generation}"
        );
        assert!(
            crate::review_badge::fetch_review_due(
                &db.connect().unwrap(),
                std::slice::from_ref(&root),
                crate::review_badge::ReviewKey::Owner,
            )
            .unwrap()
            .contains(&root),
            "generation {generation} projection must remain due"
        );
        db.retry_pr_review_after_dispatch_failure(&root, &FakePrStateChecker::always(PrOpenState::Open))
            .unwrap()
            .unwrap();
    }
}

#[test]
fn closed_pr_guide_retirement_preserves_pre_start_history() {
    let (_dir, db, root) = open_db_with_pr();
    let (series, comparison) = crate::test_support::seed_review_guide_series_for_pr(&db, &root, PR_URL, "base", "head");
    let attempt = db
        .create_pr_review_guide_attempt(&series, &comparison, "guide-v1")
        .unwrap();
    db.fail_pr_review_guide_attempt_pre_start(&attempt.id, "down").unwrap();
    db.retry_pr_review_after_dispatch_failure(&root, &FakePrStateChecker::always(PrOpenState::ClosedUnmerged))
        .unwrap();
    let (status, pre_start): (String, bool) = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT status, failed_pre_start FROM pr_review_guide_attempts WHERE id = ?1",
            [&attempt.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "superseded");
    assert!(pre_start);
    assert!(
        !db.retry_dispatch_failed_review_guide(&root, &FakePrStateChecker::always(PrOpenState::Open))
            .unwrap()
            .0
    );
}

#[test]
fn recovery_does_not_remint_a_batch_whose_reviewer_started() {
    let (_dir, db, root) = open_db_with_pr();
    db.create_pre_merge_review_batch(input(&root), "https://github.com/example/repo")
        .unwrap();
    fail_newest_generation(&db, &root);
    let batch = db.review_batches_for_cycle_root(&root).unwrap().remove(0);
    let member = db.review_batch_members(&batch.id).unwrap().remove(0);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET started_at = '1' WHERE id = ?1",
            [member.execution_id.unwrap()],
        )
        .unwrap();
    assert!(
        db.retry_pr_review_after_dispatch_failure(&root, &FakePrStateChecker::always(PrOpenState::Open))
            .unwrap()
            .is_none()
    );
    assert_eq!(db.review_batches_for_cycle_root(&root).unwrap().len(), 1);
}

fn pr_review_exec(db: &WorkDb, root: &str) -> WorkExecution {
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(root)
            .kind(ExecutionKind::PrReview)
            .status(ExecutionStatus::Ready)
            .build(),
    )
    .unwrap()
}

fn member_input(
    role: ReviewBatchMemberRole,
    execution_id: String,
    status: ReviewBatchMemberStatus,
) -> ReviewBatchMemberCreateInput {
    ReviewBatchMemberCreateInput::builder()
        .attempt(1)
        .provider_effort("medium")
        .requested_driver(match role {
            ReviewBatchMemberRole::AgyReviewer => "agy",
            ReviewBatchMemberRole::ClaudeReviewer => "claude",
            ReviewBatchMemberRole::CodexReviewer => "codex",
            ReviewBatchMemberRole::GrokReviewer => "grok",
            ReviewBatchMemberRole::Supervisor | ReviewBatchMemberRole::PostMergeReviewer => "claude",
        })
        .resolved_model("test-model")
        .role(role)
        .status(status)
        .execution_id(execution_id)
        .build()
}

#[test]
fn pre_start_failure_of_one_leaf_does_not_fail_a_started_sibling() {
    let (_dir, db, root) = open_db_with_pr();
    db.update_work_item(&root, WorkItemPatch::builder().status("in_review").build())
        .unwrap();
    let ReviewBatchDispatch::Created { batch, executions } = db
        .create_pre_merge_review_batch(input(&root), "https://github.com/example/repo")
        .unwrap()
    else {
        panic!("expected a newly-created review batch")
    };
    let running = executions[0].clone();
    let failed = executions[1].clone();
    db.force_started_at_for_test(&running.id, 1).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'running' WHERE id = ?1",
            [&running.id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batch_members SET status = 'running' WHERE execution_id = ?1",
            [&running.id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'failed', finished_at = '1' WHERE id = ?1",
            [&failed.id],
        )
        .unwrap();

    assert_eq!(
        db.fail_review_batch_for_dispatch_failure(&failed.id, "no_eligible_host", "down")
            .unwrap(),
        ReviewBatchDispatchFailure::MemberMarked
    );
    let after = db.review_batch(&batch.id).unwrap().unwrap();
    assert_ne!(after.status, ReviewBatchStatus::Failed);
    assert_eq!(db.get_execution(&running.id).unwrap().status, ExecutionStatus::Running);
    let members = db.review_batch_members(&batch.id).unwrap();
    let running_member = members
        .iter()
        .find(|member| member.execution_id.as_deref() == Some(running.id.as_str()))
        .unwrap();
    assert_eq!(running_member.status, ReviewBatchMemberStatus::Running);
    let failed_member = members
        .iter()
        .find(|member| member.execution_id.as_deref() == Some(failed.id.as_str()))
        .unwrap();
    assert_eq!(failed_member.status, ReviewBatchMemberStatus::Failed);
    assert!(task(&db, &root).dispatch_failed_reason.is_none());

    let RetryDeadReviewBatchMember::Retried(retry) = db.retry_dead_review_batch_member(&failed.id).unwrap() else {
        panic!("the failed leaf keeps its role-scoped retry")
    };
    assert_eq!(retry.kind, ExecutionKind::PrReview);
    let retry_member = db.review_batch_member_for_execution(&retry.id).unwrap().unwrap();
    assert_eq!(retry_member.role, failed_member.role);
    assert_eq!(retry_member.attempt, 2);
    assert_eq!(retry_member.batch_id, batch.id);
}

#[test]
fn supervisor_pre_start_failure_leaves_the_batch_for_dead_member_retry() {
    let (_dir, db, root) = open_db_with_pr();
    db.update_work_item(&root, WorkItemPatch::builder().status("in_review").build())
        .unwrap();
    let leaf_a = pr_review_exec(&db, &root);
    let leaf_b = pr_review_exec(&db, &root);
    let supervisor = pr_review_exec(&db, &root);
    db.force_started_at_for_test(&leaf_a.id, 1).unwrap();
    db.force_started_at_for_test(&leaf_b.id, 1).unwrap();
    let (batch, _) = db
        .create_review_batch(
            input(&root),
            &[
                member_input(
                    ReviewBatchMemberRole::ClaudeReviewer,
                    leaf_a.id.clone(),
                    ReviewBatchMemberStatus::Reported,
                ),
                member_input(
                    ReviewBatchMemberRole::CodexReviewer,
                    leaf_b.id.clone(),
                    ReviewBatchMemberStatus::Reported,
                ),
                member_input(
                    ReviewBatchMemberRole::Supervisor,
                    supervisor.id.clone(),
                    ReviewBatchMemberStatus::Pending,
                ),
            ],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batches SET status = 'supervising' WHERE id = ?1",
            [&batch.id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'failed', finished_at = '1' WHERE id = ?1",
            [&supervisor.id],
        )
        .unwrap();

    assert_eq!(
        db.fail_review_batch_for_dispatch_failure(&supervisor.id, "no_eligible_host", "down")
            .unwrap(),
        ReviewBatchDispatchFailure::MemberMarked
    );
    assert_eq!(
        db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Supervising
    );
    assert_eq!(task(&db, &root).status, TaskStatus::InReview);
    assert!(task(&db, &root).dispatch_failed_reason.is_none());

    let RetryDeadReviewBatchMember::Retried(retry) = db.retry_dead_review_batch_member(&supervisor.id).unwrap() else {
        panic!("the supervisor keeps its one role-scoped retry")
    };
    let retry_member = db.review_batch_member_for_execution(&retry.id).unwrap().unwrap();
    assert_eq!(retry_member.role, ReviewBatchMemberRole::Supervisor);
    assert_eq!(retry_member.attempt, 2);
    assert_eq!(
        db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Supervising
    );
}

#[test]
fn post_merge_pre_start_failure_stays_on_dead_member_retry() {
    let (_dir, db, root) = open_db_with_pr();
    let ReviewBatchDispatch::Created { batch, executions } = db
        .create_post_merge_review_batch(
            ReviewBatchCreateInput::builder()
                .cycle_root_id(&root)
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
                .phase(ReviewBatchPhase::PostMerge)
                .pr_number(42)
                .pr_url(PR_URL)
                .target_sha("merge-sha")
                .merge_sha("merge-sha")
                .build(),
            "https://github.com/example/repo",
        )
        .unwrap()
    else {
        panic!("expected a newly-created post-merge batch")
    };
    let execution_id = executions[0].id.clone();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'failed', finished_at = '1' WHERE id = ?1",
            [&execution_id],
        )
        .unwrap();

    assert_eq!(
        db.fail_review_batch_for_dispatch_failure(&execution_id, "no_eligible_host", "down")
            .unwrap(),
        ReviewBatchDispatchFailure::MemberMarked
    );
    assert_ne!(
        db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Failed
    );
    let candidates = db.list_dead_post_merge_review_batch_member_candidates().unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].execution_id, execution_id);

    let RetryDeadReviewBatchMember::Retried(retry) = db.retry_dead_review_batch_member(&execution_id).unwrap() else {
        panic!("a post-merge member keeps its one role-scoped retry")
    };
    let retry_member = db.review_batch_member_for_execution(&retry.id).unwrap().unwrap();
    assert_eq!(retry_member.role, ReviewBatchMemberRole::PostMergeReviewer);
    assert_eq!(retry_member.attempt, 2);
    assert_eq!(retry_member.batch_id, batch.id);
}

#[test]
fn guide_host_selection_does_not_clear_a_due_failed_batch_stamp() {
    let (_dir, db, root) = open_db_with_pr();
    db.create_pre_merge_review_batch(input(&root), "https://github.com/example/repo")
        .unwrap();
    fail_newest_generation(&db, &root);
    assert_eq!(
        task(&db, &root).dispatch_failed_reason.as_deref(),
        Some("no_eligible_host")
    );
    let (series, comparison) = crate::test_support::seed_review_guide_series_for_pr(&db, &root, PR_URL, "base", "head");
    let attempt = db
        .create_pr_review_guide_attempt(&series, &comparison, "guide-v1")
        .unwrap();
    let attempt = db.dispatch_pr_review_guide_attempt(&attempt.id, &root).unwrap();
    let execution_id = attempt.execution_id.expect("guide attempt is dispatched");
    db.record_pre_start_host(&execution_id, "local").unwrap();
    assert_eq!(
        task(&db, &root).dispatch_failed_reason.as_deref(),
        Some("no_eligible_host"),
        "a guide host must not clear a stamp the failed generation still depends on"
    );
}

#[tokio::test]
async fn stamp_dispatch_failed_preserving_status_writes_audit_and_board_change() {
    let (_dir, db, root) = open_db_with_pr();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&root])
        .unwrap();
    let mut sub = db.event_bus().subscribe(boss_event_bus::TopicFilter::kind(
        boss_event_bus::EventKind::WorkItemChanged,
    ));
    assert!(
        db.stamp_dispatch_failed_preserving_status(&root, "no_eligible_host", "down")
            .unwrap()
    );
    let after = task(&db, &root);
    assert_eq!(after.status, TaskStatus::Active);
    assert_eq!(after.dispatch_failed_reason.as_deref(), Some("no_eligible_host"));
    let basis: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT basis FROM task_status_audit
             WHERE work_item_id = ?1 AND property = 'dispatch_failed_reason'
             ORDER BY id DESC LIMIT 1",
            [&root],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        basis,
        boss_engine_storage_values::work_item_history::GUIDE_DISPATCH_FAILED_BASIS
    );
    let event = tokio::time::timeout(std::time::Duration::from_secs(1), sub.recv())
        .await
        .expect("stamp must publish a board change")
        .unwrap();
    assert!(matches!(
        event,
        boss_event_bus::Event::WorkItemChanged { task_id, .. } if task_id == root
    ));
}

/// Build a collecting batch whose `codex` leaf is on its last attempt and has
/// not started, while the other leaves already settled with `others`.
fn batch_with_last_attempt_leaf(
    db: &WorkDb,
    root: &str,
    others: &[(ReviewBatchMemberRole, ReviewBatchMemberStatus)],
) -> (ReviewBatch, WorkExecution) {
    let last = pr_review_exec(db, root);
    let mut inputs = Vec::new();
    for (role, status) in others {
        let exec = pr_review_exec(db, root);
        db.force_started_at_for_test(&exec.id, 1).unwrap();
        inputs.push(member_input(*role, exec.id, *status));
    }
    inputs.push(member_input(
        ReviewBatchMemberRole::CodexReviewer,
        last.id.clone(),
        ReviewBatchMemberStatus::Pending,
    ));
    let (batch, _) = db.create_review_batch(input(root), &inputs).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batch_members SET attempt = 2 WHERE execution_id = ?1",
            [&last.id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'failed', finished_at = '1' WHERE id = ?1",
            [&last.id],
        )
        .unwrap();
    (batch, last)
}

#[test]
fn last_attempt_pre_start_failure_advances_quorum_to_the_supervisor() {
    let (_dir, db, root) = open_db_with_pr();
    let (batch, last) = batch_with_last_attempt_leaf(
        &db,
        &root,
        &[
            (ReviewBatchMemberRole::ClaudeReviewer, ReviewBatchMemberStatus::Reported),
            (ReviewBatchMemberRole::GrokReviewer, ReviewBatchMemberStatus::Reported),
        ],
    );
    assert_eq!(
        db.fail_review_batch_for_dispatch_failure(&last.id, "no_eligible_host", "down")
            .unwrap(),
        ReviewBatchDispatchFailure::MemberMarked
    );
    assert_eq!(
        db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Supervising
    );
    assert!(
        db.review_batch_members(&batch.id)
            .unwrap()
            .iter()
            .any(|member| member.role == ReviewBatchMemberRole::Supervisor)
    );
}

#[test]
fn last_attempt_pre_start_failure_fails_a_batch_without_quorum() {
    let (_dir, db, root) = open_db_with_pr();
    let (batch, last) = batch_with_last_attempt_leaf(
        &db,
        &root,
        &[(ReviewBatchMemberRole::ClaudeReviewer, ReviewBatchMemberStatus::Reported)],
    );
    assert_eq!(
        db.fail_review_batch_for_dispatch_failure(&last.id, "no_eligible_host", "down")
            .unwrap(),
        ReviewBatchDispatchFailure::MemberMarked
    );
    assert_eq!(
        db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Failed
    );
}

#[test]
fn explicitly_requested_skipped_head_recovers_after_dispatch_failure() {
    for outcome in [REVIEW_GATE_OUTCOME_SKIPPED_NOOP, REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP] {
        let (_dir, db, root) = open_db_with_pr();
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&root)
                    .kind(ExecutionKind::ChoreImplementation)
                    .status(ExecutionStatus::Completed)
                    .build(),
            )
            .unwrap();
        db.record_settled_review_skip(&execution.id, &root, Some("head"), outcome, None, None)
            .unwrap();
        db.request_pre_merge_review_batch_for_pool(input(&root), 16).unwrap();
        for generation in 2..=3 {
            fail_newest_generation(&db, &root);
            let retried = db
                .retry_pr_review_after_dispatch_failure(&root, &FakePrStateChecker::always(PrOpenState::Open))
                .unwrap();
            assert!(retried.is_some(), "explicit review must survive dispatch failure");
            let batch = db.review_batches_for_cycle_root(&root).unwrap().remove(0);
            assert_eq!(batch.generation, generation);
            assert!(batch.explicit);
        }
    }
}
