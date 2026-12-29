//! Puts an injected reviewer behind the background runner, as production does.

use std::sync::Arc;
use std::time::Duration;

use boss_engine_merge_intent_review::{AssessmentKind, RepairReview, ReviewRunState};
use boss_engine_merge_intent_review_runner::{BackgroundRepairReview, BackgroundReviewRuntimeHandle, ReviewFinished};

use crate::work::WorkDb;

struct IgnoreFinished;

#[async_trait::async_trait]
impl ReviewFinished for IgnoreFinished {
    async fn review_finished(&self, _pr_url: &str) {}
}

pub(super) fn background(db: &WorkDb, inner: Arc<dyn RepairReview>) -> BackgroundRepairReview {
    BackgroundRepairReview::new(
        inner,
        BackgroundReviewRuntimeHandle::new(Arc::new(db.clone()), Arc::new(IgnoreFinished)),
    )
}

/// Wait until no execution for these heads is queued or running.
pub(super) async fn finished(review: &dyn RepairReview, pr_url: &str, approved: &str, repaired: &str) {
    let kinds = [AssessmentKind::Repair, AssessmentKind::Ready, AssessmentKind::ReviewFix];
    while kinds
        .iter()
        .any(|kind| review.review_state(pr_url, approved, repaired, *kind) == ReviewRunState::Pending)
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
