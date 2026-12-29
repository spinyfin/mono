//! Bounded background execution of merge-intent reviews.
//!
//! The merge poller's loop must stay a detection loop: a review takes tens of
//! seconds, and awaiting one inline stalls the trunk observer, kicks, keyed
//! reconciles and every other PR's adaptive timer. This module runs the
//! review on bounded background tasks instead. A task records its result in
//! `merge_intent_review_runs` and requests a keyed reconcile; the next pass
//! applies the recorded result without waiting for a model.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use boss_engine_merge_intent_review::{
    AssessmentKind, Decision, RepairReview, RepairReviewContext, ReviewFixContext, TransientFailure,
};
use boss_engine_utils::epoch_time::now_epoch_secs;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use crate::work::{MergeIntentReviewRun, MergeIntentReviewRunKey, WorkDb};

/// A review is one short agent run (90 s) or one structured model call. Four
/// in flight keeps a burst from serialising behind one slow PR while still
/// bounding concurrent model calls.
const MAX_CONCURRENT_REVIEWS: usize = 4;
/// A running task that has not completed in this long is presumed lost. The
/// review's own deadline is 90 s; this leaves room for queueing and teardown.
const RUNNING_STALE_AFTER: Duration = Duration::from_secs(10 * 60);
/// A queued task that never started (the process died before acquiring a
/// permit) is retryable after this long.
const QUEUED_STALE_AFTER: Duration = Duration::from_secs(30 * 60);

static NEXT_RUN_ID: AtomicU64 = AtomicU64::new(1);

/// The runtime is cloned into each job. The underlying reviewer is supplied
/// by the wrapper that started the job, so a startup rebuild cannot replace
/// the queue or change a review that is already running.
#[derive(Clone)]
pub(crate) struct BackgroundReviewRuntimeHandle {
    inner: Arc<BackgroundReviewRuntimeInner>,
}

struct BackgroundReviewRuntimeInner {
    work_db: Arc<WorkDb>,
    publisher: Arc<dyn boss_execution_contracts::ExecutionPublisher>,
    permits: Arc<Semaphore>,
}

impl BackgroundReviewRuntimeHandle {
    pub(crate) fn new(work_db: Arc<WorkDb>, publisher: Arc<dyn boss_execution_contracts::ExecutionPublisher>) -> Self {
        Self {
            inner: Arc::new(BackgroundReviewRuntimeInner {
                work_db,
                publisher,
                permits: Arc::new(Semaphore::new(MAX_CONCURRENT_REVIEWS)),
            }),
        }
    }

    fn run_is_live(&self, run: &MergeIntentReviewRun, now: i64) -> bool {
        if run.owner_pid != i64::from(std::process::id()) {
            return false;
        }
        match run.state.as_str() {
            "queued" => now.saturating_sub(run.queued_at) < QUEUED_STALE_AFTER.as_secs() as i64,
            "running" => run
                .started_at
                .is_some_and(|started| now.saturating_sub(started) < RUNNING_STALE_AFTER.as_secs() as i64),
            _ => false,
        }
    }

    fn next_run_token(&self) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        format!(
            "{}-{nanos}-{}",
            std::process::id(),
            NEXT_RUN_ID.fetch_add(1, Ordering::Relaxed)
        )
    }

    fn enqueue(
        &self,
        inner: Arc<dyn RepairReview>,
        request: ReviewRequest,
        key: MergeIntentReviewRunKey,
        run_token: String,
    ) {
        let runtime = self.clone();
        boss_task_scope::spawn(async move {
            let _permit = match runtime.inner.permits.clone().acquire_owned().await {
                Ok(permit) => permit,
                Err(_) => return,
            };
            let started = now_epoch_secs();
            let _ = runtime
                .inner
                .work_db
                .mark_merge_intent_review_run_started(&key, &run_token, started);
            let outcome = runtime.run(inner, request).await;
            let result_json = match serde_json::to_string(&StoredReviewOutcome::from(outcome)) {
                Ok(json) => json,
                Err(err) => {
                    tracing::warn!(
                        pr_url = %key.pr_url,
                        kind = %key.kind,
                        ?err,
                        "merge-intent review: could not serialize the background result"
                    );
                    return;
                }
            };
            let _ =
                runtime
                    .inner
                    .work_db
                    .finish_merge_intent_review_run(&key, &run_token, &result_json, now_epoch_secs());
            runtime.inner.publisher.request_pr_reconcile(&key.pr_url).await;
        });
    }

    async fn run(&self, inner: Arc<dyn RepairReview>, request: ReviewRequest) -> Result<Decision, TransientFailure> {
        let started = std::time::Instant::now();
        let (kind, pr_url) = (request.kind(), request.pr_url().to_owned());
        let result = match request {
            ReviewRequest::Repair {
                pr_url,
                approved_head,
                repaired_head,
                context,
            } => {
                inner
                    .assess_for_merge_intent(&pr_url, &approved_head, &repaired_head, &context)
                    .await
            }
            ReviewRequest::Ready {
                pr_url,
                approved_head,
                repaired_head,
                context,
            } => {
                inner
                    .assess_for_ready(&pr_url, &approved_head, &repaired_head, &context)
                    .await
            }
            ReviewRequest::ReviewFix {
                pr_url,
                approved_head,
                repaired_head,
                context,
            } => {
                inner
                    .assess_review_fix(&pr_url, &approved_head, &repaired_head, &context)
                    .await
            }
        };
        tracing::info!(
            %pr_url,
            kind = kind.as_str(),
            elapsed_ms = started.elapsed().as_millis() as u64,
            accepted = result.is_ok(),
            "merge-intent background review finished"
        );
        result
    }
}

pub(crate) struct BackgroundRepairReview {
    inner: Arc<dyn RepairReview>,
    runtime: BackgroundReviewRuntimeHandle,
}

impl BackgroundRepairReview {
    pub(crate) fn new(inner: Arc<dyn RepairReview>, runtime: BackgroundReviewRuntimeHandle) -> Self {
        Self { inner, runtime }
    }

    async fn run_or_pending(&self, request: ReviewRequest) -> Result<Decision, TransientFailure> {
        let now = now_epoch_secs();
        let key = request.key();
        let request_digest = request.digest();
        let request_json = serde_json::to_string(&request)
            .map_err(|err| TransientFailure(format!("could not encode the review request: {err}")))?;
        let existing = self
            .runtime
            .inner
            .work_db
            .merge_intent_review_run(&key)
            .map_err(|err| TransientFailure(format!("could not read the background review state: {err:#}")))?;
        if let Some(run) = existing.as_ref()
            && run.request_digest == request_digest
        {
            match run.state.as_str() {
                "complete" => match run
                    .result_json
                    .as_deref()
                    .map(serde_json::from_str::<StoredReviewOutcome>)
                {
                    Some(Ok(StoredReviewOutcome::Decision(Decision::ReviewPending))) | None => {
                        let _ = self
                            .runtime
                            .inner
                            .work_db
                            .delete_merge_intent_review_run(&key, &run.run_token);
                    }
                    Some(Ok(StoredReviewOutcome::Decision(decision))) => return Ok(decision),
                    Some(Ok(StoredReviewOutcome::Transient(detail))) => {
                        let _ = self
                            .runtime
                            .inner
                            .work_db
                            .delete_merge_intent_review_run(&key, &run.run_token);
                        return Err(TransientFailure(detail));
                    }
                    Some(Err(err)) => {
                        let _ = self
                            .runtime
                            .inner
                            .work_db
                            .delete_merge_intent_review_run(&key, &run.run_token);
                        return Err(TransientFailure(format!(
                            "could not decode the recorded review result: {err}"
                        )));
                    }
                },
                _ if self.runtime.run_is_live(run, now) => {
                    return Ok(Decision::ReviewPending);
                }
                _ => {}
            }
        }
        let run = MergeIntentReviewRun {
            key: key.clone(),
            request_digest,
            request_json,
            state: "queued".to_owned(),
            result_json: None,
            owner_pid: i64::from(std::process::id()),
            run_token: self.runtime.next_run_token(),
            queued_at: now,
            started_at: None,
            completed_at: None,
        };
        let queued_stale_before = now.saturating_sub(QUEUED_STALE_AFTER.as_secs() as i64);
        let started_stale_before = now.saturating_sub(RUNNING_STALE_AFTER.as_secs() as i64);
        let should_run = self
            .runtime
            .inner
            .work_db
            .start_merge_intent_review_run(&run, queued_stale_before, started_stale_before)
            .map_err(|err| TransientFailure(format!("could not start the background review: {err:#}")))?;
        if should_run {
            self.runtime.enqueue(self.inner.clone(), request, key, run.run_token);
        }
        Ok(Decision::ReviewPending)
    }
}

#[async_trait]
impl RepairReview for BackgroundRepairReview {
    fn main_snapshot_recovery_enabled(&self) -> bool {
        self.inner.main_snapshot_recovery_enabled()
    }

    fn workspace_snapshots_enabled(&self) -> bool {
        self.inner.workspace_snapshots_enabled()
    }

    fn review_pending(&self, pr_url: &str, approved: &str, repaired: &str, kind: AssessmentKind) -> bool {
        let key = MergeIntentReviewRunKey {
            pr_url: pr_url.to_owned(),
            approved_head: approved.to_owned(),
            repaired_head: repaired.to_owned(),
            kind: kind.as_str().to_owned(),
        };
        self.runtime
            .inner
            .work_db
            .merge_intent_review_run(&key)
            .ok()
            .flatten()
            .is_some_and(|run| self.runtime.run_is_live(&run, now_epoch_secs()))
    }

    async fn classify_head_change(
        &self,
        pr: &str,
        approved: &str,
        current: &str,
    ) -> Result<boss_protocol::MergeHeadBounceReason, TransientFailure> {
        self.inner.classify_head_change(pr, approved, current).await
    }

    async fn ending_comparison(
        &self,
        pr_url: &str,
        approved: &str,
        repaired: &str,
    ) -> Result<Option<boss_protocol::MergeRepairComparison>, TransientFailure> {
        self.inner.ending_comparison(pr_url, approved, repaired).await
    }

    async fn assess(&self, pr_url: &str, approved: &str, repaired: &str) -> Result<Decision, TransientFailure> {
        self.run_or_pending(ReviewRequest::Repair {
            pr_url: pr_url.to_owned(),
            approved_head: approved.to_owned(),
            repaired_head: repaired.to_owned(),
            context: RepairReviewContext::default(),
        })
        .await
    }

    async fn assess_for_ready(
        &self,
        pr_url: &str,
        approved: &str,
        repaired: &str,
        context: &RepairReviewContext,
    ) -> Result<Decision, TransientFailure> {
        self.run_or_pending(ReviewRequest::Ready {
            pr_url: pr_url.to_owned(),
            approved_head: approved.to_owned(),
            repaired_head: repaired.to_owned(),
            context: context.clone(),
        })
        .await
    }

    async fn assess_for_merge_intent(
        &self,
        pr_url: &str,
        approved: &str,
        repaired: &str,
        context: &RepairReviewContext,
    ) -> Result<Decision, TransientFailure> {
        self.run_or_pending(ReviewRequest::Repair {
            pr_url: pr_url.to_owned(),
            approved_head: approved.to_owned(),
            repaired_head: repaired.to_owned(),
            context: context.clone(),
        })
        .await
    }

    async fn assess_review_fix(
        &self,
        pr_url: &str,
        approved: &str,
        repaired: &str,
        context: &ReviewFixContext,
    ) -> Result<Decision, TransientFailure> {
        self.run_or_pending(ReviewRequest::ReviewFix {
            pr_url: pr_url.to_owned(),
            approved_head: approved.to_owned(),
            repaired_head: repaired.to_owned(),
            context: context.clone(),
        })
        .await
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ReviewRequest {
    Repair {
        pr_url: String,
        approved_head: String,
        repaired_head: String,
        context: RepairReviewContext,
    },
    Ready {
        pr_url: String,
        approved_head: String,
        repaired_head: String,
        context: RepairReviewContext,
    },
    ReviewFix {
        pr_url: String,
        approved_head: String,
        repaired_head: String,
        context: ReviewFixContext,
    },
}

impl ReviewRequest {
    fn kind(&self) -> AssessmentKind {
        match self {
            ReviewRequest::Repair { .. } => AssessmentKind::Repair,
            ReviewRequest::Ready { .. } => AssessmentKind::Ready,
            ReviewRequest::ReviewFix { .. } => AssessmentKind::ReviewFix,
        }
    }

    fn pr_url(&self) -> &str {
        match self {
            ReviewRequest::Repair { pr_url, .. }
            | ReviewRequest::Ready { pr_url, .. }
            | ReviewRequest::ReviewFix { pr_url, .. } => pr_url,
        }
    }

    fn key(&self) -> MergeIntentReviewRunKey {
        match self {
            ReviewRequest::Repair {
                pr_url,
                approved_head,
                repaired_head,
                ..
            }
            | ReviewRequest::Ready {
                pr_url,
                approved_head,
                repaired_head,
                ..
            }
            | ReviewRequest::ReviewFix {
                pr_url,
                approved_head,
                repaired_head,
                ..
            } => MergeIntentReviewRunKey {
                pr_url: pr_url.clone(),
                approved_head: approved_head.clone(),
                repaired_head: repaired_head.clone(),
                kind: self.kind().as_str().to_owned(),
            },
        }
    }

    fn digest(&self) -> String {
        let json = serde_json::to_vec(self).unwrap_or_default();
        format!("{:x}", Sha256::digest(json))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "value", rename_all = "snake_case")]
enum StoredReviewOutcome {
    Decision(Decision),
    Transient(String),
}

impl From<Result<Decision, TransientFailure>> for StoredReviewOutcome {
    fn from(result: Result<Decision, TransientFailure>) -> Self {
        match result {
            Ok(decision) => StoredReviewOutcome::Decision(decision),
            Err(err) => StoredReviewOutcome::Transient(err.0),
        }
    }
}
#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use boss_execution_contracts::NoopExecutionPublisher;

    use super::*;

    struct CountingReview {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl RepairReview for CountingReview {
        async fn assess(&self, _pr_url: &str, _approved: &str, _repaired: &str) -> Result<Decision, TransientFailure> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(500)).await;
            Ok(Decision::Equivalent("the repair is equivalent".into()))
        }
    }

    fn db() -> Arc<WorkDb> {
        Arc::new(WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap())
    }

    #[tokio::test]
    async fn a_review_started_off_the_loop_is_applied_from_its_recorded_result() {
        let calls = Arc::new(AtomicUsize::new(0));
        let review = BackgroundRepairReview::new(
            Arc::new(CountingReview { calls: calls.clone() }),
            BackgroundReviewRuntimeHandle::new(db(), Arc::new(NoopExecutionPublisher)),
        );
        let context = RepairReviewContext::default();

        let first = tokio::time::timeout(
            Duration::from_millis(200),
            review.assess_for_merge_intent("https://github.com/acme/widget/pull/1", "a", "b", &context),
        )
        .await
        .expect("starting a background review must not wait for the model");
        assert!(matches!(first, Ok(Decision::ReviewPending)), "got {first:?}");
        assert!(
            review.review_pending(
                "https://github.com/acme/widget/pull/1",
                "a",
                "b",
                AssessmentKind::Repair
            ),
            "the in-flight run is visible to the next reconcile"
        );
        let duplicate = review
            .assess_for_merge_intent("https://github.com/acme/widget/pull/1", "a", "b", &context)
            .await
            .unwrap();
        assert!(matches!(duplicate, Decision::ReviewPending), "got {duplicate:?}");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            if !review.review_pending(
                "https://github.com/acme/widget/pull/1",
                "a",
                "b",
                AssessmentKind::Repair,
            ) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "background review did not finish"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let second = review
            .assess_for_merge_intent("https://github.com/acme/widget/pull/1", "a", "b", &context)
            .await
            .unwrap();
        assert_eq!(second, Decision::Equivalent("the repair is equivalent".into()));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "the recorded result is reused");
    }
}
