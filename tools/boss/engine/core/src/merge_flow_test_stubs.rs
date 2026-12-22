//! Shared merge-flow test stubs used by the event-bus, review-wakeup, and
//! delta-review test modules.

use std::sync::Mutex;

use crate::merge_intent::DeltaReviewDispatcher;
use crate::merge_when_ready::{DirectMergeExecutor, DirectMergeSuccess};
use crate::work::WorkDb;
use boss_work_db::ReviewBatchDispatch;

#[derive(Default)]
pub(crate) struct RecordingQueue {
    pub submitted: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl DirectMergeExecutor for RecordingQueue {
    async fn execute(&self, _: &str) -> anyhow::Result<DirectMergeSuccess> {
        panic!("a resumed merge must pin its head")
    }

    async fn execute_matching_head(&self, _: &str, head: Option<&str>) -> anyhow::Result<DirectMergeSuccess> {
        let head = head.expect("pinned head");
        self.submitted.lock().unwrap().push(head.into());
        Ok(DirectMergeSuccess { head_sha: head.into() })
    }

    async fn disarm(&self, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Stub delta review dispatcher that mirrors [`crate::merge_intent::LiveDeltaReviewDispatcher`]:
/// creates a real pre-merge batch in `WorkDb` with `single_reviewer_light = false`
/// (normal reviewer pair) using `request_delta_review_batch_for_pool`.
pub(crate) struct StubDeltaReviewDispatcher {
    base_sha: String,
    dispatched_heads: Mutex<Vec<String>>,
    pub pool_size: usize,
}

impl StubDeltaReviewDispatcher {
    pub(crate) fn new(base_sha: &str) -> Self {
        Self {
            base_sha: base_sha.to_owned(),
            dispatched_heads: Mutex::new(Vec::new()),
            pool_size: 16,
        }
    }

    pub(crate) fn dispatched(&self) -> Vec<String> {
        self.dispatched_heads.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl DeltaReviewDispatcher for StubDeltaReviewDispatcher {
    async fn dispatch_delta_review(
        &self,
        db: &WorkDb,
        work_item_id: &str,
        pr_url: &str,
        expected_head: &str,
    ) -> anyhow::Result<ReviewBatchDispatch> {
        self.dispatched_heads.lock().unwrap().push(expected_head.to_owned());
        let metadata = serde_json::json!({
            "state": "OPEN",
            "baseRefOid": self.base_sha,
            "headRefOid": expected_head,
            "files": [{"path": "src/lib.rs"}],
            "additions": 10,
            "deletions": 2
        });
        let mut input = boss_engine_completion::review_batch_input_from_metadata(db, work_item_id, pr_url, metadata)?;
        input.single_reviewer_light = false;
        db.request_delta_review_batch_for_pool(input, self.pool_size)
    }
}
