//! The `review_guide_single_call` attempt path: an attempt that runs as one
//! model call has no execution, and nothing that dispatches or reconciles
//! executions may bind one to it.

use std::collections::HashSet;

use super::*;
use crate::test_support::{create_active_chore, create_product, open_db, seed_review_guide_series};

const SINGLE_CALL_VERSION: &str = "review-guide-single-call-v1";

fn seeded() -> (tempfile::TempDir, WorkDb, String, String, String) {
    let (dir, db) = open_db();
    let product = create_product(&db);
    let root = create_active_chore(&db, &product, "single call guide");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET repo_remote_url = ?1 WHERE id = ?2",
            params!["https://github.com/acme/widget.git", root],
        )
        .unwrap();
    let (series_id, comparison_id) = seed_review_guide_series(&db, &root);
    (dir, db, root, series_id, comparison_id)
}

#[test]
fn starting_a_single_call_runs_the_attempt_without_an_execution() {
    let (_dir, db, root, series_id, comparison_id) = seeded();
    let attempt = db
        .create_pr_review_guide_attempt(&series_id, &comparison_id, boss_review_guide::PROMPT_VERSION)
        .unwrap();

    let started = db
        .start_single_call_pr_review_guide_attempt(&attempt.id, "claude-sonnet-4-6", SINGLE_CALL_VERSION)
        .unwrap()
        .expect("a queued full run starts");
    assert_eq!(started.status, "running");
    assert_eq!(started.execution_id, None);
    assert_eq!(started.driver.as_deref(), Some(boss_review_guide::SINGLE_CALL_DRIVER));
    assert_eq!(started.model.as_deref(), Some("claude-sonnet-4-6"));
    assert_eq!(started.prompt_version, SINGLE_CALL_VERSION);
    assert!(started.started_at.is_some());
    assert_eq!(
        db.get_pr_review_guide_summary_for_root(&root)
            .unwrap()
            .unwrap()
            .lifecycle,
        "generating"
    );

    let pending = db.pending_single_call_pr_review_guide_attempts().unwrap();
    assert_eq!(
        pending.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
        [attempt.id.as_str()]
    );
}

#[test]
fn dispatch_and_reconcile_never_bind_an_execution_to_a_single_call() {
    let (_dir, db, root, series_id, comparison_id) = seeded();
    let attempt = db
        .create_pr_review_guide_attempt(&series_id, &comparison_id, boss_review_guide::PROMPT_VERSION)
        .unwrap();
    db.start_single_call_pr_review_guide_attempt(&attempt.id, "m", SINGLE_CALL_VERSION)
        .unwrap();

    let dispatched = db.dispatch_pr_review_guide_attempt(&attempt.id, &root).unwrap();
    assert_eq!(dispatched.execution_id, None);
    let reconciled = db
        .reconcile_pr_review_guide_attempts_with_live_runs(&HashSet::new(), &|_| false)
        .unwrap();
    assert_eq!(reconciled, 0, "reconcile leaves a started single call to its runner");

    let after = db.get_pr_review_guide_attempt(&attempt.id).unwrap().unwrap();
    assert_eq!(after.status, "running");
    assert_eq!(after.execution_id, None);
    let executions: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM work_executions WHERE kind = 'pr_review_guide'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(executions, 0);
}

#[test]
fn starting_twice_is_idempotent() {
    let (_dir, db, _root, series_id, comparison_id) = seeded();
    let attempt = db
        .create_pr_review_guide_attempt(&series_id, &comparison_id, boss_review_guide::PROMPT_VERSION)
        .unwrap();
    let first = db
        .start_single_call_pr_review_guide_attempt(&attempt.id, "m", SINGLE_CALL_VERSION)
        .unwrap()
        .unwrap();
    let second = db
        .start_single_call_pr_review_guide_attempt(&attempt.id, "other", SINGLE_CALL_VERSION)
        .unwrap()
        .unwrap();
    assert_eq!(first.started_at, second.started_at);
    assert_eq!(second.model.as_deref(), Some("m"));
}

#[test]
fn an_attempt_already_bound_to_an_execution_is_not_taken() {
    let (_dir, db, root, series_id, comparison_id) = seeded();
    let attempt = db
        .create_pr_review_guide_attempt(&series_id, &comparison_id, boss_review_guide::PROMPT_VERSION)
        .unwrap();
    let bound = db.dispatch_pr_review_guide_attempt(&attempt.id, &root).unwrap();
    assert!(bound.execution_id.is_some());

    assert!(
        db.start_single_call_pr_review_guide_attempt(&attempt.id, "m", SINGLE_CALL_VERSION)
            .unwrap()
            .is_none()
    );
    let after = db.get_pr_review_guide_attempt(&attempt.id).unwrap().unwrap();
    assert_eq!(after.driver, None);
    assert!(db.pending_single_call_pr_review_guide_attempts().unwrap().is_empty());
}

#[test]
fn an_incremental_update_stays_on_the_agent_path() {
    let (_dir, db, root, series_id, comparison_id) = seeded();
    let attempt = db
        .create_pr_review_guide_attempt(&series_id, &comparison_id, boss_review_guide::UPDATE_PROMPT_VERSION)
        .unwrap();
    assert!(
        db.start_single_call_pr_review_guide_attempt(&attempt.id, "m", SINGLE_CALL_VERSION)
            .unwrap()
            .is_none()
    );
    let still = db.get_pr_review_guide_attempt(&attempt.id).unwrap().unwrap();
    assert_eq!(still.status, "queued");
    assert!(
        db.dispatch_pr_review_guide_attempt(&attempt.id, &root)
            .unwrap()
            .execution_id
            .is_some()
    );
}

#[test]
fn a_published_single_call_records_its_prompt_version_and_leaves_nothing_pending() {
    let (_dir, db, root, series_id, comparison_id) = seeded();
    let attempt = db
        .create_pr_review_guide_attempt(&series_id, &comparison_id, boss_review_guide::PROMPT_VERSION)
        .unwrap();
    db.start_single_call_pr_review_guide_attempt(&attempt.id, "m", SINGLE_CALL_VERSION)
        .unwrap();
    db.record_pr_review_guide_attempt_usage(&attempt.id, r#"{"input_tokens":10,"output_tokens":5}"#)
        .unwrap();

    let PublishReviewGuideOutcome::Published(version) = db
        .publish_pr_review_guide_version(&attempt.id, "# Guide\n", "# Guide\n")
        .unwrap()
    else {
        panic!("must publish")
    };
    assert_eq!(version.prompt_version, SINGLE_CALL_VERSION);
    let done = db.get_pr_review_guide_attempt(&attempt.id).unwrap().unwrap();
    assert_eq!(done.status, "succeeded");
    assert_eq!(
        done.provider_usage_json.as_deref(),
        Some(r#"{"input_tokens":10,"output_tokens":5}"#)
    );
    assert!(db.pending_single_call_pr_review_guide_attempts().unwrap().is_empty());
    assert_eq!(
        db.get_pr_review_guide_summary_for_root(&root)
            .unwrap()
            .unwrap()
            .lifecycle,
        "ready"
    );
}

#[test]
fn a_failed_single_call_fails_the_series_and_a_retry_can_start_a_fresh_one() {
    let (_dir, db, root, series_id, comparison_id) = seeded();
    let attempt = db
        .create_pr_review_guide_attempt(&series_id, &comparison_id, boss_review_guide::PROMPT_VERSION)
        .unwrap();
    db.start_single_call_pr_review_guide_attempt(&attempt.id, "m", SINGLE_CALL_VERSION)
        .unwrap();
    db.fail_pr_review_guide_attempt(&attempt.id, "the model call timed out")
        .unwrap();
    assert_eq!(
        db.get_pr_review_guide_summary_for_root(&root)
            .unwrap()
            .unwrap()
            .lifecycle,
        "failed"
    );
    assert!(db.pending_single_call_pr_review_guide_attempts().unwrap().is_empty());

    let RetryReviewGuideOutcome::Created(retry) = db
        .retry_pr_review_guide_on(
            &root,
            None,
            boss_review_guide::PROMPT_VERSION,
            GuideRunner::SingleCall {
                model: "m",
                prompt_version: SINGLE_CALL_VERSION,
            },
        )
        .unwrap()
    else {
        panic!("retry creates a new attempt")
    };
    assert_eq!(retry.status, "running");
    assert_eq!(retry.execution_id, None);
    assert_eq!(retry.driver.as_deref(), Some(boss_review_guide::SINGLE_CALL_DRIVER));
}

#[test]
fn an_agent_session_runner_still_binds_an_execution() {
    let (_dir, db, root, _series_id, _comparison_id) = seeded();
    let RetryReviewGuideOutcome::Created(attempt) = db
        .retry_pr_review_guide_on(
            &root,
            None,
            boss_review_guide::PROMPT_VERSION,
            GuideRunner::AgentSession,
        )
        .unwrap()
    else {
        panic!("creates an attempt")
    };
    assert!(attempt.execution_id.is_some());
    assert_eq!(attempt.driver, None);
}

#[test]
fn generate_on_a_single_call_reuses_the_live_single_call() {
    let (_dir, db, root, _series_id, _comparison_id) = seeded();
    let runner = GuideRunner::SingleCall {
        model: "m",
        prompt_version: SINGLE_CALL_VERSION,
    };
    let url = db
        .get_pr_review_guide_summary_for_root(&root)
        .unwrap()
        .unwrap()
        .canonical_pr_url;
    let RetryReviewGuideOutcome::Created(first) = db.generate_pr_review_guide_on(&root, &url, None, runner).unwrap()
    else {
        panic!("creates an attempt")
    };
    let RetryReviewGuideOutcome::AlreadyRequested(second) =
        db.generate_pr_review_guide_on(&root, &url, None, runner).unwrap()
    else {
        panic!("coalesces onto the live attempt")
    };
    assert_eq!(first.id, second.id);
    assert_eq!(second.driver.as_deref(), Some(boss_review_guide::SINGLE_CALL_DRIVER));
}
