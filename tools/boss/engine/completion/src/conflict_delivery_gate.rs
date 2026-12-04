//! All revisions may finish only after GitHub verifies mergeability.
use super::*;

/// What the conflict-delivery gate decided for a declared or Stop completion.
#[derive(Debug)]
pub(super) enum ConflictDeliveryDecision {
    /// Not a revision, or GitHub reports the conflict cleared.
    /// Continue with the caller's existing target.
    ///
    /// `verified_head` is the pull request's head commit as GitHub reported
    /// it in the answer that cleared the delivery: the commit whose
    /// mergeability was verified. `None` for an execution the gate does not
    /// apply to, and when that answer carried no head.
    Proceed { verified_head: Option<String> },
    /// The PR merged while the revision ran.
    Merged,
    /// The PR closed without merging while the revision ran.
    ClosedUnmerged,
    /// Delivery failed and the execution has already been failed.
    Failed(StopOutcome),
}

impl WorkerCompletionHandler {
    pub(super) async fn conflict_delivery_decision(
        &self,
        execution: &crate::work::WorkExecution,
        pr_url: Option<&str>,
    ) -> ConflictDeliveryDecision {
        self.conflict_delivery_decision_with_mode(execution, pr_url, false)
            .await
    }

    pub(super) async fn conflict_delivery_decision_for_no_op(
        &self,
        execution: &crate::work::WorkExecution,
        pr_url: Option<&str>,
    ) -> ConflictDeliveryDecision {
        self.conflict_delivery_decision_with_mode(execution, pr_url, true).await
    }

    async fn conflict_delivery_decision_with_mode(
        &self,
        execution: &crate::work::WorkExecution,
        pr_url: Option<&str>,
        is_no_op: bool,
    ) -> ConflictDeliveryDecision {
        if execution.kind != ExecutionKind::RevisionImplementation {
            return ConflictDeliveryDecision::Proceed { verified_head: None };
        }
        let Some(pr_url) = pr_url.map(str::trim).filter(|url| !url.is_empty()) else {
            let detail =
                "Revision mergeability cannot be verified: this execution has no bound PR URL to check against GitHub."
                    .to_owned();
            if !self
                .finalize_worker_failure(execution, &detail, WorkerFailureBasis::DeliveredWithoutPr)
                .await
            {
                return ConflictDeliveryDecision::Failed(StopOutcome::DbError);
            }
            return ConflictDeliveryDecision::Failed(StopOutcome::RunDoneDeclaredWithoutDelivery { detail });
        };
        let probe = HeadRecordingProbe {
            inner: self.merge_probe.as_ref(),
            head: std::sync::Mutex::new(None),
            base: std::sync::Mutex::new(None),
        };
        let result = tokio::time::timeout(
            super::run_done_declaration::DECLARED_DELIVERY_NETWORK_BUDGET,
            conflict_stop_gate::verify_conflict_cleared(&probe, pr_url, self.conflict_unknown_backoff),
        )
        .await;
        let observed_head = probe.head.into_inner().unwrap_or_else(|poisoned| poisoned.into_inner());
        // Preserve publication evidence even if mergeability is unavailable
        // or still conflicting. A gate failure must name that gate, not erase
        // the push and turn the next run into another scope decision.
        let delivered_head = if is_no_op {
            observed_head.clone()
        } else {
            self.delivered_revision_head(execution, pr_url, observed_head.clone())
                .await
        };
        if !is_no_op
            && let Some(head) = delivered_head.as_deref()
            && let Err(err) = self.work_db.record_execution_pr_head_after(&execution.id, head)
        {
            tracing::error!(execution_id = %execution.id, ?err, "could not record revision delivery head");
            return ConflictDeliveryDecision::Failed(StopOutcome::DbError);
        }
        let reason = match result {
            Ok(ConflictClearance::Cleared) => {
                let verified_head = observed_head;
                let current_base = probe.base.into_inner().unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(attempt) = self.queue_eviction_attempt_for_revision(&execution.work_item_id)
                    && let Some(reconciliation_error) = queue_eviction_reconciliation_error(
                        &attempt,
                        verified_head.as_deref(),
                        current_base.as_deref(),
                        is_no_op,
                    )
                {
                    reconciliation_error
                } else {
                    return ConflictDeliveryDecision::Proceed {
                        verified_head: delivered_head,
                    };
                }
            }
            Ok(ConflictClearance::Merged) => return ConflictDeliveryDecision::Merged,
            Ok(ConflictClearance::ClosedUnmerged) => return ConflictDeliveryDecision::ClosedUnmerged,
            Ok(ConflictClearance::StillConflicting {
                raw_mergeable,
                raw_merge_state_status,
            }) => format!("GitHub still reports {raw_mergeable} / {raw_merge_state_status}"),
            Ok(ConflictClearance::Indeterminate) => "GitHub mergeability remained UNKNOWN after retries".into(),
            Ok(ConflictClearance::Unavailable) => "GitHub mergeability could not be verified (probe failed)".into(),
            Err(_) => "GitHub mergeability verification timed out".into(),
        };
        let files = self
            .work_db
            .revision_conflicting_files(&execution.work_item_id)
            .unwrap_or_default();
        let files = if files.is_empty() {
            "Conflicting files were not captured; inspect the rebased branch with jj resolve --list.".to_owned()
        } else {
            format!("Known conflicting files: {}.", files.join(", "))
        };
        let detail = format!(
            "A mergeable revision was not delivered to {pr_url}: {reason}. A changed local or remote head alone does \
             not prove the conflict is resolved. {files} Rebase onto the PR's base branch via \
             `\"$CUBE_BIN\" workspace local-rebase --pr <bound-pr-number> --json`, resolve every conflicted commit \
             from the base upward (integrating both sides), re-run validation, push with `\"$CUBE_BIN\" pr update`, \
             and verify GitHub reports `MERGEABLE` before declaring done."
        );
        if !self
            .finalize_worker_failure(execution, &detail, WorkerFailureBasis::DeliveredWithoutPr)
            .await
        {
            return ConflictDeliveryDecision::Failed(StopOutcome::DbError);
        }
        ConflictDeliveryDecision::Failed(StopOutcome::RunDoneDeclaredWithoutDelivery { detail })
    }

    fn queue_eviction_attempt_for_revision(&self, revision_id: &str) -> Option<crate::work::ConflictResolution> {
        let WorkItem::Task(task) = self.work_db.get_work_item(revision_id).ok()? else {
            return None;
        };
        let attempt = match task.created_via.strip_prefix(CREATED_VIA_MERGE_CONFLICT_PREFIX) {
            Some(attempt_id) if !attempt_id.is_empty() => {
                self.work_db.get_conflict_resolution(attempt_id).ok().flatten()?
            }
            _ => {
                let parent_id = task
                    .parent_task_id
                    .or_else(|| self.work_db.get_revision_chain_root_task_id(&task.id))?;
                self.work_db
                    .active_conflict_resolution_for_work_item(&parent_id)
                    .ok()
                    .flatten()
                    .filter(|a| a.revision_task_id.as_deref() == Some(revision_id))?
            }
        };
        (attempt.event_source == crate::work::CONFLICT_EVENT_SOURCE_TRUNK_QUEUE_EVICTION).then_some(attempt)
    }
}

/// For a merge-queue-evicted conflict attempt, GitHub already reported
/// `MERGEABLE` at trigger time, so a `Cleared` probe alone does not prove the
/// worker reconciled with the current base.
///
/// - On a delivery (`is_no_op == false`), the PR head must have moved away
///   from `attempt.head_sha_before` (when recorded).
/// - On an explicit no-op (`is_no_op == true`), an unmoved head is accepted
///   only when the base branch has not advanced past `attempt.base_sha_at_trigger`
///   (the colliding sibling is still queued and not yet merged).
fn queue_eviction_reconciliation_error(
    attempt: &crate::work::ConflictResolution,
    verified_head: Option<&str>,
    current_base: Option<&str>,
    is_no_op: bool,
) -> Option<String> {
    let before = attempt
        .head_sha_before
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())?;
    let head_moved = verified_head
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .is_some_and(|after| after != before);
    if head_moved {
        return None;
    }
    let base_moved = matches!(
        (
            attempt
                .base_sha_at_trigger
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            current_base.map(str::trim).filter(|s| !s.is_empty()),
        ),
        (Some(base_before), Some(base_now)) if base_now != base_before
    );
    if is_no_op {
        if !base_moved {
            return None;
        }
        return Some(format!(
            "the merge queue evicted this PR at head {before}, and the base branch has since advanced, \
             but the PR head did not move; rebase onto the latest base and push before completing"
        ));
    }
    if !base_moved {
        return Some(format!(
            "the merge queue evicted this PR at head {before}, GitHub still reports that same head, and the \
             base branch has not advanced, so the change this PR conflicts with is likely still queued and \
             there is nothing to push; finish with `propose done --outcome no-changes-needed` quoting the \
             rebase result and the `gh pr view` output instead of declaring a delivery"
        ));
    }
    Some(format!(
        "the merge queue evicted this PR at head {before}, and GitHub still reports that same head; \
         for a queue-evicted conflict, GitHub reporting MERGEABLE does not prove the conflict is cleared — \
         rebase onto the latest base and push the moved head"
    ))
}

/// Keeps the head and base commits of the last answer the gate read, so a
/// cleared delivery can name the commit it was verified at and verify head/base
/// movement for queue-evicted conflicts without asking GitHub again.
struct HeadRecordingProbe<'a> {
    inner: &'a dyn MergeProbe,
    head: std::sync::Mutex<Option<String>>,
    base: std::sync::Mutex<Option<String>>,
}

#[async_trait]
impl MergeProbe for HeadRecordingProbe<'_> {
    async fn probe(&self, pr_url: &str) -> Result<PrLifecycleProbe> {
        let probe = self.inner.probe(pr_url).await?;
        let head = probe.head_ref_oid.clone().filter(|head| !head.trim().is_empty());
        let base = probe.base_ref_oid.clone().filter(|base| !base.trim().is_empty());
        *self.head.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = head;
        *self.base.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = base;
        Ok(probe)
    }
}
