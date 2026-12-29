use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::*;

const PR: &str = "https://github.com/acme/repo/pull/1";

struct IgnoreFinished;

#[async_trait]
impl ReviewFinished for IgnoreFinished {
    async fn review_finished(&self, _: &str) {}
}

/// Answers `assess_for_merge_intent` from a script, then "equivalent". A
/// `None` entry never answers.
#[derive(Default)]
struct ScriptedReview {
    calls: AtomicUsize,
    plain_calls: AtomicUsize,
    script: Mutex<VecDeque<Option<Result<Decision, TransientFailure>>>>,
}

fn scripted(script: impl IntoIterator<Item = Option<Result<Decision, TransientFailure>>>) -> Arc<ScriptedReview> {
    Arc::new(ScriptedReview {
        script: Mutex::new(script.into_iter().collect()),
        ..ScriptedReview::default()
    })
}

fn equivalent() -> Decision {
    Decision::Equivalent("the repair is equivalent".to_owned())
}

#[async_trait]
impl RepairReview for ScriptedReview {
    async fn assess(&self, _: &str, _: &str, _: &str) -> Result<Decision, TransientFailure> {
        self.plain_calls.fetch_add(1, Ordering::SeqCst);
        Ok(equivalent())
    }

    async fn assess_for_merge_intent(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &RepairReviewContext,
    ) -> Result<Decision, TransientFailure> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let next = self.script.lock().unwrap().pop_front();
        match next {
            Some(Some(result)) => result,
            Some(None) => std::future::pending().await,
            None => Ok(equivalent()),
        }
    }
}

fn background(inner: Arc<ScriptedReview>) -> BackgroundRepairReview {
    let db = Arc::new(WorkDb::open(PathBuf::from(":memory:")).unwrap());
    BackgroundRepairReview::new(inner, BackgroundReviewRuntimeHandle::new(db, Arc::new(IgnoreFinished)))
}

async fn request(review: &BackgroundRepairReview) -> Result<Decision, TransientFailure> {
    review
        .assess_for_merge_intent(PR, "approved", "repaired", &RepairReviewContext::default())
        .await
}

fn state(review: &BackgroundRepairReview) -> ReviewRunState {
    review.review_state(PR, "approved", "repaired", AssessmentKind::Repair)
}

async fn finished(review: &BackgroundRepairReview) {
    while state(review) == ReviewRunState::Pending {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Start a background review, wait for it, and read its result.
async fn run_once(review: &BackgroundRepairReview) -> Result<Decision, TransientFailure> {
    assert_eq!(request(review).await.unwrap(), Decision::ReviewPending);
    finished(review).await;
    assert_eq!(state(review), ReviewRunState::Ready);
    request(review).await
}

#[tokio::test]
async fn a_review_started_off_the_loop_is_applied_from_its_recorded_result() {
    let inner = scripted([]);
    let review = background(inner.clone());

    assert_eq!(request(&review).await.unwrap(), Decision::ReviewPending);
    assert_eq!(state(&review), ReviewRunState::Pending);
    assert_eq!(request(&review).await.unwrap(), Decision::ReviewPending);
    finished(&review).await;

    assert_eq!(request(&review).await.unwrap(), equivalent());
    assert_eq!(inner.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_retryable_result_is_handed_out_once_and_the_next_request_reviews_again() {
    for retryable in [
        Decision::AwaitingMainSnapshot("no snapshot of main yet".to_owned()),
        Decision::ComparisonUnavailable {
            detail: "GitHub could not compare".to_owned(),
            retryable: true,
        },
    ] {
        let inner = scripted([Some(Ok(retryable.clone()))]);
        let review = background(inner.clone());

        assert_eq!(run_once(&review).await.unwrap(), retryable);
        assert_eq!(state(&review), ReviewRunState::Idle);
        assert_eq!(run_once(&review).await.unwrap(), equivalent());
        assert_eq!(inner.calls.load(Ordering::SeqCst), 2);
    }
}

#[tokio::test(start_paused = true)]
async fn a_background_review_past_its_deadline_is_recorded_as_a_transient_failure() {
    let review = background(scripted([None]));

    let failure = run_once(&review).await.unwrap_err();

    assert!(failure.0.contains("did not finish within"), "{}", failure.0);
}

#[tokio::test(start_paused = true)]
async fn an_inline_review_is_cut_off_before_the_reconcile_budget() {
    let review = background(scripted([None])).with_enabled(|| false);

    let failure = request(&review).await.unwrap_err();

    assert!(failure.0.contains("did not finish within 50 seconds"), "{}", failure.0);
}

#[tokio::test]
async fn switching_background_execution_off_and_on_takes_effect_on_the_next_call() {
    let enabled = Arc::new(AtomicBool::new(true));
    let flag = enabled.clone();
    // The first, background, execution never answers, so it stays pending.
    let inner = scripted([None]);
    let review = background(inner.clone()).with_enabled(move || flag.load(Ordering::SeqCst));
    assert_eq!(request(&review).await.unwrap(), Decision::ReviewPending);

    enabled.store(false, Ordering::SeqCst);
    while inner.calls.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(state(&review), ReviewRunState::Idle);
    assert_eq!(request(&review).await.unwrap(), equivalent());

    enabled.store(true, Ordering::SeqCst);
    assert_eq!(state(&review), ReviewRunState::Pending);
}

#[tokio::test]
async fn a_plain_assessment_stays_plain_in_the_background() {
    let inner = scripted([]);
    let review = background(inner.clone());

    assert_eq!(
        review.assess(PR, "approved", "repaired").await.unwrap(),
        Decision::ReviewPending
    );
    finished(&review).await;
    assert_eq!(review.assess(PR, "approved", "repaired").await.unwrap(), equivalent());

    assert_eq!(inner.plain_calls.load(Ordering::SeqCst), 1);
    assert_eq!(inner.calls.load(Ordering::SeqCst), 0);
}
