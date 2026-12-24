//! Hold a merge of a draft the engine is still going to publish.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;

use crate::merge_when_ready::{DirectMergeExecutor, DirectMergeSuccess, MergeFailure, WaitingForChecks};
use crate::work::WorkDb;

/// The head a merge found to be a draft, attached to [`MergeFailure::Draft`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftObserved {
    pub head_sha: String,
}

impl std::fmt::Display for DraftObserved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        MergeFailure::Draft.fmt(f)
    }
}

/// Reports a draft that Boss publishes as [`WaitingForChecks`], so every caller
/// keeps the request standing and the merge poller carries it out after
/// publication. Other drafts fail with [`MergeFailure::Draft`].
pub struct DraftHoldingMergeExecutor {
    inner: Arc<dyn DirectMergeExecutor>,
    work_db: Arc<WorkDb>,
}

impl DraftHoldingMergeExecutor {
    pub fn new(inner: Arc<dyn DirectMergeExecutor>, work_db: Arc<WorkDb>) -> Self {
        Self { inner, work_db }
    }

    fn hold(&self, pr_url: &str, result: Result<DirectMergeSuccess>) -> Result<DirectMergeSuccess> {
        let err = match result {
            Ok(success) => return Ok(success),
            Err(err) => err,
        };
        let Some(head_sha) = err.downcast_ref::<DraftObserved>().map(|draft| draft.head_sha.clone()) else {
            return Err(err);
        };
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        match self.work_db.accept_draft_pr_for_merge(pr_url, &head_sha, now) {
            Ok(true) => Err(WaitingForChecks { head_sha }.into()),
            Ok(false) => Err(err),
            Err(db_err) => {
                tracing::warn!(?db_err, pr_url, "could not hold the merge of a draft PR");
                Err(err)
            }
        }
    }
}

#[async_trait]
impl DirectMergeExecutor for DraftHoldingMergeExecutor {
    async fn execute(&self, pr_url: &str) -> Result<DirectMergeSuccess> {
        let result = self.inner.execute(pr_url).await;
        self.hold(pr_url, result)
    }

    async fn execute_matching_head(&self, pr_url: &str, expected_head_sha: Option<&str>) -> Result<DirectMergeSuccess> {
        let result = self.inner.execute_matching_head(pr_url, expected_head_sha).await;
        self.hold(pr_url, result)
    }

    async fn disarm(&self, pr_url: &str) -> Result<()> {
        self.inner.disarm(pr_url).await
    }

    async fn auto_merge_enabled(&self, pr_url: &str) -> Result<bool> {
        self.inner.auto_merge_enabled(pr_url).await
    }
}
