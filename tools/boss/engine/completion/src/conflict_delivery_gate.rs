//! Conflict revisions may finish only after GitHub verifies mergeability;
//! ordinary revisions finish once published on the PR when
//! `ordinary_revision_skip_mergeability_gate` is enabled. Publication is
//! still proven independently of mergeability.
use super::*;
use crate::recovery::RecoverySource;
use crate::revision_head_attribution::run_publication_under_live_head;

/// Mode flags for [`WorkerCompletionHandler::conflict_delivery_decision_with_mode`].
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(super) struct ConflictDeliveryMode<'a> {
    pub(super) is_no_op: bool,
    pub(super) contribution: Option<&'a RevisionContributionReason>,
    pub(super) source: RecoverySource,
    pub(super) eligible: Option<&'a (dyn Fn() -> bool + Send + Sync)>,
    pub(super) at_stop: bool,
    /// Recheck recovery authority after GitHub IO. True only for the
    /// Stop/recovery funnel; declared delivery keeps writing without it.
    pub(super) recheck_authority: bool,
}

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
    /// GitHub's answer does not yet describe the head the worker pushed (the
    /// read still shows an older head), so no verdict was reached and the
    /// execution was left live for the next Stop / `pr_recheck` to re-run the
    /// gate.
    Unsettled(StopOutcome),
}

/// Wraps a [`MergeProbe`] so a read whose head is not `expected_head` is
/// reported as `UNKNOWN` mergeability. GitHub can serve the previous head's
/// `CONFLICTING` for a moment after a push; the existing `UNKNOWN` retry loop
/// then waits it out instead of failing a resolution that did work.
struct HeadPinnedProbe<'a> {
    inner: &'a dyn MergeProbe,
    expected_head: Option<&'a str>,
}

#[async_trait::async_trait]
impl MergeProbe for HeadPinnedProbe<'_> {
    async fn probe(&self, pr_url: &str) -> anyhow::Result<PrLifecycleProbe> {
        let mut probe = self.inner.probe(pr_url).await?;
        if let PrLifecycleState::Open(open) = &mut probe.state
            && (self.expected_head.is_none() || probe.head_ref_oid.as_deref() != self.expected_head)
        {
            open.mergeability = OpenPrMergeability::Unknown;
        }
        Ok(probe)
    }
}

impl WorkerCompletionHandler {
    pub(super) async fn conflict_delivery_decision(
        &self,
        execution: &crate::work::WorkExecution,
        pr_url: Option<&str>,
    ) -> ConflictDeliveryDecision {
        on_heap(|| {
            self.conflict_delivery_decision_with_mode(
                execution,
                pr_url,
                ConflictDeliveryMode {
                    is_no_op: false,
                    contribution: None,
                    source: RecoverySource::BoundPr,
                    eligible: None,
                    at_stop: false,
                    recheck_authority: false,
                },
            )
        })
        .await
    }

    pub(super) async fn conflict_delivery_decision_for_no_op(
        &self,
        execution: &crate::work::WorkExecution,
        pr_url: Option<&str>,
    ) -> ConflictDeliveryDecision {
        on_heap(|| {
            self.conflict_delivery_decision_with_mode(
                execution,
                pr_url,
                ConflictDeliveryMode {
                    is_no_op: true,
                    contribution: None,
                    source: RecoverySource::BoundPr,
                    eligible: None,
                    at_stop: false,
                    recheck_authority: false,
                },
            )
        })
        .await
    }

    /// Reuse accepted publication evidence on the Stop/recovery path.
    pub(super) async fn conflict_delivery_decision_after_contribution(
        &self,
        execution: &crate::work::WorkExecution,
        pr_url: Option<&str>,
        mode: ConflictDeliveryMode<'_>,
    ) -> ConflictDeliveryDecision {
        on_heap(|| self.conflict_delivery_decision_with_mode(execution, pr_url, mode)).await
    }

    async fn conflict_delivery_decision_with_mode(
        &self,
        execution: &crate::work::WorkExecution,
        pr_url: Option<&str>,
        mode: ConflictDeliveryMode<'_>,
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
            return ConflictDeliveryDecision::Failed(self.delivery_unverified(execution, detail));
        };
        let conflict_revision = self.is_merge_conflict_revision(execution);
        if !conflict_revision
            && self
                .feature_flags
                .is_enabled(boss_feature_flags::ORDINARY_REVISION_SKIP_MERGEABILITY_GATE_FLAG)
        {
            return on_heap(|| self.ordinary_revision_delivery_decision(execution, pr_url, &mode)).await;
        }
        let is_no_op = mode.is_no_op;
        // A conflict revision's verdict must describe the head the worker
        // published: pin the probe to the attempt's remote branch head, read
        // via git rather than the eventually consistent GitHub PR record.
        let attempt = if conflict_revision {
            let root = self.work_db.review_cycle_root_id(&execution.work_item_id);
            self.work_db
                .list_conflict_resolutions(None, &[], Some(&root), None)
                .ok()
                .and_then(|rows| {
                    rows.into_iter()
                        .find(|row| row.revision_task_id.as_deref() == Some(execution.work_item_id.as_str()))
                })
        } else {
            None
        };
        let probe = HeadRecordingProbe {
            inner: self.merge_probe.as_ref(),
            head: std::sync::Mutex::new(None),
            base: std::sync::Mutex::new(None),
            queued_for_merge: Default::default(),
        };
        let result = tokio::time::timeout(super::run_done_declaration::DECLARED_DELIVERY_NETWORK_BUDGET, async {
            if !conflict_revision {
                return conflict_stop_gate::verify_conflict_cleared(&probe, pr_url, self.conflict_unknown_backoff)
                    .await;
            }
            let expected_head = match attempt {
                Some(attempt) => self
                    .branch_verifier
                    .fetch_remote_head(&execution.repo_remote_url, &attempt.head_branch)
                    .await
                    .ok()
                    .filter(|head| !head.is_empty()),
                None => None,
            };
            let pinned = HeadPinnedProbe {
                inner: &probe,
                expected_head: expected_head.as_deref(),
            };
            conflict_stop_gate::verify_conflict_cleared(&pinned, pr_url, self.conflict_unknown_backoff).await
        })
        .await;
        let observed_head = probe.head.into_inner().unwrap_or_else(|poisoned| poisoned.into_inner());
        let queued_for_merge = probe.queued_for_merge.into_inner();
        let delivered_head = match self
            .recheck_and_record_delivered_head(
                execution,
                pr_url,
                observed_head.clone(),
                &mode,
                !mode.recheck_authority
                    && !matches!(
                        result,
                        Ok(ConflictClearance::Merged | ConflictClearance::ClosedUnmerged)
                    ),
            )
            .await
        {
            Ok(head) => head,
            Err(decision) => return decision,
        };
        let retry_key = format!("conflict-delivery:{}", execution.id);
        let reason = match &result {
            Ok(ConflictClearance::Cleared) => {
                if !mode.is_no_op
                    && !mode.recheck_authority
                    && self
                        .feature_flags
                        .is_enabled(&crate::flags::ATTRIBUTE_REPAIR_HEAD_TO_KNOWN_PUBLICATION)
                    && let Some(detail) = self.ordinary_revision_unpublished_detail(
                        execution,
                        pr_url,
                        delivered_head.as_deref(),
                        queued_for_merge,
                    )
                {
                    if !on_heap(|| {
                        self.finalize_worker_failure(execution, &detail, WorkerFailureBasis::DeliveredWithoutPr)
                    })
                    .await
                    {
                        return ConflictDeliveryDecision::Failed(StopOutcome::DbError);
                    }
                    return ConflictDeliveryDecision::Failed(self.delivery_unverified(execution, detail));
                }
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
                    self.nudge_breaker.forget(&retry_key);
                    return ConflictDeliveryDecision::Proceed {
                        verified_head: delivered_head,
                    };
                }
            }
            Ok(ConflictClearance::Merged) => {
                self.nudge_breaker.forget(&retry_key);
                return ConflictDeliveryDecision::Merged;
            }
            Ok(ConflictClearance::ClosedUnmerged) => {
                self.nudge_breaker.forget(&retry_key);
                return ConflictDeliveryDecision::ClosedUnmerged;
            }
            Ok(ConflictClearance::StillConflicting {
                raw_mergeable,
                raw_merge_state_status,
            }) => format!("GitHub still reports {raw_mergeable} / {raw_merge_state_status}"),
            Ok(ConflictClearance::Indeterminate) => "GitHub mergeability remained UNKNOWN after retries".into(),
            Ok(ConflictClearance::Unavailable) => "GitHub mergeability could not be verified (probe failed)".into(),
            Err(_) => "GitHub mergeability verification timed out".into(),
        };
        if conflict_revision
            && matches!(
                result,
                Ok(ConflictClearance::Indeterminate | ConflictClearance::Unavailable) | Err(_)
            )
        {
            let retry = !matches!(
                self.nudge_breaker.record(&retry_key, "unsettled", 3, (self.now_fn)(),),
                crate::nudge_breaker::NudgeDecision::Trip { .. }
            );
            if retry {
                tracing::info!(execution_id = %execution.id, %reason,
                    "conflict verification unsettled; retaining execution for bounded recheck");
                return ConflictDeliveryDecision::Unsettled(StopOutcome::DetectorFailed);
            }
        }
        let files = self
            .work_db
            .revision_conflicting_files(&execution.work_item_id)
            .unwrap_or_default();
        let files = if files.is_empty() {
            "Conflicting files were not captured; check the pull request on GitHub for details.".to_owned()
        } else {
            format!("Known conflicting files: {}.", files.join(", "))
        };
        let detail = format!(
            "A mergeable revision was not delivered to {pr_url}: {reason}. A changed local or remote head alone does not prove the conflict is resolved. {files}"
        );
        if !self
            .finalize_worker_failure(execution, &detail, WorkerFailureBasis::DeliveredWithoutPr)
            .await
        {
            return ConflictDeliveryDecision::Failed(StopOutcome::DbError);
        }
        self.nudge_breaker.forget(&retry_key);
        ConflictDeliveryDecision::Failed(self.delivery_unverified(execution, detail))
    }

    /// Resolve the delivered PR head after GitHub IO, recheck recovery
    /// authority when requested, and persist `pr_head_after` for non-no-op
    /// deliveries.
    ///
    /// When a declared delivery's live head is not this run's but the run did
    /// push, the pushed commit is returned (and stamped when it is a full SHA)
    /// so an outside push on top does not erase the run's publication.
    ///
    /// Preserve publication evidence even if mergeability is unavailable or
    /// still conflicting. A gate failure must name that gate, not erase the
    /// push and turn the next run into another scope decision.
    async fn recheck_and_record_delivered_head(
        &self,
        execution: &crate::work::WorkExecution,
        pr_url: &str,
        observed_head: Option<String>,
        mode: &ConflictDeliveryMode<'_>,
        attribute_declared_publication: bool,
    ) -> Result<Option<String>, ConflictDeliveryDecision> {
        let delivered_head = if mode.is_no_op {
            observed_head
        } else {
            self.delivered_revision_head(execution, pr_url, observed_head).await
        };
        let mut own_publication = None;
        // A declared revision delivery reaches this funnel without
        // any earlier Stop attribution. Establish publication evidence before
        // the head is stamped or recorded: an unmatched moved head is absorbed
        // into the nudge baseline, so the unpublished-delivery refusal below
        // sees it unchanged and refuses. An unreadable head is retryable.
        if !mode.is_no_op
            && attribute_declared_publication
            && self
                .feature_flags
                .is_enabled(&crate::flags::ATTRIBUTE_REPAIR_HEAD_TO_KNOWN_PUBLICATION)
            && let Some(head) = delivered_head.as_deref()
        {
            let push_heads = self.staged_revision_pushes.heads(&execution.id);
            let retained_head = match self.retained_revision_contributed_head(&execution.id) {
                Ok(head) => head,
                Err(err) => {
                    tracing::warn!(
                        execution_id = %execution.id,
                        ?err,
                        "declared delivery: could not read durable push evidence",
                    );
                    return Err(ConflictDeliveryDecision::Unsettled(StopOutcome::DetectorFailed));
                }
            };
            match self
                .attribute_revision_head_to_known_publication(
                    &execution.id,
                    execution,
                    head,
                    &push_heads,
                    retained_head.as_deref(),
                )
                .await
            {
                crate::revision_head_attribution::RevisionHeadAttribution::OwnPush => {
                    if let Err(err) = self.work_db.set_revision_stop_contributed_head(&execution.id, head) {
                        tracing::warn!(
                            execution_id = %execution.id,
                            ?err,
                            "declared delivery: failed to stamp revision_stop_contributed_head",
                        );
                        return Err(ConflictDeliveryDecision::Unsettled(StopOutcome::DbError));
                    }
                }
                crate::revision_head_attribution::RevisionHeadAttribution::Absorbed
                | crate::revision_head_attribution::RevisionHeadAttribution::Unchanged => {
                    tracing::info!(
                        execution_id = %execution.id,
                        head,
                        "declared delivery: live head is not this run's publication; absorbed",
                    );
                    let Some(own) = run_publication_under_live_head(execution, &push_heads, retained_head.as_deref())
                    else {
                        return Ok(Some(head.to_owned()));
                    };
                    // An abbreviated ref names no exact commit to stamp.
                    if matches!(own.len(), 40 | 64)
                        && let Err(err) = self.work_db.set_revision_stop_contributed_head(&execution.id, &own)
                    {
                        tracing::warn!(
                            execution_id = %execution.id,
                            ?err,
                            "declared delivery: failed to stamp revision_stop_contributed_head",
                        );
                        return Err(ConflictDeliveryDecision::Unsettled(StopOutcome::DbError));
                    }
                    // Fall through: the authority recheck and head record below
                    // apply to this run's commit, never the outside head.
                    own_publication = Some(own);
                }
                crate::revision_head_attribution::RevisionHeadAttribution::Unread => {
                    return Err(ConflictDeliveryDecision::Unsettled(StopOutcome::DetectorFailed));
                }
                crate::revision_head_attribution::RevisionHeadAttribution::LegacyProceed => {}
            }
        }
        let delivered_head = own_publication.or(delivered_head);
        // Recheck only on the recovery/Stop funnel (`conflict_delivery_decision_after_contribution`).
        // Declared delivery uses the unguarded entry points and must keep
        // writing after GitHub IO even when the worker is still live or the
        // run_done stamp is not yet visible to `completion_authority`.
        if mode.recheck_authority
            && let Err(outcome) = self
                .enforce_completion_authority(execution, pr_url, mode.source, mode.eligible, mode.at_stop, false)
                .await
        {
            return Err(ConflictDeliveryDecision::Unsettled(outcome));
        }
        if !mode.is_no_op
            && let Some(head) = delivered_head.as_deref()
            && let Err(err) = self.work_db.record_execution_pr_head_after(&execution.id, head)
        {
            tracing::error!(execution_id = %execution.id, ?err, "could not record revision delivery head");
            return Err(ConflictDeliveryDecision::Failed(StopOutcome::DbError));
        }
        Ok(delivered_head)
    }

    /// For an ordinary revision (not a merge-conflict resolution), mergeability
    /// does not block completion: the merge flow rebases a conflicting PR when
    /// it is merged. Perform one bounded probe so `Merged` / `ClosedUnmerged`
    /// and the observed PR head are still captured, without retrying `UNKNOWN`
    /// or failing on `CONFLICTING`, probe errors, or timeouts.
    ///
    /// Publication is still required for a non-no-op delivery: a moved PR head,
    /// metadata-fix confirmation, merge-queue acceptance, a Stop-attributed
    /// contributed head, or an explicit `no-changes-needed`. A missing baseline
    /// or unreadable head stays Indeterminate (allowed), matching the
    /// contribution gate. Stop completions reuse the contribution reason already
    /// accepted by that gate; declared deliveries must establish it here.
    async fn ordinary_revision_delivery_decision(
        &self,
        execution: &crate::work::WorkExecution,
        pr_url: &str,
        mode: &ConflictDeliveryMode<'_>,
    ) -> ConflictDeliveryDecision {
        let probe = HeadRecordingProbe {
            inner: self.merge_probe.as_ref(),
            head: std::sync::Mutex::new(None),
            base: std::sync::Mutex::new(None),
            queued_for_merge: Default::default(),
        };
        let probe_result = tokio::time::timeout(
            super::run_done_declaration::DECLARED_DELIVERY_NETWORK_BUDGET,
            probe.probe(pr_url),
        )
        .await;
        let observed_head = probe.head.into_inner().unwrap_or_else(|poisoned| poisoned.into_inner());
        let queued_for_merge = probe.queued_for_merge;
        let delivered_head = match self
            .recheck_and_record_delivered_head(execution, pr_url, observed_head, mode, !mode.recheck_authority)
            .await
        {
            Ok(head) => head,
            Err(decision) => return decision,
        };
        let queued_for_merge = queued_for_merge.into_inner();
        match probe_result {
            Ok(Ok(PrLifecycleProbe {
                state: PrLifecycleState::Merged,
                ..
            })) => ConflictDeliveryDecision::Merged,
            Ok(Ok(PrLifecycleProbe {
                state: PrLifecycleState::ClosedUnmerged,
                ..
            })) => ConflictDeliveryDecision::ClosedUnmerged,
            _ => {
                if !mode.is_no_op
                    && mode.contribution.is_none()
                    && let Some(detail) = self.ordinary_revision_unpublished_detail(
                        execution,
                        pr_url,
                        delivered_head.as_deref(),
                        queued_for_merge,
                    )
                {
                    if !self
                        .finalize_worker_failure(execution, &detail, WorkerFailureBasis::DeliveredWithoutPr)
                        .await
                    {
                        return ConflictDeliveryDecision::Failed(StopOutcome::DbError);
                    }
                    return ConflictDeliveryDecision::Failed(self.delivery_unverified(execution, detail));
                }
                ConflictDeliveryDecision::Proceed {
                    verified_head: delivered_head,
                }
            }
        }
    }

    /// `Some(detail)` when a non-no-op ordinary revision has a readable head
    /// equal to its Stop/nudge baseline (or the baseline read failed) and no
    /// metadata, queue, or Stop-contribution evidence. `None` means
    /// publication is proven or cannot be disproven.
    pub(super) fn ordinary_revision_unpublished_detail(
        &self,
        execution: &crate::work::WorkExecution,
        pr_url: &str,
        delivered_head: Option<&str>,
        queued_for_merge: bool,
    ) -> Option<String> {
        if !self.is_merge_conflict_revision(execution) {
            if queued_for_merge {
                return None;
            }
            match self.work_db.execution_metadata_fix_confirmed(&execution.id) {
                Ok(true) => return None,
                Ok(false) => {}
                Err(err) => {
                    tracing::warn!(
                        execution_id = %execution.id,
                        ?err,
                        "ordinary revision publication: metadata_fix_confirmed read failed; \
                         continuing other evidence checks",
                    );
                }
            }
            if self.worker_signalled_no_op(&execution.id) {
                return None;
            }
        }
        let baseline = match self.work_db.execution_pr_nudge_baseline(&execution.id) {
            Ok(baseline) => baseline
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            Err(err) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    ?err,
                    "ordinary revision publication: nudge baseline read failed; \
                     treating publication as unproven",
                );
                return Some(format!(
                    "Execution `{}` declared delivered to {pr_url}, but its recorded baseline could not be \
                     read from the database ({err}), so publication could not be verified. Retry the delivery \
                     declaration once the database is readable.",
                    execution.id
                ));
            }
        };
        match self.work_db.get_revision_stop_contributed_head(&execution.id) {
            Ok(Some(stamped)) => {
                let stamped = stamped.trim();
                if !stamped.is_empty()
                    && delivered_head == Some(stamped)
                    && baseline.as_deref().is_none_or(|before| before != stamped)
                {
                    return None;
                }
            }
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    ?err,
                    "ordinary revision publication: revision_stop_contributed_head read failed; \
                     continuing other evidence checks",
                );
            }
        }
        let before = baseline?;
        let after = delivered_head.map(str::trim).filter(|s| !s.is_empty())?;
        if after != before {
            return None;
        }
        Some(format!(
            "Execution `{}` declared delivered to {pr_url} without proving publication: the pull request \
             head `{after}` is unchanged from this run's recorded baseline, and there is no metadata change, \
             merge-queue, or no-changes-needed evidence. Push the published commit, or finish with \
             `propose done --outcome no-changes-needed`.",
            execution.id
        ))
    }

    /// A conflict revision's refusal is reachable from every completion path
    /// the gate guards; an ordinary revision's stays the declared-run-done
    /// refusal.
    fn delivery_unverified(&self, execution: &crate::work::WorkExecution, detail: String) -> StopOutcome {
        if self.is_merge_conflict_revision(execution) {
            StopOutcome::ConflictDeliveryUnverified { detail }
        } else {
            StopOutcome::RunDoneDeclaredWithoutDelivery { detail }
        }
    }

    fn queue_eviction_attempt_for_revision(&self, revision_id: &str) -> Option<crate::work::ConflictResolution> {
        let WorkItem::Task(task) = self.work_db.get_work_item(revision_id).ok()? else {
            return None;
        };
        let attempt_id = task.created_via.strip_prefix(CREATED_VIA_MERGE_CONFLICT_PREFIX)?;
        let attempt = self.work_db.get_conflict_resolution(attempt_id).ok().flatten()?;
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

/// Keeps the head and base commits and merge-queue acceptance of the last answer
/// the gate read, so a cleared delivery can name the commit it was verified at,
/// verify head/base movement for queue-evicted conflicts and accept a queued PR
/// without asking GitHub again.
struct HeadRecordingProbe<'a> {
    inner: &'a dyn MergeProbe,
    head: std::sync::Mutex<Option<String>>,
    base: std::sync::Mutex<Option<String>>,
    /// In the merge queue and not `UNMERGEABLE`.
    queued_for_merge: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl MergeProbe for HeadRecordingProbe<'_> {
    async fn probe(&self, pr_url: &str) -> Result<PrLifecycleProbe> {
        let probe = self.inner.probe(pr_url).await?;
        let head = probe.head_ref_oid.clone().filter(|head| !head.trim().is_empty());
        let base = probe.base_ref_oid.clone().filter(|base| !base.trim().is_empty());
        *self.head.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = head;
        *self.base.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = base;
        let queued = probe.in_merge_queue && probe.merge_queue_entry_state.as_deref() != Some("UNMERGEABLE");
        self.queued_for_merge
            .store(queued, std::sync::atomic::Ordering::Relaxed);
        Ok(probe)
    }
}
