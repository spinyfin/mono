//! Foreign-PR guard: the last check before a primary execution binds a PR.
//!
//! Branch verification (`stop::verified_staged_pr_url`, the branch-keyed
//! detector, and the `pr_created` proposal path) already guarantees the PR's
//! head is a primary execution branch of this work item.
//! This guard adds the one structural fact GitHub cannot tell us: whether
//! the engine has that PR bound to a *different* work item already. A PR
//! that belongs to another row can never be this execution's deliverable,
//! and binding it is exactly how a follow-up ended up showing another task's
//! merged PR (mono, 2026-10-13: a follow-up bound to mono#3074, another
//! task's merged PR) — the review-guide capture even logged "canonical PR …
//! is already associated with root task …" and the engine carried on.
//!
//! Inherent methods on [`WorkerCompletionHandler`]; see [`super`].

use super::*;

/// `work_attention_items.kind` filed when a primary execution's completion
/// is refused because the PR it resolved to is already bound to another
/// work item.
pub const FOREIGN_PR_REFUSED_ATTENTION_KIND: &str = "foreign_pr_binding_refused";

/// Result of the per-candidate association check shared by the staged-URL
/// path and the `pr_created` proposal path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PrUrlDeliverable {
    /// The URL belongs to this execution: a revision bound-PR match, or a
    /// primary whose head identifies any work-item branch.
    Associated {
        /// PR `headRefName` for a primary execution. `None` for revisions,
        /// which match by bound-URL equality without a GitHub fetch.
        head_ref: Option<String>,
    },
    /// Definitive mismatch: the URL is not this work item's PR.
    Unassociated,
    /// Could not decide (fetch error, or a revision with no resolved bound
    /// PR). The staged path keeps the candidate for retry; the proposal
    /// path falls through to the ladder.
    Undecided,
}

/// A PR this execution verified as its own that the engine nonetheless has
/// bound to a different work item.
pub(super) struct ForeignPrConflict {
    /// The work item currently holding the PR. Because the PR's head is this
    /// execution's branch, that holder is the mis-bound row.
    pub holder_id: String,
    pub detail: String,
}

impl WorkerCompletionHandler {
    /// Whether `pr_url` is a PR this execution is about to bind for the first
    /// time, which is the only case the default-branch policy applies to.
    /// A revision's deliverable is its chain root's PR, and a CI-fix or
    /// conflict-fix execution works on the PR the work item already holds;
    /// neither binds anything new, and retargeting a stacked PR would break
    /// its stack. A lookup failure treats the PR as new, so the policy fails
    /// closed.
    pub(super) fn binds_new_pr(&self, execution: &crate::work::WorkExecution, pr_url: &str) -> bool {
        if execution.kind == ExecutionKind::RevisionImplementation {
            return false;
        }
        match self.work_db.task_pr_url(&execution.work_item_id) {
            Ok(Some(bound)) => bound != pr_url,
            Ok(None) => true,
            Err(err) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    ?err,
                    "PR base guard: bound-PR lookup failed; applying the base policy",
                );
                true
            }
        }
    }

    /// Policy refusal is actionable. An open PR parks for a human
    /// ([`StopOutcome::PrBaseRefused`]); a PR already merged into a
    /// non-default base cannot be retargeted, so the execution fails
    /// visibly instead ([`StopOutcome::MergedUnsupportedBaseRefused`]).
    /// Unavailable GitHub evidence is retryable
    /// ([`StopOutcome::DetectorFailed`]). Only a primary execution binding
    /// a new PR is checked; revisions and already-bound PRs skip the
    /// policy. Closed-unmerged PRs still skip it at the caller.
    pub(super) async fn guard_pr_base(
        &self,
        execution: &crate::work::WorkExecution,
        pr_url: &str,
    ) -> Option<StopOutcome> {
        self.guard_pr_base_with_merged(execution, pr_url, false).await
    }

    /// Same policy as [`Self::guard_pr_base`], for a PR the caller already
    /// knows has merged. A refused base fails the execution instead of
    /// parking it for a retarget that cannot happen.
    pub(super) async fn guard_merged_pr_base(
        &self,
        execution: &crate::work::WorkExecution,
        pr_url: &str,
    ) -> Option<StopOutcome> {
        self.guard_pr_base_with_merged(execution, pr_url, true).await
    }

    async fn guard_pr_base_with_merged(
        &self,
        execution: &crate::work::WorkExecution,
        pr_url: &str,
        merged: bool,
    ) -> Option<StopOutcome> {
        use crate::work::PrBaseVerdict;
        if !self.binds_new_pr(execution, pr_url) {
            self.resolve_pr_base_refusal_attention(&execution.id);
            return None;
        }
        match crate::work::bounded_base_verdict(
            Arc::clone(&self.pr_state_checker),
            pr_url,
            super::run_done_declaration::DECLARED_DELIVERY_NETWORK_BUDGET,
        )
        .await
        {
            Ok(PrBaseVerdict::DefaultBranch) => {
                self.resolve_pr_base_refusal_attention(&execution.id);
                None
            }
            Ok(PrBaseVerdict::NotChecked) => None,
            Ok(PrBaseVerdict::Refused(reason)) if merged => Some(
                self.refuse_merged_unsupported_base(execution, pr_url, &reason, "pr_base_guard")
                    .await,
            ),
            Ok(PrBaseVerdict::Refused(reason)) => {
                self.record_pr_base_refusal(execution, pr_url, &reason).await;
                Some(StopOutcome::PrBaseRefused {
                    pr_url: pr_url.to_owned(),
                    detail: format!("{pr_url}: {reason}. Retarget the PR before completing delivery."),
                })
            }
            result => {
                tracing::warn!(?result, pr_url, "PR base check unavailable; retrying delivery");
                Some(StopOutcome::DetectorFailed)
            }
        }
    }

    /// A new bind of a PR that has already merged into a non-default base
    /// cannot be retargeted. Fail the live execution (releasing the slot),
    /// file a `pr_merged_unsupported_base` attention naming the unsupported
    /// base, and leave the work item unfinished so dependents stay blocked.
    /// A later pass that sees an open or already-resolved row for this PR
    /// URL does not re-probe, re-log, or re-upsert.
    pub(super) async fn refuse_merged_unsupported_base(
        &self,
        execution: &crate::work::WorkExecution,
        pr_url: &str,
        reason: &str,
        source: &str,
    ) -> StopOutcome {
        use boss_engine_storage_values::attention_kinds::PR_MERGED_UNSUPPORTED_BASE;
        let detail = merged_unsupported_base_detail(pr_url, reason);
        if self.already_recorded_merged_unsupported_base(&execution.work_item_id, pr_url) {
            tracing::info!(
                execution_id = %execution.id,
                work_item_id = %execution.work_item_id,
                pr_url,
                source,
                "PR base guard: merged unsupported-base refusal already recorded; skipping re-probe side effects",
            );
            return StopOutcome::MergedUnsupportedBaseRefused {
                pr_url: pr_url.to_owned(),
                detail,
            };
        }
        tracing::error!(
            execution_id = %execution.id,
            work_item_id = %execution.work_item_id,
            pr_url,
            source,
            %reason,
            "PR base guard: refusing a PR merged into a non-default base",
        );
        self.resolve_pr_base_refusal_attention(&execution.id);
        if let Err(err) = self.work_db.resolve_external_tracker_attention(
            &execution.work_item_id,
            boss_engine_storage_values::attention_kinds::PR_BASE_REFUSED,
        ) {
            tracing::warn!(
                execution_id = %execution.id,
                ?err,
                "PR base guard: failed to resolve leftover work-item base-refusal attention",
            );
        }
        if let Err(err) = self.work_db.upsert_work_item_attention(
            &execution.work_item_id,
            PR_MERGED_UNSUPPORTED_BASE,
            "PR merged into an unsupported base",
            &detail,
        ) {
            tracing::warn!(
                execution_id = %execution.id,
                ?err,
                "PR base guard: failed to file merged-unsupported-base attention",
            );
        }
        if execution.status.is_live()
            && !self
                .finalize_worker_failure(execution, &detail, WorkerFailureBasis::MergedUnsupportedBase)
                .await
        {
            return StopOutcome::DbError;
        }
        StopOutcome::MergedUnsupportedBaseRefused {
            pr_url: pr_url.to_owned(),
            detail,
        }
    }

    /// Open or resolved `pr_merged_unsupported_base` for this work item and
    /// PR URL. A human-resolved row must not be re-created on the next pass.
    pub(super) fn already_recorded_merged_unsupported_base(&self, work_item_id: &str, pr_url: &str) -> bool {
        already_recorded_merged_unsupported_base(&self.work_db, work_item_id, pr_url)
    }

    pub(super) async fn record_pr_base_refusal(
        &self,
        execution: &crate::work::WorkExecution,
        pr_url: &str,
        reason: &str,
    ) {
        use boss_engine_storage_values::attention_kinds::PR_BASE_REFUSED;
        let title = "PR must target the default branch";
        let detail = format!("{pr_url}: {reason}. Retarget the PR before completing delivery.");
        let already_open = self
            .work_db
            .list_attention_items(&execution.id)
            .ok()
            .into_iter()
            .flatten()
            .any(|item| {
                item.kind == PR_BASE_REFUSED
                    && item.status == "open"
                    && item.title == title
                    && item.body_markdown == detail
            });
        if !already_open
            && let Err(err) = self
                .upsert_execution_attention(execution, PR_BASE_REFUSED, title, &detail)
                .await
        {
            tracing::warn!(?err, "failed to record PR base refusal");
        }
        self.park_pr_base_refusal(&execution.id, pr_url, &detail);
    }

    pub(super) fn resolve_pr_base_refusal_attention(&self, execution_id: &str) {
        use boss_engine_storage_values::attention_kinds::PR_BASE_REFUSED;
        self.unpark_pr_base_refusal(execution_id);
        if let Err(err) = self
            .work_db
            .resolve_attention_kind_for_execution(execution_id, PR_BASE_REFUSED)
        {
            tracing::warn!(?err, "failed to resolve PR base refusal attention");
        }
    }

    /// Expected branches of every primary implementation execution of
    /// `execution`'s work item, this execution's own first. A PR whose head
    /// identifies any of them ([`head_identifies_any_branch`]) belongs to the
    /// work item: a resumed or bounced-back execution is told to push to its
    /// predecessor's branch (`## RESUME EXISTING PR`), so keying ownership on
    /// this execution's id alone would fail every resume. A lookup failure
    /// degrades to the execution's own branch.
    pub(super) fn work_item_branches(&self, execution: &crate::work::WorkExecution) -> Vec<String> {
        let mut branches = vec![expected_branch_name(
            &execution.id,
            &execution.branch_naming,
            execution.worker_branch_prefix.as_deref(),
        )];
        match self.work_db.primary_execution_branches(&execution.work_item_id) {
            Ok(others) => {
                for b in others {
                    if !branches.contains(&b) {
                        branches.push(b);
                    }
                }
            }
            Err(err) => tracing::warn!(
                execution_id = %execution.id,
                ?err,
                "work-item branch lookup failed; verifying against this execution's branch only",
            ),
        }
        branches
    }

    /// Per-candidate association used by both [`Self::verified_staged_pr_url`]
    /// and the `pr_created` proposal path. A URL belongs to this execution
    /// when a revision's URL equals the resolved chain-root bound PR, or a
    /// primary's PR head identifies any primary-execution branch of the work
    /// item (this execution or a predecessor).
    pub(super) async fn check_pr_url_deliverable(
        &self,
        execution: &crate::work::WorkExecution,
        pr_url: &str,
        log_ctx: &str,
    ) -> PrUrlDeliverable {
        if execution.kind == ExecutionKind::RevisionImplementation {
            return match self.resolve_bound_pr_url(execution) {
                Some(bound_url) if bound_url == pr_url => PrUrlDeliverable::Associated { head_ref: None },
                Some(bound_url) => {
                    tracing::warn!(
                        execution_id = %execution.id,
                        proposed_pr_url = %pr_url,
                        bound_pr_url = %bound_url,
                        "{log_ctx}: PR URL does not match the revision's bound chain-root PR",
                    );
                    PrUrlDeliverable::Unassociated
                }
                None => {
                    tracing::warn!(
                        execution_id = %execution.id,
                        proposed_pr_url = %pr_url,
                        "{log_ctx}: revision has no resolved bound PR; cannot verify the URL",
                    );
                    PrUrlDeliverable::Undecided
                }
            };
        }

        let work_item_branches = self.work_item_branches(execution);
        let Ok(repo_slug) = parse_repo_slug(&execution.repo_remote_url) else {
            tracing::warn!(
                execution_id = %execution.id,
                "{log_ctx}: cannot parse repo slug",
            );
            return PrUrlDeliverable::Unassociated;
        };
        let Some(pr_number) = pr_number_from_url(pr_url) else {
            tracing::warn!(
                execution_id = %execution.id,
                proposed_pr_url = %pr_url,
                "{log_ctx}: cannot parse PR number from URL",
            );
            return PrUrlDeliverable::Unassociated;
        };
        match self.branch_verifier.fetch_pr_head_ref(&repo_slug, pr_number).await {
            Ok(head_ref) if head_identifies_any_branch(&head_ref, &work_item_branches) => {
                PrUrlDeliverable::Associated {
                    head_ref: Some(head_ref),
                }
            }
            Ok(head_ref) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    proposed_pr_url = %pr_url,
                    proposed_pr_branch = %head_ref,
                    "{log_ctx}: PR head branch is not a primary execution branch of this work item",
                );
                PrUrlDeliverable::Unassociated
            }
            Err(err) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    proposed_pr_url = %pr_url,
                    ?err,
                    "{log_ctx}: branch verification failed",
                );
                PrUrlDeliverable::Undecided
            }
        }
    }

    /// `Some(conflict)` when `pr_url` is already bound to a non-revision work
    /// item (in any status, `done` / `archived` included) other than
    /// `execution`'s own. Only meaningful for primary
    /// (non-revision) executions: a revision's deliverable IS its chain
    /// root's PR, which the root legitimately holds.
    ///
    /// A DB failure fails open (returns `None`) with a warning: this is a
    /// belt-and-suspenders check behind the branch verification, and a
    /// storage hiccup must not strand a correctly-verified completion.
    pub(super) fn foreign_pr_binding_conflict(
        &self,
        execution: &crate::work::WorkExecution,
        pr_url: &str,
    ) -> Option<ForeignPrConflict> {
        if execution.kind == ExecutionKind::RevisionImplementation {
            return None;
        }
        match self
            .work_db
            .other_work_item_bound_to_pr(pr_url, &execution.work_item_id)
        {
            Ok(Some(other_id)) => Some(ForeignPrConflict {
                detail: format!(
                    "the PR it resolved to, {pr_url}, is already bound to work item `{other_id}`. A PR that \
                     belongs to another work item is never this execution's deliverable, so nothing was \
                     bound."
                ),
                holder_id: other_id,
            }),
            Ok(None) => None,
            Err(err) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    pr_url,
                    ?err,
                    "foreign-PR guard: lookup failed; proceeding on branch verification alone",
                );
                None
            }
        }
    }

    /// Refuse a completion (Stop, recheck or `run_done`) whose PR belongs to
    /// another work item: fail the execution visibly (the task row records
    /// the diagnostic as its blocked reason), file an attention item on it,
    /// and flag the holder. The PR's head is this execution's branch, so the
    /// holder is the mis-bound row; nothing else would select it for repair
    /// once this execution no longer shares the URL.
    pub(super) async fn refuse_foreign_pr_binding(
        &self,
        execution: &crate::work::WorkExecution,
        pr_url: &str,
        conflict: &ForeignPrConflict,
        source: &str,
    ) -> StopOutcome {
        let detail = format!(
            "Execution `{}` ({source}) could not be completed: {} Check which work item \
             really owns {pr_url}; if this execution opened its own PR, re-bind it with \
             `boss task update --pr-url`.",
            execution.id, conflict.detail
        );
        tracing::error!(
            execution_id = %execution.id,
            work_item_id = %execution.work_item_id,
            pr_url,
            source,
            "foreign-PR guard: refusing to bind a PR that belongs to another work item",
        );
        self.staged_pr_urls.forget(&execution.id);
        if !self
            .finalize_worker_failure(execution, &detail, WorkerFailureBasis::ForeignPrBinding)
            .await
        {
            return StopOutcome::DbError;
        }
        if let Err(err) = self
            .file_execution_attention(
                execution,
                FOREIGN_PR_REFUSED_ATTENTION_KIND,
                "Refused to bind a PR that belongs to another work item",
                detail.clone(),
            )
            .await
        {
            tracing::warn!(
                execution_id = %execution.id,
                ?err,
                "foreign-PR guard: failed to file attention item",
            );
        }
        self.flag_foreign_pr_holder(execution, pr_url, conflict);
        StopOutcome::ForeignPrRefused {
            pr_url: pr_url.to_owned(),
            detail,
        }
    }

    /// File a repair attention item on the work item holding a PR whose head
    /// is another execution's branch, with that evidence.
    fn flag_foreign_pr_holder(
        &self,
        execution: &crate::work::WorkExecution,
        pr_url: &str,
        conflict: &ForeignPrConflict,
    ) {
        let expected_branch = expected_branch_name(
            &execution.id,
            &execution.branch_naming,
            execution.worker_branch_prefix.as_deref(),
        );
        let body = format!(
            "This work item is bound to {pr_url}, but that PR's head branch is `{expected_branch}`, the branch of \
             execution `{}` (work item `{}`). The PR belongs to that work item, so this binding is wrong. Re-bind \
             this row with `boss task update --pr-url` or re-run it.",
            execution.id, execution.work_item_id,
        );
        if let Err(err) = self.work_db.upsert_external_tracker_attention(
            &conflict.holder_id,
            boss_engine_storage_values::attention_kinds::ATTENTION_KIND_PR_BINDING_REPAIR,
            "Bound to a PR this work item did not open",
            &body,
        ) {
            tracing::warn!(
                holder = %conflict.holder_id,
                ?err,
                "foreign-PR guard: failed to flag the mis-bound holder",
            );
        }
    }

    /// A worker observed a merge of a PR on its own branch, but the work item
    /// is bound to a different PR. The DB write left the binding and status
    /// unchanged; callers must not treat this as a merge of the bound PR.
    pub(super) async fn note_stale_merge_binding_mismatch(
        &self,
        execution: &crate::work::WorkExecution,
        bound_pr_url: Option<&str>,
        observed_pr_url: &str,
        source: &str,
    ) {
        tracing::warn!(
            execution_id = %execution.id,
            work_item_id = %execution.work_item_id,
            bound_pr_url = bound_pr_url.unwrap_or(""),
            observed_pr_url,
            source,
            "pr completion: worker observed a merged PR that is not the work item's bound PR; \
             leaving the binding and status unchanged",
        );
        let bound = bound_pr_url.unwrap_or("(unbound)");
        let body = format!(
            "Execution `{}` observed that {observed_pr_url} has merged, but this work item is bound to {bound}. \
             The engine left the binding and status unchanged so a merged PR on the execution's own branch is not \
             silently dropped. Re-bind this row with `boss task update --pr-url` if {observed_pr_url} is the \
             deliverable, or inspect why the worker observed a different PR.",
            execution.id,
        );
        if let Err(err) = self.work_db.upsert_external_tracker_attention(
            &execution.work_item_id,
            boss_engine_storage_values::attention_kinds::ATTENTION_KIND_PR_BINDING_REPAIR,
            "Merged PR is not the work item's bound PR",
            &body,
        ) {
            tracing::warn!(
                execution_id = %execution.id,
                ?err,
                "pr completion: failed to file binding-mismatch attention item",
            );
        }
    }
}

pub(crate) fn merged_unsupported_base_detail(pr_url: &str, reason: &str) -> String {
    format!(
        "{pr_url}: {reason}. The PR has merged into a branch other than the repository default, \
         so it cannot be retargeted and is not a deliverable. The work item is unfinished and \
         dependents stay blocked."
    )
}

pub(crate) fn already_recorded_merged_unsupported_base(
    work_db: &crate::work::WorkDb,
    work_item_id: &str,
    pr_url: &str,
) -> bool {
    use boss_engine_storage_values::attention_kinds::PR_MERGED_UNSUPPORTED_BASE;
    work_db
        .list_attention_items_for_work_item(work_item_id)
        .ok()
        .into_iter()
        .flatten()
        .any(|item| item.kind == PR_MERGED_UNSUPPORTED_BASE && item.body_markdown.contains(pr_url))
}
