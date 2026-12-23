//! Cancellation-safe creation of the CI-fix revision.

use crate::work::{CreateRevisionInput, PrStateChecker, WorkDb};
use anyhow::Result;
use boss_work_db::WorkDbTestCreators;

/// Creates the CI-fix revision for an inserted attempt row exactly once: from
/// [`Self::create`] on the normal path, or from `Drop` when the spawning
/// future is cancelled while gathering evidence.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(super) struct CreateRevisionOnDrop<'a> {
    pub(super) work_db: &'a WorkDb,
    pub(super) pr_checker: &'a dyn PrStateChecker,
    pub(super) create_on_drop: bool,
    pub(super) attempt_id: String,
    pub(super) trigger: boss_protocol::CreationTrigger,
    pub(super) input: Option<CreateRevisionInput>,
}

impl CreateRevisionOnDrop<'_> {
    /// Create the revision and stamp the reverse link on the attempt row: the
    /// idempotency latch (repeat probes at the same head find it set) and the
    /// marker that tells the dormant rescue path to leave the row alone. A
    /// refused create abandons the attempt so it never strands as `pending`.
    pub(super) fn create(&mut self) -> Result<boss_protocol::Task> {
        let input = self
            .input
            .take()
            .ok_or_else(|| anyhow::anyhow!("CI-fix revision already created"))?;
        let revision = match self
            .work_db
            .create_revision_for_trigger(input, self.pr_checker, self.trigger.clone())
        {
            Ok(rev) => rev,
            Err(err) => {
                if let Err(abandon_err) = self
                    .work_db
                    .mark_ci_remediation_abandoned(&self.attempt_id, "revision_create_failed")
                {
                    tracing::warn!(
                        attempt_id = %self.attempt_id,
                        ?abandon_err,
                        "ci_watch: failed to abandon attempt after create_revision failure",
                    );
                }
                return Err(err);
            }
        };
        match self
            .work_db
            .set_ci_remediation_revision_task_id(&self.attempt_id, &revision.id)
        {
            Ok(Some(_)) => {}
            Ok(None) => tracing::warn!(
                attempt_id = %self.attempt_id,
                revision_task_id = %revision.id,
                "ci_watch: attempt row vanished before revision_task_id could be stamped",
            ),
            Err(err) => tracing::warn!(
                attempt_id = %self.attempt_id,
                revision_task_id = %revision.id,
                ?err,
                "ci_watch: failed to stamp revision_task_id; revision will still run",
            ),
        }
        Ok(revision)
    }
}

impl Drop for CreateRevisionOnDrop<'_> {
    fn drop(&mut self) {
        if self.create_on_drop && self.input.is_some() && self.create().is_ok() {
            tracing::warn!(
                attempt_id = %self.attempt_id,
                "ci_watch: spawn interrupted before evidence was gathered; created CI-fix revision on drop",
            );
        }
    }
}
