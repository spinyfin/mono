//! Startup re-enqueue of review guides that failed before start on an
//! earlier build ([`WorkDb::reenqueue_pre_start_failed_review_guides`]).

use super::*;
use crate::test_support::{create_active_chore, create_product, open_db, seed_review_guide_series_for_pr};

const PR_URL: &str = "https://github.com/acme/widget/pull/9";
const OLD_BUILD: &str = "build-old";
const NEW_BUILD: &str = "build-new";

#[test]
fn dispatch_recovery_retries_guide_on_the_same_build_and_preserves_its_owner() {
    let (_dir, db) = open_db();
    let (root, series, comparison) = seeded_open_pr(&db);
    let failed = failed_attempt(&db, &series, &comparison, true, OLD_BUILD);
    db.bounce_dispatch_failed_to_backlog(&root, "no_eligible_host", "host unavailable")
        .unwrap();
    let sibling = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&root)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.record_pre_start_host(&sibling.id, "local").unwrap();
    assert!(
        query_task(&db.connect().unwrap(), &root)
            .unwrap()
            .unwrap()
            .dispatch_failed_reason
            .is_none()
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_guide_attempts SET finished_at = '1' WHERE id = ?1",
            [&failed.id],
        )
        .unwrap();
    assert!(
        db.list_dispatch_failed_recovery_candidates(1).unwrap().contains(&root),
        "guide failure must remain discoverable after a sibling clears the banner"
    );
    let execution = db
        .retry_pr_review_after_dispatch_failure(&root, &FakePrStateChecker::always(PrOpenState::Open))
        .unwrap()
        .unwrap();
    assert_eq!(execution.kind, ExecutionKind::PrReviewGuide);
    let attempt = db
        .pr_review_guide_attempt_for_execution(&execution.id)
        .unwrap()
        .unwrap();
    assert_eq!(attempt.series_id, series);
    assert_eq!(attempt.comparison_id, comparison);
    assert_ne!(attempt.id, failed.id);
    let owner = query_task(&db.connect().unwrap(), &root).unwrap().unwrap();
    assert_eq!(owner.status, TaskStatus::InReview);
    assert!(owner.dispatch_failed_reason.is_none());
    assert!(
        db.retry_pr_review_after_dispatch_failure(&root, &FakePrStateChecker::always(PrOpenState::Open))
            .unwrap()
            .is_none()
    );
    // A racing sweep that still sees the old stamp must leave ownership with
    // the queued guide rather than creating a memberless PR reviewer.
    db.bounce_dispatch_failed_to_backlog(&root, "no_eligible_host", "host unavailable")
        .unwrap();
    assert!(
        db.retry_pr_review_after_dispatch_failure(&root, &FakePrStateChecker::always(PrOpenState::Open))
            .unwrap()
            .is_none()
    );
    let root_executions = db.list_executions(Some(&root)).unwrap();
    assert_eq!(
        root_executions.len(),
        2,
        "owner history includes the sibling and its guide"
    );
    assert!(
        root_executions
            .iter()
            .any(|e| e.id == sibling.id && e.kind == ExecutionKind::PrReview)
    );
    assert!(
        root_executions
            .iter()
            .any(|e| e.id == execution.id && e.kind == ExecutionKind::PrReviewGuide && e.work_item_id == comparison)
    );
}

#[test]
fn live_pr_state_is_required_even_when_the_task_is_still_in_review() {
    for state in [PrOpenState::Merged, PrOpenState::ClosedUnmerged, PrOpenState::Open] {
        let (_dir, db) = open_db();
        let (_root, series, comparison) = seeded_open_pr(&db);
        failed_attempt(&db, &series, &comparison, true, OLD_BUILD);
        let report = db
            .reenqueue_pre_start_failed_review_guides(NEW_BUILD, &FakePrStateChecker::always(state.clone()))
            .unwrap();
        assert_eq!(report.reenqueued.len(), usize::from(state == PrOpenState::Open));
    }
}

#[test]
fn failed_pr_probe_does_not_admit_a_recovery_attempt() {
    struct Unavailable;
    impl PrStateChecker for Unavailable {
        fn check(&self, pr_url: &str) -> Result<PrOpenState> {
            assert_eq!(pr_url, PR_URL);
            anyhow::bail!("PR probe unavailable")
        }
    }
    let (_dir, db) = open_db();
    let (_root, series, comparison) = seeded_open_pr(&db);
    let failed = failed_attempt(&db, &series, &comparison, true, OLD_BUILD);
    let report = db
        .reenqueue_pre_start_failed_review_guides(NEW_BUILD, &Unavailable)
        .unwrap();
    assert!(report.reenqueued.is_empty());
    assert_eq!(attempt_for(&db, &failed.id), failed);
    let report = db
        .reenqueue_pre_start_failed_review_guides(NEW_BUILD, &FakePrStateChecker::always(PrOpenState::Open))
        .unwrap();
    assert_eq!(report.reenqueued.len(), 1);
}

#[test]
fn published_head_is_excluded_across_base_changes_but_a_new_head_is_eligible() {
    for (head, expected) in [("head", 0), ("different-head", 1)] {
        let (_dir, db) = open_db();
        let (root, series, comparison) = seeded_open_pr(&db);
        let published = db.create_pr_review_guide_attempt(&series, &comparison, "test").unwrap();
        assert!(matches!(
            db.publish_pr_review_guide_version(&published.id, "# Guide", "raw")
                .unwrap(),
            PublishReviewGuideOutcome::Published(_)
        ));
        let (new_series, new_comparison) = seed_review_guide_series_for_pr(&db, &root, PR_URL, "new-base", head);
        assert_eq!(new_series, series);
        assert_ne!(new_comparison, comparison);
        failed_attempt(&db, &series, &new_comparison, true, OLD_BUILD);
        let report = db
            .reenqueue_pre_start_failed_review_guides(NEW_BUILD, &FakePrStateChecker::always(PrOpenState::Open))
            .unwrap();
        assert_eq!(report.reenqueued.len(), expected, "{head}: {report:?}");
    }
}

/// An `in_review` task on `PR_URL` with a captured source series. Returns
/// `(root, series_id, comparison_id)`.
fn seeded_open_pr(db: &WorkDb) -> (String, String, String) {
    let root = create_active_chore(db, &create_product(db), "review guide re-enqueue test");
    db.update_work_item(
        &root,
        WorkItemPatch {
            status: Some("in_review".to_owned()),
            pr_url: Some(PR_URL.to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET repo_remote_url = ?1 WHERE id = ?2",
            params!["https://github.com/acme/widget.git", root],
        )
        .unwrap();
    let (series_id, comparison_id) = seed_review_guide_series_for_pr(db, &root, PR_URL, "base", "head");
    (root, series_id, comparison_id)
}

fn attempt_for(db: &WorkDb, attempt_id: &str) -> PrReviewGuideAttempt {
    let conn = db.connect().unwrap();
    query_pr_review_guide_attempt(&conn, attempt_id).unwrap().unwrap()
}

/// A queued attempt for `comparison_id` that failed with `error` on `build`.
fn failed_attempt(
    db: &WorkDb,
    series_id: &str,
    comparison_id: &str,
    pre_start: bool,
    build: &str,
) -> PrReviewGuideAttempt {
    let attempt = db
        .create_pr_review_guide_attempt(series_id, comparison_id, "review-guide-v1")
        .unwrap();
    db.fail_pr_review_guide_attempt_at(&attempt.id, "spawn refused", pre_start, build)
        .unwrap();
    attempt_for(db, &attempt.id)
}

#[test]
fn pre_start_failure_is_reenqueued_after_a_build_change_but_not_on_the_same_build() {
    let (_dir, db) = open_db();
    let (root, series_id, comparison_id) = seeded_open_pr(&db);
    let failed = failed_attempt(&db, &series_id, &comparison_id, true, OLD_BUILD);
    assert_eq!(failed.status, "failed");
    assert!(failed.failed_pre_start);
    assert_eq!(failed.failed_by_build.as_deref(), Some(OLD_BUILD));

    let same_build = db
        .reenqueue_pre_start_failed_review_guides(OLD_BUILD, &FakePrStateChecker::always(PrOpenState::Open))
        .unwrap();
    assert!(same_build.reenqueued.is_empty(), "{same_build:?}");

    let report = db
        .reenqueue_pre_start_failed_review_guides(NEW_BUILD, &FakePrStateChecker::always(PrOpenState::Open))
        .unwrap();
    assert_eq!(report.build, NEW_BUILD);
    assert_eq!(report.reenqueued.len(), 1, "{report:?}");
    let entry = &report.reenqueued[0];
    assert_eq!(entry.root_task_id, root);
    assert_eq!(entry.pr_url, PR_URL);
    assert_eq!(entry.failed_attempt_id, failed.id);

    // Admitted and dispatched like any other request: a bound attempt whose
    // execution is `ready`, so the coordinator applies the dispatch pause and
    // review pool when it claims it.
    let fresh = attempt_for(&db, &entry.new_attempt_id);
    assert_eq!(fresh.status, "running");
    assert_eq!(fresh.comparison_id, comparison_id);
    let execution = db.get_execution(fresh.execution_id.as_deref().unwrap()).unwrap();
    assert_eq!(execution.status, ExecutionStatus::Ready);
    assert_eq!(execution.kind, ExecutionKind::PrReviewGuide);

    // History is untouched.
    let old = attempt_for(&db, &failed.id);
    assert_eq!(old.status, "failed");
    assert_eq!(old.error.as_deref(), Some("spawn refused"));

    // A second restart on the new build finds the live attempt and does nothing.
    let again = db
        .reenqueue_pre_start_failed_review_guides(NEW_BUILD, &FakePrStateChecker::always(PrOpenState::Open))
        .unwrap();
    assert!(again.reenqueued.is_empty(), "{again:?}");
}

#[test]
fn post_start_failures_are_not_reenqueued() {
    let (_dir, db) = open_db();
    let (_root, series_id, comparison_id) = seeded_open_pr(&db);
    let failed = failed_attempt(&db, &series_id, &comparison_id, false, OLD_BUILD);
    assert!(!failed.failed_pre_start);

    let report = db
        .reenqueue_pre_start_failed_review_guides(NEW_BUILD, &FakePrStateChecker::always(PrOpenState::Open))
        .unwrap();
    assert!(report.reenqueued.is_empty(), "{report:?}");
}

#[test]
fn attempts_that_failed_before_the_build_was_recorded_are_not_reenqueued() {
    let (_dir, db) = open_db();
    let (_root, series_id, comparison_id) = seeded_open_pr(&db);
    let failed = failed_attempt(&db, &series_id, &comparison_id, true, OLD_BUILD);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_guide_attempts SET failed_by_build = NULL WHERE id = ?1",
            [&failed.id],
        )
        .unwrap();

    let report = db
        .reenqueue_pre_start_failed_review_guides(NEW_BUILD, &FakePrStateChecker::always(PrOpenState::Open))
        .unwrap();
    assert!(report.reenqueued.is_empty(), "{report:?}");
}

#[test]
fn merged_closed_deleted_and_replaced_prs_are_not_reenqueued() {
    for (label, sql) in [
        (
            "merged or closed (done)",
            "UPDATE tasks SET status = 'done' WHERE id = ?1",
        ),
        (
            "closed (archived)",
            "UPDATE tasks SET status = 'archived' WHERE id = ?1",
        ),
        ("deleted", "UPDATE tasks SET deleted_at = datetime('now') WHERE id = ?1"),
        (
            "replaced by another PR",
            "UPDATE tasks SET pr_url = 'https://github.com/acme/widget/pull/10' WHERE id = ?1",
        ),
    ] {
        let (_dir, db) = open_db();
        let (root, series_id, comparison_id) = seeded_open_pr(&db);
        failed_attempt(&db, &series_id, &comparison_id, true, OLD_BUILD);
        db.connect().unwrap().execute(sql, [&root]).unwrap();

        let report = db
            .reenqueue_pre_start_failed_review_guides(NEW_BUILD, &FakePrStateChecker::always(PrOpenState::Open))
            .unwrap();
        assert!(report.reenqueued.is_empty(), "{label}: {report:?}");
    }
}

#[test]
fn series_with_a_newer_attempt_or_a_published_guide_are_not_reenqueued() {
    let (_dir, db) = open_db();
    let (_root, series_id, comparison_id) = seeded_open_pr(&db);
    failed_attempt(&db, &series_id, &comparison_id, true, OLD_BUILD);

    // A newer, still-live attempt (a human retried by hand).
    let newer = db
        .create_pr_review_guide_attempt(&series_id, &comparison_id, "review-guide-v1")
        .unwrap();
    let report = db
        .reenqueue_pre_start_failed_review_guides(NEW_BUILD, &FakePrStateChecker::always(PrOpenState::Open))
        .unwrap();
    assert!(report.reenqueued.is_empty(), "newer live attempt: {report:?}");

    // The newer attempt publishes a guide for the same head.
    let PublishReviewGuideOutcome::Published(_) = db
        .publish_pr_review_guide_version(&newer.id, "# Guide\n", "raw")
        .unwrap()
    else {
        panic!("must publish")
    };
    let report = db
        .reenqueue_pre_start_failed_review_guides(NEW_BUILD, &FakePrStateChecker::always(PrOpenState::Open))
        .unwrap();
    assert!(report.reenqueued.is_empty(), "published guide: {report:?}");
}

#[test]
fn a_reenqueued_attempt_that_fails_again_is_not_retried_on_the_same_build() {
    let (_dir, db) = open_db();
    let (_root, series_id, comparison_id) = seeded_open_pr(&db);
    failed_attempt(&db, &series_id, &comparison_id, true, OLD_BUILD);

    let first = db
        .reenqueue_pre_start_failed_review_guides(NEW_BUILD, &FakePrStateChecker::always(PrOpenState::Open))
        .unwrap();
    assert_eq!(first.reenqueued.len(), 1);
    let retried = &first.reenqueued[0].new_attempt_id;

    // The retry fails before start again, on the build that retried it.
    db.fail_pr_review_guide_attempt_at(retried, "spawn refused again", true, NEW_BUILD)
        .unwrap();
    for _ in 0..2 {
        let report = db
            .reenqueue_pre_start_failed_review_guides(NEW_BUILD, &FakePrStateChecker::always(PrOpenState::Open))
            .unwrap();
        assert!(report.reenqueued.is_empty(), "no loop on one build: {report:?}");
    }

    // A later, different build gets exactly one more try.
    let next = db
        .reenqueue_pre_start_failed_review_guides("build-newer", &FakePrStateChecker::always(PrOpenState::Open))
        .unwrap();
    assert_eq!(next.reenqueued.len(), 1, "{next:?}");
    assert_eq!(next.reenqueued[0].failed_attempt_id, *retried);
}

#[test]
fn permanent_pre_start_execution_failure_marks_the_attempt_pre_start() {
    let (_dir, db) = open_db();
    let (root, _series_id, _comparison_id) = seeded_open_pr(&db);
    let RetryReviewGuideOutcome::Created(attempt) = db.retry_pr_review_guide(&root, None, "test").unwrap() else {
        panic!("must create attempt")
    };
    let execution_id = attempt.execution_id.expect("dispatched");

    let (_, _, outcome) = db
        .record_pre_start_failure(&execution_id, "agent", None, "hook-trust gate refused", &[])
        .unwrap();
    assert!(matches!(outcome, PreStartFailureOutcome::PermanentFail));

    let failed = attempt_for(&db, &attempt.id);
    assert_eq!(failed.status, "failed");
    assert!(failed.failed_pre_start);
    assert_eq!(
        failed.error.as_deref(),
        Some("The review guide worker could not be started")
    );
}

#[test]
fn orphaned_execution_is_not_treated_as_a_pre_start_failure() {
    let (_dir, db) = open_db();
    let (root, _series_id, _comparison_id) = seeded_open_pr(&db);
    let RetryReviewGuideOutcome::Created(attempt) = db.retry_pr_review_guide(&root, None, "test").unwrap() else {
        panic!("must create attempt")
    };
    let execution_id = attempt.execution_id.expect("dispatched");
    db.finish_pr_review_guide_attempt_for_terminal_execution(
        &execution_id,
        ExecutionStatus::Orphaned,
        "execution orphaned",
        false,
    )
    .unwrap();

    let failed = attempt_for(&db, &attempt.id);
    assert_eq!(failed.status, "failed");
    assert!(!failed.failed_pre_start);
    let report = db
        .reenqueue_pre_start_failed_review_guides(NEW_BUILD, &FakePrStateChecker::always(PrOpenState::Open))
        .unwrap();
    assert!(report.reenqueued.is_empty(), "{report:?}");
}

#[test]
fn closed_pr_retires_the_failed_guide_candidacy_in_one_pass_and_keeps_history() {
    let (_dir, db) = open_db();
    let (root, series, comparison) = seeded_open_pr(&db);
    let failed = failed_attempt(&db, &series, &comparison, true, OLD_BUILD);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_guide_attempts SET finished_at = '1' WHERE id = ?1",
            [&failed.id],
        )
        .unwrap();
    db.bounce_dispatch_failed_to_backlog(&root, "no_eligible_host", "host unavailable")
        .unwrap();
    assert!(db.list_dispatch_failed_recovery_candidates(1).unwrap().contains(&root));
    assert!(
        db.retry_pr_review_after_dispatch_failure(&root, &FakePrStateChecker::always(PrOpenState::ClosedUnmerged))
            .unwrap()
            .is_none()
    );
    assert!(
        !db.list_dispatch_failed_recovery_candidates(1).unwrap().contains(&root),
        "a closed PR must leave the candidate set after one pass"
    );
    let owner = query_task(&db.connect().unwrap(), &root).unwrap().unwrap();
    assert!(owner.dispatch_failed_reason.is_none());
    assert!(
        db.connect()
            .unwrap()
            .query_row(
                "SELECT failed_pre_start FROM pr_review_guide_attempts WHERE id = ?1",
                [&failed.id],
                |r| r.get::<_, bool>(0),
            )
            .unwrap()
    );
    // The failed attempt itself is preserved as history.
    assert_eq!(
        db.connect()
            .unwrap()
            .query_row(
                "SELECT status FROM pr_review_guide_attempts WHERE id = ?1",
                [&failed.id],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
        "superseded"
    );
}
