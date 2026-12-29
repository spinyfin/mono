//! Settlement through the background reviewer: each case runs the passes the
//! poller would, one execution and one later pass applying it at a time.

use std::collections::VecDeque;

use boss_engine_merge_intent_review::TransientFailure;
use boss_engine_merge_intent_review_runner::BackgroundRepairReview;
use tokio::sync::Semaphore;

use super::super::background_test_support::{background, finished};
use super::*;

/// Answers from a script, then "equivalent". Every execution after the first
/// `ungated` ones waits for a permit.
struct ScriptedReview {
    script: Mutex<VecDeque<Result<Decision, TransientFailure>>>,
    calls: AtomicUsize,
    ungated: usize,
    gate: Semaphore,
}

fn scripted(
    ungated: usize,
    script: impl IntoIterator<Item = Result<Decision, TransientFailure>>,
) -> Arc<ScriptedReview> {
    Arc::new(ScriptedReview {
        script: Mutex::new(script.into_iter().collect()),
        calls: AtomicUsize::new(0),
        ungated,
        gate: Semaphore::new(0),
    })
}

#[async_trait::async_trait]
impl RepairReview for ScriptedReview {
    fn workspace_snapshots_enabled(&self) -> bool {
        true
    }

    async fn assess(&self, _: &str, _: &str, _: &str) -> Result<Decision, TransientFailure> {
        panic!("expected assess_for_ready")
    }

    async fn assess_for_ready(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &RepairReviewContext,
    ) -> Result<Decision, TransientFailure> {
        if self.calls.fetch_add(1, Ordering::SeqCst) >= self.ungated {
            self.gate.acquire().await.unwrap().forget();
        }
        let next = self.script.lock().unwrap().pop_front();
        next.unwrap_or_else(|| Ok(Decision::Equivalent("the repair is equivalent".into())))
    }
}

async fn pass(f: &DeltaReviewScene, review: &BackgroundRepairReview) {
    let dispatcher = StubDeltaReviewDispatcher::new("base-new");
    settle_with_delta_options(
        &f.db,
        &f.candidate,
        &f.github,
        review,
        Some(&dispatcher),
        SettleOptions {
            auto_review_bounce: true,
            repair_return_to_ready: true,
            delta_ai_review: true,
            keep_minor_review_fix: false,
            review_wakeup: false,
        },
    )
    .await
    .unwrap();
}

/// The pass that starts an execution, then the pass that applies its result.
async fn execution(f: &DeltaReviewScene, review: &BackgroundRepairReview) {
    pass(f, review).await;
    finished(review, PR, APPROVED, FIXED).await;
    pass(f, review).await;
}

/// `(attempts, outstanding error class)` for the repaired head.
fn attempt_state(f: &DeltaReviewScene) -> (i64, Option<String>) {
    f.db.connect()
        .unwrap()
        .query_row(
            "SELECT attempts, error_class FROM merge_intent_review_attempts WHERE head_sha = ?1",
            [FIXED],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
}

fn retry_due(f: &DeltaReviewScene) {
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intent_review_attempts SET last_attempt = unixepoch() - 10000",
            [],
        )
        .unwrap();
}

#[tokio::test]
async fn a_pending_review_is_applied_by_a_later_pass() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let inner = scripted(usize::MAX, []);
    let review = background(&f.db, inner.clone());

    pass(&f, &review).await;
    assert!(f.github.merges().is_empty());
    finished(&review, PR, APPROVED, FIXED).await;
    pass(&f, &review).await;

    assert_eq!(f.github.merges(), [FIXED]);
    assert_eq!(inner.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn each_execution_uses_one_attempt_so_the_third_can_still_succeed() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let failure = || Err(TransientFailure("model unavailable".into()));
    let inner = scripted(usize::MAX, [failure(), failure()]);
    let review = background(&f.db, inner.clone());

    execution(&f, &review).await;
    assert_eq!(attempt_state(&f).0, 1);
    for _ in 0..2 {
        retry_due(&f);
        execution(&f, &review).await;
    }

    assert_eq!(attempt_state(&f).0, 3);
    assert_eq!(inner.calls.load(Ordering::SeqCst), 3);
    assert_eq!(f.github.merges(), [FIXED]);
}

#[tokio::test]
async fn a_retryable_outcome_is_reviewed_again_and_the_merge_request_progresses() {
    for retryable in [
        Decision::AwaitingMainSnapshot("no snapshot of main yet".into()),
        Decision::ComparisonUnavailable {
            detail: "GitHub could not compare".into(),
            retryable: true,
        },
    ] {
        let f = DeltaReviewScene::new(APPROVED, FIXED);
        let inner = scripted(usize::MAX, [Ok(retryable)]);
        let review = background(&f.db, inner.clone());

        execution(&f, &review).await;
        assert!(f.github.merges().is_empty());
        retry_due(&f);
        execution(&f, &review).await;

        assert_eq!(inner.calls.load(Ordering::SeqCst), 2);
        assert_eq!(f.github.merges(), [FIXED]);
    }
}

#[tokio::test]
async fn a_pending_snapshot_retry_keeps_the_main_snapshot_requirement() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let inner = scripted(
        1,
        [Ok(Decision::AwaitingMainSnapshot("no snapshot of main yet".into()))],
    );
    let review = background(&f.db, inner.clone());
    execution(&f, &review).await;
    let waiting = || f.standing().unwrap().reason;
    assert_eq!(waiting().as_deref(), Some("waiting_for_main_snapshot"));

    retry_due(&f);
    pass(&f, &review).await;
    let pending = attempt_state(&f);
    pass(&f, &review).await;

    assert_eq!(pending.1.as_deref(), Some("main_snapshot"));
    assert_eq!(attempt_state(&f), pending);
    assert_eq!(waiting().as_deref(), Some("waiting_for_main_snapshot"));
    inner.gate.add_permits(1);
    finished(&review, PR, APPROVED, FIXED).await;
    pass(&f, &review).await;
    assert_eq!(f.github.merges(), [FIXED]);
}
